//! Xbox native graphics PSO deserialization (device slot 0x1c8).
//!
//! The description layout, state-B decoder, 0x43/HASH relationship, and
//! seven-stage planning rules are adapted from ProjectLeonida/mandy PR #1592
//! at immutable source commit 817b4be0b9dbea4045a0a07470bd01f109fe3d67.
//! GPL-3.0-or-later. The upstream implementation was C++; this is a Rust
//! port into VIctory's existing shader and host-pipeline path.
//!
//! The runtime catalog is generated outside the repository from the user's
//! own game assets before title code runs. VICTORY_NATIVE_SHADER_INDEX can
//! override the generated native_hashes.txt path. No game shader data is
//! bundled here.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use super::{Shader, hand_out, shader};
use crate::object::{E_INVALIDARG, E_NOTIMPL, HRESULT, Iid, This};
use crate::pipeline::host::GraphicsState;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

const MAX_PAIR_BYTES: usize = 16 << 20;
const MAX_INDEX_BYTES: usize = 64 << 20;
const MAX_HASH_ENTRIES: usize = 250_000;
const MAX_CODE_ENTRIES: usize = 500_000;
const MAX_CONTAINER_BYTES: u64 = 256 << 20;

fn index_file_size_allowed(size: u64) -> bool {
    size <= MAX_INDEX_BYTES as u64
}

/// Read a shader container with a hard allocation limit. The file may be
/// replaced or extended after metadata is queried, so enforce the ceiling
/// while reading and reserve each chunk fallibly rather than relying on an
/// unbounded `std::fs::read`.
fn read_bounded_file(path: &Path, maximum: u64) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let metadata = file.metadata()
        .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
    if !metadata.is_file() || metadata.len() > maximum {
        return Err(format!("{} is not a regular file or exceeds {maximum} bytes", path.display()));
    }

    let initial = usize::try_from(metadata.len())
        .map_err(|_| format!("{} is too large for this process", path.display()))?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(initial)
        .map_err(|_| format!("unable to allocate {} bytes for {}", initial, path.display()))?;

    let mut reader = std::io::Read::take(file, maximum.saturating_add(1));
    let mut chunk = [0u8; 64 << 10];
    loop {
        let read = std::io::Read::read(&mut reader, &mut chunk)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        let Some(next) = bytes.len().checked_add(read) else {
            return Err(format!("{} size overflowed while reading", path.display()));
        };
        if next as u64 > maximum {
            return Err(format!("{} grew beyond its {maximum}-byte safety limit while being read", path.display()));
        }
        if bytes.try_reserve(read).is_err() {
            return Err(format!("unable to grow the source buffer for {}", path.display()));
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok(bytes)
}

#[cfg(test)]
mod bounded_source_file_tests {
    use super::read_bounded_file;

    #[test]
    fn bounded_reader_accepts_the_limit_and_rejects_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.dxbc");
        std::fs::write(&path, b"0123456789abcdef").unwrap();
        assert_eq!(read_bounded_file(&path, 16).unwrap(), b"0123456789abcdef");
        assert!(read_bounded_file(&path, 15).is_err());
    }

    #[test]
    fn bounded_reader_rejects_directories() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_bounded_file(dir.path(), 1024).is_err());
    }
}

/// Read one native index sidecar with a hard byte limit, including if the file
/// grows between its metadata query and the actual read.
fn read_index_file(path: &Path) -> std::io::Result<String> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if !index_file_size_allowed(size) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("native shader index exceeds the {} MiB safety limit", MAX_INDEX_BYTES >> 20),
        ));
    }
    let capacity = usize::try_from(size).map_err(std::io::Error::other)?;
    let mut text = String::new();
    text.try_reserve_exact(capacity).map_err(std::io::Error::other)?;
    let mut reader = std::io::Read::take(file, MAX_INDEX_BYTES as u64 + 1);
    std::io::Read::read_to_string(&mut reader, &mut text)?;
    if !index_file_size_allowed(text.len() as u64) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("native shader index grew beyond the {} MiB safety limit while being read", MAX_INDEX_BYTES >> 20),
        ));
    }
    Ok(text)
}
const NATIVE_HASHES_HEADER: &str = "# native_pso_hashes 1";
const NATIVE_CODES_HEADER: &str = "# native_codes 2";
const NATIVE_CODES_HEADER_V1: &str = "# native_codes 1";

#[repr(C)]
#[derive(Clone, Copy)]
struct Pair {
    data: *const u8,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct StageBlock {
    code: Pair,
    records: Pair,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct GraphicsDesc {
    _root_signature: This,
    state_a: Pair,
    state_b: Pair,
    stages: [StageBlock; 7],
}

const _: () = assert!(std::mem::size_of::<Pair>() == 0x10);
const _: () = assert!(std::mem::size_of::<StageBlock>() == 0x20);
const _: () = assert!(std::mem::offset_of!(GraphicsDesc, state_a) == 0x08);
const _: () = assert!(std::mem::offset_of!(GraphicsDesc, state_b) == 0x18);
const _: () = assert!(std::mem::offset_of!(GraphicsDesc, stages) == 0x28);
const _: () = assert!(std::mem::size_of::<GraphicsDesc>() == 0x108);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairState {
    Absent,
    Present,
    Malformed,
}

impl Pair {
    fn state(self) -> PairState {
        if self.size == 0 {
            PairState::Absent
        } else if self.data.is_null() || self.size > MAX_PAIR_BYTES as u64 || self.size > usize::MAX as u64 {
            PairState::Malformed
        } else {
            PairState::Present
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InputElement {
    name: String,
    semantic_index: u32,
    format: u32,
    input_slot: u32,
    aligned_byte_offset: u32,
    classification: u32,
    step_rate: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FixedState {
    rtv_formats: [u8; 8],
    sample_mask: u32,
    dsv_format: u8,
    rt_count: u8,
    topology_type: u8,
    sample_count: u8,
    elements: Vec<InputElement>,
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes = data.get(offset..end)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_u32_at(data: &[u8], offset: &mut usize) -> Option<u32> {
    let value = read_u32(data, *offset)?;
    *offset = (*offset).checked_add(4)?;
    Some(value)
}

/// Decode the fixed format/input-layout portion (state blob B).
fn decode_state_b(data: &[u8]) -> Result<FixedState, &'static str> {
    const HEADER: usize = 0x50;
    const MAX_INPUTS: usize = 32;
    const MAX_NAME: usize = 256;

    if data.len() < HEADER {
        return Err("state blob B shorter than its 0x50-byte header");
    }

    let mut rtv_formats = [0; 8];
    rtv_formats.copy_from_slice(data.get(0x10..0x18).ok_or("truncated render target formats")?);
    let sample_mask = read_u32(data, 0x1c).ok_or("truncated sample mask")?;
    let dsv_format = data[0x24];
    let rt_count = data[0x25];
    let topology_type = data[0x26] & 0x0f;
    let sample_count = data[0x28].max(1);
    if rt_count > 8 {
        return Err("state blob B render-target count exceeds eight");
    }
    if topology_type > 4 {
        return Err("state blob B topology type exceeds PATCH");
    }

    let count = read_u32(data, 0x4c).ok_or("truncated input-element count")? as usize;
    if count > MAX_INPUTS {
        return Err("state blob B input-element count exceeds 32");
    }

    let mut elements = Vec::new();
    elements.try_reserve_exact(count).map_err(|_| "unable to allocate input-element table")?;
    let mut at = HEADER;
    for _ in 0..count {
        let name_len = read_u32_at(data, &mut at).ok_or("truncated input semantic-name length")? as usize;
        if !(2..=MAX_NAME).contains(&name_len) {
            return Err("state blob B semantic-name length is out of range");
        }
        let name_end = at.checked_add(name_len).ok_or("semantic-name range overflow")?;
        let fields_end = name_end.checked_add(24).ok_or("input-element range overflow")?;
        if fields_end > data.len() {
            return Err("state blob B input element extends past the blob");
        }
        let raw_name = &data[at..name_end];
        if raw_name.last() != Some(&0) || raw_name[..raw_name.len() - 1].contains(&0) {
            return Err("state blob B semantic name is not one NUL-terminated string");
        }
        let name = std::str::from_utf8(&raw_name[..raw_name.len() - 1])
            .map_err(|_| "state blob B semantic name is not UTF-8")?
            .to_owned();
        at = name_end;
        let semantic_index = read_u32_at(data, &mut at).ok_or("truncated semantic index")?;
        let format = read_u32_at(data, &mut at).ok_or("truncated input format")?;
        let input_slot = read_u32_at(data, &mut at).ok_or("truncated input slot")?;
        let aligned_byte_offset = read_u32_at(data, &mut at).ok_or("truncated input offset")?;
        let classification = read_u32_at(data, &mut at).ok_or("truncated input classification")?;
        let step_rate = read_u32_at(data, &mut at).ok_or("truncated input step rate")?;
        if input_slot >= 32 || classification > 1 {
            return Err("state blob B contains an unsupported input-slot classification");
        }
        elements.push(InputElement {
            name,
            semantic_index,
            format,
            input_slot,
            aligned_byte_offset,
            classification,
            step_rate,
        });
    }

    Ok(FixedState {
        rtv_formats,
        sample_mask,
        dsv_format,
        rt_count,
        topology_type,
        sample_count,
        elements,
    })
}

/// Copy memory supplied by the title without directly dereferencing an
/// untrusted pointer. VIctory's safe-copy fault handler converts an
/// inaccessible title page into a failed read instead of a process crash.
fn copy_title_bytes(source: *const u8, size: usize) -> Result<Vec<u8>, &'static str> {
    if source.is_null() || size == 0 || size > MAX_PAIR_BYTES {
        return Err("invalid title-memory pair");
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(|_| "unable to allocate title-memory copy")?;
    bytes.resize(size, 0);
    crate::safecopy::on();
    // SAFETY: destination is an owned Vec with size writable bytes;
    // source is probed by VIctory's fault-contained safe-copy routine.
    let copied = unsafe { crate::safecopy::copy(bytes.as_mut_ptr(), source, size) };
    if !copied {
        return Err("title-memory pair is not fully readable");
    }
    Ok(bytes)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShaderRef {
    stage: String,
    path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CodeMatch {
    digest: [u8; 16],
    verify_source_code: bool,
}

struct NativeIndex {
    index_file: PathBuf,
    base_dir: PathBuf,
    workspace: PathBuf,
    entries: HashMap<[u8; 16], ShaderRef>,
    codes: HashMap<[u8; 32], CodeMatch>,
}

impl NativeIndex {
    fn load() -> Result<Self, String> {
        let raw = std::env::var_os("VICTORY_NATIVE_SHADER_INDEX")
            .ok_or_else(|| "VICTORY_NATIVE_SHADER_INDEX is not set".to_owned())?;
        let index_file = std::fs::canonicalize(PathBuf::from(raw))
            .map_err(|e| format!("cannot resolve VICTORY_NATIVE_SHADER_INDEX: {e}"))?;
        if index_file.file_name().is_none_or(|name| name != "native_hashes.txt") {
            return Err("VICTORY_NATIVE_SHADER_INDEX must name native_hashes.txt".into());
        }
        let base_dir = index_file.parent().ok_or("native_hashes.txt has no parent directory")?.to_owned();
        let workspace = base_dir
            .parent()
            .unwrap_or(&base_dir)
            .canonicalize()
            .map_err(|e| format!("cannot resolve native shader workspace: {e}"))?;
        let text = read_index_file(&index_file)
            .map_err(|e| format!("cannot read bounded native_hashes.txt: {e}"))?;
        let entries = parse_hash_map(&text)?;
        let codes_path = base_dir.join("native_codes.txt");
        let codes = match read_index_file(&codes_path) {
            Ok(text) => parse_code_map(&text, &entries)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => return Err(format!("cannot read bounded native_codes.txt: {error}")),
        };
        Ok(Self {
            index_file,
            base_dir,
            workspace,
            entries,
            codes,
        })
    }

    fn digest_for_code(&self, code: &[u8]) -> Option<CodeMatch> {
        let hash = *blake3::hash(code).as_bytes();
        self.codes.get(&hash).copied()
    }

    fn source(
        &self,
        digest: &[u8; 16],
        expected_code_hash: Option<[u8; 32]>,
    ) -> Result<(String, Vec<u8>), String> {
        let reference = self.entries.get(digest).ok_or_else(|| {
            format!("no source DXBC container for HASH {}", hex_digest(digest))
        })?;
        let rel = Path::new(&reference.path);
        if rel.is_absolute()
            || rel.components().any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
            || reference.path.contains('\\')
            || reference.path.contains(':')
        {
            return Err("native_hashes.txt contains an unsafe container path".into());
        }
        let joined = self.base_dir.join(rel);
        let path = std::fs::canonicalize(&joined)
            .map_err(|e| format!("cannot resolve source container {}: {e}", joined.display()))?;
        if !path.starts_with(&self.workspace) || path.extension().is_none_or(|e| e != "dxbc") {
            return Err("source container path escapes the shader workspace or is not .dxbc".into());
        }
        let bytes = read_bounded_file(&path, MAX_CONTAINER_BYTES)?;
        let container = victory_shader::Container::parse(&bytes)
            .map_err(|e| format!("source container is not valid DXBC: {e}"))?;
        let hash = container
            .part(victory_shader::FourCC::HASH)
            .ok_or_else(|| "source container has no HASH part".to_owned())?;
        if hash.data.len() < 20 || hash.data[4..20] != digest[..] {
            return Err("source container HASH digest does not match the pipeline record".into());
        }
        let dxil_part = container.part(victory_shader::FourCC::DXIL);
        let accc_part = container.part(victory_shader::FourCC::ACCC);
        let (part, actual_stage_from_dxil) = if let Some(dxil) = dxil_part {
            (dxil, dxil_program_stage(dxil.data))
        } else if let Some(accc) = accc_part {
            (accc, None)
        } else {
            return Err("source container has neither DXIL nor ACCC data".into());
        };
        let programs = victory_shader::native_programs(part.data)
            .map_err(|e| format!("cannot inspect source container native stage: {e}"))?;
        if let Some(expected) = expected_code_hash
            && !programs
                .iter()
                .any(|program| blake3::hash(&program.code).as_bytes() == &expected)
        {
            return Err("source container does not contain the exact native code matched by the fallback index".into());
        }
        // The DXIL program header is the container's authoritative D3D stage.
        // Some Xbox vertex containers also carry an auxiliary ES FSSM program
        // for legacy geometry pipelines; that second native payload must not
        // make the VS source appear ambiguous. Only infer from native records
        // when the DXIL header itself cannot identify a stage.
        let mut actual_stage = actual_stage_from_dxil;
        if actual_stage.is_none() {
            for program in &programs {
                let stage = match program.stage {
                    victory_shader::HwStage::Vs => "vs",
                    victory_shader::HwStage::Ps => "ps",
                    victory_shader::HwStage::Gs => "gs",
                    victory_shader::HwStage::Ms => "ms",
                    victory_shader::HwStage::Hs => "hs",
                    victory_shader::HwStage::Cs => "cs",
                    victory_shader::HwStage::Ls => "ls",
                    victory_shader::HwStage::Es => "es",
                };
                if actual_stage.is_some_and(|previous| previous != stage) {
                    return Err("source container has more than one native stage and no DXIL stage header".into());
                }
                actual_stage = Some(stage);
            }
        }
        if actual_stage != Some(reference.stage.as_str()) {
            return Err(format!(
                "source container native stage does not match the catalog entry (catalog {}, source {})",
                reference.stage,
                actual_stage.unwrap_or("none")
            ));
        }
        Ok((reference.stage.clone(), bytes))
    }
}

static NATIVE_INDEX: OnceLock<Result<NativeIndex, String>> = OnceLock::new();

/// The upper 16 bits of a DXIL program-version word carry the D3D shader kind.
fn dxil_program_stage(dxil: &[u8]) -> Option<&'static str> {
    if dxil.get(8..12)? != b"DXIL" {
        return None;
    }
    let version = u32::from_le_bytes(dxil.get(..4)?.try_into().ok()?);
    Some(match version >> 16 {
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

fn native_index() -> Result<&'static NativeIndex, &'static str> {
    match NATIVE_INDEX.get_or_init(NativeIndex::load) {
        Ok(index) => Ok(index),
        Err(error) => Err(error.as_str()),
    }
}

fn parse_hash_map(text: &str) -> Result<HashMap<[u8; 16], ShaderRef>, String> {
    let mut lines = text.lines();
    if lines.next().is_none_or(|line| line.trim_end_matches('\r') != NATIVE_HASHES_HEADER) {
        return Err("native_hashes.txt has an unknown or missing header".into());
    }
    let mut map = HashMap::new();
    for (line_index, line) in lines.enumerate() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.splitn(3, '\t');
        let digest_text = fields.next().unwrap_or_default();
        let stage = fields.next().unwrap_or_default();
        let path = fields.next().unwrap_or_default();
        let Some(digest) = parse_digest(digest_text) else {
            return Err(format!("native_hashes.txt line {} has an invalid 16-byte digest", line_index + 2));
        };
        if !matches!(stage, "vs" | "ps" | "gs" | "ms" | "cs" | "hs" | "ds" | "ls" | "es" | "as") || path.is_empty() {
            return Err(format!("native_hashes.txt line {} has an invalid stage or path", line_index + 2));
        }
        let entry = ShaderRef {
            stage: stage.to_owned(),
            path: path.to_owned(),
        };
        if let Some(previous) = map.get(&digest) {
            if previous != &entry {
                return Err(format!("native_hashes.txt line {} conflicts with an earlier digest", line_index + 2));
            }
        } else {
            if map.len() >= MAX_HASH_ENTRIES {
                return Err(format!("native_hashes.txt exceeds the {MAX_HASH_ENTRIES} entry safety limit"));
            }
            map.try_reserve(1).map_err(|_| "unable to allocate native_hashes.txt index".to_owned())?;
            map.insert(digest, entry);
        }
    }
    Ok(map)
}

fn parse_code_map(
    text: &str,
    entries: &HashMap<[u8; 16], ShaderRef>,
) -> Result<HashMap<[u8; 32], CodeMatch>, String> {
    let mut lines = text.lines();
    let header = lines.next().map(|line| line.trim_end_matches('\r'));
    let version_two = match header {
        Some(NATIVE_CODES_HEADER) => true,
        Some(NATIVE_CODES_HEADER_V1) => false,
        _ => return Err("native_codes.txt has an unknown or missing header".into()),
    };
    let mut map: HashMap<[u8; 32], CodeMatch> = HashMap::new();
    for (line_index, line) in lines.enumerate() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let code_text = fields.next().unwrap_or_default();
        let digest_text = fields.next().unwrap_or_default();
        let verify_text = fields.next();
        if (version_two && verify_text.is_none())
            || (!version_two && verify_text.is_some())
            || fields.next().is_some()
        {
            return Err(format!(
                "native_codes.txt line {} has the wrong number of fields for its header",
                line_index + 2
            ));
        }
        let Some(code_hash) = parse_digest32(code_text) else {
            return Err(format!("native_codes.txt line {} has an invalid 32-byte code hash", line_index + 2));
        };
        let Some(digest) = parse_digest(digest_text) else {
            return Err(format!("native_codes.txt line {} has an invalid 16-byte HASH digest", line_index + 2));
        };
        // Version 1 only contained native-code hashes from carved source
        // containers, so retain the strict exact-code verification it had
        // before version 2 added FSPX pipeline-library-only code identities.
        let verify_source_code = match (version_two, verify_text) {
            (false, None) | (true, Some("1")) => true,
            (true, Some("0")) => false,
            _ => return Err(format!("native_codes.txt line {} has an invalid source-code verification flag", line_index + 2)),
        };
        if !entries.contains_key(&digest) {
            return Err(format!("native_codes.txt line {} names a digest absent from native_hashes.txt", line_index + 2));
        }
        let entry = CodeMatch { digest, verify_source_code };
        if let Some(previous) = map.get_mut(&code_hash) {
            if previous.digest != digest {
                return Err(format!("native_codes.txt line {} conflicts with an earlier code hash", line_index + 2));
            }
            previous.verify_source_code |= verify_source_code;
        } else {
            if map.len() >= MAX_CODE_ENTRIES {
                return Err(format!("native_codes.txt exceeds the {MAX_CODE_ENTRIES} code-hash safety limit"));
            }
            map.try_reserve(1).map_err(|_| "unable to allocate native_codes.txt code-hash index".to_owned())?;
            map.insert(code_hash, entry);
        }
    }
    Ok(map)
}

fn parse_digest32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut result = [0u8; 32];
    for (i, chunk) in text.as_bytes().chunks_exact(2).enumerate() {
        let high = (chunk[0] as char).to_digit(16)? as u8;
        let low = (chunk[1] as char).to_digit(16)? as u8;
        result[i] = (high << 4) | low;
    }
    Some(result)
}

fn parse_digest(text: &str) -> Option<[u8; 16]> {
    if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut result = [0u8; 16];
    for (i, chunk) in text.as_bytes().chunks_exact(2).enumerate() {
        let high = (chunk[0] as char).to_digit(16)? as u8;
        let low = (chunk[1] as char).to_digit(16)? as u8;
        result[i] = (high << 4) | low;
    }
    Some(result)
}

fn hex_digest(digest: &[u8; 16]) -> String {
    let mut result = String::with_capacity(32);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut result, "{byte:02x}");
    }
    result
}

fn record_digests(records: &[u8]) -> Vec<[u8; 16]> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for offset in (0..records.len().saturating_sub(19)).step_by(4) {
        if read_u32(records, offset) != Some(0x43) {
            continue;
        }
        let mut digest = [0u8; 16];
        digest.copy_from_slice(&records[offset + 4..offset + 20]);
        if seen.insert(digest) {
            result.push(digest);
        }
    }
    result
}

fn fixed_graphics_state(state: &FixedState) -> Result<Box<GraphicsState>, &'static str> {
    let mut graphics = Box::new(GraphicsState::default());

    graphics.sample_mask = if state.sample_mask == 0 { u32::MAX } else { state.sample_mask };
    graphics.rasterizer.FillMode = D3D12_FILL_MODE_SOLID;
    graphics.rasterizer.CullMode = D3D12_CULL_MODE_NONE;
    graphics.rasterizer.DepthClipEnable = true.into();

    let depth_enable = state.dsv_format != 0;
    let keep = D3D12_DEPTH_STENCILOP_DESC {
        StencilFailOp: D3D12_STENCIL_OP_KEEP,
        StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
        StencilPassOp: D3D12_STENCIL_OP_KEEP,
        StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
    };
    graphics.depth = D3D12_DEPTH_STENCIL_DESC {
        DepthEnable: depth_enable.into(),
        DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
        DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        StencilEnable: false.into(),
        StencilReadMask: 0xff,
        StencilWriteMask: 0xff,
        FrontFace: keep,
        BackFace: keep,
    };

    // Mandy's measured state-B layout stores DXGI_FORMAT values directly.
    // Do not reinterpret these as texture-view format IDs.
    graphics.depth_format = DXGI_FORMAT(i32::from(state.dsv_format));
    graphics.targets.NumRenderTargets = u32::from(state.rt_count);
    for (slot, format) in graphics.targets.RTFormats.iter_mut().zip(state.rtv_formats) {
        *slot = DXGI_FORMAT(i32::from(format));
    }
    graphics.topology = if state.topology_type == 0 {
        D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
    } else {
        D3D12_PRIMITIVE_TOPOLOGY_TYPE(state.topology_type as i32)
    };
    graphics.samples = DXGI_SAMPLE_DESC {
        Count: u32::from(state.sample_count),
        Quality: 0,
    };

    graphics.names.try_reserve_exact(state.elements.len()).map_err(|_| "unable to allocate semantic names")?;
    graphics.inputs.try_reserve_exact(state.elements.len()).map_err(|_| "unable to allocate input layout")?;
    for element in &state.elements {
        let name = CString::new(element.name.as_bytes()).map_err(|_| "input semantic contains NUL")?;
        graphics.names.push(name);
        let semantic_name = graphics.names.last().expect("just pushed").as_ptr().cast();
        graphics.inputs.push(D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(semantic_name),
            SemanticIndex: element.semantic_index,
            Format: DXGI_FORMAT(element.format as i32),
            InputSlot: element.input_slot,
            AlignedByteOffset: element.aligned_byte_offset,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION(element.classification as i32),
            InstanceDataStepRate: element.step_rate,
        });
    }
    Ok(graphics)
}

/// Xbox device slot 0x1c8: resolve the source containers named by the
/// 0x43 records in the seven native stage blocks, then create the normal
/// VIctory host pipeline. Unknown or ambiguous assets fail closed.
pub(crate) extern "system" fn deserialize_graphics_x(
    _: This,
    desc: *const GraphicsDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // Clear the caller's output before validating the description. COM
    // callers must not observe a stale interface pointer after any failure.
    // SAFETY: COM callers supply a writable output pointer.
    unsafe { *out = std::ptr::null() };
    if desc.is_null() {
        return E_INVALIDARG;
    }

    let mut copied = std::mem::MaybeUninit::<GraphicsDesc>::uninit();
    crate::safecopy::on();
    // SAFETY: copy handles an inaccessible title page by returning false.
    if !unsafe {
        crate::safecopy::copy(
            copied.as_mut_ptr().cast(),
            desc.cast(),
            std::mem::size_of::<GraphicsDesc>(),
        )
    } {
        tracing::warn!("slot 0x1c8 graphics description is not readable");
        return E_INVALIDARG;
    }
    // SAFETY: the safe copy above initialized the complete repr(C), Copy struct.
    let desc = unsafe { copied.assume_init() };

    if desc.state_a.state() == PairState::Malformed || desc.state_b.state() != PairState::Present {
        tracing::warn!("slot 0x1c8 graphics state pair is absent or malformed");
        return E_INVALIDARG;
    }
    let state_bytes = match copy_title_bytes(desc.state_b.data, desc.state_b.size as usize) {
        Ok(bytes) => bytes,
        Err(reason) => {
            tracing::warn!(reason, "slot 0x1c8 state blob B could not be read");
            return E_INVALIDARG;
        }
    };
    let state = match decode_state_b(&state_bytes) {
        Ok(state) => state,
        Err(reason) => {
            tracing::warn!(reason, "slot 0x1c8 state blob B is malformed");
            return E_INVALIDARG;
        }
    };

    let index = match native_index() {
        Ok(index) => index,
        Err(error) => {
            static REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!(error, "slot 0x1c8 needs a native_hashes.txt catalog; see docs/graphics-pso-native.md");
            }
            return E_NOTIMPL;
        }
    };

    let mut shaders: Vec<std::sync::Arc<Shader>> = Vec::new();
    let mut stages = HashSet::new();
    for (block_index, block) in desc.stages.iter().enumerate() {
        let code_state = block.code.state();
        let records_state = block.records.state();
        if code_state == PairState::Malformed || records_state == PairState::Malformed {
            tracing::warn!(block = block_index, "slot 0x1c8 stage pair is malformed");
            return E_INVALIDARG;
        }
        if code_state == PairState::Absent && records_state == PairState::Absent {
            continue;
        }
        let records = if records_state == PairState::Present {
            match copy_title_bytes(block.records.data, block.records.size as usize) {
                Ok(bytes) => bytes,
                Err(reason) => {
                    tracing::warn!(block = block_index, reason, "slot 0x1c8 stage records are unreadable");
                    return E_INVALIDARG;
                }
            }
        } else {
            Vec::new()
        };

        let mut found: Option<[u8; 16]> = None;
        for digest in record_digests(&records) {
            if !index.entries.contains_key(&digest) {
                continue;
            }
            if found.is_some_and(|previous| previous != digest) {
                tracing::warn!(block = block_index, "slot 0x1c8 stage records identify more than one source shader");
                return E_INVALIDARG;
            }
            found = Some(digest);
        }

        // Prefer the HASH identity, exactly as Mandy does. When that identity
        // is absent from the catalog, fall back to an exact native-code match
        // from the same carved DXBC corpus. This retains the source container's
        // DXIL metadata and I/O signatures; raw Xbox machine code is never
        // handed to the host D3D12 compiler.
        let mut resolved_by_code = false;
        let mut resolved_code_hash = None;
        let digest = if let Some(digest) = found {
            digest
        } else if code_state == PairState::Present {
            let code = match copy_title_bytes(block.code.data, block.code.size as usize) {
                Ok(bytes) => bytes,
                Err(reason) => {
                    tracing::warn!(block = block_index, reason, "slot 0x1c8 native code pair is unreadable");
                    return E_INVALIDARG;
                }
            };
            match index.digest_for_code(&code) {
                Some(code_match) => {
                    resolved_by_code = true;
                    if code_match.verify_source_code {
                        resolved_code_hash = Some(*blake3::hash(&code).as_bytes());
                    }
                    code_match.digest
                }
                None => {
                    tracing::debug!(block = block_index, "slot 0x1c8 stage has no matching HASH or native-code identity");
                    return E_NOTIMPL;
                }
            }
        } else {
            tracing::debug!(block = block_index, "slot 0x1c8 stage has no matching source HASH record");
            return E_NOTIMPL;
        };
        let reference = index.entries.get(&digest).expect("resolved digest is in the catalog");
        let host_stage = match reference.stage.as_str() {
            "vs" => "vertex",
            "ps" => "pixel",
            "ms" => "mesh",
            "gs" => {
                tracing::warn!(block = block_index, "slot 0x1c8 geometry stage is indexed but the current host translator does not emit geometry shaders");
                return E_NOTIMPL;
            }
            _ => {
                tracing::warn!(block = block_index, stage = reference.stage, "slot 0x1c8 contains an unsupported stage kind");
                return E_NOTIMPL;
            }
        };
        if !stages.insert(host_stage) {
            tracing::warn!(block = block_index, stage = host_stage, "slot 0x1c8 repeats a graphics stage");
            return E_INVALIDARG;
        }
        let (verified_stage, bytes) = match index.source(&digest, resolved_code_hash) {
            Ok(source) => source,
            Err(error) => {
                tracing::warn!(block = block_index, error, "slot 0x1c8 source shader could not be resolved");
                return E_NOTIMPL;
            }
        };
        if verified_stage != reference.stage {
            tracing::warn!(block = block_index, "slot 0x1c8 source stage changed while loading the catalog");
            return E_INVALIDARG;
        }
        if resolved_by_code {
            tracing::debug!(block = block_index, stage = reference.stage, "resolved native graphics stage by exact machine-code hash");
        }
        shaders.push(shader(host_stage, &bytes));
    }

    let has_vertex = stages.contains("vertex");
    let has_mesh = stages.contains("mesh");
    if has_vertex == has_mesh || (has_mesh && stages.contains("geometry")) || shaders.is_empty() {
        tracing::warn!("slot 0x1c8 graphics stage combination has no unique vertex-or-mesh stage");
        return E_INVALIDARG;
    }
    if !stages.contains("pixel") {
        tracing::debug!("slot 0x1c8 PSO has no pixel stage");
    }

    let graphics = match fixed_graphics_state(&state) {
        Ok(graphics) => graphics,
        Err(reason) => {
            tracing::warn!(reason, "slot 0x1c8 graphics state could not be represented");
            return E_INVALIDARG;
        }
    };
    tracing::debug!(
        stage_count = shaders.len(),
        render_targets = state.rt_count,
        inputs = state.elements.len(),
        mesh = has_mesh,
        index = %index.index_file.display(),
        "resolved native graphics pipeline through the HASH catalog"
    );
    hand_out(shaders, Some(graphics), iid, out)
}

#[cfg(test)]
mod native_index_memory_limit_tests {
    use super::{MAX_CODE_ENTRIES, MAX_HASH_ENTRIES, MAX_INDEX_BYTES, index_file_size_allowed};

    #[test]
    fn native_index_sidecar_bytes_are_bounded() {
        assert!(index_file_size_allowed(0));
        assert!(index_file_size_allowed(MAX_INDEX_BYTES as u64));
        assert!(!index_file_size_allowed(MAX_INDEX_BYTES as u64 + 1));
    }

    #[test]
    fn native_index_entry_limits_are_finite() {
        assert_eq!(MAX_HASH_ENTRIES, 250_000);
        assert_eq!(MAX_CODE_ENTRIES, 500_000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_blob_b_decodes_fixed_fields_and_input_elements() {
        let mut data = vec![0u8; 0x50];
        data[0x10..0x18].copy_from_slice(&[28, 10, 0, 0, 0, 0, 0, 0]);
        data[0x1c..0x20].copy_from_slice(&u32::MAX.to_le_bytes());
        data[0x24] = 40;
        data[0x25] = 2;
        data[0x26] = 3;
        data[0x28] = 1;
        data[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&9u32.to_le_bytes());
        data.extend_from_slice(b"POSITION\0");
        for value in [0u32, 28, 0, 0, 0, 0] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        let state = decode_state_b(&data).unwrap();
        assert_eq!(state.rt_count, 2);
        assert_eq!(state.topology_type, 3);
        assert_eq!(state.elements.len(), 1);
        assert_eq!(state.elements[0].name, "POSITION");
        assert_eq!(state.elements[0].format, 28);
    }

    #[test]
    fn state_blob_b_rejects_malformed_names_and_counts() {
        let mut data = vec![0u8; 0x50];
        data[0x25] = 9;
        assert!(decode_state_b(&data).is_err());

        let mut data = vec![0u8; 0x50];
        data[0x4c..0x50].copy_from_slice(&33u32.to_le_bytes());
        assert!(decode_state_b(&data).is_err());

        let mut data = vec![0u8; 0x50];
        data[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&4u32.to_le_bytes());
        data.extend_from_slice(b"ABCD");
        data.extend_from_slice(&[0; 24]);
        assert!(decode_state_b(&data).is_err());
    }

    #[test]
    fn hash_map_parser_rejects_conflicts_and_accepts_duplicate_identity() {
        let digest = "00112233445566778899aabbccddeeff";
        let one = format!("{NATIVE_HASHES_HEADER}\n{digest}\tvs\t../dxbc/a.dxbc\n{digest}\tvs\t../dxbc/a.dxbc\n");
        assert_eq!(parse_hash_map(&one).unwrap().len(), 1);
        let conflict = format!("{NATIVE_HASHES_HEADER}\n{digest}\tvs\t../dxbc/a.dxbc\n{digest}\tps\t../dxbc/b.dxbc\n");
        assert!(parse_hash_map(&conflict).is_err());
    }

    #[test]
    fn code_map_resolves_only_unique_hash_catalog_entries() {
        let digest = "00112233445566778899aabbccddeeff";
        let code_hash = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";
        let hashes = format!("{NATIVE_HASHES_HEADER}\n{digest}\tvs\tcontainers/a.dxbc\n");
        let entries = parse_hash_map(&hashes).unwrap();
        let code_index = format!("{NATIVE_CODES_HEADER}\n{code_hash}\t{digest}\t1\n");
        let codes = parse_code_map(&code_index, &entries).unwrap();
        assert_eq!(
            codes.get(&parse_digest32(code_hash).unwrap()),
            Some(&CodeMatch { digest: parse_digest(digest).unwrap(), verify_source_code: true })
        );

        let conflicting = format!(
            "{NATIVE_CODES_HEADER}\n{code_hash}\t{digest}\t1\n{code_hash}\t11223344556677889900aabbccddeeff\t1\n"
        );
        assert!(parse_code_map(&conflicting, &entries).is_err());
        let missing_digest = format!("{NATIVE_CODES_HEADER}\n{code_hash}\t11223344556677889900aabbccddeeff\t0\n");
        assert!(parse_code_map(&missing_digest, &entries).is_err());
    }

    #[test]
    fn legacy_code_map_entries_keep_exact_source_verification() {
        let digest = "00112233445566778899aabbccddeeff";
        let code_hash = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";
        let hashes = format!("{NATIVE_HASHES_HEADER}\n{digest}\tvs\tcontainers/a.dxbc\n");
        let entries = parse_hash_map(&hashes).unwrap();
        let code_index = format!("{NATIVE_CODES_HEADER_V1}\n{code_hash}\t{digest}\n");
        let codes = parse_code_map(&code_index, &entries).unwrap();
        assert_eq!(
            codes.get(&parse_digest32(code_hash).unwrap()),
            Some(&CodeMatch { digest: parse_digest(digest).unwrap(), verify_source_code: true })
        );
    }

    #[test]
    fn dxil_program_stage_uses_shader_kind_from_high_version_bits() {
        let mut dxil = [0u8; 24];
        dxil[8..12].copy_from_slice(b"DXIL");
        dxil[..4].copy_from_slice(&(13u32 << 16 | 0x60).to_le_bytes());
        assert_eq!(dxil_program_stage(&dxil), Some("ms"));
        dxil[..4].copy_from_slice(&(5u32 << 16 | 0x60).to_le_bytes());
        assert_eq!(dxil_program_stage(&dxil), Some("cs"));
        dxil[8..12].copy_from_slice(b"NOPE");
        assert_eq!(dxil_program_stage(&dxil), None);
    }

    #[test]
    fn digest_records_only_take_aligned_0x43_words() {
        let digest = [0x5au8; 16];
        let mut records = vec![0u8; 24];
        records[4..8].copy_from_slice(&0x43u32.to_le_bytes());
        records[8..24].copy_from_slice(&digest);
        assert_eq!(record_digests(&records), vec![digest]);
        let mut misaligned = vec![0u8; 24];
        misaligned[5..9].copy_from_slice(&0x43u32.to_le_bytes());
        misaligned[9..24].copy_from_slice(&digest[..15]);
        assert!(record_digests(&misaligned).is_empty());
    }
}
