# ReVIctory reference comparison — 2026-12-02

## Scope and repository state

This comparison was performed against GitHub's remote repository contents; no local checkout was used.

- Reference: `ReTerryDavis/ReVIctory`, branch `main`, tree `925ac0a32f6a05c31373a2843bc555f57afba4f7`.
- Target: `timmmyyyyyyy/tall-vlctory`, branch `Tall-vlctory-main`, commit `ebb8cfe34dea7a0bab3480c0e9a21683ac0b5c0c`, tree `ebb8cfe34dea7a0bab3480c0e9a21683ac0b5c0c`.
- Target repository permissions reported by GitHub: push/admin available. Reference permissions: read-only.
- The target branch was verified explicitly; no other branch was modified.

The recursive Git trees contain 352 reference files and 286 target files. There are 175 same-path files with different blob SHAs, 76 reference-only paths, and 16 target-only paths. A path difference is not, by itself, evidence that a feature should be copied: several reference-only files belong to subsystems that the target has replaced with different implementations.

## Confirmed architectural differences

### Target-only work that must be preserved

The target has implementations absent from the reference tree, including:

- `apps/victory/src/native_pso.rs`
- `crates/victory-gpu/src/pipeline/native_pso.rs`
- `crates/victory-loader/src/cbv_align.rs`
- `docs/gpu-memory-placement.md`
- `docs/graphics-pso-native.md`
- several target-specific shader lowering tests and runtime/memory audit documents.

The target's `pipeline.rs` includes a console compute-pipeline cache-record parser (`DeserializeComputeHead`) and FSPX-to-ACCC container construction, and its pipeline module wires in a native PSO implementation. This is target-specific functionality, not a candidate for replacement by the reference pipeline implementation.

The target's `resource.rs` also has target-specific host-resource descriptor conversion and a detailed `texstore::Shape` cache key. Preserve this work when comparing the reference's resource implementation.

### Reference-only candidate subsystems

The reference tree contains files with no same-path target counterpart, including:

- `crates/victory-formats/src/bcpack/avx2.rs` and `bcpack/reference.rs`
- `crates/victory-game/src/rpf9.rs`
- `crates/victory-gpu/src/bigalloc.rs`, `bake.rs`, `commit.rs`, `late.rs`, `live.rs`, `vram.rs`, `framegen.rs`, and related host/list/overlay modules
- `crates/victory-hle/src/bink.rs`, `bvh_probe.rs`, `title_cheats.rs`, `title_pump.rs`, `title_settings.rs`, and `title_stream.rs`
- `crates/victory-loader/src/constant_ring.rs`, `queue_hook.rs`, `stream_pump.rs`, `submit_merge.rs`, and related hooks
- additional shader emitter files such as `emit/valu.rs`, `gfx10/signature.rs`, and cube/geometry/typed-half tests.

These require dependency and caller tracing before transplant. Their absence alone does not establish that the target lacks equivalent behaviour: the target has materially different GPU, HLE, loader, shader and pipeline modules.

## Concrete portable improvement identified

### BCPack SIMD decoder — missing from target

The reference has a dedicated x86-64 AVX2 + POPCNT decoder at `crates/victory-formats/src/bcpack/avx2.rs`. It processes 16 rANS lanes in parallel and its own source documentation reports 2.5–3.8x faster decoding on the title's streams. Runtime dispatch checks both AVX2 and POPCNT, retaining a scalar path for unsupported CPUs. The reference also keeps its original scalar decoder in `bcpack/reference.rs` for differential testing.

The target's `crates/victory-formats/src/bcpack.rs` has no AVX2 implementation (the target's GitHub code search returned no AVX2 matches), and the target has no `bcpack/` subdirectory. This is a genuine performance opportunity, not a correctness fix.

The target decoder already contains safety improvements that must not be lost: fallible record-buffer reservation, checked record-size multiplication, and an explicit out-of-memory error. The reference SIMD code must be integrated around the target's current decoder and allocation/error model, not copied wholesale over it.

**Disposition:** identified as portable with adaptation; not represented as implemented. A safe port needs the complete scalar-vs-SIMD differential test harness, architecture-gated module wiring, runtime feature dispatch, and Windows x64 compilation/testing. No source code was changed for this item because the remote-only interface does not provide a Rust compiler/test runner, and a large unsafe SIMD transplant without executing those tests would be speculative.

## Inspected source-level comparisons

Full remote file contents were retrieved for both repositories for:

- `crates/victory-gpu/src/descriptor.rs`
- `crates/victory-gpu/src/resource.rs`
- `crates/victory-gpu/src/pipeline.rs`
- `crates/victory-shader/src/emit/lower.rs`
- `crates/victory-loader/src/prepare.rs`

Notable findings:

- The reference descriptor heap implementation documents and implements lazy host-heap creation and replay of pending descriptor writes. The target descriptor implementation has its own pending-write machinery; its exact semantics need a full function/caller comparison before replacing or merging it.
- The target resource implementation includes a host D3D12 descriptor conversion and persistent texture-store shape key that are not present in the same form in the reference excerpt. Preserve target semantics.
- The reference pipeline implementation and target pipeline implementation have diverged substantially. The target has additional FSPX deserialization and native PSO code; replacing the target file would remove target-only functionality.
- The shader lowerers share a substantial common base but have diverged in wave/handle lowering and tests. Whole-file replacement is unsafe.
- The PE image preparation implementations are closely related, but the target has explicit out-of-memory handling and a fallible image-copy path. The target's added failure semantics should be preserved.

## Verification and limitations

- Verified the target branch name and head commit through the GitHub branch endpoint.
- Retrieved both recursive Git trees and compared path sets and blob SHAs.
- Retrieved complete remote source files for the five paired source comparisons above (the report records only conclusions, not a claim that every line in every repository was audited).
- Queried the target and reference for BCPack AVX2 references; the reference exposes the AVX2 module and the target search returned no matches.
- No Rust formatting, compilation, unit tests, integration tests, Windows runtime tests, or game tests were executed. The available remote GitHub operations can read and write repository objects but do not execute the target's build/test workflow. Therefore no build or test success is claimed.

## Status

This is a documented reconnaissance and targeted comparison, **not a completed full-repository audit or completed porting operation**. The most clearly evidenced port candidate is the BCPack SIMD path, but it remains unimplemented pending executable validation. Other reference-only subsystems remain candidates for caller-level investigation rather than presumed missing features.


## Follow-up implementation — 2026-12-02

A second review of the reference's `crates/victory-gpu/src/host.rs` found a concrete resource-state translation defect not recorded in the initial comparison: the reference explicitly strips the Xbox/GDK Gen9 `PRESENT` bit (`0x10_0000`) because the host D3D12 representation uses COMMON (`0`) and treats that bit as an internal/invalid host state. The target previously masked compression bits but passed `0x10_0000` through unchanged.

**Implemented on `Tall-vlctory-main`:** commit `4ae417912f27a16c1a52a90ecd8ad37194b150d9` (`Fix Xbox PRESENT resource-state translation`). In `crates/victory-gpu/src/host.rs`, `pc_state` now masks out `CONSOLE_PRESENT` while preserving the target's existing compression-bit mask. Added `console_resource_state_tests::console_present_is_translated_to_host_common` covering PRESENT-only, PRESENT combined with a valid state, compression-bit removal, and texture-state conversion. The target-specific host implementation was edited surgically; no reference file was copied over it.

**Remote verification:** the updated file was fetched from the target branch and its blob SHA matched the commit's resulting blob (`4c4b564fb74312429f915de0f88f24d0e5545950`). The branch head is the implementation commit. GitHub Actions CI run `46965305420` was created for that exact commit and was queued at the time of this addendum; its result is not yet known. No local Rust compiler or runtime was available through the remote GitHub-only workflow, so the Rust test has not been executed locally.

**Still outstanding:** the BCPack AVX2 decoder remains a promising adapted port, but it was not transplanted because its unsafe SIMD path requires differential testing against the target's newer fallible-allocation/error model and a Windows x64 build. Reference-only RPF9, GPU scheduling/streaming, HLE title helpers, loader hooks, and shader-emitter additions also remain candidates requiring subsystem-specific caller/dependency analysis; they are not claimed as ported. This is therefore a partial, source-level remote audit with one verified remote source change, not a claim that every reference subsystem has been exhausted or that runtime behaviour has been validated.