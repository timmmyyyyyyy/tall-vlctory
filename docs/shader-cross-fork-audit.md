# Shader Cross-Fork Audit — Mandy vs Tall VIctory

**Snapshot:** 2026-12-01 (America/Toronto)  
**Target:** `timmmyyyyyyy/tall-vlctory`, `Tall-vlctory-main`; audited HEAD `9890e5d01763c21ac75a0fd48e4ff8ca219dd760`.  
**Reference (read-only):** `ProjectLeonida/mandy`, `main`; audited HEAD `8422def759cda12c89f918438eeb8d53dd5972a6`.

This is a source-level audit of the shader translator and runtime GPU path. No code was copied from Mandy in this audit. Later target commits may have advanced beyond the recorded snapshot.

## Follow-up after the audit: native graphics PSO slot 0x1c8

After this source-audit snapshot, Tall added a Rust adaptation of the native
graphics pipeline deserializer documented by ProjectLeonida/mandy PR #1592
(source commit `817b4be0b9dbea4045a0a07470bd01f109fe3d67`). It is in
`crates/victory-gpu/src/pipeline/native_pso.rs` and uses the existing Tall
shader translation and D3D12 host-pipeline path.

The implementation now maps the 0x108-byte Xbox descriptor, decodes the
measured state-B/input-layout format, examines all seven stage blocks, resolves
the embedded 0x43/HASH identities, and supports an additional exact-native-code
identity fallback. `apps/victory/src/native_pso.rs` prepares the source catalog
from the user's local `shaders.rpf`; the DXBC containers and both catalog
sidecars are kept under the configured cache directory. This follow-up changes
the original audit's earlier “not ported” status for this one feature only.
It does not port Mandy's Vulkan backend or bundle game data. State blob A and
unsupported graphics shader stages remain conservative/unsupported.

See [graphics-pso-native.md](graphics-pso-native.md) and
[mandy-attribution.md](mandy-attribution.md) for the implementation boundary
and provenance.

## Executive findings

Tall VIctory already has a substantial console-GFX10-to-host-DXIL implementation: container discovery, instruction decode, IR and control-flow analysis, IO raising, resource tracking, shader lowering, translation caching, descriptor binding, and D3D12 graphics/compute/mesh pipeline creation. It also has sophisticated Wave64-on-Wave32 handling, split-LDS synchronization, asynchronous PSO workers, pipeline reuse and warming.

The highest-confidence differences are not missing shader stages but missing correctness/optimization subsystems:

1. **Pixel/sample mask path (High):** Mandy propagates the console sample mask into a masked pixel-shader variant and its PSO. Tall's current draw state, shader cache and emitter have no corresponding `PixelMask` / `USER_PIXEL_MASK` path. This is potentially visible on masked draws/mesh LOD fades, but a title capture is needed to confirm the call is exercised.
2. **LDS accumulator initialization (High):** Mandy's `emit/lds_init.rs` proves when LDS reduction dwords have known identities, then hoists their initialization before lane early-outs. No corresponding `init_hoists` / `hoist_lds_inits` pass was found in Tall. Mandy documents a water-tile early-return pattern that otherwise leaves reduction inputs undefined/stale.
3. **Exact LDS region analysis (Medium):** Mandy proves some divergent LDS regions need no cross-half ordering (single-thread-only regions or provably disjoint read/write ranges). Tall has a narrower flag-only proof inline, but no matching range/single-thread proof.
4. **Paired Wave64-on-Wave32 (Medium):** Mandy has an optional paired-lane lowering form; Tall has other Wave64 fallbacks but not this two-logical-lanes-per-host-lane form. It has known numerical and title-specific limitations; not safe to enable globally.
5. **Mesh requested output counts (Medium):** Mandy can optionally derive the guest's requested per-group mesh counts and pass them to `SetMeshOutputCounts`; Tall uses declared maxima and culls excess slots.
6. **NVIDIA static-sampler placement (Medium, vendor-specific):** Mandy stabilizes static sampler order for pipeline-library reuse and validates it with device probes. Tall has pipeline recording/warming and shared PSO workers, but not this static-sampler ordering subsystem.

No source-code port was made. These candidates alter synchronization, generated shader semantics, cache variants or driver PSO behavior; no local Windows/Cargo/GPU validation environment was available, so copying code without tests would be unsafe.

## Scope and source execution path

The recursive tracked-file trees were not truncated. Primary path pairs:

| Tall VIctory | Mandy |
|---|---|
| `crates/victory-shader/` | `d3d12/crates/leonida-shader/` |
| `crates/victory-gpu/` | `d3d12/crates/leonida-gpu/` |
| `crates/victory-pipeline/` | `d3d12/crates/leonida-pipeline/` |
| `crates/victory-formats/` | `d3d12/crates/leonida-formats/` |
| `apps/victory/` | `d3d12/apps/leonida/` |

At the recorded snapshot, shader crates had 42 Tall files vs 54 Mandy files; GPU crates had 104 vs 126; pipeline crates 3 each; formats crates 8 each. File-count differences were followed into implementation/callers; filename absence alone was not treated as a functional gap.

Execution path traced:
1. `apps/victory/src/shader.rs` scans files/archives for supported console shader containers and relevant records.
2. `victory-shader` parses container metadata, GFX10 instruction words and shader parts.
3. `gfx10.rs`, `ir.rs`, `structure.rs`, `io.rs`, `resource.rs` and `spill.rs` decode, structure, raise stage IO, track resources and prepare lowering.
4. `emit/` translates supported native programs into host DXIL plus binding metadata.
5. `victory-gpu/src/shader_cache.rs` caches translated HostShader objects; `victory-pipeline` provides content-addressed storage.
6. `victory-gpu` binds root data/heaps/resources and builds host PSOs.
7. `pipeline/make.rs` schedules PSO creation on workers; `apps/victory/src/translate.rs` exposes translation, optional DXIL validation and pipeline creation; warm commands prebuild known pipeline entries.

## Stage inventory

The native stage representation includes LS, HS, ES, GS, VS, PS, MS and CS. An enum entry is not proof of host-stage emission.

| Stage/capability | Tall VIctory finding |
|---|---|
| Vertex (VS) | Host DXIL lowering and graphics pipeline path |
| Pixel/fragment (PS) | Host DXIL lowering, interpolation and graphics pipeline path; sample-mask variant gap below |
| Compute (CS) | Host compute DXIL, thread-group IO, wave ops, LDS and resource lowering for supported patterns |
| Mesh (MS) | Mesh IO lowering and D3D12 mesh PSO path |
| Geometry (GS) | Native stage representation exists; no independent host geometry-stage emission was established |
| Hull/tessellation control (HS) | Native representation exists; no host HS pipeline emission was established |
| Domain/tessellation evaluation (DS) | No independent host stage emission established |
| Amplification/task | No matching Tall host stage; Mandy has optional amplification helper, documented as slower in-game |
| Ray tracing | `emit/intersect.rs` handles a console BVH/ray-intersection instruction; this is not a full DXR raygen/miss/hit pipeline |
| DXIL | Main host output for supported stages |
| DXBC | Console input/container parsing; not evidence of arbitrary legacy DXBC execution |
| SPIR-V, GLSL, WGSL, Vulkan | No generator/backend/runtime consumer found in inspected D3D12 path |
| HLSL | No equivalent standalone Tall source to Mandy's `amplify.hlsl`; helper source may be embedded in Rust |

Other audited systems: descriptor heaps and direct indexing; root constants/CBVs/SRVs/UAVs; immediate/static and heap samplers; texture/buffer formats; resource transitions and synchronization; draw/dispatch paths; pipeline/root-signature creation; cache and precompile; host validation.

## Comparison matrix

| Subsystem | Mandy | Tall VIctory | Finding / priority |
|---|---|---|---|
| VS / PS / CS / MS translation | Present | Present | Core path equivalent in scope; no broad missing stage |
| Pixel sample mask | `PixelMask`, `with_pixel_mask`, masked cache keys, draw state and masked PSO | No matching `PixelMask`, `USER_PIXEL_MASK`, masked cache/PSO path found | Missing end-to-end behavior; High (title trace needed) |
| Wave64-on-Wave32 | Several fallback forms plus paired-lane form | Split LDS, lane masks, local-wave and other fallback forms | Baseline supported; specific paired form missing; Medium |
| LDS flag-only proof | Separate `emit/lds_flags.rs` | Inline `lds_flag_region` called by `lds_meetings` behind `VICTORY_LDS_FLAGS` | Equivalent functionality; no port needed |
| LDS exact disjoint/single-thread proof | `emit/lds_exact.rs` | No corresponding range/single-thread proof found | Conservative fallback / missed optimization; Medium |
| LDS accumulator identity hoist | `emit/lds_init.rs` | No `init_hoists` or `hoist_lds_inits` pass found | Potential correctness issue for known early-return reduction pattern; High |
| Mesh output counts | Optional plan derives GS_ALLOC_REQ counts and uses `SetMeshOutputCounts` | Declared maxima via `mesh_prologue`; no request-count plan found | Extra primitive work for over-declared mesh outputs; Medium |
| Typed 16-bit half analysis | Separate `emit/halves.rs` | Inline `format_load_read_as_halves`, `read_only_as_halves`, half-output handling | Equivalent logic exists in a different layout |
| Amplification helper | HLSL + generated DXIL + optional dispatch | No corresponding task-stage path | Mandy's own history says measured slower in-game; don't port as optimization |
| NVIDIA static sampler places | `pipeline/places.rs` records/probes stable static-sampler order | No matching subsystem; Tall has its own pipeline known/warm/cache path | NVIDIA-specific pipeline-library concern; Medium |
| Shader cache | Content-addressed cache, forms and masked variants | Content-addressed HostShader cache, build/settings/host identity and translator version | Base cache exists; future new shader variants need matching cache keys |
| PSO workers/warm | Async pipeline + cache tooling | Async worker builds, shared pending reuse, wait budgets, crash guard and known pipeline warming | Tall already has substantial independent implementation |

### Clarifying file differences

- Mandy's `emit/halves.rs` is not a missing feature: relevant typed half-read analysis is inline in Tall's `emit/lower.rs`.
- Mandy's `emit/lds_flags.rs` is not a missing feature: Tall's `lds_flag_region` is inline in `lower.rs`.
- The missing files `lds_exact.rs`, `lds_init.rs`, `mesh_counts.rs`, `paired.rs` represent distinct functionality absent from the corresponding Tall execution path, not merely renamed files.
- Many Mandy-only GPU files are frame-generation/upscaler integration, diagnostics/UI, tests or vendor pipeline helpers; these are not automatically missing console shader stages.

## Detailed findings

### High — pixel/sample mask is not wired end-to-end

Mandy exports `PixelMask`/`with_pixel_mask`; caches masked variants separately by position row; stores the draw's console sample mask; chooses a masked PSO; and supplies `USER_PIXEL_MASK` to the generated pixel shader. Mandy's tests check position-signature augmentation, complementary 2x2 quad masks, reset, and rendered coverage.

Tall's current `crates/victory-gpu/src/draw.rs`, `crates/victory-gpu/src/shader_cache.rs` and `crates/victory-shader/src/emit/mod.rs` contained no corresponding mask state, API, user-data symbol, masked translation or masked pipeline path. This is strong evidence of a source-level gap. A game capture is still needed to prove a title call exercises it. If used, pixels intended to be discarded by the console's sample mask may render, potentially affecting masked mesh/LOD fades.

A safe port must be end-to-end: pixel variant generation; safe SV_Position linking when absent from PS signature; 2x2 mask test; early-depth handling; root user-data binding; separate cache keys; masked pipeline selection; and tests for all masks, complementary masks, reset, signature row placement, and WARP/real GPU coverage.

### High — LDS reduction initializer can be skipped by lane early-outs

Mandy's `lds_init.rs` identifies dwords initialized to a constant and reduced with the matching identity (for example min with `u32::MAX`, max/add/or with zero). It moves the proven initialization to the beginning of the program so all threads perform it before per-lane returns, then synchronizes the group. Its module documents water tile programs where the first/corner thread returns early and other threads reduce into an uninitialized accumulator, causing dark patches.

Tall's `lower.rs` has split-LDS/flag synchronization but no matching `init_hoists` or `hoist_lds_inits` analyzer/prologue. A port must conservatively reject dynamic/unknown addresses, unknown values, aliasing, unrelated LDS side effects and unhandled atomic identities. Tests must reproduce the water pattern and verify no transformation occurs when proof conditions fail.

### Medium — exact LDS region proof

Mandy's `lds_exact.rs` proves that a divergent region is safe without cross-half ordering when at most one thread can enter, or when byte ranges read and written cannot overlap (subject to constraints on atomics and the allocation idiom). Tall permits flag-only regions inline but lacks equivalent address-range and single-thread-region reasoning. This is an optimization/capability gap, not a proven rendering defect. Keep conservative fallback whenever proof fails.

### Medium — mesh requested counts

Mandy's `mesh_counts.rs` (off by default) finds a common block before exports/request where M0 is recoverable from scalar arithmetic. It communicates the request through a group-shared dword and barrier, uses those requested counts for `SetMeshOutputCounts`, and falls back to maxima if the proof fails. Tall's mesh prologue uses declared maxima and culls excess primitive slots. Adaptation could reduce mesh primitive work, but must validate M0 decode, zero counts, export ordering, maxima, thread cooperation and host PSO behavior.

### Medium — paired Wave64-on-Wave32

Mandy's paired form makes each 32-lane host thread represent two logical guest lanes. That can avoid some inter-half LDS exchange/barriers. Tall already has several Wave64-on-Wave32 forms; do not characterize the whole feature as absent. The paired pass itself is missing. Mandy documents known water output issues and FP32 reduction-order differences, and its more aggressive exact mode is not generally enabled. Any port must be opt-in and validated against captured water, tile, light-clustering, shadow and descriptor workloads.

### Medium — static sampler order for NVIDIA pipeline libraries

Mandy's `pipeline/places.rs` records the NVIDIA driver's static-sampler slot ordering, builds stable roots, probes persisted PSOs and falls back when placements mismatch. Its source documents an RTX 4060 Ti/driver test context and substantial PSO recompilation reduction. Tall has pipeline caching and warming but not this sampler-placement protocol. It is NVIDIA-only and may not help the user's AMD hardware; only adapt with real NVIDIA probe tests and safe fallback.

## Deliberately not ported

- Mandy's `indirect/amplify.hlsl`, `amplify.rs` and `amplify_dxil.rs`: Mandy's own history says the amplification stage measured slower in the game and remains off. Not a supported optimization.
- Standalone halves and LDS-flags files: equivalent logic already exists inline in Tall.
- Paired-wave default: risk of numerical/title-specific output changes; keep separate from default fallback logic.
- Mandy's full pipeline implementation: Tall already has its own sophisticated worker, wait, crash-guard and pipeline-booking design; no reason to wholesale replace it.

## Licensing / attribution

Both root LICENSE blobs were inspected and are identical GPLv3 license text; the relevant Cargo metadata declares GPL-3.0-or-later. Mandy module comments contain more specific attribution chains. The separate [Mandy attribution register](mandy-attribution.md) records source paths, verified contributor provenance, license basis, status and port requirements.

No Mandy implementation is copied or adapted by this audit. Future ports must retain exact source notices, record immutable source commits and contributors, describe Tall-specific modifications, update the attribution register and invalidate shader caches when generated output or binding metadata changes.

## Validation status and limitations

The target Windows CI workflow `.github/workflows/ci.yml` defines:
- `cargo clippy --workspace --all-targets --locked -- -D warnings`
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`
- `cargo test --workspace --locked`
- `cargo test --workspace --all-features --locked -- --test-threads=1`

Repository inspection and GitHub metadata inspection were performed remotely. No local Windows checkout, Cargo toolchain run, shader-data scan, DXIL/pipeline validation or GPU runtime test was available here; none is claimed.

GitHub Actions run `46802570224` for earlier target commit `5e5f61ba8336757ecb0c95de29ea2481de6d126c` reported failures for Clippy, Default tests and Diagnostics tests; the summary check consequently failed. The precise job log text was not available, so cause is unknown. At snapshot time the current branch's run `46803409483` (head `9890e5d01763c21ac75a0fd48e4ff8ca219dd760`) was pending. New pushes had cancelled several intervening runs. No current-head passing CI is claimed.

The next implementation sequence should be: pixel-mask path; LDS initialization hoist; exact LDS region proof; mesh counts; paired Wave64 as an opt-in research path; NVIDIA static-sampler placement only with suitable hardware. Each should have separate source/test/attribution changes and cache-version/fingerprint updates where translations change.

## Coverage boundary

Relevant paths inspected include the target's full shader crate (GFX10, container/DXIL, native stage, IR, structure, IO, resource/spill, BVH and emitter); GPU draw/cache/descriptor/texture/indirect/pipeline paths; pipeline and format crates; app scan/translation/precompile/warm entry points; matching Mandy shader/GPU/pipeline/format/app paths; Mandy feature source and file history described above. This is a comprehensive static pass over those paths, not a claim that every opcode or every title shader was dynamically tested.

No files in Mandy were modified.
