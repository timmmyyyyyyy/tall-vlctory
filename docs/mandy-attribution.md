# Mandy Attribution and Deferred-Port Register

Reference: [ProjectLeonida/mandy](https://github.com/ProjectLeonida/mandy), `main`.  
Target: [timmmyyyyyyy/tall-vlctory](https://github.com/timmmyyyyyyy/tall-vlctory), `Tall-vlctory-main`.

## License review

The root `LICENSE` blobs inspected in Mandy and Tall VIctory are identical GPLv3 license text. Relevant Cargo metadata declares GPL-3.0-or-later. Mandy shader/GPU modules also contain specific provenance and GPL-3.0 notices. This is a license-compatible basis for a properly attributed adaptation, but public availability is not a waiver of copyright, notice-retention, source-distribution or other GPL obligations. Check the exact file header and applicable license conditions for every future port.

**Historical note:** no Mandy code was copied or adapted in the original shader-gap audit commit. A subsequent, separate implementation now adapts the native graphics PSO path from Mandy PR #1592; that follow-up is recorded below and in `docs/graphics-pso-native.md`.

| Original project | Original file / contribution | Tall destination | Verified attribution | License | Status |
|---|---|---|---|---|---|
| ProjectLeonida/mandy | `d3d12/crates/leonida-shader/src/emit/lds_init.rs` | — not ported | Module credits `fxceless/victory-fork` commit `a918163`; Mandy history identifies NotRexed's implementation commits `57b45c51a60d6d254e213c61eb66e1d1a398ad75` and `ed06f195cad0d80173efdaa42e9495168986eb7e`, rewritten for Mandy's IR | GPL-3.0-or-later; module notice GPL-3.0 | Deferred; adapt proof/hoisting to Tall IR |
| ProjectLeonida/mandy | `d3d12/crates/leonida-shader/src/emit/paired.rs` | — not ported | Module credits TaynanGT/Vice-Tay `5e588e8` (Geckomacabre with fxceless; building on ByFxbian's fxceless/victory-fork #1397/#1419, PiloteCode #854 and darkworldhm `840243e2`); rewritten for Mandy's tree. Mandy history includes NotRexed and Zack (`zmasi`) work | GPL-3.0-or-later; module notice GPL-3.0 | Deferred; preserve the whole credit chain if adapted |
| ProjectLeonida/mandy | `d3d12/crates/leonida-shader/src/emit/lds_exact.rs` | — not ported | Mandy history: NotRexed, commit `1855daf981130338fad335f8fb3126467f5e0abf` | GPL-3.0-or-later | Deferred; needs Tall-specific IR proofs/tests |
| ProjectLeonida/mandy | `d3d12/crates/leonida-shader/src/emit/mesh_counts.rs` | — not ported | Mandy history: NotRexed, commit `1747cf4071dd21d1552e58665db07efd46100e28` | GPL-3.0-or-later | Deferred; opt-in mesh-count lowering |
| ProjectLeonida/mandy | `d3d12/crates/leonida-shader/src/emit/lds_flags.rs` | — no port; Tall inline equivalent | Module credits FrancescoGelosoEterea `8bc48bf7`, carried through Itsbatt/victory-unified `ad0f9dd` | GPL-3.0-or-later; module notice GPL-3.0 | Not missing in Tall; no code port |
| ProjectLeonida/mandy | `d3d12/crates/leonida-shader/src/emit/halves.rs` | — no port; Tall inline equivalent | The inspected module is part of Mandy's GPL shader crate; no separate contributor notice was established from the inspected source excerpt | GPL-3.0-or-later | Not missing in Tall; no code port |
| ProjectLeonida/mandy | `d3d12/crates/leonida-gpu/src/shader_cache.rs`, masked pixel translation | — not ported | Mandy's cache uses PixelMask and distinct masked keys; draw history includes `ubiquitarianism` commit `65f372c08a0733cc6f1042a6a197224311f66601` (“honor coverage on first masked draw”) and other Mandy file-history contributors including NotRexed. Do not claim a single author for the whole feature | GPL-3.0-or-later | Deferred; end-to-end mask path absent in Tall |
| ProjectLeonida/mandy | `d3d12/crates/leonida-gpu/src/draw.rs`, sample-mask state/bindings | — not ported | Same multi-file PixelMask feature lineage; the implementation spans translator, cache, draw and PSO selection | GPL-3.0-or-later | Deferred; no source copied |
| ProjectLeonida/mandy | `d3d12/crates/leonida-gpu/src/pipeline/places.rs` | — not ported | Mandy history: NotRexed commits `2243cd05704126127f885aa44182aa0158bfad65` and `c3cf5f4fcc3877da715f6af79707460f88f0a708`; NVIDIA sampler-slot placement and precompile | GPL-3.0-or-later | Deferred; NVIDIA device probes required |
| ProjectLeonida/mandy | `d3d12/crates/leonida-gpu/src/indirect/amplify.hlsl`, `amplify.rs`, `amplify_dxil.rs` | — deliberately not ported | Mandy history includes NotRexed's `d87ada39172204a942c41f12900de4455ef89348`; later commit `caceb1727c26ca799e4dca77c67e7197ab640877` records slower in-game performance and keeps the option off | GPL-3.0-or-later | Rejected as presumed optimization; no code copied |

## Follow-up: native graphics PSO slot 0x1c8

| Original project | Original file / contribution | Tall destination | Attribution / license | Status |
|---|---|---|---|---|
| ProjectLeonida/mandy PR #1592, source commit `817b4be0b9dbea4045a0a07470bd01f109fe3d67` | `runtime/src/native_pso.h`, `runtime/shims/d3d12_xs_native_pso.h`, and the related `tools/native_pso_hashes.py` / shader-carving workflow | `crates/victory-gpu/src/pipeline/native_pso.rs`, `apps/victory/src/native_pso.rs`, `apps/victory/src/run.rs`, and `scripts/play.ps1` | ProjectLeonida/mandy PR #1592; GPL-3.0-or-later. The Rust implementation records its source commit in the module header. | Adapted: 0x108-byte descriptor, state-B decoding, seven-stage planning, 0x43/HASH lookup, exact native-code identity fallback, local `shaders.rpf` carving, and generated cache catalogs. It uses Tall's existing DXBC/DXIL translation and D3D12 PSO builder rather than Mandy's Vulkan/SPIR-V pipeline. |

The local scanner and catalog writer were reimplemented in Rust for this
repository's `Config`, cache, DXBC parser and shader APIs. The game archive is
user-provided input; its shader bytes are written only to the configured local
cache and are not committed. The optional `native_codes.txt` sidecar is a Tall
BLAKE3-based identity index and is not claimed to be byte-compatible with
Mandy's `fspx_gfx/index.json`.

## Future-port requirements

For every port:
1. Preserve the exact original copyright/license notices and contributor credits.
2. Record the source repository, immutable source commit(s), exact original path, contributors, Tall destination, and whether copied/adapted/reimplemented.
3. Preserve provenance chains embedded in the source (especially the paired-lane credits).
4. Describe Tall-specific changes to APIs, IR, proof conditions, bindings, resource layout, cache identity and tests.
5. Update the shader translation version/fingerprint whenever generated DXIL or binding metadata changes.
6. Keep risky transformations opt-in or disabled until tests prove their assumptions and fallback behavior.
7. Never modify Mandy during this work.

References: [Mandy shader crate](https://github.com/ProjectLeonida/mandy/tree/main/d3d12/crates/leonida-shader), [Mandy GPU crate](https://github.com/ProjectLeonida/mandy/tree/main/d3d12/crates/leonida-gpu), [Mandy LICENSE](https://github.com/ProjectLeonida/mandy/blob/main/LICENSE), [Tall shader crate](https://github.com/timmmyyyyyyy/tall-vlctory/tree/Tall-vlctory-main/crates/victory-shader).


## Follow-up: diagnostic no-op shader pipelines

| Original project | Original files / behavior | Tall destination | Attribution / license | Status |
|---|---|---|---|---|
| ProjectLeonida/mandy | `runtime/src/stub_pipeline.h`, `runtime/shims/d3d12_com.cpp`, `runtime/test/d3d12_stub_pipelines_test.cpp`, documented as `LEONIDA_STUB_PIPELINES` in `docs/boot.md`; source commit `78159b88658f5a923a67b1b5c5380258a669ca39` by Mike7581 | `crates/victory-gpu/src/pipeline.rs`, `crates/victory-gpu/src/pipeline/host.rs`, `crates/victory-gpu/src/pipeline/make.rs`, `crates/victory-gpu/src/draw.rs` | Mike7581 / ProjectLeonida/mandy; GPL-3.0. Adapted behavior with explicit source commit and contributor credit in the implementation. | Adapted for host D3D12; not a copy of Mandy's SPIR-V implementation. |

Set `VICTORY_STUB_PIPELINES=1` to enable the opt-in fallback. When a shader translation fails, Victory creates an empty-root graphics PSO with a built-in vertex shader that places every vertex outside clip space. This lets the graphics pipeline object exist, while its draw changes no pixels. Compute and mesh stubs are never bound or dispatched; the direct and indirect execution paths skip those operations. Failed-shader warnings are downgraded to debug in this mode, and stub creation is reported at power-of-two counts.

This is a diagnostic compatibility fallback, not a shader translation fix: missing shaders still do not run and their intended rendering or compute work is absent. The default remains unchanged unless the environment variable is exactly `1`. Unlike Mandy's Vulkan stub stages, this adaptation compiles a tiny host HLSL shader with D3DCompile and uses the existing host-D3D12 PSO path. Mandy's optional magenta/color mode is not ported.

