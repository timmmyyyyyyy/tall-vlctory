//! A store of the larger levels of textures the title streams
//! (`VICTORY_TEXTURE_STORE=<folder>`; off).
//!
//! The title streams a texture's levels smallest first, and views it from
//! the first level it holds: a new texture is blurred until its larger
//! levels have been read (its streaming, and ours of its files) and shown,
//! seconds later, and again each time it is streamed out and back in.
//! Measured (run light-1, `crate::texlate`): a slot written while its
//! memory was not there waited 8.7 s on average to be shown.
//!
//! Here, once a texture has been uploaded whole (all levels, from level 0),
//! its levels as the host lays them out are kept, in memory and in the
//! folder, under keys made of its shape and of the bytes of its smaller
//! levels: for each level `k` from which on its levels fill at least
//! `MIN_PREFIX` bytes, the digest of the memory those levels take (the
//! title lays a texture's smaller levels out first, so that is the start of
//! its memory). When a texture of that shape is later first viewed from
//! level `k` with those very bytes there, in this run or a later one, its
//! host copy is made whole at once: levels from `k` on from title memory as
//! always, the larger ones from the store, and its views show them all.
//!
//! What it assumes: two textures of one shape whose smaller levels hold the
//! same bytes (at least `MIN_PREFIX` of them) have the same larger levels.
//! A texture shown wrong would be one of two such. Files are never trimmed.

use std::collections::{HashMap, VecDeque};
use std::io::{Read as _, Write as _};

const MAX_INDEX_LINE_BYTES: usize = 512;

/// Read one index row while bounding memory even when the append-only file
/// contains a corrupted or maliciously long line. Overlong rows are drained
/// through their newline and reported as invalid; later rows remain readable.
fn next_bounded_index_line<R: std::io::BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> std::io::Result<Option<bool>> {
    line.clear();
    let mut read_any = false;
    let mut valid = true;
    loop {
        let (consumed, complete) = {
            let buffer = reader.fill_buf()?;
            if buffer.is_empty() {
                return Ok(read_any.then_some(valid));
            }
            let newline = buffer.iter().position(|&byte| byte == b'\n');
            let consumed = newline.map_or(buffer.len(), |at| at + 1);
            let content = &buffer[..newline.unwrap_or(buffer.len())];
            if valid {
                let take = content.len().min(MAX_INDEX_LINE_BYTES.saturating_sub(line.len()));
                line.extend_from_slice(&content[..take]);
                if take != content.len() {
                    line.clear();
                    valid = false;
                }
            }
            (consumed, newline.is_some())
        };
        reader.consume(consumed);
        read_any = true;
        if complete {
            if valid && line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(valid));
        }
    }
}


use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

/// Least bytes of the smaller levels a key is made of.
pub(crate) const MIN_PREFIX: u64 = 32 << 10;
/// Bytes of levels kept in memory at most (the rest is read from the folder
/// when asked).
const KEPT: u64 = 4 << 30;
/// Bound the optional asynchronous disk-store worker's in-memory backlog.
const JOB_QUEUE_CAPACITY: usize = 2;
const JOB_BYTES_LIMIT: u64 = 256 << 20;
/// Bound the persistent key index and per-run deduplication metadata.
const INDEX_MAX_ENTRIES: usize = 250_000;
static JOB_BYTES_PENDING: AtomicU64 = AtomicU64::new(0);
static JOBS_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Reserve space for a pending store job before making its private copy.
/// The permit covers the private tiled input and the aligned detiled prefix
/// while the worker writes it; it is released after the disk write completes.
fn reserve_job_bytes_with(pending: &AtomicU64, requested: u64, limit: u64) -> bool {
    let mut current = pending.load(Relaxed);
    loop {
        let Some(next) = current.checked_add(requested) else {
            return false;
        };
        if next > limit {
            return false;
        }
        match pending.compare_exchange_weak(current, next, Relaxed, Relaxed) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

fn job_budget_bytes(tiled_bytes: u64, detiled_bytes: u64) -> Option<u64> {
    tiled_bytes.checked_add(detiled_bytes)
}

fn reserve_job_bytes(requested: u64) -> bool {
    reserve_job_bytes_with(&JOB_BYTES_PENDING, requested, JOB_BYTES_LIMIT)
}

struct JobBudget(u64);

impl Drop for JobBudget {
    fn drop(&mut self) {
        JOB_BYTES_PENDING.fetch_sub(self.0, Relaxed);
    }
}

/// The complete resource descriptor fields that affect texture layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Shape {
    pub(crate) dimension: u32,
    pub(crate) alignment: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) mips: u32,
    pub(crate) format: u32,
    pub(crate) samples: u32,
    pub(crate) layout: u32,
    pub(crate) flags: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Key {
    shape: Shape,
    level: u32,
    digest: u128,
}

/// Levels `0..levels` of a texture as the host lays them out, by the
/// digest of the whole texture they came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    blob: u128,
    levels: u32,
}

/// Bounded cache index with deterministic oldest-first eviction.
#[derive(Default)]
struct Index {
    entries: HashMap<Key, Entry>,
    order: VecDeque<Key>,
}

struct Store {
    folder: PathBuf,
    index: Mutex<Index>,
    kept: Mutex<HashMap<u128, Arc<Vec<u8>>>>,
    kept_bytes: AtomicU64,
    jobs: Mutex<mpsc::SyncSender<Job>>,
    /// Shape-specific blob identities already queued or attempted this run.
    seen: Mutex<std::collections::HashSet<u128>>,
}

/// A blob identity reserved while a background cache job is prepared.
/// Failed admission/allocation/queueing removes the reservation so a later
/// frame can retry; successfully queued work remains deduplicated.
struct SeenReservation<'a> {
    seen: &'a Mutex<std::collections::HashSet<u128>>,
    blob: u128,
    queued: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeenError {
    AlreadySeen,
    AtCapacity,
    Allocation,
}

impl<'a> SeenReservation<'a> {
    fn reserve(
        seen: &'a Mutex<std::collections::HashSet<u128>>,
        blob: u128,
    ) -> Result<Self, SeenError> {
        let mut entries = seen.lock().unwrap_or_else(|e| e.into_inner());
        if entries.contains(&blob) {
            return Err(SeenError::AlreadySeen);
        }
        if entries.len() >= INDEX_MAX_ENTRIES {
            return Err(SeenError::AtCapacity);
        }
        entries.try_reserve(1).map_err(|_| SeenError::Allocation)?;
        entries.insert(blob);
        Ok(Self {
            seen,
            blob,
            queued: false,
        })
    }

    fn queued(&mut self) {
        self.queued = true;
    }
}

impl Drop for SeenReservation<'_> {
    fn drop(&mut self) {
        if !self.queued {
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.blob);
        }
    }
}

/// Since the start: entries found at startup, textures kept, keys asked,
/// found, blobs read from the folder, bytes written.
pub(crate) static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Cache a blob once, accounting for it under the same lock as the map.
/// The lock prevents concurrent readers of the same blob from charging its
/// bytes more than once, and checked addition keeps the cache within its cap.
fn cache_blob(
    kept: &Mutex<HashMap<u128, Arc<Vec<u8>>>>,
    kept_bytes: &AtomicU64,
    blob: u128,
    bytes: Arc<Vec<u8>>,
    limit: u64,
) {
    let mut entries = kept.lock().unwrap_or_else(|e| e.into_inner());
    if entries.contains_key(&blob) {
        return;
    }
    let size = bytes.len() as u64;
    let Some(next) = kept_bytes.load(Relaxed).checked_add(size) else {
        return;
    };
    if next > limit || entries.try_reserve(1).is_err() {
        return;
    }
    kept_bytes.store(next, Relaxed);
    entries.insert(blob, bytes);
}

/// Remove cached blobs that are no longer referenced by any texture
/// copy. Callers hold the cache lock, so a concurrent lookup cannot acquire a
/// new Arc while an entry is being selected for eviction.
fn trim_unreferenced_blobs(kept: &mut HashMap<u128, Arc<Vec<u8>>>) -> u64 {
    let mut released = 0u64;
    kept.retain(|_, bytes| {
        if Arc::strong_count(bytes) > 1 {
            return true;
        }
        released = released.saturating_add(bytes.len() as u64);
        false
    });
    released
}

/// Release idle in-memory texture-store blobs under host RAM/commit pressure.
/// Blobs already being used to prefill a live texture remain referenced and
/// are not removed. Disk copies and the compact index are unaffected.
pub(crate) fn trim_unused_cache() -> u64 {
    let Some(store) = store() else {
        return 0;
    };
    let mut kept = store.kept.lock().unwrap_or_else(|e| e.into_inner());
    let released = trim_unreferenced_blobs(&mut kept);
    if released != 0 {
        store.kept_bytes.fetch_sub(released, Relaxed);
    }
    released
}

/// Identify the detiled blob, not just the console bytes: the same
/// byte sequence interpreted with a different resource descriptor produces
/// a different host-layout prefix and must never share a cache file.
fn blob_id(shape: Shape, tiled: &[u8]) -> u128 {
    let mut hash = blake3::Hasher::new();
    hash.update(b"victory-texture-store-v3\\0");
    hash.update(&shape.alignment.to_le_bytes());
    for field in [
        shape.dimension,
        shape.width,
        shape.height,
        shape.depth,
        shape.mips,
        shape.format,
        shape.samples,
        shape.layout,
        shape.flags,
    ] {
        hash.update(&field.to_le_bytes());
    }
    hash.update(tiled);
    let digest = hash.finalize();
    u128::from_le_bytes(digest.as_bytes()[..16].try_into().expect("BLAKE3 digest is 32 bytes"))
}

#[cfg(test)]
fn line_of(key: &Key, entry: &Entry) -> String {
    format!(
        "v3 {} {} {} {} {} {} {} {} {} {} {} {:032x} {:032x} {}",
        key.shape.dimension,
        key.shape.alignment,
        key.shape.width,
        key.shape.height,
        key.shape.depth,
        key.shape.mips,
        key.shape.format,
        key.shape.samples,
        key.shape.layout,
        key.shape.flags,
        key.level,
        key.digest,
        entry.blob,
        entry.levels
    )
}
/// Append cache-index rows without assembling a multi-megabyte temporary
/// String. Bounded buffering keeps the worker's peak working set independent
/// of the number of keys being persisted.
fn write_index_rows(writer: &mut impl std::io::Write, entries: &[(Key, Entry)]) -> std::io::Result<()> {
    for (key, entry) in entries {
        writeln!(
            writer,
            "v3 {} {} {} {} {} {} {} {} {} {} {} {:032x} {:032x} {}",
            key.shape.dimension,
            key.shape.alignment,
            key.shape.width,
            key.shape.height,
            key.shape.depth,
            key.shape.mips,
            key.shape.format,
            key.shape.samples,
            key.shape.layout,
            key.shape.flags,
            key.level,
            key.digest,
            entry.blob,
            entry.levels
        )?;
    }
    Ok(())
}

fn parse_line(line: &str) -> Option<(Key, Entry)> {
    let mut p = line.split_whitespace();
    if p.next()? != "v3" {
        // Older rows omitted layout-affecting descriptor fields or used a
        // content-only blob id; new rows use the complete shape and blob id.
        return None;
    }
    let mut n = || p.next();
    let shape = Shape {
        dimension: n()?.parse().ok()?,
        alignment: n()?.parse().ok()?,
        width: n()?.parse().ok()?,
        height: n()?.parse().ok()?,
        depth: n()?.parse().ok()?,
        mips: n()?.parse().ok()?,
        format: n()?.parse().ok()?,
        samples: n()?.parse().ok()?,
        layout: n()?.parse().ok()?,
        flags: n()?.parse().ok()?,
    };
    let level = n()?.parse().ok()?;
    let digest = u128::from_str_radix(n()?, 16).ok()?;
    let blob = u128::from_str_radix(n()?, 16).ok()?;
    let levels = n()?.parse().ok()?;
    Some((Key { shape, level, digest }, Entry { blob, levels }))
}

/// Read a cache blob only when its on-disk length matches the exact
/// D3D12 footprint prefix expected by the requesting texture. Cache files
/// are user-managed data: a corrupt or replaced file must not drive an
/// unbounded allocation through `std::fs::read`.
fn read_blob(path: &Path, expected_bytes: u64) -> Option<Vec<u8>> {
    if expected_bytes == 0 {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() != expected_bytes {
        return None;
    }
    let len = usize::try_from(expected_bytes).ok()?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).ok()?;
    bytes.resize(len, 0);
    file.read_exact(&mut bytes).ok()?;
    // Metadata can change after the size check. Reject growth as well as
    // truncation rather than returning a partial or oversized cache entry.
    let mut extra = [0u8; 1];
    if file.read(&mut extra).ok()? != 0 {
        return None;
    }
    Some(bytes)
}

#[cfg(test)]
mod blob_file_tests {
    use super::read_blob;

    #[test]
    fn reads_only_a_blob_with_the_exact_expected_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("texture.lv");
        std::fs::write(&path, b"valid-prefix").unwrap();
        assert_eq!(read_blob(&path, 12), Some(b"valid-prefix".to_vec()));
        assert!(read_blob(&path, 11).is_none(), "a mismatched expectation is rejected");
        assert!(read_blob(&path, 13).is_none(), "a truncated file is rejected");

        std::fs::write(&path, b"valid-prefix plus unexpected data").unwrap();
        assert!(read_blob(&path, 12).is_none(), "an oversized file is rejected");
        assert!(read_blob(&path, 0).is_none(), "an empty blob is not a valid texture prefix");
    }
}

/// Load only index rows whose blob is present. A stale row must not make
/// the store treat a texture as cached when its file cannot be read.
fn insert_index_bounded(index: &mut Index, key: Key, entry: Entry, limit: usize) {
    if limit == 0 {
        return;
    }
    // Repeated rows update the current value without duplicating the FIFO
    // eviction key or consuming another index slot.
    if let Some(existing) = index.entries.get_mut(&key) {
        *existing = entry;
        return;
    }
    // Reserve both data structures before evicting anything. On allocation
    // failure the existing index is left intact and this optional cache row
    // is skipped.
    if index.entries.len() < limit {
        if index.entries.try_reserve(1).is_err() || index.order.try_reserve(1).is_err() {
            return;
        }
    } else {
        // At capacity a map insertion reuses the slot freed below, so no map
        // growth is required. Find a live FIFO entry before mutating either
        // structure; stale order entries are harmless and skipped.
        let Some(position) = index.order.iter().position(|oldest| index.entries.contains_key(oldest)) else {
            return;
        };
        let Some(oldest) = index.order.remove(position) else {
            return;
        };
        index.entries.remove(&oldest);
    }
    index.entries.insert(key, entry);
    index.order.push_back(key);
}

/// Write a blob to a process-unique temporary file before atomically publishing it.
///
/// A shared texture-store directory may be used by more than one emulator
/// process. A single `.part` name per blob lets one process truncate or write
/// another process's temporary file while the first is renaming it.
fn write_blob_part(folder: &Path, blob: u128, bytes: &[u8]) -> Option<PathBuf> {
    use std::io::ErrorKind;

    static NEXT_PART: AtomicU64 = AtomicU64::new(0);
    loop {
        let serial = NEXT_PART.fetch_add(1, Relaxed);
        let path = folder.join(format!(
            "{blob:032x}.{}.{}.part",
            std::process::id(),
            serial
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        };
        if file.write_all(bytes).is_err() {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return None;
        }
        return Some(path);
    }
}

/// Publish keys only after their content-addressed blob is available.
/// This keeps concurrent lookups from observing an index entry whose file
/// is still being written by the background worker.
fn blob_file_has_size(path: &Path, expected_bytes: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| {
        metadata.is_file() && metadata.len() == expected_bytes
    })
}

fn publish_entries_if_blob_exists(
    index: &Mutex<Index>,
    blob_path: &Path,
    expected_bytes: u64,
    entries: &[(Key, Entry)],
) -> bool {
    if !blob_file_has_size(blob_path, expected_bytes) {
        return false;
    }
    let mut index = index.lock().unwrap_or_else(|e| e.into_inner());
    for (key, entry) in entries {
        insert_index_bounded(&mut index, *key, *entry, INDEX_MAX_ENTRIES);
    }
    true
}

fn load_index(folder: &Path) -> Index {
    let Ok(file) = std::fs::File::open(folder.join("index.txt")) else {
        return Index::default();
    };
    let mut blobs = HashMap::<u128, bool>::new();
    let mut index = Index::default();
    // Stream the append-only index with a per-row bound: a damaged file
    // must not make one `lines()` allocation grow without limit.
    let mut reader = std::io::BufReader::new(file);
    let mut line = Vec::new();
    if line.try_reserve_exact(MAX_INDEX_LINE_BYTES).is_err() {
        return index;
    }
    // EOF or an I/O error ends this optional cache-index scan. Rows
    // already parsed remain valid; a later load can retry the rest.
    while let Ok(Some(valid)) = next_bounded_index_line(&mut reader, &mut line) {
        if !valid {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&line) else {
            continue;
        };
        let Some((key, entry)) = parse_line(line) else {
            continue;
        };
        let exists = match blobs.get(&entry.blob) {
            Some(&exists) => exists,
            None => {
                let exists = folder.join(format!("{:032x}.lv", entry.blob)).is_file();
                if blobs.len() < INDEX_MAX_ENTRIES && blobs.try_reserve(1).is_ok() {
                    blobs.insert(entry.blob, exists);
                }
                exists
            }
        };
        if exists {
            insert_index_bounded(&mut index, key, entry, INDEX_MAX_ENTRIES);
        }
    }
    index
}

fn store() -> Option<&'static Store> {
    static STORE: OnceLock<Option<Store>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            let folder = PathBuf::from(std::env::var_os("VICTORY_TEXTURE_STORE").filter(|v| !v.is_empty() && v != "0")?);
            std::fs::create_dir_all(&folder).ok()?;
            let index = load_index(&folder);
            STATS[0].store(index.entries.len() as u64, Relaxed);
            tracing::info!(
                folder = %folder.display(),
                keys = index.entries.len(),
                "texture store: larger levels kept from earlier runs (VICTORY_TEXTURE_STORE)"
            );
            let (send, receive) = mpsc::sync_channel::<Job>(JOB_QUEUE_CAPACITY);
            let to = folder.clone();
            std::thread::Builder::new()
                .name("texture store".into())
                .spawn(move || {
                    let Ok(index_file) =
                        std::fs::OpenOptions::new().create(true).append(true).open(to.join("index.txt"))
                    else {
                        return;
                    };
                    let mut index = std::io::BufWriter::new(index_file);
                    for job in receive {
                        // (The store is made before this thread's first job.)
                        let Some(store) = store() else {
                            continue;
                        };
                        let Some((blob, bytes, keys, _budget)) = kept(store, job) else {
                            continue;
                        };
                        let path = to.join(format!("{blob:032x}.lv"));
                        // A stale or truncated file at a content-addressed
                        // path must not permanently poison this cache key:
                        // find() rejects a wrong-sized file, so replace it
                        // before publishing an index row that points to it.
                        if !blob_file_has_size(&path, bytes.len() as u64) {
                            if std::fs::symlink_metadata(&path).is_ok()
                                && std::fs::remove_file(&path).is_err()
                            {
                                continue;
                            }
                            let Some(part) = write_blob_part(&to, blob, &bytes) else {
                                continue;
                            };
                            match std::fs::rename(&part, &path) {
                                Ok(()) => {
                                    STATS[5].fetch_add(bytes.len() as u64, Relaxed);
                                }
                                // Another process using this store may have
                                // published the same content-addressed blob.
                                Err(_) => {
                                    let _ = std::fs::remove_file(&part);
                                    if !blob_file_has_size(&path, bytes.len() as u64) {
                                        continue;
                                    }
                                }
                            }
                        }
                        // Do not make a cache key visible to find() until its
                        // blob is on disk and its length matches this entry's
                        // detiled prefix.
                        if !publish_entries_if_blob_exists(
                            &store.index,
                            &path,
                            bytes.len() as u64,
                            &keys,
                        ) {
                            continue;
                        }
                        if let Err(error) =
                            write_index_rows(&mut index, &keys).and_then(|()| index.flush())
                        {
                            tracing::warn!(%error, "texture store: could not append cache index rows");
                        }
                    }
                })
                .ok()?;
            Some(Store {
                folder,
                index: Mutex::new(index),
                kept: Mutex::new(HashMap::new()),
                kept_bytes: AtomicU64::new(0),
                jobs: Mutex::new(send),
                seen: Mutex::new(std::collections::HashSet::new()),
            })
        })
        .as_ref()
}

/// Whether the store is on.
pub(crate) fn on() -> bool {
    store().is_some()
}

/// The levels a key can be made from: those from which on the levels fill
/// at least [`MIN_PREFIX`] bytes and are the start of the memory, with
/// those bytes (`level`, bytes). Not level 0: that is the whole texture.
pub(crate) fn key_levels(layout: &victory_formats::texture::Layout, mips: u32) -> Vec<(u32, u64)> {
    if layout.slices != 1 {
        return Vec::new();
    }
    (1..mips)
        .filter(|&k| crate::resource::read_from(layout, k) == k)
        .map(|k| (k, layout.bytes_from(k)))
        .filter(|&(_, bytes)| bytes >= MIN_PREFIX && bytes < layout.size)
        .collect()
}

/// A texture of `shape` was read whole: `tiled` is its memory (all levels),
/// `parts` where the host lays out each of its levels (offset, row pitch,
/// rows). Detiled and kept on the store's thread, unless that content is
/// known.
pub(crate) fn keep(shape: Shape, layout: &victory_formats::texture::Layout, tiled: &[u8], parts: Vec<(u64, u32, u32)>) {
    let Some(store) = store() else {
        return;
    };
    // Check whether this layout can produce a cache job before reserving its
    // content identity. A texture with no eligible larger levels must not
    // consume one of the per-run deduplication slots.
    let Some((top, _)) = key_levels(layout, shape.mips)
        .into_iter()
        .max_by_key(|(level, _)| *level)
    else {
        return;
    };
    let Some(detiled_bytes) = parts.get(top as usize).map(|(offset, _, _)| *offset) else {
        JOBS_SKIPPED.fetch_add(1, Relaxed);
        return;
    };

    // Reserve the identity while work is prepared so concurrent uploads do
    // not enqueue duplicate copies. Until try_send succeeds the reservation
    // rolls back on every failure, allowing a later frame to retry.
    let mut seen = match SeenReservation::reserve(&store.seen, blob_id(shape, tiled)) {
        Ok(seen) => seen,
        Err(SeenError::AlreadySeen) => return,
        Err(SeenError::AtCapacity | SeenError::Allocation) => {
            JOBS_SKIPPED.fetch_add(1, Relaxed);
            return;
        }
    };
    let blob = seen.blob;
    let Some(requested) = job_budget_bytes(tiled.len() as u64, detiled_bytes) else {
        JOBS_SKIPPED.fetch_add(1, Relaxed);
        return;
    };
    // This store is optional background work. Never block the submission
    // thread or let a slow disk accumulate full texture copies in system RAM.
    if !reserve_job_bytes(requested) {
        JOBS_SKIPPED.fetch_add(1, Relaxed);
        return;
    }
    // Keep the reservation alive across the private copy: if allocation
    // fails, this optional cache job is skipped and its RAM budget is released.
    let budget = JobBudget(requested);
    let mut tiled_copy = Vec::new();
    if tiled_copy.try_reserve_exact(tiled.len()).is_err() {
        JOBS_SKIPPED.fetch_add(1, Relaxed);
        return;
    }
    tiled_copy.extend_from_slice(tiled);
    let job = Job {
        shape,
        layout: layout.clone(),
        tiled: tiled_copy,
        parts,
        blob,
        _budget: budget,
    };
    match store.jobs.lock().unwrap_or_else(|e| e.into_inner()).try_send(job) {
        Ok(()) => seen.queued(),
        Err(mpsc::TrySendError::Full(_job) | mpsc::TrySendError::Disconnected(_job)) => {
            JOBS_SKIPPED.fetch_add(1, Relaxed);
        }
    }
}

/// A texture to keep ([`keep`]).
struct Job {
    shape: Shape,
    layout: victory_formats::texture::Layout,
    tiled: Vec<u8>,
    parts: Vec<(u64, u32, u32)>,
    blob: u128,
    _budget: JobBudget,
}

/// [`keep`]'s work, on the store's thread: the levels detiled as the host
/// lays them out, the keys, memory, and what goes to the folder.
fn kept(
    store: &Store,
    job: Job,
) -> Option<(u128, Arc<Vec<u8>>, Vec<(Key, Entry)>, JobBudget)> {
    let Job { shape, layout, tiled, parts, blob, _budget } = job;
    let keys = key_levels(&layout, shape.mips);
    let &(top, _) = keys.iter().max_by_key(|(k, _)| *k)?;
    let end = parts.get(top as usize)?.0 as usize;
    let made: Vec<Key> = keys
        .iter()
        .filter(|&&(_, bytes)| bytes as usize <= tiled.len())
        .map(|&(level, bytes)| Key { shape, level, digest: crate::texture::digest(&tiled[..bytes as usize]).0 })
        .collect();
    let made: Vec<Key> = {
        let index = store.index.lock().unwrap_or_else(|e| e.into_inner());
        let missing: Vec<Key> = made.into_iter().filter(|key| !index.entries.contains_key(key)).collect();
        if missing.is_empty() {
            return None;
        }
        missing
    };
    // Levels `0..top`, the ones a key can stand for. This is optional
    // background work; a failed allocation must skip caching, not abort the
    // rendering process.
    let mut levels = Vec::new();
    if levels.try_reserve_exact(end).is_err() {
        JOBS_SKIPPED.fetch_add(1, Relaxed);
        return None;
    }
    levels.resize(end, 0u8);
    for (i, &(at, pitch, rows)) in parts.iter().take(top as usize).enumerate() {
        let (at, pitch, rows) = (at as usize, pitch as usize, rows as usize);
        let len = (pitch * rows).min(end.saturating_sub(at));
        layout.detile(&tiled, i as u32, 0, &mut levels[at..at + len], pitch, len).ok()?;
    }
    let bytes = Arc::new(levels);
    let entries: Vec<(Key, Entry)> = made.into_iter().map(|k| (k, Entry { blob, levels: k.level })).collect();
    // Keep the bytes available to this process, but defer publishing the
    // keys until the worker has committed the blob file.
    cache_blob(&store.kept, &store.kept_bytes, blob, bytes.clone(), KEPT);
    STATS[1].fetch_add(1, Relaxed);
    Some((blob, bytes, entries, _budget))
}

/// The larger levels of a texture of `shape` first viewed from `level`,
/// whose memory from that level on holds `smaller`: levels `0..level` in
/// the host's layout, if the store has them.
pub(crate) fn find(
    shape: Shape,
    level: u32,
    smaller: &[u8],
    expected_bytes: u64,
) -> Option<Arc<Vec<u8>>> {
    if expected_bytes == 0 {
        return None;
    }
    let store = store()?;
    STATS[2].fetch_add(1, Relaxed);
    let key = Key { shape, level, digest: crate::texture::digest(smaller).0 };
    let entry = *store.index.lock().unwrap_or_else(|e| e.into_inner()).entries.get(&key)?;
    if entry.levels != level {
        return None;
    }
    let kept = store.kept.lock().unwrap_or_else(|e| e.into_inner()).get(&entry.blob).cloned();
    let bytes = match kept {
        Some(bytes) if bytes.len() as u64 == expected_bytes => bytes,
        Some(_) => return None,
        None => {
            let path = store.folder.join(format!("{:032x}.lv", entry.blob));
            let bytes = Arc::new(read_blob(&path, expected_bytes)?);
            STATS[4].fetch_add(1, Relaxed);
            cache_blob(&store.kept, &store.kept_bytes, entry.blob, bytes.clone(), KEPT);
            bytes
        }
    };
    STATS[3].fetch_add(1, Relaxed);
    Some(bytes)
}

/// The line for the memory lines.
pub(crate) fn line() -> Option<String> {
    let store = store()?;
    let [at_start, kept, asked, found, read, written] = [0, 1, 2, 3, 4, 5].map(|i| STATS[i].load(Relaxed));
    Some(format!(
        "texture store (VICTORY_TEXTURE_STORE), since the start: {at_start} keys from earlier runs, {kept} textures kept \
         ({} MB written, {} MB held in memory), {asked} first views from a smaller level asked, {found} found ({read} read \
         from the folder), {} host copies made whole from it, {} background jobs skipped to cap RAM",
        written >> 20,
        store.kept_bytes.load(Relaxed) >> 20,
        PREFILLED.load(Relaxed),
        JOBS_SKIPPED.load(Relaxed)
    ))
}

/// Host copies whose larger levels a list copied from the store.
pub(crate) static PREFILLED: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unqueued_blob_identity_reservations_roll_back() {
        let seen = Mutex::new(std::collections::HashSet::new());
        {
            let reservation = SeenReservation::reserve(&seen, 0x1234).unwrap();
            assert!(seen.lock().unwrap().contains(&0x1234));
            assert!(matches!(
                SeenReservation::reserve(&seen, 0x1234),
                Err(SeenError::AlreadySeen)
            ));
            drop(reservation);
        }
        assert!(!seen.lock().unwrap().contains(&0x1234));
    }

    #[test]
    fn queued_blob_identity_reservations_remain_deduplicated() {
        let seen = Mutex::new(std::collections::HashSet::new());
        let mut reservation = SeenReservation::reserve(&seen, 0x5678).unwrap();
        reservation.queued();
        drop(reservation);
        assert!(seen.lock().unwrap().contains(&0x5678));
        assert!(matches!(
            SeenReservation::reserve(&seen, 0x5678),
            Err(SeenError::AlreadySeen)
        ));
    }

    #[test]
    fn blob_identity_reservations_fail_cleanly_at_the_limit() {
        let seen = Mutex::new(std::collections::HashSet::new());
        {
            let mut entries = seen.lock().unwrap();
            entries.extend(0..INDEX_MAX_ENTRIES as u128);
        }
        assert!(matches!(
            SeenReservation::reserve(&seen, u128::MAX),
            Err(SeenError::AtCapacity)
        ));
    }

    #[test]
    fn index_reader_discards_oversized_rows_without_losing_following_rows() {
        let mut bytes = b"valid row\r\n".to_vec();
        bytes.extend(std::iter::repeat_n(b'x', MAX_INDEX_LINE_BYTES + 4096));
        bytes.push(b'\n');
        bytes.extend_from_slice(b"next row");
        let mut reader = std::io::BufReader::new(std::io::Cursor::new(bytes));
        let mut line = Vec::new();

        assert_eq!(next_bounded_index_line(&mut reader, &mut line).unwrap(), Some(true));
        assert_eq!(line, b"valid row");
        assert_eq!(next_bounded_index_line(&mut reader, &mut line).unwrap(), Some(false));
        assert!(line.is_empty());
        assert_eq!(next_bounded_index_line(&mut reader, &mut line).unwrap(), Some(true));
        assert_eq!(line, b"next row");
        assert_eq!(next_bounded_index_line(&mut reader, &mut line).unwrap(), None);
        assert!(line.len() <= MAX_INDEX_LINE_BYTES);
    }

    #[test]
    fn texture_store_index_is_bounded() {
        let mut index = Index::default();
        let shape = Shape { dimension: 3, alignment: 0, width: 64, height: 64, depth: 1, mips: 7, format: 71, samples: 1, layout: 0x105, flags: 0 };
        for level in 0..4 {
            insert_index_bounded(
                &mut index,
                Key { shape, level, digest: u128::from(level) },
                Entry { blob: u128::from(level), levels: level },
                2,
            );
        }
        assert_eq!(index.entries.len(), 2);
        assert!(!index.entries.contains_key(&Key { shape, level: 0, digest: 0 }));
        assert!(!index.entries.contains_key(&Key { shape, level: 1, digest: 1 }));
        assert!(index.entries.contains_key(&Key { shape, level: 2, digest: 2 }));
        assert!(index.entries.contains_key(&Key { shape, level: 3, digest: 3 }));
        assert_eq!(index.order, VecDeque::from([
            Key { shape, level: 2, digest: 2 },
            Key { shape, level: 3, digest: 3 },
        ]));
        insert_index_bounded(
            &mut index,
            Key { shape, level: 3, digest: 3 },
            Entry { blob: 99, levels: 3 },
            2,
        );
        assert_eq!(index.entries.len(), 2);
        assert_eq!(index.entries.get(&Key { shape, level: 3, digest: 3 }).unwrap().blob, 99);
        assert_eq!(index.order.len(), 2);
    }

    #[test]
    fn blob_file_size_check_rejects_truncated_and_oversized_files() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("texture.lv");
        std::fs::write(&path, b"12345678").unwrap();
        assert!(blob_file_has_size(&path, 8));
        assert!(!blob_file_has_size(&path, 7));
        assert!(!blob_file_has_size(&path, 9));
    }

    #[test]
    fn blob_part_files_are_unique_for_concurrent_writers() {
        let folder = tempfile::tempdir().unwrap();
        let first = write_blob_part(folder.path(), 0x1234, b"same content").unwrap();
        let second = write_blob_part(folder.path(), 0x1234, b"same content").unwrap();

        assert_ne!(first, second);
        assert_eq!(std::fs::read(first).unwrap(), b"same content");
        assert_eq!(std::fs::read(second).unwrap(), b"same content");
    }

    #[test]
    fn cache_keys_are_not_published_before_their_blob_file_exists() {
        let folder = tempfile::tempdir().unwrap();
        let blob_path = folder.path().join("blob.lv");
        let index = Mutex::new(Index::default());
        let shape = Shape {
            dimension: 3,
            alignment: 0,
            width: 64,
            height: 64,
            depth: 1,
            mips: 7,
            format: 71,
            samples: 1,
            layout: 0x105,
            flags: 0,
        };
        let key = Key {
            shape,
            level: 2,
            digest: 0x1234,
        };
        let entry = Entry {
            blob: 0x5678,
            levels: 2,
        };
        let entries = [(key, entry)];

        assert!(!publish_entries_if_blob_exists(&index, &blob_path, 13, &entries));
        assert!(index.lock().unwrap().entries.is_empty());

        std::fs::write(&blob_path, b"complete blob").unwrap();
        assert!(!publish_entries_if_blob_exists(&index, &blob_path, 12, &entries));
        assert!(publish_entries_if_blob_exists(&index, &blob_path, 13, &entries));
        assert_eq!(index.lock().unwrap().entries.get(&key).map(|entry| entry.blob), Some(entry.blob));
    }

    #[test]
    fn blob_identity_includes_layout_as_well_as_tiled_bytes() {
        let first = Shape { dimension: 3, alignment: 0, width: 64, height: 64, depth: 1, mips: 7, format: 71, samples: 1, layout: 0x105, flags: 0 };
        let other = Shape { layout: 0x106, ..first };
        assert_eq!(blob_id(first, &[1, 2, 3]), blob_id(first, &[1, 2, 3]));
        assert_ne!(blob_id(first, &[1, 2, 3]), blob_id(other, &[1, 2, 3]));
    }

    #[test]
    fn texture_store_shape_uses_mip_count_not_depth_for_key_levels() {
        let shape = Shape { dimension: 3, alignment: 0, width: 64, height: 64, depth: 6, mips: 7, format: 71, samples: 1, layout: 0x105, flags: 0 };
        assert_eq!(shape.mips, 7);
    }

    #[test]
    fn texture_store_shape_includes_layout_affecting_fields() {
        let base = Shape { dimension: 3, alignment: 0, width: 64, height: 64, depth: 1, mips: 7, format: 71, samples: 1, layout: 0x105, flags: 0 };
        let other_swizzle = Shape { layout: 0x106, ..base };
        let other_depth = Shape { depth: 2, ..base };
        let other_flags = Shape { flags: 1, ..base };
        assert_ne!(base, other_swizzle);
        assert_ne!(base, other_depth);
        assert_ne!(base, other_flags);
    }

    #[test]
    fn identical_blob_bytes_are_kept_for_each_texture_shape() {
        let mut seen = std::collections::HashSet::new();
        let first = Shape { dimension: 3, alignment: 0, width: 64, height: 64, depth: 1, mips: 7, format: 71, samples: 1, layout: 0x105, flags: 0 };
        let other = Shape { width: 32, height: 128, ..first };
        let first_blob = blob_id(first, &[1, 2, 3]);
        let same_blob = blob_id(first, &[1, 2, 3]);
        let other_blob = blob_id(other, &[1, 2, 3]);
        assert!(seen.insert(first_blob));
        assert!(!seen.insert(same_blob));
        assert!(seen.insert(other_blob));
    }

    #[test]
    fn store_job_budget_covers_tiled_input_and_aligned_detiled_prefix() {
        assert_eq!(job_budget_bytes(64, 4096), Some(4160));
        assert_eq!(job_budget_bytes(u64::MAX, 1), None);
    }

    #[test]
    fn store_job_admission_is_bounded_and_releases_pending_bytes() {
        let pending = AtomicU64::new(0);
        assert!(reserve_job_bytes_with(&pending, 80, 100));
        assert!(reserve_job_bytes_with(&pending, 20, 100));
        assert!(!reserve_job_bytes_with(&pending, 1, 100));
        assert_eq!(pending.load(Relaxed), 100);
        pending.fetch_sub(20, Relaxed);
        assert!(reserve_job_bytes_with(&pending, 20, 100));
        assert!(!reserve_job_bytes_with(&pending, u64::MAX, 100));
    }

    #[test]
    fn cache_blob_counts_each_blob_once_and_never_exceeds_its_budget() {
        let kept = Mutex::new(HashMap::new());
        let bytes = AtomicU64::new(0);
        cache_blob(&kept, &bytes, 1, Arc::new(vec![0; 7]), 10);
        cache_blob(&kept, &bytes, 1, Arc::new(vec![0; 7]), 10);
        cache_blob(&kept, &bytes, 2, Arc::new(vec![0; 4]), 10);
        assert_eq!(bytes.load(Relaxed), 7);
        assert_eq!(kept.lock().unwrap().len(), 1);
        cache_blob(&kept, &bytes, 3, Arc::new(vec![0; 4]), 10);
        assert_eq!(bytes.load(Relaxed), 7);
        assert!(!kept.lock().unwrap().contains_key(&3));
    }

    #[test]
    fn pressure_trim_releases_only_blobs_not_held_by_texture_copies() {
        let mut kept = HashMap::new();
        let unused = Arc::new(vec![1u8; 128]);
        let live = Arc::new(vec![2u8; 256]);
        let live_texture_reference = live.clone();
        kept.insert(1, unused);
        kept.insert(2, live);

        assert_eq!(trim_unreferenced_blobs(&mut kept), 128);
        assert!(!kept.contains_key(&1));
        assert!(kept.contains_key(&2));
        assert_eq!(Arc::strong_count(kept.get(&2).unwrap()), 2);
        assert_eq!(Arc::strong_count(&live_texture_reference), 2);
        assert_eq!(trim_unreferenced_blobs(&mut kept), 0);
    }

    #[test]
    fn index_ignores_rows_whose_blob_file_is_missing() {
        let folder = tempfile::tempdir().unwrap();
        let shape = Shape { dimension: 3, alignment: 0, width: 64, height: 64, depth: 1, mips: 7, format: 71, samples: 1, layout: 0x105, flags: 0 };
        let present = Key { shape, level: 2, digest: 0x11 };
        let missing = Key { shape, level: 3, digest: 0x22 };
        let present_entry = Entry { blob: 0x1234, levels: 2 };
        let missing_entry = Entry { blob: 0x5678, levels: 3 };
        std::fs::write(folder.path().join(format!("{:032x}.lv", present_entry.blob)), [1, 2, 3]).unwrap();
        let index = format!(
            "{}\n{}\n",
            line_of(&present, &present_entry),
            line_of(&missing, &missing_entry)
        );
        std::fs::write(folder.path().join("index.txt"), index).unwrap();

        let loaded = load_index(folder.path());
        assert_eq!(loaded.entries.get(&present).map(|entry| entry.blob), Some(present_entry.blob));
        assert_eq!(loaded.order, vec![present]);
        assert!(!loaded.entries.contains_key(&missing));
    }

    #[test]
    fn index_rows_stream_without_changing_the_persisted_format() {
        let key = Key {
            shape: Shape {
                dimension: 3, alignment: 0, width: 64, height: 64, depth: 1,
                mips: 7, format: 71, samples: 1, layout: 0x105, flags: 0,
            },
            level: 2,
            digest: 0x1234,
        };
        let entry = Entry { blob: 0x5678, levels: 2 };
        let mut output = Vec::new();

        write_index_rows(&mut output, &[(key, entry)]).unwrap();

        assert_eq!(output, format!("{}\n", line_of(&key, &entry)).as_bytes());
        let line = std::str::from_utf8(&output).unwrap().trim_end();
        assert_eq!(parse_line(line), Some((key, entry)));
    }

    #[test]
    fn index_lines_read_back() {
        let key = Key { shape: Shape { dimension: 3, alignment: 0, width: 1024, height: 512, depth: 1, mips: 11, format: 71, samples: 1, layout: 0x105, flags: 0 }, level: 3, digest: 0x0123_4567_89ab_cdef_0011_2233_4455_6677 };
        let entry = Entry { blob: 0xffee_ddcc_bbaa_9988_7766_5544_3322_1100, levels: 3 };
        let (k, e) = parse_line(&line_of(&key, &entry)).expect("a line");
        assert_eq!(k, key);
        assert_eq!((e.blob, e.levels), (entry.blob, entry.levels));
        assert!(parse_line("1 2 3").is_none());
        assert!(parse_line("64 64 71 7 2 11 1234 2").is_none());
    }
}
