//! First uploads of textures picked by index on a copy queue of their own
//! (`VICTORY_UPLOAD_AHEAD`): read, detiled and copied by threads of ours as
//! soon as the texture pass has made them, and the slots that wait for them
//! shown when the copy has run. Recorded into the pass's list, as every other
//! upload is, the copy ran with the frame that needs it, so a slot that shows
//! its texture only after its upload ([`crate::descriptor::host::show_after`])
//! was black or grey in that frame, and in the next.
//!
//! Only a texture that no list has used is taken: made in the last second,
//! in the common state, and never asked for an upload before
//! ([`crate::resource::HostTexture::ahead`]). It stays in the common state
//! (a copy queue's copies leave it there), from which the card's shaders read
//! it as any texture.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::Staging;
use crate::object::This;
use crate::resource::HostTexture;

/// [`HostTexture::ahead`]: no upload was asked for yet; one is on its way
/// here; it has run; one was recorded into a list.
pub(crate) const NONE: u8 = 0;
const PENDING: u8 = 1;
const DONE: u8 = 2;
pub(crate) const LISTED: u8 = 3;

/// Bytes of title memory on their way at most: past it uploads go into the
/// lists, as before.
const MOST: u64 = 96 << 20;
/// Bytes and textures of one submission at most.
const BATCH: (u64, usize) = (16 << 20, 64);

/// Whether it is on (`VICTORY_UPLOAD_AHEAD`; off).
pub(crate) fn on() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_UPLOAD_AHEAD") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UPLOAD_AHEAD").is_some_and(|v| v != "0"))
}

/// An upload on its way.
pub(crate) struct Job {
    staging: Arc<Staging>,
    copy: Arc<HostTexture>,
    asked: std::time::Instant,
    /// What to do when it has run; `None`: it has.
    then: Mutex<Option<Vec<Box<dyn FnOnce() + Send>>>>,
    /// A failed copy must never publish its descriptor callbacks.
    failed: std::sync::atomic::AtomicBool,
}

impl Job {
    /// Calls `f` when the copy has run: now if it has.
    pub(crate) fn then(&self, f: impl FnOnce() + Send + 'static) {
        let mut then = self.then.lock().unwrap_or_else(|e| e.into_inner());
        if self.failed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        match then.as_mut() {
            Some(then) => then.push(Box::new(f)),
            None => {
                drop(then);
                f();
            }
        }
    }
}

/// What a texture asked for here gets.
pub(crate) enum Taken {
    /// A job of its own, to be [`send`] once what follows it is added.
    New(Arc<Job>),
    /// One already on its way, or that has run.
    Known(Arc<Job>),
}

static QUEUE: (Mutex<VecDeque<Arc<Job>>>, Condvar) = (Mutex::new(VecDeque::new()), Condvar::new());
/// Those on their way, by host copy ([`HostTexture::serial`]).
static ON_THEIR_WAY: Mutex<Vec<(u64, Arc<Job>)>> = Mutex::new(Vec::new());
static LANDED: Condvar = Condvar::new();
static BYTES: AtomicU64 = AtomicU64::new(0);

/// Reserve the aggregate in-flight upload working set atomically. Different
/// texture slots can be picked concurrently, so a load/check followed by
/// fetch_add can let several callers all pass the same remaining headroom.
fn reserve_bytes(bytes: &AtomicU64, requested: u64, limit: u64) -> bool {
    let mut current = bytes.load(Relaxed);
    loop {
        let Some(next) = current.checked_add(requested) else {
            return false;
        };
        if next > limit {
            return false;
        }
        match bytes.compare_exchange_weak(current, next, Relaxed, Relaxed) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

/// Since the start: uploads, bytes, microseconds from the asking until the
/// copy had run, the longest; askings turned down; waits of lists.
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Takes the first upload of `resource`'s levels from `first` on, `there` of
/// whose bytes are mapped (`u64::MAX`: not known). `None`: the list's.
pub(crate) fn take(resource: This, first: u32, there: u64) -> Option<Taken> {
    if on() { claim(resource, first, there) } else { None }
}

fn claim(resource: This, first: u32, there: u64) -> Option<Taken> {
    workers()?;
    let turned_down = || {
        STATS[4].fetch_add(1, Relaxed);
        None
    };
    let copy = crate::resource::host_copy(resource)?;
    if copy.ahead.load(Relaxed) == PENDING {
        let way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        return way.iter().find(|(serial, _)| *serial == copy.serial).map(|(_, job)| Taken::Known(job.clone()));
    }
    // (`VICTORY_RESIDENCY=1`: less on its way with 32 GiB of RAM or less,
    // none while commit is short.)
    let most = if crate::residency::limited_host_ram() { 32 << 20 } else { MOST };
    if !crate::residency::allow_staging_growth(false)
        || BYTES.load(Relaxed) >= most
        || copy.flags() & 0x7 != 0
        || copy.state.load(Relaxed) != 0
        || copy.grown.load(Relaxed)
        || copy.tiled.is_some()
        || copy.holds.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        || !crate::pool::fresh(&copy.texture)
        || super::host_wrote(resource as usize)
        || crate::resource::alias_of(resource).is_some()
    {
        return turned_down();
    }
    if copy.ahead.compare_exchange(NONE, PENDING, Relaxed, Relaxed).is_err() {
        return turned_down();
    }
    super::PICKING.set(Some(there));
    let staging = super::staging(resource, &copy, first);
    super::PICKING.set(None);
    let Some(staging) = staging.filter(|s| {
        !s.on_demand && s.first == s.level0 && !s.uploaded.load(Relaxed) && s.once.load(Relaxed)
    }) else {
        copy.ahead.store(LISTED, Relaxed);
        return turned_down();
    };
    if super::no_wait() && super::fill_unlocked() {
        staging.expected.store(if there == u64::MAX { super::mapped_bytes(staging.memory, staging.read) } else { there }, Relaxed);
    }
    let bytes = staging.read as u64;
    if !reserve_bytes(&BYTES, bytes, most) {
        copy.ahead.store(LISTED, Relaxed);
        return turned_down();
    }
    let job = Arc::new(Job {
        staging,
        copy,
        asked: std::time::Instant::now(),
        then: Mutex::new(Some(Vec::new())),
        failed: std::sync::atomic::AtomicBool::new(false),
    });
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    if way.try_reserve(1).is_err() {
        drop(way);
        BYTES.fetch_sub(bytes, Relaxed);
        job.copy.ahead.store(LISTED, Relaxed);
        return turned_down();
    }
    way.push((job.copy.serial, job.clone()));
    Some(Taken::New(job))
}

/// Push a job only after the queue has reserved its slot. This is split
/// out so admission failure can be tested without forcing allocator failure.
fn enqueue_with<T>(
    queue: &mut VecDeque<T>,
    value: T,
    reserve: impl FnOnce(&mut VecDeque<T>) -> bool,
) -> bool {
    if !reserve(queue) {
        return false;
    }
    queue.push_back(value);
    true
}

/// Sends a job of [`take`] on its way. If the queue cannot grow, return the
/// texture to the ordinary list-upload path instead of aborting on allocation
/// failure after its descriptor has already been marked as waiting.
pub(crate) fn send(job: &Arc<Job>) {
    let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
    if !enqueue_with(&mut queue, job.clone(), |queue| queue.try_reserve(1).is_ok()) {
        drop(queue);
        tracing::warn!(
            bytes = job.staging.read,
            "uploads ahead: could not allocate queue entry; falling back to list upload"
        );
        fail(std::slice::from_ref(job));
        return;
    }
    drop(queue);
    QUEUE.1.notify_one();
}

/// A list is about to record an upload into `copy`: one on its way here runs
/// first, and no other is taken after it.
/// Waits for an earlier copy-queue upload to leave the in-flight set.
/// A timeout is not permission to write the same texture from the direct
/// queue: the caller must defer this list's upload and let the ahead job finish.
fn wait_until_removed<T>(
    mut entries: std::sync::MutexGuard<'_, Vec<T>>,
    mut pending: impl FnMut(&T) -> bool,
    landed: &Condvar,
    timeout: std::time::Duration,
) -> bool {
    let started = std::time::Instant::now();
    loop {
        if !entries.iter().any(&mut pending) {
            return true;
        }
        let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        let (next, timed) = landed
            .wait_timeout(entries, remaining.min(std::time::Duration::from_millis(50)))
            .unwrap_or_else(|error| error.into_inner());
        entries = next;
        if timed.timed_out() && entries.iter().any(&mut pending) {
            return false;
        }
    }
}

/// A list is about to upload this texture: an earlier copy-queue write must
/// finish first. False means it is still in flight after the bounded wait;
/// the caller must not record a concurrent direct-queue write to the resource.
pub(crate) fn listed(copy: &HostTexture) -> bool {
    if copy.ahead.compare_exchange(NONE, LISTED, Relaxed, Relaxed) != Err(PENDING) {
        return true;
    }
    STATS[5].fetch_add(1, Relaxed);
    wait_until_removed(
        ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner()),
        |(serial, _)| *serial == copy.serial,
        &LANDED,
        std::time::Duration::from_secs(1),
    )
}

/// The copy queue and its threads, made on first use.
fn workers() -> Option<&'static ID3D12CommandQueue> {
    /// Free-threaded.
    struct Queue(ID3D12CommandQueue);
    // SAFETY: a command queue is free-threaded.
    unsafe impl Send for Queue {}
    // SAFETY: as above.
    unsafe impl Sync for Queue {}
    static WORKERS: OnceLock<Option<Queue>> = OnceLock::new();
    WORKERS
        .get_or_init(|| {
            let host = crate::host::host()?;
            // SAFETY: plain object creation.
            let queue: ID3D12CommandQueue = unsafe {
                host.device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COPY,
                        ..Default::default()
                    })
                    .ok()?
            };
            // Keep a successfully started worker if creating or spawning a
            // later worker fails. Returning None after the first worker has
            // started would permanently strand that thread on QUEUE's
            // condition variable while disabling the otherwise usable queue.
            let started = start_workers(|n| {
                let worker = Worker::new(&host.device, queue.clone())
                    .map_err(|error| error.to_string())?;
                std::thread::Builder::new()
                    .name(format!("uploads ahead {n}"))
                    .spawn(move || worker.work())
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
            .ok()?;
            (started != 0).then_some(Queue(queue))
        })
        .as_ref()
        .map(|q| &q.0)
}

/// Start up to two copy workers. A failure to start the first disables the
/// optional path; a later failure leaves the already-started workers usable.
fn start_workers<E: std::fmt::Display>(mut start: impl FnMut(usize) -> Result<(), E>) -> Result<usize, E> {
    let mut started = 0;
    for index in 0..2 {
        match start(index) {
            Ok(()) => started += 1,
            Err(error) if started == 0 => return Err(error),
            Err(error) => {
                tracing::warn!(worker = index, %error, started, "uploads ahead: running with fewer copy workers");
                break;
            }
        }
    }
    Ok(started)
}

struct Worker {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
}

// SAFETY: a worker's objects are its thread's own; the queue is free-threaded.
unsafe impl Send for Worker {}

#[cfg(test)]
mod byte_admission_tests {
    use super::{FenceState, enqueue_with, fence_state, reserve_bytes, wait_until_removed};
    use std::collections::VecDeque;
    use std::sync::{Arc, Barrier, Condvar, Mutex};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    #[test]
    fn device_removed_fence_sentinel_is_not_treated_as_upload_completion() {
        assert_eq!(fence_state(0, 1), FenceState::Pending);
        assert_eq!(fence_state(1, 1), FenceState::Complete);
        assert_eq!(fence_state(2, 1), FenceState::Complete);
        assert_eq!(fence_state(u64::MAX, 1), FenceState::DeviceRemoved);
        assert_eq!(fence_state(u64::MAX, u64::MAX), FenceState::DeviceRemoved);
    }

    #[test]
    fn a_timed_out_ahead_upload_is_not_reported_as_landed() {
        let entries = Mutex::new(vec![7u64]);
        let landed = Condvar::new();
        let result = wait_until_removed(
            entries.lock().unwrap(),
            |serial| *serial == 7,
            &landed,
            std::time::Duration::from_millis(1),
        );
        assert!(!result);
    }

    #[test]
    fn an_ahead_upload_is_landed_only_after_removal_is_published() {
        let entries = Arc::new(Mutex::new(vec![7u64]));
        let landed = Arc::new(Condvar::new());
        let worker_entries = entries.clone();
        let worker_landed = landed.clone();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            worker_entries.lock().unwrap().clear();
            worker_landed.notify_all();
        });
        let result = wait_until_removed(
            entries.lock().unwrap(),
            |serial| *serial == 7,
            &landed,
            std::time::Duration::from_secs(1),
        );
        worker.join().unwrap();
        assert!(result);
    }

    #[test]
    fn concurrent_texture_claims_cannot_exceed_the_in_flight_budget() {
        let bytes = Arc::new(AtomicU64::new(0));
        let gate = Arc::new(Barrier::new(9));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let bytes = bytes.clone();
                let gate = gate.clone();
                std::thread::spawn(move || {
                    gate.wait();
                    reserve_bytes(&bytes, 16, 64)
                })
            })
            .collect();
        gate.wait();
        let admitted = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .filter(|admitted| *admitted)
            .count();
        assert_eq!(admitted, 4);
        assert_eq!(bytes.load(Relaxed), 64);
    }

    #[test]
    fn queued_upload_admission_is_fallible_and_does_not_publish_on_failure() {
        let mut queue = VecDeque::new();
        assert!(!enqueue_with(&mut queue, 1, |_| false));
        assert!(queue.is_empty());

        assert!(enqueue_with(&mut queue, 2, |queue| queue.try_reserve(1).is_ok()));
        assert_eq!(queue.pop_front(), Some(2));
    }

    #[test]
    fn byte_admission_rejects_overflow_and_limit_crossing() {
        let bytes = AtomicU64::new(u64::MAX - 4);
        assert!(!reserve_bytes(&bytes, 8, u64::MAX));
        assert_eq!(bytes.load(Relaxed), u64::MAX - 4);

        let bytes = AtomicU64::new(48);
        assert!(!reserve_bytes(&bytes, 17, 64));
        assert!(reserve_bytes(&bytes, 16, 64));
        assert_eq!(bytes.load(Relaxed), 64);
    }
}

#[cfg(test)]
mod worker_start_tests {
    use super::start_workers;

    #[test]
    fn first_worker_failure_disables_the_optional_worker_pool() {
        let started = start_workers(|_| Err("simulated worker creation failure"));
        assert_eq!(started, Err("simulated worker creation failure"));
    }

    #[test]
    fn later_worker_failure_keeps_the_successfully_started_worker() {
        let mut attempted = Vec::new();
        let started = start_workers(|index| {
            attempted.push(index);
            if index == 0 {
                Ok(())
            } else {
                Err("simulated second worker creation failure")
            }
        });
        assert_eq!(started, Ok(1));
        assert_eq!(attempted, [0, 1]);
    }

    #[test]
    fn both_workers_start_when_resources_are_available() {
        let mut attempted = Vec::new();
        let started = start_workers(|index| {
            attempted.push(index);
            Ok::<(), &str>(())
        });
        assert_eq!(started, Ok(2));
        assert_eq!(attempted, [0, 1]);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FenceState {
    Pending,
    Complete,
    DeviceRemoved,
}

/// D3D12 reports device removal by setting a fence's completed value to
/// UINT64_MAX. Do not treat that sentinel as completion of submitted copies.
fn fence_state(completed: u64, target: u64) -> FenceState {
    if completed == u64::MAX {
        FenceState::DeviceRemoved
    } else if completed >= target {
        FenceState::Complete
    } else {
        FenceState::Pending
    }
}

impl Worker {
    fn new(device: &ID3D12Device, queue: ID3D12CommandQueue) -> windows::core::Result<Worker> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.Close()?;
            Ok(Worker { queue, allocator, list, fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)? })
        }
    }

    fn work(self) {
        let mut value = 0;
        loop {
            let mut jobs = Vec::new();
            {
                let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
                while queue.is_empty() {
                    queue = QUEUE.1.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
                let mut bytes = 0;
                while bytes < BATCH.0 && jobs.len() < BATCH.1
                    && let Some(job) = queue.pop_front()
                {
                    bytes += job.staging.read as u64;
                    jobs.push(job);
                }
            }
            value += 1;
            if let Err((e, submitted)) = self.copy(&jobs, value) {
                tracing::warn!(error = %e, submitted, "uploads ahead did not run");
                if submitted {
                    // ExecuteCommandLists was already called, but the fence
                    // could not be used to prove completion. Keep every
                    // referenced object alive and never reset this worker's
                    // allocator/list while the card might still use them.
                    std::mem::forget(self);
                    std::mem::forget(jobs);
                    return;
                }
                fail(&jobs);
                continue;
            }
            finish(jobs);
        }
    }

    fn copy(&self, jobs: &[Arc<Job>], value: u64) -> Result<(), (windows::core::Error, bool)> {
        for job in jobs {
            job.staging.refresh();
        }
        // SAFETY: this worker's allocator and list, whose last submission has
        // run; the jobs hold what the list names until after the wait.
        unsafe {
            self.allocator.Reset().map_err(|e| (e, false))?;
            self.list.Reset(&self.allocator, None).map_err(|e| (e, false))?;
            for job in jobs {
                job.record(&self.list);
            }
            self.list.Close().map_err(|e| (e, false))?;
            let list = self.list.cast().map_err(|e| (e, false))?;
            self.queue.ExecuteCommandLists(&[Some(list)]);
            self.queue.Signal(&self.fence, value).map_err(|e| (e, true))?;
            // A null event makes SetEventOnCompletion block until the
            // fence reaches this value. If the runtime cannot register that
            // wait (for example, because it cannot allocate the kernel wait
            // entry), poll the fence instead of permanently abandoning this
            // worker and its queued uploads.
            let wait_error = self
                .fence
                .SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())
                .err();
            if let Some(error) = &wait_error {
                tracing::warn!(
                    error = %error,
                    value,
                    "uploads ahead: fence wait registration failed; polling completion"
                );
            }
            // Check the completion value after BOTH the event wait and the
            // fallback polling path. On device removal D3D12 signals fences
            // with UINT64_MAX, which would otherwise look like success here
            // and let finish() publish textures whose copies never completed.
            loop {
                match fence_state(self.fence.GetCompletedValue(), value) {
                    FenceState::Complete => break,
                    FenceState::Pending => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    FenceState::DeviceRemoved => {
                        let error = windows::core::Error::new(
                            windows::core::HRESULT(0x887A0005u32 as i32),
                            "D3D12 device removed while waiting for an ahead texture upload",
                        );
                        return Err((error, false));
                    }
                }
            }
        }
        Ok(())
    }
}

impl Job {
    /// # Safety
    /// `list` is an open copy list, and the job lives until it has run.
    unsafe fn record(&self, list: &ID3D12GraphicsCommandList) {
        let (s, texture) = (&self.staging, &self.copy.texture);
        for (i, footprint) in s.footprints.iter().enumerate() {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: s.first - s.level0 + i as u32 },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&s.buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: s.base + footprint.Offset, ..*footprint },
                },
            };
            // SAFETY: the caller's.
            unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
}

/// A copy failed before it was submitted. Return the texture to the
/// ordinary list-upload path and discard callbacks that would have exposed
/// an incompletely populated texture.
fn fail(jobs: &[Arc<Job>]) {
    use std::sync::atomic::Ordering::{Relaxed, Release};
    for job in jobs {
        let mut then = job.then.lock().unwrap_or_else(|e| e.into_inner());
        job.failed.store(true, Release);
        then.take();
        job.staging.uploaded.store(false, Release);
        job.staging.dirty.store(true, Release);
        job.copy.ahead.store(LISTED, Release);
        BYTES.fetch_sub(job.staging.read as u64, Relaxed);
    }
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        way.retain(|(serial, _)| !jobs.iter().any(|job| job.copy.serial == *serial));
        LANDED.notify_all();
    }
}

/// The jobs' copies have run.
fn finish(jobs: Vec<Arc<Job>>) {
    for job in &jobs {
        job.staging.uploaded.store(true, Relaxed);
        job.staging.dirty.store(false, Relaxed);
        job.staging.note_held();
        job.copy.ahead.store(DONE, Relaxed);
        BYTES.fetch_sub(job.staging.read as u64, Relaxed);
    }
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        way.retain(|(serial, _)| !jobs.iter().any(|job| job.copy.serial == *serial));
        LANDED.notify_all();
    }
    for job in &jobs {
        let us = job.asked.elapsed().as_micros() as u64;
        let n = STATS[0].fetch_add(1, Relaxed) + 1;
        let bytes = STATS[1].fetch_add(job.staging.read as u64, Relaxed) + job.staging.read as u64;
        let all = STATS[2].fetch_add(us, Relaxed) + us;
        let most = STATS[3].fetch_max(us, Relaxed).max(us);
        if n == 1 || n.is_multiple_of(5000) {
            tracing::info!(
                "textures uploaded ahead of the lists (VICTORY_UPLOAD_AHEAD=1), since the start: {n}, {} MB, {:.1} ms from the asking until they were there, the longest {:.0}; {} turned down, {} waited for by lists",
                bytes >> 20,
                all as f64 / n as f64 / 1e3,
                most as f64 / 1e3,
                STATS[4].load(Relaxed),
                STATS[5].load(Relaxed)
            );
        }
        let then = job.then.lock().unwrap_or_else(|e| e.into_inner()).take();
        for f in then.into_iter().flatten() {
            f();
        }
    }
    crate::descriptor::host::flip_now();
}

/// Whether `resource`'s host copy was filled here: no list still brings what
/// it shows.
pub(crate) fn there(resource: This) -> bool {
    crate::resource::made_copy(resource).is_some_and(|copy| copy.ahead.load(Relaxed) == DONE)
}

/// The state of [`HostTexture::ahead`] of a new host copy.
pub(crate) fn fresh() -> AtomicU8 {
    AtomicU8::new(NONE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The texels of a placed texture arrive by the copy queue, all levels of
    /// them, and what waits for them is called then; a second asking finds the
    /// first on its way, and a later one is the list's.
    #[test]
    fn a_placed_texture_is_filled_ahead_of_the_lists() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let Some(host) = crate::host::host() else { return };
        // 256x256 BC7, nine levels.
        let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
        // SAFETY: memory of our own that stays.
        let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        // SAFETY: as above.
        unsafe { (0..whole).for_each(|i| at.add(i).write((i * 13 + i / 509) as u8)) };
        let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
        crate::resource::want_level(texture, 0);
        let copy = crate::resource::host_copy(texture).unwrap();
        if !crate::pool::fresh(&copy.texture) {
            return;
        }
        assert!(!there(texture));
        let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("not taken") };
        let (told, heard) = std::sync::mpsc::channel();
        let also = told.clone();
        let Some(Taken::Known(same)) = claim(texture, 0, u64::MAX) else { panic!("not known") };
        assert!(Arc::ptr_eq(&job, &same));
        job.then(move || told.send(1).unwrap());
        same.then(move || also.send(2).unwrap());
        send(&job);
        let wait = std::time::Duration::from_secs(20);
        assert_eq!((heard.recv_timeout(wait), heard.recv_timeout(wait)), (Ok(1), Ok(2)));
        assert!(there(texture) && claim(texture, 0, u64::MAX).is_none());
        // Level 0 as the card has it, and as the layout says.
        let layout = crate::resource::texture_memory(texture)
            .and_then(|(_, d)| crate::resource::texture_layout(&d).map(|t| t.planes[0].layout.clone()))
            .unwrap();
        let (pitch, rows) = (1024usize, 64usize);
        let mut expected = vec![0u8; pitch * rows];
        // SAFETY: the memory above.
        let tiled = unsafe { std::slice::from_raw_parts(at, whole) };
        layout.detile(tiled, 0, 0, &mut expected, pitch, pitch * rows).unwrap();
        let back = host.read_back_buffer((pitch * rows) as u64).unwrap();
        let list = host.new_list().unwrap();
        list.close();
        list.reset();
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(98),
                Width: 256,
                Height: 256,
                Depth: 1,
                RowPitch: pitch as u32,
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(&back) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(&copy.texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        // SAFETY: an open list, live resources; the mapping spans the buffer.
        unsafe {
            list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            list.close();
            host.execute(&[&list]);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let seen = std::slice::from_raw_parts(data.cast::<u8>(), pitch * rows);
            assert!(seen == expected.as_slice(), "level 0's blocks");
            back.Unmap(0, None);
        }
    }
}
