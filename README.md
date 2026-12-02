# VIctory on a 9070xt 

A fork of belobugs vlctory fork that adds my own improvements to memory allocation and some other improvements i might find in other vlctory forks credit where credit is due, most of the changes are my own work  , a compatibility layer
that runs an Xbox Series s|x title on Windows from files the user supplies.

## The goal

**A stable 30 fps  with and without  ray tracing,  as
   close to 33.3ms frames as possible **, on an AMD RX 9070xt 16gb first and on PCs with 16gb-6gb  vram (with hopes for 3-6gb cards
being supported at lower render distances with 8gb sys ram being the traget for these lower vram cards) 
64-16gb of sys RAM. (with hopes to run on 8gb sys ram on a reduced render distance ) 


**This repository contains no game files, code or assets.** You need your own
copy of the game. This project is not affiliated with or endorsed by the
game's developer.

## How to run it

You need Windows 10/11 x64, a CPU with AVX2, a Direct3D 12 GPU with shader
model 6.6 and mesh shaders, Rust (the toolchain is pinned), the MSVC build
tools, and your own dump of the title.

```powershell
git clone https://github.com/timmmyyyyyyy/tall-vlctory
cd tall-vlctory
copy victory.example.toml victory.toml      # then set your paths, outside this folder
cargo build --locked --profile diag -p victory --features diagnostics
scripts\play.ps1 -Exe <path of your copy's executable>
```

The launcher requests light device removal diagnostics (DRED) by default with
`-Build diag`. DRED requires `--features diagnostics`. For a release binary
built with that feature, request DRED with
`-Build release -More @{VICTORY_D3D12_DRED='light'}`.

`scripts\play.ps1 -Safe` leaves out the newest, faster ways; try it first when
something is wrong. `-RayTracing` turns the title's ray-traced indirect light on.

For PC FSR 4.1.2, set `[paths].fidelityfx_dir` in `victory.toml` or
`VICTORY_FIDELITYFX_DIR` to the folder containing AMD's signed
`amd_fidelityfx_upscaler_dx12.dll`. Use the DirectX 12 upscaler in
`Kits/FidelityFX/signedbin`. [AMD FSR SDK 2.4.0](https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/tree/v2.4.0/Kits/FidelityFX/signedbin)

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
shader into the persistent shader cache, pre-decodes supported XMA2 audio into
the persistent audio cache, builds the native graphics shader source catalog,
and warms pipelines recorded by earlier runs. Pass game/title directories
explicitly when they are not set in `victory.toml`; `--jobs N` controls worker
parallelism. The command is safe to rerun: existing content-addressed
translations and completed pipeline work are reused. It may take a while on
the first run, but you do not need to invoke the individual preparation
commands one by one.

`prepare` cannot pre-translate assets the current scanners or translators do
not recognize, nor pipelines the title has never recorded. Those remain
available through the runtime's lazy fallback paths. Run the title once with
pipeline recording enabled before expecting `warm --used` to have a list of
pipelines to prebuild. The native graphics source catalog is generated from
your own `shaders.rpf` under the configured cache directory; no game shader
files are stored in this repository. See
[docs/graphics-pso-native.md](docs/graphics/graphics-pso-native.md). An explicit
`VICTORY_NATIVE_SHADER_INDEX` can override the generated catalog.

Command-line options are available through `victory --help` and each
`VICTORY_...` switch is documented beside the code that reads it.

## What is different here

This fork has several host/GPU fast paths and diagnostics that address the
CPU/GPU synchronization costs described in
[docs/findings.md](docs/findings.md). **The measurements there are historical
measurements from one RX 7900 XTX system (2026-11-23 to 2026-11-25), not
benchmarks for every GPU or a promise of current performance.** Some paths
are opt-in, and their defaults differ; the switches below are noted so this
list does not imply that every optimization is always active.

- **Deferred command-list translation** (`VICTORY_THIN=1`): records supported
  list calls on the title's threads and translates them on a worker pool
  (eight workers by default). This path is opt-in.
- **Submission preparation and joining**: submission work can be prepared on
  our own thread (`VICTORY_SEND_OWN`, on by default), and list work can be
  joined in parts (`VICTORY_JOIN_PARTS`; the default is one part, so joining
  is not enabled by default). The old `VICTORY_ASYNC_SUBMIT` name is not the
  current switch.
- **Shader-write read-back**: the relay and landing paths bring shader-written
  data back to title memory, with landing work handled by worker threads.
  Relay stages are selected with `VICTORY_RELAY` and are off by default;
  `VICTORY_LAND` is on by default when its required safety paths are
  available.
- **GPU-side buffer operations** (`VICTORY_CARD_STEPS`): supported fills and
  copies can be performed on the GPU rather than waiting to perform them on
  the CPU. This path is opt-in.
- **Cheaper title-write tracking**: the write-watch/guard path avoids repeatedly
  opening and resetting guards for unchanged memory, and checks relevant
  title-code write sites before they store.
- **Texture uploads and read-back**: texture upload visibility is coordinated
  with completion, and shader-written textures that the title's CPU needs
  (such as the ocean displacement data) can be brought back to title memory.
  This read-back is the fix credited to fxceless/Geckomacabre. The earlier
  device-loss report was associated with a texture being exposed before its
  upload completed; the findings document records that the issue stopped
  appearing in later sessions, but does not establish a definitive fix or
  prove it cannot recur.
- **Frame recording and replay**: captures a frame's D3D12 work for repeatable
  experiments, per-pass timing, and shader-variant comparisons. See
  [docs/replay.md](docs/replay.md).

See the findings document for the test conditions, measurements, known
limitations, and experiments that did not help. These results should be read
as observations from the recorded test setup, not universal claims.

## Credits

This is a tree of other people's work with more on top. The history is kept, and
commits taken from elsewhere name the commit and its author.

- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and its
  contributors: the loader, the runtime services, the Direct3D 12 back end and
  the shader recompiler.
- **[fxceless/victory-fork](https://github.com/fxceless/victory-fork)**: the fork
  this one started from, and the people whose pull requests it carries.
- **[DexNom/VIctory](https://github.com/DexNom/VIctory)**: ray tracing fixes,
  cube gradients, sparse textures.
- **[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD)**:
  the ambient light idea, pipeline workers, and work by romainhedouin.
- **Antonin Michel (@AntoninMichelq), [VIctory-forkAMD commit
  `5f8eb3aba131`](https://github.com/AntoninMichelq/VIctory-forkAMD/commit/5f8eb3aba131)**:
  the compute-stage constant-buffer and reused descriptor-slot metadata fix,
  adapted here for this fork's descriptor metadata layout.
- **[FQY55kai/ZJOU-VICTORY](https://github.com/FQY55kai/ZJOU-VICTORY)**.
- **[myokex/victory-amd](https://github.com/myokex/victory-amd)**: the guard over
  every view of a page (with Spexivus, joroyt and tightfall), and Joshua Odom's
  reads into title memory.
- **Geckomacabre** and **cxy0072019-sketch**: the texture read-back.
- **[XCL](https://github.com/ivall/xcl)** (GPL-2.0-only) was read for how the same
  title behaves under another layer; no code of it is here.
- This fork's changes were made with [Claude Code](https://claude.com/claude-code).

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE); the one file that is not
covered is named in [docs/asset-policy.md](docs/asset-policy.md).
