//! `victory`: the command-line front end.
//!
//! Every command reads the user's own files and writes only to stdout or to
//! the user's cache directory (outside the repository).

mod census;
mod audio_cache;
mod prepare;
mod inspect;
#[cfg(all(windows, feature = "diagnostics"))]
mod replay;
mod run;
mod rpf_scan;
mod shader;
mod translate;
#[cfg(windows)]
mod native_pso;
#[cfg(windows)]
mod warm;

use std::num::NonZeroUsize;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "victory",
    version,
    about = "Run an Xbox Series title natively on Windows"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Summarise one PE image: headers, sections, imports, TLS, build id.
    Inspect {
        file: PathBuf,
        /// List every imported function.
        #[arg(long)]
        imports: bool,
        /// List every exported function.
        #[arg(long)]
        exports: bool,
    },
    /// Aggregate the imports of every PE image under the given paths and
    /// show which ones our runtime covers. Defaults to the configured game directory.
    Census {
        paths: Vec<PathBuf>,
        /// Do not count host pass-through as covered.
        #[arg(long)]
        strict: bool,
        /// List every missing `dll!function`, most used first.
        #[arg(long)]
        missing: bool,
    },
    /// List the `dll!export` pairs an import library describes.
    LibExports {
        lib: PathBuf,
        /// List every export, not just per-DLL counts.
        #[arg(long)]
        list: bool,
    },
    /// Find shader containers in files or directories (also inside engine
    /// archives, if uncompressed) and report their layout.
    ShaderInfo {
        paths: Vec<PathBuf>,
        /// Print one line per container found and show why paths were skipped.
        #[arg(short, long)]
        verbose: bool,
        /// Also list the decoded native instructions (implies --verbose).
        #[arg(long)]
        disasm: bool,
        /// Count opcode uses by encoding, operand kinds and modifiers into a TSV file.
        #[arg(long)]
        ops: Option<PathBuf>,
    },
    /// Run every shader found (containers, SGD5 files) through the
    /// translator and report what it cannot handle yet.
    ///
    /// VICTORY_HOST_WAVE overrides the host wave width, including with --warm.
    /// VICTORY_HOST_MAX_WAVE is a compatibility alias. When both values are
    /// valid, VICTORY_HOST_WAVE takes precedence. Zero means unknown width.
    /// For ordinary translation, VICTORY_HOST_RDNA=1 selects RDNA float settings.
    Translate {
        paths: Vec<PathBuf>,
        /// Check emitted DXIL with dxil.dll's validator (`VICTORY_DXIL`,
        /// else the newest Windows SDK's).
        #[arg(long)]
        validate: bool,
        /// Also create a host D3D12 pipeline for each emitted shader.
        #[arg(long)]
        pipelines: bool,
        /// Print one line per program and outcome.
        #[arg(long)]
        list: bool,
        /// Dump the first native BVH ray-traversal shader and stop.
        #[arg(long)]
        dump_one_rt_shader: bool,
        /// Worker threads (default: every logical core).
        #[arg(long, value_parser = parse_jobs)]
        jobs: Option<usize>,
        /// Warm the run's shader cache: a file of shader hashes (the 16
        /// hex digits a run's log names a shader by, anywhere in a line);
        /// the containers with those hashes are translated into the
        /// cache and nothing else is done. Set `VICTORY_HOST_WAVE` and
        /// `VICTORY_VIEW_LIMIT` to what the run's log says of the host.
        #[arg(long)]
        warm: Option<PathBuf>,
    },
    /// Translate every shader found (as `translate` finds them) into the
    /// shader cache, so that no run has to: a few minutes, once per version
    /// of the translator. Translations an earlier build of the same version
    /// cached are made again, and those that came out different counted.
    /// In diagnostics builds, VICTORY_LOG=debug shows skipped paths.
    Shaders {
        paths: Vec<PathBuf>,
        /// Worker threads (default: every logical core).
        #[arg(long, value_parser = parse_jobs)]
        jobs: Option<usize>,
        /// Also write every shader that does not translate to this file,
        /// one line each: hash, where it was found, why.
        #[arg(long)]
        list: Option<PathBuf>,
    },
    /// Make the host pipelines of every pipeline the title ever created
    /// (pipeline recording is on by default; set `VICTORY_PIPELINE_BOOK=0` to
    /// disable it), so that the driver's cache on disk has them before a run
    /// needs one: once per change
    /// of the translator or the driver. Goes on where it was stopped.
    ///
    /// Pipelines that crash or hang the compiler are listed in `warm-bad.txt`
    /// with the current fingerprint and retried automatically after a driver
    /// or translator change. Set `VICTORY_WARM_BAD=0` to ignore `warm-bad.txt`
    /// for this invocation.
    #[cfg(windows)]
    Warm {
        /// Processes at once (default: two thirds of the logical cores).
        #[arg(long, value_parser = parse_jobs)]
        jobs: Option<usize>,
        /// At most this many pipelines.
        #[arg(long)]
        limit: Option<usize>,
        /// Retry pipelines already made or listed in `warm-bad.txt` too.
        #[arg(long)]
        again: bool,
        /// Only pipelines earlier runs drew with, plus imported offline compute PSOs.
        #[arg(long)]
        used: bool,
        /// (What the processes it starts are given.)
        #[arg(long, hide = true)]
        these: Option<String>,
    },
    /// Prepare, map and bind a title executable; with --execute, run it.
    Run {
        exe: PathBuf,
        /// What unimplemented imports do when called.
        #[arg(long, value_enum, default_value_t = Unimplemented::Trap)]
        unimplemented: Unimplemented,
        /// Disable host pass-through (everything must be implemented by us).
        #[arg(long)]
        strict: bool,
        /// Actually start the title. Without it, stop after binding.
        #[arg(long)]
        execute: bool,
        /// The console model the title sees (device type, memory).
        #[arg(long, value_enum, default_value_t = Console::SeriesS)]
        console: Console,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Run a captured frame's GPU work again (diagnostics builds; see
    /// docs/replay.md).
    #[cfg(all(windows, feature = "diagnostics"))]
    Replay(replay::Replay),
    /// Inflate every entry stream of one of the title's RPF9 archives (names
    /// are not known: streams are listed by offset) into a folder of yours.
    RpfScan {
        archive: PathBuf,
        /// Folder for index.txt, labels.tsv and the streams written.
        #[arg(long)]
        out: PathBuf,
        /// Write the streams holding this text, or this `0x`-prefixed
        /// little-endian u32 (a label or name hash); repeatable.
        #[arg(long)]
        find: Vec<String>,
        /// Write every stream.
        #[arg(long)]
        all: bool,
        /// List the labels of every text database found (hash, string).
        #[arg(long)]
        labels: bool,
    },
    /// Pre-decode XMA2 streams from game audio/WAVE resources into the persistent audio cache.
    AudioCache {
        /// Files or directories to scan (defaults to the configured game directory).
        paths: Vec<PathBuf>,
    },
    /// Translate and cache all supported game assets in one pass before launching.
    /// Builds shader/audio caches, native shader catalogs and (on Windows)
    /// pipelines recorded by earlier runs. Unhandled assets still use runtime fallbacks.
    Prepare {
        /// Game directory or asset roots (defaults to the configured game directory).
        paths: Vec<PathBuf>,
        /// Explicit game directory or asset root; repeat to add more roots.
        /// When supplied, these paths are used instead of the configured game_dir.
        #[arg(long = "path", value_name = "PATH")]
        path: Vec<PathBuf>,
        /// Worker threads for shader translation and pipeline warming.
        #[arg(long, value_parser = parse_jobs)]
        jobs: Option<usize>,
    },
    /// Show the resolved configuration and check it.
    Config,
}

#[derive(Clone, Copy, ValueEnum)]
enum Unimplemented {
    Trap,
    Zero,
}

#[derive(Clone, Copy, ValueEnum)]
enum Console {
    SeriesX,
    SeriesS,
}

fn parse_jobs(value: &str) -> Result<usize, &'static str> {
    value
        .parse::<NonZeroUsize>()
        .map(NonZeroUsize::get)
        .map_err(|_| "expected a worker count of 1 or more")
}

fn main() -> Result<()> {
    victory_core::logging::init("info");
    // The audio recorder `run` starts for `VICTORY_AUDIO_CAPTURE`.
    #[cfg(all(windows, feature = "diagnostics"))]
    if victory_hle::modules::audio::capture::child() {
        return Ok(());
    }
    let cli = Cli::parse();
    match cli.command {
        Command::Inspect {
            file,
            imports,
            exports,
        } => inspect::run(&file, imports, exports),
        Command::Census {
            paths,
            strict,
            missing,
        } => census::run(paths, strict, missing),
        Command::LibExports { lib, list } => inspect::lib_exports(&lib, list),
        Command::ShaderInfo {
            paths,
            verbose,
            disasm,
            ops,
        } => shader::run(paths, verbose || disasm, disasm, ops),
        Command::Translate {
            paths,
            validate,
            pipelines,
            list,
            dump_one_rt_shader,
            jobs,
            warm,
        } => {
            // `VICTORY_VIEW_LIMIT=<null slot>`: translate as on a host whose view heap is capped
            if let Some(n) = std::env::var("VICTORY_VIEW_LIMIT").ok().and_then(|v| v.parse().ok()) {
                victory_shader::emit::set_view_heap_limit(n);
            }
            let wave = translate::host_wave::select(
                std::env::var_os("VICTORY_HOST_WAVE").as_deref(),
                std::env::var_os("VICTORY_HOST_MAX_WAVE").as_deref(),
                |message| eprintln!("{message}"),
            );
            if let Some(file) = warm {
                return translate::warm(paths, &file, jobs, wave);
            }
            translate::run(paths, validate, pipelines, list, jobs, wave, dump_one_rt_shader)
        }
        Command::Shaders { paths, jobs, list } => translate::precompile(paths, jobs, list),
        #[cfg(windows)]
        Command::Warm { jobs, limit, again, used, these } => warm::run(jobs, limit, again, used, these),
        Command::Run {
            exe,
            unimplemented,
            strict,
            execute,
            console,
            title_args,
        } => {
            victory_hle::runtime::set_title_args(title_args);
            run::run(&exe, unimplemented, strict, execute, console)
        }
        #[cfg(all(windows, feature = "diagnostics"))]
        Command::Replay(options) => replay::run(options),
        Command::RpfScan { archive, out, find, all, labels } => {
            victory_core::ensure_output_path(&out)?;
            rpf_scan::run(&archive, &out, &find, all, labels)
        },
        Command::AudioCache { paths } => audio_cache::run(paths),
        Command::Prepare { paths, path, jobs } => {
            // --path is an explicit override for a missing or incorrect
            // configured game_dir. Multiple --path values are supported.
            let paths = if path.is_empty() { paths } else { path };
            prepare::run(paths, jobs)
        },
        Command::Config => show_config(),
    }
}

fn show_config() -> Result<()> {
    let cfg = victory_core::Config::load()?;
    let status = |p: &Option<PathBuf>| match p {
        Some(p) if p.exists() => format!("{}", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    };
    println!(
        "config file : {}",
        cfg.source
            .as_ref()
            .map_or("(none)".into(), |p| p.display().to_string())
    );
    println!("game_dir    : {}", status(&cfg.game_dir));
    println!("fidelityfx  : {}", status(&cfg.fidelityfx_dir));
    println!("audio_dir   : {}", cfg.audio_dir.display());
    println!("cache_dir   : {}", cfg.cache_dir.display());
    println!("data_dir    : {}", cfg.data_dir.display());
    check_policy(
        cfg.game_dir.as_ref(),
        [&cfg.audio_dir, &cfg.cache_dir, &cfg.data_dir],
    )
}

/// Game inputs stay outside the source tree; generated outputs may use its
/// ignored target directory.
fn check_policy(game_dir: Option<&PathBuf>, outputs: [&PathBuf; 3]) -> Result<()> {
    let mut violations = 0;
    if let Some(path) = game_dir
        && let Err(error) = victory_core::ensure_outside_repo(path)
    {
        eprintln!("POLICY VIOLATION: {error}");
        violations += 1;
    }
    for path in outputs {
        if let Err(error) = victory_core::ensure_output_path(path) {
            eprintln!("POLICY VIOLATION: {error}");
            violations += 1;
        }
    }
    anyhow::ensure!(violations == 0, "{violations} policy violation(s)");
    Ok(())
}

/// Paths given on the command line, or the configured game directory.
pub(crate) fn default_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if !paths.is_empty() {
        return Ok(paths);
    }
    let cfg = victory_core::Config::load()?;
    let all: Vec<PathBuf> = cfg.game_dir.into_iter().collect();
    anyhow::ensure!(
        !all.is_empty(),
        "no paths given and none configured (see victory.example.toml)"
    );
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_check_fails_on_a_path_inside_the_repo() {
        let outside = tempfile::tempdir().unwrap();
        let outside = outside.path().to_path_buf();
        let inside = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cache");
        assert!(check_policy(None, [&outside, &outside, &outside]).is_ok());
        let err = check_policy(None, [&outside, &inside, &inside]).unwrap_err();
        assert_eq!(err.to_string(), "2 policy violation(s)");
    }
}
