//! Build the local source-shader catalog used by native graphics PSO slot 0x1c8.
//!
//! This adapts the measured shaders.rpf entry layout used by ProjectLeonida/mandy
//! PR #1592 (source commit 817b4be0b9dbea4045a0a07470bd01f109fe3d67). It
//! carves the user's raw-DEFLATE DXBC entries, indexes their 0x43 HASH records,
//! and writes all derived bytes under the configured local cache.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use victory_core::Config;
use victory_shader::{Container, FourCC, HwStage, native_programs};
use walkdir::WalkDir;

const CACHE_HEADER: &str = "# native_pso_cache 2";
const HASH_HEADER: &str = "# native_pso_hashes 1";
const CODE_HEADER: &str = "# native_codes 1";
const MAX_ARCHIVE_BYTES: u64 = 8 << 30;
const MAX_STORED_BYTES: usize = 64 << 20;
const MAX_CONTAINER_BYTES: usize = 64 << 20;

struct MappedFile {
    pointer: *const u8,
    length: usize,
    view: windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
}

impl MappedFile {
    fn open(path: &Path) -> Result<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS,
            PAGE_READONLY,
        };

        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let length = file.metadata()?.len();
        anyhow::ensure!(length > 0, "{} is empty", path.display());
        anyhow::ensure!(length <= MAX_ARCHIVE_BYTES, "{} exceeds the 8 GiB archive limit", path.display());
        let length = usize::try_from(length).context("archive does not fit the process address space")?;

        // SAFETY: the file handle is live and the mapping is read-only.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle() as _,
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            )
        };
        anyhow::ensure!(!mapping.is_null(), "CreateFileMappingW failed for {}", path.display());

        // SAFETY: mapping is a live read-only mapping; size 0 maps the whole file.
        let view: MEMORY_MAPPED_VIEW_ADDRESS =
            unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        // SAFETY: the mapped view remains valid after its mapping handle is closed.
        unsafe { CloseHandle(mapping) };
        anyhow::ensure!(!view.Value.is_null(), "MapViewOfFile failed for {}", path.display());

        Ok(Self {
            pointer: view.Value.cast(),
            length,
            view,
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the view remains mapped for the lifetime of self and length
        // was checked against the file size before mapping.
        unsafe { std::slice::from_raw_parts(self.pointer, self.length) }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        // SAFETY: pointer is the live view returned by MapViewOfFile.
        unsafe { UnmapViewOfFile(self.view) };
    }
}

#[derive(Clone)]
struct CatalogEntry {
    stage: &'static str,
    path: String,
    container_hash: [u8; 32],
}

#[derive(Default)]
struct CarveStats {
    candidates: usize,
    rejected: usize,
    containers: usize,
    native_programs: usize,
}

fn stage_name(stage: HwStage) -> &'static str {
    match stage {
        HwStage::Vs => "vs",
        HwStage::Ps => "ps",
        HwStage::Gs => "gs",
        HwStage::Ms => "ms",
        HwStage::Hs => "hs",
        HwStage::Cs => "cs",
        HwStage::Ls => "ls",
        HwStage::Es => "es",
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut result, "{byte:02x}");
    }
    result
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    // std::fs::rename does not replace an existing destination on Windows.
    if path.exists() {
        fs::remove_file(path)?;
    }
    match fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

fn modified_ns(metadata: &fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos())
}

fn archive_stamp(archives: &[PathBuf]) -> Result<String> {
    let mut stamp = String::from(CACHE_HEADER);
    stamp.push('\n');
    for path in archives {
        let canonical = path.canonicalize()?;
        let metadata = fs::metadata(&canonical)?;
        stamp.push_str(&format!(
            "{}\t{}\t{}\n",
            canonical.display(),
            metadata.len(),
            modified_ns(&metadata)
        ));
    }
    Ok(stamp)
}

fn cached_index_valid(directory: &Path, expected_stamp: &str) -> bool {
    if fs::read_to_string(directory.join("source-stamp.txt")).ok().as_deref()
        != Some(expected_stamp)
    {
        return false;
    }
    let hashes = match fs::read_to_string(directory.join("native_hashes.txt")) {
        Ok(text) if text.lines().next() == Some(HASH_HEADER) => text,
        _ => return false,
    };
    match fs::read_to_string(directory.join("native_codes.txt")) {
        Ok(text) if text.lines().next() == Some(CODE_HEADER) => {}
        _ => return false,
    }
    for line in hashes.lines().skip(1) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((digest, rest)) = line.split_once('\t') else {
            return false;
        };
        let Some((_stage, relative)) = rest.split_once('\t') else {
            return false;
        };
        if digest.len() != 32 || relative.is_empty() || relative.contains('\\') || relative.contains(':') {
            return false;
        }
        let path = directory.join(relative);
        if !path.is_file() {
            return false;
        }
    }
    true
}

fn find_shader_archives(root: &Path) -> Result<Vec<PathBuf>> {
    let mut archives = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).into_iter() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::debug!(error = %error, "skipping an inaccessible path while locating shaders.rpf");
                continue;
            }
        };
        if entry.file_type().is_file()
            && entry.file_name().to_string_lossy().eq_ignore_ascii_case("shaders.rpf")
        {
            archives.push(entry.into_path());
        }
    }
    archives.sort();
    archives.dedup();
    Ok(archives)
}

/// Inflate one raw-DEFLATE RPF payload to exactly the size recorded beside it.
///
/// Mandy's retail carver accepts a completed raw-DEFLATE stream even when the
/// stored-length field includes bytes after the stream (zlib exposes those as
/// unused input). Do not require the inflater to consume the whole RPF field:
/// require a real stream end and the exact advertised output size instead.
/// The extra-byte probe handles streams that fill the output buffer exactly
/// before the inflater has consumed the end marker.
fn inflate_raw(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    use zlib_rs::{Inflate, InflateFlush, Status};

    if !(32..MAX_CONTAINER_BYTES).contains(&expected) {
        return None;
    }
    let mut output = Vec::new();
    output.try_reserve_exact(expected).ok()?;
    output.resize(expected, 0);
    let mut inflater = Inflate::new(false, 15);
    let status = inflater
        .decompress(input, &mut output, InflateFlush::NoFlush)
        .ok()?;
    let consumed = usize::try_from(inflater.total_in()).ok()?;
    let produced = usize::try_from(inflater.total_out()).ok()?;
    if status == Status::StreamEnd {
        return (produced == expected).then_some(output);
    }
    if produced != expected || consumed > input.len() {
        return None;
    }
    let mut extra = [0u8; 1];
    let status = inflater
        .decompress(&input[consumed..], &mut extra, InflateFlush::NoFlush)
        .ok()?;
    (status == Status::StreamEnd
        && usize::try_from(inflater.total_out()).ok()? == expected)
        .then_some(output)
}

fn previous_printable_run(bytes: &[u8], nul: usize) -> Option<(usize, &str)> {
    // Match Mandy's RPF carver: the name is a 3..=200 byte printable ASCII
    // run immediately followed by NUL. The regex can match a 200-byte suffix
    // when a longer printable run precedes the NUL.
    let floor = nul.saturating_sub(200);
    let mut start = nul;
    while start > floor && (0x21..=0x7e).contains(&bytes[start - 1]) {
        start -= 1;
    }
    let length = nul.checked_sub(start)?;
    if !(3..=200).contains(&length) {
        return None;
    }
    Some((start, std::str::from_utf8(&bytes[start..nul]).ok()?))
}

fn next_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

/// Scan an RPF9 shaders archive and call consume for each valid DXBC payload.
/// The pattern is: printable name, NUL, kind, u32 stored, u32 id, the same
/// u32 stored again, u32 unpacked size, then raw-DEFLATE bytes.
fn scan_archive<F>(bytes: &[u8], mut consume: F) -> Result<CarveStats>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    let mut stats = CarveStats::default();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let Some(relative_nul) = memchr::memchr(0, &bytes[cursor..]) else {
            break;
        };
        let nul = cursor + relative_nul;
        cursor = nul.saturating_add(1);
        if previous_printable_run(bytes, nul).is_none() {
            continue;
        }
        let fields = nul.saturating_add(1);
        let Some(_kind) = bytes.get(fields).copied() else {
            continue;
        };
        let Some(stored_a) = next_u32(bytes, fields + 1).map(|n| n as usize) else {
            continue;
        };
        let Some(_id) = next_u32(bytes, fields + 5) else {
            continue;
        };
        let Some(stored_b) = next_u32(bytes, fields + 9).map(|n| n as usize) else {
            continue;
        };
        let Some(unpacked) = next_u32(bytes, fields + 13).map(|n| n as usize) else {
            continue;
        };
        if stored_a != stored_b || !(17..MAX_STORED_BYTES).contains(&stored_a) {
            continue;
        }
        if !(33..MAX_CONTAINER_BYTES).contains(&unpacked) {
            continue;
        }
        let compressed = fields.checked_add(17).ok_or_else(|| anyhow::anyhow!("RPF field offset overflow"))?;
        let end = match compressed.checked_add(stored_a) {
            Some(end) if end <= bytes.len() => end,
            _ => continue,
        };
        stats.candidates += 1;
        let Some(container) = inflate_raw(&bytes[compressed..end], unpacked) else {
            stats.rejected += 1;
            continue;
        };
        if container.get(..4) != Some(b"DXBC") {
            stats.rejected += 1;
            continue;
        }
        cursor = end;
        consume(&container)?;
    }
    Ok(stats)
}

fn add_container(
    bytes: &[u8],
    directory: &Path,
    entries: &mut HashMap<[u8; 16], CatalogEntry>,
    ambiguous_hashes: &mut HashSet<[u8; 16]>,
    code_map: &mut HashMap<[u8; 32], [u8; 16]>,
    ambiguous_codes: &mut HashSet<[u8; 32]>,
    stats: &mut CarveStats,
) -> Result<()> {
    let container = match Container::parse(bytes) {
        Ok(container) => container,
        Err(_) => {
            stats.rejected += 1;
            return Ok(());
        }
    };
    let Some(hash_part) = container.part(FourCC::HASH) else {
        return Ok(());
    };
    if hash_part.data.len() < 20 {
        stats.rejected += 1;
        return Ok(());
    }
    let mut digest = [0u8; 16];
    digest.copy_from_slice(&hash_part.data[4..20]);

    let Some(dxil) = container.part(FourCC::DXIL).or(container.part(FourCC::ACCC)) else {
        return Ok(());
    };
    let programs = match native_programs(dxil.data) {
        Ok(programs) if !programs.is_empty() => programs,
        _ => return Ok(()),
    };
    let mut stages = HashSet::new();
    for program in &programs {
        stages.insert(stage_name(program.stage));
    }
    if stages.len() != 1 {
        // A digest must resolve to one host-translatable stage. A combined
        // or otherwise ambiguous container is intentionally not catalogued.
        stats.rejected += 1;
        return Ok(());
    }
    let stage = *stages.iter().next().expect("one stage was checked");
    let container_hash = *blake3::hash(bytes).as_bytes();
    let digest_hex = hex(&digest);
    let relative = format!("containers/{digest_hex}.dxbc");

    if ambiguous_hashes.contains(&digest) {
        return Ok(());
    }
    if let Some(previous) = entries.get(&digest) {
        if previous.stage != stage || previous.container_hash != container_hash {
            entries.remove(&digest);
            ambiguous_hashes.insert(digest);
            stats.rejected += 1;
            return Ok(());
        }
    } else {
        let file = directory.join(&relative);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        // The source archive may have changed since the previous cache
        // generation. Replace stale content for this digest; conflicting
        // records in the current scan are detected by the in-memory map.
        write_atomic(&file, bytes)?;
        entries.insert(
            digest,
            CatalogEntry {
                stage,
                path: relative,
                container_hash,
            },
        );
        stats.containers += 1;
    }

    // The native code hash is a safe fallback when a stage's record blob
    // lacks a usable HASH match. It maps to the same original container,
    // keeping Tall's translator and stage I/O metadata intact.
    for program in &programs {
        let program_stage = stage_name(program.stage);
        if program_stage != stage {
            continue;
        }
        let code_hash = *blake3::hash(&program.code).as_bytes();
        if ambiguous_codes.contains(&code_hash) {
            continue;
        }
        if let Some(previous) = code_map.get(&code_hash) {
            if previous != &digest {
                code_map.remove(&code_hash);
                ambiguous_codes.insert(code_hash);
            }
        } else {
            code_map.insert(code_hash, digest);
        }
    }
    stats.native_programs += programs.len();
    Ok(())
}

fn write_catalogs(
    directory: &Path,
    entries: &HashMap<[u8; 16], CatalogEntry>,
    code_map: &HashMap<[u8; 32], [u8; 16]>,
) -> Result<PathBuf> {
    let mut hashes = String::from(HASH_HEADER);
    hashes.push('\n');
    let mut ordered: Vec<_> = entries.iter().collect();
    ordered.sort_by_key(|(digest, _)| **digest);
    for (digest, entry) in ordered {
        hashes.push_str(&format!("{}\t{}\t{}\n", hex(digest), entry.stage, entry.path));
    }
    write_atomic(&directory.join("native_hashes.txt"), hashes.as_bytes())?;

    let mut codes = String::from(CODE_HEADER);
    codes.push('\n');
    let mut ordered_codes: Vec<_> = code_map.iter().collect();
    ordered_codes.sort_by_key(|(hash, _)| **hash);
    for (hash, digest) in ordered_codes {
        if entries.contains_key(digest) {
            codes.push_str(&format!("{}\t{}\n", hex(hash), hex(digest)));
        }
    }
    write_atomic(&directory.join("native_codes.txt"), codes.as_bytes())?;
    Ok(directory.join("native_hashes.txt"))
}

/// Prepare the source catalog automatically. An explicit VICTORY_NATIVE_SHADER_INDEX
/// always wins; otherwise all local shaders.rpf archives are carved into the
/// configured cache, never into the repository.
pub(crate) fn prepare(cfg: &Config, title_dir: &Path) -> Result<Option<PathBuf>> {
    if std::env::var_os("VICTORY_NATIVE_SHADER_INDEX").is_some() {
        return Ok(None);
    }
    let mut roots = vec![title_dir.to_owned()];
    if let Some(game_dir) = cfg.game_dir.as_deref() {
        let title_root = title_dir.canonicalize().unwrap_or_else(|_| title_dir.to_owned());
        let game_root = game_dir.canonicalize().unwrap_or_else(|_| game_dir.to_owned());
        if title_root != game_root {
            roots.push(game_dir.to_owned());
        }
    }
    let mut archives = Vec::new();
    for root in roots {
        archives.extend(find_shader_archives(&root)?);
    }
    archives.sort();
    archives.dedup();
    if archives.is_empty() {
        tracing::debug!(path = %title_dir.display(), "no shaders.rpf found; native graphics pipeline catalog was not built");
        return Ok(None);
    }

    let directory = cfg.cache_subdir("native-pso")?;
    let _containers = cfg.cache_subdir("native-pso/containers")?;
    let stamp = archive_stamp(&archives)?;
    let stamp_file = directory.join("source-stamp.txt");
    if cached_index_valid(&directory, &stamp) {
        let index = directory.join("native_hashes.txt");
        tracing::info!(
            entries = fs::read_to_string(&index)
                .map(|s| s.lines().count().saturating_sub(1))
                .unwrap_or(0),
            "reusing the native graphics shader catalog"
        );
        return Ok(Some(index));
    }

    let mut entries = HashMap::new();
    let mut ambiguous_hashes = HashSet::new();
    let mut code_map = HashMap::new();
    let mut ambiguous_codes = HashSet::new();
    let mut total = CarveStats::default();

    for archive in &archives {
        let mapped = MappedFile::open(archive)?;
        let stats = scan_archive(mapped.bytes(), |bytes| {
            add_container(
                bytes,
                &directory,
                &mut entries,
                &mut ambiguous_hashes,
                &mut code_map,
                &mut ambiguous_codes,
                &mut total,
            )
        })
        .with_context(|| format!("carving native shaders from {}", archive.display()))?;
        tracing::info!(
            archive = %archive.display(),
            candidates = stats.candidates,
            rejected = stats.rejected,
            "scanned shaders.rpf"
        );
        total.candidates += stats.candidates;
        total.rejected += stats.rejected;
    }

    if entries.is_empty() {
        tracing::warn!(
            candidates = total.candidates,
            rejected = total.rejected,
            "shaders.rpf contained no usable native DXBC shader containers; slot 0x1c8 still needs an external catalog"
        );
        return Ok(None);
    }

    let index = write_catalogs(&directory, &entries, &code_map)?;
    write_atomic(&stamp_file, stamp.as_bytes())?;
    tracing::info!(
        containers = entries.len(),
        code_hashes = code_map.len(),
        ambiguous_hashes = ambiguous_hashes.len(),
        ambiguous_code_hashes = ambiguous_codes.len(),
        "native graphics shader catalog ready"
    );
    Ok(Some(index))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpf_entry(name: &[u8], kind: u8, payload: &[u8]) -> Vec<u8> {
        rpf_entry_with_tail(name, kind, payload, &[])
    }

    fn rpf_entry_with_tail(name: &[u8], kind: u8, payload: &[u8], tail: &[u8]) -> Vec<u8> {
        use zlib_rs::{DeflateConfig, ReturnCode, compress_bound, compress_slice};
        let mut compressed = vec![0u8; compress_bound(payload.len())];
        let config = DeflateConfig {
            window_bits: -15,
            ..DeflateConfig::new(6)
        };
        let (compressed, result) = compress_slice(&mut compressed, payload, config);
        assert_eq!(result, ReturnCode::Ok);
        let stored = (compressed.len() + tail.len()) as u32;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(name);
        bytes.push(0);
        bytes.push(kind);
        bytes.extend_from_slice(&stored.to_le_bytes());
        bytes.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        bytes.extend_from_slice(&stored.to_le_bytes());
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(compressed);
        bytes.extend_from_slice(tail);
        bytes
    }

    #[test]
    fn rpf_scan_carves_valid_dxbc_entries_and_skips_non_dxbc_payloads() {
        let mut archive = vec![0x7fu8; 64];
        archive.extend_from_slice(&rpf_entry(
            b"PS_test_shader",
            0,
            b"DXBC synthetic shader payload with enough bytes for a container",
        ));
        archive.extend_from_slice(&[0x42; 24]);
        archive.extend_from_slice(&rpf_entry(
            b"VS_second",
            1,
            b"this is a sufficiently long non-DXBC payload rejected after inflate",
        ));
        let mut carved = Vec::new();
        let stats = scan_archive(&archive, |data| {
            carved.push(data.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(carved.len(), 1);
        assert_eq!(
            &carved[0],
            b"DXBC synthetic shader payload with enough bytes for a container"
        );
        assert_eq!(stats.candidates, 2);
        assert_eq!(stats.rejected, 1);
    }

    #[test]
    fn rpf_scan_accepts_trailing_bytes_after_a_complete_raw_deflate_stream() {
        let payload = b"DXBC padded compressed payload with enough bytes for the test";
        let padding = [0u8; 16];
        let archive = rpf_entry_with_tail(b"PS_padded", 0, payload, &padding);
        let mut carved = Vec::new();
        let stats = scan_archive(&archive, |data| {
            carved.push(data.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(carved, [payload.to_vec()]);
        assert_eq!(stats.candidates, 1);
        assert_eq!(stats.rejected, 0);
    }

    #[test]
    fn printable_name_scan_matches_the_200_byte_rpf_carver_window() {
        let mut bytes = b"prefix-too-long-".to_vec();
        bytes.extend(std::iter::repeat_n(b'A', 200));
        bytes.push(0);
        let (start, name) = previous_printable_run(&bytes, bytes.len() - 1).unwrap();
        assert_eq!(name.len(), 200);
        assert_eq!(&bytes[start..start + 3], b"AAA");
    }
}
