# The VIctory shim: prepare once, reuse continuously

## The idea

VIctory is being built as an **offline-first compatibility shim**. Instead of doing
the same expensive translation, decoding, conversion, or discovery work every time
the game asks for something, the shim progressively learns how to prepare that
work ahead of time, stores the result, and reuses it.

The long-term target is to cover as much of the title as possible:

1. Find the work in the game files during preparation.
2. Convert or translate it into the form the Windows host runtime needs.
3. Store the result in a persistent cache under the workspace's ignored
   `target/paths/` tree.
4. Load and use that prepared result during gameplay.
5. If preparation did not find or could not handle something, use a **lazy live
   fallback** the first time the game needs it.
6. Save a successful fallback result so later requests can use the cached result.

As coverage grows, the fallback path should become the exception rather than the
normal path. The game should increasingly spend its time using already-prepared
artifacts instead of asking runtime workers to translate or convert them while a
frame is being produced.

This is an incremental architecture, not a claim that every game asset and every
runtime operation is already precomputed. The supported preparation stages and
their current limits are described below and in the linked implementation docs.

## What "keep everything" means

"Keep everything" means **retain reusable prepared results**, not copy the entire
game into RAM and not duplicate the original game dump.

- Original game files remain the user's source inputs.
- Prepared and generated artifacts live in the shared workspace cache, by default
  under `target/paths/`.
- Cache entries survive normal process exits and are reused by later runs and
  build profiles.
- A cache entry must be safe to reuse: its identity must correspond to the input
  and relevant translation/conversion version or settings. Stale or invalid
  results must be rebuilt rather than trusted.
- The cache is an optimization. Missing, unsupported, or invalid entries must
  not make an otherwise-supported game operation impossible; the runtime can
  fall back to doing the work live.

The main cache areas currently include:

| Cache area | Purpose |
|---|---|
| `target/paths/shaders/` | translated host shader artifacts |
| `target/paths/pipelines/` | host pipeline state and recorded pipeline data |
| `target/paths/audio/` | pre-decoded audio |
| `target/paths/data/` | persistent title data |

These paths are shared across debug, diag, and release builds. See
[the asset policy](asset-policy.md) for the workspace path rules.

## The lifecycle

### 1. Discover and prepare before launch

The central command is:

```powershell
target\diag\victory.exe prepare
```

Preparation is the single orchestrated entry point. It should grow whenever a
new offline translator, decoder, converter, extractor, or cache builder is
added. Users should not need to remember a separate command for each subsystem.

The current preparation flow includes:

- translating supported shaders found by the shader/container scanners;
- pre-decoding supported XMA2 audio into the audio cache;
- building the native graphics shader source catalog from the user's game data;
- warming host graphics pipelines recorded by earlier runs.

Preparation is incremental and safe to repeat: valid existing results are
reused, and work that is missing or needs repair is processed again. The first
pass can be expensive; later passes should mostly validate and reuse what is
already present.

Preparation cannot discover everything. Some data is generated dynamically,
some formats are not yet recognized, and some pipelines are not known until the
title actually creates them. Those cases are expected and are handled by the
runtime fallback model.

See [offline preparation](offline-preparation.md) for the integration contract
that every new preparation stage must follow.

### 2. Load prepared results during gameplay

At runtime, the shim should check the persistent cache before doing expensive
work again. A cache hit means the already-translated or converted artifact can
be loaded or reused instead of repeating the operation.

For graphics, the title can create pipelines from shader bytes that originated
in an executable, an archive, or memory. Offline translation of files is useful
warm-up, but it cannot guarantee that every runtime shader instance will match
a discovered file. The runtime therefore still has a shader translation path
when the title creates a pipeline. Successful translations are cached and can
be reused when the same content is encountered again.

Pipeline recording also learns from actual gameplay. Recording is enabled by
default; the title's observed pipelines can then be used by later preparation
runs to warm the host pipeline cache. Set `VICTORY_PIPELINE_BOOK=0` only to
disable that recording.

### 3. Use lazy live fallback only for misses

A fallback is not a second normal pipeline that should run for every request.
It is the safety net for a cache miss or an item the offline pass could not
prepare.

A typical miss follows this pattern:

```text
game requests an asset / shader / pipeline
                 |
                 v
          look for cached result
             /       \
          found      missing
            |           |
            v           v
       use cached    translate / convert live
       artifact          |
                         v
                  validate and cache
                         |
                         v
                  use the result
```

A successful fallback should close the gap for future runs. If it cannot safely
produce a result, it must report the failure and use the existing supported
error/fallback behavior; it must not publish a partial artifact as a valid
cache hit.

## Why this reduces thread pressure and frame-time spikes

Live translation and conversion compete with the game for CPU time. They can
also create bursts of worker activity, allocations, synchronization, and
filesystem work at exactly the moment the game is trying to submit or render a
frame.

Moving reusable work before launch changes when that cost is paid:

- **Less work on the critical path:** prepared artifacts are loaded rather than
  translated during gameplay.
- **Fewer runtime jobs:** cache hits do not need to enqueue the same conversion
  again.
- **Less repeated CPU work:** one successful conversion can serve many later
  requests and later launches.
- **Less bursty worker demand:** the runtime has fewer reasons to start or feed
  large batches of translation work while the title is active.
- **More predictable frame times:** removing avoidable work from frame-time
  sensitive paths can reduce stalls and contention.

The objective is to eliminate avoidable runtime thread saturation and the
latency caused by doing preparation work during gameplay. It does **not** mean
that VIctory will have no threads, no synchronization, or zero latency. The
game, D3D12 driver, GPU queues, I/O, genuinely dynamic work, and first-time
fallback misses still require runtime activity. The design goal is that these
threads perform the work that must happen live, not repeatedly redo work that
could have been prepared and retained.

## How the architecture is expected to grow

The rule for new reusable work is simple:

> If an operation can be performed safely before launch, it should become a
> preparation stage, write a reusable cache result, and retain a lazy runtime
> fallback for anything preparation misses.

That applies progressively to more than shaders. Candidate coverage includes
additional shader/container forms, textures and other GPU resources, audio
formats, graphics pipeline state, and other deterministic game-data conversions.
Each area should be added only with a correct format implementation, cache
identity/invalidation, progress reporting, and tests.

A new stage is not complete just because a standalone command works. It must
also be wired into `victory prepare`, use the shared cache layout, reuse valid
results, repair invalid ones, and preserve the runtime fallback. See the
[preparation integration checklist](offline-preparation.md).

## Current implementation versus the end goal

The end goal is broad coverage and fallback-only live conversion. The current
implementation is a growing subset:

- Shader translation is available both through offline scanning/preparation
  and through runtime pipeline creation.
- Audio preparation currently covers supported XMA2 inputs; unsupported
  containers/codecs remain outside that coverage until implemented.
- Native shader catalog generation and pipeline warming are part of the
  preparation workflow, while pipelines not yet observed still need runtime
  discovery/creation.
- Runtime D3D12 work, title execution, resource management, synchronization,
  and genuinely dynamic operations remain live by nature.

Do not interpret a successful `prepare` run as proof that every asset in the
game has been converted. The important property is that preparation and runtime
share the same durable caches, so coverage can expand without changing the
overall model.

## Related documentation

- [Architecture overview](architecture.md)
- [Offline preparation requirements](offline-preparation.md)
- [GPU memory placement](gpu-memory-placement.md)
- [Pipeline replay and recording](replay.md)
- [Asset and cache path policy](asset-policy.md)
