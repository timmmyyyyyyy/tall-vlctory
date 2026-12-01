# GPU memory placement

This note describes the host D3D12 placement rules in `victory-gpu`. It
distinguishes a resource the shaders use from the CPU-visible staging or
readback resource paired with it.

## Texture resources

* Ordinary host texture copies use `D3D12_HEAP_TYPE_DEFAULT` (adapter-local
  memory on a discrete adapter).
* Texture-pool heaps are `D3D12_HEAP_TYPE_DEFAULT`; placed textures retain
  the heap's local-VRAM reservation for the heap's lifetime.
* If pooling is unavailable, the committed texture fallback is still
  `DEFAULT`, not an upload or custom L0 heap.
* Reserved/tiled textures use reserved resources and DEFAULT-backed tile
  heaps. Their tile heap reservation is retained by the pool.
* CPU-to-texture transfers use UPLOAD buffers as staging, then copy into the
  DEFAULT texture. CPU texture inspection uses READBACK buffers after a GPU
  copy. Those staging/readback buffers are not shader-visible texture
  replacements.

## Title buffers and views

* Card-eligible title buffers and exact views first obtain a device-local
  DEFAULT-heap shader-visible buffer. Only after that succeeds is the L0
  CPU mirror allocated.
* If the L0 mirror cannot be created, the just-created local allocation and
  its accounting are rolled back.
* If local admission or creation fails for a buffer/view that the card policy
  requires to be local, the lookup is refused. It does not silently bind the
  L0 mirror as the shader-visible resource.
* Title buffers at or above 1 GiB remain on the existing L0 path: the card
  compare implementation cannot safely represent those sizes in its current
  32-bit range scheme. This is an explicit size limitation, not a failed
  local-allocation fallback.
* By-address title-memory shadows create their DEFAULT-heap shader-visible
  resource before their L0 CPU mirror. Failure of either side unwinds the
  reservation and does not leave an L0-only shader-visible shadow.

## Loose title-memory windows

Windows outside registered title buffers (for example, title-owned vertex,
index, and constant data) try local placement before any direct in-place
mapping. They first try a CPU-write/GPU-read GPU_UPLOAD resource when admitted
by `VICTORY_WINDOWS_BAR_MB` (512 MiB by default), then a DEFAULT-heap local
copy when admitted by `VICTORY_CARD_WINDOWS_MB` (512 MiB by default) and the
live local-VRAM budget. Direct renderer-port/in-place mappings are considered
only after both local paths decline the window and the policy permits an L0
backing. If the CPU staging mirror for a DEFAULT-heap copy cannot be admitted,
the local side is released.

There are three distinct outcomes:

1. A local copy is created: shaders use the DEFAULT-heap resource and the
   CPU mirror remains in L0 for title-memory refreshes.
2. The configured local-window cap is already full (or local copies are
   disabled/unsupported): the policy may use the bounded L0 window path.
3. Local-VRAM admission or DEFAULT-resource creation was attempted and
   failed: the window is refused instead of silently falling back to an
   L0 shader-visible resource.

`VICTORY_WINDOWS_OWN=1` additionally makes local placement mandatory even
when the configured window cap is full. When a local window is required,
direct in-place/renderer-port mappings are skipped because they do not pass
through the local-VRAM admission path.

The `VICTORY_WINDOWS_BAR_MB` path uses a GPU_UPLOAD heap only when the
adapter reports GPU-upload support and the local budget admits it; its default
cap is 512 MiB, and setting it to 0 disables it. These windows are CPU-written
and shader-read-only, so their GPU_UPLOAD resources do not request unordered
access. On a discrete adapter, GPU_UPLOAD is CPU-write optimized and
GPU-resident; it is not a CPU-readback path.

## Intentional L0 resources

L0 remains appropriate where the CPU must directly inspect or update the
resource, or where it is a transfer resource rather than the shader's main
working set:

* CPU mirrors paired with local title-buffer/window copies;
* UPLOAD staging for CPU-to-GPU copies;
* READBACK staging for GPU-to-CPU copies;
* the small by-address fault slots, which shaders write and the CPU drains
  once per frame;
* diagnostic/test buffers whose purpose is to expose results to the CPU.

A CPU-visible mirror is not the shader-visible replacement for a local
resource when the local-placement policy requires VRAM. On discrete GPUs,
PCIe access to system memory is not equivalent to local GDDR bandwidth.
