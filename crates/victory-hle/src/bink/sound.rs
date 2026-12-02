//! Movie sound in the log (`VICTORY_BINK_SOUND_LOG`; on, `0` off).
//!
//! The title gives the Bink DLL its own sound system
//! (`BinkSetSoundSystem(FUN_145f172c0, 0)` in its `FUN_14442fce0`): Bink
//! decodes a movie's sound to 16-bit interleaved samples and writes them,
//! through the callbacks the title's open function (`FUN_141a9b300`) puts in
//! Bink's sound structure, into a ring of the title's; the title's audio
//! mixer reads that ring as one of its sounds (`FUN_1409efd90`: through the
//! world's mixer in game, straight to the output in the front end). Nothing
//! of ours is on that path but the mixer's DSP effects and the output.
//!
//! To show that movie sound opens and samples flow, `BinkSetSoundSystem` is
//! wrapped: the title's open function is wrapped in turn, and so are the
//! lock, unlock, on/off and close callbacks it installs (offsets from the
//! title's open function; it clears 0x1c0 bytes of the structure).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use super::Movie;

/// Where the title's open function puts what this reads and wraps.
const FREQUENCY_AT: usize = 0x34;
const CHANNELS_AT: usize = 0x38;
const LOCK_AT: usize = 0x178;
const UNLOCK_AT: usize = 0x180;
const ON_OFF_AT: usize = 0x1a0;
const CLOSE_AT: usize = 0x1a8;

/// Seconds of sound between two log lines of a movie.
const REPORT_EVERY_S: u64 = 30;

/// The DLL's `BinkSetSoundSystem`; the title's sound system open function
/// and the sound open function it returns; the title's callbacks.
static SET_SOUND_SYSTEM: AtomicUsize = AtomicUsize::new(0);
static TITLE_SYSTEM: AtomicUsize = AtomicUsize::new(0);
static TITLE_OPEN: AtomicUsize = AtomicUsize::new(0);
static TITLE_LOCK: AtomicUsize = AtomicUsize::new(0);
static TITLE_UNLOCK: AtomicUsize = AtomicUsize::new(0);
static TITLE_ON_OFF: AtomicUsize = AtomicUsize::new(0);
static TITLE_CLOSE: AtomicUsize = AtomicUsize::new(0);

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_BINK_SOUND_LOG").map_or(true, |v| v.trim() != "0"))
}

/// The address an import of the Bink DLL's `name` (at `address`) is bound
/// to, when it is one wrapped here.
pub fn wrap(name: &str, address: usize) -> Option<usize> {
    if name != "BinkSetSoundSystem" || address == 0 || !enabled() {
        return None;
    }
    match SET_SOUND_SYSTEM.compare_exchange(0, address, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Some(set_sound_system as *const () as usize),
        Err(bound) if bound == address => Some(set_sound_system as *const () as usize),
        Err(_) => None,
    }
}

/// What one open movie sound did.
struct Flow {
    frequency: u32,
    channels: u32,
    width: u32,
    height: u32,
    /// The block the last lock handed out.
    locked: (usize, u32),
    bytes: u64,
    /// Bytes when the last line was logged, and the loudest sample since.
    reported: u64,
    peak: i32,
    peak_total: i32,
    on: Option<bool>,
    opened: Instant,
}

impl Flow {
    fn bytes_per_second(&self) -> u64 {
        (u64::from(self.frequency) * u64::from(self.channels) * 2).max(1)
    }

    fn seconds(&self, bytes: u64) -> f32 {
        bytes as f32 / self.bytes_per_second() as f32
    }

    /// `filled` bytes of the last locked block were written.
    fn unlocked(&mut self, snd: usize, filled: u32) {
        let (at, len) = self.locked;
        if filled == 0 {
            return;
        }
        if at != 0 && filled <= len {
            // SAFETY: Bink wrote `filled` bytes of 16-bit samples at the
            // block the title's lock handed out, which stays the title's
            // until this unlock returns.
            let samples =
                unsafe { std::slice::from_raw_parts(at as *const i16, filled as usize / 2) };
            let peak = samples
                .iter()
                .map(|&s| i32::from(s).abs())
                .max()
                .unwrap_or(0);
            self.peak = self.peak.max(peak);
            self.peak_total = self.peak_total.max(peak);
        }
        let first = self.bytes == 0;
        self.bytes += u64::from(filled);
        if first {
            tracing::info!(
                sound = format_args!("{snd:#x}"),
                bytes = filled,
                peak = self.peak,
                after_ms = self.opened.elapsed().as_millis() as u64,
                "Bink movie sound: first samples written to the title's ring"
            );
        } else if self.bytes - self.reported >= self.bytes_per_second() * REPORT_EVERY_S {
            tracing::info!(
                sound = format_args!("{snd:#x}"),
                seconds = self.seconds(self.bytes),
                peak = self.peak,
                silent = self.peak == 0,
                "Bink movie sound: samples flowing"
            );
        } else {
            return;
        }
        self.reported = self.bytes;
        self.peak = 0;
    }
}

fn flows() -> MutexGuard<'static, HashMap<usize, Flow>> {
    static FLOWS: OnceLock<Mutex<HashMap<usize, Flow>>> = OnceLock::new();
    FLOWS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The function stored in `slot`.
///
/// # Safety
/// `slot` holds the address of a function of type `F` (or 0, which panics
/// rather than being called).
unsafe fn function<F: Copy>(slot: &AtomicUsize) -> F {
    let address = slot.load(Ordering::Acquire);
    assert!(
        address != 0,
        "a Bink sound function called before it was bound"
    );
    assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<usize>());
    // SAFETY: per the contract, a function pointer of type `F`.
    unsafe { std::mem::transmute_copy::<usize, F>(&address) }
}

type SetSoundSystem = extern "system" fn(usize, usize) -> usize;
type SystemOpen = extern "system" fn(usize) -> usize;
/// `(sound, frequency, channels, flags, movie)`, as the title's
/// `FUN_141a9b300` takes them; one more register is passed on unread.
type SoundOpen = extern "system" fn(*mut u8, usize, usize, usize, usize, usize) -> usize;
type Lock = extern "system" fn(*mut u8, *mut *mut u8, *mut u32) -> usize;
type TwoArgs = extern "system" fn(*mut u8, usize) -> usize;
type Close = extern "system" fn(*mut u8, usize, usize, usize) -> usize;

// Every wrapper returns the whole return register unchanged: the title's
// functions return `bool`s, of which Bink may read more than the low byte.

extern "system" fn set_sound_system(open: usize, param: usize) -> usize {
    // SAFETY: bound by `wrap` to the DLL's export.
    let original: SetSoundSystem = unsafe { function(&SET_SOUND_SYSTEM) };
    if open == 0 {
        return original(open, param);
    }
    TITLE_SYSTEM.store(open, Ordering::Release);
    let result = original(system_open as *const () as usize, param);
    tracing::info!(
        result = result as u32,
        title_open = format_args!("{open:#x}"),
        "Bink sound system set: the title's own (movie sound goes to its mixer)"
    );
    result
}

extern "system" fn system_open(param: usize) -> usize {
    // SAFETY: the title's sound system open function, stored before Bink
    // was given this one.
    let theirs: SystemOpen = unsafe { function(&TITLE_SYSTEM) };
    let open = theirs(param);
    if open == 0 {
        tracing::warn!("Bink sound system: the title's gave no open function");
        return 0;
    }
    TITLE_OPEN.store(open, Ordering::Release);
    sound_open as *const () as usize
}

extern "system" fn sound_open(
    snd: *mut u8,
    frequency: usize,
    channels: usize,
    flags: usize,
    movie: usize,
    extra: usize,
) -> usize {
    // SAFETY: stored by `system_open` before Bink got this one.
    let theirs: SoundOpen = unsafe { function(&TITLE_OPEN) };
    let result = theirs(snd, frequency, channels, flags, movie, extra);
    let opened = result & 0xff != 0;
    let (width, height) = if movie == 0 {
        (0, 0)
    } else {
        // SAFETY: Bink passes the movie it opens the sound for; the title's
        // open function reads the same fields.
        unsafe {
            let m = &*(movie as *const Movie);
            (m.width, m.height)
        }
    };
    let hooked = opened && !snd.is_null() && hook(snd);
    let (frequency, channels) = if snd.is_null() {
        (frequency as u32, channels as u32)
    } else {
        // SAFETY: the structure the title's open function just filled.
        unsafe {
            (
                snd.add(FREQUENCY_AT).cast::<u32>().read_unaligned(),
                snd.add(CHANNELS_AT).cast::<u32>().read_unaligned(),
            )
        }
    };
    tracing::info!(
        sound = format_args!("{:#x}", snd as usize),
        opened,
        frequency,
        channels,
        width,
        height,
        flags = format_args!("{flags:#x}"),
        watched = hooked,
        "Bink movie sound opened"
    );
    if hooked {
        flows().insert(
            snd as usize,
            Flow {
                frequency,
                channels,
                width,
                height,
                locked: (0, 0),
                bytes: 0,
                reported: 0,
                peak: 0,
                peak_total: 0,
                on: None,
                opened: Instant::now(),
            },
        );
    }
    result
}

/// Puts the wrappers in the callbacks of `snd`, if they are the title's
/// (the same functions as in the first sound seen).
fn hook(snd: *mut u8) -> bool {
    let slots: [(usize, &AtomicUsize, usize); 4] = [
        (LOCK_AT, &TITLE_LOCK, lock as *const () as usize),
        (UNLOCK_AT, &TITLE_UNLOCK, unlock as *const () as usize),
        (ON_OFF_AT, &TITLE_ON_OFF, on_off as *const () as usize),
        (CLOSE_AT, &TITLE_CLOSE, close as *const () as usize),
    ];
    // SAFETY: the 0x1c0-byte structure the title's open function filled.
    let read = |at: usize| unsafe { snd.add(at).cast::<usize>().read_unaligned() };
    let consistent = slots.iter().all(|&(at, title, ours)| {
        let theirs = read(at);
        let bound = title.load(Ordering::Acquire);
        theirs != 0 && theirs != ours && (bound == 0 || bound == theirs)
    });
    if !consistent {
        return false;
    }
    for &(at, title, ours) in &slots {
        let _ = title.compare_exchange(0, read(at), Ordering::AcqRel, Ordering::Acquire);
        // SAFETY: as above; Bink calls these through the structure.
        unsafe { snd.add(at).cast::<usize>().write_unaligned(ours) };
    }
    true
}

extern "system" fn lock(snd: *mut u8, at: *mut *mut u8, len: *mut u32) -> usize {
    // SAFETY: stored by `hook` before it put this wrapper in.
    let theirs: Lock = unsafe { function(&TITLE_LOCK) };
    let result = theirs(snd, at, len);
    if result & 0xff != 0
        && !at.is_null()
        && !len.is_null()
        && let Some(flow) = flows().get_mut(&(snd as usize))
    {
        // SAFETY: the title's lock filled both.
        flow.locked = unsafe { (*at as usize, *len) };
    }
    result
}

extern "system" fn unlock(snd: *mut u8, filled: usize) -> usize {
    if let Some(flow) = flows().get_mut(&(snd as usize)) {
        flow.unlocked(snd as usize, filled as u32);
    }
    // SAFETY: stored by `hook`.
    let theirs: TwoArgs = unsafe { function(&TITLE_UNLOCK) };
    theirs(snd, filled)
}

extern "system" fn on_off(snd: *mut u8, on: usize) -> usize {
    let now = on as u32 != 0;
    if let Some(flow) = flows().get_mut(&(snd as usize))
        && flow.on != Some(now)
    {
        flow.on = Some(now);
        tracing::info!(
            sound = format_args!("{:#x}", snd as usize),
            on = now,
            "Bink movie sound switched"
        );
    }
    // SAFETY: stored by `hook`.
    let theirs: TwoArgs = unsafe { function(&TITLE_ON_OFF) };
    theirs(snd, on)
}

extern "system" fn close(snd: *mut u8, a: usize, b: usize, c: usize) -> usize {
    if let Some(flow) = flows().remove(&(snd as usize)) {
        tracing::info!(
            sound = format_args!("{:#x}", snd as usize),
            width = flow.width,
            height = flow.height,
            seconds = flow.seconds(flow.bytes),
            peak = flow.peak_total,
            silent = flow.peak_total == 0,
            "Bink movie sound closed"
        );
    }
    // SAFETY: stored by `hook`.
    let theirs: Close = unsafe { function(&TITLE_CLOSE) };
    theirs(snd, a, b, c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    static WRITTEN: AtomicU32 = AtomicU32::new(0);
    static CLOSED: AtomicU32 = AtomicU32::new(0);
    static mut RING: [i16; 64] = [0; 64];

    extern "system" fn dll_set(open: usize, param: usize) -> usize {
        // Bink asks the system for its open function at once.
        // SAFETY: the test passes a `SystemOpen`.
        let open: SystemOpen = unsafe { std::mem::transmute(open) };
        assert_eq!(open(param), sound_open as *const () as usize);
        // The high bytes of a `bool` return stay as the title left them.
        0xabcd_0001
    }
    extern "system" fn title_system(_: usize) -> usize {
        title_open as *const () as usize
    }
    extern "system" fn title_open(
        snd: *mut u8,
        frequency: usize,
        channels: usize,
        _: usize,
        _: usize,
        _: usize,
    ) -> usize {
        // SAFETY: the test's structure.
        unsafe {
            snd.add(FREQUENCY_AT)
                .cast::<u32>()
                .write_unaligned(frequency as u32);
            snd.add(CHANNELS_AT)
                .cast::<u32>()
                .write_unaligned(channels as u32);
            let put = |at: usize, f: usize| snd.add(at).cast::<usize>().write_unaligned(f);
            put(LOCK_AT, title_lock as *const () as usize);
            put(UNLOCK_AT, title_unlock as *const () as usize);
            put(ON_OFF_AT, title_two as *const () as usize);
            put(CLOSE_AT, title_close as *const () as usize);
        }
        1
    }
    extern "system" fn title_lock(_: *mut u8, at: *mut *mut u8, len: *mut u32) -> usize {
        // SAFETY: the test's out parameters and ring.
        unsafe {
            *at = std::ptr::addr_of_mut!(RING).cast();
            *len = 128;
        }
        1
    }
    extern "system" fn title_unlock(_: *mut u8, filled: usize) -> usize {
        WRITTEN.fetch_add(filled as u32, Ordering::Relaxed);
        1
    }
    extern "system" fn title_two(_: *mut u8, _: usize) -> usize {
        1
    }
    extern "system" fn title_close(_: *mut u8, _: usize, _: usize, _: usize) -> usize {
        CLOSED.fetch_add(1, Ordering::Relaxed);
        0
    }

    #[test]
    fn movie_sound_is_watched_and_passed_on() {
        assert_eq!(wrap("BinkOpen", 0x1000), None);
        let set: SetSoundSystem = unsafe {
            std::mem::transmute(wrap("BinkSetSoundSystem", dll_set as *const () as usize).unwrap())
        };
        assert_eq!(set(title_system as *const () as usize, 0), 0xabcd_0001);

        // Bink opens a movie's sound through what it was given.
        let mut snd = vec![0u8; 0x1c0];
        let mut movie = Movie {
            width: 1920,
            height: 1080,
            frames: 10,
            frame_num: 1,
            last_frame_num: 0,
            frame_rate: 30,
            frame_rate_div: 1,
            read_error: 0,
            open_flags: 0,
        };
        let movie_at = &mut movie as *mut Movie as usize;
        assert_eq!(sound_open(snd.as_mut_ptr(), 48_000, 2, 0, movie_at, 0), 1);
        let snd_at = snd.as_mut_ptr();
        let slot = |at: usize| unsafe { snd_at.add(at).cast::<usize>().read_unaligned() };
        assert_eq!(slot(LOCK_AT), lock as *const () as usize);
        assert_eq!(slot(CLOSE_AT), close as *const () as usize);

        // Samples go through to the title, and are measured on the way.
        let lock_fn: Lock = unsafe { std::mem::transmute(slot(LOCK_AT)) };
        let unlock_fn: TwoArgs = unsafe { std::mem::transmute(slot(UNLOCK_AT)) };
        let (mut at, mut len) = (std::ptr::null_mut(), 0u32);
        assert_eq!(lock_fn(snd_at, &mut at, &mut len), 1);
        // SAFETY: the block the lock handed out.
        unsafe { at.cast::<i16>().add(5).write(-1234) };
        assert_eq!(unlock_fn(snd_at, 64), 1);
        assert_eq!(WRITTEN.load(Ordering::Relaxed), 64);
        {
            let flows = flows();
            let flow = &flows[&(snd_at as usize)];
            assert_eq!((flow.bytes, flow.peak_total, flow.width), (64, 1234, 1920));
        }
        let close_fn: Close = unsafe { std::mem::transmute(slot(CLOSE_AT)) };
        close_fn(snd_at, 0, 0, 0);
        assert_eq!(CLOSED.load(Ordering::Relaxed), 1);
        assert!(!flows().contains_key(&(snd_at as usize)));
    }
}
