//! XGameSave: the user's game saves, kept on the host under the title's
//! data directory, next to persistent local storage (`runtime::Title::
//! saves`), never in the cache. A provider is a folder per user and
//! service configuration, a container a folder in it.
//!
//! An update is all or nothing, as documented: each one writes a complete
//! new version of the container (`v<N>.new/`, unchanged blobs hard-linked
//! from the previous version), flushed to disk, and one directory rename
//! commits it (`v<N>`); the highest committed version is the container.
//! A crash leaves the old version or the new one, never a mix; leftovers
//! are removed on sight. Deleting a container renames it away first.
//!
//! Names are exact: a version's `manifest` holds the container's name, its
//! display name and the blob names (blob `i` is the file `i`), so case,
//! characters the host forbids, reserved device names and length never
//! reach a file name. A container's folder is its name made safe (and
//! shortened) plus a hash of the exact name, so names differing only in
//! case get different folders. Offline there is no cloud copy, so nothing
//! ever needs a sync.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::xasync::{self, AsyncBlock, E_INVALIDARG};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, text,
};
use super::{storage, xuser};
use crate::runtime;

pub const PROVIDER: Guid = Guid::new(
    0x704c_3f58,
    0xe629,
    0x4cc2,
    [0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2],
);
/// As the title (2026) asks for it; every slot it calls takes
/// the public API's arguments in the same order as under the provider's
/// own id (older titles).
pub const IID_2026: Guid = Guid::new(
    0x1bff_f3af,
    0xf14a,
    0x40a3,
    [0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9],
);

pub static OBJECT: Object = Object::new("game save", &VTABLE);
pub const INTERFACES: &[Interface] =
    &[(PROVIDER, PROVIDER, &OBJECT), (PROVIDER, IID_2026, &OBJECT)];

// The public API's error codes.
pub const INVALID_CONTAINER_NAME: HRESULT = 0x8083_0001_u32 as i32;
pub const NO_ACCESS: HRESULT = 0x8083_0002_u32 as i32;
pub const OUT_OF_LOCAL_STORAGE: HRESULT = 0x8083_0003_u32 as i32;
pub const UPDATE_TOO_BIG: HRESULT = 0x8083_0005_u32 as i32;
pub const QUOTA_EXCEEDED: HRESULT = 0x8083_0006_u32 as i32;
pub const BUFFER_TOO_SMALL: HRESULT = 0x8083_0007_u32 as i32;
pub const BLOB_NOT_FOUND: HRESULT = 0x8083_0008_u32 as i32;

/// Per user and title, as documented.
const QUOTA: u64 = 256 << 20;
/// What one update may write in all, as documented.
const MAX_UPDATE: usize = 16 << 20;

/// The public XGameSave limit applies to each blob as well as to the
/// aggregate update (GS_MAX_BLOB_SIZE).
fn checked_blob_size(size: u64) -> Result<u32, HRESULT> {
    if size > MAX_UPDATE as u64 {
        return Err(UPDATE_TOO_BIG);
    }
    u32::try_from(size).map_err(|_| UPDATE_TOO_BIG)
}

const MANIFEST: &str = "manifest";
/// Readable part of a container's folder name, at most.
const READABLE: usize = 100;

/// Every save operation, so none sees another's half-made version.
static SAVES: Mutex<()> = Mutex::new(());

fn saves_lock() -> std::sync::MutexGuard<'static, ()> {
    SAVES.lock().unwrap_or_else(|e| e.into_inner())
}

/// `name` as a file name: letters, digits, `-` and `_` stay, every other
/// byte becomes `%XX`. The result never contains a dot.
fn file_name(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The name behind a file name from [`file_name`]; `None` for other files.
fn decode(file: &str) -> Option<String> {
    if file.contains('.') {
        return None;
    }
    let mut out = Vec::new();
    let mut bytes = file.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

/// The container's folder: its name made safe, cut short, then `~` and a
/// hash of the exact name (64-bit FNV-1a, stable across builds).
fn container_dir(root: &Path, name: &str) -> PathBuf {
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    let mut readable = file_name(name);
    readable.truncate(READABLE); // ASCII only
    root.join(format!("{readable}~{hash:016x}"))
}

/// Documented: the path part (up to the last `/`) letters, digits, `_` and
/// `/`; the file part letters, digits, `_`, `.` and `-`, not empty, not
/// ending in `.`, no `..`; 256 characters at most.
fn valid_container(name: &str) -> bool {
    let (path, file) = name.rsplit_once('/').unwrap_or(("", name));
    name.len() <= 256
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
        && !file.is_empty()
        && !file.ends_with('.')
        && !file.contains("..")
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A committed version of a container.
struct Version {
    dir: PathBuf,
    /// The highest version number any entry in the container's folder
    /// carries, readable or not; the next commit goes above it.
    highest: u64,
    name: String,
    display: String,
    /// Blob names; blob `i` is the file `i`.
    blobs: Vec<String>,
}

impl Version {
    fn blob(&self, i: usize) -> PathBuf {
        self.dir.join(i.to_string())
    }

    fn sizes(&self) -> std::io::Result<Vec<(String, u64)>> {
        let mut sizes = Vec::new();
        sizes
            .try_reserve_exact(self.blobs.len())
            .map_err(out_of_memory)?;
        for (i, name) in self.blobs.iter().enumerate() {
            let path = self.blob(i);
            let metadata = std::fs::symlink_metadata(&path)?;
            if !metadata.file_type().is_file() || is_reparse_point(&metadata) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("save blob is not a regular file: {}", path.display()),
                ));
            }
            let size = metadata.len();
            if size > MAX_UPDATE as u64 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("save blob exceeds the 16 MiB XGameSave limit: {}", path.display()),
                ));
            }
            let mut owned_name = String::new();
            owned_name.try_reserve_exact(name.len()).map_err(out_of_memory)?;
            owned_name.push_str(name);
            sizes.push((owned_name, size));
        }
        Ok(sizes)
    }
}

/// Blob files are data owned by this save container. Never follow a link or
/// another reparse point outside the version directory when reading or
/// accounting for their size.
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Convert allocation failures in on-disk save parsing/writing into an I/O
/// error so callers can report NO_ACCESS instead of aborting the process.
fn out_of_memory(error: std::collections::TryReserveError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::OutOfMemory, error)
}

/// The encoded size of one length-prefixed string, rejecting values which
/// cannot be represented by the manifest's u32 length field.
fn manifest_field_size(bytes: u64) -> std::io::Result<usize> {
    u32::try_from(bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "game save manifest string exceeds its u32 length field",
        )
    })?;
    let bytes = usize::try_from(bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "game save manifest string does not fit the host address space",
        )
    })?;
    bytes.checked_add(4).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "game save manifest size overflow",
        )
    })
}

/// The manifest: length-prefixed strings (u32 LE): container name, display
/// name, then each blob name. Size is checked and reserved before writing.
fn manifest<'a>(
    name: &'a str,
    display: &'a str,
    blobs: impl Iterator<Item = &'a str> + Clone,
) -> std::io::Result<Vec<u8>> {
    let fields = std::iter::once(name)
        .chain(std::iter::once(display))
        .chain(blobs.clone());
    let mut total = 0usize;
    for field in fields {
        let length = u64::try_from(field.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "game save manifest string length conversion failed",
            )
        })?;
        total = total.checked_add(manifest_field_size(length)?).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "game save manifest total size overflow",
            )
        })?;
    }

    let mut out = Vec::new();
    out.try_reserve_exact(total).map_err(out_of_memory)?;
    let fields = std::iter::once(name)
        .chain(std::iter::once(display))
        .chain(blobs);
    for field in fields {
        let length = u32::try_from(field.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "game save manifest string exceeds its u32 length field",
            )
        })?;
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(field.as_bytes());
    }
    Ok(out)
}

/// Malformed manifests are ignored as unreadable versions; allocation
/// failures remain distinguishable and are propagated to the caller.
fn parse_manifest(bytes: &[u8]) -> std::io::Result<Option<Vec<String>>> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let Some((encoded_len, tail)) = rest.split_first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_le_bytes(*encoded_len) as usize;
        let Some(encoded) = tail.get(..len) else {
            return Ok(None);
        };
        let Ok(value) = std::str::from_utf8(encoded) else {
            return Ok(None);
        };
        out.try_reserve(1).map_err(out_of_memory)?;
        let mut owned = String::new();
        owned.try_reserve_exact(value.len()).map_err(out_of_memory)?;
        owned.push_str(value);
        out.push(owned);
        rest = &tail[len..];
    }
    Ok((out.len() >= 2).then_some(out))
}

/// The number of a version folder exactly as [`commit`] names it (`v1`,
/// `v2`, ...); `None` for anything else, such as `v01`, `v+1` or `v0`.
fn version_number(file: &str) -> Option<u64> {
    let n = file.strip_prefix('v')?.parse::<u64>().ok()?;
    (n > 0 && format!("v{n}") == file).then_some(n)
}

/// The names in version folder `dir`: container, display, blobs; `None` if
/// its manifest is missing or does not parse.
/// Open a save-owned regular file without following a symbolic link or
/// another reparse point. Validate the opened handle, not just the path:
/// checking metadata and then opening by name would leave a replacement race.
fn open_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(not(windows))]
    let path_metadata = std::fs::symlink_metadata(path)?;

    #[cfg(not(windows))]
    if !path_metadata.file_type().is_file() || is_reparse_point(&path_metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("save file is not a regular file: {}", path.display()),
        ));
    }

    let file = {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?
        }
        #[cfg(not(windows))]
        {
            std::fs::File::open(path)?
        }
    };

    let opened = file.metadata()?;
    if !opened.is_file() || is_reparse_point(&opened) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("save file is not a regular file: {}", path.display()),
        ));
    }

    // On Unix, compare the lstat result with the opened handle as an
    // additional guard against a path being replaced between the two calls.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if path_metadata.dev() != opened.dev() || path_metadata.ino() != opened.ino() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("save file changed while being opened: {}", path.display()),
            ));
        }
    }

    Ok(file)
}

fn read_regular_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = open_regular_file(path)?;
    let size = usize::try_from(file.metadata()?.len()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "game save file size does not fit the host address space",
        )
    })?;
    let reserve = size.checked_add(1).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "game save file size overflow",
        )
    })?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(reserve).map_err(out_of_memory)?;
    let limit = u64::try_from(reserve).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "game save read limit does not fit u64",
        )
    })?;
    let mut bounded = file.take(limit);
    bounded.read_to_end(&mut bytes)?;
    if bytes.len() != size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "game save file changed while being read",
        ));
    }
    Ok(bytes)
}

/// The names in version folder `dir`: container, display, blobs; `None` if
/// its manifest is missing or does not parse.
fn load(dir: &Path) -> std::io::Result<Option<(String, String, Vec<String>)>> {
    let bytes = match read_regular_file(&dir.join(MANIFEST)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(mut names) = parse_manifest(&bytes)? else {
        return Ok(None);
    };
    let blobs = names.split_off(2);
    let [name, display] = <[String; 2]>::try_from(names).expect("two names, checked by the parser");
    Ok(Some((name, display, blobs)))
}

/// The container's newest readable committed version, if any. Removes what
/// a crash left: unfinished versions, and versions older than that one.
/// An unreadable newer folder (a stray, or a broken manifest) is neither
/// taken nor removed, and never costs the version below it.
fn current(dir: &Path) -> std::io::Result<Option<Version>> {
    // Container paths are derived from a hash, but the save root is still
    // writable local data. Never let a directory symlink/junction redirect
    // manifest reads, cleanup, or a new-version commit outside that root.
    let metadata = std::fs::symlink_metadata(dir)?;
    if !metadata.is_dir() || is_reparse_point(&metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("save container is not a real directory: {}", dir.display()),
        ));
    }

    let mut committed = Vec::new();
    let mut highest = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file = entry.file_name();
        let file = file.to_string_lossy();
        let path = entry.path();
        let number = version_number(&file);
        if let Some(number) = number {
            // Even an invalid entry reserves its canonical version number.
            highest = highest.max(number);
        }
        // file_type() does not follow symbolic links, but Windows junctions
        // and other reparse points can still report directory attributes.
        // Inspect the entry itself before deleting or traversing it.
        let metadata = std::fs::symlink_metadata(&path)?;
        if is_reparse_point(&metadata) {
            continue;
        }
        if file.ends_with(".new") {
            if metadata.is_dir() {
                std::fs::remove_dir_all(path)?;
            }
        } else if let Some(n) = number
            && metadata.is_dir()
        {
            committed.try_reserve(1).map_err(out_of_memory)?;
            committed.push(n);
        }
    }
    committed.sort_unstable_by(|a, b| b.cmp(a));
    if committed.is_empty() {
        return Ok(None);
    }
    for (at, &number) in committed.iter().enumerate() {
        let version = dir.join(format!("v{number}"));
        let Some((name, display, blobs)) = load(&version)? else {
            continue;
        };
        for old in &committed[at + 1..] {
            std::fs::remove_dir_all(dir.join(format!("v{old}")))?;
        }
        return Ok(Some(Version {
            dir: version,
            highest,
            name,
            display,
            blobs,
        }));
    }
    // Versions exist but none reads: keep them all, and refuse.
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "no save version has a readable manifest",
    ))
}

/// The version of container `name` in `dir`; none for a missing container
/// or another name that hashes alike.
fn current_named(dir: &Path, name: &str) -> std::io::Result<Option<Version>> {
    match current(dir) {
        Ok(v) => Ok(v.filter(|v| v.name == name)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Where a crash test stops the process (test builds only).
fn step() {
    #[cfg(test)]
    tests::crash_point();
}

/// A blob of a new version: new data, or the previous version's file.
enum Source<'a> {
    Data(&'a [u8]),
    Kept(PathBuf),
    /// A legacy file that must be copied through a validated open handle.
    Streamed(&'a Path),
}

/// Writes version `number` of the container in `dir` and commits it.
fn commit(
    dir: &Path,
    number: u64,
    name: &str,
    display: &str,
    blobs: &[(&str, Source<'_>)],
) -> std::io::Result<()> {
    let staged = dir.join(format!("v{number}.new"));
    if staged.exists() {
        std::fs::remove_dir_all(&staged)?;
    }
    std::fs::create_dir_all(&staged)?;
    let write = |path: PathBuf, data: &[u8]| -> std::io::Result<()> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(data)?;
        file.sync_all()
    };
    for (i, (_, source)) in blobs.iter().enumerate() {
        let path = staged.join(i.to_string());
        match source {
            Source::Data(data) => write(path, data)?,
            // Files are never changed in place, so sharing one is safe.
            Source::Kept(from) => {
                if std::fs::hard_link(from, &path).is_err() {
                    // Hard-link limits are platform-specific. Fall back to a
                    // bounded-memory copy rather than reading an entire save
                    // blob into a temporary Vec before writing it.
                    let mut source = open_regular_file(from)?;
                    let mut destination = std::fs::File::create(path)?;
                    std::io::copy(&mut source, &mut destination)?;
                    destination.sync_all()?;
                }
            }
            Source::Streamed(from) => {
                // Legacy migration validates the opened file handle instead
                // of hard-linking a path that could be swapped for a reparse
                // point after the directory scan.
                let mut source = open_regular_file(from)?;
                let mut destination = std::fs::File::create(path)?;
                std::io::copy(&mut source, &mut destination)?;
                destination.sync_all()?;
            }
        }
        step();
    }
    let encoded = manifest(name, display, blobs.iter().map(|(n, _)| *n))?;
    write(staged.join(MANIFEST), &encoded)?;
    step();
    std::fs::rename(&staged, dir.join(format!("v{number}")))?;
    step();
    Ok(())
}

/// The containers under a provider's root, by exact name; containers in
/// the old one-file-per-blob layout are converted first.
fn containers(root: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        // Junctions and other reparse points can carry the directory
        // attribute on Windows. Check the entry itself before either
        // traversing a legacy container or cleaning a leftover `.gone`.
        let metadata = std::fs::symlink_metadata(&path)?;
        if !metadata.is_dir() || is_reparse_point(&metadata) {
            continue;
        }
        let file = entry.file_name().to_string_lossy().into_owned();
        if file.ends_with(".gone") {
            std::fs::remove_dir_all(&path)?;
        } else if file.contains('~') {
            if let Some(version) = current(&path)? {
                out.try_reserve(1).map_err(out_of_memory)?;
                out.push((version.name, path));
            }
        } else if let Some(name) = decode(&file)
            && let Some(dir) = migrate(root, &name, &path)?
        {
            out.try_reserve(1).map_err(out_of_memory)?;
            out.push((name, dir));
        }
    }
    out.sort();
    Ok(out)
}

/// Moves a container of the old layout (blob files named by encoded name,
/// a `.display` file) into a committed version, then removes it.
fn migrate(root: &Path, name: &str, old: &Path) -> std::io::Result<Option<PathBuf>> {
    let dir = container_dir(root, name);
    // A crash may have completed the new layout's commit but not removed the
    // old directory. Preserve that idempotent recovery path.
    let done = current_named(&dir, name)?.is_some();
    if !done {
        let display = match read_regular_file(&old.join(".display")) {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let mut blobs = Vec::new();
        for entry in std::fs::read_dir(old)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if !metadata.file_type().is_file() || is_reparse_point(&metadata) {
                continue;
            }
            let Some(blob) = entry.file_name().to_str().and_then(decode) else {
                continue;
            };
            if metadata.len() > MAX_UPDATE as u64 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "legacy save blob exceeds the 16 MiB XGameSave limit: {}",
                        path.display()
                    ),
                ));
            }
            // Retain paths here. commit() reads them through validated
            // handles after the directory scan.
            blobs.try_reserve(1).map_err(out_of_memory)?;
            blobs.push((blob, path));
        }
        blobs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut sources = Vec::new();
        sources.try_reserve_exact(blobs.len()).map_err(out_of_memory)?;
        for (blob, path) in &blobs {
            sources.push((blob.as_str(), Source::Streamed(path.as_path())));
        }
        commit(&dir, 1, name, &display, &sources)?;
    }
    std::fs::remove_dir_all(old)?;
    tracing::info!(container = name, "game save moved to the versioned layout");
    Ok(Some(dir))
}

fn used_bytes(root: &Path) -> std::io::Result<u64> {
    let mut used = 0u64;
    for (name, dir) in containers(root)? {
        let Some(version) = current_named(&dir, &name)? else {
            continue;
        };
        for (_, size) in version.sizes()? {
            used = used.checked_add(size).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "game save byte count overflow",
                )
            })?;
        }
    }
    Ok(used)
}

struct Provider {
    root: PathBuf,
}
struct Container {
    name: String,
    dir: PathBuf,
}
struct Update {
    name: String,
    dir: PathBuf,
    display: Option<String>,
    /// One pending write (`Some`) or deletion (`None`) per blob name.
    changes: HashMap<String, Option<Vec<u8>>>,
    /// Total bytes in pending writes, excluding deletions.
    staged_bytes: usize,
}

/// A handle we gave out.
fn get<'a, T>(handle: *const T) -> Option<&'a T> {
    // SAFETY: handles are boxes we created and the title has not closed.
    unsafe { handle.as_ref() }
}
fn give<T>(value: T) -> *mut T {
    Box::into_raw(Box::new(value))
}
fn take<T>(handle: *mut T) {
    if !handle.is_null() {
        // SAFETY: as in `get`; closing ends the handle.
        drop(unsafe { Box::from_raw(handle) });
    }
}

impl Provider {
    /// The provider for the only user and `config` (the service
    /// configuration id), under `saves`. An empty id names no
    /// configuration, like none: as a folder name it would be the user's
    /// folder itself, where the other configurations' folders are.
    fn open(saves: &Path, config: Option<&str>) -> Result<Provider, HRESULT> {
        let config = config.filter(|c| !c.is_empty()).unwrap_or("default");
        let root = saves
            .join(format!("{:016X}", xuser::XUID))
            .join(file_name(config));
        std::fs::create_dir_all(&root).map_err(|_| NO_ACCESS)?;
        let _saves = saves_lock();
        containers(&root).map_err(|error| io_error(&root, &error))?; // migrate old containers
        Ok(Provider { root })
    }

    fn remaining(&self) -> Result<u64, HRESULT> {
        let _saves = saves_lock();
        remaining(&self.root).map_err(|error| io_error(&self.root, &error))
    }

    fn container(&self, name: &str) -> Container {
        Container {
            name: name.to_owned(),
            dir: container_dir(&self.root, name),
        }
    }
}

/// Quota left under a provider's root, or less if the host disk is fuller.
fn remaining(root: &Path) -> std::io::Result<u64> {
    Ok(QUOTA
        .saturating_sub(used_bytes(root)?)
        .min(storage::disk_free(root)))
}

/// Why an update writing `written` bytes, `replaced` of them over blobs it
/// replaces, does not fit: past the per-user quota (`used` bytes kept), or
/// past the host disk's `free` bytes, which is not the user's quota (the
/// new version is written before the old one goes, so nothing it replaces
/// counts there).
fn no_room(written: u64, replaced: u64, used: u64, free: u64) -> Option<HRESULT> {
    // Replaced bytes must belong to the existing quota-accounted data. A
    // corrupt or overflowing size must never expand the available quota.
    if used > QUOTA || replaced > used {
        return Some(QUOTA_EXCEEDED);
    }
    let available = QUOTA - used + replaced;
    if written > available {
        Some(QUOTA_EXCEEDED)
    } else if written > free {
        Some(OUT_OF_LOCAL_STORAGE)
    } else {
        None
    }
}

fn io_error(dir: &Path, e: &std::io::Error) -> HRESULT {
    tracing::warn!(dir = %dir.display(), %e, "game save");
    if e.kind() == std::io::ErrorKind::StorageFull {
        OUT_OF_LOCAL_STORAGE
    } else {
        NO_ACCESS
    }
}

impl Update {
    /// Applies the update as one new version of the container.
    fn submit(&self) -> HRESULT {
        let _saves = saves_lock();
        let current = match current(&self.dir) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return io_error(&self.dir, &e),
        };
        if current.as_ref().is_some_and(|v| v.name != self.name) {
            // Another container's name hashes alike: never mix the two.
            return NO_ACCESS;
        }
        // Retain unchanged blobs with one hash lookup per name, then add
        // the staged writes. The previous caller-by-caller retain loop was
        // quadratic in the number of existing and changed blobs.
        let retained = current.as_ref().map_or(0, |version| {
            version
                .blobs
                .iter()
                .filter(|name| !self.changes.contains_key(name.as_str()))
                .count()
        });
        let added = self.changes.values().filter(|data| data.is_some()).count();
        let Some(capacity) = retained.checked_add(added) else {
            return E_OUTOFMEMORY;
        };
        let mut blobs: Vec<(&str, Source<'_>)> = Vec::new();
        if blobs.try_reserve_exact(capacity).is_err() {
            return E_OUTOFMEMORY;
        }
        if let Some(version) = current.as_ref() {
            for (index, name) in version.blobs.iter().enumerate() {
                if !self.changes.contains_key(name.as_str()) {
                    blobs.push((name.as_str(), Source::Kept(version.blob(index))));
                }
            }
        }
        for (name, data) in &self.changes {
            if let Some(data) = data {
                blobs.push((name.as_str(), Source::Data(data)));
            }
        }
        blobs.sort_by(|a, b| a.0.cmp(b.0));
        let written = self.staged_bytes;
        if written > MAX_UPDATE {
            return UPDATE_TOO_BIG;
        }
        let replaced = if let Some(version) = &current {
            let sizes = match version.sizes() {
                Ok(sizes) => sizes,
                Err(error) => return io_error(&version.dir, &error),
            };
            let mut replaced = 0u64;
            for (_, size) in sizes
                .iter()
                .filter(|(name, _)| self.changes.contains_key(name.as_str()))
            {
                let Some(total) = replaced.checked_add(*size) else {
                    return io_error(
                        &version.dir,
                        &std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "replaced game save byte count overflow",
                        ),
                    );
                };
                replaced = total;
            }
            replaced
        } else {
            0
        };
        let root = self.dir.parent().unwrap_or(&self.dir);
        let free = storage::disk_free(root);
        let used = match used_bytes(root) {
            Ok(used) => used,
            Err(error) => return io_error(root, &error),
        };
        if let Some(hr) = no_room(written as u64, replaced, used, free) {
            return hr;
        }
        let display = self.display.as_deref();
        let display = display.or(current.as_ref().map(|v| v.display.as_str()));
        let number = match current.as_ref().map(|v| v.highest) {
            Some(highest) => match highest.checked_add(1) {
                Some(number) => number,
                None => {
                    return io_error(
                        &self.dir,
                        &std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "game save version number overflow",
                        ),
                    );
                }
            },
            None => 1,
        };
        if let Err(e) = commit(&self.dir, number, &self.name, display.unwrap_or(""), &blobs) {
            return io_error(&self.dir, &e);
        }
        // The old version is garbage now; a crash here leaves it for later.
        if let Some(old) = &current {
            let _ = std::fs::remove_dir_all(&old.dir);
            step();
        }
        S_OK
    }
}

/// Deletes a container: renamed away (one step), then removed.
fn delete(root: &Path, name: &str) -> HRESULT {
    let _saves = saves_lock();
    let dir = container_dir(root, name);
    match current_named(&dir, name) {
        Ok(Some(_)) => {}
        Ok(None) => return S_OK,
        Err(e) => return io_error(&dir, &e),
    }
    let gone = dir.with_extension("gone");
    let _ = std::fs::remove_dir_all(&gone);
    step();
    if let Err(e) = std::fs::rename(&dir, &gone) {
        return io_error(&dir, &e);
    }
    step();
    let _ = std::fs::remove_dir_all(&gone);
    S_OK
}

/// Reads the named blobs (all of them for `None`) of a container.
#[cfg(test)]
fn read(c: &Container, names: Option<Vec<String>>) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let _saves = saves_lock();
    let version = current_named(&c.dir, &c.name)
        .map_err(|error| io_error(&c.dir, &error))?
        .ok_or(BLOB_NOT_FOUND)?;
    let names = names.unwrap_or_else(|| version.blobs.clone());
    names
        .into_iter()
        .map(|name| {
            let index = version.blobs.iter().position(|blob| *blob == name).ok_or(BLOB_NOT_FOUND)?;
            let mut file = open_regular_file(&version.blob(index))
                .map_err(|error| io_error(&c.dir, &error))?;
            let mut data = Vec::new();
            file.read_to_end(&mut data).map_err(|error| io_error(&c.dir, &error))?;
            Ok((name, data))
        })
        .collect()
}

/// One blob as the public API lays it out: name, size, data.
const BLOB: usize = 24;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

struct ReadEntry {
    name: String,
    path: PathBuf,
    size: usize,
    size_u32: u32,
}

/// Builds the title's contiguous result layout directly from the saved files.
/// The caller's capacity is checked before any blob contents are read; only
/// the final layout buffer is allocated, avoiding a second full copy of the
/// entire save payload.
fn read_layout(
    container: &Container,
    names: Option<Vec<String>>,
    base: usize,
    capacity: Option<usize>,
) -> Result<(Vec<u8>, u32), HRESULT> {
    let _saves = saves_lock();
    let version = current_named(&container.dir, &container.name)
        .map_err(|error| io_error(&container.dir, &error))?
        .ok_or(BLOB_NOT_FOUND)?;
    let names = names.unwrap_or_else(|| version.blobs.clone());
    let count = u32::try_from(names.len()).map_err(|_| UPDATE_TOO_BIG)?;

    let mut entries = Vec::new();
    entries.try_reserve_exact(names.len()).map_err(|_| E_OUTOFMEMORY)?;
    let mut total = names.len().checked_mul(BLOB).ok_or(UPDATE_TOO_BIG)?;
    for name in names {
        let index = version.blobs.iter().position(|blob| *blob == name).ok_or(BLOB_NOT_FOUND)?;
        let path = version.blob(index);
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|error| io_error(&version.dir, &error))?;
        if !metadata.file_type().is_file() || is_reparse_point(&metadata) {
            return Err(NO_ACCESS);
        }
        let size_u32 = checked_blob_size(metadata.len())?;
        let size = usize::try_from(u64::from(size_u32)).map_err(|_| UPDATE_TOO_BIG)?;
        total = total
            .checked_add(name.len())
            .and_then(|bytes| bytes.checked_add(1))
            .and_then(|bytes| bytes.checked_add(size))
            .ok_or(UPDATE_TOO_BIG)?;
        entries.push(ReadEntry { name, path, size, size_u32 });
    }

    if capacity.is_some_and(|capacity| total > capacity) {
        return Err(BUFFER_TOO_SMALL);
    }
    base.checked_add(total).ok_or(E_INVALIDARG)?;

    let mut out = Vec::new();
    out.try_reserve_exact(total).map_err(|_| E_OUTOFMEMORY)?;
    out.resize(total, 0);

    let mut cursor = entries.len() * BLOB;
    for (index, entry) in entries.iter().enumerate() {
        let name_at = base.checked_add(cursor).ok_or(E_INVALIDARG)?;
        let name_end = cursor.checked_add(entry.name.len()).ok_or(UPDATE_TOO_BIG)?;
        out[cursor..name_end].copy_from_slice(entry.name.as_bytes());
        cursor = name_end;
        out[cursor] = 0;
        cursor += 1;

        let data_at = base.checked_add(cursor).ok_or(E_INVALIDARG)?;
        let data_end = cursor.checked_add(entry.size).ok_or(UPDATE_TOO_BIG)?;
        let mut file = open_regular_file(&entry.path)
            .map_err(|error| io_error(&version.dir, &error))?;
        if file
            .metadata()
            .map_err(|error| io_error(&version.dir, &error))?
            .len()
            != entry.size as u64
        {
            return Err(io_error(
                &version.dir,
                &std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "game save blob changed before being read",
                ),
            ));
        }
        file.read_exact(&mut out[cursor..data_end])
            .map_err(|error| io_error(&version.dir, &error))?;
        if file
            .metadata()
            .map_err(|error| io_error(&version.dir, &error))?
            .len()
            != entry.size as u64
        {
            return Err(io_error(
                &version.dir,
                &std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "game save blob changed while being read",
                ),
            ));
        }
        cursor = data_end;

        let start = index * BLOB;
        out[start..start + 8].copy_from_slice(&name_at.to_le_bytes());
        out[start + 8..start + 12].copy_from_slice(&entry.size_u32.to_le_bytes());
        out[start + 16..start + 24].copy_from_slice(&data_at.to_le_bytes());
    }
    debug_assert_eq!(cursor, total);
    Ok((out, count))
}

/// A title string copied with fallible allocation. Invalid UTF-8 is
/// replaced just as the shared runtime string helper does.
fn fallible_text(s: *const c_char) -> Result<Option<String>, HRESULT> {
    if s.is_null() {
        return Ok(None);
    }
    // SAFETY: the title passes a NUL-terminated string or null.
    let mut remaining = unsafe { CStr::from_ptr(s) }.to_bytes();
    let mut out = String::new();
    out.try_reserve_exact(remaining.len())
        .map_err(|_| E_OUTOFMEMORY)?;
    while !remaining.is_empty() {
        match std::str::from_utf8(remaining) {
            Ok(valid) => {
                out.try_reserve(valid.len()).map_err(|_| E_OUTOFMEMORY)?;
                out.push_str(valid);
                break;
            }
            Err(error) => {
                let valid_len = error.valid_up_to();
                let valid = std::str::from_utf8(&remaining[..valid_len])
                    .expect("UTF-8 validator returned a valid prefix");
                out.try_reserve(valid.len()).map_err(|_| E_OUTOFMEMORY)?;
                out.push_str(valid);
                out.try_reserve('\u{FFFD}'.len_utf8())
                    .map_err(|_| E_OUTOFMEMORY)?;
                out.push('\u{FFFD}');
                let invalid_len = error
                    .error_len()
                    .unwrap_or(remaining.len() - valid_len);
                remaining = &remaining[valid_len + invalid_len..];
            }
        }
    }
    Ok(Some(out))
}

fn reserve_names(count: usize) -> Result<Vec<String>, HRESULT> {
    let mut names = Vec::new();
    names.try_reserve_exact(count).map_err(|_| E_OUTOFMEMORY)?;
    Ok(names)
}

/// The names a title passes (`count` strings, or all blobs if null).
fn names(
    names: *const *const c_char,
    count: u32,
) -> Result<Option<Vec<String>>, HRESULT> {
    if names.is_null() {
        return Ok(None);
    }
    let mut out = reserve_names(count as usize)?;
    // SAFETY: the title passes `count` strings.
    let names = unsafe { std::slice::from_raw_parts(names, count as usize) };
    for &name in names {
        out.push(fallible_text(name)?.unwrap_or_default());
    }
    Ok(Some(out))
}

type This = *const Object;
type ContainerCallback = extern "system" fn(*const ContainerInfo, *mut c_void) -> bool;
type BlobCallback = extern "system" fn(*const BlobInfo, *mut c_void) -> bool;

#[repr(C)]
pub struct ContainerInfo {
    pub name: *const c_char,
    pub display_name: *const c_char,
    pub blob_count: u32,
    pub total_size: u64,
    pub last_modified: i64,
    pub needs_sync: bool,
}

#[repr(C)]
pub struct BlobInfo {
    pub name: *const c_char,
    pub size: u32,
}

/// Calls `callback` with the information of each container that passes
/// `keep` until it returns false; never under our lock (it may call us).
fn report(
    root: &Path,
    keep: impl Fn(&str) -> bool,
    context: *mut c_void,
    callback: ContainerCallback,
) -> Result<(), HRESULT> {
    let infos: Vec<(CString, CString, u32, u64, i64)> = {
        let _saves = saves_lock();
        let mut infos = Vec::new();
        for (name, dir) in containers(root).map_err(|error| io_error(root, &error))? {
            if !keep(&name) {
                continue;
            }
            let Some(version) =
                current_named(&dir, &name).map_err(|error| io_error(&dir, &error))?
            else {
                continue;
            };
            let modified = std::fs::metadata(version.dir.join(MANIFEST))
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs() as i64);
            let mut size = 0u64;
            for (_, bytes) in version
                .sizes()
                .map_err(|error| io_error(&version.dir, &error))?
            {
                size = size.checked_add(bytes).ok_or_else(|| {
                    io_error(
                        &version.dir,
                        &std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "reported game save byte count overflow",
                        ),
                    )
                })?;
            }
            let count = u32::try_from(version.blobs.len()).map_err(|_| UPDATE_TOO_BIG)?;
            infos.try_reserve(1).map_err(|_| E_OUTOFMEMORY)?;
            infos.push((
                cstring(&version.name),
                cstring(&version.display),
                count,
                size,
                modified,
            ));
        }
        infos
    };
    for (name, display, blob_count, total_size, last_modified) in &infos {
        let info = ContainerInfo {
            name: name.as_ptr(),
            display_name: display.as_ptr(),
            blob_count: *blob_count,
            total_size: *total_size,
            last_modified: *last_modified,
            needs_sync: false,
        };
        if !callback(&info, context) {
            break;
        }
    }
    Ok(())
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

static INIT: u8 = 0;
static QUOTA_CALL: u8 = 0;
static DELETE: u8 = 0;
static READ: u8 = 0;
static SUBMIT: u8 = 0;

extern "system" fn initialize_async(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    _sync_on_demand: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    let saves = runtime::title().saves();
    let result = if saves.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        Err(NO_ACCESS)
    } else {
        Provider::open(&saves, text(config).as_deref()).map(|p| xasync::bytes(give(p)))
    };
    xasync::finished_with(block, (&raw const INIT).cast(), result)
}
extern "system" fn initialize_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut *mut Provider,
) -> HRESULT {
    xasync::result(block, (&raw const INIT).cast(), out)
}
extern "system" fn close_provider(_: This, provider: *mut Provider) {
    take(provider);
}

extern "system" fn quota_async(
    _: This,
    provider: *const Provider,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = get(provider)
        .ok_or(E_INVALIDARG)
        .and_then(|provider| provider.remaining().map(|bytes| xasync::bytes(bytes as i64)));
    xasync::finished_with(block, (&raw const QUOTA_CALL).cast(), result)
}
extern "system" fn quota_result(_: This, block: *mut AsyncBlock, out: *mut i64) -> HRESULT {
    xasync::result(block, (&raw const QUOTA_CALL).cast(), out)
}

extern "system" fn delete_async(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let hr = match (get(provider), text(name)) {
        (Some(p), Some(name)) if valid_container(&name) => delete(&p.root, &name),
        (Some(_), Some(_)) => INVALID_CONTAINER_NAME,
        _ => E_INVALIDARG,
    };
    xasync::finished(block, (&raw const DELETE).cast(), hr)
}
extern "system" fn delete_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const DELETE).cast(), 0, none, none.cast())
}

/// Reports the container if it exists; a missing one is no error, the
/// callback just does not run.
extern "system" fn container_info(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(name), Some(callback)) = (get(provider), text(name), callback) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    match report(&p.root, |n| n == name, context, callback) {
        Ok(()) => S_OK,
        Err(error) => error,
    }
}

extern "system" fn enumerate_containers(
    _: This,
    provider: *const Provider,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(callback)) = (get(provider), callback) else {
        return E_INVALIDARG;
    };
    match report(&p.root, |_| true, context, callback) {
        Ok(()) => S_OK,
        Err(error) => error,
    }
}

/// The container exists once an update to it is submitted.
extern "system" fn create_container(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    out: *mut *mut Container,
) -> HRESULT {
    let (Some(p), Some(name)) = (get(provider), text(name)) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    put(out, give(p.container(&name)))
}
extern "system" fn close_container(_: This, container: *mut Container) {
    take(container);
}

extern "system" fn enumerate_blobs(
    _: This,
    container: *const Container,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> HRESULT {
    let (Some(c), Some(callback)) = (get(container), callback) else {
        return E_INVALIDARG;
    };
    let prefix = text(prefix).unwrap_or_default();
    let blobs = {
        let _saves = saves_lock();
        let version = match current_named(&c.dir, &c.name) {
            Ok(version) => version,
            Err(error) => return io_error(&c.dir, &error),
        };
        match version {
            Some(version) => match version.sizes() {
                Ok(sizes) => sizes,
                Err(error) => return io_error(&version.dir, &error),
            },
            None => Vec::new(),
        }
    };
    for (name, size) in blobs.into_iter().filter(|(n, _)| n.starts_with(&prefix)) {
        let size = match checked_blob_size(size) {
            Ok(size) => size,
            Err(error) => return error,
        };
        let name = cstring(&name);
        let info = BlobInfo {
            name: name.as_ptr(),
            size,
        };
        if !callback(&info, context) {
            break;
        }
    }
    S_OK
}

extern "system" fn read_blobs(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: *mut u32,
    size: usize,
    out: *mut u8,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    // SAFETY: the title passes its count.
    let wanted = unsafe { count.as_ref() }.copied().unwrap_or(0);
    if out.is_null() {
        return BUFFER_TOO_SMALL;
    }
    let names = match names(blob_names, wanted) {
        Ok(names) => names,
        Err(error) => return error,
    };
    let (bytes, blobs) = match read_layout(c, names, out as usize, Some(size)) {
        Ok(layout) => layout,
        Err(error) => return error,
    };
    // SAFETY: read_layout validated the complete destination range against size.
    unsafe { out.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    put(count, blobs)
}

/// Read at once; the result holds the layout with pointers relative to the
/// title's buffer, fixed up when the title takes it.
extern "system" fn read_async(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = match get(container) {
        Some(c) => names(blob_names, count)
            .and_then(|names| read_layout(c, names, 0, None).map(|(layout, _)| layout)),
        None => Err(E_INVALIDARG),
    };
    xasync::finished_with(block, (&raw const READ).cast(), result)
}
extern "system" fn read_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    out: *mut u8,
    count: *mut u32,
) -> HRESULT {
    let mut used = 0;
    let hr = xasync::XAsyncGetResult(block, (&raw const READ).cast(), size, out.cast(), &mut used);
    // The documented error for a small buffer; the result stays for a
    // retry with a larger one.
    if hr == xasync::E_NOT_SUFFICIENT_BUFFER {
        return BUFFER_TOO_SMALL;
    }
    if hr < 0 {
        return hr;
    }
    // The first name follows the blob array, so its offset gives the count.
    let blobs = if used == 0 {
        0
    } else {
        // SAFETY: the result holds at least one blob entry.
        unsafe { out.cast::<usize>().read_unaligned() / BLOB }
    };
    for i in 0..blobs {
        for field in [0, 16] {
            // SAFETY: within the blob array just written.
            unsafe {
                let p = out.add(i * BLOB + field).cast::<usize>();
                p.write_unaligned(p.read_unaligned() + out as usize);
            }
        }
    }
    put(count, blobs as u32)
}

extern "system" fn create_update(
    _: This,
    container: *const Container,
    display: *const c_char,
    out: *mut *mut Update,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    put(
        out,
        give(Update {
            name: c.name.clone(),
            dir: c.dir.clone(),
            display: text(display),
            changes: HashMap::new(),
            staged_bytes: 0,
        }),
    )
}
extern "system" fn close_update(_: This, update: *mut Update) {
    take(update);
}

extern "system" fn write_blob(
    _: This,
    update: *mut Update,
    name: *const c_char,
    data: *const u8,
    size: usize,
) -> HRESULT {
    // SAFETY: a handle we gave out; the title does not use it concurrently.
    let (Some(update), Some(name)) = (unsafe { update.as_mut() }, text(name)) else {
        return E_INVALIDARG;
    };
    if name.is_empty() || (data.is_null() && size > 0) {
        return E_INVALIDARG;
    }
    // Account for a replacement before copying its bytes. The running
    // total and keyed update map make this independent of the number of
    // other blobs already staged.
    if staged_after(update, &name, size).is_none_or(|bytes| bytes > MAX_UPDATE) {
        return UPDATE_TOO_BIG;
    }
    let data = match copy_blob_data(data, size) {
        Ok(data) => data,
        Err(error) => return error,
    };
    set_change(update, name, Some(data)).map_or_else(|error| error, |_| S_OK)
}

/// Copy a title-owned blob into update staging without allowing allocation
/// failure to abort the process.
fn copy_blob_data(data: *const u8, size: usize) -> Result<Vec<u8>, HRESULT> {
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut copy = Vec::new();
    copy.try_reserve_exact(size).map_err(|_| E_OUTOFMEMORY)?;
    // SAFETY: the caller validates that the title provided `size` bytes.
    copy.extend_from_slice(unsafe { std::slice::from_raw_parts(data, size) });
    Ok(copy)
}

extern "system" fn delete_blob(_: This, update: *mut Update, name: *const c_char) -> HRESULT {
    // SAFETY: as in `write_blob`.
    match (unsafe { update.as_mut() }, text(name)) {
        (Some(update), Some(name)) if !name.is_empty() => {
            set_change(update, name, None).map_or_else(|error| error, |_| S_OK)
        }
        _ => E_INVALIDARG,
    }
}

/// Pending write bytes after replacing (or deleting) `name`.
fn staged_after(update: &Update, name: &str, new_bytes: usize) -> Option<usize> {
    let previous = update
        .changes
        .get(name)
        .and_then(Option::as_ref)
        .map_or(0, Vec::len);
    update.staged_bytes.checked_sub(previous)?.checked_add(new_bytes)
}

/// Keeps one pending operation per blob name. HashMap lookup avoids a linear
/// scan on every title call; replacing an entry also releases its old buffer.
fn set_change(update: &mut Update, name: String, data: Option<Vec<u8>>) -> Result<(), HRESULT> {
    let new_bytes = data.as_ref().map_or(0, Vec::len);
    let staged = staged_after(update, &name, new_bytes).ok_or(UPDATE_TOO_BIG)?;
    if staged > MAX_UPDATE {
        return Err(UPDATE_TOO_BIG);
    }
    if !update.changes.contains_key(&name) {
        update.changes.try_reserve(1).map_err(|_| E_OUTOFMEMORY)?;
    }
    update.changes.insert(name, data);
    update.staged_bytes = staged;
    Ok(())
}

extern "system" fn submit_async(_: This, update: *const Update, block: *mut AsyncBlock) -> HRESULT {
    let hr = get(update).map_or(E_INVALIDARG, Update::submit);
    xasync::finished(block, (&raw const SUBMIT).cast(), hr)
}
extern "system" fn submit_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const SUBMIT).cast(), 0, none, none.cast())
}

static VTABLE: Methods<30> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),         // 0x18 initialize (blocking)
    initialize_async as *const (),     // 0x20
    initialize_result as *const (),    // 0x28
    close_provider as *const (),       // 0x30
    missing::<7> as *const (),         // 0x38 remaining quota (blocking)
    quota_async as *const (),          // 0x40
    quota_result as *const (),         // 0x48
    missing::<10> as *const (),        // 0x50 delete (blocking)
    delete_async as *const (),         // 0x58
    delete_result as *const (),        // 0x60
    container_info as *const (),       // 0x68
    enumerate_containers as *const (), // 0x70
    missing::<15> as *const (),        // 0x78 by name prefix
    create_container as *const (),     // 0x80
    close_container as *const (),      // 0x88
    missing::<18> as *const (),        // 0x90 all blob info
    enumerate_blobs as *const (),      // 0x98 by name prefix
    read_blobs as *const (),           // 0xa0
    read_async as *const (),           // 0xa8
    read_result as *const (),          // 0xb0
    create_update as *const (),        // 0xb8
    close_update as *const (),         // 0xc0
    write_blob as *const (),           // 0xc8
    delete_blob as *const (),          // 0xd0
    missing::<27> as *const (),        // 0xd8 submit (blocking)
    submit_async as *const (),         // 0xe0
    submit_result as *const (),        // 0xe8
]);

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::modules::xgameruntime::method;

    #[test]
    fn fallible_text_preserves_lossy_utf8_and_null_strings() {
        assert_eq!(fallible_text(std::ptr::null()).unwrap(), None);
        let valid = CString::new("slot-ä").unwrap();
        assert_eq!(
            fallible_text(valid.as_ptr()).unwrap().as_deref(),
            Some("slot-ä")
        );
        let invalid = [b'a' as c_char, 0xffu8 as c_char, 0];
        assert_eq!(
            fallible_text(invalid.as_ptr()).unwrap().as_deref(),
            Some("a\u{FFFD}")
        );
    }

    #[test]
    fn names_reservation_rejects_capacity_overflow() {
        assert!(reserve_names(usize::MAX).is_err());
    }

    fn block() -> AsyncBlock {
        AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        }
    }

    static STEPS: AtomicU32 = AtomicU32::new(0);

    /// In a child process of the crash test, stops for good at the step
    /// `VICTORY_SAVE_STOP` names and says so.
    pub(super) fn crash_point() {
        let Ok(stop) = std::env::var("VICTORY_SAVE_STOP") else {
            return;
        };
        if stop.parse() == Ok(STEPS.fetch_add(1, Ordering::SeqCst) + 1) {
            println!("STOPPED");
            let _ = std::io::stdout().flush();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
    }

    #[test]
    fn quota_scans_fail_closed_when_the_root_is_not_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root_file = dir.path().join("not-a-directory");
        std::fs::write(&root_file, b"not a directory").unwrap();
        assert!(used_bytes(&root_file).is_err());
    }

    #[test]
    fn quota_scans_fail_closed_when_a_committed_blob_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(update(root, "one", &[("a", Some("data"))]), S_OK);
        let slot = container_dir(root, "Slot");
        std::fs::remove_file(slot.join("v1").join("0")).unwrap();
        assert!(used_bytes(root).is_err());
        assert_eq!(update(root, "two", &[("b", Some("other"))]), NO_ACCESS);
        assert!(!slot.join("v2").exists());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn save_quota_and_reads_reject_linked_blob_files() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink as symlink_file;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(update(root, "one", &[("a", Some("data"))]), S_OK);
        let slot = container_dir(root, "Slot");
        let blob = slot.join("v1").join("0");
        std::fs::remove_file(&blob).unwrap();
        let outside = root.join("outside.bin");
        std::fs::write(&outside, [0u8; 4096]).unwrap();
        if let Err(error) = symlink_file(&outside, &blob) {
            #[cfg(windows)]
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                return;
            }
            panic!("could not create linked save blob fixture: {error}");
        }

        let version = current_named(&slot, "Slot").unwrap().unwrap();
        assert!(version.sizes().is_err(), "quota accounting must not follow the link");
        let container = Provider { root: root.into() }.container("Slot");
        assert_eq!(
            read_layout(&container, None, 0, None).err(),
            Some(NO_ACCESS),
            "save reads must reject reparse points"
        );
        assert_eq!(
            update(root, "two", &[("b", Some("other"))]),
            NO_ACCESS,
            "updates must fail closed when old blob accounting is incomplete"
        );
        assert!(!slot.join("v2").exists());
    }

    /// The per-user quota and the host disk fail with their own errors.
    #[test]
    fn a_full_disk_is_not_the_quota() {
        let mb = 1 << 20;
        assert_eq!(no_room(2 * mb, 0, 0, mb), Some(OUT_OF_LOCAL_STORAGE));
        assert_eq!(no_room(2 * mb, 0, QUOTA - mb, 100 * mb), Some(QUOTA_EXCEEDED));
        // Replacing a blob of the same size fits a full quota.
        assert_eq!(no_room(mb, mb, QUOTA, 100 * mb), None);
        assert_eq!(no_room(mb, 0, 0, mb), None);
        assert_eq!(
            no_room(u64::MAX, u64::MAX, 0, u64::MAX),
            Some(QUOTA_EXCEEDED)
        );
    }

    fn update(root: &Path, display: &str, changes: &[(&str, Option<&str>)]) -> HRESULT {
        let changes: HashMap<String, Option<Vec<u8>>> = changes
            .iter()
            .map(|(n, d)| (n.to_string(), d.map(|d| d.as_bytes().to_vec())))
            .collect();
        let staged_bytes = changes
            .values()
            .filter_map(Option::as_ref)
            .map(Vec::len)
            .sum();
        Update {
            name: "Slot".into(),
            dir: container_dir(root, "Slot"),
            display: Some(display.into()),
            changes,
            staged_bytes,
        }
        .submit()
    }

    /// The container `Slot`: display name and blobs.
    fn state(root: &Path) -> Option<(String, Vec<(String, String)>)> {
        let c = Provider { root: root.into() }.container("Slot");
        let display = current_named(&c.dir, "Slot").unwrap()?.display;
        let blobs = read(&c, None).unwrap();
        let text = |(n, d): (String, Vec<u8>)| (n, String::from_utf8(d).unwrap());
        Some((display, blobs.into_iter().map(text).collect()))
    }

    fn old_state() -> Option<(String, Vec<(String, String)>)> {
        Some(("one".into(), vec![("a".into(), "old a".into()), ("b".into(), "old b".into())]))
    }

    /// Run by the crash test in a child process; does nothing otherwise.
    #[test]
    fn crash_child() {
        let (Ok(root), Ok(op)) = (std::env::var("VICTORY_SAVE_CHILD"), std::env::var("VICTORY_SAVE_OP")) else {
            return;
        };
        let root = PathBuf::from(root);
        let hr = if op == "update" {
            update(&root, "two", &[("a", Some("new a")), ("b", None), ("c", Some("new c"))])
        } else {
            delete(&root, "Slot")
        };
        assert_eq!(hr, S_OK);
        println!("FINISHED");
    }

    /// Kills a process in the middle of an update (and of a deletion) at
    /// every step: what is left is the whole old container or the whole
    /// new one.
    #[test]
    fn a_kill_at_any_step_leaves_old_or_new() {
        let new = Some(("two".into(), vec![("a".into(), "new a".into()), ("c".into(), "new c".into())]));
        for (op, after) in [("update", new), ("delete", None)] {
            let mut seen = (0, 0);
            for stop in 1.. {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                assert_eq!(update(root, "one", &[("a", Some("old a")), ("b", Some("old b"))]), S_OK);
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "modules::xgamesave::tests::crash_child", "--nocapture"])
                    .args(["--test-threads=1"])
                    .env("VICTORY_SAVE_CHILD", root)
                    .env("VICTORY_SAVE_OP", op)
                    .env("VICTORY_SAVE_STOP", stop.to_string())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                let out = std::io::BufReader::new(child.stdout.take().unwrap());
                let mut finished = false;
                for line in out.lines() {
                    let line = line.unwrap();
                    if line.contains("STOPPED") {
                        break;
                    }
                    finished |= line.contains("FINISHED");
                }
                let _ = child.kill();
                child.wait().unwrap();
                let left = state(root);
                if left == old_state() {
                    seen.0 += 1;
                } else {
                    assert_eq!(left, after, "{op}, killed at step {stop}");
                    seen.1 += 1;
                }
                if finished {
                    break;
                }
            }
            assert!(seen.0 > 0 && seen.1 > 1, "{op}: {seen:?}");
        }
    }

    /// A kept blob that cannot be hard-linked (NTFS allows 1024 links to a
    /// file) is copied into the new version with its exact bytes.
    #[cfg(windows)]
    #[test]
    fn a_kept_blob_past_the_link_limit_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(
            update(root, "one", &[("a", Some("old a")), ("b", Some("old b"))]),
            S_OK
        );
        const NTFS: &str = "the temp folder must be on NTFS, which allows 1024 links to a file";
        let old_b = container_dir(root, "Slot").join("v1").join("1");
        for i in 0..1023 {
            std::fs::hard_link(&old_b, links.path().join(i.to_string())).expect(NTFS);
        }
        let full = std::fs::hard_link(&old_b, links.path().join("full")).expect_err(NTFS);
        assert_eq!(full.kind(), std::io::ErrorKind::TooManyLinks, "{NTFS}");

        assert_eq!(update(root, "two", &[("a", Some("new a"))]), S_OK);

        let new = (
            "two".into(),
            vec![("a".into(), "new a".into()), ("b".into(), "old b".into())],
        );
        assert_eq!(state(root), Some(new));
        assert!(!old_b.exists());
        assert_eq!(std::fs::read(links.path().join("0")).unwrap(), b"old b");
    }

    #[test]
    fn names_are_exact() {
        for name in ["Save_1", "slot/2", "a.b c%", "\u{e9}t\u{e9}"] {
            let file = file_name(name);
            assert!(!file.contains(['.', '/', ' ']), "{file}");
            assert_eq!(decode(&file).as_deref(), Some(name));
        }
        assert_eq!(decode("x.new"), None);
        for good in ["Profile/Slot_1", "a/b/Save-2.sav", "x", &"a".repeat(256)] {
            assert!(valid_container(good), "{good}");
        }
        for bad in ["a b", "", "a/", "a.", "a..b", "a.b/c", "a-b/c", &"a".repeat(257)] {
            assert!(!valid_container(bad), "{bad}");
        }

        // Containers and blobs differing only in case, reserved device
        // names, characters the host forbids, long names: all distinct.
        let dir = tempfile::tempdir().unwrap();
        let p = Provider { root: dir.path().into() };
        let long = "n".repeat(300);
        let blobs = ["A", "a", "CON", "nul.txt", "x/y:z*?\"<>|", long.as_str(), "end. "];
        for container in ["Save", "save", "SAVE/CON.x"] {
            let c = p.container(container);
            let changes: HashMap<String, Option<Vec<u8>>> = blobs
                .iter()
                .map(|b| (b.to_string(), Some(format!("{container}:{b}").into_bytes())))
                .collect();
            let staged_bytes = changes
                .values()
                .filter_map(Option::as_ref)
                .map(Vec::len)
                .sum();
            let u = Update {
                name: c.name.clone(),
                dir: c.dir.clone(),
                display: None,
                changes,
                staged_bytes,
            };
            assert_eq!(u.submit(), S_OK, "{container}");
        }
        let _saves = saves_lock();
        let names: Vec<String> = containers(dir.path())
            .unwrap()
            .into_iter()
            .map(|c| c.0)
            .collect();
        drop(_saves);
        assert_eq!(names, ["SAVE/CON.x", "Save", "save"]);
        for container in ["Save", "save", "SAVE/CON.x"] {
            let read = read(&p.container(container), None).unwrap();
            let mut expected: Vec<_> = blobs
                .iter()
                .map(|b| (b.to_string(), format!("{container}:{b}").into_bytes()))
                .collect();
            expected.sort();
            assert_eq!(read, expected, "{container}");
        }
    }

    #[test]
    fn the_old_layout_moves_over() {
        let saves = tempfile::tempdir().unwrap();
        let root = saves.path().join(format!("{:016X}", xuser::XUID)).join("scid");
        let old = root.join("Player");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("Save%20Game%20Data"), b"data").unwrap();
        std::fs::write(old.join("Save%20Game%20Header"), b"header").unwrap();
        std::fs::write(old.join("Save%20Game%20Data.new"), b"half").unwrap();
        std::fs::write(old.join(".display"), b"Chapter 1").unwrap();
        let p = Provider::open(saves.path(), Some("scid")).unwrap();
        assert!(!old.exists());
        let c = p.container("Player");
        let blobs = read(&c, None).unwrap();
        assert_eq!(
            blobs,
            [
                ("Save Game Data".into(), b"data".to_vec()),
                ("Save Game Header".into(), b"header".to_vec())
            ]
        );
        let v = current_named(&c.dir, "Player").unwrap().unwrap();
        assert_eq!((v.dir.file_name(), v.display.as_str()), (Some("v1".as_ref()), "Chapter 1"));
    }

    /// An empty configuration id names none. As a folder name it would be
    /// the folder every configuration lives in, whose folders then look
    /// like containers of the old layout and are converted away.
    #[test]
    fn an_empty_configuration_id_is_the_default_one() {
        let saves = tempfile::tempdir().unwrap();
        let scid = Provider::open(saves.path(), Some("scid")).unwrap();
        assert_eq!(update(&scid.root, "one", &[("a", Some("kept"))]), S_OK);
        let kept = Some(("one".into(), vec![("a".into(), "kept".into())]));
        assert_eq!(state(&scid.root), kept);

        let empty = Provider::open(saves.path(), Some("")).unwrap();
        assert!(scid.root.is_dir(), "another configuration's saves are gone");
        assert_eq!(state(&scid.root), kept);
        let default = Provider::open(saves.path(), None).unwrap();
        assert_eq!(empty.root, default.root);

        // Named configurations stay apart, from it and from each other.
        assert_ne!(empty.root, scid.root);
        assert_eq!(state(&empty.root), None);
        let other = Provider::open(saves.path(), Some("other")).unwrap();
        assert_eq!(state(&other.root), None);
        assert_eq!(state(&scid.root), kept);
    }

    #[test]
    fn saves_persist_across_providers() {
        let this: This = &OBJECT;
        let saves = tempfile::tempdir().unwrap();
        let provider = give(Provider::open(saves.path(), Some("scid")).unwrap());

        // Write two blobs through an update.
        let mut container = std::ptr::null_mut();
        type Create = extern "system" fn(
            This,
            *const Provider,
            *const c_char,
            *mut *mut Container,
        ) -> HRESULT;
        let create = method::<Create>(&OBJECT, 0x80);
        assert_eq!(
            create(this, provider, c"bad name".as_ptr(), &mut container),
            INVALID_CONTAINER_NAME
        );
        assert_eq!(
            create(this, provider, c"Slot_1".as_ptr(), &mut container),
            S_OK
        );
        let mut update = std::ptr::null_mut();
        type Update_ =
            extern "system" fn(This, *const Container, *const c_char, *mut *mut Update) -> HRESULT;
        assert_eq!(
            method::<Update_>(&OBJECT, 0xb8)(this, container, c"Chapter 1".as_ptr(), &mut update),
            S_OK
        );
        type Write =
            extern "system" fn(This, *mut Update, *const c_char, *const u8, usize) -> HRESULT;
        let write = method::<Write>(&OBJECT, 0xc8);
        assert_eq!(
            write(this, update, c"world".as_ptr(), b"hello".as_ptr(), 5),
            S_OK
        );
        assert_eq!(
            write(this, update, c"player.dat".as_ptr(), b"xy".as_ptr(), 2),
            S_OK
        );
        assert_eq!(
            write(this, update, c"gone".as_ptr(), b"z".as_ptr(), 1),
            S_OK
        );
        type Delete = extern "system" fn(This, *mut Update, *const c_char) -> HRESULT;
        assert_eq!(method::<Delete>(&OBJECT, 0xd0)(this, update, c"gone".as_ptr()), S_OK);
        type Submit = extern "system" fn(This, *const Update, *mut AsyncBlock) -> HRESULT;
        let mut b = block();
        assert_eq!(method::<Submit>(&OBJECT, 0xe0)(this, update, &mut b), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
        close_update(this, update);
        close_container(this, container);
        close_provider(this, provider);

        // A new provider sees the container and reads both blobs back.
        let provider = give(Provider::open(saves.path(), Some("scid")).unwrap());
        extern "system" fn seen(info: *const ContainerInfo, context: *mut c_void) -> bool {
            // SAFETY: valid during the callback; the context is the test's vector.
            let (info, out) = unsafe {
                (
                    &*info,
                    &mut *context.cast::<Vec<(String, String, u32, u64)>>(),
                )
            };
            out.push((
                text(info.name).unwrap(),
                text(info.display_name).unwrap(),
                info.blob_count,
                info.total_size,
            ));
            true
        }
        let mut found: Vec<(String, String, u32, u64)> = Vec::new();
        let context = (&raw mut found).cast();
        assert_eq!(
            enumerate_containers(this, provider, context, Some(seen)),
            S_OK
        );
        assert_eq!(found, [("Slot_1".into(), "Chapter 1".into(), 2, 7)]);

        let mut container = std::ptr::null_mut();
        assert_eq!(
            create_container(this, provider, c"Slot_1".as_ptr(), &mut container),
            S_OK
        );
        let mut b = block();
        let wanted = [c"world".as_ptr(), c"player.dat".as_ptr()];
        assert_eq!(
            read_async(this, container, wanted.as_ptr(), 2, &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
        let mut size = 0;
        assert_eq!(xasync::XAsyncGetResultSize(&mut b, &mut size), S_OK);
        assert_eq!(
            size,
            2 * BLOB + "world\0hello".len() + "player.dat\0xy".len()
        );
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let mut count = 0;
        assert_eq!(
            read_result(this, &mut b, 8, buffer.as_mut_ptr().cast(), &mut count),
            BUFFER_TOO_SMALL
        );
        assert_eq!(
            read_result(this, &mut b, size, buffer.as_mut_ptr().cast(), &mut count),
            S_OK
        );
        assert_eq!(count, 2);
        let blob = |i: usize| {
            // SAFETY: the layout the call wrote.
            unsafe {
                let entry = buffer.as_ptr().cast::<u8>().add(i * BLOB);
                let name = text(entry.cast::<*const c_char>().read_unaligned()).unwrap();
                let len = entry.add(8).cast::<u32>().read_unaligned() as usize;
                let data = std::slice::from_raw_parts(
                    entry.add(16).cast::<*const u8>().read_unaligned(),
                    len,
                );
                (name, data.to_vec())
            }
        };
        assert_eq!(blob(0), ("world".into(), b"hello".to_vec()));
        assert_eq!(blob(1), ("player.dat".into(), b"xy".to_vec()));

        let missing = [c"nothing".as_ptr()];
        let mut one = 1;
        let mut small = [0u8; 8];
        let read_now = method::<
            extern "system" fn(
                This,
                *const Container,
                *const *const c_char,
                *mut u32,
                usize,
                *mut u8,
            ) -> HRESULT,
        >(&OBJECT, 0xa0);
        assert_eq!(
            read_now(
                this,
                container,
                missing.as_ptr(),
                &mut one,
                8,
                small.as_mut_ptr()
            ),
            BLOB_NOT_FOUND
        );
        assert_eq!(
            read_now(
                this,
                container,
                wanted.as_ptr(),
                &mut 2,
                8,
                small.as_mut_ptr()
            ),
            BUFFER_TOO_SMALL
        );

        // Quota counts the blobs; deleting the container frees it.
        let mut b = block();
        assert_eq!(quota_async(this, provider, &mut b), S_OK);
        let mut left = 0i64;
        assert_eq!(quota_result(this, &mut b, &mut left), S_OK);
        assert!(left as u64 <= QUOTA - 7);
        let mut b = block();
        assert_eq!(
            delete_async(this, provider, c"Slot_1".as_ptr(), &mut b),
            S_OK
        );
        assert_eq!(delete_result(this, &mut b), S_OK);
        found.clear();
        let context = (&raw mut found).cast();
        assert_eq!(
            enumerate_containers(this, provider, context, Some(seen)),
            S_OK
        );
        assert!(found.is_empty());
        close_container(this, container);
        close_provider(this, provider);
    }

    /// Only `v<N>` as `commit` writes it is a version: `v01` and the like
    /// are neither read, counted nor removed (#870).
    #[test]
    fn a_noncanonical_folder_does_not_remove_a_committed_save() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(update(root, "one", &[("a", Some("old a")), ("b", Some("old b"))]), S_OK);
        let slot = container_dir(root, "Slot");
        for stray in ["v01", "v001", "v+1", "v0", "v02"] {
            std::fs::create_dir(slot.join(stray)).unwrap();
        }
        assert_eq!(state(root), old_state());
        assert!(slot.join("v1").is_dir());
        for stray in ["v01", "v001", "v+1", "v0", "v02"] {
            assert!(slot.join(stray).exists(), "{stray} was removed");
        }
    }

    #[test]
    fn manifest_round_trips_without_collecting_blob_names() {
        let encoded = manifest("slot", "display", ["alpha", "βeta"].into_iter()).unwrap();
        assert_eq!(
            parse_manifest(&encoded).unwrap(),
            Some(vec!["slot".into(), "display".into(), "alpha".into(), "βeta".into()])
        );
    }

    #[test]
    fn manifest_parser_rejects_truncated_lengths_and_invalid_utf8() {
        assert_eq!(parse_manifest(&[1, 2, 3]).unwrap(), None);
        let mut invalid = 1u32.to_le_bytes().to_vec();
        invalid.push(0xff);
        assert_eq!(parse_manifest(&invalid).unwrap(), None);
    }

    #[test]
    fn manifest_field_length_rejects_values_outside_u32() {
        assert!(manifest_field_size(u64::from(u32::MAX)).is_ok());
        assert!(manifest_field_size(u64::from(u32::MAX) + 1).is_err());
    }

    #[test]
    fn oversized_legacy_blob_is_rejected_instead_of_truncating_its_size() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("Legacy");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::File::create(legacy.join("oversized"))
            .unwrap()
            .set_len(MAX_UPDATE as u64 + 1)
            .unwrap();

        assert_eq!(
            migrate(root.path(), "Legacy", &legacy).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(legacy.join("oversized").exists());
    }

    #[test]
    fn read_layout_rejects_blobs_over_the_public_size_limit() {
        let root = tempfile::tempdir().unwrap();
        let container = Container {
            name: "Slot".into(),
            dir: container_dir(root.path(), "Slot"),
        };
        let version = container.dir.join("v1");
        std::fs::create_dir_all(&version).unwrap();
        std::fs::write(
            version.join(MANIFEST),
            manifest("Slot", "", std::iter::once("large")).unwrap(),
        )
        .unwrap();
        std::fs::File::create(version.join("0"))
            .unwrap()
            .set_len(MAX_UPDATE as u64 + 1)
            .unwrap();

        assert_eq!(
            read_layout(&container, None, 0, None).unwrap_err(),
            UPDATE_TOO_BIG
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn manifests_and_legacy_files_must_be_regular_files() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink as symlink_file;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(
            outside.path().join("manifest"),
            manifest("Slot", "outside", std::iter::empty()).unwrap(),
        )
        .unwrap();
        std::fs::write(outside.path().join("display"), b"outside display").unwrap();
        std::fs::write(outside.path().join("blob"), b"outside blob").unwrap();

        let version = root.path().join("container").join("v1");
        std::fs::create_dir_all(&version).unwrap();
        if let Err(error) = symlink_file(outside.path().join("manifest"), version.join(MANIFEST)) {
            #[cfg(windows)]
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                return;
            }
            panic!("could not create linked manifest fixture: {error}");
        }
        assert_eq!(
            load(&version).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );

        let legacy = root.path().join("Legacy");
        std::fs::create_dir(&legacy).unwrap();
        symlink_file(outside.path().join("display"), legacy.join(".display")).unwrap();
        symlink_file(outside.path().join("blob"), legacy.join("Save%20Game%20Data")).unwrap();
        assert_eq!(
            migrate(root.path(), "Legacy", &legacy).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(legacy.join(".display").exists());
        assert!(legacy.join("Save%20Game%20Data").exists());
        assert_eq!(
            std::fs::read(outside.path().join("display")).unwrap(),
            b"outside display"
        );
        assert_eq!(
            std::fs::read(outside.path().join("blob")).unwrap(),
            b"outside blob"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn container_scan_never_traverses_or_removes_reparse_directories() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink as symlink_dir;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_dir;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("Save%20Game%20Data"), b"external save").unwrap();
        std::fs::write(outside.path().join(".display"), b"external display").unwrap();

        for name in ["Legacy", "abandoned.gone"] {
            let link = root.path().join(name);
            if let Err(error) = symlink_dir(outside.path(), &link) {
                #[cfg(windows)]
                if error.kind() == std::io::ErrorKind::PermissionDenied {
                    return;
                }
                panic!("could not create linked save directory: {error}");
            }
        }

        assert!(containers(root.path()).unwrap().is_empty());
        assert!(root.path().join("Legacy").exists());
        assert!(root.path().join("abandoned.gone").exists());
        assert_eq!(
            std::fs::read(outside.path().join("Save%20Game%20Data")).unwrap(),
            b"external save"
        );
        assert_eq!(
            std::fs::read(outside.path().join(".display")).unwrap(),
            b"external display"
        );
        assert!(!container_dir(root.path(), "Legacy").exists());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn current_rejects_linked_container_and_version_directories() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink as symlink_dir;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_dir;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let linked_container = root.path().join("container");
        if let Err(error) = symlink_dir(outside.path(), &linked_container) {
            #[cfg(windows)]
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                return;
            }
            panic!("could not create linked container fixture: {error}");
        }
        assert_eq!(
            current(&linked_container).err().unwrap().kind(),
            std::io::ErrorKind::InvalidData,
            "a container link must not redirect save operations outside the root"
        );

        let real_container = root.path().join("real-container");
        std::fs::create_dir(&real_container).unwrap();
        let external_version = outside.path().join("v1");
        std::fs::create_dir(&external_version).unwrap();
        std::fs::write(external_version.join(MANIFEST), manifest("real-container", "", std::iter::empty()).unwrap()).unwrap();
        if let Err(error) = symlink_dir(&external_version, real_container.join("v1")) {
            #[cfg(windows)]
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                return;
            }
            panic!("could not create linked version fixture: {error}");
        }
        assert!(
            current(&real_container).unwrap().is_none(),
            "a version junction must not cause an external manifest to be loaded"
        );
    }

    #[test]
    fn exhausted_version_numbers_refuse_updates_without_wrapping() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(update(root, "one", &[("a", Some("old"))]), S_OK);
        let slot = container_dir(root, "Slot");
        // The highest canonical version name is reserved even when it is
        // an unrelated file rather than a readable version directory.
        let exhausted = slot.join(format!("v{}", u64::MAX));
        std::fs::write(&exhausted, b"reserved").unwrap();

        assert_eq!(update(root, "two", &[("a", Some("new"))]), NO_ACCESS);
        assert_eq!(state(root), Some(("one".into(), vec![("a".into(), "old".into())])));
        assert_eq!(std::fs::read(exhausted).unwrap(), b"reserved");
        assert!(!slot.join("v1.new").exists());
    }

    /// A newer version folder that does not read (an empty folder, a file,
    /// a broken manifest) neither hides the committed save, nor removes it,
    /// nor blocks the next update, which goes above it.
    #[test]
    fn an_unreadable_newer_version_does_not_cost_the_save() {
        type Make = fn(&Path);
        let strays: [(&str, Make); 3] = [
            ("empty folder", |p| std::fs::create_dir(p).unwrap()),
            ("file", |p| std::fs::write(p, b"not a version").unwrap()),
            ("broken manifest", |p| {
                std::fs::create_dir(p).unwrap();
                std::fs::write(p.join(MANIFEST), [9, 0, 0, 0, b'x']).unwrap();
            }),
        ];
        for (what, make) in strays {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            assert_eq!(update(root, "one", &[("a", Some("old a")), ("b", Some("old b"))]), S_OK);
            let slot = container_dir(root, "Slot");
            make(&slot.join("v2"));

            assert_eq!(state(root), old_state(), "{what}: read");
            assert!(slot.join("v1").is_dir(), "{what}: v1 was removed");

            assert_eq!(update(root, "two", &[("a", Some("new a"))]), S_OK, "{what}: update");
            let blobs = vec![("a".into(), "new a".into()), ("b".into(), "old b".into())];
            let after = Some(("two".into(), blobs));
            assert_eq!(state(root), after, "{what}: after the update");
            assert!(slot.join("v3").is_dir(), "{what}: the update did not go above v2");
            // Read again: the new version stays the container.
            assert_eq!(state(root), after, "{what}: second read");
        }
    }

    #[test]
    fn read_layout_checks_capacity_before_loading_blob_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(
            update(root, "one", &[("a", Some("payload")), ("b", Some("two"))]),
            S_OK
        );
        let container = Provider { root: root.into() }.container("Slot");
        let (layout, count) = read_layout(&container, None, 0, None).unwrap();
        assert_eq!(count, 2);
        assert_eq!(layout.len(), 2 * BLOB + "a".len() + 1 + 7 + "b".len() + 1 + 3);
        assert_eq!(u64::from_le_bytes(layout[0..8].try_into().unwrap()) as usize, 2 * BLOB);
        assert_eq!(u32::from_le_bytes(layout[8..12].try_into().unwrap()), 7);
        assert!(layout.windows(7).any(|bytes| bytes == b"payload"));
        assert!(layout.windows(3).any(|bytes| bytes == b"two"));
        assert_eq!(
            read_layout(&container, None, 0, Some(layout.len() - 1)).err(),
            Some(BUFFER_TOO_SMALL)
        );
    }

    /// With no readable version at all, reads and updates fail and nothing
    /// is removed.
    #[test]
    fn no_readable_version_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(update(root, "one", &[("a", Some("old a"))]), S_OK);
        let slot = container_dir(root, "Slot");
        std::fs::write(slot.join("v1").join(MANIFEST), [1, 2, 3]).unwrap();
        let c = Provider { root: root.into() }.container("Slot");
        assert_eq!(read(&c, None).err(), Some(NO_ACCESS));
        assert_eq!(update(root, "two", &[("a", Some("new a"))]), NO_ACCESS);
        assert!(slot.join("v1").join("0").is_file());
        assert!(!slot.join("v2").exists());
    }

    #[test]
    fn repeated_blob_changes_coalesce_and_release_superseded_data() {
        let dir = tempfile::tempdir().unwrap();
        let mut update = Update {
            name: "Slot".into(),
            dir: container_dir(dir.path(), "Slot"),
            display: None,
            changes: HashMap::new(),
            staged_bytes: 0,
        };
        assert_eq!(write_blob(std::ptr::null(), &mut update, c"blob".as_ptr(), b"first".as_ptr(), 5), S_OK);
        assert_eq!(write_blob(std::ptr::null(), &mut update, c"blob".as_ptr(), b"second".as_ptr(), 6), S_OK);
        assert_eq!(update.changes.len(), 1);
        assert_eq!(update.changes.get("blob").and_then(Option::as_deref), Some(&b"second"[..]));
        assert_eq!(update.staged_bytes, 6);

        assert_eq!(delete_blob(std::ptr::null(), &mut update, c"blob".as_ptr()), S_OK);
        assert_eq!(update.changes.len(), 1);
        assert_eq!(update.changes.get("blob").unwrap(), &None);
        assert_eq!(update.staged_bytes, 0);
    }

    #[test]
    fn staged_byte_total_tracks_distinct_writes_replacements_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let mut update = Update {
            name: "Slot".into(),
            dir: container_dir(dir.path(), "Slot"),
            display: None,
            changes: HashMap::new(),
            staged_bytes: 0,
        };

        assert_eq!(write_blob(std::ptr::null(), &mut update, c"a".as_ptr(), b"123".as_ptr(), 3), S_OK);
        assert_eq!(write_blob(std::ptr::null(), &mut update, c"b".as_ptr(), b"4567".as_ptr(), 4), S_OK);
        assert_eq!(update.staged_bytes, 7);

        assert_eq!(write_blob(std::ptr::null(), &mut update, c"a".as_ptr(), b"x".as_ptr(), 1), S_OK);
        assert_eq!(update.staged_bytes, 5);
        assert_eq!(delete_blob(std::ptr::null(), &mut update, c"b".as_ptr()), S_OK);
        assert_eq!(update.staged_bytes, 1);
        assert_eq!(delete_blob(std::ptr::null(), &mut update, c"a".as_ptr()), S_OK);
        assert_eq!(update.staged_bytes, 0);
        assert_eq!(update.changes.len(), 2);
    }

    #[test]
    fn staged_blob_copy_reports_capacity_failure_without_reading_the_pointer() {
        assert_eq!(
            copy_blob_data(std::ptr::NonNull::<u8>::dangling().as_ptr(), usize::MAX).unwrap_err(),
            E_OUTOFMEMORY
        );
    }

    #[test]
    fn staged_blob_data_is_bounded_before_the_title_copies_more() {
        let dir = tempfile::tempdir().unwrap();
        let mut update = Update {
            name: "Slot".into(),
            dir: container_dir(dir.path(), "Slot"),
            display: None,
            changes: HashMap::new(),
            staged_bytes: 0,
        };
        let full = vec![0u8; MAX_UPDATE];
        assert_eq!(write_blob(std::ptr::null(), &mut update, c"a".as_ptr(), full.as_ptr(), full.len()), S_OK);
        assert_eq!(write_blob(std::ptr::null(), &mut update, c"b".as_ptr(), b"x".as_ptr(), 1), UPDATE_TOO_BIG);

        // Replacing or deleting the existing name releases its old payload,
        // so another name can then be staged within the same update budget.
        assert_eq!(write_blob(std::ptr::null(), &mut update, c"a".as_ptr(), b"tiny".as_ptr(), 4), S_OK);
        assert_eq!(update.changes.len(), 1);
        assert_eq!(update.changes.get("a").and_then(Option::as_deref), Some(&b"tiny"[..]));
        assert_eq!(update.staged_bytes, 4);
        assert_eq!(delete_blob(std::ptr::null(), &mut update, c"a".as_ptr()), S_OK);
        assert_eq!(write_blob(std::ptr::null(), &mut update, c"b".as_ptr(), b"x".as_ptr(), 1), S_OK);
        assert_eq!(update.changes.len(), 2);
        assert_eq!(update.staged_bytes, 1);
    }
}
