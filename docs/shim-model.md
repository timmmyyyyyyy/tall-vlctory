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
- on DXR 1.1 hosts, analyzing BVH shaders for safe native RayQuery lifting
  and storing successful, blocked, and no-BVH outcomes in a separate
  separate optional HWRT cache namespace; this keeps the software shader cache portable;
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

On a DXR 1.1 host, preparation also evaluates the native RayQuery path for each
shader. A proven HWRT translation is persisted separately from the portable
SWRT translation; a shader with no BVH work or an unliftable BVH shader gets a
small cached result too, so gameplay does not repeat the same analysis. At
runtime, the native variant is selected only when every required root
acceleration structure resolves to a ready, opaque native TLAS and the
pipeline's root bindings are compatible. Otherwise the software path remains
available. Validation mode deliberately bypasses both shader caches.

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

## Evidence: why runtime work must move out of gameplay

This section separates measured implementation evidence from observed gameplay
symptoms and architectural conclusions. It is not a claim that every reported
symptom has already been isolated with a controlled benchmark.

### Direct implementation evidence: first-use pipeline stalls

The current host-pipeline builder documents a concrete failure mode in
`crates/victory-gpu/src/pipeline/make.rs`:

- Translating a shader and compiling its host pipeline can take milliseconds
  to seconds. The source records approximately 0.4 seconds for structurising
  the largest compute programs and up to 3.4 seconds for some driver compiles.
- The title's first world frame was observed to request more than 1,200 new
  pipelines.
- Building those pipelines on the title's recording threads made that frame
  take more than 30 seconds, after which the GPU watchdog ended the run.
- The implementation was changed to queue pipeline construction on workers,
  with a per-frame wait budget. The documented default budget is half a
  second; work still not ready after the budget can cause its draw or dispatch
  to be dropped.
- The source also records that first-world-frame screen passes used to be
  dropped behind the pipeline backlog, leaving the world without lamps and
  diffuse light for the rest of that run.

This is direct source-level evidence that first-use shader/PSO work was capable
of overwhelming gameplay-time execution. Moving construction to workers
prevents the title's recording threads from doing all of that work inline, but
it does not make the work disappear. A worker queue can still saturate the
available CPU, and a wait budget can turn a long compile into a missing draw
rather than a long stall.

### Reported workload and visible symptoms

The following are user-reported observations from testing and gameplay footage;
they are retained here as investigation evidence, not presented as independently
reproduced benchmark results:

- A workload of roughly 86,000 shaders is being encountered by the title.
  When those shaders are first translated during gameplay, translation and
  subsequent host-driver compilation compete with the game for CPU time.
- Thread saturation and high latency are reported on lower-thread-count
  consumer systems, while footage from much higher-thread-count/server-grade
  systems appears to run substantially more smoothly. This comparison is
  suggestive, but footage alone does not isolate CPU thread count from GPU,
  memory, clocks, settings, cache state, build, or capture conditions.
- New pipeline encounters correlate with visible world-detail instability,
  including trees fading in and out. The pipeline builder's documented
  late-pipeline draw dropping is a plausible mechanism for missing or
  temporarily absent rendering, but the exact tree symptom still needs a
  captured pipeline key, readiness timeline, draw-drop record, and frame
  comparison before it can be called proven.
- The reported ray-tracing path performs software BVH traversal/intersection
  through translated shader work on ordinary GPU execution resources when
  dedicated hardware ray tracing is not being used. That can add GPU work and
  must be measured separately from CPU shader translation and PSO creation.

### What the source proves about the ray path

The current ray-tracing implementation is not evidence of a complete native
DXR replacement. The audited path translates the title's BVH builder and
traversal programs and lowers its ray-intersection instruction into host DXIL.
The source audit explicitly distinguishes this from a full DXR ray-generation,
miss, hit, and acceleration-structure pipeline. It also records measured GPU
costs for the title's ray-tracing dispatches in a captured run.

Therefore, the engineering target is not to claim that every ray workload can
be converted to DXR automatically. It is to:
1. identify which title ray workloads can be represented correctly by native
   DXR/RayQuery and use hardware acceleration where the host and workload
   support it;
2. retain the software path for unsupported or incompatible cases;
3. benchmark both paths on the same scene, frame, GPU, and settings; and
4. keep shader translation and PSO construction out of the gameplay critical
   path regardless of which ray path is selected.

### Why a worker pool is not the final solution

Asynchronous construction is an important safety improvement, but it is not
the end state. If a title discovers tens of thousands of shaders and pipelines
only while playing, workers merely move the backlog away from the title thread.
On a CPU with fewer available cores, that backlog can still consume the
capacity needed by game logic, streaming, command recording, audio, and the
operating system. A wait budget can also expose incomplete work as dropped
draws or delayed visual content.

The required progression is:

```text
scan title data and recorded observations
                |
                v
translate shaders before launch
                |
                v
build / warm known host pipelines before launch
                |
                v
persist validated, versioned cache entries
                |
                v
load and reuse during gameplay
                |
                v
lazy live translation / PSO creation only on a true miss
                |
                v
record the miss and feed it into the next prepare pass
```

The target is not to remove all runtime threads or to promise identical
performance on every CPU. It is to stop spending gameplay-time CPU capacity
repeating deterministic compatibility work that could have been prepared and
cached. The remaining runtime workers should service genuinely dynamic work,
unseen content, and host API requirements.

### How to turn the reported symptoms into reproducible proof

A useful evidence capture must correlate these measurements on the same run:

- total shader requests, unique shader hashes, translation cache hits/misses,
  translation duration, and live translations per frame;
- pipeline requests, unique pipeline keys, cache hits, worker queue depth,
  compile duration, wait-budget expirations, and dropped draws/dispatches;
- CPU utilization per logical processor, runnable/ready time, worker count,
  and game-thread/recording-thread waits;
- frame-time percentiles and the exact frames where new shaders or pipelines
  appear;
- ray dispatch counts, GPU timestamps, and whether the native DXR or software
  path executed;
- visual captures around the first appearance of affected trees or other
  streamed world detail.

Compare a cold run, a fully prepared warm run, and a run with the relevant
pipeline cache removed. Keep game build, VIctory build, driver, GPU, CPU,
memory configuration, resolution, settings, and route identical. This will
show whether preparation reduces live work and whether the reductions remove
the observed latency and visual instability.

Until that controlled capture exists, the 86,000-shader count, consumer/server
footage comparison, and tree fade correlation should remain labelled as
reported observations. The first-world-frame pipeline backlog, long compile
times, wait-budget behavior, and dropped screen passes are already documented
in the implementation source.

### Hardware boundary for the unprepared live-translation workload

The project's current working expectation, based on the reported gameplay
comparisons, is that **leaving the large shader and pipeline workload to be
translated live is only plausibly tolerable on an exceptionally high-end
workstation/server-class system**. The reference class identified by the
project's testing observations is approximately:

- an NVIDIA RTX 6000 PRO-class GPU;
- 256 GB of DDR5 system memory; and
- a CPU platform exposing more than 80 hardware threads.

This is a reference-class description of the reported high-end footage and
hardware, not a validated minimum specification, a guarantee of smooth
performance, or a claim that those three component specifications alone cause
the result. In particular, system-memory capacity is not a substitute for CPU
throughput, and hardware-thread count is not the same thing as physical-core
count or sustained per-core performance.

**For consumer systems below that reference class, the project should treat
unprepared, high-volume live shader translation and first-use pipeline creation
as an unsuitable operating mode.** The reported lower-thread-count consumer
systems exhibit severe latency/thread saturation when new shaders and
pipelines are encountered. The engineering assumption should therefore be
that such systems need a substantially warmed/prepared cache before gameplay;
they should not be expected to absorb the entire cold translation workload
while also running the game smoothly.

This is deliberately a statement about the *live-translation mode*, not a
claim that VIctory itself can never run on consumer hardware. The purpose of
offline preparation is precisely to make consumer-class systems viable by
paying deterministic translation and conversion costs ahead of time, then
reusing the results. A prepared consumer run and a cold run that translates
everything live are different operating conditions and must not be conflated.

The current observations do **not** establish a universal hard cutoff at 80
threads, nor prove that every machine below the reference class will fail.
The repository has not yet published a controlled hardware matrix that holds
the title build, VIctory build, GPU driver, game route, settings, cache state,
and capture method constant. Until that exists, document this as the project's
reported operating expectation and validate it with repeatable cold-cache and
warm-cache tests across workstation and consumer CPUs.

The acceptance target is consequently not "buy a server CPU to run VIctory."
It is: **a consumer system should not need server-grade thread count to run a
prepared title**, because the expensive deterministic compatibility work
should already be translated, validated, cached, and ready before launch.

### Compatibility-fork live-translation limitation on consumer hardware

This project makes a specific distinction between a compatibility fork that
relies on discovering and translating large amounts of shader and pipeline
work during gameplay, and an offline-first shim that prepares and retains that
work before launch.

**Project position:** conventional forks that leave the title's large
first-use shader translation and host-pipeline compilation workload on the
gameplay path are not a practical solution for lower-end or lower-thread-count
consumer hardware at this workload scale. They may launch, render some content,
or run acceptably on unusually powerful workstation/server systems, but that
does not demonstrate that the same cold live-translation design is viable on
ordinary consumer machines. As new shaders and pipelines are encountered,
the translation/compilation backlog competes with the game for limited CPU
capacity and can manifest as thread saturation, severe latency, delayed
rendering, or missing/unstable world detail.

This is a statement about the conventional **live-translation architecture**
and the observed workload, not a claim that every fork, every title, or every
consumer PC is mathematically guaranteed never to run. Different forks may
have different implementations, cache coverage, translation costs, and
hardware requirements. A universal "never works" claim would require a
controlled comparison across those implementations and systems.

People reviewing or questioning this conclusion can request the project's
supporting evidence. **The developer can provide proof material**, including
the relevant VIctory logs, source locations describing first-use pipeline
costs and backlog behavior, gameplay captures showing the reported symptoms,
and hardware/run details. The documented source evidence already includes
the first-world-frame pipeline backlog, long host compilation times, wait
budget, and dropped screen passes described above. User-reported consumer
versus workstation footage and the approximately 86,000-shader workload are
identified separately as observations pending a controlled benchmark matrix.

### Memory footprint is a separate advantage to measure

The project also reports unusually low system-RAM usage for its current
runtime workload. This matters because it is evidence that the shim does not
need to keep the entire title, all translated data, or every prepared artifact
resident in system memory at once. Durable preparation caches can live on
storage; runtime should load and retain the working set it actually needs.

Low RAM use does not, by itself, prove low CPU cost or good frame times. It
must be reported separately from translation throughput, pipeline queue
depth, CPU utilization, and frame latency. To make the memory claim
reproducible, captures should record VIctory process working set/private bytes,
commit size, peak RAM, and system available memory during the same cold and
prepared runs. Do not confuse a small resident working set with a small
persistent on-disk cache, or with total system memory use by the game and
other processes.
