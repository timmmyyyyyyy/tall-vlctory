# Native graphics PSO deserialization (device slot 0x1c8)

This is the Tall VIctory implementation of Xbox's native graphics pipeline
cache deserializer. The reference is
[ProjectLeonida/mandy PR #1592](https://github.com/ProjectLeonida/mandy/pull/1592),
using immutable source commit
`817b4be0b9dbea4045a0a07470bd01f109fe3d67`. The measured description,
state-B decoder, 0x43/HASH association and seven-stage planner are adapted
from that work. The implementation here follows Tall's existing DXBC-to-host
DXIL and D3D12 PSO path rather than Mandy's Vulkan/SPIR-V path.

## What slot 0x1c8 receives

The descriptor is 0x108 bytes:

| Offset | Contents |
|---|---|
| `+0x00` | Xbox root-signature pointer |
| `+0x08` | State blob A pointer and 64-bit byte count |
| `+0x18` | State blob B pointer and 64-bit byte count |
| `+0x28` | Seven 0x20-byte stage blocks; each has a code pair and a records pair |

State blob B carries render-target formats, sample mask, depth/stencil format,
topology type, sample count, and an input-element list. Each element is a
length-prefixed NUL-terminated semantic name followed by six 32-bit fields.

A stage's records can contain a 4-byte-aligned `0x43` record followed by the
16-byte digest stored in the source DXBC container's `HASH` part at bytes
`[4..20]`. This digest is the preferred source identity. The code pair is
also considered when no known HASH record resolves.

Tall validates the complete descriptor and every pointer/size pair using its
safe-copy path. Invalid pairs, truncated state blobs, conflicting HASH records,
unsupported stages, and duplicate stage assignments fail closed. The host
does not receive the raw Xbox native code as D3D12 bytecode.

## Source-shader catalog

The slot needs the original DXBC containers because Tall's host pipeline
builder translates the container's DXIL/ACCC data, signatures, and resource
metadata before making a host PSO. The runtime therefore prepares a local
catalog from the user's own `shaders.rpf` archive:

1. Before title code executes, `apps/victory/src/native_pso.rs` searches the
   executable directory and configured `[paths].game_dir` for
   `shaders.rpf`.
2. The scanner follows Mandy's measured entry layout (printable name, NUL,
   kind, stored length, ID, repeated stored length, unpacked length, raw
   DEFLATE payload). It checks sizes, inflates within limits, and validates
   each DXBC container.
3. Containers with a native FSSM program and a usable `HASH` part are stored
   under the configured cache directory, not in the repository.
4. The cache contains:
   - `native_hashes.txt`: `# native_pso_hashes 1`, then
     `<32 hex HASH bytes>\t<stage>\t<relative .dxbc path>`.
   - `native_codes.txt`: `# native_codes 1`, then
     `<64 hex BLAKE3 native-code hash>\t<32 hex HASH bytes>`. This is an
     additional Tall-side lookup for exact native-program byte matches.
   - `containers/<HASH>.dxbc`: the source DXBC bytes from the user's archive.
5. A source stamp uses the canonical archive paths, sizes and modification
   times. A matching, complete catalog is reused on later launches.

By default, the launcher and runtime set `VICTORY_NATIVE_SHADER_INDEX` to the
generated `native_hashes.txt`. An explicit environment value is preserved and
takes precedence; it must name a `native_hashes.txt` file, with the matching
`native_codes.txt` in the same directory.

The code-hash sidecar is a Tall adaptation for locating the source DXBC by an
exact match of the stage code bytes. It is not Mandy's `fspx_gfx/index.json`
format and should not be treated as interchangeable with it. If neither the
records HASH nor the exact code identity resolves, or if a stage cannot be
translated by the current host path, slot 0x1c8 returns a failure instead of
creating a pipeline from unverified bytes.

## Current boundaries

- State blob A is not yet decoded; the host PSO uses Tall's conservative
  default blend/raster/depth state plus the measured state-B fields.
- The current host pipeline path supports vertex, pixel and mesh stage
  emission. Geometry, hull, domain, and other unsupported stage combinations
  are rejected rather than sent to the driver.
- The Xbox root signature is not reused as a host root signature. Tall builds
  the host root signature from its translated shader binding metadata.
- The cache catalog is built from the local `shaders.rpf`. This is not a
  packaged or downloaded game asset; no game shader data is committed.
- No AMD-driver runtime result has been claimed by source-level CI. The
  descriptor parser and catalog preparation need an actual launch test with
  the user's game files and RX 9070 XT driver.

## Reference and attribution

- [Mandy PR #1592](https://github.com/ProjectLeonida/mandy/pull/1592):
  native graphics PSO slot-57 deserialization, source-shader lookup, fixed
  state decoding, and pipeline-library fallback.
- [Mandy source commit](https://github.com/ProjectLeonida/mandy/commit/817b4be0b9dbea4045a0a07470bd01f109fe3d67):
  `runtime/src/native_pso.h`,
  `runtime/shims/d3d12_xs_native_pso.h`, and related shader-library tools.
- License: GPL-3.0-or-later, consistent with this repository. The Tall
  implementation is a Rust adaptation integrated with VIctory's existing
  pipeline/translator APIs; Mandy is used as reference and is not modified.
