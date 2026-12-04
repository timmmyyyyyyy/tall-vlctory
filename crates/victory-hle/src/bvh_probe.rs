//! What the title asks of its ray-tracing structure builder
//! (`XboxBvhBuilder.dll`), counted per frame (`VICTORY_BVH_PROBE`).
//!
//! The title does not call a ray-tracing API of the runtime: it links the
//! console SDK's builder, a DLL of its package that records compute
//! dispatches into the title's lists (`docs/fork-ray-tracing.md`). Its three
//! entry points take the standard D3D12 descriptions, though: a batch of
//! builds (destination, inputs with their flags and geometry, source and
//! scratch memory), copies by mode (clone, compact, ...) and batches of
//! rehydrations of the structures the title ships packed. The probe binds
//! the title's imports of them to wrappers that count what each call asks
//! and call the DLL as before: nothing it asks is changed.
//!
//! What it tells: how many bottom and top levels are built afresh and how
//! many refitted (`PERFORM_UPDATE`) each frame, with how many geometries,
//! triangles and instances, and the build flags; the copies by mode; the
//! rehydrations. That is how often the title rebuilds and refits, and the
//! first thing a host-side (DXR) build would need: the geometry
//! descriptions of the dynamic structures.
//!
//! The wrapper is installed by default so a DXR 1.1 adapter can build
//! native mirrors when the title asks for them. It always calls the original
//! Xbox builder as well: that keeps the software BVH intact for shaders that
//! are not yet eligible for native RayQuery. Set `VICTORY_BVH_PROBE=0` to
//! disable interception; set `VICTORY_BVH_PROBE=1` (or the legacy
//! `VICTORY_BVH_BUILDER=1`) to print per-frame builder statistics.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

/// The builder's exports the probe wraps, in [`ORIGINAL`]'s order.
const NAMES: [&str; 3] = [
    "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z",
    "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z",
    "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z",
];

/// The DLL's own addresses of [`NAMES`].
static ORIGINAL: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

/// Whether native acceleration-structure interception is enabled.
fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !std::env::var("VICTORY_BVH_PROBE")
            .is_ok_and(|value| value.trim() == "0")
    })
}

/// Statistics are opt-in even though native mirroring is automatic.
fn probe_on() -> bool {
    static PROBE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PROBE.get_or_init(|| {
        std::env::var("VICTORY_BVH_PROBE").is_ok_and(|value| value.trim() == "1")
            || std::env::var("VICTORY_BVH_BUILDER").is_ok_and(|value| value.trim() == "1")
    })
}

// The D3D12 descriptions, as d3d12.h lays them out (the console's header
// has the same ones).

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Inputs {
    kind: u32,
    flags: u32,
    count: u32,
    layout: u32,
    /// Instance descriptions' GPU address (top level), or a pointer to the
    /// geometry descriptions (layout 0) or to pointers to them (layout 1).
    descs: u64,
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC`.
#[repr(C)]
#[derive(Clone, Copy)]
struct BuildDesc {
    dest: u64,
    inputs: Inputs,
    source: u64,
    scratch: u64,
}

/// `D3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2`.
#[repr(C)]
#[derive(Clone, Copy)]
struct BatchedDesc2 {
    desc: BuildDesc,
    postbuild_count: u32,
    postbuild: u64,
    extra_size: usize,
    extra: u64,
}

/// `D3D12_RAYTRACING_GEOMETRY_DESC` (triangles; AABBs share the start).
#[repr(C)]
#[derive(Clone, Copy)]
struct GeometryDesc {
    kind: u32,
    flags: u32,
    transform: u64,
    index_format: u32,
    vertex_format: u32,
    index_count: u32,
    vertex_count: u32,
    index_buffer: u64,
    vertex_start: u64,
    vertex_stride: u64,
}

const _: () = assert!(size_of::<Inputs>() == 24);
const _: () = assert!(size_of::<BuildDesc>() == 48);
const _: () = assert!(size_of::<BatchedDesc2>() == 80);
const _: () = assert!(size_of::<GeometryDesc>() == 56);

const TOP: u32 = 0;
const BOTTOM: u32 = 1;
const ALLOW_UPDATE: u32 = 0x1;
const ALLOW_COMPACTION: u32 = 0x2;
const FAST_TRACE: u32 = 0x4;
const FAST_BUILD: u32 = 0x8;
const MINIMIZE_MEMORY: u32 = 0x10;
const PERFORM_UPDATE: u32 = 0x20;
const TRIANGLES: u32 = 0;
/// `DXGI_FORMAT_UNKNOWN`: a geometry without indices.
const NO_INDICES: u32 = 0;

/// What the calls asked since the last line.
#[derive(Default, Debug, Clone, PartialEq)]
struct Counts {
    calls: u64,
    /// Bottom levels built afresh, refitted; top levels the same.
    bottom: u64,
    bottom_refits: u64,
    top: u64,
    top_refits: u64,
    /// Refits from another structure (source not the destination).
    refits_elsewhere: u64,
    geometries: u64,
    triangles: u64,
    aabbs: u64,
    instances: u64,
    /// Bottom-level triangles of refits.
    refit_triangles: u64,
    /// Builds with each flag.
    allow_update: u64,
    compaction: u64,
    fast_trace: u64,
    fast_build: u64,
    minimize: u64,
    postbuild: u64,
    /// The largest bottom level's triangles.
    largest: u64,
    /// Copies by mode (clone, compact, the rest).
    copies: [u64; 3],
    rehydrate_calls: u64,
    rehydrated: u64,
}

impl Counts {
    /// Adds one build.
    fn build(&mut self, desc: &BuildDesc, geometries: &[GeometryDesc], postbuild: u32) {
        let i = &desc.inputs;
        let refit = i.flags & PERFORM_UPDATE != 0;
        if i.kind == TOP {
            if refit {
                self.top_refits += 1;
            } else {
                self.top += 1;
            }
            self.instances += u64::from(i.count);
        } else {
            if refit {
                self.bottom_refits += 1;
            } else {
                self.bottom += 1;
            }
            self.geometries += u64::from(i.count);
            let mut triangles = 0;
            for g in geometries {
                if g.kind == TRIANGLES {
                    let n = if g.index_format == NO_INDICES { g.vertex_count } else { g.index_count };
                    triangles += u64::from(n / 3);
                } else {
                    // The AABB count is the first word after the flags.
                    self.aabbs += g.transform;
                }
            }
            self.triangles += triangles;
            if refit {
                self.refit_triangles += triangles;
            }
            self.largest = self.largest.max(triangles);
        }
        if refit && desc.source != 0 && desc.source != desc.dest {
            self.refits_elsewhere += 1;
        }
        let flag = |f: u32| u64::from(i.flags & f != 0);
        self.allow_update += flag(ALLOW_UPDATE);
        self.compaction += flag(ALLOW_COMPACTION);
        self.fast_trace += flag(FAST_TRACE);
        self.fast_build += flag(FAST_BUILD);
        self.minimize += flag(MINIMIZE_MEMORY);
        self.postbuild += u64::from(postbuild);
    }
}

struct State {
    counts: Counts,
    /// When the last line was written, and the frame then.
    since: std::time::Instant,
    frame: u64,
    /// Vertex and index formats seen (each said once).
    formats: Vec<(u32, u32)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Every so many seconds a line.
const EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Runs `f` on the counts, and writes the line when it is time.
fn tally(f: impl FnOnce(&mut Counts, &mut Vec<(u32, u32)>)) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let s = state.get_or_insert_with(|| State {
        counts: Counts::default(),
        since: std::time::Instant::now(),
        frame: crate::frames_begun(),
        formats: Vec::new(),
    });
    f(&mut s.counts, &mut s.formats);
    if s.since.elapsed() < EVERY {
        return;
    }
    let frame = crate::frames_begun();
    let frames = frame.saturating_sub(s.frame).max(1) as f64;
    let c = std::mem::take(&mut s.counts);
    s.since = std::time::Instant::now();
    s.frame = frame;
    drop(state);
    tracing::info!("{}", line(&c, frames));
}

/// The line for `c` over `frames` frames.
fn line(c: &Counts, frames: f64) -> String {
    let per = |n: u64| n as f64 / frames;
    let builds = (c.bottom + c.bottom_refits + c.top + c.top_refits).max(1) as f64;
    let share = |n: u64| 100.0 * n as f64 / builds;
    format!(
        "structure builder calls per frame (VICTORY_BVH_PROBE): {:.1} batches; bottom levels {:.1} built and {:.1} refitted, \
         top levels {:.1} built and {:.1} refitted ({:.1} refits from another structure); {:.1} geometries, {:.0} triangles \
         ({:.0} of them refitted, the largest level {} since the last line), {:.1} boxes, {:.0} instances; flags of the builds: \
         allow update {:.0}%, compaction {:.0}%, fast trace {:.0}%, fast build {:.0}%, least memory {:.0}%; {:.1} sizes asked; \
         copies {:.1} clones, {:.1} compactions, {:.1} other; {:.2} rehydration batches of {:.1} structures",
        per(c.calls),
        per(c.bottom),
        per(c.bottom_refits),
        per(c.top),
        per(c.top_refits),
        per(c.refits_elsewhere),
        per(c.geometries),
        per(c.triangles),
        per(c.refit_triangles),
        c.largest,
        per(c.aabbs),
        per(c.instances),
        share(c.allow_update),
        share(c.compaction),
        share(c.fast_trace),
        share(c.fast_build),
        share(c.minimize),
        per(c.postbuild),
        per(c.copies[0]),
        per(c.copies[1]),
        per(c.copies[2]),
        per(c.rehydrate_calls),
        per(c.rehydrated),
    )
}

/// The geometry descriptions of a bottom-level build's inputs.
///
/// # Safety
///
/// `i` is a description the title passes, whose pointers are valid for the
/// call.
unsafe fn geometries(i: &Inputs) -> Vec<GeometryDesc> {
    if i.kind == TOP || i.descs == 0 || i.count > 1 << 20 {
        return Vec::new();
    }
    let n = i.count as usize;
    // SAFETY: per the contract, `count` descriptions or pointers to them.
    unsafe {
        match i.layout {
            0 => std::slice::from_raw_parts(i.descs as *const GeometryDesc, n).to_vec(),
            1 => std::slice::from_raw_parts(i.descs as *const *const GeometryDesc, n)
                .iter()
                .filter(|p| !p.is_null())
                .map(|&p| *p)
                .collect(),
            _ => Vec::new(),
        }
    }
}

type BuildFn = extern "system" fn(usize, usize, u32, *const BatchedDesc2);
type CopyFn = extern "system" fn(usize, usize, u64, u64, u32);
type RehydrateFn = extern "system" fn(usize, usize, u32, *const BuildDesc, *const u64) -> i32;

/// Native mirroring consumes only the standard D3D12 inputs. Xbox postbuild
/// outputs and extension payloads must stay on the original software path.
fn native_mirrorable(description: &BatchedDesc2) -> bool {
    description.postbuild_count == 0
        && description.extra_size == 0
        && description.extra == 0
        && description.desc.inputs.flags & !0x3f == 0
}

extern "system" fn build(this: usize, list: usize, count: u32, descs: *const BatchedDesc2) {
    if descs.is_null() || count == 0 || count >= 1 << 20 {
        let original = ORIGINAL[0].load(Ordering::Relaxed);
        let function: BuildFn = unsafe { std::mem::transmute::<usize, BuildFn>(original) };
        function(this, list, count, descs);
        return;
    }

    let all = unsafe { std::slice::from_raw_parts(descs, count as usize) };

    // Invalidate every requested destination before attempting replacements.
    // If a native build cannot represent it, only the software structure
    // produced by the original builder remains eligible for fallback.
    #[cfg(windows)]
    for description in all {
        if description.desc.dest != 0 {
            victory_gpu::resource::note_native_acceleration_structure(description.desc.dest);
        }
    }

    // A batch may contain both levels. Always record all BLAS builds before
    // TLAS builds so each instance can resolve the current native BLAS.
    #[cfg(windows)]
    for kind in [BOTTOM, TOP] {
        for description in all.iter().filter(|item| item.desc.inputs.kind == kind) {
            if !native_mirrorable(description) {
                continue;
            }
            let desc = &description.desc;
            if kind == BOTTOM {
                let _ = victory_gpu::raytracing::try_build_triangle_blas(
                    list,
                    desc.dest,
                    desc.inputs.flags,
                    desc.inputs.layout,
                    desc.inputs.descs,
                    desc.inputs.count,
                );
            } else {
                let _ = victory_gpu::raytracing::try_build_tlas(
                    list,
                    desc.dest,
                    desc.inputs.flags,
                    desc.inputs.layout,
                    desc.inputs.descs,
                    desc.inputs.count,
                );
            }
        }
    }

    if probe_on() {
        let mut seen = Vec::new();
        let mut each = Vec::with_capacity(all.len());
        for description in all {
            let geometry_descriptions = unsafe { geometries(&description.desc.inputs) };
            seen.extend(
                geometry_descriptions
                    .iter()
                    .filter(|geometry| geometry.kind == TRIANGLES)
                    .map(|geometry| (geometry.vertex_format, geometry.index_format)),
            );
            each.push((
                description.desc,
                geometry_descriptions,
                description.postbuild_count,
            ));
        }
        tally(|counts, formats| {
            counts.calls += 1;
            for (desc, geometry_descriptions, postbuild) in &each {
                counts.build(desc, geometry_descriptions, *postbuild);
            }
            for format in seen {
                if !formats.contains(&format) && formats.len() < 32 {
                    formats.push(format);
                    tracing::info!(
                        vertex_format = format.0,
                        index_format = format.1,
                        "structure builder (VICTORY_BVH_PROBE): a bottom level's triangles in a format not seen before (DXGI numbers)"
                    );
                }
            }
        });
    }

    // Keep the complete title-built software representation. Some ray-query
    // shaders cannot yet be lifted, and static/rehydrated structures are not
    // necessarily mirrored as native DXR structures. Sending only native
    // build failures to the original builder would leave SWRT fallback with
    // incomplete or absent BVH data.
    let original = ORIGINAL[0].load(Ordering::Relaxed);
    let function: BuildFn = unsafe { std::mem::transmute::<usize, BuildFn>(original) };
    function(this, list, count, descs);
}
extern "system" fn copy(this: usize, list: usize, dest: u64, source: u64, mode: u32) {
    tally(|c, _| c.copies[(mode as usize).min(2)] += 1);
    // A clone/compact/other copy is still performed by the console builder.
    // Until we mirror that operation into DXR, the destination must not keep
    // an older native mapping and be selected by a RayQuery shader.
    #[cfg(windows)]
    if dest != 0 {
        victory_gpu::resource::note_native_acceleration_structure(dest);
    }
    let original = ORIGINAL[1].load(Ordering::Relaxed);
    // SAFETY: as in `build`.
    let f: CopyFn = unsafe { std::mem::transmute::<usize, CopyFn>(original) };
    f(this, list, dest, source, mode)
}

extern "system" fn rehydrate(this: usize, list: usize, count: u32, descs: *const BuildDesc, sizes: *const u64) -> i32 {
    tally(|c, _| {
        c.rehydrate_calls += 1;
        c.rehydrated += u64::from(count);
    });
    // Rehydrated console-format structures are not DXR structures. Mark
    // every destination pending so a stale native mirror cannot be bound.
    #[cfg(windows)]
    if !descs.is_null() && count > 0 && count < 1 << 20 {
        // SAFETY: this wrapper preserves the Xbox builder's descriptor-array
        // contract and scans the same count the original routine receives.
        for desc in unsafe { std::slice::from_raw_parts(descs, count as usize) } {
            if desc.dest != 0 {
                victory_gpu::resource::note_native_acceleration_structure(desc.dest);
            }
        }
    }
    let original = ORIGINAL[2].load(Ordering::Relaxed);
    // SAFETY: as in `build`.
    let f: RehydrateFn = unsafe { std::mem::transmute::<usize, RehydrateFn>(original) };
    f(this, list, count, descs, sizes)
}

/// Our wrapper of export `name` of `dll` found at `address`, if the probe
/// wraps it.
fn wrap(dll: &str, name: &str, address: usize) -> usize {
    if !on() || !dll.eq_ignore_ascii_case("XboxBvhBuilder.dll") {
        return address;
    }
    let Some(i) = NAMES.iter().position(|n| *n == name) else {
        return address;
    };
    ORIGINAL[i].store(address, Ordering::Relaxed);
    tracing::info!(export = name, "structure builder (VICTORY_BVH_PROBE): the title's calls of this export are counted");
    match i {
        0 => build as BuildFn as usize,
        1 => copy as CopyFn as usize,
        _ => rehydrate as RehydrateFn as usize,
    }
}

/// Resolves through `inner`, binding the title's imports of the builder's
/// entry points to the wrappers above when the probe is on.
pub struct BuilderProbe<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for BuilderProbe<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        match (self.inner.resolve(dll, symbol), symbol) {
            (
                Resolution::Found {
                    address,
                    provenance: Provenance::Title,
                },
                ImportSymbol::Name { name, .. },
            ) => Resolution::Found {
                address: wrap(dll, name, address),
                provenance: Provenance::Title,
            },
            (found, _) => found,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangles(index_format: u32, index_count: u32, vertex_count: u32) -> GeometryDesc {
        GeometryDesc {
            kind: TRIANGLES,
            flags: 0,
            transform: 0,
            index_format,
            vertex_format: 6,
            index_count,
            vertex_count,
            index_buffer: 0,
            vertex_start: 0,
            vertex_stride: 12,
        }
    }

    fn desc(kind: u32, flags: u32, count: u32, dest: u64, source: u64) -> BuildDesc {
        BuildDesc {
            dest,
            inputs: Inputs { kind, flags, count, layout: 0, descs: 0 },
            source,
            scratch: 0,
        }
    }

    #[test]
    fn builds_are_counted_by_level_and_kind() {
        let mut c = Counts::default();
        // A bottom level of two geometries, one indexed (R16), one not.
        let g = [triangles(57, 300, 50), triangles(NO_INDICES, 0, 30)];
        c.build(&desc(1, ALLOW_UPDATE | FAST_TRACE, 2, 0x100, 0), &g, 1);
        // Its refit in place, and one from another structure.
        c.build(&desc(1, ALLOW_UPDATE | PERFORM_UPDATE, 2, 0x100, 0x100), &g, 0);
        c.build(&desc(1, PERFORM_UPDATE | FAST_BUILD, 1, 0x200, 0x300), &g[..1], 0);
        // A top level of 40 instances.
        c.build(&desc(TOP, FAST_BUILD, 40, 0x400, 0), &[], 0);
        assert_eq!((c.bottom, c.bottom_refits, c.top, c.top_refits), (1, 2, 1, 0));
        assert_eq!(c.refits_elsewhere, 1);
        assert_eq!(c.geometries, 5);
        assert_eq!(c.triangles, 110 + 110 + 100);
        assert_eq!(c.refit_triangles, 210);
        assert_eq!(c.instances, 40);
        assert_eq!(c.largest, 110);
        assert_eq!((c.allow_update, c.fast_trace, c.fast_build, c.postbuild), (2, 1, 2, 1));
        let text = line(&c, 2.0);
        assert!(text.contains("bottom levels 0.5 built and 1.0 refitted"), "{text}");
        assert!(text.contains("20 instances"), "{text}");
    }

    #[test]
    fn geometry_descriptions_are_read_in_both_layouts() {
        let g = [triangles(57, 3, 3), triangles(57, 6, 6)];
        let mut i = Inputs { kind: 1, flags: 0, count: 2, layout: 0, descs: g.as_ptr() as u64 };
        // SAFETY: pointers to live descriptions.
        assert_eq!(unsafe { geometries(&i) }.len(), 2);
        let pointers = [&g[1] as *const GeometryDesc, std::ptr::null()];
        i.layout = 1;
        i.descs = pointers.as_ptr() as u64;
        // SAFETY: as above; the null one is skipped.
        let read = unsafe { geometries(&i) };
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].index_count, 6);
        // A top level's are instance descriptions on the card: not read.
        i.kind = TOP;
        // SAFETY: not read.
        assert!(unsafe { geometries(&i) }.is_empty());
    }

    #[test]
    fn native_mirroring_rejects_unhandled_postbuild_and_extension_inputs() {
        let base = BatchedDesc2 {
            desc: desc(BOTTOM, ALLOW_UPDATE, 1, 0x100, 0),
            postbuild_count: 0,
            postbuild: 0,
            extra_size: 0,
            extra: 0,
        };
        assert!(native_mirrorable(&base));
        let mut extended = base;
        extended.extra_size = 16;
        extended.extra = 0x200;
        assert!(!native_mirrorable(&extended));
        let mut postbuild = base;
        postbuild.postbuild_count = 1;
        assert!(!native_mirrorable(&postbuild));
        let mut unknown_flags = base;
        unknown_flags.desc.inputs.flags |= 0x40;
        assert!(!native_mirrorable(&unknown_flags));
    }

    #[test]
    fn only_the_builders_entry_points_are_wrapped() {
        // (The probe is off in tests unless asked: nothing is wrapped.)
        if !on() {
            assert_eq!(wrap("XboxBvhBuilder.dll", NAMES[0], 0x1234), 0x1234);
        }
        assert_eq!(wrap("Other.dll", NAMES[0], 0x1234), 0x1234);
        assert_eq!(wrap("XboxBvhBuilder.dll", "?Other@@", 0x1234), 0x1234);
    }
}
