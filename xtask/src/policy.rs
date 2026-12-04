//! Repository content policy. Generated reference datasets live under the
//! ignored, relocatable target/paths tree and are not repository content.

use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

// Keep the normal source-file ceiling strict. The lowering module is our own translator source and needs a narrowly scoped allowance.
const MAX_FILE_SIZE: usize = 640 * 1024;
const LOWERING_SOURCE: &str = "crates/victory-shader/src/emit/lower.rs";
const LOWERING_MAX_FILE_SIZE: usize = 704 * 1024;

// Reviewed source-only tables and synthetic test fixtures; keep exceptions path-specific.
const DECIMAL_ARRAY_SOURCE_EXCEPTIONS: &[&str] = &[
    "crates/victory-formats/src/bcpack.rs",
    "crates/victory-formats/src/bcpack/reference.rs",
    "crates/victory-formats/src/xma/tables.rs",
    "crates/victory-gpu/src/descriptor/host.rs",
    "crates/victory-gpu/src/host.rs",
    "crates/victory-gpu/src/resource.rs",
    "crates/victory-gpu/src/shadow.rs",
    "crates/victory-shader/src/emit/lower.rs",
];
const MAX_ENCODED_RUN: usize = 512;
const PSO_RECIPE_FIXTURE: &str = "tests/fixtures/pso/pso_recipes.bin";

const ALLOWED_EXTENSIONS: &[&str] = &[
    "rs", "toml", "md", "txt", "lock", "yml", "yaml", "json", "hlsl", "hlsli", "ps1", "cmd", "sh",
];
const ALLOWED_NAMES: &[&str] = &[
    ".gitignore",
    ".gitattributes",
    ".editorconfig",
    ".victory-root",
    "pre-commit",
    "LICENSE",
    "LICENSE-MIT",
    "LICENSE-APACHE",
];

/// Paths explicitly exempted, with a reason. Keep this empty if at all possible.
const EXCEPTIONS: &[(&str, &str)] = &[
    (
        "crates/victory-formats/src/bcpack-tables.bin",
        "1e548501764588b06e2ed47aa7fed263cd797f3b",
    ),
    (
        "tests/fixtures/reference-data/bcpack/bcpack-tables.bin",
        "1e548501764588b06e2ed47aa7fed263cd797f3b",
    ),
];

/// Signatures of formats that must never be committed.
const FORBIDDEN_MAGIC: &[(&[u8], &str)] = &[
    (b"MZ", "PE executable"),
    (b"DXBC", "shader container"),
    (b"DDS ", "DDS texture"),
    (b"RIFF", "RIFF (audio/video)"),
    (b"BC\xC0\xDE", "LLVM bitcode"),
    (b"Microsoft C/C++ MSF", "PDB"),
    (b"!<arch>", "library archive"),
    (b"PK\x03\x04", "zip"),
    (b"7z\xBC\xAF", "7-zip"),
    (b"MSCF", "cabinet"),
    (b"\xD0\xCF\x11\xE0", "MSI/OLE"),
];

pub fn run(root: &Path, staged: bool) -> Result<()> {
    let files = list_files(root, staged)?;
    let mut violations = Vec::new();
    for path in &files {
        let content = match read_file(root, path, staged) {
            Ok(content) => content,
            Err(error) => {
                violations.push(format!("{path}: cannot inspect file: {error:#}"));
                continue;
            }
        };
        if let Some((_, expected_blob)) = EXCEPTIONS.iter().find(|(exception_path, _)| *exception_path == path) {
            match git_blob_sha(&content) {
                Ok(actual) if actual == *expected_blob => continue,
                Ok(actual) => violations.push(format!(
                    "{path}: exempt file content changed (expected Git blob {expected_blob}, found {actual})"
                )),
                Err(error) => violations.push(format!("{path}: cannot verify exempt file integrity: {error:#}")),
            }
        }
        for problem in check(path, &content) {
            violations.push(format!("{path}: {problem}"));
        }
    }
    if violations.is_empty() {
        println!("asset policy: {} files ok", files.len());
        return Ok(());
    }
    for v in &violations {
        eprintln!("POLICY: {v}");
    }
    bail!(
        "{} asset-policy violation(s); see docs/asset-policy.md for the permitted reference-data fixture scope",
        violations.len()
    )
}

/// Reads the exact content selected by the policy mode. An unreadable
/// candidate is an error: silently skipping it would make the allowlist fail
/// open when a tracked file disappears or cannot be inspected.
fn read_file(root: &Path, path: &str, staged: bool) -> Result<Vec<u8>> {
    if staged {
        let output = Command::new("git")
            .args(["show", &format!(":{path}")])
            .current_dir(root)
            .output()
            .with_context(|| format!("reading staged file {path}"))?;
        if !output.status.success() {
            bail!("git show could not read staged file {path}");
        }
        Ok(output.stdout)
    } else {
        std::fs::read(root.join(path))
            .with_context(|| format!("reading {}", root.join(path).display()))
    }
}

pub(crate) fn list_files(root: &Path, staged: bool) -> Result<Vec<String>> {
    let git = |args: &[&str]| -> Result<Option<Vec<String>>> {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .context("running git")?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(Some(
            out.stdout
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).replace('\\', "/"))
                .collect(),
        ))
    };
    if staged {
        return git(&[
            "diff",
            "--cached",
            "--name-only",
            "--diff-filter=ACMR",
            "-z",
        ])?
        .context("--staged needs a git repository");
    }
    if let Some(mut tracked) = git(&[
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ])? {
        tracked.sort();
        tracked.dedup();
        return Ok(tracked);
    }
    // Not a git repository: walk everything except build output. Do not
    // discard WalkDir errors: an unreadable directory must fail closed rather
    // than letting the asset policy silently omit files beneath it.
    walk_files(root)
}

/// Walks a non-Git workspace without silently skipping unreadable entries.
fn walk_files(root: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| !matches!(e.file_name().to_str(), Some("target" | ".git")))
    {
        let entry = entry.with_context(|| format!("walking {}", root.display()))?;
        if entry.file_type().is_file() {
            let path = entry
                .path()
                .strip_prefix(root)
                .with_context(|| format!("resolving path beneath {}", root.display()))?;
            files.push(path.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(files)
}

/// All problems with one file. Pure, for testing.
pub fn check(path: &str, content: &[u8]) -> Vec<String> {
    let mut problems = Vec::new();
    if path == PSO_RECIPE_FIXTURE {
        return check_pso_recipe_database(content);
    }
    if path.split('/').any(|component| component == "target") {
        problems.push("Cargo/build output under target/ must never be committed".to_owned());
        return problems;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    let allowed = ALLOWED_NAMES.contains(&name)
        || ext
            .as_deref()
            .is_some_and(|e| ALLOWED_EXTENSIONS.contains(&e));
    if !allowed {
        problems.push("file type not on the allowlist".to_owned());
    }
    let max_file_size = if path == LOWERING_SOURCE { LOWERING_MAX_FILE_SIZE } else { MAX_FILE_SIZE };
    if content.len() > max_file_size {
        problems.push(format!(
            "{} bytes exceeds the {max_file_size}-byte limit",
            content.len()
        ));
    }
    for (magic, what) in FORBIDDEN_MAGIC {
        if content.starts_with(magic) {
            problems.push(format!("looks like a {what}"));
        }
    }
    if content.contains(&0) {
        problems.push("binary content (NUL bytes)".to_owned());
    } else if let Err(error) = std::str::from_utf8(content) {
        problems.push(format!("not UTF-8 text (invalid byte at {})", error.valid_up_to()));
    } else if std::str::from_utf8(content)
        .expect("UTF-8 was checked above")
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        problems.push("text contains a disallowed control character".to_owned());
    } else if let Some(run) = longest_encoded_run(content)
        && run > MAX_ENCODED_RUN
    {
        problems.push(format!("{run}-character hex/base64 run (embedded data?)"));
    } else {
        let digits = longest_hex_literal_run(content);
        if digits > MAX_ENCODED_RUN {
            problems.push(format!(
                "{digits} hex digits in one run of \\x/0x literals (embedded data?)"
            ));
        } else {
            let decimal = if DECIMAL_ARRAY_SOURCE_EXCEPTIONS.contains(&path) {
                0
            } else {
                total_decimal_byte_array_literals(content)
            };
            if decimal > 256 {
                problems.push(format!("{decimal} decimal byte literals across arrays (embedded data?)"));
            }
        }
    }
    problems
}

/// Validate the only additional binary fixture: portable PSO recipes.
/// The schema contains keys, shader stage/hash references and portable
/// graphics state only, never shader containers or compiled PSOs.
fn check_pso_recipe_database(bytes: &[u8]) -> Vec<String> {
    let invalid = |why: &str| vec![format!("invalid portable PSO recipe database: {why}")];
    if bytes.len() < 16 || &bytes[..8] != b"VPSOREC1" {
        return invalid("missing VPSOREC1 header");
    }
    if u32::from_le_bytes(bytes[8..12].try_into().unwrap()) != 1 || bytes[12..16] != [0; 4] {
        return invalid("unsupported version or nonzero reserved header");
    }
    const MAX_RECORD: usize = 1 << 20;
    const GRAPHICS_FIXED: usize = 490;
    let mut keys = HashSet::new();
    let mut at = 16usize;
    while at < bytes.len() {
        let Some(size_bytes) = bytes.get(at..at + 4) else {
            return invalid("truncated record length");
        };
        let size = u32::from_le_bytes(size_bytes.try_into().unwrap()) as usize;
        if !(18..=MAX_RECORD).contains(&size) {
            return invalid("record length is outside supported bounds");
        }
        let Some(record_end) = at.checked_add(36).and_then(|n| n.checked_add(size)) else {
            return invalid("record length overflow");
        };
        let Some(digest) = bytes.get(at + 4..at + 36) else {
            return invalid("truncated record digest");
        };
        let Some(entry) = bytes.get(at + 36..record_end) else {
            return invalid("truncated recipe entry");
        };
        if blake3::hash(entry).as_bytes() != digest {
            return invalid("record digest mismatch");
        }
        let key: [u8; 16] = entry[..16].try_into().unwrap();
        if !keys.insert(key) {
            return invalid("duplicate pipeline key");
        }
        let shader_count = usize::from(entry[16]);
        let stages_end = 17usize.saturating_add(shader_count.saturating_mul(33));
        let Some(&graphics) = entry.get(stages_end) else {
            return invalid("truncated shader-stage references");
        };
        if entry[17..stages_end].chunks_exact(33).any(|stage| stage[0] > 7) {
            return invalid("empty shader list or unknown shader stage");
        }
        match graphics {
            0 if entry.len() == stages_end + 1 => {}
            1 => {
                let state = &entry[stages_end + 1..];
                if state.len() < GRAPHICS_FIXED {
                    return invalid("truncated graphics state");
                }
                let mut input_at = GRAPHICS_FIXED - 1;
                let input_count = usize::from(state[input_at]);
                input_at += 1;
                for _ in 0..input_count {
                    let Some(&name_len) = state.get(input_at) else {
                        return invalid("truncated input semantic name length");
                    };
                    input_at += 1;
                    let Some(after_name) = input_at.checked_add(usize::from(name_len)) else {
                        return invalid("input semantic length overflow");
                    };
                    let Some(after_element) = after_name.checked_add(24) else {
                        return invalid("input element length overflow");
                    };
                    let Some(name) = state.get(input_at..after_name) else {
                        return invalid("truncated input semantic name");
                    };
                    if name.contains(&0) {
                        return invalid("input semantic contains a NUL byte");
                    }
                    if state.get(after_name..after_element).is_none() {
                        return invalid("truncated input element");
                    }
                    input_at = after_element;
                }
                if input_at != state.len() {
                    return invalid("trailing bytes after graphics state");
                }
            }
            _ => return invalid("invalid graphics-state marker"),
        }
        at = record_end;
    }
    Vec::new()
}

/// Git's object ID for the exact bytes (including the canonical blob header).
/// This pins the one documented binary exception to its reviewed contents.
fn git_blob_sha(content: &[u8]) -> Result<String> {
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting git hash-object")?;
    child.stdin.take().context("opening git hash-object stdin")?.write_all(content)
        .context("writing exempt file to git hash-object")?;
    let output = child.wait_with_output().context("waiting for git hash-object")?;
    if !output.status.success() {
        bail!("git hash-object failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Count decimal byte literals across all strict arrays in a file. Comments
/// and whitespace between elements are ignored; expressions, nested arrays,
/// strings, and values outside u8 are not treated as byte payloads.
fn total_decimal_byte_array_literals(content: &[u8]) -> usize {
    let mut total = 0usize;
    let mut at = 0;
    while at < content.len() {
        if content[at] == b'['
            && let Some((count, end)) = decimal_byte_array(content, at + 1)
        {
            total = total.saturating_add(count);
            at = end;
            continue;
        }
        at += 1;
    }
    total
}

fn decimal_byte_array(content: &[u8], mut at: usize) -> Option<(usize, usize)> {
    let mut count = 0;
    loop {
        skip_space_and_comments(content, &mut at)?;
        if content.get(at) == Some(&b']') {
            return Some((count, at + 1));
        }
        let mut value = 0u16;
        let mut digits = 0;
        while let Some(&byte) = content.get(at) {
            match byte {
                b'0'..=b'9' => {
                    value = value.checked_mul(10)?.checked_add(u16::from(byte - b'0'))?;
                    digits += 1;
                    at += 1;
                }
                b'_' => at += 1,
                _ => break,
            }
        }
        if digits == 0 || value > u8::MAX.into() {
            return None;
        }
        if content.get(at..at + 2) == Some(b"u8") {
            at += 2;
        }
        count += 1;
        skip_space_and_comments(content, &mut at)?;
        match content.get(at) {
            Some(b',') => {
                at += 1;
                skip_space_and_comments(content, &mut at)?;
                if content.get(at) == Some(&b']') {
                    return Some((count, at + 1));
                }
            }
            Some(b']') => return Some((count, at + 1)),
            _ => return None,
        }
    }
}

fn skip_space_and_comments(content: &[u8], at: &mut usize) -> Option<()> {
    loop {
        while content.get(*at).is_some_and(u8::is_ascii_whitespace) {
            *at += 1;
        }
        if content.get(*at..*at + 2) == Some(b"//") {
            while content.get(*at).is_some_and(|b| *b != b'\n') {
                *at += 1;
            }
        } else if content.get(*at..*at + 2) == Some(b"/*") {
            *at += 2;
            while content.get(*at..*at + 2) != Some(b"*/") {
                if *at >= content.len() {
                    return None;
                }
                *at += 1;
            }
            *at += 2;
        } else {
            return Some(());
        }
    }
}

/// Longest run of characters that could be hex or base64 payload.
fn longest_encoded_run(content: &[u8]) -> Option<usize> {
    let is_payload = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=');
    content.split(|b| !is_payload(b)).map(<[u8]>::len).max()
}

/// Most hex digits in `\xNN` escapes or `0x` literals with only commas,
/// whitespace or backslashes between them: a byte string or `xxd -i` array,
/// which `longest_encoded_run` sees as many 3- or 4-character runs.
/// shortcut: decimal arrays (`[77, 90, ...]`) still pass, add a literal count if one shows up.
fn longest_hex_literal_run(content: &[u8]) -> usize {
    let (mut i, mut run, mut longest) = (0, 0, 0);
    while i < content.len() {
        match &content[i..] {
            [b'\\' | b'0', b'x' | b'X', rest @ ..] => {
                let len = rest
                    .iter()
                    .take_while(|b| b.is_ascii_hexdigit() || **b == b'_')
                    .count();
                run += rest[..len].iter().filter(|b| b.is_ascii_hexdigit()).count();
                longest = longest.max(run);
                // Skip a type suffix such as `u8` or `u32`.
                let suffix = rest[len..]
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric())
                    .count();
                i += 2 + len + suffix;
            }
            [b, ..] if matches!(b, b',' | b'\\') || b.is_ascii_whitespace() => i += 1,
            _ => {
                run = 0;
                i += 1;
            }
        }
    }
    longest
}

#[cfg(test)]
mod tests {
    use super::{check, read_file, walk_files};

    /// Enforces the policy wherever tests run, even in clones without the hook.
    #[test]
    fn repository_passes_policy() {
        super::run(&crate::workspace_root(), false).unwrap();
    }

    #[test]
    fn fallback_walk_fails_when_the_root_cannot_be_read() {
        let root = test_root();
        let missing = root.join("missing");
        let error = walk_files(&missing).unwrap_err();
        assert!(error.to_string().contains("walking"));
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn missing_policy_candidate_is_an_error_not_a_silent_skip() {
        let root = test_root();
        let error = read_file(&root, "missing.rs", false).unwrap_err();
        assert!(error.to_string().contains("reading"));
        std::fs::remove_dir(root).unwrap();
    }

    fn test_root() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "victory-policy-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }

    #[test]
    fn accepts_empty_and_structurally_valid_portable_pso_recipe_databases() {
        let mut empty = b"VPSOREC1".to_vec();
        empty.extend_from_slice(&1u32.to_le_bytes());
        empty.extend_from_slice(&0u32.to_le_bytes());
        assert!(check("tests/fixtures/pso/pso_recipes.bin", &empty).is_empty());

        let mut entry = vec![0x5a; 51];
        entry[..16].fill(0x33);
        entry[16] = 1;
        entry[17] = 5;
        entry[50] = 0;
        let digest = blake3::hash(&entry);
        let mut populated = empty;
        populated.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        populated.extend_from_slice(digest.as_bytes());
        populated.extend_from_slice(&entry);
        assert!(check("tests/fixtures/pso/pso_recipes.bin", &populated).is_empty());

        // Preserve legacy no-shader sentinel records used by warm's
        // selection/quarantine bookkeeping; runtime recording never emits them.
        let mut empty_pipeline = vec![0x66; 18];
        empty_pipeline[..16].fill(0x66);
        empty_pipeline[16] = 0;
        empty_pipeline[17] = 0;
        let digest = blake3::hash(&empty_pipeline);
        let mut legacy_compatible = b"VPSOREC1".to_vec();
        legacy_compatible.extend_from_slice(&1u32.to_le_bytes());
        legacy_compatible.extend_from_slice(&0u32.to_le_bytes());
        legacy_compatible.extend_from_slice(&(empty_pipeline.len() as u32).to_le_bytes());
        legacy_compatible.extend_from_slice(digest.as_bytes());
        legacy_compatible.extend_from_slice(&empty_pipeline);
        assert!(check("tests/fixtures/pso/pso_recipes.bin", &legacy_compatible).is_empty());

        let mut graphics_entry = vec![0x44; 16 + 1 + 33 + 1 + 490];
        graphics_entry[..16].fill(0x44);
        graphics_entry[16] = 1;
        graphics_entry[17] = 0;
        graphics_entry[50] = 1;
        graphics_entry[51 + 489] = 0;
        let digest = blake3::hash(&graphics_entry);
        let mut graphics_db = b"VPSOREC1".to_vec();
        graphics_db.extend_from_slice(&1u32.to_le_bytes());
        graphics_db.extend_from_slice(&0u32.to_le_bytes());
        graphics_db.extend_from_slice(&(graphics_entry.len() as u32).to_le_bytes());
        graphics_db.extend_from_slice(digest.as_bytes());
        graphics_db.extend_from_slice(&graphics_entry);
        assert!(check("tests/fixtures/pso/pso_recipes.bin", &graphics_db).is_empty());
        assert!(!check("tests/fixtures/pso/pso_recipes.bin", b"arbitrary binary data").is_empty());
    }

    #[test]
    fn accepts_source() {
        assert!(check("crates/x/src/lib.rs", b"fn main() {}\n").is_empty());
        assert!(check(".gitignore", b"/target/\n").is_empty());
        assert!(check(".githooks/pre-commit", b"#!/bin/sh\n").is_empty());
    }

    #[test]
    fn rejects_target_build_output_even_when_it_is_small_text() {
        let problems = check("target/paths/shaders/catalog.txt", b"0123456789abcdef\\n");
        assert!(problems.iter().any(|p| p.contains("target/")));
    }

    #[test]
    fn rejects_game_like_files() {
        assert!(!check("assets/tex.dds", b"DDS \x7c\0\0\0").is_empty());
        assert!(
            !check("notes.txt", b"MZ\x90\0").is_empty(),
            "magic wins over extension"
        );
        assert!(
            !check("data.bin", b"hello").is_empty(),
            "extension not allowed"
        );
        assert!(
            !check("a.rs", &vec![b'a'; 600 * 1024]).is_empty(),
            "too big"
        );
    }

    #[test]
    fn rejects_data_smuggled_as_a_decimal_byte_array() {
        let values = synthetic(4096).map(|b| b.to_string()).collect::<Vec<_>>().join(", ");
        let src = format!("const DATA: [u8; 4096] = [{values}];");
        assert!(!check("src/data.rs", src.as_bytes()).is_empty());
    }

    #[test]
    fn accepts_small_decimal_constant_arrays() {
        let src = "const TABLE: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];";
        assert!(check("src/table.rs", src.as_bytes()).is_empty());
    }

    #[test]
    fn rejects_non_utf8_and_disallowed_control_bytes() {
        assert!(!check("src/text.rs", &[b'f', b'n', b' ', 0xff]).is_empty());
        assert!(!check("src/text.rs", b"fn main() {\x01}").is_empty());
        assert!(check("src/text.rs", b"fn main() {}\n").is_empty());
    }

    #[test]
    fn rejects_decimal_byte_data_split_across_arrays() {
        let values = synthetic(200).map(|b| b.to_string()).collect::<Vec<_>>().join(", ");
        let src = format!("const A: [u8; 200] = [{values}];\nconst B: [u8; 200] = [{values}];");
        assert!(!check("src/data.rs", src.as_bytes()).is_empty());
    }

    #[test]
    fn rejects_data_smuggled_into_text() {
        let blob = format!("const DATA: &str = \"{}\";", "A1".repeat(400));
        assert!(!check("src/blob.rs", blob.as_bytes()).is_empty());
    }

    /// Synthetic bytes, never game data.
    fn synthetic(n: u32) -> impl Iterator<Item = u32> {
        (0..n).map(|i| (i * 37 + 11) % 256)
    }

    #[test]
    fn rejects_data_smuggled_as_an_escaped_byte_string() {
        // 4096 bytes as one unbroken `\xNN` hex run, the shape a byte-string
        // literal of copied data takes.
        let esc: String = synthetic(4096).map(|b| format!("\\x{b:02x}")).collect();
        let src = format!("pub const DATA: &[u8] = b\"{esc}\";\n");
        assert!(
            !check("src/data.rs", src.as_bytes()).is_empty(),
            "{} bytes of \\x-escaped hex passed",
            src.len()
        );
    }

    #[test]
    fn rejects_data_smuggled_as_a_hex_byte_array() {
        // `xxd -i` style: 4096 bytes as hex literals.
        let lits: Vec<String> = synthetic(4096).map(|b| format!("0x{b:02x}")).collect();
        let src = format!("pub const DATA: [u8; 4096] = [{}];\n", lits.join(", "));
        assert!(
            !check("src/data.rs", src.as_bytes()).is_empty(),
            "{} bytes of hex array passed",
            src.len()
        );
        // A short constant table, like the 16-entry ones in the tree, stays legal.
        let table: Vec<String> = synthetic(16).map(|w| format!("0x{w:08x}_u32")).collect();
        let src = format!(
            "const T: [u32; 16] = [\n    {},\n];\n",
            table.join(",\n    ")
        );
        assert!(check("src/table.rs", src.as_bytes()).is_empty());
    }
}
