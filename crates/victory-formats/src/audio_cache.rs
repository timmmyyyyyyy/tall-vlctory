//! Persistent, content-addressed PCM cache shared by the offline tool and runtime.
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use anyhow::{Context, Result};
use crate::xma;

/// Source location and identity for an XMA stream extracted from an AWC bank.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioProvenance {
    pub archive_path: String,
    pub archive_offset: u64,
    pub bank_flags: u32,
    pub stream_index: usize,
    pub stream_hash: u32,
    pub codec: u8,
}

/// A parsed manifest row. Both the original five-column format and the
/// provenance-aware ten-column format are accepted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManifestEntry {
    pub archive_path: Option<String>,
    pub archive_offset: Option<u64>,
    pub bank_flags: Option<u32>,
    pub stream_index: Option<usize>,
    pub stream_hash: Option<u32>,
    pub codec: Option<u8>,
    pub channels: usize,
    pub sample_rate: u32,
    pub compressed_hash: String,
    pub wav_filename: String,
}

/// Parse one manifest row, retaining compatibility with the original
/// hash/filename/channels/rate/frames TSV layout.
pub fn parse_manifest_row(line: &str) -> Option<ManifestEntry> {
    let fields: Vec<&str> = line.split('\t').collect();
    match fields.as_slice() {
        [hash, filename, channels, rate, _frames] => Some(ManifestEntry {
            archive_path: None, archive_offset: None, bank_flags: None,
            stream_index: None, stream_hash: None, codec: None,
            channels: channels.parse().ok()?, sample_rate: rate.parse().ok()?,
            compressed_hash: (*hash).to_owned(), wav_filename: (*filename).to_owned(),
        }),
        [archive, offset, flags, index, stream, codec, channels, rate, hash, filename] => Some(ManifestEntry {
            archive_path: (!archive.is_empty()).then(|| (*archive).to_owned()),
            archive_offset: if offset.is_empty() { None } else { u64::from_str_radix(offset.trim_start_matches("0x"), 16).ok() },
            bank_flags: if flags.is_empty() { None } else { u32::from_str_radix(flags.trim_start_matches("0x"), 16).ok() },
            stream_index: if index.is_empty() { None } else { index.parse().ok() },
            stream_hash: if stream.is_empty() { None } else { u32::from_str_radix(stream.trim_start_matches("0x"), 16).ok() },
            codec: if codec.is_empty() { None } else { codec.parse().ok() },
            channels: channels.parse().ok()?, sample_rate: rate.parse().ok()?,
            compressed_hash: (*hash).to_owned(), wav_filename: (*filename).to_owned(),
        }),
        _ => None,
    }
}

/// Stable cache key for one compressed XMA stream and its playback format.
pub fn stream_hash(data: &[u8], channels: usize, sample_rate: u32) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"VICTORY-XMA2-PCM-V1\0");
    hasher.update(&(channels as u32).to_le_bytes());
    hasher.update(&sample_rate.to_le_bytes());
    hasher.update(&(data.len() as u64).to_le_bytes());
    hasher.update(data);
    hasher.finalize().to_hex().to_string()
}
pub fn wav_path(root: &Path, hash: &str) -> PathBuf { root.join(format!("{hash}.wav")) }

/// Decode every frame in a packet-aligned XMA stream and append its overlap tail.
pub fn decode_xma_stream(data: &[u8], channels: usize, sample_rate: u32) -> Result<Vec<i16>> {
    anyhow::ensure!(!data.is_empty() && data.len().is_multiple_of(xma::PACKET_BYTES),
        "XMA stream must contain whole 2048-byte packets");
    let first = xma::packet(data, 0).context("missing XMA packet header")?;
    let mut at = 32usize.checked_add(first.first_frame_bit as usize).context("XMA offset overflow")?;
    let mut decoder = xma::Decoder::new(channels, sample_rate);
    let mut pcm = Vec::new();
    let mut frames = 0usize;
    while at < data.len().saturating_mul(8) {
        let Some(frame) = xma::read_frame(data, at) else { break };
        decoder.decode(&frame.data, frame.bits, &mut pcm)
            .with_context(|| format!("decoding XMA frame at bit {at}"))?;
        frames += 1;
        let Some(next) = frame.next else { break };
        if next <= at { break; }
        at = next;
    }
    anyhow::ensure!(frames > 0, "no valid XMA frames found");
    decoder.flush(&mut pcm).context("flushing XMA overlap")?;
    Ok(pcm)
}

/// Write signed 16-bit interleaved PCM as a conventional RIFF/WAVE file.
pub fn save_wav(root: &Path, hash: &str, channels: usize, sample_rate: u32, pcm: &[i16]) -> Result<PathBuf> {
    anyhow::ensure!((1..=2).contains(&channels), "XMA channel count must be one or two");
    anyhow::ensure!(sample_rate > 0 && pcm.len().is_multiple_of(channels), "invalid PCM format");
    fs::create_dir_all(root).with_context(|| format!("creating audio cache {}", root.display()))?;
    let path = wav_path(root, hash);
    if path.is_file() {
        update_manifest(root, hash, &path, channels, sample_rate, pcm.len() / channels, None)?;
        return Ok(path);
    }
    let data_len = u32::try_from(pcm.len().checked_mul(2).context("WAV size overflow")?)
        .context("WAV exceeds RIFF's 4 GiB limit")?;
    let riff_len = 36u32.checked_add(data_len).context("WAV size overflow")?;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF"); bytes.extend_from_slice(&riff_len.to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt "); bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); bytes.extend_from_slice(&(channels as u16).to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    let byte_rate = sample_rate.checked_mul(channels as u32).and_then(|v| v.checked_mul(2)).context("WAV byte rate overflow")?;
    bytes.extend_from_slice(&byte_rate.to_le_bytes()); bytes.extend_from_slice(&((channels * 2) as u16).to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes()); bytes.extend_from_slice(b"data"); bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in pcm { bytes.extend_from_slice(&sample.to_le_bytes()); }
    let temp = root.join(format!(".{hash}.{}.tmp", std::process::id()));
    fs::write(&temp, bytes).with_context(|| format!("writing {}", temp.display()))?;
    match fs::rename(&temp, &path) {
        Ok(()) => {}
        Err(_error) if path.is_file() => { let _ = fs::remove_file(&temp); }
        Err(error) => return Err(error).with_context(|| format!("publishing {}", path.display())),
    }
    update_manifest(root, hash, &path, channels, sample_rate, pcm.len() / channels, None)?;
    Ok(path)
}
fn update_manifest(
    root: &Path,
    hash: &str,
    path: &Path,
    channels: usize,
    rate: u32,
    _frames: usize,
    provenance: Option<&AudioProvenance>,
) -> Result<()> {
    let manifest = root.join("manifest.tsv");
    let existing = fs::read_to_string(&manifest).unwrap_or_default();
    let name = path.file_name().context("cache filename missing")?.to_string_lossy();
    if let Some(source) = provenance {
        let archive = source.archive_path.replace('\t', " ").replace('\r', " ").replace('\n', " ");
        let row = format!(
            "{archive}\t0x{:x}\t0x{:08x}\t{}\t0x{:08x}\t{}\t{channels}\t{rate}\t{hash}\t{name}",
            source.archive_offset, source.bank_flags, source.stream_index, source.stream_hash, source.codec
        );
        if existing.lines().any(|line| line == row) { return Ok(()); }
        let mut file = OpenOptions::new().create(true).append(true).open(&manifest)
            .with_context(|| format!("opening {}", manifest.display()))?;
        writeln!(file, "{row}").with_context(|| format!("updating {}", manifest.display()))
    } else {
        if existing.lines().filter_map(parse_manifest_row)
            .any(|entry| entry.compressed_hash == hash) { return Ok(()); }
        let mut file = OpenOptions::new().create(true).append(true).open(&manifest)
            .with_context(|| format!("opening {}", manifest.display()))?;
        writeln!(file, "\t\t\t\t\t\t{channels}\t{rate}\t{hash}\t{name}")
            .with_context(|| format!("updating {}", manifest.display()))
    }
}

/// Record an extracted stream's provenance even when its WAV was already cached.
pub fn record_provenance(
    root: &Path,
    hash: &str,
    path: &Path,
    channels: usize,
    rate: u32,
    provenance: &AudioProvenance,
) -> Result<()> {
    update_manifest(root, hash, path, channels, rate, 0, Some(provenance))
}

/// Decode and save XMA PCM, retaining the source AWC bank and stream identity.
pub fn save_wav_with_provenance(
    root: &Path,
    hash: &str,
    channels: usize,
    sample_rate: u32,
    pcm: &[i16],
    provenance: &AudioProvenance,
) -> Result<PathBuf> {
    anyhow::ensure!((1..=2).contains(&channels), "XMA channel count must be one or two");
    anyhow::ensure!(sample_rate > 0 && pcm.len().is_multiple_of(channels), "invalid PCM format");
    fs::create_dir_all(root).with_context(|| format!("creating audio cache {}", root.display()))?;
    let path = wav_path(root, hash);
    if !path.is_file() {
        let data_len = u32::try_from(pcm.len().checked_mul(2).context("WAV size overflow")?)
            .context("WAV exceeds RIFF's 4 GiB limit")?;
        let riff_len = 36u32.checked_add(data_len).context("WAV size overflow")?;
        let mut bytes = Vec::with_capacity(44 + data_len as usize);
        bytes.extend_from_slice(b"RIFF"); bytes.extend_from_slice(&riff_len.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt "); bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); bytes.extend_from_slice(&(channels as u16).to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        let byte_rate = sample_rate.checked_mul(channels as u32).and_then(|v| v.checked_mul(2)).context("WAV byte rate overflow")?;
        bytes.extend_from_slice(&byte_rate.to_le_bytes()); bytes.extend_from_slice(&((channels * 2) as u16).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes()); bytes.extend_from_slice(b"data"); bytes.extend_from_slice(&data_len.to_le_bytes());
        for sample in pcm { bytes.extend_from_slice(&sample.to_le_bytes()); }
        let temp = root.join(format!(".{hash}.{}.tmp", std::process::id()));
        fs::write(&temp, bytes).with_context(|| format!("writing {}", temp.display()))?;
        match fs::rename(&temp, &path) {
            Ok(()) => {}
            Err(_error) if path.is_file() => { let _ = fs::remove_file(&temp); }
            Err(error) => return Err(error).with_context(|| format!("publishing {}", path.display())),
        }
    }
    record_provenance(root, hash, &path, channels, sample_rate, provenance)?;
    Ok(path)
}

/// Read a cached PCM16 WAV. Returns channels, sample rate and interleaved samples.
pub fn load_wav(path: &Path) -> Result<(usize, u32, Vec<i16>)> {
    let mut bytes = Vec::new();
    fs::File::open(path).with_context(|| format!("opening {}", path.display()))?
        .read_to_end(&mut bytes).with_context(|| format!("reading {}", path.display()))?;
    anyhow::ensure!(bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE", "not RIFF/WAVE");
    let (mut channels, mut rate, mut format, mut bits) = (0usize, 0u32, 0u16, 0u16);
    let mut pcm = None;
    let mut at = 12usize;
    while at.checked_add(8).is_some_and(|end| end <= bytes.len()) {
        let id = &bytes[at..at + 4];
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let start = at + 8; let end = start.checked_add(len).context("WAV chunk overflow")?;
        anyhow::ensure!(end <= bytes.len(), "truncated WAV chunk");
        if id == b"fmt " && len >= 16 {
            format = u16::from_le_bytes(bytes[start..start + 2].try_into().unwrap());
            channels = u16::from_le_bytes(bytes[start + 2..start + 4].try_into().unwrap()) as usize;
            rate = u32::from_le_bytes(bytes[start + 4..start + 8].try_into().unwrap());
            bits = u16::from_le_bytes(bytes[start + 14..start + 16].try_into().unwrap());
        } else if id == b"data" { pcm = Some(&bytes[start..end]); }
        at = end + (len & 1);
    }
    anyhow::ensure!(format == 1 && bits == 16 && (1..=2).contains(&channels) && rate > 0, "not cached PCM16 mono/stereo");
    let data = pcm.context("WAV has no data chunk")?;
    anyhow::ensure!(data.len().is_multiple_of(2 * channels), "WAV data is not sample-aligned");
    let samples = data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    Ok((channels, rate, samples))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_five_column_manifest_rows() {
        let row = parse_manifest_row("abc123\\tabc123.wav\\t2\\t48000\\t4096").unwrap();
        assert_eq!(row.compressed_hash, "abc123");
        assert_eq!(row.wav_filename, "abc123.wav");
        assert_eq!((row.channels, row.sample_rate), (2, 48_000));
        assert_eq!(row.archive_path, None);
    }

    #[test]
    fn provenance_manifest_round_trips_all_ten_columns() {
        let root = std::env::temp_dir().join(format!("victory-audio-manifest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let hash = "0123456789abcdef";
        let wav = wav_path(&root, hash);
        fs::write(&wav, b"synthetic").unwrap();
        let source = AudioProvenance {
            archive_path: "E:/game/audio.rpf".into(),
            archive_offset: 0x1234,
            bank_flags: 0xFF21_0001,
            stream_index: 7,
            stream_hash: 0x01AB_CDEF,
            codec: 5,
        };
        record_provenance(&root, hash, &wav, 2, 48_000, &source).unwrap();
        let text = fs::read_to_string(root.join("manifest.tsv")).unwrap();
        let row = parse_manifest_row(text.trim()).unwrap();
        assert_eq!(row.archive_path.as_deref(), Some("E:/game/audio.rpf"));
        assert_eq!(row.archive_offset, Some(0x1234));
        assert_eq!(row.bank_flags, Some(0xFF21_0001));
        assert_eq!(row.stream_index, Some(7));
        assert_eq!(row.stream_hash, Some(0x01AB_CDEF));
        assert_eq!(row.codec, Some(5));
        assert_eq!(row.compressed_hash, hash);
        assert_eq!(row.wav_filename, format!("{hash}.wav"));
        let _ = fs::remove_dir_all(root);
    }
}
