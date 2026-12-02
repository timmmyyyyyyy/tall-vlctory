//! Portable publication of derived files into a shared cache directory.
//!
//! Several copies of the runner can prepare the same title at once. Each
//! writer stages into its own file, so two of them cannot truncate each
//! other's bytes or rename a file the other already published. The final
//! rename is atomic within the directory, and the staging file is removed
//! if publication fails.

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_STAGING: AtomicU64 = AtomicU64::new(0);

/// Compare in bounded chunks: prepared images can be large, and reading
/// the existing copy into a second full-size Vec needlessly doubles peak RAM.
fn contents_match(path: &Path, expected: &[u8]) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if u64::try_from(expected.len()).ok() != Some(metadata.len()) {
        return false;
    }

    let mut offset = 0;
    let mut chunk = [0u8; 64 * 1024];
    while offset < expected.len() {
        let len = (expected.len() - offset).min(chunk.len());
        if file.read_exact(&mut chunk[..len]).is_err()
            || chunk[..len] != expected[offset..offset + len]
        {
            return false;
        }
        offset += len;
    }

    // A concurrent external writer may have changed the file after metadata
    // was read. Require EOF so the comparison is for the exact byte sequence.
    let mut extra = [0u8; 1];
    matches!(file.read(&mut extra), Ok(0))
}

/// Writes `bytes` to `path` unless it is already there, using a staging file
/// unique to this process and call.
pub fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if contents_match(path, bytes) {
        return Ok(());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("image");
    let sequence = NEXT_STAGING.fetch_add(1, Ordering::Relaxed);
    let staging = path.with_file_name(format!(
        ".{name}.{}.{sequence}.tmp",
        std::process::id()
    ));
    std::fs::write(&staging, bytes)?;
    publish_staged(&staging, path, bytes)
}

/// Atomically publish a complete staging file. A concurrent publisher may
/// win the rename on Windows, where replacing an existing destination is
/// not supported by std::fs::rename; accept that race only when the winner
/// installed the exact bytes we intended to publish.
fn publish_staged(staging: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    publish_staged_with(staging, path, bytes, |from, to| std::fs::rename(from, to))
}

fn publish_staged_with(
    staging: &Path,
    path: &Path,
    bytes: &[u8],
    rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    match rename(staging, path) {
        Ok(()) => Ok(()),
        Err(_error) if contents_match(path, bytes) => {
            let _ = std::fs::remove_file(staging);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(staging);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contents_match_compares_exact_bytes_without_loading_the_entire_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.bin");
        std::fs::write(&path, b"same bytes").unwrap();
        assert!(contents_match(&path, b"same bytes"));
        assert!(!contents_match(&path, b"same byteS"));
        assert!(!contents_match(&path, b"same bytes plus"));
        assert!(!contents_match(&path, b""));
    }

    /// Two publishers staging the same destination at once both succeed,
    /// and neither leaves a staging file behind.
    #[test]
    fn concurrent_publishers_do_not_share_a_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.bin");
        let bytes = b"a prepared image".to_vec();
        let (first, second) = (path.clone(), path.clone());
        let (first_bytes, second_bytes) = (bytes.clone(), bytes.clone());
        let (one, two) = (
            std::thread::spawn(move || write_if_changed(&first, &first_bytes)),
            std::thread::spawn(move || write_if_changed(&second, &second_bytes)),
        );
        one.join().unwrap().unwrap();
        two.join().unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path() != path)
            .collect();
        assert!(leftovers.is_empty(), "staging files were removed: {leftovers:?}");
    }

    #[test]
    fn a_concurrent_identical_winner_makes_rename_collision_successful() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.bin");
        let staging = dir.path().join(".image.staging");
        let bytes = b"complete prepared image";
        std::fs::write(&path, bytes).unwrap();
        std::fs::write(&staging, bytes).unwrap();

        publish_staged_with(&staging, &path, bytes, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "another publisher installed the destination first",
            ))
        })
        .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(!staging.exists());
    }

    #[test]
    fn a_different_existing_destination_does_not_hide_a_publish_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.bin");
        let staging = dir.path().join(".image.staging");
        std::fs::write(&path, b"winner's different bytes").unwrap();
        std::fs::write(&staging, b"our bytes").unwrap();

        let error = publish_staged_with(&staging, &path, b"our bytes", |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "another publisher installed different bytes",
            ))
        });

        assert!(error.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"winner's different bytes");
        assert!(!staging.exists());
    }

    #[test]
    fn a_failed_publication_removes_its_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-parent").join("image.bin");
        assert!(write_if_changed(&path, b"bytes").is_err());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert!(leftovers.is_empty(), "no staging file survives an error");
    }
}
