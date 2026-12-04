# Asset and test-data policy

VIctory has self-contained decoder tests plus optional real-stream and
independent-reference checks. The latter require locally supplied data and
are deliberately manual (`#[ignore]`), so a clean checkout's normal test run
does not fail merely because private game samples are absent.

## Generated reference test data

Real decoder inputs and independently prepared reference outputs are runtime
test dependencies, not repository fixtures. Keep them in the ignored,
relocatable workspace tree beneath `target/paths/`:

- `target/paths/bcpack/samples/`: real BCPack request streams consumed by
  `VICTORY_BCPACK_SAMPLES`.
- `target/paths/bcpack/cases/`: packed `.bc<n>` chunks and matching `.out`
  files consumed by `VICTORY_BCPACK_CASES`.

The tests use these locations by default. The corresponding environment
variables remain optional overrides for alternate datasets. Paths are resolved
from the crate's manifest location, not the process working directory, so
invoking tests from another directory does not change the default. Keep all
required files inside the appropriate directory so the complete `target/
tree can be moved without breaking the dataset layout.

BCPack's format tables are the decoder's required data. The decoder
loads the pinned tables from `crates/victory-formats/src/bcpack-tables.bin`
at compile time. The same exact, hash-pinned file is also staged at
`tests/fixtures/reference-data/bcpack/bcpack-tables.bin`. This source-tree
copy exists so the data is available before Cargo creates `target/` (notably
during clean CI builds). The `victory-formats` build script copies the staging
directory into `target/paths/bcpack/`; at runtime the target cache takes
priority when present, with the source-tree staging path as the fallback.
The normal BCPack test suite also materializes and verifies
`target/paths/bcpack/bcpack-tables.bin` for local diagnostics and reference
tooling. There is no `VICTORY_BCPACK_TABLES` runtime input.

## Portable pipeline recipes

`tests/fixtures/pso/pso_recipes.bin` is the empty, versioned schema seed for
the runtime recipe database at `target/paths/pso/pso_recipes.bin`. Runtime
recording appends pipeline keys, shader-stage/hash references, and portable
graphics state; it never writes shader containers or driver-compiled PSOs into
this database. Shader containers remain in the existing
`target/paths/pipelines/known-shaders.bin` sidecar. On first use, existing
`known-pipelines.bin` records are migrated into the recipe database without
deleting or replacing either legacy sidecar. Preparation reads the recipe
database and resolves shader hashes through the shader sidecar.

The staged table file is not a separate or modified dataset: asset policy
allows only this exact binary at these two paths, pinned to the same Git blob
hash. One additional binary is permitted at
`tests/fixtures/pso/pso_recipes.bin`, but only when it passes the strict
versioned recipe-schema validator. Its records contain pipeline keys, shader
stage/hash references, and portable graphics state; they contain no shader
containers, translated bytecode, driver cache, or game assets. The runtime
cache is seeded from this fixture only when no populated database already
exists. Other binary fixtures remain disallowed. Files generated beneath
`/target/` remain ignored and may never be committed.

## Not supplied or committed

The project owner will not provide or commit major proprietary game files.
In particular, this does not permit a full game dump, executable, or large
game archives such as `shaders.rpf`. Users provide their own game installation
or dump outside the repository when runtime testing requires it.

This distinction is intentional: VIctory needs some real, small input samples
to develop and verify its decoders, but it does not need—and must not contain—
the game's large source archives or executable.

## Generated output and game paths

Generated caches default to the ignored workspace directory `target/paths/`:
translated shaders in `shaders/`, host pipelines in `pipelines/`, decoded
audio in `audio/`, other caches in `cache_dir`, and persistent title data
in `data/`. These locations can be overridden in `victory.toml` or with the
corresponding `VICTORY_*_DIR` environment variables.

The configured game directory and major game inputs remain outside the
repository. Runtime-generated output may live below the ignored `target/`
directory; it must not be committed.

## Enforcement

1. `.gitignore` ignores `/target/`, where workspace-local generated data
   lives.
2. `cargo xtask policy` (also run by the pre-commit hook) checks tracked and
   untracked repository files. Generated reference datasets belong under the
   ignored `target/paths/` tree; no binary fixture exception exists in source.
3. Files beneath any `target/` directory are rejected if force-added.
4. Tests that consume real reference datasets read their paths from the
   documented environment variables. The data must be supplied for those
   tests to run; a missing dataset is not a decoder pass and must not be
   silently classified as a successful test.

If a major proprietary game file is accidentally committed, remove it from
history and coordinate a clean re-clone as appropriate.
