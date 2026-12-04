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

const CACHE_HEADER: &str = "# native_pso_cache 4";
const HASH_HEADER: &str = "# native_pso_hashes 1";
const CODE_HEADER: &str = "# native_codes 2";
const PIPELINE_LIBRARY_MAGIC: &[u8; 4] = b"PS\0\x09";
const PIPELINE_LIBRARY_HEADER: usize = 0x80;
const PIPELINE_GRAPHICS_RECORD: usize = 0x70;
const PIPELINE_COMPUTE_RECORD: usize = 24;
const PIPELINE_BLOCK_BYTES: usize = 1 << 16;
const MAX_PIPELINE_LIBRARY_BYTES: usize = 512 << 20;
const MAX_PIPELINE_ITEMS: usize = 1_000_000;
const PIPELINE_NONE: u32 = u32::MAX;
const MAX_ARCHIVE_BYTES: u64 = 8 << 30;
const MAX_STORED_BYTES: usize = 64 << 20;
const MAX_CONTAINER_BYTES: usize = 256 << 20;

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
    inflate_rejected: usize,
    non_dxbc: usize,
    container_parse_rejected: usize,
    native_program_parse_rejected: usize,
    native_program_parse_examples: Vec<String>,
    invalid_hash: usize,
    missing_hash: usize,
    missing_shader_part: usize,
    unsupported_stage: usize,
    hash_conflicts: usize,
    container_parse_examples: Vec<String>,
    containers: usize,
    native_programs: usize,
    pipeline_programs: usize,
    pipeline_code_hashes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CodeRef {
    digest: [u8; 16],
    verify_source_code: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PipelineCodeRef {
    digest: [u8; 16],
    stage: &'static str,
}

struct PipelineCodeIndex {
    codes: HashMap<[u8; 32], PipelineCodeRef>,
    ambiguous: HashSet<[u8; 32]>,
    programs: usize,
    compute: Vec<ComputePsoRecord>,
    compute_discovered: usize,
    compute_rejected: usize,
}

struct ComputePsoRecord {
    pipeline_id: u64,
    packet: Vec<u8>,
    hash: Option<Vec<u8>>,
    code: Vec<u8>,
    metadata: Vec<u8>,
}

const MAX_FSPX_SECTION: usize = 16 << 20;
const MAX_OFFLINE_COMPUTE_RECORDS: usize = 100_000;
const MAX_OFFLINE_COMPUTE_BYTES: usize = 512 << 20;

struct PipelineLayout {
    graphics: usize,
    compute: usize,
    blobs: usize,
    programs: usize,
    compute_table: usize,
    blob_table: usize,
    program_table: usize,
    blob_data: usize,
    code_data: usize,
    blob_bytes: usize,
    code_bytes: usize,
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

/// DXIL program-kind values from the DXBC DXIL part header.
fn dxil_stage_name(dxil: &[u8]) -> Option<&'static str> {
    if dxil.get(8..12)? != b"DXIL" {
        return None;
    }
    let version = u32::from_le_bytes(dxil.get(..4)?.try_into().ok()?);
    let kind = (version >> 16) as u16;
    Some(match kind {
        0 => "ps",
        1 => "vs",
        2 => "gs",
        3 => "hs",
        4 => "ds",
        5 => "cs",
        13 => "ms",
        14 => "as",
        _ => return None,
    })
}

fn insert_code_ref(
    codes: &mut HashMap<[u8; 32], CodeRef>,
    ambiguous: &mut HashSet<[u8; 32]>,
    code_hash: [u8; 32],
    digest: [u8; 16],
    verify_source_code: bool,
) -> Result<()> {
    if ambiguous.contains(&code_hash) {
        return Ok(());
    }
    if let Some(previous) = codes.get_mut(&code_hash) {
        if previous.digest != digest {
            codes.remove(&code_hash);
            ambiguous.insert(code_hash);
        } else {
            previous.verify_source_code |= verify_source_code;
        }
    } else {
        codes.try_reserve(1).context("reserving native code index")?;
        codes.insert(code_hash, CodeRef { digest, verify_source_code });
    }
    Ok(())
}

fn pipeline_library_size(header: &[u8]) -> Option<usize> {
    if header.get(..4)? != PIPELINE_LIBRARY_MAGIC || header.len() < PIPELINE_LIBRARY_HEADER {
        return None;
    }
    let graphics = next_u32(header, 0x50)? as usize;
    let compute = next_u32(header, 0x54)? as usize;
    let blobs = next_u32(header, 0x58)? as usize;
    let programs = next_u32(header, 0x5c)? as usize;
    let blob_bytes = next_u32(header, 0x60)? as usize;
    let code_bytes = next_u32(header, 0x64)? as usize;
    if [graphics, compute, blobs, programs].into_iter().any(|n| n > MAX_PIPELINE_ITEMS) {
        return None;
    }
    let compute_table = PIPELINE_LIBRARY_HEADER
        .checked_add(graphics.checked_mul(PIPELINE_GRAPHICS_RECORD)?)?;
    let blob_table = compute_table.checked_add(compute.checked_mul(PIPELINE_COMPUTE_RECORD)?)?;
    let program_table = blob_table.checked_add(blobs.checked_mul(8)?)?;
    let blob_data = program_table.checked_add(programs.checked_mul(8)?)?;
    let code_data = blob_data.checked_add(blob_bytes)?;
    let end = code_data.checked_add(code_bytes)?;
    (end <= MAX_PIPELINE_LIBRARY_BYTES).then_some(end)
}

fn pipeline_layout(bytes: &[u8]) -> Option<PipelineLayout> {
    let expected = pipeline_library_size(bytes)?;
    if expected != bytes.len() {
        return None;
    }
    let graphics = next_u32(bytes, 0x50)? as usize;
    let compute = next_u32(bytes, 0x54)? as usize;
    let blobs = next_u32(bytes, 0x58)? as usize;
    let programs = next_u32(bytes, 0x5c)? as usize;
    let blob_bytes = next_u32(bytes, 0x60)? as usize;
    let code_bytes = next_u32(bytes, 0x64)? as usize;
    let compute_table = PIPELINE_LIBRARY_HEADER.checked_add(graphics.checked_mul(PIPELINE_GRAPHICS_RECORD)?)?;
    let blob_table = compute_table.checked_add(compute.checked_mul(PIPELINE_COMPUTE_RECORD)?)?;
    let program_table = blob_table.checked_add(blobs.checked_mul(8)?)?;
    let blob_data = program_table.checked_add(programs.checked_mul(8)?)?;
    let code_data = blob_data.checked_add(blob_bytes)?;
    Some(PipelineLayout {
        graphics, compute, blobs, programs, compute_table, blob_table,
        program_table, blob_data, code_data, blob_bytes, code_bytes,
    })
}

fn pipeline_table_entry(bytes: &[u8], table: usize, index: usize) -> Option<(usize, usize)> {
    let at = table.checked_add(index.checked_mul(8)?)?;
    Some((next_u32(bytes, at)? as usize, next_u32(bytes, at.checked_add(4)?)? as usize))
}

fn pipeline_section(
    bytes: &[u8], section: usize, section_size: usize, offset: usize, size: usize,
) -> Option<&[u8]> {
    let end = offset.checked_add(size)?;
    if end > section_size { return None; }
    let start = section.checked_add(offset)?;
    bytes.get(start..start.checked_add(size)?)
}

/// Mandy's stage resource-layout blob ends with a 0x43 record carrying the
/// 16-byte HASH digest of its source DXBC container.
fn pipeline_stage_digest(blob: &[u8]) -> Option<[u8; 16]> {
    let head = match *blob.first()? { 2 => 16, 3 => 24, _ => return None };
    if blob.len() < head || next_u32(blob, head - 4)? != 0x40 { return None; }
    let mut offset = head;
    while offset.checked_add(4)? <= blob.len() {
        match next_u32(blob, offset)? {
            0x41 | 0x42 => offset = offset.checked_add(32)?,
            0x43 => {
                let digest = blob.get(offset.checked_add(4)?..offset.checked_add(20)?)?;
                return digest.try_into().ok();
            }
            _ => return None,
        }
    }
    None
}

fn parse_pipeline_library(bytes: &[u8]) -> Option<PipelineCodeIndex> {
    let layout = pipeline_layout(bytes)?;
    let mut codes: HashMap<[u8; 32], PipelineCodeRef> = HashMap::new();
    let mut ambiguous: HashSet<[u8; 32]> = HashSet::new();
    let mut seen_programs = HashSet::new();
    let mut compute = Vec::new();
    let mut compute_bytes = 0usize;
    let mut compute_rejected = 0usize;
    for index in 0..layout.compute {
        let Some(at) = layout.compute_table.checked_add(index.checked_mul(PIPELINE_COMPUTE_RECORD)?) else {
            compute_rejected += 1;
            continue;
        };
        let Some(id_bytes) = bytes.get(at..at + 8) else {
            compute_rejected += 1;
            continue;
        };
        let pipeline_id = u64::from_le_bytes(id_bytes.try_into().ok()?);
        let Some(state) = next_u32(bytes, at.checked_add(8)?) else { compute_rejected += 1; continue; };
        let Some(hash_index) = next_u32(bytes, at.checked_add(12)?) else { compute_rejected += 1; continue; };
        let Some(program) = next_u32(bytes, at.checked_add(16)?) else { compute_rejected += 1; continue; };
        let Some(metadata_index) = next_u32(bytes, at.checked_add(20)?) else { compute_rejected += 1; continue; };
        if state == PIPELINE_NONE || state as usize >= layout.blobs
            || (hash_index != PIPELINE_NONE && hash_index as usize >= layout.blobs)
            || program == PIPELINE_NONE || program as usize >= layout.programs
            || metadata_index == PIPELINE_NONE || metadata_index as usize >= layout.blobs
        {
            compute_rejected += 1;
            continue;
        }
        let section = |table: usize, data: usize, total: usize, item: u32| -> Option<Vec<u8>> {
            let (offset, size) = pipeline_table_entry(bytes, table, item as usize)?;
            if size == 0 || size > MAX_FSPX_SECTION { return None; }
            let source = pipeline_section(bytes, data, total, offset, size)?;
            let mut copy = Vec::new();
            copy.try_reserve_exact(size).ok()?;
            copy.extend_from_slice(source);
            Some(copy)
        };
        let Some(packet) = section(layout.blob_table, layout.blob_data, layout.blob_bytes, state) else {
            compute_rejected += 1;
            continue;
        };
        let hash = if hash_index == PIPELINE_NONE { None } else {
            match section(layout.blob_table, layout.blob_data, layout.blob_bytes, hash_index) {
                Some(value) => Some(value),
                None => { compute_rejected += 1; continue; }
            }
        };
        let Some(code) = section(layout.program_table, layout.code_data, layout.code_bytes, program) else {
            compute_rejected += 1;
            continue;
        };
        let Some(metadata) = section(layout.blob_table, layout.blob_data, layout.blob_bytes, metadata_index) else {
            compute_rejected += 1;
            continue;
        };
        let record_bytes = packet.len()
            .checked_add(hash.as_ref().map_or(0, Vec::len))
            .and_then(|size| size.checked_add(code.len()))
            .and_then(|size| size.checked_add(metadata.len()));
        if packet.len() < 0x1c || code.len() % 4 != 0 || metadata.len() < 0x18
            || compute.len() >= MAX_OFFLINE_COMPUTE_RECORDS
            || record_bytes.is_none_or(|size| size > MAX_OFFLINE_COMPUTE_BYTES.saturating_sub(compute_bytes))
            || compute.try_reserve(1).is_err()
        {
            compute_rejected += 1;
            continue;
        }
        compute_bytes += record_bytes.unwrap_or(0);
        compute.push(ComputePsoRecord { pipeline_id, packet, hash, code, metadata });
    }
    for index in 0..layout.graphics {
        let Some(at) = index.checked_mul(PIPELINE_GRAPHICS_RECORD)
            .and_then(|offset| PIPELINE_LIBRARY_HEADER.checked_add(offset)) else { continue; };
        // Malformed graphics records do not invalidate independent compute records.
        let Some(state_blob) = next_u32(bytes, at.checked_add(8)?) else { continue; };
        let Some(input_layout_blob) = next_u32(bytes, at.checked_add(12)?) else { continue; };
        if [state_blob, input_layout_blob]
            .into_iter()
            .any(|blob| blob != PIPELINE_NONE && blob as usize >= layout.blobs)
        {
            continue;
        }
        for slot in 0..7usize {
            let Some(pair) = slot.checked_mul(8).and_then(|offset| at.checked_add(56 + offset)) else { continue; };
            let Some(program) = next_u32(bytes, pair) else { continue; };
            let Some(blob) = next_u32(bytes, pair.checked_add(4)?) else { continue; };
            if (program != PIPELINE_NONE && program as usize >= layout.programs)
                || (blob != PIPELINE_NONE && blob as usize >= layout.blobs) {
                continue;
            }
            let stage = match slot { 0 => "ps", 1 => "vs", 2 => "ms", _ => continue };
            if program == PIPELINE_NONE || blob == PIPELINE_NONE { continue; }
            let Some((blob_offset, blob_size)) = pipeline_table_entry(bytes, layout.blob_table, blob as usize) else { continue; };
            let Some(stage_blob) = pipeline_section(bytes, layout.blob_data, layout.blob_bytes, blob_offset, blob_size) else { continue; };
            let Some(digest) = pipeline_stage_digest(stage_blob) else { continue; };
            let Some((code_offset, code_size)) = pipeline_table_entry(bytes, layout.program_table, program as usize) else { continue; };
            let Some(code) = pipeline_section(bytes, layout.code_data, layout.code_bytes, code_offset, code_size) else { continue; };
            if code.len() < 36 || code.len() % 4 != 0 { continue; }
            let hash = *blake3::hash(code).as_bytes();
            seen_programs.insert((program, stage));
            if ambiguous.contains(&hash) { continue; }
            let candidate = PipelineCodeRef { digest, stage };
            if let Some(previous) = codes.get(&hash) {
                if previous.digest != digest || previous.stage != stage {
                    codes.remove(&hash);
                    ambiguous.insert(hash);
                }
            } else {
                codes.try_reserve(1).ok()?;
                codes.insert(hash, candidate);
            }
        }
    }
    Some(PipelineCodeIndex {
        codes,
        ambiguous,
        programs: seen_programs.len(),
        compute_discovered: layout.compute,
        compute_rejected,
        compute,
    })
}

fn inflate_zlib_block(input: &[u8]) -> Option<(Vec<u8>, usize)> {
    use zlib_rs::{Inflate, InflateFlush, Status};
    let capacity = PIPELINE_BLOCK_BYTES.checked_add(1)?;
    let mut output = Vec::new();
    output.try_reserve_exact(capacity).ok()?;
    output.resize(capacity, 0);
    let mut inflater = Inflate::new(true, 15);
    let status = inflater.decompress(input, &mut output, InflateFlush::NoFlush).ok()?;
    let mut consumed = usize::try_from(inflater.total_in()).ok()?;
    let mut produced = usize::try_from(inflater.total_out()).ok()?;
    let mut status = status;
    if status != Status::StreamEnd {
        if produced != PIPELINE_BLOCK_BYTES || consumed > input.len() { return None; }
        let mut extra = [0u8; 1];
        status = inflater.decompress(&input[consumed..], &mut extra, InflateFlush::NoFlush).ok()?;
        consumed = usize::try_from(inflater.total_in()).ok()?;
        produced = usize::try_from(inflater.total_out()).ok()?;
    }
    if status != Status::StreamEnd || produced > PIPELINE_BLOCK_BYTES || consumed == 0 { return None; }
    output.truncate(produced);
    Some((output, consumed))
}

/// Reassemble Mandy's appended pipeline library: one independent zlib stream
/// per 64 KiB block, following the raw-DEFLATE DXBC entries in shaders.rpf.
fn find_pipeline_library(archive: &[u8]) -> Option<Vec<u8>> {
    let mut cursor = 0usize;
    let mut library: Option<Vec<u8>> = None;
    let mut expected: Option<usize> = None;
    while cursor < archive.len() {
        let Some(relative) = memchr::memchr(0x78, &archive[cursor..]) else { break; };
        let start = cursor.checked_add(relative)?;
        if !matches!(archive.get(start + 1).copied(), Some(0x01 | 0x5e | 0x9c | 0xda)) {
            cursor = start + 1;
            continue;
        }
        let input_end = start.saturating_add(2 * PIPELINE_BLOCK_BYTES).min(archive.len());
        let Some((block, consumed)) = inflate_zlib_block(&archive[start..input_end]) else {
            cursor = start + 1;
            continue;
        };
        if let Some(out) = library.as_mut() {
            let limit = expected?;
            let remaining = limit.checked_sub(out.len())?;
            let expected_block = remaining.min(PIPELINE_BLOCK_BYTES);
            // Mandy's file is a chain of independent 64 KiB zlib blocks
            // (the final block is the exact remainder). Ignore a coincidental
            // zlib stream in a small inter-block gap instead of appending it.
            if block.len() != expected_block {
                cursor = start + 1;
                continue;
            }
            out.try_reserve(block.len()).ok()?;
            out.extend_from_slice(&block);
        } else if block.starts_with(PIPELINE_LIBRARY_MAGIC) && block.len() >= PIPELINE_LIBRARY_HEADER {
            let Some(size) = pipeline_library_size(&block) else {
                cursor = start + 1;
                continue;
            };
            if block.len() != size.min(PIPELINE_BLOCK_BYTES) {
                cursor = start + 1;
                continue;
            }
            let mut out = Vec::new();
            out.try_reserve_exact(size).ok()?;
            out.extend_from_slice(&block);
            expected = Some(size);
            library = Some(out);
        }
        cursor = start.checked_add(consumed)?;
        if library.as_ref().is_some_and(|out| Some(out.len()) == expected) { break; }
    }
    let out = library?;
    (Some(out.len()) == expected).then_some(out)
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
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    // A process-specific sibling avoids two concurrent preparation runs
    // truncating or renaming each other's temporary catalog files.
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(format!(".tmp.{}", std::process::id()));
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

    let source: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // MoveFileExW with REPLACE_EXISTING replaces the old cache entry in one
    // filesystem operation; never delete the last valid catalog first.
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved != 0 {
        Ok(())
    } else {
        let error = io::Error::last_os_error();
        let _ = fs::remove_file(&temporary);
        Err(error)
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

const OFFLINE_COMPUTE_IMPORT_VERSION: u32 = 2;

fn offline_compute_cache_signature(directory: &Path) -> Result<String> {
    let mut signature = String::new();
    for name in [
        "known-shaders.bin",
        "known-pipelines.bin",
        "offline-compute-provenance.txt",
        "offline-compute-stats.txt",
    ] {
        match fs::metadata(directory.join(name)) {
            Ok(metadata) => signature.push_str(&format!(
                "{name}\t{}\t{}\n",
                metadata.len(),
                modified_ns(&metadata)
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                signature.push_str(&format!("{name}\tmissing\n"));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(blake3::hash(signature.as_bytes()).to_hex().to_string())
}

fn offline_compute_import_stamp(source_stamp: &str, cache_signature: &str) -> String {
    format!(
        "version={OFFLINE_COMPUTE_IMPORT_VERSION}\nsource={}\ncache={cache_signature}\n",
        blake3::hash(source_stamp.as_bytes()).to_hex()
    )
}

fn offline_compute_import_stamp_valid(
    directory: &Path,
    source_stamp: &str,
) -> Result<bool> {
    let signature = offline_compute_cache_signature(directory)?;
    let expected = offline_compute_import_stamp(source_stamp, &signature);
    Ok(fs::read_to_string(directory.join("offline-compute-import.stamp"))
        .ok()
        .as_deref()
        == Some(expected.as_str()))
}

fn write_offline_compute_import_stamp(
    directory: &Path,
    source_stamp: &str,
) -> Result<()> {
    let signature = offline_compute_cache_signature(directory)?;
    let stamp = offline_compute_import_stamp(source_stamp, &signature);
    write_atomic(&directory.join("offline-compute-import.stamp"), stamp.as_bytes())?;
    Ok(())
}

fn import_offline_compute_from_archives(
    archives: &[PathBuf],
    pipeline_cache: &Path,
    source_stamp: &str,
) -> Result<()> {
    if offline_compute_import_stamp_valid(pipeline_cache, source_stamp)? {
        let stats = fs::read_to_string(pipeline_cache.join("offline-compute-stats.txt"))?;
        let mut values = [0usize; 5];
        for line in stats.lines() {
            if let Some((name, value)) = line.split_once('=')
                && let Ok(value) = value.parse::<usize>()
            {
                match name {
                    "discovered" => values[0] = value,
                    "validated" => values[1] = value,
                    "rejected" => values[2] = value,
                    "added" => values[3] = value,
                    "malformed_libraries" => values[4] = value,
                    _ => {}
                }
            }
        }
        tracing::info!(
            discovered = values[0],
            validated = values[1],
            rejected = values[2],
            added = values[3],
            malformed_libraries = values[4],
            "offline compute PSO import cache is current"
        );
        return Ok(());
    }

    let mut records = Vec::<ComputePsoRecord>::new();
    let mut compute_bytes = 0usize;
    let mut discovered = 0usize;
    let mut rejected = 0usize;
    let mut malformed_libraries = 0usize;
    for archive in archives {
        let mapped = MappedFile::open(archive)?;
        let Some(library) = find_pipeline_library(mapped.bytes()) else {
            continue;
        };
        let Some(index) = parse_pipeline_library(&library) else {
            malformed_libraries += 1;
            continue;
        };
        discovered += index.compute_discovered;
        rejected += index.compute_rejected;
        for record in index.compute {
            let size = record.packet.len()
                .saturating_add(record.hash.as_ref().map_or(0, Vec::len))
                .saturating_add(record.code.len())
                .saturating_add(record.metadata.len());
            if records.len() >= MAX_OFFLINE_COMPUTE_RECORDS
                || size > MAX_OFFLINE_COMPUTE_BYTES.saturating_sub(compute_bytes)
                || records.try_reserve(1).is_err()
            {
                rejected += 1;
                continue;
            }
            compute_bytes += size;
            records.push(record);
        }
    }

    let import_records: Vec<_> = records.iter().map(|record| {
        victory_hle::known_pipelines::OfflineComputeRecord {
            pipeline_id: record.pipeline_id,
            packet: &record.packet,
            hash: record.hash.as_deref(),
            code: &record.code,
            metadata: &record.metadata,
        }
    }).collect();
    let imported = victory_hle::known_pipelines::import_offline_compute(
        pipeline_cache,
        &import_records,
    ).context("persisting offline compute PSOs from cached native shader archives")?;
    let rejected = rejected + imported.rejected;
    tracing::info!(
        discovered,
        validated = imported.validated,
        rejected,
        added = imported.added,
        malformed_libraries,
        "offline compute PSO extraction and provenance import complete"
    );
    let stats = format!(
        "discovered={discovered}\nvalidated={}\nrejected={rejected}\nadded={}\nmalformed_libraries={malformed_libraries}\n",
        imported.validated,
        imported.added,
    );
    write_atomic(&pipeline_cache.join("offline-compute-stats.txt"), stats.as_bytes())?;
    write_offline_compute_import_stamp(pipeline_cache, source_stamp)?;
    Ok(())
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
    // Match Mandy's regex window: the match may be the final 200 printable
    // bytes of a longer run immediately before NUL.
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
            stats.inflate_rejected += 1;
            continue;
        };
        if container.get(..4) != Some(b"DXBC") {
            stats.rejected += 1;
            stats.non_dxbc += 1;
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
    code_map: &mut HashMap<[u8; 32], CodeRef>,
    ambiguous_codes: &mut HashSet<[u8; 32]>,
    stats: &mut CarveStats,
) -> Result<()> {
    let container = match Container::parse(bytes) {
        Ok(container) => container,
        Err(error) => {
            stats.rejected += 1;
            stats.container_parse_rejected += 1;
            if stats.container_parse_examples.len() < 3 {
                stats.container_parse_examples.push(error.to_string());
            }
            return Ok(());
        }
    };
    let Some(hash_part) = container.part(FourCC::HASH) else {
        stats.missing_hash += 1;
        return Ok(());
    };
    if hash_part.data.len() < 20 {
        stats.rejected += 1;
        stats.invalid_hash += 1;
        return Ok(());
    }
    let mut digest = [0u8; 16];
    digest.copy_from_slice(&hash_part.data[4..20]);

    let dxil_part = container.part(FourCC::DXIL);
    let accc_part = container.part(FourCC::ACCC);
    let (part, dxil_stage) = if let Some(dxil) = dxil_part {
        (dxil, dxil_stage_name(dxil.data))
    } else if let Some(accc) = accc_part {
        (accc, None)
    } else {
        stats.missing_shader_part += 1;
        return Ok(());
    };
    let programs = match native_programs(part.data) {
        Ok(programs) => programs,
        Err(error) => {
            stats.native_program_parse_rejected += 1;
            if stats.native_program_parse_examples.len() < 3 {
                stats.native_program_parse_examples.push(error.to_string());
            }
            return Ok(());
        }
    };
    let program_stages: HashSet<_> = programs.iter().map(|program| stage_name(program.stage)).collect();
    let stage = dxil_stage
        .or_else(|| (program_stages.len() == 1).then(|| *program_stages.iter().next().expect("one stage")))
        .or_else(|| (programs.len() == 1).then(|| stage_name(programs[0].stage)));
    let Some(stage) = stage else {
        stats.unsupported_stage += 1;
        return Ok(());
    };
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
            stats.hash_conflicts += 1;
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
        insert_code_ref(code_map, ambiguous_codes, code_hash, digest, true)?;
    }
    stats.native_programs += programs.len();
    Ok(())
}

fn write_catalogs(
    directory: &Path,
    entries: &HashMap<[u8; 16], CatalogEntry>,
    code_map: &HashMap<[u8; 32], CodeRef>,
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
        if entries.contains_key(&digest.digest) {
            codes.push_str(&format!(
                "{}\t{}\t{}\n",
                hex(hash),
                hex(&digest.digest),
                u8::from(digest.verify_source_code)
            ));
        }
    }
    write_atomic(&directory.join("native_codes.txt"), codes.as_bytes())?;
    Ok(directory.join("native_hashes.txt"))
}

/// Prepare the source catalog automatically. An explicit VICTORY_NATIVE_SHADER_INDEX
/// always wins; otherwise all local shaders.rpf archives are carved into the
/// configured cache, under `target/paths` by default.
pub(crate) fn prepare(cfg: &Config, title_dir: &Path) -> Result<Option<PathBuf>> {
    prepare_many(cfg, std::slice::from_ref(&title_dir.to_owned()))
}

/// Build one native catalog and one offline-compute import stamp for all roots
/// participating in a preparation run. Keeping the archive set together avoids
/// cache-stamp thrashing when callers prepare more than one title directory.
pub(crate) fn prepare_many(
    cfg: &Config,
    title_dirs: &[PathBuf],
) -> Result<Option<PathBuf>> {
    let external_index = std::env::var_os("VICTORY_NATIVE_SHADER_INDEX").is_some();
    let mut roots: Vec<PathBuf> = title_dirs.iter()
        .map(|root| root.canonicalize().unwrap_or_else(|_| root.clone()))
        .collect();
    if let Some(game_dir) = cfg.game_dir.as_deref() {
        let game_root = game_dir.canonicalize().unwrap_or_else(|_| game_dir.to_owned());
        if !roots.contains(&game_root) {
            roots.push(game_root);
        }
    }
    roots.sort();
    roots.dedup();
    let mut archives = Vec::new();
    for root in roots {
        archives.extend(find_shader_archives(&root)?);
    }
    archives.sort();
    archives.dedup();
    if archives.is_empty() {
        tracing::debug!(roots = ?title_dirs, "no shaders.rpf found; native pipeline catalogs were not built");
        return Ok(None);
    }
    if external_index {
        let pipeline_cache = cfg.cache_subdir("pipelines")?;
        let stamp = archive_stamp(&archives)?;
        import_offline_compute_from_archives(&archives, &pipeline_cache, &stamp)?;
        return Ok(None);
    }

    let directory = cfg.cache_subdir("native-pso")?;
    let _containers = cfg.cache_subdir("native-pso/containers")?;
    let stamp = archive_stamp(&archives)?;
    let stamp_file = directory.join("source-stamp.txt");
    if cached_index_valid(&directory, &stamp) {
        let pipeline_cache = cfg.cache_subdir("pipelines")?;
        import_offline_compute_from_archives(&archives, &pipeline_cache, &stamp)?;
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
            inflate_rejected = stats.inflate_rejected,
            non_dxbc = stats.non_dxbc,
            "scanned shaders.rpf"
        );
        total.candidates += stats.candidates;
        total.rejected += stats.rejected;
        total.inflate_rejected += stats.inflate_rejected;
        total.non_dxbc += stats.non_dxbc;

        if let Some(library) = find_pipeline_library(mapped.bytes()) {
            if let Some(index) = parse_pipeline_library(&library) {
                total.pipeline_programs += index.programs;
                let mut linked = 0usize;
                for (code_hash, reference) in index.codes {
                    if entries.get(&reference.digest).is_some_and(|entry| entry.stage == reference.stage) {
                        insert_code_ref(
                            &mut code_map,
                            &mut ambiguous_codes,
                            code_hash,
                            reference.digest,
                            false,
                        )?;
                        linked += 1;
                    }
                }
                total.pipeline_code_hashes += linked;
                tracing::info!(
                    archive = %archive.display(),
                    programs = index.programs,
                    code_hashes = linked,
                    ambiguous = index.ambiguous.len(),
                    "indexed Mandy FSPX graphics pipeline-library programs"
                );
            } else {
                tracing::warn!(
                    archive = %archive.display(),
                    "found the appended pipeline-library stream but its header or graphics tables were malformed"
                );
            }
        } else {
            tracing::debug!(
                archive = %archive.display(),
                "no appended FSPX graphics pipeline library found in shaders.rpf"
            );
        }
    }

    let pipeline_cache = cfg.cache_subdir("pipelines")?;
    import_offline_compute_from_archives(&archives, &pipeline_cache, &stamp)?;

    if entries.is_empty() {
        tracing::warn!(
            candidates = total.candidates,
            rejected = total.rejected,
            inflate_rejected = total.inflate_rejected,
            non_dxbc = total.non_dxbc,
            container_parse_rejected = total.container_parse_rejected,
            parse_examples = ?total.container_parse_examples,
            native_program_parse_rejected = total.native_program_parse_rejected,
            native_program_parse_examples = ?total.native_program_parse_examples,
            invalid_hash = total.invalid_hash,
            missing_hash = total.missing_hash,
            missing_shader_part = total.missing_shader_part,
            unsupported_stage = total.unsupported_stage,
            hash_conflicts = total.hash_conflicts,
            "shaders.rpf yielded no indexed DXBC source containers; raw FSPX graphics code still requires a matching source-container index in this runtime path"
        );
        return Ok(None);
    }

    let index = write_catalogs(&directory, &entries, &code_map)?;
    write_atomic(&stamp_file, stamp.as_bytes())?;
    tracing::info!(
        containers = entries.len(),
        native_programs = total.native_programs,
        code_hashes = code_map.len(),
        fspx_gfx_programs = total.pipeline_programs,
        fspx_gfx_code_hashes = total.pipeline_code_hashes,
        missing_hash = total.missing_hash,
        missing_shader_part = total.missing_shader_part,
        unsupported_stage = total.unsupported_stage,
        native_program_parse_rejected = total.native_program_parse_rejected,
        hash_conflicts = total.hash_conflicts,
        ambiguous_hashes = ambiguous_hashes.len(),
        ambiguous_code_hashes = ambiguous_codes.len(),
        "native graphics shader catalog ready"
    );
    Ok(Some(index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_cache_write_replaces_an_existing_file_without_a_gap() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.txt");
        write_atomic(&path, b"old catalog").unwrap();
        write_atomic(&path, b"new catalog").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new catalog");
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            1,
            "temporary files must be cleaned up after replacement"
        );
    }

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
    fn printable_name_scan_matches_mandys_regex_suffix_window() {
        let mut bytes = vec![0];
        bytes.extend(std::iter::repeat_n(b'A', 200));
        bytes.push(0);
        let (start, name) = previous_printable_run(&bytes, bytes.len() - 1).unwrap();
        assert_eq!(name.len(), 200);
        assert_eq!(&bytes[start..start + 3], b"AAA");

        let mut longer = vec![0];
        longer.extend(std::iter::repeat_n(b'A', 201));
        longer.push(0);
        let (start, name) = previous_printable_run(&longer, longer.len() - 1).unwrap();
        assert_eq!(name.len(), 200);
        assert_eq!(&longer[start..start + 3], b"AAA");

        let mut too_short = vec![0];
        too_short.extend_from_slice(b"AB");
        too_short.push(0);
        assert!(previous_printable_run(&too_short, too_short.len() - 1).is_none());
    }

    #[test]
    fn dxil_stage_kind_is_read_from_the_program_version_word() {
        let mut dxil = [0u8; 16];
        dxil[8..12].copy_from_slice(b"DXIL");
        dxil[..4].copy_from_slice(&(13u32 << 16).to_le_bytes());
        assert_eq!(dxil_stage_name(&dxil), Some("ms"));
        dxil[..4].copy_from_slice(&(5u32 << 16).to_le_bytes());
        assert_eq!(dxil_stage_name(&dxil), Some("cs"));
    }

    fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn pipeline_library_fixture(digests: &[[u8; 16]]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let graphics = digests.len();
        let blobs = digests.len();
        let programs = digests.len();
        let stage_blob_size = 36usize;
        let program_size = 40usize;
        let graphics_table = PIPELINE_LIBRARY_HEADER;
        let compute_table = graphics_table + graphics * PIPELINE_GRAPHICS_RECORD;
        let blob_table = compute_table;
        let program_table = blob_table + blobs * 8;
        let blob_data = program_table + programs * 8;
        let code_data = blob_data + blobs * stage_blob_size;
        let total = code_data + programs * program_size;
        let mut library = vec![0u8; total];
        library[..4].copy_from_slice(PIPELINE_LIBRARY_MAGIC);
        put_u32(&mut library, 0x50, graphics as u32);
        put_u32(&mut library, 0x54, 0);
        put_u32(&mut library, 0x58, blobs as u32);
        put_u32(&mut library, 0x5c, programs as u32);
        put_u32(&mut library, 0x60, (blobs * stage_blob_size) as u32);
        put_u32(&mut library, 0x64, (programs * program_size) as u32);

        let mut code_payloads = Vec::new();
        for (index, digest) in digests.iter().enumerate() {
            let graphics_record = graphics_table + index * PIPELINE_GRAPHICS_RECORD;
            // Zero is a valid blob/program index. Mark every unused stage
            // pair explicitly absent so the fixture describes only its
            // intended pixel-shader reference.
            for slot in 0..7usize {
                let pair = graphics_record + 56 + slot * 8;
                put_u32(&mut library, pair, PIPELINE_NONE);
                put_u32(&mut library, pair + 4, PIPELINE_NONE);
            }
            let stage_pair = graphics_record + 56; // slot 0 = pixel
            put_u32(&mut library, stage_pair, index as u32);
            put_u32(&mut library, stage_pair + 4, index as u32);

            let blob_entry = blob_table + index * 8;
            put_u32(&mut library, blob_entry, (index * stage_blob_size) as u32);
            put_u32(&mut library, blob_entry + 4, stage_blob_size as u32);

            let program_entry = program_table + index * 8;
            put_u32(&mut library, program_entry, (index * program_size) as u32);
            put_u32(&mut library, program_entry + 4, program_size as u32);

            let blob_at = blob_data + index * stage_blob_size;
            library[blob_at] = 2; // graphics stage resource-layout blob
            put_u32(&mut library, blob_at + 12, 0x40);
            put_u32(&mut library, blob_at + 16, 0x43);
            library[blob_at + 20..blob_at + 36].copy_from_slice(digest);

            let mut code = vec![0u8; program_size];
            code[..4].copy_from_slice(b"FSPX");
            code[4..].fill(index as u8 + 1);
            let code_at = code_data + index * program_size;
            library[code_at..code_at + program_size].copy_from_slice(&code);
            code_payloads.push(code);
        }
        (library, code_payloads)
    }

    #[test]
    fn appended_fspx_graphics_library_resolves_stage_code_to_source_hash() {
        use zlib_rs::{DeflateConfig, ReturnCode, compress_bound, compress_slice};
        let digest = [0x5au8; 16];
        let (library, code) = pipeline_library_fixture(&[digest]);
        let mut compressed = vec![0u8; compress_bound(library.len())];
        let (compressed, result) = compress_slice(
            &mut compressed,
            &library,
            DeflateConfig::new(6),
        );
        assert_eq!(result, ReturnCode::Ok);

        let carved = find_pipeline_library(compressed).expect("appended zlib pipeline library");
        assert_eq!(carved, library);
        let index = parse_pipeline_library(&carved).expect("valid FSPX pipeline index");
        assert_eq!(index.programs, 1);
        assert!(index.ambiguous.is_empty());
        let hash = *blake3::hash(&code[0]).as_bytes();
        assert_eq!(
            index.codes.get(&hash),
            Some(&PipelineCodeRef { digest, stage: "ps" })
        );
    }

    #[test]
    fn fspx_pipeline_library_reassembles_independent_64k_zlib_blocks() {
        use zlib_rs::{DeflateConfig, ReturnCode, compress_bound, compress_slice};

        let digest = [0x6bu8; 16];
        let (mut library, _) = pipeline_library_fixture(&[digest]);
        let padded_code_bytes = 40 + PIPELINE_BLOCK_BYTES;
        put_u32(&mut library, 0x64, padded_code_bytes as u32);
        library.extend(std::iter::repeat_n(0xa5, PIPELINE_BLOCK_BYTES));

        let mut archive = Vec::new();
        for (index, block) in library.chunks(PIPELINE_BLOCK_BYTES).enumerate() {
            if index != 0 {
                archive.extend_from_slice(&[0xa5; 7]);
            }
            let mut buffer = vec![0u8; compress_bound(block.len())];
            let (compressed, status) =
                compress_slice(&mut buffer, block, DeflateConfig::new(6));
            assert_eq!(status, ReturnCode::Ok);
            archive.extend_from_slice(compressed);
        }

        let carved = find_pipeline_library(&archive).expect("two-block zlib pipeline library");
        assert_eq!(carved, library);
        let index = parse_pipeline_library(&carved).expect("valid multi-block FSPX library");
        assert_eq!(index.programs, 1);
    }

    #[test]
    fn appended_fspx_library_rejects_conflicting_stage_hashes_as_ambiguous() {
        let first = [0x11u8; 16];
        let second = [0x22u8; 16];
        let (library, code) = pipeline_library_fixture(&[first, second]);
        // Force both pipeline entries to refer to identical FSPX code.
        let layout = pipeline_layout(&library).unwrap();
        let (first_offset, first_size) = pipeline_table_entry(&library, layout.program_table, 0).unwrap();
        let (second_offset, second_size) = pipeline_table_entry(&library, layout.program_table, 1).unwrap();
        assert_eq!(first_size, second_size);
        let mut conflicting = library;
        let first_start = layout.code_data + first_offset;
        let second_start = layout.code_data + second_offset;
        let duplicate = conflicting[first_start..first_start + first_size].to_vec();
        conflicting[second_start..second_start + second_size].copy_from_slice(&duplicate);

        let index = parse_pipeline_library(&conflicting).expect("valid pipeline library");
        let hash = *blake3::hash(&code[0]).as_bytes();
        assert!(!index.codes.contains_key(&hash));
        assert!(index.ambiguous.contains(&hash));
    }
}

#[cfg(test)]
mod offline_compute_import_tests {
    use super::*;

    #[test]
    fn offline_import_stamp_tracks_archive_and_all_pipeline_sidecars() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path();
        fs::write(directory.join("known-shaders.bin"), b"shader cache").unwrap();
        fs::write(directory.join("known-pipelines.bin"), b"pipeline cache").unwrap();
        fs::write(directory.join("offline-compute-provenance.txt"), b"provenance").unwrap();

        write_offline_compute_import_stamp(directory, "archive-stamp-a").unwrap();
        assert!(offline_compute_import_stamp_valid(directory, "archive-stamp-a").unwrap());
        assert!(!offline_compute_import_stamp_valid(directory, "archive-stamp-b").unwrap());

        fs::write(directory.join("known-pipelines.bin"), b"pipeline cache changed").unwrap();
        assert!(!offline_compute_import_stamp_valid(directory, "archive-stamp-a").unwrap());

        write_offline_compute_import_stamp(directory, "archive-stamp-a").unwrap();
        fs::remove_file(directory.join("offline-compute-provenance.txt")).unwrap();
        assert!(!offline_compute_import_stamp_valid(directory, "archive-stamp-a").unwrap());
    }
}
