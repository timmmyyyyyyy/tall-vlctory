//! Where the user's files live.
//!
//! Resolution order for each value: environment variable, then the config
//! file (`VICTORY_CONFIG`, else `./victory.toml`), then the default.
//! See `victory.example.toml` at the repository root.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::policy::ensure_outside_repo;

#[derive(Debug, Default, Clone)]
pub struct Config {
    /// The user's dump of the title.
    pub game_dir: Option<PathBuf>,
    /// Folder containing the PC FidelityFX upscaler for the optional FSR profile.
    pub fidelityfx_dir: Option<PathBuf>,
    /// Persistent pre-decoded audio, normally target/paths/audio.
    pub audio_dir: PathBuf,
    /// Root for all derived data. Always outside the repository.
    pub cache_dir: PathBuf,
    /// What titles write and must keep (persistent local storage). Never
    /// inside the cache, which may be deleted at any time.
    pub data_dir: PathBuf,
    /// Other titles used to exercise platform-level code.
    pub test_titles: Vec<PathBuf>,
    /// The config file that was read, if any.
    pub source: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    paths: FilePaths,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePaths {
    game_dir: Option<PathBuf>,
    fidelityfx_dir: Option<PathBuf>,
    cache_dir: Option<PathBuf>,
    audio_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    #[serde(default)]
    test_titles: Vec<PathBuf>,
}

impl FilePaths {
    fn resolve_relative(&mut self, base: &Path) {
        fn resolve(base: &Path, path: &mut Option<PathBuf>) {
            if let Some(value) = path.take() { *path = Some(resolve_from(base, value)); }
        }
        resolve(base, &mut self.game_dir);
        resolve(base, &mut self.fidelityfx_dir);
        resolve(base, &mut self.cache_dir);
        resolve(base, &mut self.audio_dir);
        resolve(base, &mut self.data_dir);
        for path in &mut self.test_titles {
            if path.is_relative() { *path = base.join(&*path); }
        }
    }
}

fn resolve_from(base: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() { path } else { base.join(path) }
}

fn default_audio_dir() -> PathBuf {
    std::env::current_exe().ok()
        .and_then(|exe| exe.parent().map(|parent| parent.join("../paths/audio")))
        .unwrap_or_else(|| PathBuf::from("../paths/audio"))
}

impl Config {
    /// Loads configuration from the environment and the config file.
    pub fn load() -> Result<Self> {
        let exe_dir = std::env::current_exe()
            .context("locating the victory executable")?
            .parent().context("victory executable has no parent directory")?.to_path_buf();
        let explicit = explicit_config_path(|k| std::env::var_os(k));
        // The config file is discovered as before (cwd or VICTORY_CONFIG);
        // only the relative values inside it are anchored to the executable.
        let path = explicit.clone().unwrap_or_else(|| PathBuf::from("victory.toml"));
        let file = if path.is_file() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            Some((path, text))
        } else if let Some(p) = explicit {
            anyhow::bail!("VICTORY_CONFIG points at {}, which does not exist", p.display());
        } else {
            Some((PathBuf::from("<embedded victory.toml>"),
                include_str!("../../../victory.example.toml").to_owned()))
        };
        let (source, mut parsed) = match file {
            Some((path, text)) => {
                let parsed: FileConfig =
                    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
                (Some(path), parsed)
            }
            None => (None, FileConfig::default()),
        };
        parsed.paths.resolve_relative(&exe_dir);
        Self::resolve(parsed.paths, source, |k| std::env::var_os(k))
    }

    fn resolve(
        file: FilePaths,
        source: Option<PathBuf>,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<Self> {
        let env_path = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let test_titles = match env("VICTORY_TEST_TITLES") {
            Some(v) if !v.is_empty() => std::env::split_paths(&v)
                .filter(|p| !p.as_os_str().is_empty())
                .collect(),
            _ => file.test_titles,
        };
        let audio_dir = env_path("VICTORY_AUDIO_DIR").or(file.audio_dir).unwrap_or_else(default_audio_dir);
        let cache_dir = env_path("VICTORY_CACHE_DIR")
            .or(file.cache_dir)
            .map_or_else(|| default_dir("cache"), Ok)?;
        let data_dir = env_path("VICTORY_DATA_DIR")
            .or(file.data_dir)
            .map_or_else(|| default_dir("data"), Ok)?;
        Ok(Config {
            game_dir: env_path("VICTORY_GAME_DIR").or(file.game_dir),
            fidelityfx_dir: env_path("VICTORY_FIDELITYFX_DIR").or(file.fidelityfx_dir),
            audio_dir,
            cache_dir,
            data_dir,
            test_titles,
            source,
        })
    }

    /// The game directory, or a helpful error if it is not configured.
    pub fn require_game_dir(&self) -> Result<&Path> {
        self.game_dir.as_deref().context(
            "no game directory configured: set VICTORY_GAME_DIR or [paths].game_dir in \
             victory.toml (see victory.example.toml)",
        )
    }

    /// Returns the executable-relative audio cache, creating it if needed.
    pub fn audio_cache_dir(&self) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.audio_dir)
            .with_context(|| format!("creating audio cache {}", self.audio_dir.display()))?;
        Ok(self.audio_dir.clone())
    }

    /// Returns `<cache>/<sub>`, creating it, after checking the asset policy.
    pub fn cache_subdir(&self, sub: &str) -> Result<PathBuf> {
        subdir(&self.cache_dir, sub)
    }

    /// Returns `<data>/<sub>`, creating it, after checking the asset policy.
    pub fn data_subdir(&self, sub: &str) -> Result<PathBuf> {
        subdir(&self.data_dir, sub)
    }
}

/// The config file explicitly named by the environment, if any. An empty
/// `VICTORY_CONFIG` means unset, like the other path variables.
fn explicit_config_path(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    env("VICTORY_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn subdir(root: &Path, sub: &str) -> Result<PathBuf> {
    let sub = Path::new(sub);
    if sub.is_absolute()
        || sub
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        anyhow::bail!("subdirectory must be a relative path without `.` or `..` components");
    }

    // Resolve the configured root once: it is the authority the caller chose,
    // so a symlink used as the root itself is allowed. Descendants are walked
    // one component at a time and must remain ordinary directories inside it.
    ensure_outside_repo(root)?;
    std::fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("resolving {}", root.display()))?;
    ensure_outside_repo(&canonical_root)?;

    let mut current = canonical_root.clone();
    for component in sub.components() {
        let Component::Normal(name) = component else {
            anyhow::bail!("subdirectory must contain only normal path components");
        };
        current.push(name);
        ensure_outside_repo(&current)?;
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if is_link_or_reparse_point(&metadata) {
                    anyhow::bail!(
                        "refusing cache/data subdirectory {} because it is a symlink or reparse point",
                        current.display()
                    );
                }
                if !metadata.is_dir() {
                    anyhow::bail!(
                        "cache/data subdirectory {} is not a directory",
                        current.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Create only this component. create_dir_all would follow a
                // replaced intermediate link and could escape the chosen root.
                std::fs::create_dir(&current)
                    .or_else(|error| {
                        if error.kind() == std::io::ErrorKind::AlreadyExists {
                            Ok(())
                        } else {
                            Err(error)
                        }
                    })
                    .with_context(|| format!("creating {}", current.display()))?;
                let metadata = std::fs::symlink_metadata(&current)
                    .with_context(|| format!("checking {}", current.display()))?;
                if is_link_or_reparse_point(&metadata) || !metadata.is_dir() {
                    anyhow::bail!(
                        "cache/data subdirectory {} was replaced by a link or non-directory",
                        current.display()
                    );
                }
            }
            Err(error) => {
                return Err(error).with_context(|| format!("checking {}", current.display()));
            }
        }

        current = current
            .canonicalize()
            .with_context(|| format!("resolving {}", current.display()))?;
        if !current.starts_with(&canonical_root) {
            anyhow::bail!(
                "cache/data subdirectory {} resolves outside {}",
                current.display(),
                canonical_root.display()
            );
        }
        ensure_outside_repo(&current)?;
    }
    Ok(current)
}

/// Whether an existing path component redirects traversal through a link.
/// Windows junctions and other mount-point reparse records are included.
fn is_link_or_reparse_point(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// `%LOCALAPPDATA%/victory/<name>` on Windows; elsewhere use the
/// appropriate XDG base directory (or its conventional HOME fallback).
fn default_dir(name: &str) -> Result<PathBuf> {
    default_dir_from(name, |key| std::env::var_os(key))
}

fn default_dir_from(
    name: &str,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    let (xdg, home) = match name {
        "cache" => ("XDG_CACHE_HOME", ".cache"),
        "data" => ("XDG_DATA_HOME", ".local/share"),
        _ => ("XDG_DATA_HOME", ".local/share"),
    };
    let nonempty = |key: &str| env(key).filter(|value| !value.is_empty());
    let base = nonempty("LOCALAPPDATA")
        .or_else(|| nonempty(xdg))
        .map(PathBuf::from)
        .or_else(|| env("HOME").filter(|value| !value.is_empty()).map(|h| PathBuf::from(h).join(home)))
        .context("cannot determine a user directory; set VICTORY_CACHE_DIR and VICTORY_DATA_DIR")?;
    Ok(base.join("victory").join(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn cache_and_persistent_data_use_separate_xdg_directories() {
        let env = |key: &str| match key {
            "XDG_CACHE_HOME" => Some(OsString::from("/tmp/cache")),
            "XDG_DATA_HOME" => Some(OsString::from("/tmp/data")),
            _ => None,
        };
        assert_eq!(default_dir_from("cache", env).unwrap(), PathBuf::from("/tmp/cache/victory/cache"));
        let env = |key: &str| match key {
            "XDG_CACHE_HOME" => Some(OsString::from("/tmp/cache")),
            "XDG_DATA_HOME" => Some(OsString::from("/tmp/data")),
            _ => None,
        };
        assert_eq!(default_dir_from("data", env).unwrap(), PathBuf::from("/tmp/data/victory/data"));
    }

    #[test]
    fn home_fallback_uses_xdg_conventions() {
        let env = |key: &str| (key == "HOME").then(|| OsString::from("/home/user"));
        assert_eq!(default_dir_from("cache", env).unwrap(), PathBuf::from("/home/user/.cache/victory/cache"));
        let env = |key: &str| (key == "HOME").then(|| OsString::from("/home/user"));
        assert_eq!(default_dir_from("data", env).unwrap(), PathBuf::from("/home/user/.local/share/victory/data"));
    }

    #[test]
    fn environment_overrides_file() {
        let file = FilePaths {
            game_dir: Some("from-file".into()),
            cache_dir: Some("cache-from-file".into()),
            ..Default::default()
        };
        let env = |k: &str| (k == "VICTORY_GAME_DIR").then(|| OsString::from("from-env"));
        let cfg = Config::resolve(file, None, env).unwrap();
        assert_eq!(cfg.game_dir.unwrap(), PathBuf::from("from-env"));
        assert_eq!(cfg.cache_dir, PathBuf::from("cache-from-file"));
    }

    #[test]
    fn empty_env_values_are_ignored() {
        let file = FilePaths {
            game_dir: Some("from-file".into()),
            ..Default::default()
        };
        let env = |k: &str| (k == "VICTORY_GAME_DIR").then(OsString::new);
        let cfg = Config::resolve(file, None, env).unwrap();
        assert_eq!(cfg.game_dir.unwrap(), PathBuf::from("from-file"));
    }

    #[test]
    fn empty_test_titles_env_is_ignored() {
        let file = FilePaths {
            test_titles: vec!["from-file".into()],
            ..Default::default()
        };
        let env = |k: &str| (k == "VICTORY_TEST_TITLES").then(OsString::new);
        let cfg = Config::resolve(file, None, env).unwrap();
        assert_eq!(cfg.test_titles, vec![PathBuf::from("from-file")]);
    }

    #[test]
    fn test_titles_env_splits_paths() {
        let value = std::env::join_paths(["first", "second"]).unwrap();
        let file = FilePaths::default();
        let env = |k: &str| (k == "VICTORY_TEST_TITLES").then(|| value.clone());
        let cfg = Config::resolve(file, None, env).unwrap();
        assert_eq!(
            cfg.test_titles,
            vec![PathBuf::from("first"), PathBuf::from("second")]
        );
    }

    #[test]
    fn empty_config_env_is_ignored() {
        let empty = |k: &str| (k == "VICTORY_CONFIG").then(OsString::new);
        assert_eq!(explicit_config_path(empty), None);
        let set = |k: &str| (k == "VICTORY_CONFIG").then(|| OsString::from("custom.toml"));
        assert_eq!(
            explicit_config_path(set),
            Some(PathBuf::from("custom.toml"))
        );
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../victory.example.toml");
        let parsed: FileConfig = toml::from_str(text).unwrap();
        assert!(parsed.paths.game_dir.is_none());
        assert_eq!(parsed.paths.audio_dir.as_deref(), Some(Path::new("../paths/audio")));
    }

    #[test]
    fn cache_and_data_subdirectories_cannot_escape_their_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let data = tmp.path().join("data");
        let cfg = Config {
            cache_dir: cache.clone(),
            data_dir: data.clone(),
            ..Default::default()
        };
        assert!(cfg.cache_subdir("../outside").is_err());
        assert!(cfg.cache_subdir(".").is_err());
        assert!(
            cfg.data_subdir(tmp.path().join("outside").to_str().unwrap())
                .is_err()
        );
        assert!(!tmp.path().join("outside").exists());
        assert!(!cache.join("../outside").exists());
        assert!(!data.join("../outside").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cache_and_data_subdirectories_reject_symlink_escapes() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cache");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("redirect")).unwrap();

        let cfg = Config {
            cache_dir: root.clone(),
            data_dir: root.clone(),
            ..Default::default()
        };
        assert!(cfg.cache_subdir("redirect/generated").is_err());
        assert!(cfg.data_subdir("redirect/generated").is_err());
        assert!(!outside.join("generated").exists());
    }

    #[test]
    fn cache_and_data_subdirectories_create_nested_directories_inside_root() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let cfg = Config {
            cache_dir: cache.clone(),
            data_dir: cache.clone(),
            ..Default::default()
        };
        let nested = cfg.cache_subdir("shaders/translated").unwrap();
        assert!(nested.is_dir());
        assert!(nested.starts_with(cache.canonicalize().unwrap()));
        assert_eq!(cfg.data_subdir("assets/textures").unwrap(), cache.join("assets/textures").canonicalize().unwrap());
    }

    #[test]
    fn cache_inside_repo_is_refused() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("cache");
        let cfg = Config {
            cache_dir: inside,
            ..Default::default()
        };
        assert!(cfg.cache_subdir("x").is_err());
    }

    #[test]
    fn data_inside_repo_is_refused() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
        let cfg = Config {
            data_dir: inside,
            ..Default::default()
        };
        assert!(cfg.data_subdir("x").is_err());
    }
}
