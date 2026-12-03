//! One-shot preparation of all offline game-derived translations and caches.

use std::path::PathBuf;

use anyhow::Result;

/// Build the reusable caches once before launching the title.
///
/// Shader translations and audio decodes are content-addressed and reused by
/// later runs. On Windows, also prepare the native shader source catalog and
/// warm pipelines recorded by earlier runs. Live runtime fallbacks remain
/// available for assets or pipelines not found during this pass.
pub(crate) fn run(paths: Vec<PathBuf>, jobs: Option<usize>) -> Result<()> {
    let cfg = victory_core::Config::load()?;
    // Explicit roots take precedence; otherwise use the one configured game.
    // A missing game directory is valid for cache-only preparation: initialize
    // every configured output location and warm anything already recorded.
    let roots = if paths.is_empty() {
        cfg.game_dir.iter().cloned().collect::<Vec<_>>()
    } else {
        paths
    };

    let audio_cache = cfg.audio_cache_dir()?;
    let shader_cache = cfg.cache_subdir("shaders")?;
    victory_core::ensure_output_path(&cfg.data_dir)?;
    std::fs::create_dir_all(&cfg.data_dir)?;
    victory_core::ensure_output_path(&cfg.data_dir)?;

    if roots.is_empty() {
        println!("No game directory configured; skipping game-asset scans.");
        println!("audio cache: {}", audio_cache.display());
        println!("shader cache: {}", shader_cache.display());
    } else {
        println!("shader cache: {}", shader_cache.display());
        println!("== 1/4: translating shaders into the persistent shader cache ==");
        crate::translate::precompile(roots.clone(), jobs, None)?;

        println!("== 2/4: pre-decoding XMA2 audio into the persistent audio cache ==");
        crate::audio_cache::run(roots.clone())?;
    }

    #[cfg(windows)]
    {
        if !roots.is_empty() {
            println!("== 3/4: preparing native graphics shader catalogs ==");
            for root in &roots {
                if root.is_dir() {
                    if let Some(index) = crate::native_pso::prepare(&cfg, root)? {
                        println!("native shader index: {}", index.display());
                    }
                }
            }
        }

        println!("== 4/4: warming pipelines recorded by earlier runs ==");
        crate::warm::run(jobs, None, false, true, None)?;
    }

    #[cfg(not(windows))]
    {
        let _ = (&cfg, &roots);
        println!("Native D3D12 pipeline warming is available on Windows.");
    }

    println!("Preparation complete. Launch the title normally; runtime fallbacks remain enabled.");
    Ok(())
}
