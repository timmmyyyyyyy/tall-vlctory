//! Offline XMA2 pre-decoding into the executable-relative persistent cache.
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use anyhow::{Context, Result};
use walkdir::WalkDir;
use victory_core::Config;
use victory_formats::audio_cache;

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Locate an XMA2 RIFF/WAVE data chunk, including embedded uncompressed resources.
fn wave_xma(data: &[u8]) -> Option<(&[u8], usize, u32)> {
    let mut search = 0usize;
    while let Some(rel) = memchr::memmem::find(&data[search..], b"RIFF") {
        let riff = search + rel;
        if data.get(riff + 8..riff + 12) != Some(b"WAVE") { search = riff + 4; continue; }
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
            } else if id == b"data" { payload = Some(&data[start..end]); }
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

fn process_stream(data: &[u8], root: &Path, origin: &Path, verbose: bool) -> Result<bool> {
    let Some((payload, channels, rate)) = wave_xma(data) else { return Ok(false) };
    if payload.is_empty() || !payload.len().is_multiple_of(victory_formats::xma::PACKET_BYTES) {
        return Ok(false);
    }
    let hash = audio_cache::stream_hash(payload, channels, rate);
    let output = audio_cache::wav_path(root, &hash);
    if output.is_file() {
        if let Ok(reader) = audio_cache::WavReader::open(&output)
            && reader.channels() == channels && reader.sample_rate() == rate
        {
            return Ok(true);
        }
        // Do not let a truncated/corrupt cache file suppress a fresh decode.
        std::fs::remove_file(&output)
            .with_context(|| format!("removing invalid cached audio {}", output.display()))?;
    }
    let pcm = audio_cache::decode_xma_stream(payload, channels, rate)
        .with_context(|| format!("decoding XMA2 in {}", origin.display()))?;
    audio_cache::save_wav(root, &hash, channels, rate, &pcm)?;
    if verbose {
        println!("{} -> {} ({} ch, {} Hz, {} frames)", origin.display(), output.display(),
            channels, rate, pcm.len() / channels);
    }
    Ok(true)
}

pub(crate) fn run(paths: Vec<PathBuf>) -> Result<()> {
    let cfg = Config::load()?;
    let roots = if paths.is_empty() { vec![cfg.require_game_dir()?.to_path_buf()] } else { paths };
    let cache = cfg.audio_cache_dir()?;
    let mut scanned = 0usize;
    let mut decoded = 0usize;
    let mut errors = 0usize;
    for root in roots {
        for entry in WalkDir::new(&root).follow_links(false).into_iter().filter_map(|entry| entry.ok()) {
            if !entry.file_type().is_file() { continue; }
            let path = entry.path();
            let mut file = match File::open(path) { Ok(f) => f, Err(_) => continue };
            let len = match file.metadata() { Ok(m) => m.len(), Err(_) => continue };
            if len > 512 * 1024 * 1024 { continue; }
            let mut bytes = Vec::with_capacity(len as usize);
            if file.read_to_end(&mut bytes).is_err() { continue; }
            scanned += 1;
            match process_stream(&bytes, &cache, path, true) {
                Ok(true) => decoded += 1,
                Ok(false) => {
                    if bytes.starts_with(victory_game::rpf9::MAGIC) {
                        let mut cursor = std::io::Cursor::new(&bytes);
                        let mut found = 0usize;
                        if let Err(error) = victory_game::rpf9::streams(&mut cursor, 256 << 20, |offset, stream| {
                            if process_stream(stream, &cache, path, true).unwrap_or(false) {
                                found += 1;
                                println!("{} @ {offset:#x}: cached embedded XMA2", path.display());
                            }
                        }) { errors += 1; eprintln!("{}: {error}", path.display()); }
                        decoded += found;
                    }
                }
                Err(error) => { errors += 1; eprintln!("{error:#}"); }
            }
        }
    }
    println!("audio scan: {scanned} files, {decoded} XMA2 streams cached, {errors} errors");
    println!("cache: {}", cache.display());
    Ok(())
}
