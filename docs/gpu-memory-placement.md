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
* Shader-writable title buffers larger than the card-compare range limit
  are refused by the local-shadow path: the compare implementation cannot
  safely represent those sizes in its current 32-bit range scheme. They are
  not silently rebound to an L0 shader-visible resource. Read-only title
  buffers use the separately admitted GPU_UPLOAD path.
* By-address title-memory shadows create their DEFAULT-heap shader-visible
  resource before their L0 CPU mirror. Failure of either side unwinds the
  reservation and does not leave an L0-only shader-visible shadow.

## Loose title-memory windows

Windows outside registered title buffers (for example, title-owned vertex,
index, and constant data) use CPU-mapped GPU_UPLOAD resources only. The
`VICTORY_WINDOWS_BAR_MB` working-set cap defaults to 512 MiB; 0 disables
this path. Each allocation must also pass the live local-VRAM admission check
and preserve render-target headroom. If GPU_UPLOAD is unsupported, disabled,
or cannot be admitted/created, the loose window is refused. It is not rebound
to an L0 upload buffer or mapped directly from title/system memory.

GPU_UPLOAD requests the CPU-write-optimized, CPU-mappable heap type intended
for adapter-local memory on supported discrete GPUs. The local-VRAM
reservation is an application admission ledger, not a physical residency pin:
WDDM may still migrate or back GPU_UPLOAD allocations in system memory under
external pressure. Thus the code avoids intentional L0 fallback and admits
these resources against local budget, but cannot guarantee that WDDM will
never place them in system RAM.

## Intentional L0 resources

On discrete adapters, the active aggregate L0 staging admission cap is
15 GiB, further bounded by 90% of the DXGI non-local budget and the
per-allocation host physical-RAM/commit headroom checks. This value originated
as a diagnostic experiment; reducing it to 4 GiB caused the current runtime
to crash at startup, so the 15 GiB allowance is retained for operational
stability pending a separately validated fix. It is an upper bound, not a
target or guarantee. The limit is independent of local VRAM; it never
increases the local-segment allocation budget.

L0 remains appropriate where the CPU must directly inspect or update the
resource, or where it is a transfer resource rather than the shader's main
working set:

* CPU mirrors paired with local title-buffer/window copies;
* UPLOAD staging for CPU-to-GPU copies. In submission-send, copy-run
  bytes use L0 UPLOAD only as an explicit `CopyBufferRegion` source; pair
  metadata consumed by the scatter shader is copied into a DEFAULT/L1 buffer
  first. The optional up-queue path copies staging into a local bounce buffer
  before shader use. Regular UPLOAD buffers are not bound as shader inputs;
* READBACK staging for GPU-to-CPU copies;
* the small by-address fault slots, which shaders write and the CPU drains
  once per frame;
* diagnostic/test buffers whose purpose is to expose results to the CPU.

A CPU-visible mirror is not the shader-visible replacement for a local
resource when the local-placement policy requires VRAM. On discrete GPUs,
PCIe access to system memory is not equivalent to local GDDR bandwidth.
