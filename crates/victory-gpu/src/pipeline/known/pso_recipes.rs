//! Portable, append-only pipeline recipes. Shader containers remain in the
//! existing known-shaders.bin sidecar; this file stores portable pipeline
//! descriptions only, never driver-compiled PSOs or translated bytecode.
use std::collections::HashSet;
use std::io::{Error, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const FILE: &str = "pso_recipes.bin";
const MAGIC: &[u8; 8] = b"VPSOREC1";
const HEADER: u64 = 16;
const MIN_RECORD: usize = 18; // key, zero shader entries, and no graphics state
const MAX_RECORD: usize = 1 << 20;
static LOCK: Mutex<()> = Mutex::new(());
static INDEX: OnceLock<Mutex<Option<(PathBuf, HashSet<[u8; 16]>)>>> = OnceLock::new();

fn file_path(dir: &Path) -> Result<PathBuf, Error> {
    let parent = dir.parent().ok_or_else(|| Error::new(ErrorKind::InvalidInput, "pipeline cache has no target/paths parent"))?;
    Ok(parent.join("pso").join(FILE))
}

fn read_header(file: &mut std::fs::File) -> Result<(), Error> {
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; HEADER as usize];
    file.read_exact(&mut header)?;
    if &header[..8] != MAGIC
        || u32::from_le_bytes(header[8..12].try_into().unwrap()) != 1
        || header[12..] != [0; 4]
    {
        return Err(Error::new(ErrorKind::InvalidData, "unsupported or malformed PSO recipe database header"));
    }
    Ok(())
}

/// Visit complete recipes, checking their digest and truncating only a torn
/// final append. Corruption in a complete record is reported, not discarded.
fn scan_records(file: &mut std::fs::File, mut each: impl FnMut(&[u8])) -> Result<(), Error> {
    let len = file.metadata()?.len();
    if len == 0 { return Ok(()); }
    read_header(file)?;
    let mut at = HEADER;
    while at < len {
        file.seek(SeekFrom::Start(at))?;
        let mut size = [0u8; 4];
        match file.read_exact(&mut size) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        let size = u32::from_le_bytes(size) as usize;
        if !(MIN_RECORD..=MAX_RECORD).contains(&size) {
            if at + 4 < len {
                return Err(Error::new(ErrorKind::InvalidData, "invalid PSO recipe record length"));
            }
            break;
        }
        let mut digest = [0u8; 32];
        match file.read_exact(&mut digest) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        let mut recipe = vec![0; size];
        match file.read_exact(&mut recipe) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        if blake3::hash(&recipe).as_bytes() != &digest {
            return Err(Error::new(ErrorKind::InvalidData, "PSO recipe record digest mismatch"));
        }
        each(&recipe);
        at = at.checked_add(36 + size as u64)
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "PSO recipe offset overflow"))?;
    }
    if at != len {
        file.set_len(at)?;
        file.sync_all()?;
    }
    Ok(())
}

fn read_records(file: &mut std::fs::File) -> Result<Vec<Vec<u8>>, Error> {
    let mut records = Vec::new();
    scan_records(file, |recipe| records.push(recipe.to_vec()))?;
    Ok(records)
}

fn load_index(file: &mut std::fs::File) -> Result<HashSet<[u8; 16]>, Error> {
    let mut keys = HashSet::new();
    scan_records(file, |recipe| {
        let mut key = [0; 16];
        key.copy_from_slice(&recipe[..16]);
        keys.insert(key);
    })?;
    Ok(keys)
}

/// Append one recipe and sync it to stable storage before returning. The
/// first 16 bytes are the existing pipeline's unique key.
pub(super) fn record(dir: &Path, recipe: &[u8]) -> Result<(), Error> {
    if !(MIN_RECORD..=MAX_RECORD).contains(&recipe.len()) {
        return Err(Error::new(ErrorKind::InvalidData, "PSO recipe length outside supported bounds"));
    }
    let mut key = [0; 16];
    key.copy_from_slice(&recipe[..16]);
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = file_path(dir)?;
    std::fs::create_dir_all(path.parent().expect("recipe path parent"))?;
    let mut file = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&path)?;
    let index = INDEX.get_or_init(|| Mutex::new(None));
    let mut indexed = index.lock().unwrap_or_else(|e| e.into_inner());
    if indexed.as_ref().is_none_or(|(indexed_path, _)| indexed_path != &path) {
        *indexed = Some((path.clone(), load_index(&mut file)?));
    }
    let (_, keys) = indexed.as_mut().expect("recipe index initialized");
    if keys.contains(&key) { return Ok(()); }
    let original = file.metadata()?.len();
    let digest = *blake3::hash(recipe).as_bytes();
    let result = (|| {
        if original == 0 {
            file.seek(SeekFrom::Start(0))?;
            file.write_all(MAGIC)?;
            file.write_all(&1u32.to_le_bytes())?;
            file.write_all(&0u32.to_le_bytes())?;
        } else {
            file.seek(SeekFrom::End(0))?;
        }
        file.write_all(&(recipe.len() as u32).to_le_bytes())?;
        file.write_all(&digest)?;
        file.write_all(recipe)?;
        file.sync_all()
    })();
    if let Err(error) = result {
        let _ = file.set_len(original);
        let _ = file.sync_all();
        return Err(error);
    }
    keys.insert(key);
    Ok(())
}

fn write_batch(file: &mut std::fs::File, records: &[Vec<u8>]) -> Result<(), Error> {
    if records.is_empty() { return Ok(()); }
    if file.metadata()?.len() == 0 {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(MAGIC)?;
        file.write_all(&1u32.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;
    } else {
        read_header(file)?;
        file.seek(SeekFrom::End(0))?;
    }
    for recipe in records {
        if !(MIN_RECORD..=MAX_RECORD).contains(&recipe.len()) {
            return Err(Error::new(ErrorKind::InvalidData, "legacy pipeline entry has invalid length"));
        }
        let digest = *blake3::hash(recipe).as_bytes();
        file.write_all(&(recipe.len() as u32).to_le_bytes())?;
        file.write_all(&digest)?;
        file.write_all(recipe)?;
    }
    file.sync_all()
}

/// Read the portable recipe book, migrating older pipeline records once.
/// Existing known-pipelines.bin is retained unchanged as a compatibility sidecar.
pub(super) fn entries(dir: &Path) -> Result<Vec<Vec<u8>>, Error> {
    let path = file_path(dir)?;
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(path.parent().expect("recipe path parent"))?;
    let mut file = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&path)?;
    let mut records = read_records(&mut file)?;
    if file.metadata()?.len() == 0 {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(MAGIC)?;
        file.write_all(&1u32.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;
        file.sync_all()?;
    }
    let mut keys = HashSet::new();
    for entry in &records {
        keys.insert(<[u8; 16]>::try_from(&entry[..16]).expect("recipe key"));
    }
    let mut missing = Vec::new();
    super::walk_pipelines(dir, |_, entry| {
        if (MIN_RECORD..=MAX_RECORD).contains(&entry.len()) {
            let key = <[u8; 16]>::try_from(&entry[..16]).expect("legacy key");
            if keys.insert(key) { missing.push(entry.to_vec()); }
        }
    });
    if !missing.is_empty() {
        write_batch(&mut file, &missing)?;
        records.extend(missing);
    }
    let mut index = HashSet::new();
    for entry in &records {
        index.insert(<[u8; 16]>::try_from(&entry[..16]).expect("recipe key"));
    }
    *INDEX.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|e| e.into_inner()) =
        Some((path, index));
    Ok(records)
}

/// Validate the header and records, recovering a torn final append.
#[cfg(test)]
fn validate(dir: &Path) -> Result<usize, Error> {
    let path = file_path(dir)?;
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut file = match std::fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    Ok(read_records(&mut file)?.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(key: u8) -> Vec<u8> {
        let mut bytes = vec![0x5a; 51];
        bytes[..16].fill(key);
        bytes[16] = 1;
        bytes[17] = 5;
        bytes[50] = 0;
        bytes
    }

    fn empty_shader_recipe(key: u8) -> Vec<u8> {
        let mut bytes = vec![0; MIN_RECORD];
        bytes[..16].fill(key);
        bytes
    }

    #[test]
    fn empty_shader_pipeline_records_round_trip_and_migrate() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();

        let legacy = empty_shader_recipe(0x44);
        let mut framed = Vec::new();
        framed.extend_from_slice(&(legacy.len() as u32).to_le_bytes());
        framed.extend_from_slice(&legacy);
        std::fs::write(dir.join("known-pipelines.bin"), framed).unwrap();

        assert_eq!(entries(&dir).unwrap(), vec![legacy.clone()]);
        assert_eq!(validate(&dir).unwrap(), 1);

        let appended = empty_shader_recipe(0x55);
        record(&dir, &appended).unwrap();
        assert_eq!(entries(&dir).unwrap(), vec![legacy, appended]);
        assert_eq!(validate(&dir).unwrap(), 2);
    }

    #[test]
    fn duplicate_recipe_does_not_change_database_bytes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();
        let first_recipe = recipe(0x11);
        record(&dir, &first_recipe).unwrap();
        let path = root.path().join("pso").join(FILE);
        let first = std::fs::read(&path).unwrap();
        record(&dir, &first_recipe).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), first);
        assert_eq!(validate(&dir).unwrap(), 1);
    }

    #[test]
    fn legacy_migration_updates_the_append_deduplication_index() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();

        let first = recipe(0x11);
        record(&dir, &first).unwrap();

        let legacy = recipe(0x22);
        let mut framed = Vec::new();
        framed.extend_from_slice(&(legacy.len() as u32).to_le_bytes());
        framed.extend_from_slice(&legacy);
        std::fs::write(dir.join("known-pipelines.bin"), framed).unwrap();

        assert_eq!(entries(&dir).unwrap(), vec![first, legacy.clone()]);
        let path = root.path().join("pso").join(FILE);
        let migrated = std::fs::read(&path).unwrap();
        record(&dir, &legacy).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), migrated);
    }

    #[test]
    fn incomplete_tail_is_truncated_without_losing_complete_records() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();
        record(&dir, &recipe(0x22)).unwrap();
        let path = root.path().join("pso").join(FILE);
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&[1, 2]).unwrap();
        assert_eq!(validate(&dir).unwrap(), 1);
        assert_eq!(std::fs::metadata(path).unwrap().len(), HEADER + 36 + 51);
    }

    #[test]
    fn legacy_pipeline_records_are_migrated_without_deleting_the_sidecar() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();
        let entry = recipe(0x33);
        let mut legacy = Vec::new();
        legacy.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        legacy.extend_from_slice(&entry);
        std::fs::write(dir.join("known-pipelines.bin"), legacy).unwrap();
        let migrated = entries(&dir).unwrap();
        assert_eq!(migrated, vec![entry]);
        assert!(dir.join("known-pipelines.bin").exists());
        assert_eq!(validate(&dir).unwrap(), 1);
    }
}
