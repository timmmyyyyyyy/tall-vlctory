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
    let roots = crate::default_paths(paths.clone())?;

    println!("== 1/4: translating shaders into the persistent shader cache ==");
    crate::translate::precompile(paths.clone(), jobs, None)?;

    println!("== 2/4: pre-decoding XMA2 audio into the persistent audio cache ==");
    crate::audio_cache::run(paths)?;

    #[cfg(windows)]
    {
        println!("== 3/4: preparing native graphics shader catalogs ==");
        for root in &roots {
            if root.is_dir() {
                if let Some(index) = crate::native_pso::prepare(&cfg, root)? {
                    println!("native shader index: {}", index.display());
                }
            }
        }

        println!("== 4/4: warming pipelines recorded by earlier runs ==");
        crate::warm::run(jobs, None, false, true, None)?;
    }

    #[cfg(not(windows))]
    {
        let _ = (&cfg, &roots);
        println!("== 3/3: native D3D12 pipeline warming is available on Windows ==");
    }

    println!("Preparation complete. Launch the title normally; runtime fallbacks remain enabled.");
    Ok(())
}
