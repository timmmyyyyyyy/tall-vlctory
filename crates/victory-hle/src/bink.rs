//! Skipping the title's Bink movies (`VICTORY_SKIP_BINK`). The title's own
//! Bink DLL stays loaded and opens every movie as before, but a movie that is
//! skipped has its first frame decoded by the title's own call (so what the
//! title draws over it has a picture under it) and is then put on its last
//! frame, decoding nothing more, so the title's own end-of-movie check ends it
//! at once. Off by default (every movie plays, the intro too); `intro` skips
//! only the first full-screen 4K non-looping startup intro movie (leaving all
//! in-game cutscenes, TVs, phone calls, and menu backgrounds intact); `1`
//! skips all 4K non-looping movies; `all` skips looping ones too (menu
//! backgrounds, which then stay dark); `0` skips none.
//!
//! Only the exports a player loop calls on an open movie are wrapped; they
//! all take the movie first and at most three integer or pointer arguments,
//! so a wrapper passes all four argument registers on unchanged. Opening,
//! frame buffers, sound and the decoding threads go straight to the DLL.
//! Each movie is looked at once, on the first of these calls for it, when
//! its looping flag is final (`BinkSetWillLoop` may change it after opening).
//!
//! Imports bound at load are wrapped ([`SkipMovies`]); a Bink export looked up
//! with `GetProcAddress` is not.
//!
//! Movie sound is the title's own: see [`sound`], which logs it.

mod sound;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

/// Which movies are skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Mode {
    Off,
    /// Only the startup intro movie(s) (`VICTORY_SKIP_BINK_COUNT`, default 1).
    Intro,
    /// Full-screen 4K movies that play once.
    NotLooping,
    All,
}

fn parse_mode(value: Option<&OsStr>) -> Mode {
    // Off unless asked for (2026-11-28: the intro plays by default).
    let Some(value) = value.and_then(OsStr::to_str) else {
        return Mode::Off;
    };
    match value.trim() {
        "0" => Mode::Off,
        "" => Mode::NotLooping,
        "1" => Mode::NotLooping,
        v if v.eq_ignore_ascii_case("intro") => Mode::Intro,
        v if v.eq_ignore_ascii_case("all") => Mode::All,
        v => {
            tracing::warn!(
                value = v,
                "VICTORY_SKIP_BINK: expected intro, 1, or all; not skipping"
            );
            Mode::Off
        }
    }
}

/// The start of the player's movie structure (`HBINK` points at it).
#[repr(C)]
#[allow(dead_code)] // the layout; not every field is read
struct Movie {
    width: u32,
    height: u32,
    frames: u32,
    /// The frame shown now, from 1.
    frame_num: u32,
    last_frame_num: u32,
    frame_rate: u32,
    frame_rate_div: u32,
    read_error: u32,
    open_flags: u32,
}
const _: () = assert!(std::mem::offset_of!(Movie, open_flags) == 0x20);

/// `open_flags`: the movie starts over after its last frame.
const WILL_LOOP: u32 = 0x80;

/// The wrapped exports, in the order of [`WRAPPERS`].
const NAMES: [&str; 9] = [
    "BinkClose",
    "BinkWait",
    "BinkShouldSkip",
    "BinkDoFrame",
    "BinkDoFrameAsync",
    "BinkDoFrameAsyncMulti",
    "BinkDoFrameAsyncWait",
    "BinkNextFrame",
    "BinkGoto",
];
const CLOSE: usize = 0;
const DO_FRAME: usize = 3;
const DO_FRAME_ASYNC: usize = 4;
const DO_FRAME_ASYNC_MULTI: usize = 5;
const DO_FRAME_ASYNC_WAIT: usize = 6;

type Export = extern "system" fn(*mut Movie, usize, usize, usize) -> usize;

const WRAPPERS: [Export; 9] = [
    close,
    wait,
    should_skip,
    do_frame,
    do_frame_async,
    do_frame_async_multi,
    do_frame_async_wait,
    next_frame,
    goto,
];

/// The DLL's own address of each wrapped export (0 until bound).
static ORIGINALS: [AtomicUsize; 9] = [const { AtomicUsize::new(0) }; 9];
/// The [`Mode`] the wrappers were bound with.
static MODE: AtomicU8 = AtomicU8::new(Mode::Off as u8);
/// Open movies seen so far, and where each is ([`Phase`]).
static MOVIES: Mutex<Option<HashMap<usize, Seen>>> = Mutex::new(None);
/// How many movies have been skipped so far in this run.
static SKIPPED_COUNT: AtomicU32 = AtomicU32::new(0);
/// When the wrappers were first bound (the title loading).
static BOUND_AT: OnceLock<std::time::Instant> = OnceLock::new();

/// The narrowest movie that is skipped (`VICTORY_SKIP_BINK_WIDTH`, 3840;
/// `0`: any). The title's starting intro is a 3840x2160 450-frame movie;
/// in-game pre-rendered cutscenes are 2560x1440 (84–263 frames) and in-world
/// TV channels / phone calls are 1920x1080 (151–10,391 frames). Requiring
/// 3840 keeps all 2560x1440 cutscenes and 1920x1080 world videos playing.
fn skip_width() -> u32 {
    static WIDTH: OnceLock<u32> = OnceLock::new();
    *WIDTH.get_or_init(|| std::env::var("VICTORY_SKIP_BINK_WIDTH").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(3840))
}

/// Maximum number of movies skipped in this run (`VICTORY_SKIP_BINK_COUNT`).
/// Defaults to `1` in [`Mode::Intro`] (only the single 4K boot intro), and
/// `None` (unlimited) in [`Mode::NotLooping`] / [`Mode::All`].
fn skip_limit(mode: u8) -> Option<u32> {
    static FROM_ENV: OnceLock<Option<u32>> = OnceLock::new();
    let explicit = *FROM_ENV.get_or_init(|| {
        std::env::var("VICTORY_SKIP_BINK_COUNT")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
    });
    match explicit {
        Some(0) => None,
        Some(n) => Some(n),
        None if mode == Mode::Intro as u8 => Some(1),
        None => None,
    }
}

/// Seconds after the title is loaded during which movies are skipped
/// (`VICTORY_SKIP_BINK_S`; unset or `0`: the whole run).
fn skip_window() -> Option<std::time::Duration> {
    static WINDOW: OnceLock<Option<std::time::Duration>> = OnceLock::new();
    *WINDOW.get_or_init(|| {
        let s = std::env::var("VICTORY_SKIP_BINK_S").ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(0.0);
        (s > 0.0).then(|| std::time::Duration::from_secs_f64(s))
    })
}

/// Whether a movie first played now is still in the window of skipped ones.
fn in_skip_window() -> bool {
    match (skip_window(), BOUND_AT.get()) {
        (Some(window), Some(at)) => at.elapsed() < window,
        _ => true,
    }
}

/// The address an import of `dll!name` found at `address` is bound to:
/// a wrapper when movies are skipped and it is a wrapped Bink export.
pub fn wrap(dll: &str, name: &str, address: usize) -> usize {
    if is_bink(dll)
        && let Some(ours) = sound::wrap(name, address)
    {
        return ours;
    }
    static FROM_ENV: OnceLock<Mode> = OnceLock::new();
    let mode = *FROM_ENV.get_or_init(|| {
        let mode = parse_mode(std::env::var_os("VICTORY_SKIP_BINK").as_deref());
        if mode != Mode::Off {
            tracing::info!(?mode, "Bink movies are skipped");
        }
        mode
    });
    wrap_with(mode, dll, name, address)
}

fn is_bink(dll: &str) -> bool {
    dll.get(..4)
        .is_some_and(|start| start.eq_ignore_ascii_case("bink"))
}

fn wrap_with(mode: Mode, dll: &str, name: &str, address: usize) -> usize {
    if mode == Mode::Off || !is_bink(dll) || address == 0 {
        return address;
    }
    BOUND_AT.get_or_init(std::time::Instant::now);
    let Some(i) = NAMES.iter().position(|&n| n == name) else {
        return address;
    };
    // One Bink DLL: the wrappers call the first one's exports.
    let first = ORIGINALS[i].compare_exchange(0, address, Ordering::AcqRel, Ordering::Acquire);
    if first.is_err_and(|bound| bound != address) {
        tracing::warn!(dll, name, "a second Bink DLL: its movies are not skipped");
        return address;
    }
    MODE.store(mode as u8, Ordering::Relaxed);
    WRAPPERS[i] as usize
}

/// Calls the DLL's own export `i`.
fn forward(i: usize, movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
    let address = ORIGINALS[i].load(Ordering::Acquire);
    // SAFETY: only a wrapper calls this, and a wrapper is only bound once
    // its original is stored; every wrapped export has this shape (see the
    // module comment).
    let original: Export = unsafe { std::mem::transmute::<usize, Export>(address) };
    original(movie, a, b, c)
}

/// Where a movie the title opened is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Not skipped: every call goes to the DLL.
    Played,
    /// Skipped, its first frame not decoded yet: the title's own decode of
    /// it goes to the DLL ([`skip_decodes_first`]).
    First,
    /// Skipped, the title's asynchronous decode of its first frame started:
    /// its wait goes to the DLL.
    Started,
    /// Skipped and on its last frame; the DLL is not called for it any more
    /// (except to close it).
    Settled,
}

/// A movie seen: its phase and the calls of the title's for it while its
/// first frame was waited for.
#[derive(Clone, Copy)]
struct Seen {
    phase: Phase,
    calls: u32,
}

/// Calls of the title's for a skipped movie after which it is settled even
/// if its first frame was never decoded (the title asks for a decode right
/// after its first wait; 2 s of 60 calls a second).
const FIRST_CALLS: u32 = 120;

fn movies() -> std::sync::MutexGuard<'static, Option<HashMap<usize, Seen>>> {
    MOVIES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a skipped movie's first frame is decoded, by the title's own
/// call for it, before the movie is put on its last frame
/// (`VICTORY_SKIP_BINK_FIRST`, on unless `0`). Without it the frame buffers
/// hold whatever they were made with: the title's opening credits, drawn
/// over a 3840x2160 movie for its own 15 s, showed green and coloured noise
/// (2026-11-28; fine with `VICTORY_SKIP_BINK=0`). Seeking to the last frame
/// and decoding that instead (`BinkGoto`) crashed in the DLL (a null mutex
/// in its wait, `BinkGoto` -> `BinkWait`): the title's own decode is what
/// the DLL is set up for.
fn skip_decodes_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SKIP_BINK_FIRST").is_none_or(|v| v != "0"))
}

/// What a wrapper does with a call.
#[derive(PartialEq, Eq, Debug)]
enum Action {
    /// Calls the DLL (a movie played, or a skipped one's first decode).
    Forward,
    /// Answers for the DLL.
    Skip,
}

/// What wrapper `i` does for `movie`, deciding whether it is skipped the
/// first time. A settled movie is (kept) on its last frame.
fn decide(i: usize, movie: *mut Movie) -> Action {
    if movie.is_null() {
        return Action::Forward;
    }
    let mut movies = movies();
    let movies = movies.get_or_insert_with(HashMap::new);
    let seen = movies.entry(movie as usize).or_insert_with(|| {
        // SAFETY: the title passes the handle the DLL opened; it points at
        // the movie structure, which starts with `Movie`.
        let m = unsafe { &*movie };
        let looping = m.open_flags & WILL_LOOP != 0;
        let mode = MODE.load(Ordering::Relaxed);
        let under_limit = skip_limit(mode).is_none_or(|limit| SKIPPED_COUNT.load(Ordering::Relaxed) < limit);
        // Looping ones only with `all`; non-looping ones only if 4K full-screen
        // ([`skip_width`]: narrower 2560x1440 movies are in-game cutscenes and
        // 1920x1080 ones are the world's TVs and phone calls). In `intro` mode,
        // stop after the first skipped startup intro movie.
        let skip = m.frames > 0
            && under_limit
            && if looping { mode == Mode::All as u8 } else { m.width >= skip_width() }
            && in_skip_window();
        if skip {
            SKIPPED_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        tracing::info!(
            width = m.width,
            height = m.height,
            frames = m.frames,
            looping,
            skip,
            "Bink movie"
        );
        let phase = match (skip, skip_decodes_first()) {
            (false, _) => Phase::Played,
            (true, true) => Phase::First,
            (true, false) => Phase::Settled,
        };
        Seen { phase, calls: 0 }
    });
    let action = match (seen.phase, i) {
        (Phase::Played, _) => Action::Forward,
        // The first decode: synchronous, or an asynchronous one started.
        (Phase::First, DO_FRAME | DO_FRAME_ASYNC | DO_FRAME_ASYNC_MULTI) => Action::Forward,
        (Phase::Started, DO_FRAME_ASYNC_WAIT) => Action::Forward,
        _ => Action::Skip,
    };
    if matches!(seen.phase, Phase::First | Phase::Started) && action == Action::Skip {
        seen.calls += 1;
        if seen.calls >= FIRST_CALLS {
            tracing::warn!(phase = ?seen.phase, "Bink movie skipped without its first frame decoded: no decode was asked for");
            seen.phase = Phase::Settled;
        }
    }
    if seen.phase == Phase::Settled {
        settle(movie);
    }
    action
}

/// Moves `movie` on after the DLL ran export `i` for it: a skipped movie
/// whose first frame is decoded (`result` nonzero for an asynchronous
/// wait: finished) is settled on its last frame.
fn decoded(i: usize, movie: *mut Movie, result: usize) {
    let mut movies = movies();
    let Some(seen) = movies.as_mut().and_then(|m| m.get_mut(&(movie as usize))) else {
        return;
    };
    let next = match (seen.phase, i) {
        (Phase::First, DO_FRAME) => Phase::Settled,
        (Phase::First, DO_FRAME_ASYNC | DO_FRAME_ASYNC_MULTI) => Phase::Started,
        (Phase::Started, DO_FRAME_ASYNC_WAIT) if result != 0 => Phase::Settled,
        (phase, _) => phase,
    };
    if next == Phase::Settled && seen.phase != Phase::Settled {
        tracing::info!("Bink movie skipped: its first frame decoded, now on its last (VICTORY_SKIP_BINK_FIRST)");
        settle(movie);
    }
    seen.phase = next;
}

/// Puts a skipped `movie` on its last frame, where the title's own
/// end-of-movie check ends it.
fn settle(movie: *mut Movie) {
    // SAFETY: as in [`decide`]; the title reads these fields, the DLL does
    // not run for this movie any more (except to close it).
    unsafe {
        let frames = (*movie).frames;
        (*movie).frame_num = frames;
        (*movie).last_frame_num = frames;
    }
}

extern "system" fn close(movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
    if let Some(movies) = movies().as_mut() {
        movies.remove(&(movie as usize));
    }
    forward(CLOSE, movie, a, b, c)
}

/// Generates the wrapper of export `$i` (in [`NAMES`]): it answers
/// `$skipped` for a skipped movie and calls the DLL for any other (and for
/// a skipped one's first decode).
macro_rules! wrapper {
    ($name:ident, $i:expr, $skipped:expr) => {
        extern "system" fn $name(movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
            if decide($i, movie) == Action::Skip {
                return $skipped;
            }
            let result = forward($i, movie, a, b, c);
            if !movie.is_null() {
                decoded($i, movie, result);
            }
            result
        }
    };
}

// No waiting for the frame's time; nothing to skip; decoding done at once
// (a started asynchronous decode is reported started and finished); no
// advancing or seeking off the last frame.
wrapper!(wait, 1, 0);
wrapper!(should_skip, 2, 0);
wrapper!(do_frame, 3, 0);
wrapper!(do_frame_async, 4, 1);
wrapper!(do_frame_async_multi, 5, 1);
wrapper!(do_frame_async_wait, 6, 1);
wrapper!(next_frame, 7, 0);
wrapper!(goto, 8, 0);

/// Resolves through `inner`, binding the title's Bink exports to the
/// wrappers above when `VICTORY_SKIP_BINK` asks for it.
pub struct SkipMovies<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for SkipMovies<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        match (self.inner.resolve(dll, symbol), symbol) {
            (
                Resolution::Found {
                    address,
                    provenance: Provenance::Title,
                },
                ImportSymbol::Name { name, .. },
            ) => Resolution::Found {
                address: wrap(dll, name, address),
                provenance: Provenance::Title,
            },
            (found, _) => found,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_values() {
        let mode = |v: &str| parse_mode(Some(OsStr::new(v)));
        assert_eq!(parse_mode(None), Mode::Off);
        assert_eq!(mode(""), Mode::NotLooping);
        assert_eq!(mode("0"), Mode::Off);
        assert_eq!(mode("1"), Mode::NotLooping);
        assert_eq!(mode("intro"), Mode::Intro);
        assert_eq!(mode(" INTRO "), Mode::Intro);
        assert_eq!(mode("all"), Mode::All);
        assert_eq!(mode(" ALL "), Mode::All);
        assert_eq!(mode("yes"), Mode::Off);
    }

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static CLOSED: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn dll_wait(_: *mut Movie, _: usize, _: usize, _: usize) -> usize {
        CALLS.fetch_add(1, Ordering::Relaxed);
        7
    }
    extern "system" fn dll_next(movie: *mut Movie, _: usize, _: usize, _: usize) -> usize {
        CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the test's own movie.
        unsafe { (*movie).frame_num += 1 };
        0
    }
    static WAITS: AtomicUsize = AtomicUsize::new(0);
    static DONE: AtomicUsize = AtomicUsize::new(1);
    extern "system" fn dll_done(_: *mut Movie, _: usize, _: usize, _: usize) -> usize {
        WAITS.fetch_add(1, Ordering::Relaxed);
        DONE.load(Ordering::Relaxed)
    }
    extern "system" fn dll_close(_: *mut Movie, _: usize, _: usize, _: usize) -> usize {
        CLOSED.fetch_add(1, Ordering::Relaxed);
        0
    }

    fn movie(frames: u32, open_flags: u32) -> Box<Movie> {
        Box::new(Movie {
            width: 1920,
            height: 1080,
            frames,
            frame_num: 1,
            last_frame_num: 0,
            frame_rate: 30,
            frame_rate_div: 1,
            read_error: 0,
            open_flags,
        })
    }

    // The wrappers' state is global, so all of it in one test.
    #[test]
    fn skips_movies_and_passes_the_rest_through() {
        let bind = |mode, dll: &str, name: &str, f: Export| -> Export {
            let address = wrap_with(mode, dll, name, f as usize);
            // SAFETY: either `f` or a wrapper of the same type.
            unsafe { std::mem::transmute::<usize, Export>(address) }
        };
        let dll = "Bink2Scarlett.dll";
        // Off, other DLLs and exports that are not wrapped stay as they are.
        assert_eq!(wrap_with(Mode::Off, dll, "BinkWait", 0x1000), 0x1000);
        assert_eq!(wrap_with(Mode::All, "game.dll", "BinkWait", 0x1000), 0x1000);
        assert_eq!(wrap_with(Mode::All, dll, "BinkGetRects", 0x1000), 0x1000);

        let wait = bind(Mode::NotLooping, dll, "BinkWait", dll_wait);
        let next = bind(Mode::NotLooping, dll, "BinkNextFrame", dll_next);
        let close = bind(Mode::NotLooping, dll, "BinkClose", dll_close);
        let do_async = bind(Mode::NotLooping, dll, "BinkDoFrameAsyncMulti", dll_wait);
        let async_wait = bind(Mode::NotLooping, dll, "BinkDoFrameAsyncWait", dll_done);
        assert_ne!(wait as usize, dll_wait as *const () as usize);
        // A second Bink DLL keeps its own exports.
        assert_eq!(
            wrap_with(Mode::NotLooping, "bink2other.dll", "BinkWait", 0x2000),
            0x2000
        );

        // A movie that plays once has its first frame decoded by the
        // title's own (asynchronous) decode, then is on its last frame and
        // stays there; the DLL is not called for it again until it is
        // closed.
        let mut intro = movie(300, 0);
        // (A full-screen intro: narrower ones play in the world.)
        intro.width = 3840;
        intro.height = 2160;
        let intro_ptr: *mut Movie = &mut *intro;
        assert_eq!(wait(intro_ptr, 0, 0, 0), 0);
        assert_eq!(intro.frame_num, 1);
        assert_eq!(do_async(intro_ptr, 0, 0, 0), 7);
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(next(intro_ptr, 0, 0, 0), 0);
        assert_eq!(intro.frame_num, 1);
        // Not finished yet: still waited for; then finished.
        DONE.store(0, Ordering::Relaxed);
        assert_eq!(async_wait(intro_ptr, 0, 0, 0), 0);
        assert_eq!(intro.frame_num, 1);
        DONE.store(1, Ordering::Relaxed);
        assert_eq!(async_wait(intro_ptr, 0, 0, 0), 1);
        assert_eq!((intro.frame_num, intro.last_frame_num), (300, 300));
        assert_eq!(do_async(intro_ptr, 0, 0, 0), 1);
        assert_eq!(async_wait(intro_ptr, 0, 0, 0), 1);
        assert_eq!(next(intro_ptr, 0, 0, 0), 0);
        assert_eq!(intro.frame_num, 300);
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(WAITS.load(Ordering::Relaxed), 2);

        // One whose decode is never asked for is settled all the same.
        let mut logo = movie(90, 0);
        logo.width = 3840;
        let logo_ptr: *mut Movie = &mut *logo;
        for _ in 0..FIRST_CALLS {
            assert_eq!(wait(logo_ptr, 0, 0, 0), 0);
        }
        assert_eq!(logo.frame_num, 90);
        close(logo_ptr, 0, 0, 0);

        // A looping one plays.
        let mut menu = movie(120, WILL_LOOP);
        let menu_ptr: *mut Movie = &mut *menu;
        assert_eq!(wait(menu_ptr, 0, 0, 0), 7);
        next(menu_ptr, 0, 0, 0);
        assert_eq!(menu.frame_num, 2);
        assert_eq!(CALLS.load(Ordering::Relaxed), 3);

        // So do 2560x1440 in-game cutscenes and 1920x1080 world videos (TVs,
        // phone calls).
        let mut cutscene = movie(217, 0);
        cutscene.width = 2560;
        cutscene.height = 1440;
        let cutscene_ptr: *mut Movie = &mut *cutscene;
        assert_eq!(wait(cutscene_ptr, 0, 0, 0), 7);
        assert_eq!(cutscene.frame_num, 1);
        close(cutscene_ptr, 0, 0, 0);

        let mut tv = movie(4363, 0);
        let tv_ptr: *mut Movie = &mut *tv;
        assert_eq!(wait(tv_ptr, 0, 0, 0), 7);
        assert_eq!(tv.frame_num, 1);
        close(tv_ptr, 0, 0, 0);

        close(intro_ptr, 0, 0, 0);
        close(menu_ptr, 0, 0, 0);
        assert_eq!(CLOSED.load(Ordering::Relaxed), 5);
        assert!(movies().as_ref().unwrap().is_empty());

        // With `intro`, only the first 4K non-looping startup intro is skipped;
        // any later 4K movie (e.g. a later cutscene) plays untouched.
        SKIPPED_COUNT.store(0, Ordering::Relaxed);
        bind(Mode::Intro, dll, "BinkWait", dll_wait);
        let mut boot_intro = movie(450, 0);
        boot_intro.width = 3840;
        boot_intro.height = 2160;
        let boot_ptr: *mut Movie = &mut *boot_intro;
        assert_eq!(wait(boot_ptr, 0, 0, 0), 0);
        do_async(boot_ptr, 0, 0, 0);
        assert_eq!(async_wait(boot_ptr, 0, 0, 0), 1);
        assert_eq!(boot_intro.frame_num, 450);
        close(boot_ptr, 0, 0, 0);

        let mut later_cutscene = movie(300, 0);
        later_cutscene.width = 3840;
        later_cutscene.height = 2160;
        let later_ptr: *mut Movie = &mut *later_cutscene;
        assert_eq!(wait(later_ptr, 0, 0, 0), 7);
        next(later_ptr, 0, 0, 0);
        assert_eq!(later_cutscene.frame_num, 2);
        close(later_ptr, 0, 0, 0);

        // With `all`, looping movies are skipped too (decided per movie,
        // when it is first seen).
        bind(Mode::All, dll, "BinkWait", dll_wait);
        let mut menu = movie(120, WILL_LOOP);
        let menu_ptr: *mut Movie = &mut *menu;
        assert_eq!(wait(menu_ptr, 0, 0, 0), 0);
        assert_eq!(menu.frame_num, 1);
        do_async(menu_ptr, 0, 0, 0);
        assert_eq!(async_wait(menu_ptr, 0, 0, 0), 1);
        assert_eq!(menu.frame_num, 120);
        close(menu_ptr, 0, 0, 0);
        // A null handle (a failed open) goes to the DLL.
        assert_eq!(wait(std::ptr::null_mut(), 0, 0, 0), 7);
    }
}
