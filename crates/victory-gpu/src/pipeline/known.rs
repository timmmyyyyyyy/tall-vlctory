//! Every pipeline the title has ever created, kept on disk by default
//! (disable with `VICTORY_PIPELINE_BOOK=0`), and their host pipelines made ahead of a run
//! (`victory warm`), so that the driver's own cache on disk has them before
//! a draw asks for one.
//!
//! The title creates 84,000 pipelines while it loads and draws with some
//! 2,000 of them; which ones is known from earlier runs (`library`), and
//! those are made during loading. One met for the first time (a place never
//! seen, or everything after a change of the translator or of the driver) is
//! compiled when a draw wants it. Making all of them in the running title
//! (`VICTORY_EARLY_ALL=1`) ended it inside the driver's compiler; made here,
//! a compiler that crashes or hangs ends a child process, costs that pipeline
//! alone and is named in `warm-bad.txt`.
//!
//! The shader sidecar `known-shaders.bin` stores each title shader container
//! by stage and content hash. The legacy `known-pipelines.bin` stores framed
//! pipeline records. The canonical portable recipe database,
//! `../pso/pso_recipes.bin`, stores those same pipeline descriptions with
//! versioning and per-record integrity checks. It contains no shader bytecode
//! or driver-compiled PSOs; shader containers are resolved from the sidecar.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

mod writer;
pub(crate) mod pso_recipes;

const SHADERS: &str = "known-shaders.bin";
const PIPELINES: &str = "known-pipelines.bin";
/// Compiler crashes and hangs recorded by `victory warm` and the runtime guard.
pub const WARM_BAD_FILE: &str = "warm-bad.txt";
/// Stages by their number in the files.
const STAGES: [&str; 8] =
    ["vertex", "pixel", "domain", "hull", "geometry", "compute", "amplification", "mesh"];

static WARM_TRANSLATED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Number of warm-worker pipeline records whose shader stages all translated.
pub fn translated_count() -> u64 {
    WARM_TRANSLATED.load(std::sync::atomic::Ordering::Relaxed)
}

/// A compute pipeline reconstructed from a native PSIN/FSPX record.
/// The pipeline identifier is retained only in the provenance sidecar.
pub struct OfflineComputeRecord<'a> {
    pub pipeline_id: u64,
    pub packet: &'a [u8],
    pub hash: Option<&'a [u8]>,
    pub code: &'a [u8],
    pub metadata: &'a [u8],
}

/// Counts for the offline import; live pipeline recording remains independent.
#[derive(Clone, Copy, Debug, Default)]
pub struct OfflineComputeImport {
    pub discovered: usize,
    pub validated: usize,
    pub rejected: usize,
    pub added: usize,
}

/// Import native compute records into the existing warm-worker sidecars while
/// keeping their source identity in a separate provenance file. The pipeline
/// key exactly matches Pending::new: BLAKE3("compute" || first-16-hex-char
/// shader identity), truncated to the first 128 bits.
pub fn import_offline_compute(
    dir: &Path,
    records: &[OfflineComputeRecord<'_>],
) -> std::io::Result<OfflineComputeImport> {
    use std::io::{Error, ErrorKind};
    const PROVENANCE: &str = "offline-compute-provenance.txt";
    const MAX_IMPORTS: usize = 100_000;
    const MAX_CONTAINER: usize = 256 << 20;
    if records.len() > MAX_IMPORTS {
        return Err(Error::new(ErrorKind::InvalidData, "too many offline compute PSOs"));
    }
    std::fs::create_dir_all(dir)?;
    let shader_path = dir.join(SHADERS);
    let pipeline_path = dir.join(PIPELINES);
    let mut shader_hashes = HashSet::new();
    let shader_end = walk_shaders(dir, |_, hash, _, _| { shader_hashes.insert(hash); });
    let mut pipeline_keys = HashSet::new();
    let pipeline_end = walk_pipelines(dir, |_, entry| {
        if let Some(key) = entry.first_chunk::<16>() { pipeline_keys.insert(*key); }
    });
    for (path, end) in [(&shader_path, shader_end), (&pipeline_path, pipeline_end)] {
        match std::fs::OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => {
                if file.metadata()?.len() > end {
                    file.set_len(end)?;
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let provenance_path = dir.join(PROVENANCE);
    let old_provenance = match std::fs::read_to_string(&provenance_path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let mut provenance_seen: HashSet<String> = old_provenance.lines().map(str::to_owned).collect();
    let mut provenance_new = Vec::new();
    if old_provenance.is_empty() {
        provenance_new.extend_from_slice(b"# offline-compute-provenance 1\n");
    }
    let mut new_shaders = Vec::new();
    let mut new_pipelines = Vec::new();
    let mut result = OfflineComputeImport { discovered: records.len(), ..Default::default() };
    for record in records {
        let container = match super::compute_fspx_container_parts(
            record.packet, record.hash, record.code, record.metadata,
        ) {
            Ok(container) if container.len() <= MAX_CONTAINER => container,
            _ => { result.rejected += 1; continue; }
        };
        result.validated += 1;
        let content_hash = *blake3::hash(&container).as_bytes();
        let shader_identity = content_hash[..8].iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let mut key_hash = blake3::Hasher::new();
        key_hash.update(b"compute");
        key_hash.update(shader_identity.as_bytes());
        let key_digest = key_hash.finalize();
        let mut key = [0u8; 16];
        key.copy_from_slice(&key_digest.as_bytes()[..16]);
        let key_hex = key.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let hash_hex = content_hash.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let provenance = format!("{:016x}\t{}\t{}", record.pipeline_id, key_hex, hash_hex);
        if provenance_seen.insert(provenance.clone()) {
            provenance_new.extend_from_slice(provenance.as_bytes());
            provenance_new.push(b'\n');
        }
        if !shader_hashes.contains(&content_hash) {
            let size = u32::try_from(container.len())
                .map_err(|_| Error::new(ErrorKind::InvalidData, "offline compute container exceeds u32"))?;
            new_shaders.push(5u8);
            new_shaders.extend_from_slice(&content_hash);
            new_shaders.extend_from_slice(&size.to_le_bytes());
            new_shaders.extend_from_slice(&container);
            shader_hashes.insert(content_hash);
        }
        if pipeline_keys.contains(&key) {
            continue;
        }
        let mut entry = Vec::with_capacity(16 + 1 + 1 + 32 + 1);
        entry.extend_from_slice(&key);
        entry.push(1); // one compute shader
        entry.push(5); // STAGES[5] = compute
        entry.extend_from_slice(&content_hash);
        entry.push(0); // no graphics state
        let size = u32::try_from(entry.len())
            .map_err(|_| Error::new(ErrorKind::InvalidData, "offline pipeline entry exceeds u32"))?;
        new_pipelines.extend_from_slice(&size.to_le_bytes());
        new_pipelines.extend_from_slice(&entry);
        pipeline_keys.insert(key);
        result.added += 1;
    }
    // Provenance goes first: if a later sidecar append is interrupted, a
    // subsequent prepare can safely finish the missing shader/pipeline entry.
    if !provenance_new.is_empty() {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&provenance_path)?;
        file.write_all(&provenance_new)?;
        file.sync_data()?;
    }
    if !new_shaders.is_empty() {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&shader_path)?;
        file.write_all(&new_shaders)?;
        file.sync_data()?;
    }
    if !new_pipelines.is_empty() {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&pipeline_path)?;
        file.write_all(&new_pipelines)?;
        file.sync_data()?;
    }
    Ok(result)
}

/// Snapshot of actual D3D12 pipeline-library hits and driver PSO creations.
pub fn host_pipeline_counts() -> (u64, u64) {
    (
        super::library::LOADED.load(std::sync::atomic::Ordering::Relaxed),
        super::library::MADE.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Pipeline recording is on by default; `VICTORY_PIPELINE_BOOK=0` disables it.
fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var_os("VICTORY_PIPELINE_BOOK").is_some_and(|v| v == "0"))
}

/// The pipeline book is optional persistent warmup data. Keep its
/// in-memory deduplication sets and pending append buffer bounded.
const BOOK_MAX_PIPELINES: usize = 100_000;
const BOOK_MAX_SHADERS: usize = 250_000;
const BOOK_MAX_PENDING_BYTES: usize = 64 << 20;

fn book_admits(
    pipelines: usize,
    shaders: usize,
    added_shaders: usize,
    pending_bytes: usize,
    append_bytes: usize,
) -> bool {
    pipelines < BOOK_MAX_PIPELINES
        && shaders.checked_add(added_shaders).is_some_and(|n| n <= BOOK_MAX_SHADERS)
        && pending_bytes.checked_add(append_bytes).is_some_and(|n| n <= BOOK_MAX_PENDING_BYTES)
}

struct Book {
    dir: PathBuf,
    keys: HashSet<[u8; 16]>,
    shaders: HashSet<[u8; 32]>,
    /// Not yet written: shaders, then pipelines.
    new: [Vec<u8>; 2],
    added: usize,
}

#[cfg(test)]
mod book_limit_tests {
    use super::{BOOK_MAX_PENDING_BYTES, BOOK_MAX_PIPELINES, BOOK_MAX_SHADERS, book_admits};

    #[test]
    fn book_indexes_and_pending_append_bytes_have_hard_limits() {
        assert!(book_admits(0, 0, 1, 0, 1));
        assert!(!book_admits(BOOK_MAX_PIPELINES, 0, 0, 0, 0));
        assert!(!book_admits(0, BOOK_MAX_SHADERS, 1, 0, 0));
        assert!(!book_admits(0, 0, 0, BOOK_MAX_PENDING_BYTES, 1));
        assert!(!book_admits(0, usize::MAX, 1, 0, 0));
    }
}

struct Recorder {
    book: Mutex<Book>,
    writer: writer::Writer,
}

static BOOK: OnceLock<Option<Recorder>> = OnceLock::new();

fn book() -> Option<&'static Recorder> {
    BOOK.get_or_init(|| {
        let dir = super::library::folder().filter(|_| on())?;
        std::fs::create_dir_all(&dir).ok()?;
        let mut keys = HashSet::new();
        let mut shaders = HashSet::new();
        let mut too_many = false;
        let ends = [
            walk_shaders(&dir, |_, hash, _, _| {
                if shaders.len() < BOOK_MAX_SHADERS {
                    let _ = shaders.insert(hash);
                } else {
                    too_many = true;
                }
            }),
            walk_pipelines(&dir, |_, bytes| {
                if let Some(key) = bytes.first_chunk::<16>() {
                    if keys.len() < BOOK_MAX_PIPELINES {
                        keys.insert(*key);
                    } else {
                        too_many = true;
                    }
                }
            }),
        ];
        if too_many {
            tracing::warn!(
                max_pipelines = BOOK_MAX_PIPELINES,
                max_shaders = BOOK_MAX_SHADERS,
                "pipeline book disabled for this run: existing sidecar exceeds bounded in-memory index limits"
            );
            return None;
        }
        for (file, end) in [SHADERS, PIPELINES].iter().zip(ends) {
            let path = dir.join(file);
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > end)
                && let Ok(f) = std::fs::OpenOptions::new().write(true).open(&path)
            {
                let _ = f.set_len(end);
            }
        }
        tracing::info!(pipelines = keys.len(), shaders = shaders.len(), "title pipelines known from earlier runs");
        Some(Recorder {
            writer: writer::Writer::start(flush).ok()?,
            book: Mutex::new(Book { dir, keys, shaders, new: Default::default(), added: 0 }),
        })
    })
    .as_ref()
}

/// The title created a pipeline.
pub(super) fn note(key: &str, shaders: &[Arc<Shader>], graphics: Option<&GraphicsState>) {
    let Some(recorder) = book() else { return };
    let mut id = [0u8; 16];
    for (at, b) in id.iter_mut().enumerate() {
        *b = key.get(2 * at..2 * at + 2).and_then(|x| u8::from_str_radix(x, 16).ok()).unwrap_or(0);
    }
    let mut book = recorder.book.lock().unwrap_or_else(|e| e.into_inner());
    if shaders.is_empty() || book.keys.contains(&id) {
        return;
    }

    let added_shaders = shaders
        .iter()
        .filter(|shader| !book.shaders.contains(&shader.content_hash))
        .count();
    let new_shader_bytes = shaders
        .iter()
        .filter(|shader| !book.shaders.contains(&shader.content_hash))
        .try_fold(0usize, |bytes, shader| {
            bytes.checked_add(37)?.checked_add(shader.container.len())
        });
    let Some(new_shader_bytes) = new_shader_bytes else {
        return;
    };

    let mut entry = id.to_vec();
    entry.push(shaders.len() as u8);
    for shader in shaders {
        let stage = STAGES.iter().position(|&x| x == shader.stage).unwrap_or(0) as u8;
        entry.push(stage);
        entry.extend(shader.content_hash);
    }
    entry.push(u8::from(graphics.is_some()));
    if let Some(graphics) = graphics {
        graphics.put(&mut entry);
    }
    let Some(pipeline_bytes) = entry.len().checked_add(4) else {
        return;
    };
    let pending_bytes = book.new[0].len().saturating_add(book.new[1].len());
    if !book_admits(
        book.keys.len(),
        book.shaders.len(),
        added_shaders,
        pending_bytes,
        new_shader_bytes.saturating_add(pipeline_bytes),
    ) || book.keys.try_reserve(1).is_err()
        || book.shaders.try_reserve(added_shaders).is_err()
        || book.new[0].try_reserve(new_shader_bytes).is_err()
        || book.new[1].try_reserve(pipeline_bytes).is_err()
    {
        return;
    }

    book.keys.insert(id);
    for shader in shaders {
        let hash = shader.content_hash;
        if book.shaders.insert(hash) {
            let stage = STAGES.iter().position(|&x| x == shader.stage).unwrap_or(0) as u8;
            let new = &mut book.new[0];
            new.push(stage);
            new.extend(hash);
            new.extend((shader.container.len() as u32).to_le_bytes());
            new.extend(&shader.container);
        }
    }
    book.new[1].extend((entry.len() as u32).to_le_bytes());
    book.new[1].extend(entry);
    book.added += 1;
}

/// Appends pipelines noted since the last successful write, if the book is active.
pub fn flush() {
    let Some(Some(recorder)) = BOOK.get() else { return };
    flush_book(&recorder.book);
}

/// Gives the existing writer a short chance to save after the fatal GPU report.
pub fn flush_on_gpu_failure() {
    if let Some(Some(recorder)) = BOOK.get() {
        recorder.writer.request_flush(std::time::Duration::from_millis(250));
    }
}

fn flush_book(book: &Mutex<Book>) {
    // The timer and shutdown may both flush. Keep their writes in order while
    // allowing the title to note more pipelines during disk I/O.
    static WRITER: Mutex<()> = Mutex::new(());
    let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, mut new, added) = {
        let mut book = book.lock().unwrap_or_else(|e| e.into_inner());
        if book.added == 0 {
            return;
        }
        (book.dir.clone(), std::mem::take(&mut book.new), std::mem::take(&mut book.added))
    };
    let recipes = {
        let bytes = &new[1];
        let mut at = 0usize;
        let mut recipes = Vec::new();
        while let Some(head) = bytes.get(at..at.saturating_add(4)) {
            let size = u32::from_le_bytes(head.try_into().expect("four-byte pipeline record length")) as usize;
            let Some(end) = at.checked_add(4).and_then(|n| n.checked_add(size)) else { break };
            let Some(entry) = bytes.get(at + 4..end) else { break };
            recipes.push(entry.to_vec());
            at = end;
        }
        recipes
    };
    for (file, bytes) in [SHADERS, PIPELINES].into_iter().zip(&mut new) {
        if bytes.is_empty() {
            continue;
        }
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(file))
            .and_then(|f| append_bytes(f, bytes));
        if let Err(e) = written {
            let mut book = book.lock().unwrap_or_else(|e| e.into_inner());
            for (mut older, newer) in new.into_iter().zip(&mut book.new) {
                if !older.is_empty() {
                    older.append(newer);
                    *newer = older;
                }
            }
            book.added += added;
            drop(book);
            tracing::warn!(error = %e, file, "keeping unwritten title pipelines for retry");
            return;
        }
    }
    // Publish recipes only after the shader and pipeline sidecars were
    // appended successfully, so every referenced shader is already durable.
    for recipe in recipes {
        if let Err(error) = pso_recipes::record(&dir, &recipe) {
            tracing::warn!(error = %error, "could not durably record portable PSO recipe");
        }
    }
    tracing::info!(pipelines = added, "title pipelines written down");
}

/// A failed append may already have written a prefix of a record.
fn append_bytes(mut out: impl Write, bytes: &mut Vec<u8>) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    let mut written = 0;
    let result = loop {
        if written == bytes.len() {
            break Ok(());
        }
        match out.write(&bytes[written..]) {
            Ok(0) => break Err(Error::from(ErrorKind::WriteZero)),
            Ok(n) => written += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => break Err(e),
        }
    };
    bytes.drain(..written);
    result
}

/// Calls `f` with each container's stage, hash, place and length; where the
/// last whole one ends.
fn walk_shaders(dir: &Path, mut f: impl FnMut(u8, [u8; 32], u64, u32)) -> u64 {
    let path = dir.join(SHADERS);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(error) => {
            tracing::warn!(path = %path.display(), error = %error, "could not read known shader sidecar");
            return 0;
        }
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let mut file = std::io::BufReader::new(file);
    let mut at = 0;
    let mut head = [0u8; 37];
    while file.read_exact(&mut head).is_ok() {
        let size = u32::from_le_bytes([head[33], head[34], head[35], head[36]]);
        if at + 37 + u64::from(size) > len || file.seek_relative(i64::from(size)).is_err() {
            break;
        }
        let mut hash = [0; 32];
        hash.copy_from_slice(&head[1..33]);
        f(head[0], hash, at + 37, size);
        at += 37 + u64::from(size);
    }
    at
}

/// Calls `f` with each pipeline's number and entry; where the last whole one
/// ends.
fn walk_pipelines(dir: &Path, mut f: impl FnMut(usize, &[u8])) -> u64 {
    let path = dir.join(PIPELINES);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(error) => {
            tracing::warn!(path = %path.display(), error = %error, "could not read known pipeline sidecar");
            return 0;
        }
    };
    let (mut at, mut n) = (0, 0);
    while let Some(head) = bytes.get(at..at + 4) {
        let size = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let Some(entry) = bytes.get(at + 4..at + 4 + size) else { break };
        f(n, entry);
        (at, n) = (at + 4 + size, n + 1);
    }
    at as u64
}

/// How many pipelines are known in `dir`.
pub fn count(dir: &Path) -> usize {
    match pso_recipes::entries(dir) {
        Ok(entries) => entries.len(),
        Err(error) => {
            tracing::warn!(error = %error, "could not read portable PSO recipes; falling back to legacy pipeline sidecar");
            let mut n = 0;
            walk_pipelines(dir, |_, _| n += 1);
            n
        }
    }
}

/// The key of each portable pipeline recipe, as the early list has it.
pub fn keys(dir: &Path) -> Vec<String> {
    let entries = match pso_recipes::entries(dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(error = %error, "could not read portable PSO recipes; falling back to legacy pipeline sidecar");
            let mut all = Vec::new();
            walk_pipelines(dir, |_, e| all.push(e.to_vec()));
            all
        }
    };
    entries.iter().map(|e| {
        e.get(..16).unwrap_or_default().iter().map(|b| format!("{b:02x}")).collect()
    }).collect()
}

/// What a driver's cached pipelines depend on besides the title's: the
/// translator with its settings, and the driver.
pub fn fingerprint() -> String {
    let mut h = blake3::Hasher::new();
    h.update(&crate::shader_cache::translation());
    if let Some(host) = crate::host::host() {
        h.update(&host.driver().to_le_bytes());
    }
    h.finalize().to_hex()[..16].to_owned()
}

/// Whether `warm-bad.txt` is ignored (`VICTORY_WARM_BAD=0`).
pub fn bad_list_disabled() -> bool {
    std::env::var_os("VICTORY_WARM_BAD").is_some_and(|v| v == "0")
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Formats a `warm-bad.txt` entry with the pipeline key in column one (so
/// older binaries still quarantine the key) and a tagged fingerprint so
/// driver or translator updates retry it automatically.
pub fn format_bad_entry(key: &str, fingerprint: &str, reason: &str) -> String {
    if reason.is_empty() {
        format!("{key} fp={fingerprint}")
    } else {
        format!("{key} fp={fingerprint} {reason}")
    }
}

/// Pipeline keys from `warm-bad.txt` that apply to `fingerprint`.
///
/// Blank lines and `#` comments are ignored. Entries tagged with a
/// fingerprint (`<key> fp=<16-hex-fingerprint> ...`, or
/// `<16-hex-fingerprint> <32-hex-key> ...`) apply only when their
/// fingerprint matches `fingerprint`, so a driver or translator update
/// automatically retries them. Legacy or manually added bare-key lines
/// (`<key> ...`) continue to apply regardless of fingerprint.
/// Bound compiler-quarantine history so a damaged or long-running
/// warm-bad.txt cannot become an unbounded process-lifetime HashSet.
const MAX_BAD_KEYS: usize = 4096;
const MAX_BAD_KEY_BYTES: usize = 128;

fn insert_bad_key(keys: &mut HashSet<String>, key: &str) {
    if key.len() <= MAX_BAD_KEY_BYTES && (keys.len() < MAX_BAD_KEYS || keys.contains(key)) {
        keys.insert(key.to_owned());
    }
}

pub fn parse_bad_keys(text: &str, fingerprint: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    // warm-bad.txt is append-only: retain the newest entries when the
    // bounded history is larger than our in-memory quarantine set.
    for line in text.lines().rev() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        if let Some(second) = parts.next() {
            if let Some(fp) = second.strip_prefix("fp=")
                && is_hex(fp, 16)
            {
                if fp == fingerprint {
                    insert_bad_key(&mut keys, first);
                }
                continue;
            }
            if is_hex(first, 16) && is_hex(second, 32) {
                if first == fingerprint {
                    insert_bad_key(&mut keys, second);
                }
                continue;
            }
        }
        insert_bad_key(&mut keys, first);
    }
    keys
}

/// The translations of earlier runs are in `dir` (the pipeline library is
/// not used: what is made here is the driver's to keep).
pub fn use_translations(dir: PathBuf) {
    crate::shader_cache::use_shader_cache(dir);
}

/// Makes the host pipelines of those of `which` (indices in the recipe database) and
/// lets each go again: the driver's cache on disk keeps them. `each` is told
/// the number before, and what came of it after: milliseconds and whether
/// there is one.
pub fn make(
    dir: &Path,
    which: &[usize],
    mut each: impl FnMut(usize, Option<(f64, bool)>),
) -> std::io::Result<()> {
    // Shader containers remain in known-shaders.bin. Portable pipeline
    // descriptions come from pso_recipes.bin; older installations are
    // migrated from known-pipelines.bin on first read.
    let shader_path = dir.join(SHADERS);
    std::fs::File::open(&shader_path).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("opening pipeline shader sidecar {}: {error}", shader_path.display()),
        )
    })?;
    let recipes = pso_recipes::entries(dir)?;
    let mut places = HashMap::new();
    walk_shaders(dir, |stage, hash, at, len| { let _ = places.insert(hash, (stage, at, len)); });
    let mut file = std::fs::File::open(&shader_path)?;
    let mut entries = HashMap::new();
    for n in which {
        if let Some(entry) = recipes.get(*n) {
            entries.insert(*n, entry.clone());
        }
    }
    let mut read = |hash: &[u8; 32]| {
        let &(_, at, len) = places.get(hash)?;
        let mut bytes = vec![0; len as usize];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    };
    for n in which {
        let Some(entry) = entries.get(n) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("pipeline record {n} is absent from {}", dir.join(PIPELINES).display()),
            ));
        };
        each(*n, None);
        let began = std::time::Instant::now();
        let Some((shaders, graphics)) = parse(entry, &mut read) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "pipeline record {n} is malformed or references a missing shader in {}",
                    dir.display()
                ),
            ));
        };
        let translated = !shaders.is_empty() && shaders.iter().all(|shader| shader.translated().is_some());
        if translated {
            WARM_TRANSLATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let mut driver_oom = false;
        let made = HostPipeline::new(&shaders, graphics.as_deref(), &mut driver_oom).is_some();
        each(*n, Some((began.elapsed().as_secs_f64() * 1e3, made)));
    }
    Ok(())
}

#[allow(clippy::type_complexity)]
fn parse(
    entry: &[u8],
    read: &mut impl FnMut(&[u8; 32]) -> Option<Vec<u8>>,
) -> Option<(Vec<Arc<Shader>>, Option<Box<GraphicsState>>)> {
    let mut rest = entry.get(16..)?;
    let (&count, after) = rest.split_first()?;
    rest = after;
    let mut shaders = Vec::new();
    for _ in 0..count {
        let (head, after) = rest.split_first_chunk::<33>()?;
        rest = after;
        let mut hash = [0; 32];
        hash.copy_from_slice(&head[1..]);
        shaders.push(super::shader(STAGES.get(usize::from(head[0]))?, &read(&hash)?));
    }
    let (&graphics, rest) = rest.split_first()?;
    let g = match graphics {
        0 => None,
        _ => Some(Box::new(GraphicsState::get(rest)?)),
    };
    Some((shaders, g))
}

/// Calls `$f` with each number of a graphics state but its input elements',
/// as a place of 32 bits, in one order.
macro_rules! numbers {
    ($g:expr, $f:ident) => {{
        $f!($g.blend.AlphaToCoverageEnable.0);
        $f!($g.blend.IndependentBlendEnable.0);
        for t in &mut $g.blend.RenderTarget {
            $f!(t.BlendEnable.0);
            $f!(t.LogicOpEnable.0);
            $f!(t.SrcBlend.0);
            $f!(t.DestBlend.0);
            $f!(t.BlendOp.0);
            $f!(t.SrcBlendAlpha.0);
            $f!(t.DestBlendAlpha.0);
            $f!(t.BlendOpAlpha.0);
            $f!(t.LogicOp.0);
            $f!(t.RenderTargetWriteMask);
        }
        $f!($g.sample_mask);
        $f!($g.rasterizer.FillMode.0);
        $f!($g.rasterizer.CullMode.0);
        $f!($g.rasterizer.FrontCounterClockwise.0);
        $f!($g.rasterizer.DepthBias);
        $f!($g.rasterizer.DepthClipEnable.0);
        $f!($g.rasterizer.MultisampleEnable.0);
        $f!($g.rasterizer.AntialiasedLineEnable.0);
        $f!($g.rasterizer.ForcedSampleCount);
        $f!($g.rasterizer.ConservativeRaster.0);
        $f!($g.depth.DepthEnable.0);
        $f!($g.depth.DepthWriteMask.0);
        $f!($g.depth.DepthFunc.0);
        $f!($g.depth.StencilEnable.0);
        $f!($g.depth.StencilReadMask);
        $f!($g.depth.StencilWriteMask);
        for face in [&mut $g.depth.FrontFace, &mut $g.depth.BackFace] {
            $f!(face.StencilFailOp.0);
            $f!(face.StencilDepthFailOp.0);
            $f!(face.StencilPassOp.0);
            $f!(face.StencilFunc.0);
        }
        $f!($g.strip_cut.0);
        $f!($g.topology.0);
        $f!($g.targets.NumRenderTargets);
        for format in &mut $g.targets.RTFormats {
            $f!(format.0);
        }
        $f!($g.depth_format.0);
        $f!($g.samples.Count);
        $f!($g.samples.Quality);
    }};
}

impl GraphicsState {
    /// The state as bytes.
    fn put(&self, out: &mut Vec<u8>) {
        out.push(u8::from(self.depth_bounds));
        for f in [self.rasterizer.DepthBiasClamp, self.rasterizer.SlopeScaledDepthBias] {
            out.extend(f.to_le_bytes());
        }
        let mut plain = GraphicsState {
            blend: self.blend,
            sample_mask: self.sample_mask,
            rasterizer: self.rasterizer,
            depth: self.depth,
            strip_cut: self.strip_cut,
            topology: self.topology,
            targets: self.targets,
            depth_format: self.depth_format,
            samples: self.samples,
            ..Default::default()
        };
        macro_rules! write {
            ($x:expr) => {
                out.extend(($x as u32).to_le_bytes())
            };
        }
        numbers!(plain, write);
        out.push(self.inputs.len() as u8);
        for (e, name) in self.inputs.iter().zip(&self.names) {
            let name = name.as_bytes();
            out.push(name.len() as u8);
            out.extend(name);
            for v in [
                e.SemanticIndex,
                e.Format.0 as u32,
                e.InputSlot,
                e.AlignedByteOffset,
                e.InputSlotClass.0 as u32,
                e.InstanceDataStepRate,
            ] {
                out.extend(v.to_le_bytes());
            }
        }
    }

    fn get(bytes: &[u8]) -> Option<GraphicsState> {
        let mut g = GraphicsState::default();
        let (&bounds, mut rest) = bytes.split_first()?;
        g.depth_bounds = bounds != 0;
        let mut next = || {
            let (head, after) = rest.split_first_chunk::<4>()?;
            rest = after;
            Some(u32::from_le_bytes(*head))
        };
        g.rasterizer.DepthBiasClamp = f32::from_bits(next()?);
        g.rasterizer.SlopeScaledDepthBias = f32::from_bits(next()?);
        macro_rules! read {
            ($x:expr) => {
                $x = next()? as _
            };
        }
        numbers!(g, read);
        let (&count, mut rest) = rest.split_first()?;
        let mut elements = Vec::new();
        for _ in 0..count {
            let (&len, after) = rest.split_first()?;
            let (name, after) = after.split_at_checked(usize::from(len))?;
            let (numbers, after) = after.split_first_chunk::<24>()?;
            rest = after;
            let mut v = [0u32; 6];
            for (v, b) in v.iter_mut().zip(numbers.chunks_exact(4)) {
                *v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            }
            elements.push((CString::new(name).ok()?, v));
        }
        g.names = elements.iter().map(|e| e.0.clone()).collect();
        g.inputs = g
            .names
            .iter()
            .zip(&elements)
            .map(|(name, (_, v))| D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(name.as_ptr().cast()),
                SemanticIndex: v[0],
                Format: DXGI_FORMAT(v[1] as i32),
                InputSlot: v[2],
                AlignedByteOffset: v[3],
                InputSlotClass: D3D12_INPUT_CLASSIFICATION(v[4] as i32),
                InstanceDataStepRate: v[5],
            })
            .collect();
        Some(g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_compute_import_deduplicates_and_matches_runtime_pipeline_key() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();
        let packet = vec![0x11; 0x1c];
        let code = vec![0x22; 4];
        let metadata = vec![0x33; 0x18];
        let records = [
            OfflineComputeRecord {
                pipeline_id: 0x1234,
                packet: &packet,
                hash: None,
                code: &code,
                metadata: &metadata,
            },
            OfflineComputeRecord {
                pipeline_id: 0x5678,
                packet: &packet,
                hash: None,
                code: &code,
                metadata: &metadata,
            },
        ];

        let first = import_offline_compute(&dir, &records).unwrap();
        assert_eq!(first.discovered, 2);
        assert_eq!(first.validated, 2);
        assert_eq!(first.rejected, 0);
        assert_eq!(first.added, 1);
        assert_eq!(count(&dir), 1);
        let provenance = std::fs::read_to_string(
            dir.join("offline-compute-provenance.txt"),
        ).unwrap();
        assert_eq!(provenance.lines().next(), Some("# offline-compute-provenance 1"));
        assert_eq!(provenance.lines().count(), 3);

        let container = super::super::compute_fspx_container_parts(
            &packet, None, &code, &metadata,
        ).unwrap();
        let content_hash = *blake3::hash(&container).as_bytes();
        let hash = content_hash[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let shader = std::sync::Arc::new(super::super::Shader {
            stage: "compute",
            hash,
            content_hash,
            container,
            #[cfg(windows)]
            ambient: None,
            #[cfg(windows)]
            probe: None,
            #[cfg(windows)]
            translated: std::sync::OnceLock::new(),
        });
        let runtime = super::super::make::Pending::new(vec![shader], None);
        assert_eq!(keys(&dir), vec![runtime.key().to_owned()]);

        let second = import_offline_compute(&dir, &records).unwrap();
        assert_eq!(second.validated, 2);
        assert_eq!(second.added, 0);
        assert_eq!(count(&dir), 1);
        assert_eq!(
            std::fs::read_to_string(dir.join("offline-compute-provenance.txt"))
                .unwrap()
                .lines()
                .count(),
            3
        );
    }

    #[test]
    fn failed_open_retries_before_later_records() {
        for blocked in [SHADERS, PIPELINES] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let book = Mutex::new(Book {
                dir: dir.into(),
                keys: HashSet::new(),
                shaders: HashSet::new(),
                new: [vec![1], vec![11]],
                added: 1,
            });
            std::fs::create_dir(dir.join(blocked)).unwrap();
            flush_book(&book);
            std::fs::remove_dir(dir.join(blocked)).unwrap();
            {
                let mut b = book.lock().unwrap();
                assert_eq!(b.added, 1);
                b.new[0].push(2);
                b.new[1].push(12);
                b.added += 1;
            }
            flush_book(&book);
            flush_book(&book);
            assert_eq!(std::fs::read(dir.join(SHADERS)).unwrap(), [1, 2]);
            assert_eq!(std::fs::read(dir.join(PIPELINES)).unwrap(), [11, 12]);
            assert_eq!(book.lock().unwrap().added, 0);
        }
    }

    #[test]
    fn a_short_write_keeps_only_the_unwritten_suffix() {
        let mut pending = vec![1, 2, 3, 4, 5];
        let mut first = [0; 2];
        // A fixed-size output accepts the prefix, then returns Ok(0).
        let err = append_bytes(&mut first[..], &mut pending).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
        assert_eq!(first, [1, 2]);
        assert_eq!(pending, [3, 4, 5]);
        let mut rest = Vec::new();
        append_bytes(&mut rest, &mut pending).unwrap();
        assert!(pending.is_empty());
        assert_eq!(rest, [3, 4, 5]);
    }

    #[test]
    fn warm_worker_initializes_an_empty_recipe_database_after_opening_shaders() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();

        let missing_shaders = make(&dir, &[], |_, _| {});
        assert_eq!(missing_shaders.unwrap_err().kind(), std::io::ErrorKind::NotFound);

        std::fs::write(dir.join(SHADERS), b"").unwrap();
        make(&dir, &[], |_, _| {}).unwrap();
        assert_eq!(std::fs::metadata(root.path().join("pso").join(pso_recipes::FILE)).unwrap().len(), pso_recipes::HEADER);
    }

    #[test]
    fn warm_worker_rejects_a_requested_pipeline_index_that_is_absent() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SHADERS), b"").unwrap();
        let error = make(&dir, &[0], |_, _| {}).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_state_comes_back_as_it_was() {
        let mut g = GraphicsState { sample_mask: 7, depth_bounds: true, ..Default::default() };
        g.rasterizer.DepthBias = -3;
        g.rasterizer.SlopeScaledDepthBias = 1.25;
        g.blend.RenderTarget[3].RenderTargetWriteMask = 5;
        g.depth.StencilReadMask = 9;
        g.targets.NumRenderTargets = 2;
        g.targets.RTFormats[1] = DXGI_FORMAT_R8_UNORM;
        g.depth_format = DXGI_FORMAT_D32_FLOAT;
        g.names = vec![CString::new("POSITION").unwrap(), CString::new("T").unwrap()];
        g.inputs = g
            .names
            .iter()
            .enumerate()
            .map(|(n, name)| D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(name.as_ptr().cast()),
                SemanticIndex: n as u32,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 2,
                AlignedByteOffset: D3D12_APPEND_ALIGNED_ELEMENT,
                InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                InstanceDataStepRate: 4,
            })
            .collect();
        let mut bytes = Vec::new();
        g.put(&mut bytes);
        let back = GraphicsState::get(&bytes).expect("whole");
        assert_eq!(back.describe(), g.describe());
        assert!(GraphicsState::get(&bytes[..bytes.len() - 1]).is_none());
        assert!(GraphicsState::get(&bytes[..9]).is_none());
    }

    #[test]
    fn a_torn_end_is_not_read() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();
        let mut bytes = Vec::new();
        for n in 0..3u8 {
            bytes.extend(18u32.to_le_bytes());
            bytes.extend([n; 16]);
            bytes.extend([0, 0]);
        }
        std::fs::write(dir.join(PIPELINES), &bytes[..bytes.len() - 5]).unwrap();
        assert_eq!(count(&dir), 2);
        assert_eq!(keys(&dir)[1], "01".repeat(16));
        assert_eq!(walk_pipelines(&dir, |_, _| ()), 44);
        let mut shader = vec![5u8];
        shader.extend([9; 32]);
        shader.extend(4u32.to_le_bytes());
        shader.extend([1, 2, 3, 4]);
        let one = shader.len() as u64;
        shader.extend_from_slice(&shader.clone()[..20]);
        std::fs::write(dir.join(SHADERS), &shader).unwrap();
        let mut seen = Vec::new();
        assert_eq!(walk_shaders(&dir, |stage, hash, at, len| seen.push((stage, hash[0], at, len))), one);
        assert_eq!(seen, [(5, 9, 37, 4)]);
    }

    #[test]
    fn bad_key_history_has_a_hard_entry_and_key_length_limit() {
        let entries = (0..MAX_BAD_KEYS + 32)
            .map(|n| format!("{n:032x} reason"))
            .collect::<Vec<_>>()
            .join("\n");
        let keys = parse_bad_keys(&entries, "0000000000000000");
        assert_eq!(keys.len(), MAX_BAD_KEYS);
        assert!(!keys.contains(&format!("{:032x}", 0)));
        assert!(keys.contains(&format!("{:032x}", MAX_BAD_KEYS + 31)));

        let huge = "k".repeat(MAX_BAD_KEY_BYTES + 1);
        assert!(parse_bad_keys(&format!("{huge} reason"), "0000000000000000").is_empty());
    }

    #[test]
    fn bad_keys_expire_with_fingerprint_and_skip_comments() {
        let k_stale = "a".repeat(32);
        let k_warm = "b".repeat(32);
        let k_no_reason = "c".repeat(32);
        let k_tab = "d".repeat(32);
        let k_fp_first = "e".repeat(32);
        let k_legacy = "f".repeat(32);
        let k_bare = "1".repeat(32);
        let k_bad_tag = "2".repeat(32);

        let warm_line = format_bad_entry(&k_warm, "8899aabbccddeeff", "hung for 180 s");
        assert_eq!(warm_line.split(' ').next(), Some(k_warm.as_str()));
        let stale_line = format_bad_entry(&k_stale, "0011223344556677", "exit code: 0xc0000005");
        let no_reason_line = format_bad_entry(&k_no_reason, "8899aabbccddeeff", "");
        assert_eq!(no_reason_line, format!("{k_no_reason} fp=8899aabbccddeeff"));

        let text = format!(
            "\n   \n# comment\n   # indented comment\n\
             {stale_line}\n\
             {warm_line}\n\
             {no_reason_line}\n\
             \t{k_tab}\tfp=8899aabbccddeeff\tended the compiler\n\
             8899aabbccddeeff {k_fp_first} legacy fp-first\n\
             {k_legacy} legacy crash\n\
             {k_bare}\n\
             manual-skip-key reason\n\
             {k_bad_tag} fp=nothex reason\n"
        );

        assert_eq!(
            parse_bad_keys(&text, "8899aabbccddeeff"),
            HashSet::from([
                k_warm,
                k_no_reason,
                k_tab,
                k_fp_first,
                k_legacy.clone(),
                k_bare.clone(),
                "manual-skip-key".to_owned(),
                k_bad_tag.clone(),
            ])
        );
        assert_eq!(
            parse_bad_keys(&text, "0011223344556677"),
            HashSet::from([
                k_stale,
                k_legacy.clone(),
                k_bare.clone(),
                "manual-skip-key".to_owned(),
                k_bad_tag.clone(),
            ])
        );
        assert_eq!(
            parse_bad_keys(&text, "ffffffffffffffff"),
            HashSet::from([
                k_legacy,
                k_bare,
                "manual-skip-key".to_owned(),
                k_bad_tag,
            ])
        );
    }
}
