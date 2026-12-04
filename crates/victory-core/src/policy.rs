//! Runtime path policy for game inputs and generated outputs.
//!
//! Game inputs stay outside the source tree. Generated artifacts may live
//! under the repository's ignored `target/` directory (normally
//! `target/paths/`); all other repository paths remain protected. The static
//! half of the policy is `cargo xtask policy`, which checks what Git tracks.

use std::path::{Component, Path, PathBuf};

/// Marker file at the root of the source tree.
pub const ROOT_MARKER: &str = ".victory-root";

/// The source tree this binary was compiled from.
fn compiled_workspace_root() -> PathBuf {
    // crates/victory-core -> workspace root
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error(
        "refusing to use {path}: it is inside the VIctory source tree ({root}). Keep game inputs \
         outside the repository; put generated outputs under its ignored target/ directory \
         (see docs/asset-policy.md)"
    )]
    InsideRepo { path: PathBuf, root: PathBuf },
    #[error("cannot resolve {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Returns `Ok` only if `path` is outside every VIctory source tree.
///
/// `path` does not have to exist yet. Two checks are made:
/// 1. it is not below the source tree this binary was built from;
/// 2. none of its ancestors contains the [`ROOT_MARKER`] file (catches
///    other clones/copies of the repository).
pub fn ensure_outside_repo(path: &Path) -> Result<(), PolicyError> {
    let resolved = resolve(path)?;

    if let Ok(root) = std::fs::canonicalize(compiled_workspace_root())
        && root.join(ROOT_MARKER).is_file()
        && resolved.starts_with(&root)
    {
        // target/ is an explicitly trusted workspace-local data area. Paths
        // there are permitted even when a caller uses the input-path guard:
        // some generated/runtime assets (for example images) enter through
        // APIs that historically used ensure_outside_repo.
        if is_workspace_target(&resolved, &root) {
            return Ok(());
        }
        return Err(PolicyError::InsideRepo {
            path: path.to_path_buf(),
            root,
        });
    }

    for ancestor in resolved.ancestors() {
        if ancestor.join(ROOT_MARKER).is_file() {
            if is_workspace_target(&resolved, ancestor) {
                return Ok(());
            }
            return Err(PolicyError::InsideRepo {
                path: path.to_path_buf(),
                root: ancestor.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// Whether a resolved path is beneath the repository's explicitly allowed target/ tree.
fn is_workspace_target(path: &Path, root: &Path) -> bool {
    path.starts_with(root.join("target"))
}

/// Checks a destination for generated data.
///
/// Destinations outside VIctory repositories are allowed. Inside a VIctory
/// repository, generated data is allowed only beneath its ignored `target/`
/// directory; source files and other repository paths remain protected.
pub fn ensure_output_path(path: &Path) -> Result<(), PolicyError> {
    let resolved = resolve(path)?;
    for ancestor in resolved.ancestors() {
        if ancestor.join(ROOT_MARKER).is_file() {
            if resolved.starts_with(ancestor.join("target")) {
                return Ok(());
            }
            return Err(PolicyError::InsideRepo {
                path: path.to_path_buf(),
                root: ancestor.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// Canonicalizes the longest existing prefix of `path` and re-appends the
/// rest, so that paths which do not exist yet can still be compared.
fn resolve(path: &Path) -> Result<PathBuf, PolicyError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| PolicyError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .join(path)
    };

    let mut existing = absolute.as_path();
    let mut rest = Vec::new();
    loop {
        match std::fs::canonicalize(existing) {
            Ok(canon) => {
                let mut out = canon;
                for component in rest.iter().rev() {
                    out.push(component);
                }
                return Ok(normalize(&out));
            }
            Err(source) => match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name.to_os_string());
                    existing = parent;
                }
                // `file_name()` is None for a trailing `..`; keep it so `normalize` resolves it.
                (Some(parent), None) if existing.ends_with("..") => {
                    rest.push("..".into());
                    existing = parent;
                }
                _ => {
                    return Err(PolicyError::Io {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            },
        }
    }
}

/// Removes `.` and resolves `..` lexically (only used on the non-existing tail).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_paths_inside_this_repo() {
        let inside = compiled_workspace_root().join("cache").join("textures");
        assert!(matches!(
            ensure_outside_repo(&inside),
            Err(PolicyError::InsideRepo { .. })
        ));
        let sneaky = std::env::temp_dir().join("..").join("x"); // sanity: no panic
        let _ = ensure_outside_repo(&sneaky);
    }

    #[test]
    fn allows_paths_under_target_even_through_the_input_guard() {
        let root = compiled_workspace_root();
        for path in [
            root.join("target/paths/images"),
            root.join("target/paths/audio"),
            root.join("target/diag/generated/input-like-assets"),
        ] {
            ensure_outside_repo(&path).unwrap();
        }
    }

    #[test]
    fn rejects_dotdot_escapes_back_into_repo() {
        let root = compiled_workspace_root();
        let path = root
            .join("crates")
            .join("..")
            .join("not-yet-created")
            .join("out");
        assert!(ensure_outside_repo(&path).is_err());
    }

    #[test]
    fn allows_generated_outputs_under_this_repos_ignored_target() {
        let path = compiled_workspace_root().join("target/paths/shaders/new-entry");
        ensure_output_path(&path).unwrap();
    }

    #[test]
    fn rejects_generated_outputs_in_repository_source_tree() {
        let path = compiled_workspace_root().join("cache/shaders");
        assert!(matches!(
            ensure_output_path(&path),
            Err(PolicyError::InsideRepo { .. })
        ));
    }

    #[test]
    fn rejects_other_clones_via_marker() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(ROOT_MARKER), "").unwrap();
        assert!(ensure_outside_repo(&tmp.path().join("cache")).is_err());
    }

    #[test]
    fn allows_generated_outputs_under_another_clones_ignored_target() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(ROOT_MARKER), "").unwrap();
        ensure_output_path(&tmp.path().join("target/paths/shaders")).unwrap();
        assert!(ensure_output_path(&tmp.path().join("cache/shaders")).is_err());
    }

    #[test]
    fn accepts_unrelated_directories() {
        let tmp = tempfile::tempdir().unwrap();
        ensure_outside_repo(&tmp.path().join("does").join("not").join("exist")).unwrap();
    }

    #[test]
    fn resolves_dot_dot_in_a_path_that_does_not_exist_yet() {
        let base = std::env::temp_dir().join("victory-policy-no-such");
        let path = base.join("a").join("..").join("b");
        let resolved = resolve(&path).expect("a `..` in the missing tail must resolve lexically");
        assert_eq!(resolved, resolve(&base.join("b")).unwrap());
    }
}
