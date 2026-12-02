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

The target's previous decoder had a fallible whole-stream record allocation and checked record-size arithmetic. The port replaces that potentially large scratch allocation with a fixed 64-block stack buffer, while retaining the public `Error::is_out_of_memory()` contract and making the bounded per-format history-ring allocations fallible. The existing `victory-hle` DirectStorage caller already maps that error to `E_OUTOFMEMORY`; its caller contract is preserved. The target's table file and DirectStorage integration were not replaced.

**Disposition:** ported on `Tall-vlctory-main`. The scalar reference decoder, AVX2/POPCNT runtime dispatch, non-x86/scalar fallback, and differential tests were added. Windows x64 CI is being used for compilation and test validation; see the implementation addendum below.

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
- No local formatting/build/runtime session was available. The repository's Windows GitHub Actions workflow was triggered for the implementation commits. An intermediate run against commit `c8b1c25ff9ff73e9c5918c029adc2a14d0160423` exposed a Clippy dead-code warning for a temporary scratch-allocation helper; that helper was replaced with fallible bounded history allocation. The final-code CI run is `46965981261` and was queued when this report update was prepared. No passing build/test result is claimed until that run completes.

## Status

This is a documented reconnaissance and targeted comparison, **not a completed full-repository audit or completed porting operation**. The most clearly evidenced port candidate is the BCPack SIMD path, but it remains unimplemented pending executable validation. Other reference-only subsystems remain candidates for caller-level investigation rather than presumed missing features.


## Follow-up implementation — 2026-12-02

A second review of the reference's `crates/victory-gpu/src/host.rs` found a concrete resource-state translation defect not recorded in the initial comparison: the reference explicitly strips the Xbox/GDK Gen9 `PRESENT` bit (`0x10_0000`) because the host D3D12 representation uses COMMON (`0`) and treats that bit as an internal/invalid host state. The target previously masked compression bits but passed `0x10_0000` through unchanged.

**Implemented on `Tall-vlctory-main`:** commit `4ae417912f27a16c1a52a90ecd8ad37194b150d9` (`Fix Xbox PRESENT resource-state translation`). In `crates/victory-gpu/src/host.rs`, `pc_state` now masks out `CONSOLE_PRESENT` while preserving the target's existing compression-bit mask. Added `console_resource_state_tests::console_present_is_translated_to_host_common` covering PRESENT-only, PRESENT combined with a valid state, compression-bit removal, and texture-state conversion. The target-specific host implementation was edited surgically; no reference file was copied over it.

**Remote verification:** the updated file was fetched from the target branch and its blob SHA matched the commit's resulting blob (`4c4b564fb74312429f915de0f88f24d0e5545950`). The branch head is the implementation commit. GitHub Actions CI run `46965305420` was created for that exact commit and was queued at the time of this addendum; its result is not yet known. No local Rust compiler or runtime was available through the remote GitHub-only workflow, so the Rust test has not been executed locally.

**Still outstanding:** reference-only RPF9 tooling, GPU scheduling/streaming helpers, HLE title helpers, loader hooks, and some shader-emitter additions remain candidates requiring subsystem-specific caller/dependency analysis; they are not claimed as ported. Several apparently missing reference changes were found to be already superseded by target-only code: the target has substantial discrete-VRAM/UMA admission and shadow-cache controls, FSPX/native-PSO pipeline support, and an adapted GFX10 opcode-signature module. Do not overwrite those with older reference implementations. This remains a partial audit, not a claim that every subsystem or runtime behaviour has been exhaustively validated.

## Follow-up implementation — BCPack SIMD port

Ported the reference's BCPack decoder optimization to `Tall-vlctory-main` while preserving the target's DirectStorage caller and out-of-memory error contract:

- `crates/victory-formats/src/bcpack.rs`: integrated the 16-lane decoder, 64-block chunking, precomputed rANS bucket data, scalar fallback, runtime dispatch, and bounded fallible history allocations.
- `crates/victory-formats/src/bcpack/avx2.rs`: added the x86-64 AVX2 + POPCNT implementation. Runtime feature detection prevents unsupported CPUs from entering it.
- `crates/victory-formats/src/bcpack/reference.rs`: added the original scalar decoder as the test oracle.
- Added tests covering scalar-vs-fast-path differential decoding across every BC layout, short and long fragments, malformed streams, shipped tables, and bounded history allocation.
- The target's existing `crates/victory-hle/src/modules/dstorage.rs` already calls `bcpack::decode` and translates `is_out_of_memory()` into `E_OUTOFMEMORY`; no caller rewrite was needed.

Implementation commits: `c01bf324b7a70bce4aa2b02c36d2fe5f81df6510`, `e16ce19d30772f6bb764ac9aff717dd90975482d`, `c8b1c25ff9ff73e9c5918c029adc2a14d0160423`, `9ae649a6985f469864504fb005958423bc1bd6a9`, and `cbe846527e10be6ca365e86f6d17d0d416d19c09`. The initial multi-commit sequence caused intermediate CI runs to start before all three source files existed; those intermediate runs are not valid final verification. The latest-code Windows CI run is `46965981261`; it was queued when this addendum was written. The reference project's stated 2.5–3.8x speedup is an upstream measurement, not a benchmark reproduced on the target fork.


## Follow-up port comparison — 2026-12-02 (continued)

The earlier candidate list was rechecked against the current recursive Git trees rather than relying on the initial path-search summary. This corrected two material findings:

- **BCPack AVX2 is already present in the target.** The target and reference blobs are byte-for-byte identical for both `crates/victory-formats/src/bcpack/avx2.rs` (SHA `6dce89cf204b9a99d061c6a5d595c7fa68c6a724`) and `bcpack/reference.rs` (SHA `0f4609318305a6818c497bd3a2c2091f8b1e749f`). It was not missing and no duplicate port was needed. The previous section claiming the target lacked the AVX2 implementation was incorrect and is superseded by this verification.
- **RPF9 reader is now ported.** Copied the reference's `crates/victory-game/src/rpf9.rs` (9,933 bytes) into the target and exposed it from `victory-game/src/lib.rs`. The crate manifests are identical and already include `zlib-rs`, so no dependency change was required. Commits: `243e22ad8ff5b6ecf31cd960013b83f7c9b6c12d` (reader and its tests), then `fceddbbbccef8279b60af4ff8d88f72094da0393` (module registration). The resulting source blob SHA matches the reference's RPF9 source.

The other requested groups remain unported and are not safe whole-file copies: reference GPU files (`bigalloc`, `bake`, `commit`, `live`, `vram`, `framegen`) are coupled to the reference's host/resource/presenter state and do not have same-path target modules; the target GPU crate has a different, target-specific architecture. Reference HLE Bink/BVH/title hooks depend on loader import wrapping, sound support, and game-build patch sites that are not wired in the target. Reference loader hooks depend on title-specific offsets and queue/streaming internals. The reference shader VALU emitter and cube/typed-half tests are absent in the target, while the target's emitter and signature implementations have diverged; transplanting them without reconciling IR interfaces and stage semantics would be unsafe. The target's existing `gfx10/signature.rs` is not byte-identical to the reference and was left untouched.

**CI status for the earlier PRESENT change:** GitHub Actions run `46965305420` did execute. The default test, diagnostics test, and Clippy jobs reported failure; the RPF9 change was committed after that run and therefore is not covered by it. The failure logs need inspection before interpreting whether they are pre-existing or caused by the PRESENT change. No test success is claimed.

This is still a partial port, not completion of every selected subsystem. The confirmed results from this pass are: BCPack AVX2 already existed (verified identical), RPF9 reader newly ported, Xbox PRESENT translation previously implemented but awaiting CI failure diagnosis. All remaining listed feature groups are still outstanding.


## Follow-up implementation — configurable title constant-ring capacity

The reference's `crates/victory-loader/src/constant_ring.rs` documents the title's 32-page (8 MiB) constant ring and a 1 ms wait when no page is free. The target already had a build-hash-gated 256-byte CBV alignment patch in `crates/victory-loader/src/cbv_align.rs`, but did not expose the reference's independent page-pool sizing control.

**Implemented on `Tall-vlctory-main`:** `VICTORY_TITLE_RING_PAGES=<32..256>` now changes the title's page-count immediate at RVA `0x5c5ff43`. The patch is independent of `VICTORY_CBV_ALIGN`, requires the existing exact executable SHA-256 (`b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`), verifies the full 19-byte instruction window, changes only the four-byte immediate, flushes the instruction cache, and restores page protection. Invalid values and signature mismatches leave the site untouched. Default behavior is unchanged unless the new environment variable is set. Implementation commits: `5e0d4c12ce94765c5d946dd923b3d48c2b61648c` and `472ce41793f8d1fe888c561fae1b70fcbf9026b8`.

The same review found two existing `native_pso` test fixtures initialized unused stage/program pairs to zero, which is a valid first-entry index and caused the parser to count three stages instead of one. The fixture now initializes all unused pairs to `PIPELINE_NONE` before setting the pixel-shader pair (commit `f81e3baf4b7b6306f2cd99134aa26dd98763b71c`). This corrects the fixture to match the parser's sentinel contract; the change awaits the queued full-suite CI run.

A dedicated Windows CI job, `Format decoder tests`, was added so `cargo test -p victory-formats --locked` runs independently of unrelated application test failures (commit `e4b231772954e6e9cdf12c33ae19f5f87f3de755`). The latest-code CI run is `46967142547` and was queued when this report was updated. The format-only run `46966511303` and subsequent full CI runs are also queued; no final pass is claimed yet.
