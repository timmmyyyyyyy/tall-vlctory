//! One-shot preparation of all offline game-derived translations and caches.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;

/// Run a preparation phase with a heartbeat so long-running scans and driver
/// work never leave the terminal looking idle.
fn with_progress<T>(label: &'static str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let started = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let heartbeat_stop = stop.clone();
    println!("{label} — in progress");
    let heartbeat = std::thread::spawn(move || {
        while !heartbeat_stop.load(Ordering::Acquire) {
            std::thread::park_timeout(Duration::from_secs(5));
            if heartbeat_stop.load(Ordering::Acquire) { break; }
            let elapsed = started.elapsed().as_secs();
            eprint!("\rPreparing: {label} — still in progress ({elapsed}s)");
            let _ = std::io::stderr().flush();
        }
    });
    let result = work();
    stop.store(true, Ordering::Release);
    heartbeat.thread().unpark();
    let _ = heartbeat.join();
    match result {
        Ok(value) => {
            eprintln!("\rPreparing: {label} — complete ({:.0}s)                         ", started.elapsed().as_secs_f64());
            Ok(value)
        }
        Err(error) => {
            eprintln!("\rPreparing: {label} — failed ({:.0}s)                           ", started.elapsed().as_secs_f64());
            Err(error)
        }
    }
}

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

    let _audio_cache = cfg.audio_cache_dir()?;
    let _shader_cache = cfg.cache_subdir("shaders")?;
    victory_core::ensure_output_path(&cfg.data_dir)?;
    std::fs::create_dir_all(&cfg.data_dir)?;
    victory_core::ensure_output_path(&cfg.data_dir)?;

    if roots.is_empty() {
        println!("No game directory configured; skipping game-asset scans.");

    } else {
        with_progress("1/4 translating and caching shaders", || {
            crate::translate::precompile(roots.clone(), jobs, None)
        })?;

        with_progress("2/4 scanning and caching audio", || {
            crate::audio_cache::run(roots.clone())
        })?;
    }

    #[cfg(windows)]
    {
        if !roots.is_empty() {
            with_progress("3/4 extracting native graphics shaders and compute PSOs", || {
                let existing_roots: Vec<_> = roots.iter()
                    .filter(|root| root.is_dir())
                    .cloned()
                    .collect();
                if !existing_roots.is_empty() {
                    let _ = crate::native_pso::prepare_many(&cfg, &existing_roots)?;
                }
                Ok(())
            })?;
        }

        with_progress("4/4 translating and warming recorded plus offline compute pipelines", || {
            crate::warm::run(jobs, None, false, true, None)
        })?;
    }

    #[cfg(not(windows))]
    {
        let _ = (&cfg, &roots);
        println!("Native D3D12 pipeline warming is available on Windows.");
    }

    println!("Preparation complete. Launch the title normally; runtime fallbacks remain enabled.");
    Ok(())
}
