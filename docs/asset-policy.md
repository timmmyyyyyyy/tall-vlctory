# Asset and test-data policy

VIctory needs real, representative input data to validate format decoders and
compare their output with independent reference implementations. Synthetic
tests alone are not enough. Multiple small files may be required for one test
suite; BCPack samples and reference tables, XMA stream samples, and matching
reference PCM outputs are examples of legitimate test inputs.

## Allowed test data

Small, purpose-specific reference datasets may be committed under
`tests/fixtures/reference-data/`. This includes binary samples and reference
outputs that tests consume through environment variables, including:

- BCPack compressed sample streams in the directory named by
  `VICTORY_BCPACK_SAMPLES`, plus the table file named by
  `VICTORY_BCPACK_TABLES` and case data named by `VICTORY_BCPACK_CASES`;
- XMA `.xma` stream samples in the directory named by
  `VICTORY_XMA_STREAMS`, plus matching `.ref` decoded-PCM reference files
  in the directory named by `VICTORY_XMA_REFERENCE`;
- other small, independently prepared format samples needed to exercise a
  decoder against real input.

The environment variables may point into this repository's
`tests/fixtures/reference-data/` directory. These are separate datasets:
one suite may need multiple sample files, reference tables, test-case data,
and expected decoder output. They are not interchangeable with the built-in
format constants or synthetic test inputs.

Keep these files limited to what the tests need. The repository policy checker
allows files in this directory up to 8 MiB each and only permits the specific
test-data extensions `.bc`, `.bcpack`, `.xma`, `.ref`, `.bin`, `.dat`,
and `.pcm`. This is a narrow fixture allowance, not a general binary-file
allowance. Document each dataset's purpose and the test/environment variable
that consumes it.

The built-in BCPack format tables at
`crates/victory-formats/src/bcpack-tables.bin` remain an allowed runtime
format dependency. They are format tables required by the decoder, not a
replacement for real sample streams in the reference tests.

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
   untracked repository files. The reference-data directory is a narrowly
   scoped exception with an 8 MiB per-file limit and an explicit extension
   allowlist. Other files remain subject to the normal source-file allowlist,
   text/binary checks, size limits, and embedded-data checks.
3. Files beneath any `target/` directory are rejected if force-added.
4. Tests that consume real reference datasets read their paths from the
   documented environment variables. The data must be supplied for those
   tests to run; a missing dataset is not a decoder pass and must not be
   silently classified as a successful test.

If a major proprietary game file is accidentally committed, remove it from
history and coordinate a clean re-clone as appropriate.
