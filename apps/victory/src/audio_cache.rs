//! Offline XMA2 pre-decoding into the executable-relative persistent cache.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use walkdir::WalkDir;
use victory_core::Config;
use victory_formats::audio_cache;

const ADAT_MAGIC: &[u8; 4] = b"ADAT";
const ADAT_DATA_CHUNK: u8 = 0x55;
const ADAT_FORMAT_CHUNKS: [u8; 2] = [0x76, 0xFA];
const ADAT_XMA2_CODEC: u8 = 5;
const XMA_PACKET_BYTES: usize = victory_formats::xma::PACKET_BYTES;
const SCAN_WINDOW: usize = 32 << 20;
const LEGACY_MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// Locate an XMA2 RIFF/WAVE data chunk, including embedded uncompressed resources.
fn wave_xma(data: &[u8]) -> Option<(&[u8], usize, u32)> {
    let mut search = 0usize;
    while let Some(rel) = memchr::memmem::find(&data[search..], b"RIFF") {
        let riff = search + rel;
        if data.get(riff + 8..riff + 12) != Some(b"WAVE") {
            search = riff + 4;
            continue;
        }
        let riff_end = riff.checked_add(8)?.checked_add(u32_at(data, riff + 4)? as usize)?.min(data.len());
        let (mut channels, mut rate, mut xma2, mut payload) = (0usize, 0u32, false, None);
        let mut at = riff + 12;
        while at.checked_add(8).is_some_and(|v| v <= riff_end) {
            let id = &data[at..at + 4];
            let len = u32_at(data, at + 4)? as usize;
            let start = at + 8;
            let end = start.checked_add(len)?;
            if end > riff_end { break; }
            if id == b"fmt " && len >= 18 {
                xma2 = u16_at(data, start)? == 0x0166;
                channels = u16_at(data, start + 2)? as usize;
                rate = u32_at(data, start + 4)?;
            } else if id == b"data" {
                payload = Some(&data[start..end]);
            }
            at = end.checked_add(len & 1)?;
        }
        if xma2 && (1..=2).contains(&channels) && rate > 0
            && let Some(payload) = payload
        {
            return Some((payload, channels, rate));
        }
        search = riff + 4;
    }
    None
}

fn process_xma_payload(
    payload: &[u8],
    channels: usize,
    rate: u32,
    root: &Path,
    origin: &Path,
    verbose: bool,
) -> Result<bool> {
    if payload.is_empty() || !payload.len().is_multiple_of(XMA_PACKET_BYTES) {
        return Ok(false);
    }
    let hash = audio_cache::stream_hash(payload, channels, rate);
    let output = audio_cache::wav_path(root, &hash);
    if output.is_file() {
        return Ok(true);
    }
    let pcm = audio_cache::decode_xma_stream(payload, channels, rate)
        .with_context(|| format!("decoding XMA2 in {}", origin.display()))?;
    audio_cache::save_wav(root, &hash, channels, rate, &pcm)?;
    if verbose {
        println!(
            "{} -> {} ({} ch, {} Hz, {} frames)",
            origin.display(), output.display(), channels, rate, pcm.len() / channels
        );
    }
    Ok(true)
}

fn process_stream(data: &[u8], root: &Path, origin: &Path, verbose: bool) -> Result<bool> {
    let Some((payload, channels, rate)) = wave_xma(data) else { return Ok(false) };
    process_xma_payload(payload, channels, rate, root, origin, verbose)
}

#[derive(Debug)]
struct AdatChunk {
    kind: u8,
    offset: u32,
    size: u32,
}

#[derive(Debug)]
struct AdatBank {
    size: u64,
    streams: Vec<Vec<AdatChunk>>,
}

/// Parse the ADAT header/table without reading the audio payloads.
/// Chunk offsets and sizes are relative to the beginning of the bank.
fn parse_adat_header(header: &[u8]) -> Option<AdatBank> {
    if header.get(..4)? != ADAT_MAGIC {
        return None;
    }
    let flags = u32_at(header, 4)?;
    let stream_count = usize::try_from(u32_at(header, 8)?).ok()?;
    let header_len = usize::try_from(u32_at(header, 12)?).ok()?;
    if flags >> 24 != 0xFF
        || flags & 0xFFFF != 1
        || stream_count == 0
        || stream_count > 20_000
        || !(16..=(4 << 20)).contains(&header_len)
        || header.len() < header_len
    {
        return None;
    }

    let mut at = 16usize;
    if flags & 0x0040_0000 != 0 {
        at = at.checked_add(4)?;
    }
    let first_chunks = if flags & 0x0001_0000 != 0 {
        let bytes = stream_count.checked_mul(2)?;
        let end = at.checked_add(bytes)?;
        let table = header.get(at..end)?;
        at = end;
        Some(table.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize).collect::<Vec<_>>())
    } else {
        None
    };
    if flags & 0x0020_0000 != 0 {
        at = at.checked_add(stream_count.checked_add(1)?.checked_mul(4)?)?;
    }

    let entries_end = at.checked_add(stream_count.checked_mul(4)?)?;
    if entries_end > header_len {
        return None;
    }
    let mut entries = Vec::with_capacity(stream_count);
    let mut total_chunks = 0usize;
    for i in 0..stream_count {
        let entry = u32_at(header, at + 4 * i)?;
        let count = (entry >> 29) as usize;
        total_chunks = total_chunks.checked_add(count)?;
        entries.push(count);
    }
    at = entries_end;
    let records_size = total_chunks.checked_mul(8)?;
    if at.checked_add(records_size)? != header_len {
        return None;
    }
    if let Some(first) = first_chunks {
        let mut expected = 0usize;
        for (i, &count) in entries.iter().enumerate() {
            if first[i] != expected {
                return None;
            }
            expected = expected.checked_add(count)?;
        }
    }

    let mut streams = Vec::with_capacity(stream_count);
    let mut bank_size = header_len as u64;
    for count in entries {
        let mut chunks = Vec::with_capacity(count);
        for _ in 0..count {
            let record = u64_at(header, at)?;
            at += 8;
            let kind = (record >> 56) as u8;
            let size = ((record >> 28) & 0x0FFF_FFFF) as u32;
            let offset = (record & 0x0FFF_FFFF) as u32;
            let end = u64::from(offset).checked_add(u64::from(size))?;
            if size > 0 && u64::from(offset) < header_len as u64 {
                return None;
            }
            bank_size = bank_size.max(end);
            chunks.push(AdatChunk { kind, offset, size });
        }
        streams.push(chunks);
    }
    Some(AdatBank { size: bank_size, streams })
}

fn read_chunk(file: &mut File, bank_offset: u64, chunk: &AdatChunk) -> Result<Vec<u8>> {
    let size = usize::try_from(chunk.size).context("ADAT chunk does not fit address space")?;
    let absolute = bank_offset.checked_add(u64::from(chunk.offset)).context("ADAT chunk offset overflow")?;
    let mut bytes = vec![0u8; size];
    file.seek(SeekFrom::Start(absolute))?;
    file.read_exact(&mut bytes).with_context(|| format!("reading ADAT chunk at {absolute:#x}"))?;
    Ok(bytes)
}

#[derive(Default)]
struct AdatStats {
    banks: usize,
    xma2_streams: usize,
    cached: usize,
    unsupported_xma_layouts: usize,
    errors: usize,
}

/// Scan an archive incrementally for ADAT banks. This deliberately does not
/// impose a whole-file size limit: audio.rpf is a large archive, not a single
/// RIFF file, and its ADAT banks are independently bounded by their headers.
fn scan_adat_file(path: &Path, cache: &Path, verbose: bool) -> Result<AdatStats> {
    let mut scan_file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut read_file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let file_len = scan_file.metadata()?.len();
    let mut stats = AdatStats::default();
    let mut scan_at = 0u64;
    let mut window = vec![0u8; SCAN_WINDOW];

    while scan_at.checked_add(4).is_some_and(|at| at <= file_len) {
        scan_file.seek(SeekFrom::Start(scan_at))?;
        let want = usize::try_from((file_len - scan_at).min(SCAN_WINDOW as u64)).unwrap_or(SCAN_WINDOW);
        window.resize(want, 0);
        scan_file.read_exact(&mut window[..want])?;
        let Some(rel) = memchr::memmem::find(&window[..want], ADAT_MAGIC) else {
            if want <= 3 { break; }
            scan_at += (want - 3) as u64;
            continue;
        };
        let bank_at = scan_at + rel as u64;
        let mut fixed = [0u8; 16];
        read_file.seek(SeekFrom::Start(bank_at))?;
        if read_file.read_exact(&mut fixed).is_err() {
            scan_at = bank_at + 4;
            continue;
        }
        let header_len = u32_at(&fixed, 12).unwrap_or(0) as usize;
        if !(16..=(4 << 20)).contains(&header_len) {
            scan_at = bank_at + 4;
            continue;
        }
        let mut header = vec![0u8; header_len];
        read_file.seek(SeekFrom::Start(bank_at))?;
        if read_file.read_exact(&mut header).is_err() {
            scan_at = bank_at + 4;
            continue;
        }
        let Some(bank) = parse_adat_header(&header) else {
            scan_at = bank_at + 4;
            continue;
        };
        let bank_end = bank_at.checked_add(bank.size).context("ADAT bank end overflow")?;
        if bank_end > file_len {
            stats.errors += 1;
            if verbose {
                eprintln!("{} @ {bank_at:#x}: ADAT bank extends beyond archive", path.display());
            }
            scan_at = bank_at + 4;
            continue;
        }
        stats.banks += 1;

        for (stream_index, chunks) in bank.streams.iter().enumerate() {
            let format = chunks.iter().find(|c| ADAT_FORMAT_CHUNKS.contains(&c.kind) && c.size >= 0x1E);
            let data = chunks.iter().find(|c| c.kind == ADAT_DATA_CHUNK && c.size > 0);
            let (Some(format), Some(data)) = (format, data) else { continue };
            let format_bytes = match read_chunk(&mut read_file, bank_at, format) {
                Ok(bytes) => bytes,
                Err(error) => {
                    stats.errors += 1;
                    if verbose { eprintln!("{} @ {bank_at:#x} stream {stream_index}: {error:#}", path.display()); }
                    continue;
                }
            };
            if format_bytes.get(0x1C).copied() != Some(ADAT_XMA2_CODEC) {
                continue;
            }
            stats.xma2_streams += 1;
            let channels = format_bytes[0x1D] as usize;
            let rate = u16_at(&format_bytes, 8).unwrap_or(0) as u32;
            if !(1..=2).contains(&channels) || rate == 0 || !(data.size as usize).is_multiple_of(XMA_PACKET_BYTES) {
                stats.unsupported_xma_layouts += 1;
                continue;
            }
            let payload = match read_chunk(&mut read_file, bank_at, data) {
                Ok(bytes) => bytes,
                Err(error) => {
                    stats.errors += 1;
                    if verbose { eprintln!("{} @ {bank_at:#x} stream {stream_index}: {error:#}", path.display()); }
                    continue;
                }
            };
            match process_xma_payload(&payload, channels, rate, cache, path, verbose)
                .with_context(|| format!("ADAT bank {bank_at:#x}, stream {stream_index}"))
            {
                Ok(true) => stats.cached += 1,
                Ok(false) => stats.unsupported_xma_layouts += 1,
                Err(error) => {
                    stats.errors += 1;
                    eprintln!("{error:#}");
                }
            }
        }
        // ADAT banks are contiguous extents; skip their contents so embedded
        // "ADAT" byte sequences in compressed audio are not mistaken for banks.
        scan_at = bank_end;
    }
    Ok(stats)
}

pub(crate) fn run(paths: Vec<PathBuf>) -> Result<()> {
    let cfg = Config::load()?;
    let roots = if paths.is_empty() { vec![cfg.require_game_dir()?.to_path_buf()] } else { paths };
    let cache = cfg.audio_cache_dir()?;
    let mut scanned = 0usize;
    let mut cached = 0usize;
    let mut errors = 0usize;
    let mut adat_banks = 0usize;
    let mut xma2_streams = 0usize;
    let mut unsupported_xma_layouts = 0usize;
    let mut oversized_legacy_files = 0usize;

    for root in roots {
        for entry in WalkDir::new(&root).follow_links(false) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    errors += 1;
                    eprintln!("audio scan walk error: {error}");
                    continue;
                }
            };
            if !entry.file_type().is_file() { continue; }
            let path = entry.path();
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    errors += 1;
                    eprintln!("{}: {error}", path.display());
                    continue;
                }
            };
            scanned += 1;

            let is_audio_archive = path.extension().is_some_and(|extension| {
                extension.eq_ignore_ascii_case("rpf") || extension.eq_ignore_ascii_case("awc")
            });
            if is_audio_archive {
                match scan_adat_file(path, &cache, true) {
                    Ok(stats) => {
                        adat_banks += stats.banks;
                        xma2_streams += stats.xma2_streams;
                        cached += stats.cached;
                        unsupported_xma_layouts += stats.unsupported_xma_layouts;
                        errors += stats.errors;
                    }
                    Err(error) => {
                        errors += 1;
                        eprintln!("{}: ADAT scan failed: {error:#}", path.display());
                    }
                }
            }

            // Keep support for standalone/embedded RIFF XMA2 resources and
            // the existing RPF9 zlib-carving path. ADAT archives are already
            // handled by the streaming scanner above and need not be loaded whole.
            if metadata.len() > LEGACY_MAX_FILE_BYTES {
                oversized_legacy_files += 1;
                continue;
            }
            let mut file = match File::open(path) {
                Ok(file) => file,
                Err(error) => {
                    errors += 1;
                    eprintln!("{}: {error}", path.display());
                    continue;
                }
            };
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            if let Err(error) = file.read_to_end(&mut bytes) {
                errors += 1;
                eprintln!("{}: reading failed: {error}", path.display());
                continue;
            }
            match process_stream(&bytes, &cache, path, true) {
                Ok(true) => cached += 1,
                Ok(false) => {
                    if bytes.starts_with(victory_game::rpf9::MAGIC) {
                        let mut cursor = std::io::Cursor::new(&bytes);
                        let mut found = 0usize;
                        if let Err(error) = victory_game::rpf9::streams(&mut cursor, 256 << 20, |offset, stream| {
                            match process_stream(stream, &cache, path, true) {
                                Ok(true) => {
                                    found += 1;
                                    println!("{} @ {offset:#x}: cached embedded XMA2", path.display());
                                }
                                Ok(false) => {}
                                Err(error) => {
                                    errors += 1;
                                    eprintln!("{} @ {offset:#x}: {error:#}", path.display());
                                }
                            }
                        }) {
                            errors += 1;
                            eprintln!("{}: {error}", path.display());
                        }
                        cached += found;
                    }
                }
                Err(error) => {
                    errors += 1;
                    eprintln!("{error:#}");
                }
            }
        }
    }
    println!(
        "audio scan: {scanned} files, {adat_banks} ADAT banks, {xma2_streams} ADAT XMA2 streams, {cached} cached, {unsupported_xma_layouts} unsupported XMA2 layouts, {errors} errors"
    );
    if oversized_legacy_files > 0 {
        println!(
            "legacy whole-file scan skipped {oversized_legacy_files} files over {} MiB; ADAT scanning was still performed incrementally",
            LEGACY_MAX_FILE_BYTES / (1024 * 1024)
        );
    }
    println!("cache: {}", cache.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn parses_single_stream_adat_xma2_bank_header() {
        // One stream, two chunks: a 32-byte XMA2 format and one 2048-byte packet.
        let header_len = 16 + 4 + 2 * 8;
        let data_offset = header_len + 32;
        let mut header = vec![0u8; header_len];
        header[..4].copy_from_slice(ADAT_MAGIC);
        put_u32(&mut header, 4, 0xFF00_0001);
        put_u32(&mut header, 8, 1);
        put_u32(&mut header, 12, header_len as u32);
        put_u32(&mut header, 16, (2 << 29) | 0x1234);
        let format_record = ((0x76u64) << 56) | ((32u64) << 28) | header_len as u64;
        let data_record = ((ADAT_DATA_CHUNK as u64) << 56)
            | ((XMA_PACKET_BYTES as u64) << 28)
            | data_offset as u64;
        header[20..28].copy_from_slice(&format_record.to_le_bytes());
        header[28..36].copy_from_slice(&data_record.to_le_bytes());

        let bank = parse_adat_header(&header).expect("valid ADAT header");
        assert_eq!(bank.size, (data_offset + XMA_PACKET_BYTES) as u64);
        assert_eq!(bank.streams.len(), 1);
        assert_eq!(bank.streams[0].len(), 2);
        assert_eq!(bank.streams[0][0].kind, 0x76);
        assert_eq!(bank.streams[0][1].kind, ADAT_DATA_CHUNK);
    }

    #[test]
    fn rejects_adat_chunk_overlapping_header() {
        let header_len = 16 + 4 + 8;
        let mut header = vec![0u8; header_len];
        header[..4].copy_from_slice(ADAT_MAGIC);
        put_u32(&mut header, 4, 0xFF00_0001);
        put_u32(&mut header, 8, 1);
        put_u32(&mut header, 12, header_len as u32);
        put_u32(&mut header, 16, (1 << 29) | 1);
        let record = ((0x76u64) << 56) | ((32u64) << 28) | 0x10;
        header[20..28].copy_from_slice(&record.to_le_bytes());
        assert!(parse_adat_header(&header).is_none());
    }
}
