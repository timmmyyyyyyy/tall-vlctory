# Offline preparation is the central translator entry point

All offline translation, conversion, extraction, and cache-generation work that
should happen before launching the game **must be orchestrated by
`victory prepare`**.

The purpose of this rule is to give users one predictable preparation command,
rather than requiring them to discover and run a growing list of individual
commands. A new translator is not fully integrated merely because its
standalone CLI command works: it must also be included in the central
preparation pipeline.

## Required integration for every new translator

When adding a translator, decoder, converter, asset extractor, or other
pre-launch preparation function:

1. **Implement the translation function** in the appropriate crate/module.
   Keep the operation reusable so it can be called both by the preparation
   orchestrator and, where appropriate, by a focused standalone diagnostic
   command.
2. **Wire it into `apps/victory/src/prepare.rs`.** Add a clearly named stage
   to `prepare::run` and invoke the new function using the configured game
   roots and shared cache paths. Do not make users run a separate command for
   this work.
3. **Use the shared `target/paths/` cache layout.** Store generated outputs
   under the appropriate configured/shared cache directory. Do not write
   generated artifacts into the source tree or game directory.
4. **Make it incremental and safe to rerun.** Reuse valid cached outputs,
   detect stale or invalid entries, and regenerate only what is missing or
   invalid. Use stable content-based keys where the input format permits it.
5. **Preserve lazy runtime fallback.** Offline preparation is an optimization,
   not a compatibility requirement. If an asset is unsupported, absent, or
   not yet translated, the runtime must retain its existing on-demand
   translation/conversion path and persist successful results when supported.
6. **Report progress and failures.** Give the stage a useful progress label
   and report per-asset failures without silently treating failed translations
   as completed. A recoverable asset failure should not prevent unrelated
   translators from processing other assets; fatal configuration or I/O
   failures should still be surfaced.
7. **Add tests.** Cover the translator itself, cache hit/miss and invalidation
   behavior, and the preparation integration so the new stage cannot
   accidentally be omitted.

### Native RayQuery preparation

The shader preparation stage must also warm the optional native RayQuery
translation on DXR 1.1 hosts. Keep those artifacts in a separate cache
namespace from portable SWRT shader entries. Cache all three outcomes:
translated HWRT, no BVH work, and BVH work that cannot be proven safe to lift.
The runtime must still fall back to SWRT for a cache miss, unsupported host,
unready/non-opaque TLAS, incompatible root bindings, or a blocked translation.
Validation mode must bypass cached DXIL and validate both available forms.

## Central command contract

The user-facing pre-launch workflow should remain:

```powershell
target\diag\victory.exe prepare
```

Optional shared controls, such as `--jobs`, should be applied consistently
across stages where supported. If a stage needs a specific option, prefer
deriving it from the central configuration or adding a documented option to
`prepare`; do not require a separate command for normal preparation.

Standalone commands may remain available for debugging, testing, or manually
rebuilding one cache. They are **supplementary** and must not be the only way
to run a normal offline translation stage.

## Adding a stage checklist

Before considering a new translator complete, verify all of the following:

- [ ] The translator is called by `prepare::run`.
- [ ] It processes the configured game/title roots.
- [ ] Its outputs are written to the shared cache paths.
- [ ] Existing valid outputs are reused; corrupt/stale outputs are repaired.
- [ ] Runtime lazy fallback still handles assets missed by offline scanning.
- [ ] Progress and failures are visible to the user.
- [ ] Unit/integration tests cover the new stage and cache behavior.
- [ ] The README and relevant format documentation describe any user-visible
      configuration or limitations.

**Maintenance rule:** whenever a new pre-launch translator or conversion
function is introduced, update `apps/victory/src/prepare.rs` and this
documentation in the same change. Do not leave the new function as an
unconnected standalone command.
