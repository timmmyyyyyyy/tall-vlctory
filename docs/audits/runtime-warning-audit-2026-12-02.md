# GPU runtime warning audit — 2026-12-02

## Fixes made

The command-list warning for slot `0x1a8` was traced by interface ordering: the existing table maps `0x198` to ClearDepthStencilView and `0x1a0` to ClearRenderTargetView. The next slot is the best-supported mapping for `ClearUnorderedAccessViewUint`.

Implemented that handler in both normal and `VICTORY_THIN` command-list tables. The handler:
- validates the CPU/GPU handles against the currently bound, non-sampler title heap and requires both to identify the same slot;
- mirrors the current title UAV before use and checks its resource identity and descriptor generation;
- copies the host descriptor into a parallel CPU-only D3D12 descriptor heap, because the native ClearUAV API does not accept a CPU handle from a shader-visible heap;
- holds the descriptor slot lock through descriptor copying and the native call, and keeps heap/resource/shadow owners alive;
- orders UAV access with barriers, marks buffer shadows as GPU-written for copyback, and registers texture/twin writes for texture readback;
- in thin mode, flushes preceding recorded commands and executes the clear synchronously before the title can rewrite its descriptor record.

A regression test checks that slot 53 (byte offset `0x1a8`) resolves to the new method in both command-list table variants. The thin method is included in the existing table-coverage test.

## Shader translation warnings still requiring shader evidence

The reported errors are explicit safety refusals in the GFX10 converter, and the same rejection categories are present in the Mandy shader path inspected during this audit. They cannot be fixed safely by deleting the checks or substituting zero values.

| Error | Required evidence for a correct implementation |
|---|---|
| Hardware SGPR input unsupported | The decoded instruction, hardware SGPR number, stage ABI and preceding writes/initialization |
| Descriptor address or format read as data | The exact descriptor-load sequence and guest descriptor layout/format semantics |
| Address not from a root parameter | The instruction sequence that forms the pointer and whether it names a resource, heap-relative address or ordinary data |
| Descriptor changed after loading | The exact loads, descriptor identity/version and dependent address arithmetic |
| Lane mask read as data | The relevant EXEC/VCC operations and whether they are Wave32 or Wave64 |
| Whole-wave section step unsupported | The complete section's control flow and values that escape it |
| Structured buffer of unknown stride | The resource/view record that supplies the structure stride |

A shader hash and byte offset identify where translation stopped, but do not contain the missing instruction bytes or descriptor metadata. Do not loosen these checks without the captured DXIL/GFX10 shader container and its resource bindings.

## Other runtime warnings

- Texture re-upload after an earlier upload is currently a content-change/invalidation diagnostic. It is not, by itself, proof of a lost update.
- A GPU address above 40 bits must not be masked or truncated. It needs a valid guest-to-host GPU virtual-address mapping.
- A missing buffer view with a zero element count may be a null/empty descriptor. The logged words alone do not prove that the view should exist.
- Texture copyback tiling failure is a format/layout conversion limitation. A raw untiled copy would corrupt data.
- The 256-byte CBV alignment warning is intentional rejection of a host address that cannot be represented as a D3D12 CBV. The existing raw-CBV renderer port is opt-in; it should not be enabled globally without a game/runtime validation pass.
- Pipeline-state slot `0x58` remains unimplemented. The observed slot is outside the known PSO methods; its Xbox-specific signature and return type were not established, so adding a guessed function would risk ABI corruption.

## Validation status

The source and interface layouts were audited, but no Windows build, GPU debug-layer run, or game replay was available in this editing session. The ClearUAV handler still needs a Windows `cargo test`/diagnostics build and runtime capture to verify the exact title ABI and resource-state behavior. Shader translation refusals and the PSO slot remain open, intentionally.


## Follow-up: validate the actual VirtualAlloc2 result

The resource fallback uses `upload::reserve_aligned` to obtain storage inside the raw-address directory `[4 GiB, 2^37)`. Windows address requirements are now treated as a request, not as proof: the returned base, full requested extent, and alignment are checked before the pointer is exposed. An invalid returned range is released with `VirtualFree(MEM_RELEASE)` and the allocation fails rather than being handed to a resource or shader. The check uses checked addition to reject address overflow and ranges crossing the exclusive upper bound.

A unit test covers the lower and upper boundaries, misalignment, invalid alignment, extent crossing, and integer overflow.

This is a defensive correctness fix for the allocation path implicated by the out-of-window warning. It does not establish that this change alone fixes the reported access violation: the crash address is not the same as the rejected allocator address, and the Windows runtime/game replay is still required to identify the faulting caller and verify the fix.

## Follow-up: derived graphics-pipeline state records (device slot 0x1b8)

The warning `derived pipeline record is unsupported or its base state is absent`
with `tag=0` was caused by an incorrect presence check in
`GraphicsState::apply_derived_patch`. The stream parser deliberately
initializes omitted subobjects to the effective host defaults, but the derived
record handler rejected an override unless the base stream had explicitly
contained that subobject. That also rejected native graphics PSOs created by
slot `0x1c8`, whose `fixed_graphics_state` starts from those defaults.

The presence gates have been removed. Supported records (depth, rasterizer,
blend, sample mask, and stencil masks) now patch the effective base state,
whether it came from an explicit stream subobject or the initialized default.
The payload-length checks and unknown-tag rejection remain. A regression test
covers all five supported tags against a default state and rejects truncated
payloads.

The change is committed directly to `Tall-vlctory-main`. A Windows build and
game replay are still required for runtime confirmation; no successful CI run
or in-game validation is claimed here.

## Follow-up: CI validation cleanup

The first Windows CI pass exposed three pre-existing repository issues outside
the new shader-signature and derived-PSO code:

- Removed a needless `return` in the Windows resource-allocation branch.
- Collapsed the nested stale-copy diagnostic condition as Clippy requires.
- Corrected the loose-invalidation test's start address: its eight-window
  lower-bound case previously subtracted 32 MiB from a 12 MiB start and failed
  at compile time. The test now starts at eight windows, preserving the
  intended overlap boundary without unsigned underflow.

These fixes are on `Tall-vlctory-main`. The initial CI run predates this cleanup;
a new run is needed before claiming the workspace checks pass.
