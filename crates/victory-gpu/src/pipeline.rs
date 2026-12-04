//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation:
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen (decision 0007, step 3). Shader
//! containers are shared by content hash and translated once, on first
//! use (decision 0003).
//!
//! shortcut: only vertex plus pixel pipelines from streams and compute
//! pipelines get host pipelines; mesh, tessellation and geometry stages,
//! and the plain graphics description, keep their containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

#[cfg(windows)]
mod native_pso;
#[cfg(windows)]
pub(crate) use native_pso::deserialize_graphics_x;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// Device method 0x218's console compute-pipeline cache record. The first
/// four pointer/size pairs are the FSPX sections observed at the call site:
/// packet, hash, native code, and native metadata. The later console fields
/// are not needed by the host pipeline implementation.
#[repr(C)]
pub(crate) struct DeserializeComputeHead {
    root: This,
    packet: *const u8,
    packet_size: usize,
    hash: *const u8,
    hash_size: usize,
    code: *const u8,
    code_size: usize,
    metadata: *const u8,
    metadata_size: usize,
}

const FSPX_MAX_SECTION: usize = 16 << 20;
const FSPX_HEADER: usize = 0x10;
const FSPX_ENTRY: usize = 0x10;

fn align_fspx(value: usize) -> Option<usize> {
    value.checked_add(15).map(|n| n & !15)
}

/// Wraps the console's four FSPX sections as an ACCC shader container.
fn compute_fspx_container(desc: &DeserializeComputeHead) -> Result<Vec<u8>, HRESULT> {
    let section = |data: *const u8, size: usize, required: bool| {
        if data.is_null() {
            return if size == 0 && !required { Ok(None) } else { Err(E_INVALIDARG) };
        }
        if size == 0 || size > FSPX_MAX_SECTION { return Err(E_INVALIDARG); }
        // SAFETY: the title provides each section pointer and byte count.
        Ok(Some(unsafe { std::slice::from_raw_parts(data, size) }))
    };
    let packet = section(desc.packet, desc.packet_size, true)?.ok_or(E_INVALIDARG)?;
    let hash = section(desc.hash, desc.hash_size, false)?;
    let code = section(desc.code, desc.code_size, true)?.ok_or(E_INVALIDARG)?;
    let metadata = section(desc.metadata, desc.metadata_size, true)?.ok_or(E_INVALIDARG)?;
    compute_fspx_container_parts(packet, hash, code, metadata)
}

/// Build the same ACCC/FSPX container for offline records and live
/// deserialization. Section contents are copied byte-for-byte; Kind 1 may
/// be absent, while Kinds 0, 6 and 7 are mandatory.
pub(crate) fn compute_fspx_container_parts(
    packet: &[u8],
    hash: Option<&[u8]>,
    code: &[u8],
    metadata: &[u8],
) -> Result<Vec<u8>, HRESULT> {
    if [packet.len(), code.len(), metadata.len()]
        .into_iter().any(|size| size == 0 || size > FSPX_MAX_SECTION)
        || hash.is_some_and(|bytes| bytes.is_empty() || bytes.len() > FSPX_MAX_SECTION)
        || packet.len() < 0x1c || !code.len().is_multiple_of(4) || metadata.len() < 0x18
    {
        return Err(E_INVALIDARG);
    }
    let mut sections: [Option<(u32, &[u8])>; 4] = [None; 4];
    sections[0] = Some((0, packet));
    sections[1] = hash.map(|bytes| (1, bytes));
    sections[2] = Some((6, code));
    sections[3] = Some((7, metadata));
    let count = sections.iter().filter(|section| section.is_some()).count();
    let table_end = FSPX_HEADER
        .checked_add(count.checked_mul(FSPX_ENTRY).ok_or(E_INVALIDARG)?)
        .ok_or(E_INVALIDARG)?;
    let mut total = table_end;
    for (_, data) in sections.iter().flatten() {
        total = align_fspx(total).ok_or(E_INVALIDARG)?;
        total = total.checked_add(data.len()).ok_or(E_INVALIDARG)?;
    }
    let total_u32 = u32::try_from(total).map_err(|_| E_INVALIDARG)?;
    let mut fspx = Vec::new();
    fspx.try_reserve_exact(total).map_err(|_| E_INVALIDARG)?;
    fspx.resize(table_end, 0);
    fspx[..4].copy_from_slice(b"FSPX");
    fspx[4..8].copy_from_slice(&1u32.to_le_bytes());
    fspx[8..12].copy_from_slice(&(count as u32).to_le_bytes());
    fspx[12..16].copy_from_slice(&total_u32.to_le_bytes());
    for (index, (kind, data)) in sections.into_iter().flatten().enumerate() {
        let offset = align_fspx(fspx.len()).ok_or(E_INVALIDARG)?;
        fspx.resize(offset, 0);
        let entry = FSPX_HEADER + index * FSPX_ENTRY;
        fspx[entry..entry + 4].copy_from_slice(&kind.to_le_bytes());
        fspx[entry + 4..entry + 8]
            .copy_from_slice(&u32::try_from(offset).map_err(|_| E_INVALIDARG)?.to_le_bytes());
        fspx[entry + 8..entry + 12]
            .copy_from_slice(&u32::try_from(data.len()).map_err(|_| E_INVALIDARG)?.to_le_bytes());
        fspx.extend_from_slice(data);
    }
    debug_assert_eq!(fspx.len(), total);
    victory_shader::dxbc::build_checked(&[(victory_shader::FourCC::ACCC, &fspx)])
        .map_err(|_| E_INVALIDARG)
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    /// Full BLAKE3 digest, computed once when the container enters `SHADERS`.
    pub(crate) content_hash: [u8; 32],
    container: Vec<u8>,
    /// Its part in the stand-in for the indirect light.
    #[cfg(windows)]
    pub(crate) ambient: Option<crate::ambient::Role>,
    /// Its part in the light probe (`crate::lightprobe`).
    #[cfg(windows)]
    pub(crate) probe: Option<crate::lightprobe::Role>,
    #[cfg(windows)]
    translated: OnceLock<Option<Translated>>,
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// Keep the process-wide shader deduplication cache from retaining hundreds
/// of MiB of shaders that no live pipeline uses. This is a soft limit: live
/// pipeline/pending-build Arcs are never evicted, and the cache may exceed it
/// while those shaders remain active.
#[cfg(windows)]
const SHADER_CACHE_SOFT_LIMIT_BYTES: u64 = 512 << 20;
#[cfg(windows)]
const SHADER_CACHE_TRIM_EVERY_INSERTS: usize = 256;
#[cfg(windows)]
static SHADER_CACHE_INSERTIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// For the memory lines: containers and translations currently retained by
/// the process-wide shader table, including their host-code byte counts.
static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

#[cfg(windows)]
fn shader_cache_bytes() -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    KEPT[1].load(Relaxed).saturating_add(KEPT[3].load(Relaxed))
}

/// What the shader table and the pipeline library keep in memory:
/// containers and their bytes, translations and their bytes, the bytes of
/// the library's file (kept whole while the library lives) and what its
/// last save wrote.
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 7] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
        library::BLOB.load(Relaxed),
        library::SAVED.load(Relaxed),
        library::TRIMMED_BYTES.load(Relaxed),
    ]
}

/// Remove shader containers/translations that are held only by the
/// process-wide deduplication map. Active title pipeline objects and pending
/// builds keep their own Arcs, so they are never evicted by this sweep.
#[cfg(windows)]
fn trim_unused_shader_entries(
    shaders: &mut HashMap<[u8; 32], Arc<Shader>>,
) -> [u64; 4] {
    let mut released = [0u64; 4];
    shaders.retain(|_, shader| {
        if Arc::strong_count(shader) > 1 {
            return true;
        }
        released[0] += 1;
        released[1] = released[1].saturating_add(shader.container.len() as u64);
        if let Some(translated) = shader.translated.get().and_then(Option::as_ref) {
            released[2] += 1;
            let hwrt_bytes = translated.hwrt.as_ref().map_or(0, |shader| shader.dxil.len());
            released[3] = released[3]
                .saturating_add(translated.host.dxil.len() as u64)
                .saturating_add(hwrt_bytes as u64);
        }
        false
    });
    released
}

/// Drop only cache-owned shader data during host RAM/commit pressure.
/// Pipelines and in-flight compilation jobs keep their Arcs and remain valid;
/// a later recreation can use the persistent shader cache or translate again.
#[cfg(windows)]
pub(crate) fn trim_unused_shaders() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;

    // Run this from the periodic host-memory sweep as well as on insertion:
    // if a title finishes creating pipelines and then drops them, no later
    // shader insertion may arrive to trigger the insertion-side trim.
    if shader_cache_bytes() <= SHADER_CACHE_SOFT_LIMIT_BYTES {
        return [0; 4];
    }

    let mut cache = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(shaders) = cache.as_mut() else {
        return [0; 4];
    };
    let released = trim_unused_shader_entries(shaders);
    KEPT[0].fetch_sub(released[0], Relaxed);
    KEPT[1].fetch_sub(released[1], Relaxed);
    KEPT[2].fetch_sub(released[2], Relaxed);
    KEPT[3].fetch_sub(released[3], Relaxed);
    released
}

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    let full = blake3::hash(bytes);
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    let shaders = shaders.get_or_insert_with(HashMap::new);
    let mut created = false;
    let shader = shaders
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            created = true;
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                content_hash: *full.as_bytes(),
                container: bytes.to_vec(),
                #[cfg(windows)]
                ambient: (stage == "compute").then(|| crate::ambient::role(bytes)).flatten(),
                #[cfg(windows)]
                probe: crate::lightprobe::on().then(|| crate::lightprobe::role(bytes)).flatten(),
                #[cfg(windows)]
                translated: OnceLock::new(),
            })
        })
        .clone();

    #[cfg(windows)]
    if created
        && shader_cache_bytes() > SHADER_CACHE_SOFT_LIMIT_BYTES
        && SHADER_CACHE_INSERTIONS
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .is_multiple_of(SHADER_CACHE_TRIM_EVERY_INSERTS)
    {
        // Only entries whose Arc is owned by the deduplication map are
        // removed. Pipelines and in-flight builds retain their own Arcs.
        let released = trim_unused_shader_entries(shaders);
        for (counter, bytes) in KEPT.iter().zip(released) {
            counter.fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[cfg(not(windows))]
    let _ = created;
    shader
}

/// A translated shader and the console resources its code reads.
#[cfg(windows)]
pub(crate) struct Translated {
    /// The cached software-compatible translation.
    pub(crate) host: victory_shader::emit::HostShader,
    /// Optional native RayQuery translation, cached independently.
    pub(crate) hwrt: Option<victory_shader::emit::HostShader>,
    /// A RayQuery-bearing program could not be safely translated to HWRT.
    /// Such a stage must prevent a mixed HWRT/SWRT pipeline from being made.
    pub(crate) hwrt_blocked: bool,
    /// A compute program's threads in a group.
    pub(crate) threads: Option<[u32; 3]>,
    pub(crate) used: Vec<victory_shader::UsedResource>,
    pub(crate) tables: crate::draw::TablePlan,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]).
    pub(crate) stores_by_address: bool,
    /// Whether it stores through a view it picks from the heap by an index,
    /// once asked (`crate::picked`).
    pub(crate) picks: std::sync::atomic::AtomicU8,
}

/// Whether a translation failure may be replaced by Mandy-style no-op pipelines.
///
/// Credit: ProjectLeonida/mandy, `runtime/src/stub_pipeline.h` and
/// `LEONIDA_STUB_PIPELINES` (GPL-3.0); adapted for Victory's host-D3D12 path.
pub(crate) fn stub_pipelines_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("VICTORY_STUB_PIPELINES").is_ok_and(|value| value.trim() == "1")
    })
}

#[cfg(windows)]
impl Shader {
    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        self.translated
            .get_or_init(|| {
                let done = {
                    let _translation = crate::timeline::span("pipeline: translate a shader");
                    translate(&self.container)
                };
                // `VICTORY_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                // translated (`.dxil`), by the hash crash reports name it with
                if let Some(dir) = std::env::var_os("VICTORY_SHADER_SAVE") {
                    let dir = std::path::PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&dir);
                    let stem = format!("{}.{}", self.hash, self.stage);
                    let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &self.container);
                    if let Ok(t) = &done {
                        let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &t.host.dxil);
                        if let Some(hwrt) = &t.hwrt {
                            let _ = std::fs::write(dir.join(format!("{stem}.hwrt.dxil")), &hwrt.dxil);
                        }
                    }
                }
                if let Ok(t) = &done {
                    KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let hwrt_bytes = t.hwrt.as_ref().map_or(0, |shader| shader.dxil.len());
                    KEPT[3].fetch_add(
                        (t.host.dxil.len() + hwrt_bytes) as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                match &done {
                    Ok(t) => tracing::info!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        "shader translated"
                    ),
                    Err(e) if stub_pipelines_enabled() => tracing::debug!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader translation failed; VICTORY_STUB_PIPELINES will replace its pipeline with a no-op"
                    ),
                    Err(e) => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader does not translate; its pipelines' draws are dropped"
                    ),
                }
                done.ok()
            })
            .as_ref()
    }
}

#[cfg(windows)]
impl Shader {
    /// The console programs of the container; `None` if they are not known.
    pub(crate) fn programs(&self) -> Option<Vec<victory_shader::NativeProgram>> {
        use victory_shader::{Container, FourCC};
        let c = Container::parse(&self.container).ok()?;
        let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
        victory_shader::native_programs(part.data).ok()
    }
}

#[cfg(windows)]
fn translate(container: &[u8]) -> Result<Translated, String> {
    use victory_shader::{Container, FourCC, HwStage};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) {
        Some(part) => victory_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    // Preserve the cached software shader exactly, and separately prepare
    // an optional native RayQuery variant when this adapter can execute DXR 1.1.
    let host = crate::shader_cache::host_shader(container)?;
    let (hwrt, hwrt_blocked) = crate::shader_cache::hwrt_shader(container);
    let stores = programs.is_empty() || programs.iter().any(stores);
    let threads = programs.iter().find_map(|p| match &p.io {
        victory_shader::native::StageIo::Cs(cs) if cs.threads.iter().all(|&n| n > 0) => Some(cs.threads),
        _ => None,
    });
    let stores_by_address = programs.is_empty() || programs.iter().any(stores_by_address);
    let used = programs
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
            )
        })
        .map(|p| p.used)
        .unwrap_or_default();
    let tables = crate::draw::TablePlan::new(&used, &host.root_indexed_views);
    Ok(Translated {
        host,
        hwrt,
        hwrt_blocked,
        threads,
        used,
        tables,
        stores,
        stores_by_address,
        picks: Default::default(),
    })
}

/// The compute pipelines of the console's ray-tracing structure builder
/// (`XboxBvhBuilder.dll`; its programs are the ones with a spilled
/// user-data table) run **all or none**. Its stages feed each other
/// through memory: a stage that runs on what a dropped stage never wrote
/// computes its store offsets from garbage. The structures lie in plain
/// title memory, between the title's own objects, and a root view has no
/// size, so those stores land on the neighbours (run 98, with 14 of 35
/// stages translated: the title died within a second of the first builder
/// submission, on pointers that had become bounding-box bit patterns).
///
/// So a builder dispatch runs only while every builder pipeline the title
/// has created has a host pipeline; the first builder dispatch makes them
/// all on the spot instead of over the next frames (a stage "still being
/// made" would be a dropped stage). While one cannot be made the builder
/// is off; it is looked at again when the title creates another. A stage
/// that could not be bound stops the stages after it for the rest of that
/// frame and the next ([`builder_rests`]); it turned the builder off for the
/// rest of the run at first.
///
/// shortcut: and only with `VICTORY_BVH_BUILDER=1`, until a run has shown
/// the whole builder and the host side of title memory by address
/// (`memory.rs`) working on a card; nothing reads the structures before
/// the programs that walk them translate.
#[cfg(windows)]
struct Builder {
    // Weak: the builder's bookkeeping must not keep every pipeline (and its
    // shaders/translations) alive after the title releases the pipeline.
    pipelines: Vec<Weak<make::Pending>>,
    /// Every one of `pipelines` has a host pipeline.
    whole: bool,
    /// One could not be made, of so many (0: none).
    off: usize,
    /// No stage runs before this frame.
    rests: u64,
}

#[cfg(windows)]
static BUILDER: Mutex<Builder> = Mutex::new(Builder {
    pipelines: Vec::new(),
    whole: false,
    off: 0,
    rests: 0,
});

/// Whether `shaders` are a pipeline of the structure builder.
#[cfg(windows)]
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    use victory_shader::{Container, FourCC};
    let [shader] = shaders else { return false };
    if shader.stage != "compute" {
        return false;
    }
    let Ok(c) = Container::parse(&shader.container) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .and_then(|part| victory_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(victory_shader::spill::is_spilled))
}

/// `VICTORY_BVH_QUARANTINE=1`: what the structure builder's stages store
/// stays in the host's copies and is not copied back into title memory. A
/// check for a first run of the whole builder: a stage that stores where
/// it should not can then not reach the title's own objects (run 98), and
/// the programs that walk the structures read the host's copies anyway.
/// shortcut: not a way to run: the title also reads results back (sizes,
/// counters) and gets none, and a copy's pages are overwritten from title
/// memory when the title writes them.
#[cfg(windows)]
pub(crate) fn builder_quarantined(this: This) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    is_builder(this) && *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_QUARANTINE").is_some_and(|v| v == "1"))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
#[cfg(windows)]
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// A stage of the builder was dropped after all: none runs for the rest of
/// this frame and the next (what it fed is not there).
#[cfg(windows)]
pub(crate) fn builder_rests(why: &'static str) {
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    b.rests = crate::frame::current() + 2;
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
        tracing::warn!(why, "the ray-tracing structure builder rests for this frame and the next: its stages run all or none");
    }
}

/// At a dispatch of a builder pipeline: whether the builder runs (see
/// [`Builder`]).
#[cfg(windows)]
pub(crate) fn builder_runs() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    if !*ALLOWED.get_or_init(|| std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1")) {
        return false;
    }
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    if crate::frame::current() < b.rests {
        return false;
    }
    if b.whole {
        return true;
    }
    // Dead title pipelines no longer participate in the all-or-none set.
    // Dropping their Weak entries also keeps this bookkeeping bounded across
    // streamed pipeline creation/destruction cycles.
    b.pipelines.retain(|pipeline| pipeline.strong_count() != 0);
    if b.off == b.pipelines.len() {
        return false;
    }
    let missing: Vec<String> = b.pipelines.iter()
        .filter_map(Weak::upgrade)
        .filter(|pipeline| !make::now(pipeline))
        .map(|pipeline| make::hashes(&pipeline))
        .collect();
    if !missing.is_empty() {
        b.off = b.pipelines.len();
        tracing::warn!(
            missing = missing.len(),
            of = b.pipelines.len(),
            which = ?missing,
            "the ray-tracing structure builder stays off: not all of its programs have a host pipeline, and its stages run all or none"
        );
        return false;
    }
    b.off = 0;
    tracing::info!(
        pipelines = b.pipelines.len(),
        "the ray-tracing structure builder runs: all of its programs have host pipelines"
    );
    b.whole = true;
    // Once the complete set is ready it is immutable for this process; no
    // builder candidate references are needed after this point.
    b.pipelines.clear();
    true
}

/// Whether a console program can store to buffer memory: it has a buffer,
/// typed-buffer, scalar-memory, flat or global store or atomic, or code
/// that is not all known (an instruction of those kinds outside our table,
/// an indirect jump, code that does not decode). Stores to textures
/// (image instructions) and to the program's own scratch memory do not
/// count: neither reaches a buffer's host copy. After upstream #413,
/// which leaves scalar-memory stores out and counts image stores.
#[cfg(windows)]
fn stores(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Mubuf
            | Encoding::Mtbuf
            | Encoding::Smem
            | Encoding::Flat
            | Encoding::Global => name.is_none_or(|n| {
                (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
            }),
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

/// Whether a console program can store to memory through raw addresses
/// (`crate::memory`): a flat or global store or atomic, or code that does
/// not decode. The programs that only walk ray-tracing structures do not,
/// whatever they store through views.
#[cfg(windows)]
fn stores_by_address(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        matches!(i.encoding, Encoding::Flat | Encoding::Global)
            && i.name()
                .is_none_or(|n| (n.contains("store") || n.contains("atomic")) && !n.contains("scratch"))
    })
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    #[cfg(windows)]
    host: Arc<make::Pending>,
    /// One of the ray-tracing structure builder's ([`Builder`]).
    #[cfg(windows)]
    builder: bool,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::info!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "first bind");
    }
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
#[cfg(windows)]
pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

/// Host pipelines queued and not made yet.
#[cfg(windows)]
pub(crate) fn making() -> u64 {
    make::waiting()
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
#[cfg(all(windows, feature = "diagnostics"))]
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "VICTORY_SKIP_PIPELINES expects 16-digit shader hashes"
                );
                None
            }
        })
        .collect()
}

#[cfg(all(windows, feature = "diagnostics"))]
fn skipped_shader(p: &Pipeline) -> Option<&str> {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        let value = std::env::var("VICTORY_SKIP_PIPELINES").unwrap_or_default();
        parse_skip_hashes(&value)
    });
    if hashes.is_empty() {
        return None;
    }
    p.shaders
        .iter()
        .find(|shader| hashes.contains(&shader.hash))
        .map(|shader| shader.hash.as_str())
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn is_skipped(this: This) -> bool {
    !this.is_null() && skipped_shader(pipeline(this)).is_some()
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_drop(this: This) {
    let why = if this.is_null() {
        Some("no pipeline set".to_owned())
    } else {
        let p = pipeline(this);
        skipped_shader(p)
            .map(|hash| format!("skipped shader {hash}"))
            .or_else(|| make::missing(&p.host))
    };
    if let Some(why) = why {
        note_why(why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_why(why: String) {
    crate::capture::op(0, || format!("DROPPED {why}"));
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(HashMap::new).entry(why).or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    #[cfg(windows)] graphics: Option<Box<host::GraphicsState>>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline state");
    #[cfg(windows)]
    let host = make::shared(shaders.clone(), graphics);
    #[cfg(windows)]
    known::note(host.key(), &shaders, host.graphics.as_deref());
    #[cfg(windows)]
    make::early(&host);
    #[cfg(windows)]
    let builder = of_builder(&shaders);
    #[cfg(windows)]
    if builder {
        // Another stage: the group is looked at again at its next dispatch.
        let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
        if !b.whole {
            b.pipelines.retain(|pipeline| pipeline.strong_count() != 0);
            b.pipelines.push(Arc::downgrade(&host));
        }
    }
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        #[cfg(windows)]
        host,
        #[cfg(windows)]
        builder,
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

/// Device method 0x218: deserializes the console's FSPX compute shader
/// record into a host-consumable ACCC container.
pub(crate) extern "system" fn deserialize_compute_x(
    _: This,
    desc: *const DeserializeComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes the record (null is rejected).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let container = match compute_fspx_container(desc) {
        Ok(container) => container,
        Err(error) => {
            tracing::warn!(error = format_args!("{error:#x}"), "invalid console FSPX compute-pipeline record");
            return error;
        }
    };
    hand_out(
        vec![shader("compute", &container)],
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        // Xbox D3D12.X subobjects 25..29 are fixed-size hardware options.
        // They do not map to PC stream subobjects, but their bytes must be
        // consumed so later shader and state subobjects are not discarded.
        // Sizes are type + 4-byte-aligned payload, padded to 8 bytes.
        25 => Some((40, None)), // pixel shader options
        26 | 29 => Some((32, None)), // depth/stencil options; compute limits
        27 => Some((64, None)), // graphics shader limits
        28 => Some((16, None)), // tessellation parameters
        _ => None,
    }
}

/// Xbox slot 55: create a pipeline by applying one or more fixed-size
/// derived-state records to a pipeline previously created from a stream.
/// Records are 0x14c bytes: a u32 tag followed by the state payload.
#[cfg(windows)]
pub(crate) extern "system" fn create_derived(
    _: This,
    base: This,
    count: u32,
    records: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
    const RECORD_SIZE: usize = 0x14c;
    const MAX_RECORDS: u32 = 4;

    if out.is_null() {
        return object::E_POINTER;
    }
    // COM creation methods leave the output null on every failure.
    unsafe { out.write(std::ptr::null()) };
    if base.is_null() || records.is_null() || iid.is_null() {
        return object::E_POINTER;
    }
    if count == 0 || count > MAX_RECORDS {
        return E_INVALIDARG;
    }
    if !object::uses_table(base, &FUNCTIONS) {
        tracing::warn!(?base, "derived pipeline base is not a Victory pipeline");
        return E_FAIL;
    }

    let original = pipeline(base);
    // The stream path retains the translated shaders and normalized graphics
    // state in Pending. Desc-form PSOs do not retain enough source state to
    // derive safely, so refuse them instead of returning a false success.
    let Some(graphics) = original.host.graphics.as_deref() else {
        tracing::warn!(?base, "derived pipeline base has no retained graphics stream state");
        return E_FAIL;
    };
    let mut derived = graphics.derived_copy();
    for index in 0..count as usize {
        let record = unsafe { std::slice::from_raw_parts(records.add(index * RECORD_SIZE), RECORD_SIZE) };
        let tag = u32::from_le_bytes(record[..4].try_into().unwrap());
        if !derived.apply_derived_patch(tag, &record[4..]) {
            tracing::warn!(tag, index, "derived pipeline record is unsupported or its base state is absent");
            return E_INVALIDARG;
        }
    }

    hand_out(
        original.shaders.clone(),
        Some(Box::new(derived)),
        iid,
        out,
    )
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    #[cfg(windows)]
    let mut graphics = host::GraphicsState::default();
    let mut at = 0;
    while at < desc.size {
        // A stream's subobject header is an 8-byte type/padding pair. Do not
        // silently accept a truncated tail: the caller's next read would
        // otherwise be outside the supplied stream.
        if desc.size - at < 8 {
            tracing::warn!(
                at,
                remaining = desc.size - at,
                "truncated pipeline stream subobject header"
            );
            return E_INVALIDARG;
        }
        // SAFETY: the complete 8-byte header lies inside the stream.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject of unknown size; the rest is ignored"
            );
            break;
        };
        let Some(end) = at.checked_add(size).filter(|&end| end <= desc.size) else {
            tracing::warn!(
                kind,
                at,
                size,
                stream_size = desc.size,
                "truncated or overflowing pipeline stream subobject"
            );
            return E_INVALIDARG;
        };
        if let Some(stage) = stage {
            // SAFETY: the complete shader subobject, including its bytecode,
            // was checked to lie inside the supplied stream above.
            let code = unsafe { &*desc.stream.add(at + 8).cast::<Bytecode>() };
            shaders.extend(copy(stage, code));
        }
        #[cfg(windows)]
        // SAFETY: the complete subobject was checked to lie inside the stream.
        unsafe {
            graphics.read(kind, desc.stream.add(at))
        };
        at = end;
    }
    hand_out(
        shaders,
        #[cfg(windows)]
        Some(Box::new(graphics)),
        iid,
        out,
    )
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
/// A title pipeline referenced by a recorded draw state. The state stores
/// its interface address and can ask for its host translation again after a
/// command-list cut, so the title may not destroy the object until list reset.
#[cfg(windows)]
pub(crate) struct RetainedPipeline(usize);

// SAFETY: only the reference count is touched; Pipeline teardown is thread-safe.
#[cfg(windows)]
unsafe impl Send for RetainedPipeline {}
#[cfg(windows)]
unsafe impl Sync for RetainedPipeline {}

#[cfg(windows)]
impl RetainedPipeline {
    pub(crate) fn new(this: This) -> Option<Self> {
        if this.is_null() {
            return None;
        }
        object::add_ref(this);
        Some(Self(this as usize))
    }
}

#[cfg(windows)]
impl Drop for RetainedPipeline {
    fn drop(&mut self) {
        object::release_boxed::<Pipeline>(self.0 as This);
    }
}

extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// The Xbox pipeline's optional compute-scratch query returns an ID3DBlob
/// containing the required scratch size in KiB. A zero-sized blob is valid
/// only when native compute metadata proves SCRATCH_EN is clear.
#[cfg(windows)]
const SCRATCH_BLOB_IID: Iid = guid(
    0x8ba5_fb08,
    0x5195,
    0x40e2,
    [0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a, 0x01, 0x02],
);

#[cfg(windows)]
#[repr(C)]
struct ScratchBlob {
    object: Object,
    value: u32,
}

#[cfg(windows)]
extern "system" fn scratch_blob_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    if out.is_null() {
        return object::E_POINTER;
    }
    // SAFETY: a COM output slot is writable when non-null.
    unsafe { out.write(std::ptr::null()) };
    if !object::is(iid, &[SCRATCH_BLOB_IID]) {
        return object::E_NOINTERFACE;
    }
    object::add_ref(this);
    // SAFETY: checked non-null output slot.
    unsafe { out.write(this) };
    object::S_OK
}

#[cfg(windows)]
extern "system" fn scratch_blob_add_ref(this: This) -> u32 {
    object::add_ref(this)
}

#[cfg(windows)]
extern "system" fn scratch_blob_release(this: This) -> u32 {
    object::release_boxed::<ScratchBlob>(this)
}

#[cfg(windows)]
extern "system" fn scratch_blob_pointer(this: This) -> *mut std::ffi::c_void {
    // SAFETY: this is the header of a live ScratchBlob.
    unsafe { std::ptr::addr_of_mut!((*this.cast::<ScratchBlob>().cast_mut()).value).cast() }
}

#[cfg(windows)]
extern "system" fn scratch_blob_size(_: This) -> usize {
    std::mem::size_of::<u32>()
}

#[cfg(windows)]
static SCRATCH_BLOB_FUNCTIONS: Table<5> = Table([
    scratch_blob_query as *const (),
    scratch_blob_add_ref as *const (),
    scratch_blob_release as *const (),
    scratch_blob_pointer as *const (),
    scratch_blob_size as *const (),
]);

/// Xbox pipeline slot 0x58: the optional compute-scratch query.
///
/// The title calls this with (0, 0, &blob), then reads the first DWORD of
/// the returned ID3DBlob and multiplies it by 1024. Returning zero is safe
/// only for a known compute program whose native RSRC2 has SCRATCH_EN clear.
/// Unknown metadata and scratch-enabled programs retain E_NOTIMPL rather
/// than silently disabling required scratch memory.
#[cfg(windows)]
extern "system" fn compute_scratch(
    this: This,
    _flags: u32,
    _node_mask: u32,
    out: *mut This,
) -> HRESULT {
    if out.is_null() {
        return object::E_POINTER;
    }
    // SAFETY: checked COM output slot.
    unsafe { out.write(std::ptr::null()) };
    if this.is_null() {
        return E_INVALIDARG;
    }

    let mut found_compute = false;
    for shader in pipeline(this).shaders.iter().filter(|shader| shader.stage == "compute") {
        let Some(programs) = shader.programs() else {
            return object::E_NOTIMPL;
        };
        let mut found_native_compute = false;
        for program in &programs {
            if let victory_shader::native::StageIo::Cs(cs) = &program.io {
                found_native_compute = true;
                found_compute = true;
                if cs.rsrc2 & 1 != 0 {
                    return object::E_NOTIMPL;
                }
            }
        }
        if !found_native_compute {
            return object::E_NOTIMPL;
        }
    }
    if !found_compute {
        return object::E_NOTIMPL;
    }

    let blob = Box::new(ScratchBlob {
        object: Object::new(&SCRATCH_BLOB_FUNCTIONS),
        value: 0,
    });
    let blob = Box::into_raw(blob).cast::<Object>() as This;
    object::add_ref(blob);
    // SAFETY: checked COM output slot; the returned object owns one reference.
    unsafe { out.write(blob) };
    object::S_OK
}

/// IUnknown 3, object 4, device child 1, pipeline 3; Xbox compute scratch
/// is the console-only slot 11 (0x58).
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    #[cfg(windows)]
    {
        f[11] = compute_scratch as *const (); // 0x58
    }
    Table(f)
};

#[cfg(windows)]
pub(crate) mod host;
#[cfg(windows)]
pub mod known;
#[cfg(windows)]
mod library;
#[cfg(windows)]
mod make;

/// Lets the pipeline library's mapped file go from memory when no pipeline
/// has loaded for a while (`library::trim`); called by the host's sweep.
#[cfg(windows)]
pub(crate) fn trim_library() {
    library::trim();
}

/// The pipeline library's part of the report when the host device is
/// removed (`library::removal_note`).
#[cfg(windows)]
pub(crate) fn library_removal_note() -> String {
    library::removal_note()
}

/// Keeps compiled host pipelines, and the list of title pipelines to start
/// early, in `dir` (a folder of the cache) across runs.
#[cfg(windows)]
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    library::use_pipeline_cache(dir);
}

/// Saves the pipeline cache now if anything was added (at the end of a run).
#[cfg(windows)]
pub fn save_pipeline_cache() {
    library::save(true);
    known::flush();
}

#[cfg(test)]
mod tests {
    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    fn console_fspx_compute_records_become_accc_shader_containers() {
        let packet = [0u8; 0x1c];
        let hash = [0x5au8; 0x14];
        let code = [0x01u8, 0x02, 0x03, 0x04];
        let mut metadata = [0u8; 0x18];
        metadata[..4].copy_from_slice(&0x403u32.to_le_bytes());
        metadata[8..12].copy_from_slice(&1u32.to_le_bytes());
        let desc = DeserializeComputeHead {
            root: std::ptr::null(),
            packet: packet.as_ptr(),
            packet_size: packet.len(),
            hash: hash.as_ptr(),
            hash_size: hash.len(),
            code: code.as_ptr(),
            code_size: code.len(),
            metadata: metadata.as_ptr(),
            metadata_size: metadata.len(),
        };
        let container = compute_fspx_container(&desc).unwrap();
        let parsed = victory_shader::Container::parse(&container).unwrap();
        let accc = parsed.part(victory_shader::FourCC::ACCC).unwrap();
        assert_eq!(victory_shader::native_programs(accc.data).unwrap().len(), 1);
    }

    #[test]
    fn console_fspx_compute_records_reject_missing_required_sections() {
        let desc = DeserializeComputeHead {
            root: std::ptr::null(),
            packet: std::ptr::null(),
            packet_size: 0,
            hash: std::ptr::null(),
            hash_size: 0,
            code: std::ptr::null(),
            code_size: 0,
            metadata: std::ptr::null(),
            metadata_size: 0,
        };
        assert_eq!(compute_fspx_container(&desc), Err(E_INVALIDARG));
    }

    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    fn skip_hashes_accepts_full_hashes_only() {
        assert!(super::parse_skip_hashes(" , ").is_empty());
        assert_eq!(
            super::parse_skip_hashes(" 0123456789ABCDEF, 0123456789abcde, xyz, 0011223344556677,"),
            ["0123456789abcdef", "0011223344556677"]
        );
    }

    use super::*;
    use crate::object::{S_OK, slot};

    fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
        pipeline(p)
            .shaders
            .iter()
            .map(|s| (s.stage, s.container.clone()))
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn shader_cache_pressure_trim_keeps_live_pipelines_and_releases_unused_entries() {
        let make_shader = |bytes: &[u8]| {
            let container = bytes.to_vec();
            let hash = blake3::hash(&container);
            Arc::new(Shader {
                stage: "vertex",
                hash: hash.to_hex()[..16].to_owned(),
                content_hash: *hash.as_bytes(),
                container,
                ambient: None,
                probe: None,
                translated: OnceLock::new(),
            })
        };

        let unused_bytes = b"unused shader held only by the deduplication cache";
        let live_bytes = b"shader still referenced by a live pipeline";
        let unused = make_shader(unused_bytes);
        let live = make_shader(live_bytes);
        let host_shader = victory_shader::emit::HostShader {
            stage: victory_shader::HwStage::Ps,
            dxil: b"software shader".to_vec(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_rtases: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
        };
        let hwrt_shader = victory_shader::emit::HostShader {
            dxil: b"native ray query shader".to_vec(),
            ..host_shader.clone()
        };
        let expected_shader_bytes = host_shader.dxil.len() + b"native ray query shader".len();
        assert!(
            unused.translated.set(Some(Translated {
                host: host_shader,
                hwrt: Some(hwrt_shader),
                hwrt_blocked: false,
                threads: None,
                used: Vec::new(),
                tables: crate::draw::TablePlan::new(&[], &[]),
                stores: false,
                stores_by_address: false,
                picks: std::sync::atomic::AtomicU8::new(0),
            })).is_ok()
        );
        let unused_key = unused.content_hash;
        let live_key = live.content_hash;
        let unused_weak = Arc::downgrade(&unused);
        let live_weak = Arc::downgrade(&live);
        let live_pipeline_reference = live.clone();
        let mut cache = HashMap::from([
            (unused_key, unused),
            (live_key, live),
        ]);
        drop(cache.get(&unused_key).cloned());
        let released = trim_unused_shader_entries(&mut cache);
        assert_eq!(released[0], 1);
        assert_eq!(released[1], unused_bytes.len() as u64);
        assert_eq!(released[3], expected_shader_bytes as u64);
        assert!(unused_weak.upgrade().is_none());
        assert!(live_weak.upgrade().is_some());
        assert!(cache.contains_key(&live_key));
        assert!(Arc::ptr_eq(cache.get(&live_key).unwrap(), &live_pipeline_reference));
    }

    #[cfg(windows)]
    #[test]
    fn compute_scratch_blob_is_a_four_byte_zero_id3d_blob() {
        let blob = Box::new(ScratchBlob {
            object: Object::new(&SCRATCH_BLOB_FUNCTIONS),
            value: 0,
        });
        let this = Box::into_raw(blob).cast::<Object>() as This;
        assert_eq!(object::add_ref(this), 1);

        let mut queried = std::ptr::null();
        assert_eq!(scratch_blob_query(this, &SCRATCH_BLOB_IID, &mut queried), S_OK);
        assert_eq!(queried, this);
        assert_eq!(scratch_blob_size(this), 4);
        // SAFETY: the blob is alive through both references.
        assert_eq!(unsafe { *scratch_blob_pointer(this).cast::<u32>() }, 0);
        assert_eq!(scratch_blob_release(queried), 1);
        assert_eq!(scratch_blob_release(this), 0);
        assert_eq!(FUNCTIONS.0[11], compute_scratch as *const ());
    }

    #[test]
    fn pipelines_keep_their_shaders() {
        let (vs, ps) = ([1u8, 2, 3], [4u8; 5]);
        let none = || Bytecode {
            code: std::ptr::null(),
            size: 0,
        };
        let desc = GraphicsHead {
            root: std::ptr::null(),
            stages: [
                Bytecode {
                    code: vs.as_ptr(),
                    size: vs.len(),
                },
                Bytecode {
                    code: ps.as_ptr(),
                    size: ps.len(),
                },
                none(),
                none(),
                none(),
            ],
        };
        let mut p = std::ptr::null();
        assert_eq!(
            create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p),
            S_OK
        );
        assert_eq!(
            shaders(p),
            [("vertex", vs.to_vec()), ("pixel", ps.to_vec())]
        );
        // A second pipeline with the same pixel shader shares its container.
        let mut q = std::ptr::null();
        create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut q);
        assert!(Arc::ptr_eq(
            &pipeline(p).shaders[1],
            &pipeline(q).shaders[1]
        ));
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
    }

    /// The stream layout the title builds (title+0x86f090): root
    /// signature, five shader slots (the first a mesh shader), blend, sample
    /// mask, rasterizer, depth-stencil 1, sample description, input layout,
    /// topology, render target and depth formats: 0x2b0 bytes.
    #[test]
    fn streams_yield_their_shaders() {
        let (ms, ps) = ([9u8; 7], [4u8; 5]);
        let mut stream = vec![0u8; 0x2b0];
        let mut put = |at: usize, v: u64| stream[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for (at, kind) in [
            (0x10, 24),
            (0x28, 2),
            (0x40, 3),
            (0x58, 4),
            (0x70, 5),
            (0x88, 8),
            (0x1d8, 9),
            (0x1e0, 10),
            (0x210, 21),
            (0x250, 17),
            (0x260, 12),
            (0x278, 14),
            (0x280, 15),
            (0x2a8, 16),
        ] {
            put(at, kind);
        }
        put(0x18, ms.as_ptr() as u64);
        put(0x20, ms.len() as u64);
        put(0x30, ps.as_ptr() as u64);
        put(0x38, ps.len() as u64);
        // Topology type 3 (triangles), one render target of format 28.
        put(0x278, 14 | 3 << 32);
        put(0x280, 15 | 28 << 32);
        put(0x2a0, 1 << 32);
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut p = std::ptr::null();
        let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p);
        assert_eq!(hr, S_OK);
        assert_eq!(shaders(p), [("mesh", ms.to_vec()), ("pixel", ps.to_vec())]);
        #[cfg(windows)]
        {
            let g = pipeline(p).host.graphics.as_deref().unwrap();
            assert_eq!(g.topology.0, 3);
            assert_eq!(
                (g.targets.NumRenderTargets, g.targets.RTFormats[0].0),
                (1, 28)
            );
        }
    }
    #[cfg(windows)]
    #[test]
    fn derived_depth_record_overrides_an_omitted_stream_subobject() {
        // A root-signature subobject is enough to create a stream PSO whose
        // depth state comes from GraphicsState's effective default.
        let stream = [0u8; 16];
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut base = std::ptr::null();
        assert_eq!(
            create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut base),
            S_OK
        );
        assert!(!base.is_null());

        // Xbox slot 55 record: tag 0 (depth/stencil), then its POD payload.
        // The payload starts four bytes after the record pointer, so the
        // implementation must read it unaligned.
        let mut record = vec![0u8; 0x14c];
        let depth = windows::Win32::Graphics::Direct3D12::D3D12_DEPTH_STENCIL_DESC {
            DepthEnable: false.into(),
            StencilReadMask: 0x35,
            StencilWriteMask: 0x57,
            ..Default::default()
        };
        unsafe {
            record[4..]
                .as_mut_ptr()
                .cast::<windows::Win32::Graphics::Direct3D12::D3D12_DEPTH_STENCIL_DESC>()
                .write_unaligned(depth);
        }

        let mut derived = std::ptr::null();
        assert_eq!(
            create_derived(
                std::ptr::null(),
                base,
                1,
                record.as_ptr(),
                &PIPELINE_IIDS[0],
                &mut derived,
            ),
            S_OK
        );
        assert!(!derived.is_null());
        let graphics = pipeline(derived).host.graphics.as_deref().unwrap();
        assert!(!graphics.depth.DepthEnable.as_bool());
        assert_eq!(graphics.depth.StencilReadMask, 0x35);
        assert_eq!(graphics.depth.StencilWriteMask, 0x57);

        assert_eq!(slot::<extern "system" fn(This) -> u32>(derived, 0x10)(derived), 0);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(base, 0x10)(base), 0);
    }


}


#[cfg(test)]
mod console_subobject_tests {
    use super::{PIPELINE_IIDS, StreamDesc, create_stream, subobject};

    #[test]
    fn stream_parser_rejects_truncated_known_subobjects() {
        // A vertex subobject occupies 24 bytes (type/padding plus Bytecode),
        // but this stream supplies only its 16-byte header.
        let mut stream = [0u8; 16];
        stream[..4].copy_from_slice(&1u32.to_le_bytes());
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut pipeline = std::ptr::null();
        assert_eq!(
            create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut pipeline),
            super::E_INVALIDARG
        );
        assert!(pipeline.is_null());
    }

    #[test]
    fn stream_parser_rejects_a_truncated_subobject_header() {
        let stream = [0u8; 4];
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut pipeline = std::ptr::null();
        assert_eq!(
            create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut pipeline),
            super::E_INVALIDARG
        );
        assert!(pipeline.is_null());
    }

    #[test]
    fn xbox_console_subobjects_25_through_29_are_sized_and_skipped() {
        for (kind, size) in [(25, 40), (26, 32), (27, 64), (28, 16), (29, 32)] {
            assert_eq!(subobject(kind), Some((size, None)), "Xbox subobject {kind}");
        }
    }

    #[test]
    fn unknown_console_subobjects_remain_rejected() {
        for kind in [30, 100, 101, 102] {
            assert_eq!(subobject(kind), None, "unknown Xbox subobject {kind}");
        }
    }
}
