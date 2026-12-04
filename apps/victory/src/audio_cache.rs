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
    process_xma_payload_inner(payload, channels, rate, root, origin, verbose, None)
}

fn process_adat_xma_payload(
    payload: &[u8],
    channels: usize,
    rate: u32,
    root: &Path,
    origin: &Path,
    verbose: bool,
    provenance: &audio_cache::AudioProvenance,
) -> Result<bool> {
    process_xma_payload_inner(payload, channels, rate, root, origin, verbose, Some(provenance))
}

fn process_xma_payload_inner(
    payload: &[u8],
    channels: usize,
    rate: u32,
    root: &Path,
    origin: &Path,
    verbose: bool,
    provenance: Option<&audio_cache::AudioProvenance>,
) -> Result<bool> {
    if payload.is_empty() || !payload.len().is_multiple_of(XMA_PACKET_BYTES) {
        return Ok(false);
    }
    let hash = audio_cache::stream_hash(payload, channels, rate);
    let output = audio_cache::wav_path(root, &hash);
    if output.is_file() {
        if let Some(source) = provenance {
            audio_cache::record_provenance(root, &hash, &output, channels, rate, source)?;
        }
        return Ok(true);
    }
    let pcm = audio_cache::decode_xma_stream(payload, channels, rate)
        .with_context(|| format!("decoding XMA2 in {}", origin.display()))?;
    if let Some(source) = provenance {
        audio_cache::save_wav_with_provenance(root, &hash, channels, rate, &pcm, source)?;
    } else {
        audio_cache::save_wav(root, &hash, channels, rate, &pcm)?;
    }
    if verbose {
        if let Some(source) = provenance {
            println!(
                "{} @ {:#x} flags={:#010x} stream[{}]={:#x} hash={} -> {} ({} ch, {} Hz, {} frames)",
                source.archive_path, source.archive_offset, source.bank_flags, source.stream_index,
                source.stream_hash, hash, output.display(), channels, rate, pcm.len() / channels
            );
        } else {
            println!(
                "{} -> {} ({} ch, {} Hz, {} frames)",
                origin.display(), output.display(), channels, rate, pcm.len() / channels
            );
        }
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
struct AdatStream {
    id: u32,
    chunks: Vec<AdatChunk>,
}

fn xma2_chunks(chunks: &[AdatChunk]) -> Option<(&AdatChunk, &AdatChunk)> {
    let format = chunks.iter().find(|chunk| ADAT_FORMAT_CHUNKS.contains(&chunk.kind) && chunk.size >= 0x1E)?;
    let data = chunks.iter().find(|chunk| chunk.kind == ADAT_DATA_CHUNK && chunk.size > 0)?;
    Some((format, data))
}

fn parse_xma2_format(format: &[u8], data: &AdatChunk) -> Option<(usize, u32)> {
    if format.get(0x1C).copied()? != ADAT_XMA2_CODEC
        || !(data.size as usize).is_multiple_of(XMA_PACKET_BYTES)
    {
        return None;
    }
    let channels = format[0x1D] as usize;
    let rate = u16_at(format, 8)? as u32;
    ((1..=2).contains(&channels) && rate > 0).then_some((channels, rate))
}

#[derive(Debug)]
struct AdatBank {
    size: u64,
    flags: u32,
    streams: Vec<AdatStream>,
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

    // Retail audio archives contain valid empty AWC banks. Their optional
    // tables are the entire header: no stream IDs or chunk records follow.
    if stream_count == 0 {
        return (at == header_len).then_some(AdatBank {
            size: header_len as u64, flags, streams: Vec::new(),
        });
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
        entries.push((entry & 0x1FFF_FFFF, count));
    }
    at = entries_end;
    let records_size = total_chunks.checked_mul(8)?;
    if at.checked_add(records_size)? != header_len {
        return None;
    }
    if let Some(first) = first_chunks {
        let mut expected = 0usize;
        for (i, &(_, count)) in entries.iter().enumerate() {
            if first[i] != expected {
                return None;
            }
            expected = expected.checked_add(count)?;
        }
    }

    let mut streams = Vec::with_capacity(stream_count);
    let mut bank_size = header_len as u64;
    for (id, count) in entries {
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
        streams.push(AdatStream { id, chunks });
    }
    Some(AdatBank { size: bank_size, flags, streams })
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
            let flags = u32_at(&fixed, 4).unwrap_or(0);
            if flags >> 24 == 0xFF && flags & 0xFFFF == 1 {
                eprintln!(
                    "{} @ {bank_at:#x}: rejected AWC header flags={flags:#010x}, streams={}, header_len={header_len:#x}",
                    path.display(), u32_at(&fixed, 8).unwrap_or(0)
                );
            }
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

        for (stream_index, stream) in bank.streams.iter().enumerate() {
            let chunks = &stream.chunks;
            eprint!("\rAudio cache: scanning archive | {} ADAT banks | {} streams cached | {} failed", stats.banks, stats.cached, stats.errors);
            let Some((format, data)) = xma2_chunks(chunks) else { continue };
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
            let Some((channels, rate)) = parse_xma2_format(&format_bytes, data) else {
                stats.unsupported_xma_layouts += 1;
                eprintln!(
                    "{} @ {bank_at:#x} stream {stream_index} id={:#x}: rejected codec-5 layout (flags={:#010x}, format={:#x}+{:#x}, data={:#x}+{:#x}, codec={}, channels={}, rate={})",
                    path.display(), stream.id, bank.flags, format.offset, format.size, data.offset, data.size,
                    format_bytes[0x1C], format_bytes[0x1D], u16_at(&format_bytes, 8).unwrap_or(0)
                );
                continue;
            };
            let payload = match read_chunk(&mut read_file, bank_at, data) {
                Ok(bytes) => bytes,
                Err(error) => {
                    stats.errors += 1;
                    if verbose { eprintln!("{} @ {bank_at:#x} stream {stream_index}: {error:#}", path.display()); }
                    continue;
                }
            };
            let provenance = audio_cache::AudioProvenance {
                archive_path: path.to_string_lossy().into_owned(),
                archive_offset: bank_at,
                bank_flags: bank.flags,
                stream_index,
                stream_hash: stream.id,
                codec: ADAT_XMA2_CODEC,
            };
            match process_adat_xma_payload(&payload, channels, rate, cache, path, verbose, &provenance)
                .with_context(|| format!("ADAT bank {bank_at:#x}, stream {stream_index} (id={:#x})", stream.id))
            {
                Ok(true) => stats.cached += 1,
                Ok(false) => stats.unsupported_xma_layouts += 1,
                Err(_) => {
                    stats.errors += 1;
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
                Err(_) => {
                    errors += 1;
                    continue;
                }
            };
            if !entry.file_type().is_file() { continue; }
            let path = entry.path();
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(_) => {
                    errors += 1;
                    continue;
                }
            };
            scanned += 1;
            eprint!("\rAudio cache: scanned {scanned} files | {cached} cached | {errors} failed");

            let is_audio_archive = path.extension().is_some_and(|extension| {
                extension.eq_ignore_ascii_case("rpf") || extension.eq_ignore_ascii_case("awc")
            });
            if is_audio_archive {
                match scan_adat_file(path, &cache, false) {
                    Ok(stats) => {
                        adat_banks += stats.banks;
                        xma2_streams += stats.xma2_streams;
                        cached += stats.cached;
                        unsupported_xma_layouts += stats.unsupported_xma_layouts;
                        errors += stats.errors;
                    }
                    Err(_) => {
                        errors += 1;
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
                Err(_) => {
                    errors += 1;
                    continue;
                }
            };
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            if file.read_to_end(&mut bytes).is_err() {
                errors += 1;
                continue;
            }
            match process_stream(&bytes, &cache, path, false) {
                Ok(true) => cached += 1,
                Ok(false) => {
                    if bytes.starts_with(victory_game::rpf9::MAGIC) {
                        let mut cursor = std::io::Cursor::new(&bytes);
                        let mut found = 0usize;
                        if victory_game::rpf9::streams(&mut cursor, 256 << 20, |_offset, stream| {
                            match process_stream(stream, &cache, path, false) {
                                Ok(true) => {
                                    found += 1;
                                }
                                Ok(false) => {}
                                Err(_) => {
                                    errors += 1;
                                }
                            }
                        }).is_err() {
                            errors += 1;
                        }
                        cached += found;
                    }
                }
                Err(_) => {
                    errors += 1;
                }
            }
        }
    }
    eprintln!();
    println!(
        "audio scan: {scanned} files, {adat_banks} ADAT banks, {xma2_streams} ADAT XMA2 streams, {cached} cached, {unsupported_xma_layouts} unsupported XMA2 layouts, {errors} failures"
    );
    if oversized_legacy_files > 0 {
        println!(
            "legacy whole-file scan skipped {oversized_legacy_files} files over {} MiB; ADAT scanning was still performed incrementally",
            LEGACY_MAX_FILE_BYTES / (1024 * 1024)
        );
    }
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
        assert_eq!(bank.streams[0].id, 0x1234);
        assert_eq!(bank.streams[0].chunks.len(), 2);
        assert_eq!(bank.streams[0].chunks[0].kind, 0x76);
        assert_eq!(bank.streams[0].chunks[1].kind, ADAT_DATA_CHUNK);
    }

    #[test]
    fn accepts_retail_zero_stream_adat_bank() {
        // Two retail banks use flags 0xff210001 and a 20-byte header.
        let mut header = vec![0u8; 20];
        header[..4].copy_from_slice(ADAT_MAGIC);
        put_u32(&mut header, 4, 0xFF21_0001);
        put_u32(&mut header, 8, 0);
        put_u32(&mut header, 12, 20);
        let bank = parse_adat_header(&header).expect("valid empty bank");
        assert_eq!(bank.flags, 0xFF21_0001);
        assert_eq!(bank.size, 20);
        assert!(bank.streams.is_empty());
        put_u32(&mut header, 12, 21);
        assert!(parse_adat_header(&header).is_none(), "incomplete optional table");
    }

    #[test]
    fn parses_all_known_optional_tables_and_companion_chunk_tags() {
        // All three flag-selected tables precede two stream records. The
        // 0x5a/0xd9/0xa3/0x36 companion tags are ordinary chunk records.
        let count = 2usize;
        let stream_table = 16 + 4 + count * 2 + (count + 1) * 4;
        let header_len = stream_table + count * 4 + 6 * 8;
        let mut header = vec![0u8; header_len];
        header[..4].copy_from_slice(ADAT_MAGIC);
        put_u32(&mut header, 4, 0xFF61_0001);
        put_u32(&mut header, 8, count as u32);
        put_u32(&mut header, 12, header_len as u32);
        header[20..22].copy_from_slice(&0u16.to_le_bytes());
        header[22..24].copy_from_slice(&3u16.to_le_bytes());
        for (i, value) in [0u32, 3, 6].into_iter().enumerate() {
            put_u32(&mut header, 24 + i * 4, value);
        }
        put_u32(&mut header, stream_table, (3 << 29) | 0x123);
        put_u32(&mut header, stream_table + 4, (3 << 29) | 0x456);
        let mut at = stream_table + count * 4;
        for (i, kind) in [0x76u8, 0x55, 0x5a, 0xd9, 0xa3, 0x36].into_iter().enumerate() {
            let record = ((kind as u64) << 56) | ((32u64) << 28) | ((header_len + 64 * i) as u64);
            header[at..at + 8].copy_from_slice(&record.to_le_bytes());
            at += 8;
        }
        let bank = parse_adat_header(&header).expect("multi-flag AWC bank");
        assert_eq!(bank.streams.len(), 2);
        assert_eq!(bank.streams[0].id, 0x123);
        assert_eq!(bank.streams[1].id, 0x456);
        assert_eq!(bank.streams[0].chunks.len(), 3);
        assert_eq!(bank.streams[1].chunks.len(), 3);
        assert_eq!(bank.streams[1].chunks[2].kind, 0x36);
    }

    #[test]
    fn selects_codec_five_format_and_data_chunks_without_confusing_companions() {
        let chunks = [
            AdatChunk { kind: 0x5a, offset: 0x100, size: 20 },
            AdatChunk { kind: 0x76, offset: 0x200, size: 32 },
            AdatChunk { kind: 0xd9, offset: 0x300, size: 8 },
            AdatChunk { kind: 0x55, offset: 0x400, size: (2 * XMA_PACKET_BYTES) as u32 },
            AdatChunk { kind: 0xa3, offset: 0x500, size: 16 },
        ];
        let (format, data) = xma2_chunks(&chunks).unwrap();
        assert_eq!(format.kind, 0x76);
        assert_eq!(data.kind, ADAT_DATA_CHUNK);
        assert!(data.size as usize % XMA_PACKET_BYTES == 0);
        let mut format_bytes = vec![0u8; 32];
        format_bytes[0x1C] = ADAT_XMA2_CODEC;
        format_bytes[0x1D] = 2;
        format_bytes[8..10].copy_from_slice(&48_000u16.to_le_bytes());
        assert_eq!(parse_xma2_format(&format_bytes, data), Some((2, 48_000)));
        format_bytes[0x1C] = 0x0B;
        assert_eq!(parse_xma2_format(&format_bytes, data), None);
        format_bytes[0x1C] = ADAT_XMA2_CODEC;
        let unaligned = AdatChunk { kind: ADAT_DATA_CHUNK, offset: 0, size: 2047 };
        assert_eq!(parse_xma2_format(&format_bytes, &unaligned), None);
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
