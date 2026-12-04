//! `victory warm`: host pipelines made ahead of a run (`known_pipelines`), in
//! processes of their own: a compiler that crashes or hangs costs one pipeline.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use victory_hle::known_pipelines as known;

/// Pipelines a process makes before another takes its place: the compiler's
/// and the translations' memory goes with it.
const AT_ONCE: usize = 40;
/// A pipeline that takes longer is taken for one the compiler hangs on.
const LONGEST: Duration = Duration::from_secs(180);

/// As the runs count one that takes long.
const SLOW_MS: f64 = 1000.0;

static WORKER_TRANSLATED: AtomicU64 = AtomicU64::new(0);
static WORKER_COMPILED: AtomicU64 = AtomicU64::new(0);
static WORKER_REUSED: AtomicU64 = AtomicU64::new(0);

fn folder() -> Result<PathBuf> {
    let cfg = victory_core::Config::load()?;
    cfg.cache_subdir("pipelines")
}

/// Missing state files represent a fresh cache. Any other read/decoding error
/// must be surfaced: in particular, ignoring an unreadable bad-pipeline list
/// would retry pipelines previously recorded as crashing or hanging.
fn read_state_file(path: &Path) -> Result<String> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error).with_context(|| format!("reading pipeline state {}", path.display())),
    };
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let read = std::io::Read::read(&mut file, &mut chunk)
            .with_context(|| format!("reading pipeline state {}", path.display()))?;
        if read == 0 {
            break;
        }
        bytes.try_reserve(read)
            .with_context(|| format!("allocating pipeline state {}", path.display()))?;
        bytes.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(bytes)
        .with_context(|| format!("reading pipeline state {} as UTF-8", path.display()))
}

/// Preserve the first state-file write failure across all worker callbacks.
fn remember_state_write_error(
    first_error: &Mutex<Option<anyhow::Error>>,
    path: &Path,
    result: std::io::Result<()>,
) {
    if let Err(error) = result {
        let mut first_error = lock(first_error);
        if first_error.is_none() {
            *first_error = Some(
                anyhow::Error::new(error)
                    .context(format!("writing pipeline state {}", path.display())),
            );
        }
    }
}

struct PipelineSelection<'a> {
    done: &'a HashSet<&'a str>,
    bad: &'a HashSet<String>,
    early: &'a HashSet<&'a str>,
    offline: &'a HashSet<String>,
    again: bool,
    used: bool,
    limit: Option<usize>,
}

fn select_pipelines(keys: &[String], selection: &PipelineSelection<'_>) -> Result<Vec<usize>> {
    let PipelineSelection { done, bad, early, offline, again, used, limit } = selection;
    let selected = |n: usize| {
        let key = keys[n].as_str();
        (*again || !done.contains(key))
            && (*again || !bad.contains(key))
            && (!*used || early.contains(key) || offline.contains(key))
    };
    let count = (0..keys.len()).filter(|&n| selected(n)).count();
    let mut all = Vec::new();
    all.try_reserve_exact(count)
        .context("allocating the selected pipeline list")?;
    // Those earlier runs drew with first, the others in no order (by key).
    all.extend((0..keys.len()).filter(|&n| selected(n)));
    all.sort_by_key(|&n| (
        !early.contains(keys[n].as_str()),
        !offline.contains(keys[n].as_str()),
        &keys[n],
    ));
    all.truncate(limit.unwrap_or(usize::MAX));
    Ok(all)
}

pub fn run(jobs: Option<usize>, limit: Option<usize>, again: bool, used: bool, these: Option<String>) -> Result<()> {
    let dir = folder()?;
    if let Some(these) = these {
        return make(&dir, &these);
    }
    let began = Instant::now();
    victory_hle::known_pipelines::use_translations(dir.with_file_name("shaders"));
    let fingerprint = known::fingerprint();
    let done_file = dir.join("warm-done.txt");
    let bad_file = dir.join(known::WARM_BAD_FILE);
    let keys = known::keys(&dir);
    let listed = read_state_file(&done_file)?;
    let mut done: HashSet<&str> = HashSet::new();
    for line in listed.lines() {
        if let Some((of, key)) = line.split_once(' ')
            && of == fingerprint
        {
            done.insert(key);
        }
    }
    let bad: HashSet<String> = if known::bad_list_disabled() {
        HashSet::new()
    } else {
        let text = read_state_file(&bad_file)?;
        known::parse_bad_keys(&text, &fingerprint)
    };
    let early_file = dir.join("early-pipelines.txt");
    let early = read_state_file(&early_file)?;
    let early: HashSet<&str> = early.lines().collect();
    let provenance_file = dir.join("offline-compute-provenance.txt");
    let provenance = read_state_file(&provenance_file)?;
    let offline: HashSet<String> = provenance.lines()
        .filter_map(|line| line.split('\t').nth(1))
        .filter(|key| key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_owned)
        .collect();
    let known_keys: HashSet<&str> = keys.iter().map(String::as_str).collect();
    let offline_known = offline.iter().filter(|key| known_keys.contains(key.as_str())).count();
    let completed_known = done.intersection(&known_keys).count();
    let completed_orphaned = done.len().saturating_sub(completed_known);
    let bad_known = bad.iter().filter(|key| known_keys.contains(key.as_str())).count();
    let bad_orphaned = bad.len().saturating_sub(bad_known);
    let early_known = early.intersection(&known_keys).count();
    let early_orphaned = early.len().saturating_sub(early_known);
    let all = select_pipelines(
        &keys,
        &PipelineSelection { done: &done, bad: &bad, early: &early, offline: &offline, again, used, limit },
    )?;
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let jobs = jobs.unwrap_or(cores * 2 / 3).max(1);
    println!(
        "{} pipelines recorded ({} offline compute), {} previously attempted ({} orphaned), {} quarantined ({} orphaned), {} marked early-use ({} orphaned); {} warm-done skips; {} to attempt, {jobs} processes; fingerprint {fingerprint}",
        keys.len(),
        offline_known,
        completed_known,
        completed_orphaned,
        bad_known,
        bad_orphaned,
        early_known,
        early_orphaned,
        if again { 0 } else { completed_known },
        all.len()
    );
    if used && !keys.is_empty() && early_known == 0 && offline_known == 0 {
        eprintln!(
            "No recorded pipelines are marked for early use: {} has no matching keys. A normal title run must record pipeline use before prepare's used-only warm-up can select anything.",
            early_file.display()
        );
    }
    if keys.is_empty() {
        let pipeline_file = dir.parent().unwrap_or(&dir).join("pso").join("pso_recipes.bin");
        let detail = match std::fs::metadata(&pipeline_file) {
            Ok(metadata) if metadata.len() <= 16 => "the database has no complete recipe records",
            Ok(_) => "the database contains no complete recipe records",
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "the database does not exist yet",
            Err(_) => "the database metadata could not be read",
        };
        eprintln!(
            "No recorded pipelines: {} ({}). Existing known-pipelines.bin entries are migrated automatically; pipeline recording is on by default. Run the title normally to record pipelines, then prepare again. Set VICTORY_PIPELINE_BOOK=0 only to disable recording.",
            pipeline_file.display(),
            detail
        );
    }
    WORKER_TRANSLATED.store(0, Ordering::Relaxed);
    WORKER_COMPILED.store(0, Ordering::Relaxed);
    WORKER_REUSED.store(0, Ordering::Relaxed);
    let state = Mutex::new((Vec::<f64>::new(), 0usize, 0usize));
    let done_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&done_file)?);
    // (Read back by the runs: these are made beside the others, not before.)
    let slow_file = dir.join("slow-pipelines.txt");
    let slow_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&slow_file)?);
    let bad_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&bad_file)?);
    let write_error = Mutex::new(None);
    let workers = run_batches(
        &all,
        jobs,
        start_worker,
        |n, ms, there| {
            if ms >= SLOW_MS {
                let result = writeln!(lock(&slow_out), "\n{} {ms:.0}", keys[n]);
                remember_state_write_error(&write_error, &slow_file, result);
            }
            let mut state = lock(&state);
            state.0.push(ms);
            state.1 += usize::from(!there);
            let count = state.0.len();
            if count.is_multiple_of(1000) {
                println!("{count} of {}, {:.0} s", all.len(), began.elapsed().as_secs_f64());
            }
            drop(state);
            let result = writeln!(lock(&done_out), "{fingerprint} {}", keys[n]);
            remember_state_write_error(&write_error, &done_file, result);
        },
        |n, why| {
            println!("pipeline {n} {}: {why}", keys[n]);
            let result = writeln!(
                lock(&bad_out),
                "{}",
                known::format_bad_entry(&keys[n], &fingerprint, &why)
            );
            remember_state_write_error(&write_error, &bad_file, result);
            lock(&state).2 += 1;
        },
    );
    if let Some(error) = lock(&write_error).take() {
        return Err(error);
    }
    workers?;
    let (mut times, refused, crashed) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    times.sort_by(f64::total_cmp);
    let at = |q: f64| times.get((times.len() as f64 * q) as usize).copied().unwrap_or(0.0);
    println!(
        "warm results: translated {}, compiled {} (CreateCompute/GraphicsPipelineState), reused {} (loaded from host-pipelines.bin); {} skipped by warm-done.txt",
        WORKER_TRANSLATED.load(Ordering::Relaxed),
        WORKER_COMPILED.load(Ordering::Relaxed),
        WORKER_REUSED.load(Ordering::Relaxed),
        if again { 0 } else { completed_known }
    );
    println!(
        "{} attempts completed in {:.0} s ({refused} produced no host pipeline, {crashed} worker processes ended abnormally); ms each: median {:.1}, p90 {:.1}, p99 {:.1}, most {:.0}, sum {:.0} s",
        times.len(),
        began.elapsed().as_secs_f64(),
        at(0.5),
        at(0.9),
        at(0.99),
        times.last().copied().unwrap_or(0.0),
        times.iter().sum::<f64>() / 1e3
    );
    Ok(())
}

fn run_batches(
    all: &[usize],
    jobs: usize,
    start: impl Fn(&[usize]) -> Result<Child> + Sync,
    each: impl Fn(usize, f64, bool) + Sync,
    bad: impl Fn(usize, String) + Sync,
) -> Result<()> {
    let chunks: Vec<&[usize]> = all.chunks(AT_ONCE).collect();
    let next = AtomicUsize::new(0);
    // Stop launching workers after a setup failure. In-flight workers can still report.
    let failure = OnceLock::new();
    std::thread::scope(|s| {
        for _ in 0..jobs.min(chunks.len()) {
            s.spawn(|| {
                while let Some(&chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let mut rest = chunk;
                    while !rest.is_empty() {
                        if failure.get().is_some() {
                            return;
                        }
                        let outcome = start(rest)
                            .context("could not start warm worker")
                            .and_then(|process| child(process, &each));
                        match outcome {
                            Ok(Some((made, active, why))) => {
                                // Prefer the exact pipeline announced immediately before
                                // entering the driver. Completed-report counts alone can
                                // misidentify a crash if an entry was skipped.
                                let failed_at = active
                                    .and_then(|n| rest.iter().position(|&candidate| candidate == n))
                                    .unwrap_or_else(|| made.min(rest.len()));
                                let Some(&n) = rest.get(failed_at) else {
                                    break;
                                };
                                bad(n, why);
                                rest = &rest[failed_at + 1..];
                            }
                            Ok(None) => break,
                            Err(error) => {
                                let _ = failure.set(error);
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    failure.into_inner().map_or(Ok(()), Err)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn start_worker(these: &[usize]) -> Result<Child> {
    use std::os::windows::process::CommandExt;
    const IDLE_PRIORITY_CLASS: u32 = 0x40;
    let exe = std::env::current_exe().context("could not locate the warm worker executable")?;
    let list: Vec<String> = these.iter().map(usize::to_string).collect();
    Command::new(&exe)
        .args(["warm", "--these", &list.join(",")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .creation_flags(IDLE_PRIORITY_CLASS)
        .spawn()
        .with_context(|| format!("could not spawn {}", exe.display()))
}

/// On abnormal exit, return completed reports, the active pipeline if known, and the exit reason.
fn child(mut process: Child, mut each: impl FnMut(usize, f64, bool)) -> Result<Option<(usize, Option<usize>, String)>> {
    let Some(out) = process.stdout.take() else {
        let _ = process.kill();
        process.wait().context("warm worker stdout unavailable, failed to reap worker")?;
        anyhow::bail!("warm worker stdout unavailable");
    };
    let process = Mutex::new(process);
    let (heard, over) = (Mutex::new(Instant::now()), AtomicBool::new(false));
    let hung = AtomicBool::new(false);
    let mut made = 0;
    let mut active = None;
    std::thread::scope(|s| {
        s.spawn(|| {
            while !over.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                if lock(&heard).elapsed() > LONGEST {
                    hung.store(true, Ordering::Relaxed);
                    let _ = lock(&process).kill();
                    return;
                }
            }
        });
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            *lock(&heard) = Instant::now();
            let mut words = line.split_whitespace();
            match words.next() {
                Some("at") => {
                    active = words.next().and_then(|n| n.parse().ok());
                }
                Some("made")
                    if let (Some(n), Some(ms), Some(there)) =
                        (words.next(), words.next(), words.next())
                    && let (Ok(n), Ok(ms)) = (n.parse(), ms.parse()) =>
                {
                    made += 1;
                    active = None;
                    each(n, ms, there == "1");
                }
                Some("stats") => {
                    let translated = words.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                    let compiled = words.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                    let reused = words.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                    WORKER_TRANSLATED.fetch_add(translated, Ordering::Relaxed);
                    WORKER_COMPILED.fetch_add(compiled, Ordering::Relaxed);
                    WORKER_REUSED.fetch_add(reused, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        over.store(true, Ordering::Relaxed);
    });
    let status = lock(&process).wait();
    let well = status.as_ref().is_ok_and(|s| s.success());
    if well {
        return Ok(None);
    }
    if status.as_ref().is_ok_and(|s| s.code() == Some(2)) {
        let input = active.map_or_else(
            || "pipeline warm-up sidecars".to_owned(),
            |n| format!("pipeline record {n}"),
        );
        anyhow::bail!(
            "warm worker rejected {input}; see the worker input error above (it was not quarantined as a driver failure)"
        );
    }
    let why = if hung.load(Ordering::Relaxed) {
        format!("hung for {} s", LONGEST.as_secs())
    } else {
        status.map_or_else(|e| e.to_string(), |s| format!("{s}"))
    };
    Ok(Some((made, active, why)))
}

/// What such a process does.
fn make(dir: &Path, these: &str) -> Result<()> {
    let these: Vec<usize> = these.split(',').map(|n| n.parse().context("--these")).collect::<Result<_>>()?;
    let cfg = victory_core::Config::load()?;
    victory_hle::known_pipelines::use_translations(cfg.cache_subdir("shaders")?);
    let mut out = std::io::stdout();
    let (mut reported_loaded, mut reported_made) = known::host_pipeline_counts();
    let mut reported_translated = known::translated_count();
    if let Err(error) = known::make(dir, &these, |n, came| {
        let told = match came {
            None => writeln!(out, "at {n}"),
            Some((ms, there)) => {
                let result = writeln!(out, "made {n} {ms:.2} {}", u8::from(there));
                let (loaded, made) = known::host_pipeline_counts();
                let translated = known::translated_count();
                let stats = writeln!(
                    out,
                    "stats {} {} {}",
                    translated.saturating_sub(reported_translated),
                    made.saturating_sub(reported_made),
                    loaded.saturating_sub(reported_loaded)
                );
                reported_loaded = loaded;
                reported_made = made;
                reported_translated = translated;
                result.and(stats)
            }
        };
        if told.and_then(|()| out.flush()).is_err() {
            // Whoever asked is gone.
            std::process::exit(1);
        }
    }) {
        // Exit 2 is reserved for invalid/unreadable warm-up input. The parent
        // must stop and report this rather than quarantining the record as a
        // driver crash, which would poison warm-bad.txt.
        eprintln!("warm worker input error: {error:#}");
        std::process::exit(2);
    }
    // Without what a run's end does (nothing to save, the host's threads).
    let _ = out.flush();
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;

    fn fake_child(script: &str, stdout: Stdio) -> Result<Child> {
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe");
        Ok(Command::new(cmd)
            .args(["/d", "/c"])
            .raw_arg(script)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::null())
            .spawn()?)
    }

    #[test]
    fn missing_pipeline_state_files_are_fresh_but_corrupt_files_fail() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing-state.txt");
        assert_eq!(read_state_file(&missing).unwrap(), "");

        let state = root.path().join("state.txt");
        std::fs::write(&state, "fingerprint pipeline-key\n").unwrap();
        assert_eq!(read_state_file(&state).unwrap(), "fingerprint pipeline-key\n");

        std::fs::write(&state, [0xff, 0xfe]).unwrap();
        let error = read_state_file(&state).unwrap_err();
        assert!(format!("{error:#}").contains("reading pipeline state"));
    }

    #[test]
    fn pipeline_state_write_errors_are_not_discarded() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.txt");
        let errors = Mutex::new(None);
        remember_state_write_error(
            &errors,
            &path,
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        );
        let error = lock(&errors).take().unwrap();
        assert!(format!("{error:#}").contains("writing pipeline state"));
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn missing_executable_leaves_the_batch_pending() {
        let missing = std::env::temp_dir().join(format!("victory-missing-worker-{}.exe", std::process::id()));
        assert!(!missing.try_exists().unwrap());
        let starts = AtomicUsize::new(0);
        let done = Mutex::new(Vec::new());
        let bad = Mutex::new(Vec::new());
        let result = run_batches(
            &[7, 8, 9],
            1,
            |_| {
                starts.fetch_add(1, Ordering::Relaxed);
                Ok(Command::new(&missing).spawn()?)
            },
            |n, _, _| lock(&done).push(n),
            |n, _| lock(&bad).push(n),
        );
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        assert!(lock(&done).is_empty());
        assert!(lock(&bad).is_empty());
        let error = result.unwrap_err();
        assert!(error.to_string().contains("start warm worker"));
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn missing_stdout_is_a_startup_failure() {
        let error = run_batches(
            &[1, 2],
            1,
            |_| fake_child("exit /b 0", Stdio::null()),
            |_, _, _| panic!("unexpected completion"),
            |_, _| panic!("unexpected bad pipeline"),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("stdout"));
    }

    #[test]
    fn worker_input_error_stops_without_quarantining_a_pipeline() {
        let bad = Mutex::new(Vec::new());
        let result = run_batches(
            &[7],
            1,
            |_| fake_child("exit /b 2", Stdio::piped()),
            |_, _, _| panic!("unexpected completion"),
            |n, why| lock(&bad).push((n, why)),
        );
        let error = result.unwrap_err();
        assert!(error.to_string().contains("rejected pipeline warm-up sidecars"));
        assert!(lock(&bad).is_empty(), "invalid input must not be marked as a driver crash");
    }

    #[test]
    fn worker_exit_records_the_failed_pipeline_and_resumes() {
        let done = Mutex::new(Vec::new());
        let bad = Mutex::new(Vec::new());
        run_batches(
            &[7, 8, 9],
            1,
            |rest| match rest {
                [7, 8, 9] => fake_child("echo made 7 3.5 1&exit /b 7", Stdio::piped()),
                [9] => fake_child("echo made 9 2.0 0", Stdio::piped()),
                _ => panic!("unexpected batch {rest:?}"),
            },
            |n, ms, there| lock(&done).push((n, ms, there)),
            |n, why| lock(&bad).push((n, why)),
        )
        .unwrap();
        assert_eq!(*lock(&done), [(7, 3.5, true), (9, 2.0, false)]);
        let bad = lock(&bad);
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].0, 8);
        assert!(!bad[0].1.is_empty());
    }

    #[test]
    fn worker_crash_uses_the_announced_active_pipeline_not_report_count() {
        let done = Mutex::new(Vec::new());
        let bad = Mutex::new(Vec::new());
        run_batches(
            &[7, 8, 9],
            1,
            |rest| match rest {
                [7, 8, 9] => fake_child("echo at 8&exit /b 7", Stdio::piped()),
                [9] => fake_child("echo made 9 2.0 1", Stdio::piped()),
                _ => panic!("unexpected batch {rest:?}"),
            },
            |n, _, _| lock(&done).push(n),
            |n, why| lock(&bad).push((n, why)),
        )
        .unwrap();
        assert_eq!(*lock(&done), [9]);
        let bad = lock(&bad);
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].0, 8);
        assert!(!bad[0].1.is_empty());
    }

    #[test]
    fn startup_failure_preserves_another_workers_completion() {
        // Hold the failed start until its peer has reported the only key in its chunk.
        let keys: Vec<_> = (0..=AT_ONCE).collect();
        let (confirmed, received) = std::sync::mpsc::channel();
        let received = Mutex::new(received);
        let error = run_batches(
            &keys,
            2,
            |chunk| {
                if chunk[0] == 0 {
                    assert_eq!(lock(&received).recv_timeout(Duration::from_secs(5)).unwrap(), AT_ONCE);
                    anyhow::bail!("worker unavailable")
                }
                fake_child(&format!("echo made {AT_ONCE} 1 1"), Stdio::piped())
            },
            |n, _, _| confirmed.send(n).unwrap(),
            |_, _| panic!("unexpected bad pipeline"),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("worker unavailable"));
    }

    #[test]
    fn select_pipelines_skips_current_bad_and_retries_on_again_or_new_fingerprint() {
        let hex_key = |c: char| c.to_string().repeat(32);
        let (k_done, k_bad_current, k_bad_old, k_legacy_bad, k_fresh) = (
            hex_key('0'),
            hex_key('1'),
            hex_key('2'),
            hex_key('3'),
            hex_key('4'),
        );
        let keys = vec![
            k_done.clone(),
            k_bad_current.clone(),
            k_bad_old.clone(),
            k_legacy_bad.clone(),
            k_fresh.clone(),
        ];
        let done = HashSet::from([k_done.as_str()]);
        let early = HashSet::from([k_bad_current.as_str(), k_fresh.as_str()]);
        let current_entry = known::format_bad_entry(&k_bad_current, "1111111111111111", "exit code: 0xc0000005");
        assert_eq!(current_entry.split(' ').next(), Some(k_bad_current.as_str()));
        let old_entry = known::format_bad_entry(&k_bad_old, "0000000000000000", "hung for 180 s");
        let bad_text = format!(
            "# comment\n\
             {current_entry}\n\
             {old_entry}\n\
             {k_legacy_bad} legacy crash\n"
        );
        let bad = known::parse_bad_keys(&bad_text, "1111111111111111");
        assert_eq!(bad, HashSet::from([k_bad_current.clone(), k_legacy_bad]));

        let offline = HashSet::new();
        let select = |again, used, bad: &HashSet<String>| {
            select_pipelines(
                &keys,
                &PipelineSelection { done: &done, bad, early: &early, offline: &offline, again, used, limit: None },
            )
        };
        // Early non-done/non-bad first (k_fresh = 4), then stale-fingerprint k_bad_old (2).
        assert_eq!(select(false, false, &bad).unwrap(), vec![4, 2]);
        // --again retries done and bad pipelines (early indices 1, 4 first, then 0, 2, 3).
        assert_eq!(select(true, false, &bad).unwrap(), vec![1, 4, 0, 2, 3]);
        assert_eq!(select(true, true, &bad).unwrap(), vec![1, 4]);
        // Simulating VICTORY_WARM_BAD=0 clears bad while still honoring done.
        assert_eq!(select(false, false, &HashSet::new()).unwrap(), vec![1, 4, 2, 3]);
    }
}
