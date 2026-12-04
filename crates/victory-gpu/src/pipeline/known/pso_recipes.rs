//! Portable append-only PSO recipes. Shader containers remain in the existing
//! known-shaders.bin sidecar; this file contains no driver cache or bytecode.
use std::collections::HashSet;
use std::io::{Error, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const FILE: &str = "pso_recipes.bin";
const MAGIC: &[u8; 8] = b"VPSOREC1";
const HEADER: u64 = 16;
const MAX_RECORD: usize = 1 << 20;
static LOCK: Mutex<()> = Mutex::new(());

fn file_path(dir: &Path) -> Result<PathBuf, Error> {
    Ok(dir.parent().ok_or_else(|| Error::new(ErrorKind::InvalidInput, "pipeline cache has no target/paths parent"))?.join("pso").join(FILE))
}

/// Durably append one recipe. The first 16 bytes are the stable runtime PSO key.
pub(super) fn record(dir: &Path, recipe: &[u8]) -> Result<(), Error> {
    if !(18..=MAX_RECORD).contains(&recipe.len()) {
        return Err(Error::new(ErrorKind::InvalidData, "PSO recipe length outside supported bounds"));
    }
    let mut key = [0; 16];
    key.copy_from_slice(&recipe[..16]);
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = file_path(dir)?;
    std::fs::create_dir_all(path.parent().expect("recipe path parent"))?;
    let mut file = std::fs::OpenOptions::new().create(true).read(true).write(true).open(&path)?;
    let original = file.metadata()?.len();
    let mut keys = load_index(&mut file)?;
    if keys.contains(&key) { return Ok(()); }
    if original == 0 {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(MAGIC)?;
        file.write_all(&1u32.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;
    } else {
        file.seek(SeekFrom::End(0))?;
    }
    let digest = *blake3::hash(recipe).as_bytes();
    let result = (|| {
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

/// Validate the schema and recover an incomplete final append; complete records survive.
pub(crate) fn validate(dir: &Path) -> Result<usize, Error> {
    let path = file_path(dir)?;
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut file = match std::fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    Ok(load_index(&mut file)?.len())
}

fn load_index(file: &mut std::fs::File) -> Result<HashSet<[u8; 16]>, Error> {
    let len = file.metadata()?.len();
    let mut keys = HashSet::new();
    if len == 0 { return Ok(keys); }
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; HEADER as usize];
    file.read_exact(&mut header)?;
    if &header[..8] != MAGIC || u32::from_le_bytes(header[8..12].try_into().unwrap()) != 1 || header[12..] != [0; 4] {
        return Err(Error::new(ErrorKind::InvalidData, "unsupported or malformed PSO recipe database header"));
    }
    let mut at = HEADER;
    while at < len {
        file.seek(SeekFrom::Start(at))?;
        let mut size = [0; 4];
        if file.read_exact(&mut size).is_err() { break; }
        let size = u32::from_le_bytes(size) as usize;
        if !(18..=MAX_RECORD).contains(&size) { break; }
        let mut digest = [0; 32];
        if file.read_exact(&mut digest).is_err() { break; }
        let mut recipe = vec![0; size];
        if file.read_exact(&mut recipe).is_err() || blake3::hash(&recipe).as_bytes() != &digest { break; }
        let mut key = [0; 16];
        key.copy_from_slice(&recipe[..16]);
        keys.insert(key);
        at = at.checked_add(36 + size as u64).ok_or_else(|| Error::new(ErrorKind::InvalidData, "PSO recipe offset overflow"))?;
    }
    if at != len { file.set_len(at)?; file.sync_all()?; }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn duplicate_recipe_does_not_change_database_bytes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();
        let mut recipe = vec![0x5a; 18];
        recipe[..16].fill(0x11);
        record(&dir, &recipe).unwrap();
        let path = root.path().join("pso").join(FILE);
        let first = std::fs::read(&path).unwrap();
        record(&dir, &recipe).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), first);
        assert_eq!(validate(&dir).unwrap(), 1);
    }
    #[test]
    fn incomplete_tail_is_truncated_without_losing_complete_records() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pipelines");
        std::fs::create_dir_all(&dir).unwrap();
        let mut recipe = vec![0x5a; 18];
        recipe[..16].fill(0x22);
        record(&dir, &recipe).unwrap();
        let path = root.path().join("pso").join(FILE);
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&[1, 2]).unwrap();
        assert_eq!(validate(&dir).unwrap(), 1);
        assert_eq!(std::fs::metadata(path).unwrap().len(), HEADER + 36 + 18);
    }
}
