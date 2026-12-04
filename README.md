# VIctory on RX 9070 XT

A substantial architectural overhaul built from [Belobug's VIctory AMD fork](https://github.com/Belobug/VIctory-Belobug-AMD) and the wider VIctory codebase. This is not a conventional fork that simply adds patches to the existing runtime: its architecture is being reshaped around an offline-first preparation and caching model. Work from other forks is incorporated selectively and credited in the project history and attribution records.

This project is an **offline-first execution shim** for running an Xbox Series S|X title on Windows from game files supplied by the user. Its intended model is to inspect and recompile or convert as much of the title's content as possible ahead of launch, save the resulting native artifacts, and use those cached results at runtime. A lazy runtime path remains for anything that cannot be prepared in advance; it handles the missing work, stores the result, and makes it reusable on later runs. The aim is to make live translation the exception rather than the normal way the title operates.

## The goal

The primary performance target is a stable **30 FPS**, with and without ray tracing, aiming for frame times close to **33.3 ms** on an AMD Radeon RX 9070 XT with 16 GB of VRAM.

The baseline system target is **16 GB of system RAM and 8 GB of VRAM**. Support for lower-end systems is also a goal, but will involve significant compromises—potentially including reduced render distance, resolution, and other quality settings. These lower-spec configurations are experimental targets rather than guaranteed performance levels. 


**No game files, code or assets are committed to this repository.** You need your own
copy of the game. This project is not affiliated with or endorsed by the
game's developer.

## How to run it

You need Windows 10/11 x64, a CPU with AVX2, a Direct3D 12 GPU with shader
model 6.6 and mesh shaders, Rust (the toolchain is pinned), the MSVC build
tools, and your own dump of the title.

```powershell
git clone https://github.com/timmmyyyyyyy/tall-vlctory
cd tall-vlctory
copy victory.example.toml victory.toml      # set [paths].game_dir to your own game dump
cargo build --locked --profile diag -p victory --features diagnostics
scripts\play.ps1 -Exe <path of your copy's executable>
```

Generated data is kept in the workspace's ignored `target/paths/` directory by default: translated shaders under `shaders/`, pipelines under `pipelines/`, audio under `audio/`, and persistent title data under `data/`. The game dump itself remains outside the repository. These locations are shared by debug, diag and release builds.

The launcher requests light device removal diagnostics (DRED) by default with
`-Build diag`. DRED requires `--features diagnostics`. For a release binary
built with that feature, request DRED with
`-Build release -More @{VICTORY_D3D12_DRED='light'}`.

`scripts\play.ps1 -Safe` leaves out the newest, faster ways; try it first when
something is wrong. `-RayTracing` turns the title's ray-traced indirect light on.

On Windows, compiling `victory` automatically downloads the complete
AMD FidelityFX SDK v2.4.0 `Kits/FidelityFX/signedbin` directory into
`target/paths/fidelityfx/signedbin`. Each binary is checked against its
pinned Git blob hash before it is installed; the SDK license is saved beside
it at `target/paths/fidelityfx/LICENSE.md`. No SDK binaries are committed
to the repository. The configured default already points to this folder.
Override `[paths].fidelityfx_dir` or `VICTORY_FIDELITYFX_DIR` only to use
another SDK installation. Set `VICTORY_SKIP_FIDELITYFX_DOWNLOAD=1` for an
offline build (the optional FSR 4K mode then needs an existing SDK folder).
Source: [AMD FidelityFX SDK v2.4.0 signed binaries](https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/tree/v2.4.0/Kits/FidelityFX/signedbin).

`scripts\play.ps1 -Exe <path> -Fsr4K quality` selects 2560×1440 input for
the retail 1.0.2.1 Series X 4K SDR profile. `balanced` selects 2258×1270
and `performance` selects 1920×1080. All three output 3840×2160. With
`victory run` directly, set `VICTORY_FSR_4K` to the preset name.
AMD's SDK offers FSR 4.1.2 for some cards only. Where it does not, the
newest FSR 3.1 it offers is used in its place and the log says so; its
picture differs from FSR 4's. Where it offers neither, the run stops
before the title starts and names the versions that were offered.
The log reports the provider at context creation and the actual input and
output sizes at the first successful temporal dispatch. The title profile
and PC FidelityFX bridge were ported from [DexNom/VIctory](https://github.com/DexNom/VIctory/commit/ab34a8b21477c94da2a6cf07249138e8bc84602e).

On a hybrid-graphics PC, the runtime and offline pipeline checks prefer a
high-performance adapter with Shader Model 6.6. The runtime logs its adapter
name, PCI vendor and device IDs, and dedicated VRAM. Set
`VICTORY_D3D12_ADAPTER` to a zero-based DXGI index or part of the adapter's
name to select it explicitly. With the launcher, pass
`-More @{VICTORY_D3D12_ADAPTER='NVIDIA'}`.

Before launching, run the unified preparation command once:

```powershell
target\diag\victory.exe prepare
```

`prepare` performs the offline work in one pass: translates every supported
shader into the persistent shader cache, and on DXR 1.1 hosts also analyzes
and caches safe native RayQuery variants separately from the portable software
translations. It pre-decodes supported XMA2 audio into the persistent audio
cache, builds the native graphics shader source catalog, and warms pipelines
recorded by earlier runs. Pass game/title directories
explicitly when they are not set in `victory.toml`; `--jobs N` controls worker
parallelism. The command is safe to rerun: existing content-addressed
translations and completed pipeline work are reused. It may take a while on
the first run, but you do not need to invoke the individual preparation
commands one by one.

`prepare` cannot pre-translate assets the current scanners or translators do
not recognize, nor pipelines the title has never recorded. Those remain
available through the runtime's lazy fallback paths. Run the title once with
pipeline recording is on by default, so a normal title run records
pipelines automatically. Set `VICTORY_PIPELINE_BOOK=0` only if you want to
disable recording. The native graphics source catalog is generated from
your own `shaders.rpf` under the configured cache directory; no game shader
files are stored in this repository. See
[docs/graphics-pso-native.md](docs/graphics/graphics-pso-native.md). An explicit
`VICTORY_NATIVE_SHADER_INDEX` can override the generated catalog.

Command-line options are available through `victory --help` and each
`VICTORY_...` switch is documented beside the code that reads it.

## Tests and ignored-test classification

Tests run by default. An individual test is skipped only when that test has an
explicit Rust `#[ignore]` attribute; there is no workspace-wide ignored state.

CI runs `cargo run -p xtask --locked -- ignored-tests` to audit only those
explicit `#[ignore]` attributes:

- `#[ignore = "good: ..."]` is reserved for deliberate opt-outs, such as the
  manual D3D12 probe and performance benchmark.
- Every other `#[ignore]` is counted as a bad ignore. Bad ignores fail this
  check because they prevent a test from running in the normal suite.
- An unclassified ignore is also bad. Remove the attribute to restore the test,
  or add a `good:` reason only when the test is intentionally excluded.

The report counts good ignored, bad ignored, and total ignored tests. Tests
without `#[ignore]` are not counted as ignored: they remain ordinary tests and
must run and pass under the normal workspace test commands.

## Why this is a shim

This project is evolving beyond a conventional compatibility layer that
translates every game operation while the game is running. The long-term goal
is to inspect the game's files ahead of launch, translate and convert everything
that can be handled offline, and save the results in a persistent, organized
cache under `target/paths/`.

When finished, the shim will primarily load and use those prepared native
artifacts instead of repeatedly translating the same work at runtime. Anything
that cannot be identified or translated ahead of time will still have a lazy
runtime fallback: it will be translated when first needed, saved to the cache,
and reused on later encounters. As the cache fills, fewer operations should
need live translation, reducing runtime work, thread pressure, and repeated
conversion.

The central `victory prepare` command is intended to run the available offline
translation and preparation stages before launching the game. New translators
should integrate with that command so preparation remains a single step.

## Credits

See [docs/attributions/credits.md](docs/attributions/credits.md) for the full attribution list.
## License

GPL-3.0-or-later. See [LICENSE](LICENSE) and [asset policy](docs/asset-policy.md).
