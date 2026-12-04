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
- `target/paths/xma/streams/`: `.xma` streams and matching `.ctx` context
  words consumed by `VICTORY_XMA_STREAMS`.
- `target/paths/xma/reference/`: reference `.xmadata` inputs and `.ref`
  decoded PCM consumed by `VICTORY_XMA_REFERENCE`.

The tests use these locations by default. The corresponding environment
variables remain optional overrides for alternate datasets. Paths are resolved
from the crate's manifest location, not the process working directory, so
invoking tests from another directory does not change the default. Keep all
required files inside the appropriate directory so the complete `target/
tree can be moved without breaking the dataset layout.

BCPack's format tables are not an external fixture: the decoder loads the
pinned built-in tables from `crates/victory-formats/src/bcpack-tables.bin`.
The normal BCPack test suite also materializes and verifies a copy at
`target/paths/bcpack/bcpack-tables.bin` for local diagnostics and reference
tooling. There is no `VICTORY_BCPACK_TABLES` runtime input.

These files must not be committed. `/target/` is ignored, and the repository
policy rejects force-added files beneath any `target/` directory. No binary
fixture allowance exists in the source tree.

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
