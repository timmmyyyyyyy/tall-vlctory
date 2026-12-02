//! Persistent, content-addressed PCM cache shared by the offline tool and runtime.
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use anyhow::{Context, Result};
use crate::xma;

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
        if let Ok(reader) = WavReader::open(&path)
            && reader.channels == channels && reader.sample_rate == sample_rate
        {
            update_manifest(root, hash, &path, channels, sample_rate,
                (reader.remaining / (2 * channels as u64)) as usize)?;
            return Ok(path);
        }
        fs::remove_file(&path).with_context(|| format!("removing invalid cache file {}", path.display()))?;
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
    update_manifest(root, hash, &path, channels, sample_rate, pcm.len() / channels)?;
    Ok(path)
}
fn update_manifest(root: &Path, hash: &str, path: &Path, channels: usize, rate: u32, frames: usize) -> Result<()> {
    let manifest = root.join("manifest.tsv");
    let existing = fs::read_to_string(&manifest).unwrap_or_default();
    if existing.lines().any(|line| line.split('\t').next() == Some(hash)) { return Ok(()); }
    let name = path.file_name().context("cache filename missing")?.to_string_lossy();
    let mut file = OpenOptions::new().create(true).append(true).open(&manifest)
        .with_context(|| format!("opening {}", manifest.display()))?;
    writeln!(file, "{hash}\t{name}\t{channels}\t{rate}\t{frames}")
        .with_context(|| format!("updating {}", manifest.display()))
}

/// Streaming reader for cached PCM16 WAV data. It keeps the file open and
/// reads only the samples requested by the audio ring, rather than loading an
/// entire soundtrack into memory when a voice is enabled.
pub struct WavReader {
    file: File,
    channels: usize,
    sample_rate: u32,
    remaining: u64,
}

impl WavReader {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut header = [0u8; 12];
        file.read_exact(&mut header).with_context(|| format!("reading {}", path.display()))?;
        anyhow::ensure!(&header[..4] == b"RIFF" && &header[8..12] == b"WAVE", "not RIFF/WAVE");
        let (mut format, mut channels, mut rate, mut bits) = (0u16, 0usize, 0u32, 0u16);
        let mut data_chunk: Option<(u64, u64)> = None;
        loop {
            let mut chunk = [0u8; 8];
            match file.read_exact(&mut chunk) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(error) => return Err(error).context("reading WAV chunk header"),
            }
            let len = u32::from_le_bytes(chunk[4..8].try_into().unwrap()) as u64;
            let start = file.stream_position()?;
            if &chunk[..4] == b"fmt " {
                anyhow::ensure!(len >= 16, "short WAV fmt chunk");
                let mut fmt = [0u8; 16];
                file.read_exact(&mut fmt)?;
                format = u16::from_le_bytes(fmt[0..2].try_into().unwrap());
                channels = u16::from_le_bytes(fmt[2..4].try_into().unwrap()) as usize;
                rate = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
                bits = u16::from_le_bytes(fmt[14..16].try_into().unwrap());
            } else if &chunk[..4] == b"data" {
                data_chunk = Some((start, len));
            }
            file.seek(SeekFrom::Start(start.checked_add(len).context("WAV chunk offset overflow")?.checked_add(len & 1).context("WAV chunk padding overflow")?))?;
        }
        anyhow::ensure!(format == 1 && bits == 16 && (1..=2).contains(&channels) && rate > 0,
            "cached WAV is not PCM16 mono/stereo");
        let (offset, remaining) = data_chunk.context("WAV has no data chunk")?;
        anyhow::ensure!(remaining.is_multiple_of((channels * 2) as u64), "WAV data is not sample-aligned");
        file.seek(SeekFrom::Start(offset))?;
        Ok(Self { file, channels, sample_rate: rate, remaining })
    }

    pub fn channels(&self) -> usize { self.channels }
    pub fn sample_rate(&self) -> u32 { self.sample_rate }

    /// Read at most max_samples interleaved samples, rounded down to a whole frame.
    pub fn read_samples(&mut self, max_samples: usize) -> Result<Vec<i16>> {
        let mut count = max_samples.min((self.remaining / 2) as usize);
        count -= count % self.channels;
        if count == 0 { return Ok(Vec::new()); }
        let byte_count = count.checked_mul(2).context("PCM read size overflow")?;
        let mut bytes = vec![0u8; byte_count];
        self.file.read_exact(&mut bytes).context("reading cached PCM samples")?;
        self.remaining -= byte_count as u64;
        Ok(bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect())
    }

    /// Skip the title's initial subframe trim without reading those samples.
    pub fn skip_samples(&mut self, samples: usize) -> Result<()> {
        anyhow::ensure!(samples.is_multiple_of(self.channels), "PCM skip is not frame-aligned");
        let bytes = (samples as u64).saturating_mul(2).min(self.remaining);
        self.file.seek(SeekFrom::Current(bytes as i64))?;
        self.remaining -= bytes;
        Ok(())
    }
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
