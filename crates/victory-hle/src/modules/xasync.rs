//! XTaskQueue and XAsync: the runtime's callback queues and async-call
//! blocks, served as the task-queue provider's object from `QueryApiImpl`.
//!
//! As documented for the public API: a queue has a work port and a
//! completion port, each dispatched manually (the title calls dispatch),
//! on a thread pool, serialised on one thread, or immediately on the
//! submitting thread. A null queue handle means the process queue. An
//! async block's system area holds its status and result size, so both
//! stay readable after our state for the call is gone.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::any::Any;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Weak};
use std::time::Duration;

use super::xgameruntime::{Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing};

/// The task-queue provider; it is also the interface id titles ask for.
pub const PROVIDER: Guid = Guid {
    data1: 0x073b_7dcb,
    data2: 0x1fcf,
    data3: 0x4030,
    data4: [0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28],
};

pub const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;
pub const E_ABORT: HRESULT = 0x8000_4004_u32 as i32;
pub const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const E_NOT_SUFFICIENT_BUFFER: HRESULT = 0x8007_007A_u32 as i32;
pub const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
pub const E_ILLEGAL_METHOD_CALL: HRESULT = 0x8000_000E_u32 as i32;

const WORK: u32 = 0;
const COMPLETION: u32 = 1;
const INFINITE: u32 = u32::MAX;

type Callback = extern "system" fn(*mut c_void, bool);
type MonitorCallback = extern "system" fn(*mut c_void, *const Queue, u32);
type TerminatedCallback = extern "system" fn(*mut c_void);
type CompletionRoutine = extern "system" fn(*mut AsyncBlock);
type Provider = extern "system" fn(u32, *const ProviderData) -> HRESULT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Manual,
    ThreadPool,
    Serialized,
    Immediate,
}

impl Mode {
    fn from_raw(mode: u32) -> Option<Mode> {
        [
            Mode::Manual,
            Mode::ThreadPool,
            Mode::Serialized,
            Mode::Immediate,
        ]
        .get(mode as usize)
        .copied()
    }
}

/// A title callback and its context (addresses, so tasks can cross threads).
#[derive(Clone, Copy)]
struct Task {
    context: usize,
    callback: usize,
}

impl Task {
    fn new(context: *mut c_void, callback: Callback) -> Task {
        Task {
            context: context as usize,
            callback: callback as usize,
        }
    }

    fn run(self, canceled: bool) {
        // SAFETY: built from a `Callback` in `new`.
        let callback: Callback = unsafe { std::mem::transmute(self.callback) };
        callback(self.context as *mut c_void, canceled);
    }
}

/// Accepted work and continuations that become runnable when it drains.
#[derive(Default)]
struct ActivityState {
    count: usize,
    idle_callbacks: Vec<Box<dyn FnOnce() + Send>>,
}

#[derive(Default)]
struct Activity {
    state: Mutex<ActivityState>,
    idle: Condvar,
}

impl Activity {
    fn add(&self) {
        lock(&self.state).count += 1;
    }

    fn finish(&self) {
        let callbacks = {
            let mut state = lock(&self.state);
            debug_assert!(state.count > 0, "queue activity underflow");
            state.count = state.count.saturating_sub(1);
            if state.count == 0 {
                self.idle.notify_all();
                std::mem::take(&mut state.idle_callbacks)
            } else {
                Vec::new()
            }
        };
        // Run continuations without the activity lock: publishing a
        // termination callback can execute synchronously on an immediate port.
        for callback in callbacks {
            callback();
        }
    }

    fn wait(&self) {
        let state = lock(&self.state);
        drop(
            self.idle
                .wait_while(state, |state| state.count != 0)
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    /// Run once the last accepted callback returns. This avoids needing an
    /// extra OS thread merely to wait for queue activity to drain.
    fn when_idle(&self, callback: Box<dyn FnOnce() + Send>) {
        let mut state = lock(&self.state);
        if state.count == 0 {
            drop(state);
            callback();
        } else {
            state.idle_callbacks.push(callback);
        }
    }
}

/// Identifies which queue a callback belongs to when its port is shared by
/// a composite queue. The activity lease remains live through callback return.
struct OwnedTask {
    owner: u64,
    task: Task,
    canceled: bool,
    activity: Option<Arc<Activity>>,
    /// The accepted callback keeps its queue alive until it is invoked or
    /// discarded. Closing the caller's handle must not drop queued callbacks.
    _keepalive: Option<Arc<Queue>>,
}

impl OwnedTask {
    fn run(mut self) {
        self.task.run(self.canceled);
        if let Some(activity) = self.activity.take() {
            activity.finish();
        }
    }

    fn cancel(mut self) -> Self {
        self.canceled = true;
        self
    }
}

impl Drop for OwnedTask {
    fn drop(&mut self) {
        // A callback accepted into a queue may later be discarded when an
        // OS worker/timer cannot be created. Its activity lease must still
        // be released, or queue termination with wait=true can hang forever.
        if let Some(activity) = self.activity.take() {
            activity.finish();
        }
    }
}

/// Append only after capacity has been reserved. On failure return the
/// still-owned callback so the caller can execute it instead of aborting or
/// losing a submission that has already been accepted.
fn enqueue_reserved(
    tasks: &mut VecDeque<OwnedTask>,
    task: OwnedTask,
    reserve: impl FnOnce(&mut VecDeque<OwnedTask>) -> Result<(), std::collections::TryReserveError>,
) -> Option<OwnedTask> {
    if reserve(tasks).is_err() {
        Some(task)
    } else {
        tasks.push_back(task);
        None
    }
}

struct Port {
    mode: Mode,
    tasks: Mutex<VecDeque<OwnedTask>>,
    ready: Condvar,
}

impl Port {
    fn new(mode: Mode) -> std::io::Result<Arc<Port>> {
        Self::new_with(mode, |worker| {
            std::thread::Builder::new().spawn(worker).map(drop)
        })
    }

    fn new_with(
        mode: Mode,
        spawn_worker: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) -> std::io::Result<Arc<Port>> {
        let port = Arc::new(Port {
            mode,
            tasks: Mutex::default(),
            ready: Condvar::new(),
        });
        if mode == Mode::Serialized {
            // The worker ends once it holds the last reference (every queue
            // using the port is closed) and nothing is left to run.
            let worker = port.clone();
            spawn_worker(Box::new(move || loop {
                match worker.take(1000, || false) {
                    Some(task) => task.run(),
                    None if Arc::strong_count(&worker) == 1 => break,
                    None => {}
                }
            }))?;
        }
        Ok(port)
    }

    /// Publishes a callback to this port without invoking an immediate
    /// callback. Callers that coordinate with queue termination use this
    /// while holding the queue's admission lock, then run the returned task
    /// after releasing that lock so immediate callbacks can submit recursively.
    fn enqueue(&self, task: OwnedTask) -> Option<OwnedTask> {
        match self.mode {
            Mode::Immediate => Some(task),
            Mode::ThreadPool => POOL.submit(task),
            Mode::Manual | Mode::Serialized => {
                let mut tasks = lock(&self.tasks);
                if let Some(task) = enqueue_reserved(&mut tasks, task, |tasks| tasks.try_reserve(1)) {
                    tracing::warn!("XTaskQueue port queue growth failed; running callback on the submitting thread");
                    Some(task)
                } else {
                    self.ready.notify_one();
                    None
                }
            }
        }
    }

    /// Remove only one queue's callbacks; the port may be shared by
    /// composite queues that have independent termination lifetimes.
    /// Mark callbacks still in the port as canceled without removing them.
    /// Keeping them in place prevents a manual dispatcher from seeing an
    /// empty terminated port between cancellation and re-publication.
    fn cancel_owner(&self, owner: u64) -> bool {
        match self.mode {
            Mode::Immediate => false,
            Mode::ThreadPool => POOL.cancel_owner(owner),
            Mode::Manual | Mode::Serialized => {
                let mut queued = lock(&self.tasks);
                let mut found = false;
                for task in queued.iter_mut().filter(|task| task.owner == owner) {
                    task.canceled = true;
                    found = true;
                }
                found
            }
        }
    }

    /// The next queued task, waiting up to `timeout_ms`, or until `ended`
    /// (checked whenever the port is woken) says no task will come.
    fn take(&self, timeout_ms: u32, ended: impl Fn() -> bool) -> Option<OwnedTask> {
        let waiting = |t: &mut VecDeque<OwnedTask>| t.is_empty() && !ended();
        let tasks = lock(&self.tasks);
        let mut tasks = if timeout_ms == INFINITE {
            self.ready
                .wait_while(tasks, waiting)
                .unwrap_or_else(|e| e.into_inner())
        } else {
            let timeout = Duration::from_millis(timeout_ms.into());
            self.ready
                .wait_timeout_while(tasks, timeout, waiting)
                .unwrap_or_else(|e| e.into_inner())
                .0
        };
        tasks.pop_front()
    }
}

/// The thread pool behind thread-pool ports: idle workers are reused, and a
/// new one starts whenever more tasks wait than workers idle, so a callback
/// that blocks on another never starves it. Workers stay for reuse.
struct Pool {
    /// Queued tasks and the number of idle workers.
    state: Mutex<(VecDeque<OwnedTask>, usize)>,
    ready: Condvar,
}

static POOL: Pool = Pool {
    state: Mutex::new((VecDeque::new(), 0)),
    ready: Condvar::new(),
};

impl Pool {
    fn submit(&'static self, task: OwnedTask) -> Option<OwnedTask> {
        self.submit_with(
            task,
            |queued| queued.try_reserve(1),
            || {
                std::thread::Builder::new()
                    .spawn(move || self.work())
                    .map(drop)
            },
        )
    }

    /// Returns the submitted task for caller-thread execution if queue
    /// reservation or OS worker creation fails. Existing idle workers are
    /// woken to service tasks that were already waiting in the pool.
    fn submit_with<E: std::fmt::Display>(
        &self,
        task: OwnedTask,
        reserve: impl FnOnce(&mut VecDeque<OwnedTask>) -> Result<(), E>,
        spawn: impl FnOnce() -> std::io::Result<()>,
    ) -> Option<OwnedTask> {
        let mut state = lock(&self.state);
        if let Err(error) = reserve(&mut state.0) {
            tracing::warn!(%error, "XTaskQueue worker queue allocation failed; running callback on the submitting thread");
            self.ready.notify_all();
            return Some(task);
        }
        state.0.push_back(task);
        if state.0.len() > state.1 {
            if let Err(error) = spawn() {
                tracing::warn!(%error, "XTaskQueue worker creation failed; running callback on the submitting thread");
                let fallback = state.0.pop_back();
                self.ready.notify_all();
                return fallback;
            }
        } else {
            self.ready.notify_one();
        }
        None
    }

    fn cancel_owner(&self, owner: u64) -> bool {
        let mut state = lock(&self.state);
        let mut found = false;
        for task in state.0.iter_mut().filter(|task| task.owner == owner) {
            task.canceled = true;
            found = true;
        }
        found
    }

    fn work(&self) {
        let mut state = lock(&self.state);
        loop {
            while state.0.is_empty() {
                state.1 += 1;
                state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
                state.1 -= 1;
            }
            let task = state.0.pop_front();
            drop(state);
            if let Some(task) = task {
                task.run();
            }
            state = lock(&self.state);
        }
    }
}

/// A queue handle is `Arc::into_raw` of this; duplicating and closing a
/// handle add and drop a reference.
pub struct Queue {
    id: u64,
    ports: [Arc<Port>; 2],
    monitors: Mutex<Vec<(u64, usize, usize)>>,
    terminated: AtomicBool,
    /// Manual dispatch ends only after the final termination callback is published.
    dispatch_ended: AtomicBool,
    /// Serializes submission admission against termination and delayed release.
    admission: Mutex<()>,
    /// Linearizes starting immediate callbacks against queue termination.
    /// A callback claimed before termination is already dispatched; one still
    /// waiting to start when termination wins must receive canceled=true.
    dispatch: Mutex<()>,
    /// Accepted callbacks remain counted until their callback returns.
    activity: Arc<Activity>,
    /// Delayed callbacks in submission order, with their destination port.
    delayed: Mutex<BTreeMap<u64, (u32, OwnedTask)>>,
}

impl Queue {
    fn new(ports: [Arc<Port>; 2]) -> Arc<Queue> {
        static NEXT_QUEUE: AtomicU64 = AtomicU64::new(1);
        Arc::new(Queue {
            id: NEXT_QUEUE.fetch_add(1, Ordering::Relaxed),
            ports,
            monitors: Mutex::default(),
            terminated: AtomicBool::new(false),
            dispatch_ended: AtomicBool::new(false),
            admission: Mutex::default(),
            dispatch: Mutex::default(),
            activity: Arc::new(Activity::default()),
            delayed: Mutex::default(),
        })
    }

    fn submit(self: &Arc<Self>, port: u32, delay_ms: u32, task: Task) -> HRESULT {
        static NEXT_DELAYED: AtomicU64 = AtomicU64::new(0);
        if port > COMPLETION {
            return E_INVALIDARG;
        }

        // Acceptance and publication are one transaction with respect to
        // termination. Otherwise termination can drain the ports after the
        // activity lease is added but before the task reaches its port,
        // allowing a callback to escape cancellation.
        let (delayed_id, immediate) = {
            let _admission = lock(&self.admission);
            if self.terminated.load(Ordering::Acquire) {
                return E_ABORT;
            }
            self.activity.add();
            let owned = OwnedTask {
                owner: self.id,
                task,
                canceled: false,
                activity: Some(self.activity.clone()),
                _keepalive: Some(self.clone()),
            };
            if delay_ms == 0 {
                (None, self.ports[port as usize].enqueue(owned))
            } else {
                let id = NEXT_DELAYED.fetch_add(1, Ordering::Relaxed);
                lock(&self.delayed).insert(id, (port, owned));
                (Some(id), None)
            }
        };

        if delay_ms == 0 {
            self.finish_delivery(port, immediate);
            return S_OK;
        }

        let id = delayed_id.expect("a delayed submission has an id");
        let queue = self.clone();
        if let Err(error) = std::thread::Builder::new().spawn(move || {
            std::thread::sleep(Duration::from_millis(delay_ms.into()));
            let ready = {
                let _admission = lock(&queue.admission);
                lock(&queue.delayed).remove(&id).map(|(port, task)| {
                    let immediate = queue.ports[port as usize].enqueue(task);
                    (port, immediate)
                })
            };
            if let Some((port, immediate)) = ready {
                queue.finish_delivery(port, immediate);
            }
        }) {
            // Termination may have taken ownership while thread creation
            // failed. In that case it has already re-published this callback
            // as canceled; otherwise reject the submission and release its
            // activity lease rather than leaving an unreachable delayed item.
            let rejected = {
                let _admission = lock(&self.admission);
                lock(&self.delayed).remove(&id)
            };
            if rejected.is_some() {
                tracing::warn!(%error, id, "XTaskQueue delayed timer creation failed");
                drop(rejected);
                return E_OUTOFMEMORY;
            }
        }
        S_OK
    }

    /// Claims an immediate callback's start against termination. The gate is
    /// released before invoking title code, so callbacks may re-enter this
    /// queue without deadlocking it.
    fn claim_immediate(&self, task: OwnedTask) -> OwnedTask {
        let _dispatch = lock(&self.dispatch);
        if self.terminated.load(Ordering::Acquire) {
            task.cancel()
        } else {
            task
        }
    }

    /// Completes a delivery after its queue publication was serialized with
    /// termination. Immediate callbacks run outside both queue locks.
    fn finish_delivery(self: &Arc<Self>, port: u32, immediate: Option<OwnedTask>) {
        if let Some(task) = immediate {
            self.claim_immediate(task).run();
        }
        self.notify_monitors(port);
    }

    fn notify_monitors(self: &Arc<Self>, port: u32) {
        // Copied out: a monitor may unregister itself.
        let monitors = lock(&self.monitors).clone();
        for (_, context, callback) in monitors {
            // SAFETY: stored from a `MonitorCallback` in `register_monitor`.
            let callback: MonitorCallback = unsafe { std::mem::transmute(callback) };
            callback(context as *mut c_void, Arc::as_ptr(self), port);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The process queue: `None` until first used (then a thread-pool queue),
/// `Some(None)` once the title clears it.
static PROCESS_QUEUE: Mutex<Option<Option<Arc<Queue>>>> = Mutex::new(None);

fn process_queue() -> Option<Arc<Queue>> {
    lock(&PROCESS_QUEUE)
        .get_or_insert_with(|| {
            Some(Queue::new([
                Port::new(Mode::ThreadPool).expect("thread-pool ports do not spawn workers"),
                Port::new(Mode::ThreadPool).expect("thread-pool ports do not spawn workers"),
            ]))
        })
        .clone()
}

/// A new reference to the queue behind `handle` (null: the process queue).
fn queue(handle: *const Queue) -> Option<Arc<Queue>> {
    if handle.is_null() {
        return process_queue();
    }
    // SAFETY: a handle we returned, which the title has not closed.
    unsafe {
        Arc::increment_strong_count(handle);
        Some(Arc::from_raw(handle))
    }
}

pub fn XTaskQueueCreate(work: u32, completion: u32, out: *mut *const Queue) -> HRESULT {
    let (Some(work), Some(completion)) = (Mode::from_raw(work), Mode::from_raw(completion)) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let work = match Port::new(work) {
        Ok(port) => port,
        Err(error) => {
            tracing::warn!(%error, "XTaskQueue work-port worker creation failed");
            return E_OUTOFMEMORY;
        }
    };
    let completion = match Port::new(completion) {
        Ok(port) => port,
        Err(error) => {
            tracing::warn!(%error, "XTaskQueue completion-port worker creation failed");
            return E_OUTOFMEMORY;
        }
    };
    let queue = Queue::new([work, completion]);
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(Arc::into_raw(queue)) };
    S_OK
}

/// A port handle points at the port, which its queue keeps alive.
pub fn XTaskQueueGetPort(handle: *const Queue, port: u32, out: *mut *const c_void) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    if port > COMPLETION || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    unsafe { out.write(Arc::as_ptr(&queue.ports[port as usize]).cast()) };
    S_OK
}

pub fn XTaskQueueCreateComposite(
    work: *const c_void,
    completion: *const c_void,
    out: *mut *const Queue,
) -> HRESULT {
    if work.is_null() || completion.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let port = |p: *const c_void| {
        // SAFETY: a port handle from `XTaskQueueGetPort`, whose queue is open.
        unsafe {
            Arc::increment_strong_count(p.cast::<Port>());
            Arc::from_raw(p.cast::<Port>())
        }
    };
    let queue = Queue::new([port(work), port(completion)]);
    // SAFETY: checked non-null.
    unsafe { out.write(Arc::into_raw(queue)) };
    S_OK
}

pub fn XTaskQueueDuplicateHandle(handle: *const Queue, out: *mut *const Queue) -> HRESULT {
    match queue(handle) {
        Some(queue) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(Arc::into_raw(queue)) };
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

pub fn XTaskQueueCloseHandle(handle: *const Queue) {
    if !handle.is_null() {
        // SAFETY: a handle we returned; this drops its reference.
        unsafe { Arc::decrement_strong_count(handle) };
    }
}

/// Runs one queued callback of a manual port; false if none came in time,
/// or none can come: the queue was terminated (which ends a wait under way,
/// as a dispatcher thread's loop expects).
pub fn XTaskQueueDispatch(handle: *const Queue, port: u32, timeout_ms: u32) -> bool {
    let Some(queue) = queue(handle) else {
        return false;
    };
    let Some(port) = queue.ports.get(port as usize) else {
        return false;
    };
    if port.mode != Mode::Manual {
        return false;
    }
    match port.take(timeout_ms, || queue.dispatch_ended.load(Ordering::Acquire)) {
        Some(task) => {
            task.run();
            true
        }
        None => false,
    }
}

pub fn XTaskQueueSubmitDelayedCallback(
    handle: *const Queue,
    port: u32,
    delay_ms: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    match (queue(handle), callback) {
        (Some(queue), Some(callback)) => queue.submit(port, delay_ms, Task::new(context, callback)),
        _ => E_INVALIDARG,
    }
}

/// Runs the termination callback on the completion port after every accepted
/// work callback has returned. The optional event lets wait=true include the
/// termination callback itself in the wait.
struct Termination {
    callback: usize,
    context: usize,
    done: Option<std::sync::mpsc::Sender<()>>,
}

extern "system" fn terminated(context: *mut c_void, _canceled: bool) {
    // SAFETY: allocated in XTaskQueueTerminate and submitted exactly once.
    let termination = unsafe { Box::from_raw(context.cast::<Termination>()) };
    // SAFETY: stored from a TerminatedCallback.
    let callback: TerminatedCallback = unsafe { std::mem::transmute(termination.callback) };
    callback(termination.context as *mut c_void);
    if let Some(done) = termination.done {
        let _ = done.send(());
    }
}

/// Cancels queued and delayed callbacks, refuses new submissions, and calls
/// the termination callback on the completion port once accepted work ends.
/// With wait=true, waits through that callback; with wait=false, returns
/// after initiating termination and completes asynchronously.
pub fn XTaskQueueTerminate(
    handle: *const Queue,
    wait: bool,
    context: *mut c_void,
    callback: Option<TerminatedCallback>,
) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };

    // Mark queued work in place and publish delayed cancellations before
    // setting the terminated flag. Manual dispatchers can therefore never
    // observe an empty terminated port while callbacks are still being moved.
    let (immediate, notified) = {
        let _admission = lock(&queue.admission);
        let _dispatch = lock(&queue.dispatch);
        let mut notified = [false; 2];
        for (index, port) in queue.ports.iter().enumerate() {
            notified[index] = port.cancel_owner(queue.id);
        }

        let mut immediate = Vec::new();
        for (port, task) in std::mem::take(&mut *lock(&queue.delayed)).into_values() {
            notified[port as usize] = true;
            if let Some(task) = queue.ports[port as usize].enqueue(task.cancel()) {
                immediate.push(task);
            }
        }

        queue.terminated.store(true, Ordering::Release);
        (immediate, notified)
    };

    // Immediate callbacks run after dropping admission because they may
    // re-enter the queue API.
    for task in immediate {
        task.run();
    }
    for (index, was_notified) in notified.into_iter().enumerate() {
        queue.ports[index].ready.notify_all();
        if was_notified {
            queue.notify_monitors(index as u32);
        }
    }

    let Some(callback) = callback else {
        // Dispatch loops must not exit while callbacks already running on
        // other threads still hold queue activity. With wait=false, end them
        // from the final activity lease instead of ending them immediately.
        if wait {
            queue.activity.wait();
            end_dispatch(&queue);
        } else {
            let finish = queue.clone();
            queue.activity.when_idle(Box::new(move || end_dispatch(&finish)));
        }
        return S_OK;
    };

    let (done, finished) = if wait {
        let (done, finished) = std::sync::mpsc::channel();
        (Some(done), Some(finished))
    } else {
        (None, None)
    };

    let context = context as usize;
    let schedule = move |queue: Arc<Queue>, callback: TerminatedCallback, context: usize,
                         done: Option<std::sync::mpsc::Sender<()>>| {
        let termination = Box::new(Termination {
            callback: callback as usize,
            context,
            done,
        });
        let immediate = queue.ports[COMPLETION as usize].enqueue(OwnedTask {
            owner: queue.id,
            task: Task::new(Box::into_raw(termination).cast(), terminated),
            canceled: false,
            activity: None,
            _keepalive: Some(queue.clone()),
        });
        // The termination callback is not subject to cancellation. It is
        // published only after accepted work has ended.
        if let Some(task) = immediate {
            task.run();
        }
        queue.notify_monitors(COMPLETION);
        // Manual dispatch must stay alive until the termination callback
        // itself is visible on the completion port.
        end_dispatch(&queue);
    };

    if wait {
        queue.activity.wait();
        schedule(queue, callback, context, done);
        let _ = finished.expect("wait=true has a completion receiver").recv();
    } else {
        let finish = queue.clone();
        queue.activity.when_idle(Box::new(move || {
            schedule(finish, callback, context, done);
        }));
    }
    S_OK
}

/// Lets manual dispatch loops exit only after the queue's accepted work
/// has drained and no later termination callback needs to be published.
fn end_dispatch(queue: &Queue) {
    queue.dispatch_ended.store(true, Ordering::Release);
    for port in &queue.ports {
        port.ready.notify_all();
    }
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

pub fn XTaskQueueRegisterMonitor(
    handle: *const Queue,
    context: *mut c_void,
    callback: Option<MonitorCallback>,
    token: *mut u64,
) -> HRESULT {
    let (Some(queue), Some(callback)) = (queue(handle), callback) else {
        return E_INVALIDARG;
    };
    if token.is_null() {
        return E_INVALIDARG;
    }
    let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    lock(&queue.monitors).push((id, context as usize, callback as usize));
    // SAFETY: checked non-null.
    unsafe { token.write(id) };
    S_OK
}

pub fn XTaskQueueUnregisterMonitor(handle: *const Queue, token: u64) {
    if let Some(queue) = queue(handle) {
        lock(&queue.monitors).retain(|m| m.0 != token);
    }
}

/// A new handle to the process queue, if there is one.
pub fn XTaskQueueGetCurrentProcessTaskQueue(out: *mut *const Queue) -> bool {
    let found = process_queue();
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(found.clone().map_or(std::ptr::null(), Arc::into_raw)) };
    }
    found.is_some()
}

pub fn XTaskQueueSetCurrentProcessTaskQueue(handle: *const Queue) {
    let new = if handle.is_null() {
        None
    } else {
        queue(handle)
    };
    *lock(&PROCESS_QUEUE) = Some(new);
}

/// An async block: what the title fills in, then the system area.
#[repr(C)]
pub struct AsyncBlock {
    pub queue: *const Queue,
    pub context: *mut c_void,
    pub callback: Option<CompletionRoutine>,
    /// Ours: [unused, status, result size, unused].
    pub internal: [usize; 4],
}

#[repr(C)]
pub struct ProviderData {
    pub block: *mut AsyncBlock,
    pub buffer_size: usize,
    pub buffer: *mut c_void,
    pub context: *mut c_void,
}

const OP_BEGIN: u32 = 0;
const OP_DO_WORK: u32 = 1;
const OP_GET_RESULT: u32 = 2;
const OP_CANCEL: u32 = 3;
const OP_CLEANUP: u32 = 4;

/// Provider callbacks hold a lease on their context. Completion and cleanup
/// are deferred until every callback that acquired a lease has returned.
#[derive(Default)]
struct CallState {
    done: bool,
    active_providers: usize,
    completion_claimed: bool,
    pending_completion: Option<(HRESULT, usize)>,
    cleanup_requested: bool,
    cleaned: bool,
}

/// One call in flight, until its result is taken or it fails.
struct Call {
    provider: Provider,
    context: usize,
    identity: usize,
    block: usize,
    state: Mutex<CallState>,
    finished: Condvar,
    /// Keeps provider-owned state alive while accepted workers still own this call.
    _keepalive: Option<Arc<dyn Any + Send + Sync>>,
}

impl Call {
    fn is_done(&self) -> bool {
        lock(&self.state).done
    }

    /// Call a provider while keeping its context alive for the whole callback.
    fn provider(
        self: &Arc<Self>,
        op: u32,
        block: *mut AsyncBlock,
        size: usize,
        buffer: *mut c_void,
    ) -> HRESULT {
        let admitted = {
            let mut state = lock(&self.state);
            if state.cleanup_requested
                || state.pending_completion.is_some()
                || (state.completion_claimed
                    && !state.done
                    && op != OP_GET_RESULT
                    && op != OP_CANCEL)
                || (state.done && op != OP_GET_RESULT)
            {
                false
            } else {
                state.active_providers += 1;
                true
            }
        };
        if !admitted {
            return E_ABORT;
        }

        let data = ProviderData {
            block,
            buffer_size: size,
            buffer,
            context: self.context as *mut c_void,
        };
        let result = (self.provider)(op, &data);
        self.provider_finished();
        result
    }

    fn provider_finished(self: &Arc<Self>) {
        let pending = {
            let mut state = lock(&self.state);
            debug_assert!(state.active_providers > 0, "provider activity underflow");
            state.active_providers = state.active_providers.saturating_sub(1);
            if state.active_providers == 0 {
                state.pending_completion.take()
            } else {
                None
            }
        };
        if let Some((result, required_size)) = pending {
            publish_completion(self, self.block as *mut AsyncBlock, result, required_size);
        }
        self.cleanup_if_ready();
    }

    fn request_cleanup(&self) {
        lock(&self.state).cleanup_requested = true;
        self.cleanup_if_ready();
    }

    fn cleanup_if_ready(&self) {
        let run = {
            let mut state = lock(&self.state);
            if state.cleanup_requested && state.active_providers == 0 && !state.cleaned {
                state.cleaned = true;
                true
            } else {
                false
            }
        };
        if run {
            let data = ProviderData {
                block: self.block as *mut AsyncBlock,
                buffer_size: 0,
                buffer: std::ptr::null_mut(),
                context: self.context as *mut c_void,
            };
            (self.provider)(OP_CLEANUP, &data);
        }
    }
}

/// Calls by block address.
static CALLS: LazyLock<Mutex<HashMap<usize, Arc<Call>>>> = LazyLock::new(Default::default);

fn call(block: *mut AsyncBlock) -> Option<Arc<Call>> {
    lock(&CALLS).get(&(block as usize)).cloned()
}

/// Whether `call` is still the call in flight on `block`: once it is over,
/// the title may begin another call on the same block.
fn is_current(call: &Arc<Call>, block: *mut AsyncBlock) -> bool {
    lock(&CALLS)
        .get(&(block as usize))
        .is_some_and(|current| Arc::ptr_eq(current, call))
}

/// The block's status and result-size words.
fn words(block: *mut AsyncBlock) -> (&'static AtomicUsize, &'static AtomicUsize) {
    // SAFETY: the title's block outlives the call; its system area is ours.
    unsafe {
        let internal = std::ptr::addr_of_mut!((*block).internal).cast::<AtomicUsize>();
        (&*internal.add(1), &*internal.add(2))
    }
}

fn status(block: *mut AsyncBlock) -> HRESULT {
    words(block).0.load(Ordering::Acquire) as u32 as i32
}

/// Whether the block's system area is all zero, as in a block not yet used.
fn zeroed(block: *mut AsyncBlock) -> bool {
    // SAFETY: the title's block, whose system area is ours to read.
    unsafe { std::ptr::addr_of!((*block).internal).read_volatile() == [0; 4] }
}

fn release(expected: &Arc<Call>, block: *mut AsyncBlock) {
    // Remove only the call whose provider is being cleaned up. A delayed
    // release must not remove a newer call that reused the same block address.
    let _removed = {
        let mut calls = lock(&CALLS);
        if calls
            .get(&(block as usize))
            .is_some_and(|current| Arc::ptr_eq(current, expected))
        {
            calls.remove(&(block as usize))
        } else {
            None
        }
    };
    // OP_CLEANUP waits until every provider callback lease has been released.
    expected.request_cleanup();
}

pub fn XAsyncBegin(
    block: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    identity_name: *const u8,
    provider: Option<Provider>,
) -> HRESULT {
    begin_with_keepalive(block, context, identity, identity_name, provider, None, None)
}

/// Begins a call whose provider context must outlive cancellation while
/// accepted workers still hold the call. `bind` installs a Weak reference
/// before OP_BEGIN is invoked, so a worker can capture the exact call rather
/// than looking it up later by a reusable AsyncBlock address.
fn begin_with_keepalive(
    block: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    _identity_name: *const u8,
    provider: Option<Provider>,
    keepalive: Option<Arc<dyn Any + Send + Sync>>,
    bind: Option<Box<dyn FnOnce(&Arc<Call>)>>,
) -> HRESULT {
    let Some(provider) = provider else {
        return E_INVALIDARG;
    };
    if block.is_null() {
        return E_INVALIDARG;
    }
    if let Some(left) = call(block) {
        // Calls are filed by block address, and one that succeeded stays
        // filed until its result is taken. A title that never takes it and
        // frees the block may get the same address for its next one, which
        // it zeroes as every new block must be; the block of a result left
        // behind never reads zero (it holds the result's size). So this is
        // a new block, and the call left behind ends here. A call in flight
        // keeps its address, and a block still holding a result is in use.
        let over = left.is_done();
        if !(over && zeroed(block)) {
            return E_INVALIDARG;
        }
        release(&left, block);
    }
    let (status, size) = words(block);
    status.store(E_PENDING as u32 as usize, Ordering::Release);
    size.store(0, Ordering::Release);
    let call = Arc::new(Call {
        provider,
        context: context as usize,
        identity: identity as usize,
        block: block as usize,
        state: Mutex::new(CallState::default()),
        finished: Condvar::new(),
        _keepalive: keepalive,
    });
    if let Some(bind) = bind {
        bind(&call);
    }
    lock(&CALLS).insert(block as usize, call.clone());
    // A failed begin fails the call, so the completion routine still runs.
    let hr = call.provider(OP_BEGIN, block, 0, std::ptr::null_mut());
    if hr < 0 {
        complete_call(&call, block, hr, 0);
    }
    S_OK
}

/// Queues the provider's `DoWork` on the block's work port. The work
/// belongs to the call that scheduled it: when it runs, that call may be
/// over and the block may hold another.
pub fn XAsyncSchedule(block: *mut AsyncBlock, delay_ms: u32) -> HRESULT {
    struct Work {
        call: Arc<Call>,
        block: *mut AsyncBlock,
    }
    extern "system" fn work(context: *mut c_void, canceled: bool) {
        // SAFETY: boxed in `XAsyncSchedule`; a task runs once.
        let Work { call, block } = *unsafe { Box::from_raw(context.cast::<Work>()) };
        if !is_current(&call, block) {
            return;
        }
        let hr = if canceled {
            E_ABORT
        } else {
            call.provider(OP_DO_WORK, block, 0, std::ptr::null_mut())
        };
        complete_call(&call, block, hr, 0);
    }
    if block.is_null() {
        return E_INVALIDARG;
    }
    let Some(call) = call(block) else {
        return E_INVALIDARG;
    };
    // SAFETY: a block in flight is valid.
    let handle = unsafe { (*block).queue };
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    let context = Box::into_raw(Box::new(Work { call, block }));
    let hr = queue.submit(WORK, delay_ms, Task::new(context.cast(), work));
    if hr < 0 {
        // Refused, so the task never runs.
        // SAFETY: still ours.
        drop(unsafe { Box::from_raw(context) });
    }
    hr
}

/// Records the result (the first one wins), wakes waiters and queues the
/// completion routine on the block's completion port.
pub fn XAsyncComplete(block: *mut AsyncBlock, result: HRESULT, required_size: usize) {
    if let Some(call) = call(block) {
        complete_call(&call, block, result, required_size);
    }
}

/// [`XAsyncComplete`] for `call`, which is or was in flight on `block`. Our
/// own completions name the call they belong to, not the block: if the
/// provider already completed it, the title may have begun another call on
/// the block, which a second complete by block would end.
/// A completion callback belongs to the call that captured it, not to
/// whichever call may later reuse the same AsyncBlock address.
struct Completion {
    block: usize,
    routine: CompletionRoutine,
}

extern "system" fn complete(context: *mut c_void, _canceled: bool) {
    // SAFETY: allocated in complete_call and invoked exactly once.
    let completion = unsafe { Box::from_raw(context.cast::<Completion>()) };
    (completion.routine)(completion.block as *mut AsyncBlock);
}

/// Claims the one terminal result for this call. Cancellation claims before
/// invoking provider code so a concurrent worker cannot publish success while
/// OP_CANCEL is still in progress.
fn claim_completion(call: &Arc<Call>) -> bool {
    let mut state = lock(&call.state);
    if state.done || state.completion_claimed {
        return false;
    }
    state.completion_claimed = true;
    true
}

/// Completes a call whose terminal claim is already held.
fn complete_claimed_call(
    call: &Arc<Call>,
    block: *mut AsyncBlock,
    result: HRESULT,
    required_size: usize,
) {
    let publish = {
        let mut state = lock(&call.state);
        if state.done {
            return;
        }
        if state.active_providers != 0 {
            // Wait for the last provider callback, including OP_CANCEL, to
            // release its context lease before publishing or cleaning up.
            state.pending_completion = Some((result, required_size));
            false
        } else {
            true
        }
    };
    if publish {
        publish_completion(call, block, result, required_size);
    }
}

fn complete_call(call: &Arc<Call>, block: *mut AsyncBlock, result: HRESULT, required_size: usize) {
    if result == E_PENDING || !claim_completion(call) {
        return;
    }
    complete_claimed_call(call, block, result, required_size);
}

/// Publishes a result after no provider callback is still using its context.
fn publish_completion(
    call: &Arc<Call>,
    block: *mut AsyncBlock,
    result: HRESULT,
    required_size: usize,
) {
    // Read the callback target before publishing completion: after the status
    // is visible the title may free or reuse the block.
    // SAFETY: a block in flight is valid until this completion is published.
    let (handle, routine) = unsafe { ((*block).queue, (*block).callback) };
    let (status, size) = words(block);
    size.store(required_size, Ordering::Release);
    status.store(result as u32 as usize, Ordering::Release);
    {
        let mut state = lock(&call.state);
        state.done = true;
        call.finished.notify_all();
    }

    // Publish status before cleanup, but do not run OP_CLEANUP while any
    // provider callback still holds its context lease.
    if result < 0 || required_size == 0 {
        release(call, block);
    }

    if let Some(routine) = routine {
        let completion = Box::new(Completion {
            block: block as usize,
            routine,
        });
        let task = Task::new(Box::into_raw(completion).cast(), complete);
        match queue(handle) {
            Some(queue) if queue.submit(COMPLETION, 0, task) == S_OK => {}
            _ => task.run(true),
        }
    }
}

pub fn XAsyncGetStatus(block: *mut AsyncBlock, wait: bool) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    if wait && let Some(call) = call(block) {
        let state = lock(&call.state);
        drop(call.finished.wait_while(state, |state| !state.done));
    }
    status(block)
}

pub fn XAsyncGetResultSize(block: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    if block.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let hr = status(block);
    // Any nonnegative completion carries a result, not just S_OK: S_FALSE
    // is a success code too and a provider may return data with it.
    if hr >= 0 {
        // SAFETY: checked non-null.
        unsafe { out.write(words(block).1.load(Ordering::Acquire)) };
    }
    hr
}

/// Asks the provider to cancel; the call fails with `E_ABORT` unless the
/// provider completed it first. A completed call is left alone.
pub fn XAsyncCancel(block: *mut AsyncBlock) {
    if let Some(call) = call(block) {
        // Cancellation must win its terminal claim before entering provider
        // code. OP_CANCEL may block or re-enter XAsyncComplete while a worker
        // is racing to publish its own result.
        if !claim_completion(&call) {
            return;
        }
        call.provider(OP_CANCEL, block, 0, std::ptr::null_mut());
        complete_claimed_call(&call, block, E_ABORT, 0);
    }
}

/// Has the provider write the result into `buffer`, then ends the call.
pub fn XAsyncGetResult(
    block: *mut AsyncBlock,
    identity: *const c_void,
    buffer_size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    let hr = status(block);
    let size = words(block).1.load(Ordering::Acquire);
    if hr < 0 || size == 0 {
        if hr >= 0 && !used.is_null() {
            // SAFETY: checked non-null.
            unsafe { used.write(0) };
        }
        return hr;
    }
    let Some(call) = call(block) else {
        return E_ILLEGAL_METHOD_CALL;
    };
    if call.identity != identity as usize {
        return E_INVALIDARG;
    }
    if buffer_size < size || buffer.is_null() {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    let hr = call.provider(OP_GET_RESULT, block, buffer_size, buffer);
    if !used.is_null() {
        // SAFETY: checked non-null.
        unsafe { used.write(size) };
    }
    release(&call, block);
    hr
}

/// Starts a call on `block` that is already over: it completes with `hr`
/// and no result data, through the block's completion port as usual.
pub fn finished(block: *mut AsyncBlock, identity: *const c_void, hr: HRESULT) -> HRESULT {
    finished_with(
        block,
        identity,
        if hr < 0 { Err(hr) } else { Ok(Vec::new()) },
    )
}

/// Like [`finished`], with the bytes `XAsyncGetResult` hands out for
/// `identity` (an error has none).
pub fn finished_with(
    block: *mut AsyncBlock,
    identity: *const c_void,
    result: Result<Vec<u8>, HRESULT>,
) -> HRESULT {
    type Data = Result<Vec<u8>, HRESULT>;
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; the context is the
        // boxed result until cleanup frees it.
        let data = unsafe { &*data };
        let result = data.context.cast::<Data>();
        match op {
            // SAFETY: boxed in `finished_with`; nothing runs after cleanup.
            OP_CLEANUP => drop(unsafe { Box::from_raw(result) }),
            OP_BEGIN => {
                // SAFETY: as above. Copied out: completing may clean up.
                let (hr, len) = match unsafe { &*result } {
                    Ok(bytes) => (S_OK, bytes.len()),
                    Err(hr) => (*hr, 0),
                };
                XAsyncComplete(data.block, hr, len);
            }
            // SAFETY: as above; the runtime checked the buffer's size.
            OP_GET_RESULT => unsafe {
                if let Ok(bytes) = &*result {
                    data.buffer
                        .cast::<u8>()
                        .copy_from(bytes.as_ptr(), bytes.len());
                }
            },
            _ => {}
        }
        S_OK
    }
    let context = Box::into_raw(Box::new(result));
    let hr = XAsyncBegin(
        block,
        context.cast(),
        identity,
        std::ptr::null(),
        Some(provider),
    );
    if hr < 0 {
        // Refused before the call existed, so no cleanup will come.
        // SAFETY: still ours.
        drop(unsafe { Box::from_raw(context) });
    }
    hr
}

/// Like [`finished_with`], but the result comes from `work`, run on a
/// thread of ours; the call stays pending until it returns (a dialog, say).
type PendingWork = Box<dyn FnOnce() -> Result<Vec<u8>, HRESULT> + Send>;

struct PendingData {
    work_and_result: Mutex<(Option<PendingWork>, Vec<u8>)>,
    call: Mutex<Weak<Call>>,
}


/// Starts pending provider work without allowing an OS thread creation
/// failure to unwind across the provider ABI and strand the async call.
fn spawn_pending_work(
    call: Arc<Call>,
    block: usize,
    state: usize,
    work: Option<PendingWork>,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    spawn(Box::new(move || {
        let result = work.map_or(Err(E_ABORT), |work| work());
        let (hr, len) = match &result {
            Ok(bytes) => (S_OK, bytes.len()),
            Err(hr) => (*hr, 0),
        };
        if let Ok(bytes) = result {
            // SAFETY: the worker retains the Call and its state.
            let state = unsafe { &*(state as *const PendingData) };
            lock(&state.work_and_result).1 = bytes;
        }
        complete_call(&call, block as *mut AsyncBlock, hr, len);
    }))
}

pub fn pending_with(
    block: *mut AsyncBlock,
    identity: *const c_void,
    work: impl FnOnce() -> Result<Vec<u8>, HRESULT> + Send + 'static,
) -> HRESULT {
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the Call retained by XAsyncBegin owns this PendingData.
        let data = unsafe { &*data };
        let state = data.context.cast::<PendingData>();
        match op {
            // The Call owns the state. In-flight workers retain the Call even
            // after cancellation removes it from CALLS.
            OP_CLEANUP => {}
            OP_BEGIN => {
                // Capture the exact call before starting a worker. A block
                // address may be reused as soon as cancellation completes it.
                // SAFETY: the Call's keepalive owns this state.
                let state_ref = unsafe { &*state };
                let Some(call) = lock(&state_ref.call).upgrade() else {
                    return E_ABORT;
                };
                let work = lock(&state_ref.work_and_result).0.take();
                let (block, state) = (data.block as usize, state as usize);
                if let Err(error) = spawn_pending_work(call, block, state, work, |worker| {
                    std::thread::Builder::new().spawn(worker).map(drop)
                }) {
                    tracing::warn!(%error, "XAsync pending worker creation failed");
                    return E_OUTOFMEMORY;
                }
            }
            // SAFETY: the runtime checked the result buffer's size.
            OP_GET_RESULT => unsafe {
                let state = (*state).work_and_result.lock().unwrap_or_else(|e| e.into_inner());
                data.buffer
                    .cast::<u8>()
                    .copy_from(state.1.as_ptr(), state.1.len());
            },
            _ => {}
        }
        S_OK
    }

    let state = Arc::new(PendingData {
        work_and_result: Mutex::new((Some(Box::new(work)), Vec::new())),
        call: Mutex::new(Weak::new()),
    });
    let context = Arc::as_ptr(&state) as *mut c_void;
    let keepalive: Arc<dyn Any + Send + Sync> = state.clone();
    let bind_state = state.clone();
    begin_with_keepalive(
        block,
        context,
        identity,
        std::ptr::null(),
        Some(provider),
        Some(keepalive),
        Some(Box::new(move |call| {
            *lock(&bind_state.call) = Arc::downgrade(call);
        })),
    )
}

/// The result of a call begun with [`finished_with`] for `identity`, as a
/// `T` written through `out`.
pub fn result<T>(block: *mut AsyncBlock, identity: *const c_void, out: *mut T) -> HRESULT {
    XAsyncGetResult(
        block,
        identity,
        size_of::<T>(),
        out.cast(),
        std::ptr::null_mut(),
    )
}

/// The bytes of a value, for [`finished_with`].
pub fn bytes<T: Copy>(value: T) -> Vec<u8> {
    // SAFETY: a `Copy` value is plain data; padding bytes are never read.
    unsafe { std::slice::from_raw_parts((&raw const value).cast::<u8>(), size_of::<T>()) }.to_vec()
}

type Work = extern "system" fn(*mut AsyncBlock) -> HRESULT;

/// Runs `work` on the block's work port as an async call of its own; its
/// return value is the call's result.
pub fn XAsyncRun(block: *mut AsyncBlock, work: Option<Work>) -> HRESULT {
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let data = unsafe { &*data };
        match op {
            OP_BEGIN => XAsyncSchedule(data.block, 0),
            OP_DO_WORK => {
                // SAFETY: the context is the `Work` given to `XAsyncRun`.
                let work = unsafe { std::mem::transmute::<*mut c_void, Work>(data.context) };
                work(data.block)
            }
            _ => S_OK,
        }
    }
    let Some(work) = work else {
        return E_INVALIDARG;
    };
    let identity = XAsyncRun as *const c_void;
    XAsyncBegin(
        block,
        work as *mut c_void,
        identity,
        std::ptr::null(),
        Some(provider),
    )
}

// The object `QueryApiImpl` returns. Each method takes the object first,
// then the API's arguments; slot offsets as titles call them.

pub static OBJECT: Object = Object::new("task queue", &VTABLE);

/// Its interface id is the provider's.
pub const INTERFACES: &[Interface] = &[(PROVIDER, PROVIDER, &OBJECT)];

type This = *const Object;
extern "system" fn m_get_status(_: This, b: *mut AsyncBlock, wait: u8) -> HRESULT {
    XAsyncGetStatus(b, wait != 0)
}
extern "system" fn m_get_result_size(_: This, b: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    XAsyncGetResultSize(b, out)
}
extern "system" fn m_cancel(_: This, b: *mut AsyncBlock) {
    XAsyncCancel(b)
}
extern "system" fn m_run(_: This, b: *mut AsyncBlock, work: Option<Work>) -> HRESULT {
    XAsyncRun(b, work)
}
extern "system" fn m_begin(
    _: This,
    b: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    name: *const u8,
    provider: Option<Provider>,
) -> HRESULT {
    XAsyncBegin(b, context, identity, name, provider)
}
extern "system" fn m_schedule(_: This, b: *mut AsyncBlock, delay: u32) -> HRESULT {
    XAsyncSchedule(b, delay)
}
extern "system" fn m_complete(_: This, b: *mut AsyncBlock, hr: HRESULT, size: usize) {
    XAsyncComplete(b, hr, size)
}
extern "system" fn m_get_result(
    _: This,
    b: *mut AsyncBlock,
    identity: *const c_void,
    size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    XAsyncGetResult(b, identity, size, buffer, used)
}
extern "system" fn m_create(
    _: This,
    work: u32,
    completion: u32,
    out: *mut *const Queue,
) -> HRESULT {
    XTaskQueueCreate(work, completion, out)
}
extern "system" fn m_create_composite(
    _: This,
    work: *const c_void,
    completion: *const c_void,
    out: *mut *const Queue,
) -> HRESULT {
    XTaskQueueCreateComposite(work, completion, out)
}
extern "system" fn m_get_port(
    _: This,
    q: *const Queue,
    port: u32,
    out: *mut *const c_void,
) -> HRESULT {
    XTaskQueueGetPort(q, port, out)
}
extern "system" fn m_duplicate(_: This, q: *const Queue, out: *mut *const Queue) -> HRESULT {
    XTaskQueueDuplicateHandle(q, out)
}
extern "system" fn m_dispatch(_: This, q: *const Queue, port: u32, timeout: u32) -> bool {
    XTaskQueueDispatch(q, port, timeout)
}
extern "system" fn m_close(_: This, q: *const Queue) {
    XTaskQueueCloseHandle(q)
}
extern "system" fn m_submit(
    _: This,
    q: *const Queue,
    port: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    XTaskQueueSubmitDelayedCallback(q, port, 0, context, callback)
}
extern "system" fn m_submit_delayed(
    _: This,
    q: *const Queue,
    port: u32,
    delay: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    XTaskQueueSubmitDelayedCallback(q, port, delay, context, callback)
}
extern "system" fn m_terminate(
    _: This,
    q: *const Queue,
    wait: u8,
    context: *mut c_void,
    callback: Option<TerminatedCallback>,
) -> HRESULT {
    XTaskQueueTerminate(q, wait != 0, context, callback)
}
extern "system" fn m_register_monitor(
    _: This,
    q: *const Queue,
    context: *mut c_void,
    callback: Option<MonitorCallback>,
    token: *mut u64,
) -> HRESULT {
    XTaskQueueRegisterMonitor(q, context, callback, token)
}
extern "system" fn m_unregister_monitor(_: This, q: *const Queue, token: u64) {
    XTaskQueueUnregisterMonitor(q, token)
}
extern "system" fn m_get_process_queue(_: This, out: *mut *const Queue) -> bool {
    XTaskQueueGetCurrentProcessTaskQueue(out)
}
extern "system" fn m_set_process_queue(_: This, q: *const Queue) {
    XTaskQueueSetCurrentProcessTaskQueue(q)
}
/// The runtime's debug check that the caller is not a time-critical thread,
/// which every runtime call in a title makes first.
extern "system" fn m_check_thread(_: This) {}

static VTABLE: Methods<31> = Methods([
    missing::<0> as *const (),         // 0x00 QueryInterface
    add_ref as *const (),              // 0x08 AddRef
    add_ref as *const (),              // 0x10 Release: the object is static
    m_get_status as *const (),         // 0x18
    m_get_result_size as *const (),    // 0x20
    m_cancel as *const (),             // 0x28
    m_run as *const (),                // 0x30
    m_begin as *const (),              // 0x38
    missing::<8> as *const (),         // 0x40
    m_schedule as *const (),           // 0x48
    m_complete as *const (),           // 0x50
    m_get_result as *const (),         // 0x58
    m_create as *const (),             // 0x60
    m_create_composite as *const (),   // 0x68
    m_get_port as *const (),           // 0x70
    m_duplicate as *const (),          // 0x78
    m_dispatch as *const (),           // 0x80
    m_close as *const (),              // 0x88
    m_submit as *const (),             // 0x90
    m_submit_delayed as *const (),     // 0x98
    missing::<20> as *const (),        // 0xa0 register a wait handle
    missing::<21> as *const (),        // 0xa8 unregister it
    m_terminate as *const (),          // 0xb0
    m_register_monitor as *const (),   // 0xb8
    m_unregister_monitor as *const (), // 0xc0
    m_get_process_queue as *const (),  // 0xc8
    m_set_process_queue as *const (),  // 0xd0
    missing::<27> as *const (),        // 0xd8 thread time-sensitivity
    missing::<28> as *const (),        // 0xe0
    m_check_thread as *const (),       // 0xe8
    missing::<30> as *const (),        // 0xf0
]);

#[cfg(test)]
mod pool_spawn_tests {
    use super::*;

    extern "system" fn noop(_: *mut c_void, _: bool) {}

    #[test]
    fn manual_queue_growth_failure_returns_the_callback_for_safe_fallback() {
        extern "system" fn noop(_: *mut c_void, _: bool) {}
        let queue = Queue::new([
            Port::new(Mode::Manual).unwrap(),
            Port::new(Mode::Manual).unwrap(),
        ]);
        queue.activity.add();
        let task = OwnedTask {
            owner: queue.id,
            task: Task::new(std::ptr::null_mut(), noop),
            canceled: false,
            activity: Some(queue.activity.clone()),
            _keepalive: Some(queue.clone()),
        };
        let mut tasks = VecDeque::new();
        let fallback = enqueue_reserved(&mut tasks, task, |tasks| tasks.try_reserve(usize::MAX))
            .expect("capacity overflow returns the callback without enqueueing");
        assert!(tasks.is_empty());
        fallback.run();
        assert_eq!(lock(&queue.activity.state).count, 0);
    }

    #[test]
    fn serialized_port_worker_creation_failure_is_reported() {
        let result = Port::new_with(Mode::Serialized, |_| {
            Err(std::io::Error::other("simulated worker creation failure"))
        });
        assert!(result.is_err());
    }

    #[test]
    fn pending_worker_creation_failure_is_returned_without_running_work() {
        extern "system" fn provider(_: u32, _: *const ProviderData) -> HRESULT {
            S_OK
        }

        let call = Arc::new(Call {
            provider,
            context: 0,
            identity: 0,
            block: 0,
            state: Mutex::new(CallState::default()),
            finished: Condvar::new(),
            _keepalive: None,
        });
        let ran = Arc::new(AtomicBool::new(false));
        let observed = ran.clone();
        let error = spawn_pending_work(
            call,
            0,
            0,
            Some(Box::new(move || {
                observed.store(true, Ordering::SeqCst);
                Ok(Vec::new())
            })),
            |_| Err(std::io::Error::other("simulated worker creation failure")),
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[test]
    fn a_failed_worker_spawn_returns_the_task_for_inline_execution() {
        let pool = Pool {
            state: Mutex::new((VecDeque::new(), 0)),
            ready: Condvar::new(),
        };
        let activity = Arc::new(Activity::default());
        activity.add();
        let task = OwnedTask {
            owner: 1,
            task: Task::new(std::ptr::null_mut(), noop),
            canceled: false,
            activity: Some(activity.clone()),
            _keepalive: None,
        };

        let fallback = pool
            .submit_with(
                task,
                |queued| queued.try_reserve(1),
                || Err(std::io::Error::other("simulated thread resource exhaustion")),
            )
            .expect("failed worker creation returns the queued task");
        assert!(lock(&pool.state).0.is_empty());
        assert_eq!(lock(&activity.state).count, 1);
        fallback.run();
        assert_eq!(lock(&activity.state).count, 0);
    }

    #[test]
    fn a_failed_pool_queue_reservation_falls_back_without_publishing() {
        let pool = Pool {
            state: Mutex::new((VecDeque::new(), 0)),
            ready: Condvar::new(),
        };
        let activity = Arc::new(Activity::default());
        activity.add();
        let task = OwnedTask {
            owner: 1,
            task: Task::new(std::ptr::null_mut(), noop),
            canceled: false,
            activity: Some(activity.clone()),
            _keepalive: None,
        };

        let fallback = pool
            .submit_with(
                task,
                |_| Err("simulated queue allocation failure"),
                || panic!("worker must not be created when queue allocation fails"),
            )
            .expect("the unpublished callback is returned for inline execution");
        assert!(lock(&pool.state).0.is_empty());
        assert_eq!(lock(&activity.state).count, 1);
        fallback.run();
        assert_eq!(lock(&activity.state).count, 0);
    }

    #[test]
    fn dropping_an_unpublished_callback_releases_queue_activity() {
        let activity = Arc::new(Activity::default());
        activity.add();
        let task = OwnedTask {
            owner: 1,
            task: Task::new(std::ptr::null_mut(), noop),
            canceled: false,
            activity: Some(activity.clone()),
            _keepalive: None,
        };
        drop(task);
        assert_eq!(lock(&activity.state).count, 0);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn activity_continuations_run_once_only_after_the_last_callback_returns() {
        let activity = Activity::default();
        let calls = Arc::new(AtomicU64::new(0));
        activity.add();
        activity.add();
        let observed = calls.clone();
        activity.when_idle(Box::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        activity.finish();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        activity.finish();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let observed = calls.clone();
        activity.when_idle(Box::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn immediate_callbacks_release_the_queue_activity_lease() {
        extern "system" fn noop(_: *mut c_void, _: bool) {}

        let queue = Queue::new([
            Port::new(Mode::Immediate).unwrap(),
            Port::new(Mode::Immediate).unwrap(),
        ]);
        assert_eq!(
            queue.submit(WORK, 0, Task::new(std::ptr::null_mut(), noop)),
            S_OK
        );
        assert_eq!(lock(&queue.activity.state).count, 0);
    }


    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::time::Instant;

    fn slot<F: Copy>(offset: usize) -> F {
        crate::modules::xgameruntime::method(&OBJECT, offset)
    }

    static RAN: AtomicU32 = AtomicU32::new(0);
    extern "system" fn count(context: *mut c_void, canceled: bool) {
        RAN.fetch_add(
            if canceled { 100 } else { context as u32 },
            Ordering::SeqCst,
        );
    }

    extern "system" fn record_immediate_cancellation(context: *mut c_void, canceled: bool) {
        // SAFETY: the test supplies a live AtomicU32 until the synchronous
        // immediate callback returns.
        let outcome = unsafe { &*context.cast::<AtomicU32>() };
        outcome.store(u32::from(canceled), Ordering::SeqCst);
    }

    fn immediate_task(queue: &Arc<Queue>, outcome: &AtomicU32) -> OwnedTask {
        queue.activity.add();
        OwnedTask {
            owner: queue.id,
            task: Task::new(std::ptr::from_ref(outcome).cast_mut().cast(), record_immediate_cancellation),
            canceled: false,
            activity: Some(queue.activity.clone()),
            _keepalive: Some(queue.clone()),
        }
    }

    #[test]
    fn immediate_callback_waiting_to_start_is_canceled_by_termination() {
        let queue = Queue::new([
            Port::new(Mode::Immediate).unwrap(),
            Port::new(Mode::Immediate).unwrap(),
        ]);
        let canceled = AtomicU32::new(0);

        // Model the interval after an immediate task was removed from its
        // port but before finish_delivery claims the right to invoke it.
        let task = immediate_task(&queue, &canceled);
        {
            let _admission = lock(&queue.admission);
            let _dispatch = lock(&queue.dispatch);
            queue.terminated.store(true, Ordering::Release);
        }
        queue.finish_delivery(WORK, Some(task));

        assert_eq!(canceled.load(Ordering::SeqCst), 1);
        assert_eq!(lock(&queue.activity.state).count, 0);
    }

    #[test]
    fn immediate_callback_claimed_before_termination_is_not_canceled() {
        let queue = Queue::new([
            Port::new(Mode::Immediate).unwrap(),
            Port::new(Mode::Immediate).unwrap(),
        ]);
        let canceled = AtomicU32::new(0);

        let task = queue.claim_immediate(immediate_task(&queue, &canceled));
        {
            let _admission = lock(&queue.admission);
            let _dispatch = lock(&queue.dispatch);
            queue.terminated.store(true, Ordering::Release);
        }
        task.run();

        assert_eq!(canceled.load(Ordering::SeqCst), 0);
        assert_eq!(lock(&queue.activity.state).count, 0);
    }

    #[test]
    fn manual_ports_run_callbacks_when_dispatched() {
        type Create = extern "system" fn(This, u32, u32, *mut *const Queue) -> HRESULT;
        type Submit = extern "system" fn(This, *const Queue, u32, *mut c_void, Callback) -> HRESULT;
        type Dispatch = extern "system" fn(This, *const Queue, u32, u32) -> bool;
        type Close = extern "system" fn(This, *const Queue);
        let this: This = &OBJECT;
        let mut q = std::ptr::null();
        assert_eq!(slot::<Create>(0x60)(this, 0, 0, &mut q), S_OK);
        assert_eq!(
            slot::<Submit>(0x90)(this, q, COMPLETION, 5 as *mut c_void, count),
            S_OK
        );
        assert_eq!(RAN.load(Ordering::SeqCst), 0, "manual: nothing runs yet");
        assert!(
            !slot::<Dispatch>(0x80)(this, q, WORK, 0),
            "work port is empty"
        );
        assert!(slot::<Dispatch>(0x80)(this, q, COMPLETION, 0));
        assert_eq!(RAN.load(Ordering::SeqCst), 5);
        assert!(!slot::<Dispatch>(0x80)(this, q, COMPLETION, 0));
        slot::<Close>(0x88)(this, q);
    }

    /// A provider that schedules its work and returns a u64 result.
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let data = unsafe { &*data };
        match op {
            OP_BEGIN => XAsyncSchedule(data.block, 0),
            OP_DO_WORK => {
                XAsyncComplete(data.block, S_OK, 8);
                S_OK
            }
            OP_GET_RESULT => {
                // SAFETY: at least 8 bytes, checked by the runtime.
                unsafe { data.buffer.cast::<u64>().write(data.context as u64) };
                S_OK
            }
            _ => S_OK,
        }
    }

    static COMPLETED: AtomicU32 = AtomicU32::new(0);
    extern "system" fn completed(_: *mut AsyncBlock) {
        COMPLETED.fetch_add(1, Ordering::SeqCst);
    }

    /// A title that never takes a call's result and frees its block: the
    /// next block allocated at that address (zeroed, as a new block must
    /// be) begins a call like any other.
    #[test]
    fn a_new_block_where_a_result_was_left_begins_a_call() {
        static CLEANED: AtomicU32 = AtomicU32::new(0);
        /// Completes at once with one byte to fetch; counts its cleanups.
        extern "system" fn left(op: u32, data: *const ProviderData) -> HRESULT {
            match op {
                // SAFETY: the runtime passes valid provider data.
                OP_BEGIN => XAsyncComplete(unsafe { (*data).block }, S_OK, 1),
                OP_CLEANUP => drop(CLEANED.fetch_add(1, Ordering::SeqCst)),
                _ => {}
            }
            S_OK
        }
        /// Never completes by itself.
        extern "system" fn idle(_: u32, _: *const ProviderData) -> HRESULT {
            S_OK
        }
        let fresh = || AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let (none, identity) = (std::ptr::null_mut(), 0x1e as *const c_void);
        let begin = |block: &mut AsyncBlock, provider: Provider| {
            XAsyncBegin(block, none, identity, std::ptr::null(), Some(provider))
        };

        let mut block = fresh();
        assert_eq!(begin(&mut block, left), S_OK);
        assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
        // The block as the call left it is still that call's.
        assert_eq!(begin(&mut block, left), E_INVALIDARG);
        assert_eq!(CLEANED.load(Ordering::SeqCst), 0);

        // Freed with its result never taken, and a new block in its place.
        block = fresh();
        assert_eq!(finished_with(&mut block, identity, Ok(vec![9])), S_OK);
        assert_eq!(CLEANED.load(Ordering::SeqCst), 1, "the call left behind");
        let mut value = 0u8;
        assert_eq!(result(&mut block, identity, &mut value), S_OK);
        assert_eq!(value, 9);
        assert!(call(&mut block).is_none());

        // A call still in flight keeps its address, whatever the block holds.
        let mut block = fresh();
        assert_eq!(begin(&mut block, idle), S_OK);
        block = fresh();
        assert_eq!(begin(&mut block, left), E_INVALIDARG);
        XAsyncComplete(&mut block, E_ABORT, 0);
        assert!(call(&mut block).is_none());
    }

    #[test]
    fn waiting_status_observes_completion_before_provider_cleanup_finishes() {
        struct Gate {
            entered: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
        }
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            if op == OP_CLEANUP {
                // SAFETY: the test gives this provider one boxed Gate; cleanup
                // is called exactly once for this zero-result completion.
                let gate = unsafe { Box::from_raw((*data).context.cast::<Gate>()) };
                gate.entered.send(()).unwrap();
                gate.release.recv().unwrap();
            }
            S_OK
        }

        let (entered, has_entered) = std::sync::mpsc::channel();
        let (release, may_release) = std::sync::mpsc::channel();
        let context = Box::into_raw(Box::new(Gate {
            entered,
            release: may_release,
        }));
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        assert_eq!(
            XAsyncBegin(&mut block, context.cast(), std::ptr::null(), std::ptr::null(), Some(provider)),
            S_OK
        );

        let block_address = &mut block as *mut AsyncBlock as usize;
        let completing = std::thread::spawn(move || {
            XAsyncComplete(block_address as *mut AsyncBlock, E_ABORT, 0);
        });
        has_entered.recv_timeout(Duration::from_secs(2)).unwrap();

        // OP_CLEANUP is deliberately blocked. The result must already be
        // published, rather than appearing as E_PENDING with no CALLS entry.
        assert_eq!(XAsyncGetStatus(&mut block, true), E_ABORT);
        release.send(()).unwrap();
        completing.join().unwrap();
    }

    #[test]
    fn queued_completion_uses_the_callback_captured_for_its_call() {
        static FIRST: AtomicU32 = AtomicU32::new(0);
        static SECOND: AtomicU32 = AtomicU32::new(0);
        extern "system" fn first(_: *mut AsyncBlock) {
            FIRST.fetch_add(1, Ordering::SeqCst);
        }
        extern "system" fn second(_: *mut AsyncBlock) {
            SECOND.fetch_add(1, Ordering::SeqCst);
        }
        extern "system" fn provider(_: u32, _: *const ProviderData) -> HRESULT {
            S_OK
        }

        FIRST.store(0, Ordering::SeqCst);
        SECOND.store(0, Ordering::SeqCst);
        let mut queue = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut queue), S_OK);
        let mut block = AsyncBlock {
            queue,
            context: std::ptr::null_mut(),
            callback: Some(first),
            internal: [0; 4],
        };
        assert_eq!(
            XAsyncBegin(&mut block, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), Some(provider)),
            S_OK
        );
        XAsyncComplete(&mut block, S_OK, 0);

        // Before the manual completion port is dispatched, changing the
        // callback field must not redirect the already-published completion.
        block.callback = Some(second);
        assert_eq!(block.callback.map(|callback| callback as *const () as usize), Some(second as *const () as usize));
        assert!(XTaskQueueDispatch(queue, COMPLETION, 0));
        assert_eq!(FIRST.load(Ordering::SeqCst), 1);
        assert_eq!(SECOND.load(Ordering::SeqCst), 0);
        XTaskQueueCloseHandle(queue);
    }

    #[test]
    fn async_calls_complete_and_return_results() {
        let mut q = std::ptr::null();
        // Work on a thread pool, completion dispatched by hand.
        assert_eq!(XTaskQueueCreate(1, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: Some(completed),
            internal: [0; 4],
        };
        let identity = 0x1d as *const c_void;
        assert_eq!(
            XAsyncBegin(
                &mut block,
                42 as *mut c_void,
                identity,
                std::ptr::null(),
                Some(provider)
            ),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, true), S_OK);
        let mut size = 0;
        assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_OK);
        assert_eq!(size, 8);
        assert_eq!(COMPLETED.load(Ordering::SeqCst), 0, "completion is manual");
        assert!(XTaskQueueDispatch(q, COMPLETION, INFINITE));
        assert_eq!(COMPLETED.load(Ordering::SeqCst), 1);

        let mut value = 0u64;
        let mut small = 0u32;
        let out = (&mut small as *mut u32).cast();
        assert_eq!(
            XAsyncGetResult(&mut block, identity, 4, out, std::ptr::null_mut()),
            E_NOT_SUFFICIENT_BUFFER
        );
        let out = (&mut value as *mut u64).cast();
        let mut used = 0;
        assert_eq!(
            XAsyncGetResult(&mut block, identity, 8, out, &mut used),
            S_OK
        );
        assert_eq!((value, used), (42, 8));
        assert!(call(&mut block).is_none(), "the call ends with its result");
        XTaskQueueCloseHandle(q);
    }

    /// What a test sees of a block that a title reuses: its completion
    /// routine begins the next call on the same block.
    #[derive(Default)]
    struct Reuse {
        completions: AtomicU32,
        next_begun: AtomicBool,
        next_worked: AtomicBool,
    }

    /// A block whose completion routine is [`begin_next`].
    fn reused_block(queue: *const Queue, reuse: &Reuse) -> AsyncBlock {
        AsyncBlock {
            queue,
            context: std::ptr::from_ref(reuse).cast_mut().cast(),
            callback: Some(begin_next),
            internal: [0; 4],
        }
    }

    /// Begins a call without an identity.
    fn begin(block: *mut AsyncBlock, context: *mut c_void, provider: Provider) -> HRESULT {
        let none = std::ptr::null();
        XAsyncBegin(block, context, none, none.cast(), Some(provider))
    }

    /// Begins the next call on the block the first time a call completes,
    /// as a title that keeps one block for repeated calls does.
    extern "system" fn begin_next(block: *mut AsyncBlock) {
        // SAFETY: the block is from `reused_block`, its `Reuse` still alive.
        let context = unsafe { (*block).context };
        // SAFETY: as above.
        let reuse = unsafe { &*context.cast::<Reuse>() };
        if reuse.completions.fetch_add(1, Ordering::SeqCst) == 0 {
            let hr = begin(block, context, next_call);
            reuse.next_begun.store(hr == S_OK, Ordering::SeqCst);
        }
    }

    /// The next call's provider: it never ends on its own, and notes being
    /// asked to work.
    extern "system" fn next_call(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; its context is
        // the test's `Reuse`.
        let reuse = unsafe { &*(*data).context.cast::<Reuse>() };
        if op == OP_DO_WORK {
            reuse.next_worked.store(true, Ordering::SeqCst);
            return E_PENDING;
        }
        S_OK
    }

    /// A provider that ends its call itself, in `DoWork` and on cancel, then
    /// returns `S_OK`, as providers do.
    extern "system" fn ends_itself(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let block = unsafe { (*data).block };
        match op {
            OP_DO_WORK => XAsyncComplete(block, S_OK, 0),
            OP_CANCEL => XAsyncComplete(block, E_ABORT, 0),
            _ => {}
        }
        S_OK
    }

    #[test]
    fn a_finished_calls_work_result_leaves_the_next_call_alone() {
        let mut q = std::ptr::null();
        // Work dispatched by hand; completion routines run where the call
        // completes, inside the provider's `DoWork`.
        assert_eq!(XTaskQueueCreate(0, 3, &mut q), S_OK);
        let reuse = Reuse::default();
        let mut block = reused_block(q, &reuse);
        assert_eq!(begin(&mut block, std::ptr::null_mut(), ends_itself), S_OK);
        assert_eq!(XAsyncSchedule(&mut block, 0), S_OK);
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert!(reuse.next_begun.load(Ordering::SeqCst));
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        assert_eq!(reuse.completions.load(Ordering::SeqCst), 1);

        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn a_canceled_call_leaves_the_next_call_alone() {
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 3, &mut q), S_OK);
        let reuse = Reuse::default();
        let mut block = reused_block(q, &reuse);
        assert_eq!(begin(&mut block, std::ptr::null_mut(), ends_itself), S_OK);
        assert_eq!(XAsyncSchedule(&mut block, 0), S_OK);
        // The provider ends the call on cancel, before its work has run.
        XAsyncCancel(&mut block);
        assert!(reuse.next_begun.load(Ordering::SeqCst));
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        // The canceled call's work is still queued; it runs nothing now.
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert!(!reuse.next_worked.load(Ordering::SeqCst));
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        assert_eq!(reuse.completions.load(Ordering::SeqCst), 1);

        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn a_nonnegative_completion_still_returns_its_payload() {
        const S_FALSE: HRESULT = 1;
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: the runtime passes valid provider data.
            let data = unsafe { &*data };
            match op {
                OP_BEGIN => XAsyncSchedule(data.block, 0),
                OP_DO_WORK => {
                    XAsyncComplete(data.block, S_FALSE, 8);
                    S_OK
                }
                OP_GET_RESULT => {
                    // SAFETY: the caller checked eight bytes.
                    unsafe { data.buffer.cast::<u64>().write(0x1234) };
                    S_OK
                }
                _ => S_OK,
            }
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let identity = 0x77 as *const c_void;
        assert_eq!(
            XAsyncBegin(&mut block, std::ptr::null_mut(), identity, std::ptr::null(), Some(provider)),
            S_OK
        );
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert_eq!(XAsyncGetStatus(&mut block, false), S_FALSE);
        let mut size = 0;
        assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_FALSE);
        assert_eq!(size, 8);
        let mut value = 0u64;
        let mut used = 0;
        assert_eq!(
            XAsyncGetResult(&mut block, identity, 8, (&mut value as *mut u64).cast(), &mut used),
            S_OK
        );
        assert_eq!((value, used), (0x1234, 8));
        assert!(call(&raw mut block).is_none(), "the call ends with its result");
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn cancellation_claim_wins_over_a_concurrent_provider_completion() {
        use std::sync::atomic::AtomicU32;

        struct Gate {
            cancel_entered: AtomicBool,
            allow_cancel_return: AtomicBool,
            cancels: AtomicU32,
            cleanups: AtomicU32,
        }

        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: the test owns this boxed Arc until OP_CLEANUP.
            let data = unsafe { &*data };
            match op {
                OP_CANCEL => {
                    // SAFETY: the context is a boxed Arc retained by the test.
                    let gate = unsafe { &*data.context.cast::<Arc<Gate>>() };
                    gate.cancels.fetch_add(1, Ordering::SeqCst);
                    gate.cancel_entered.store(true, Ordering::Release);
                    while !gate.allow_cancel_return.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                }
                OP_CLEANUP => {
                    // SAFETY: cleanup owns the one boxed Arc passed at begin.
                    let gate = unsafe { Box::from_raw(data.context.cast::<Arc<Gate>>()) };
                    gate.cleanups.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
            S_OK
        }

        let gate = Arc::new(Gate {
            cancel_entered: AtomicBool::new(false),
            allow_cancel_return: AtomicBool::new(false),
            cancels: AtomicU32::new(0),
            cleanups: AtomicU32::new(0),
        });
        let context = Box::into_raw(Box::new(gate.clone())).cast();
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        assert_eq!(
            XAsyncBegin(&mut block, context, std::ptr::null(), std::ptr::null(), Some(provider)),
            S_OK
        );

        let block_address = &mut block as *mut AsyncBlock as usize;
        let canceling = std::thread::spawn(move || XAsyncCancel(block_address as *mut AsyncBlock));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !gate.cancel_entered.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "provider cancel did not start");
            std::thread::yield_now();
        }

        // A work thread finishes while OP_CANCEL is still running. Cancellation
        // already owns the terminal claim, so this success must not win.
        XAsyncComplete(&mut block, S_OK, 1);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        gate.allow_cancel_return.store(true, Ordering::Release);
        canceling.join().unwrap();

        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        assert_eq!(gate.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(gate.cleanups.load(Ordering::SeqCst), 1);
        assert!(call(&mut block).is_none());
    }

    #[test]
    fn canceling_a_completed_call_leaves_it_alone() {
        static CANCELS: AtomicU32 = AtomicU32::new(0);
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: the runtime passes valid provider data.
            let data = unsafe { &*data };
            match op {
                OP_BEGIN => {
                    XAsyncComplete(data.block, S_OK, 1);
                    S_OK
                }
                OP_CANCEL => {
                    CANCELS.fetch_add(1, Ordering::SeqCst);
                    S_OK
                }
                OP_GET_RESULT => {
                    // SAFETY: the runtime checked one byte.
                    unsafe { data.buffer.cast::<u8>().write(0x5a) };
                    S_OK
                }
                _ => S_OK,
            }
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let identity = 0x78 as *const c_void;
        assert_eq!(
            XAsyncBegin(
                &mut block,
                std::ptr::null_mut(),
                identity,
                std::ptr::null(),
                Some(provider),
            ),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
        XAsyncCancel(&mut block);
        assert_eq!(CANCELS.load(Ordering::SeqCst), 0);
        assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
        let mut byte = 0u8;
        let mut used = 0;
        assert_eq!(
            XAsyncGetResult(
                &mut block,
                identity,
                1,
                (&mut byte as *mut u8).cast(),
                &mut used,
            ),
            S_OK
        );
        assert_eq!((byte, used), (0x5a, 1));
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn run_returns_the_work_result() {
        extern "system" fn work(_: *mut AsyncBlock) -> HRESULT {
            E_ABORT
        }
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        assert_eq!(
            slot::<extern "system" fn(This, *mut AsyncBlock, Option<Work>) -> HRESULT>(0x30)(
                &OBJECT,
                &mut block,
                Some(work)
            ),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, true), E_ABORT);
    }

    #[test]
    fn pool_callbacks_may_wait_for_each_other() {
        static SECOND: AtomicBool = AtomicBool::new(false);
        static FIRST: AtomicBool = AtomicBool::new(false);
        extern "system" fn waits(_: *mut c_void, _: bool) {
            let start = std::time::Instant::now();
            while !SECOND.load(Ordering::SeqCst) && start.elapsed().as_secs() < 5 {
                std::thread::yield_now();
            }
            FIRST.store(SECOND.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        extern "system" fn releases(_: *mut c_void, _: bool) {
            SECOND.store(true, Ordering::SeqCst);
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        let none = std::ptr::null_mut();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(waits)),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(releases)),
            S_OK
        );
        let start = std::time::Instant::now();
        while !FIRST.load(Ordering::SeqCst) && start.elapsed().as_secs() < 10 {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(FIRST.load(Ordering::SeqCst));
        XTaskQueueCloseHandle(q);
    }

    /// A dispatcher thread's loop, `while (XTaskQueueDispatch(queue, port,
    /// INFINITE));`, ends when its queue is terminated: nothing can be
    /// submitted to it any more, so nothing else would ever wake it.
    #[test]
    fn terminate_ends_a_waiting_dispatch() {
        static RAN: AtomicU32 = AtomicU32::new(0);
        extern "system" fn ran(_: *mut c_void, _: bool) {
            RAN.fetch_add(1, Ordering::SeqCst);
        }
        /// Dispatches `queue`'s work until a dispatch returns false, then
        /// says so.
        fn dispatcher(queue: *const Queue) -> std::sync::mpsc::Receiver<()> {
            let (done, ended) = std::sync::mpsc::channel();
            let queue = queue as usize;
            std::thread::spawn(move || {
                while XTaskQueueDispatch(queue as *const Queue, WORK, INFINITE) {}
                let _ = done.send(());
            });
            ended
        }
        let run_one = |queue, total| {
            let none = std::ptr::null_mut();
            assert_eq!(
                XTaskQueueSubmitDelayedCallback(queue, WORK, 0, none, Some(ran)),
                S_OK
            );
            for _ in 0..500 {
                if RAN.load(Ordering::SeqCst) == total {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("callback {total} did not run");
        };
        let (long, short) = (Duration::from_secs(5), Duration::from_millis(200));
        let none = std::ptr::null_mut();

        // Two queues on the same manual ports.
        let (mut a, mut b) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueCreate(0, 0, &mut a), S_OK);
        let (mut work, mut completion) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueGetPort(a, WORK, &mut work), S_OK);
        assert_eq!(XTaskQueueGetPort(a, COMPLETION, &mut completion), S_OK);
        assert_eq!(XTaskQueueCreateComposite(work, completion, &mut b), S_OK);

        let ended = dispatcher(a);
        run_one(a, 1);
        // The other queue's end is not this one's: the wait goes on and
        // still runs what comes in.
        assert_eq!(XTaskQueueTerminate(b, false, none, None), S_OK);
        assert!(
            ended.recv_timeout(short).is_err(),
            "ended with another queue"
        );
        run_one(a, 2);
        // Its own queue's end is.
        assert_eq!(XTaskQueueTerminate(a, false, none, None), S_OK);
        assert!(
            ended.recv_timeout(long).is_ok(),
            "still waiting on a terminated queue"
        );
        // And a dispatch that starts after the end returns at once.
        assert!(!XTaskQueueDispatch(a, WORK, INFINITE));
        XTaskQueueCloseHandle(a);
        XTaskQueueCloseHandle(b);
    }

    #[test]
    fn closing_a_queue_handle_does_not_drop_accepted_manual_callbacks() {
        static RAN: AtomicU32 = AtomicU32::new(0);
        extern "system" fn callback(_: *mut c_void, canceled: bool) {
            RAN.store(u32::from(canceled) + 1, Ordering::SeqCst);
        }

        RAN.store(0, Ordering::SeqCst);
        let mut handle = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut handle), S_OK);
        let queue_ref = queue(handle).expect("created queue handle is valid");
        let weak = Arc::downgrade(&queue_ref);
        drop(queue_ref);

        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                handle,
                WORK,
                0,
                std::ptr::null_mut(),
                Some(callback),
            ),
            S_OK
        );
        XTaskQueueCloseHandle(handle);

        // The only remaining strong reference is held by the queued callback.
        let queue_ref = weak.upgrade().expect("queued callback keeps its queue alive");
        let task = queue_ref.ports[WORK as usize]
            .take(0, || false)
            .expect("closing the public handle must not discard the callback");
        drop(queue_ref);
        task.run();
        assert_eq!(RAN.load(Ordering::SeqCst), 1);
        assert!(weak.upgrade().is_none(), "queue is released after the callback");
    }

    #[test]
    fn no_callback_termination_keeps_dispatchers_alive_until_running_work_finishes() {
        static STARTED: AtomicBool = AtomicBool::new(false);
        static RELEASE: AtomicBool = AtomicBool::new(false);
        extern "system" fn block_until_released(_: *mut c_void, _: bool) {
            STARTED.store(true, Ordering::Release);
            while !RELEASE.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
        }

        STARTED.store(false, Ordering::SeqCst);
        RELEASE.store(false, Ordering::SeqCst);
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                q,
                WORK,
                0,
                std::ptr::null_mut(),
                Some(block_until_released),
            ),
            S_OK
        );

        let raw = q as usize;
        let (work_done, work_finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            assert!(XTaskQueueDispatch(raw as *const Queue, WORK, INFINITE));
            let _ = work_done.send(());
        });
        let start = Instant::now();
        while !STARTED.load(Ordering::Acquire) {
            assert!(start.elapsed() < Duration::from_secs(5), "work callback did not start");
            std::thread::yield_now();
        }

        let (dispatch_done, dispatch_finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while XTaskQueueDispatch(raw as *const Queue, WORK, INFINITE) {}
            let _ = dispatch_done.send(());
        });

        assert_eq!(
            XTaskQueueTerminate(q, false, std::ptr::null_mut(), None),
            S_OK
        );
        assert!(
            dispatch_finished.recv_timeout(Duration::from_millis(100)).is_err(),
            "dispatch exited while an accepted callback was still running"
        );

        RELEASE.store(true, Ordering::Release);
        work_finished
            .recv_timeout(Duration::from_secs(5))
            .expect("running callback did not finish");
        dispatch_finished
            .recv_timeout(Duration::from_secs(5))
            .expect("dispatcher did not exit after the last callback returned");
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminating_a_composite_queue_preserves_other_queues_sharing_its_ports() {
        static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
        extern "system" fn note(_: *mut c_void, canceled: bool) {
            lock(&EVENTS).push(if canceled { "canceled" } else { "ran" });
        }

        let (mut owner, mut composite) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueCreate(0, 0, &mut owner), S_OK);
        let (mut work, mut completion) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueGetPort(owner, WORK, &mut work), S_OK);
        assert_eq!(XTaskQueueGetPort(owner, COMPLETION, &mut completion), S_OK);
        assert_eq!(XTaskQueueCreateComposite(work, completion, &mut composite), S_OK);

        let none = std::ptr::null_mut();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(owner, WORK, 0, none, Some(note)),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(composite, WORK, 0, none, Some(note)),
            S_OK
        );
        assert_eq!(
            XTaskQueueTerminate(composite, false, none, None),
            S_OK
        );
        assert!(lock(&EVENTS).is_empty(), "manual tasks are dispatched on their port");

        assert!(XTaskQueueDispatch(owner, WORK, 0));
        assert_eq!(*lock(&EVENTS), ["ran"]);
        assert!(XTaskQueueDispatch(owner, WORK, 0));
        assert_eq!(*lock(&EVENTS), ["ran", "canceled"]);
        assert!(!XTaskQueueDispatch(owner, WORK, 0));

        XTaskQueueCloseHandle(composite);
        XTaskQueueCloseHandle(owner);
    }

    #[test]
    fn terminate_notifies_manual_port_monitors_for_canceled_callbacks() {
        use std::sync::atomic::{AtomicU32, Ordering};

        static CALLS: AtomicU32 = AtomicU32::new(0);
        extern "system" fn monitor(_: *mut c_void, _: *const Queue, _: u32) {
            CALLS.fetch_add(1, Ordering::SeqCst);
        }
        extern "system" fn noop(_: *mut c_void, _: bool) {}

        CALLS.store(0, Ordering::SeqCst);
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut token = 0;
        assert_eq!(
            XTaskQueueRegisterMonitor(q, std::ptr::null_mut(), Some(monitor), &mut token),
            S_OK
        );
        let none = std::ptr::null_mut();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(noop)),
            S_OK
        );
        assert_eq!(CALLS.load(Ordering::SeqCst), 1, "submission wakes the monitor");

        assert_eq!(XTaskQueueTerminate(q, false, none, None), S_OK);
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            2,
            "re-publishing canceled work must wake manual dispatch integrations"
        );
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert!(!XTaskQueueDispatch(q, WORK, 0));
        XTaskQueueUnregisterMonitor(q, token);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_cancels_manual_work_on_its_port_and_finishes_asynchronously() {
        static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
        extern "system" fn terminated(_: *mut c_void) {
            lock(&EVENTS).push("terminated");
        }
        extern "system" fn note(_: *mut c_void, canceled: bool) {
            lock(&EVENTS).push(if canceled { "canceled" } else { "ran" });
        }

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let none = std::ptr::null_mut();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(note)),
            S_OK
        );
        assert_eq!(XTaskQueueTerminate(q, false, none, Some(terminated)), S_OK);
        assert!(lock(&EVENTS).is_empty(), "manual cancellation is dispatched");

        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert_eq!(*lock(&EVENTS), ["canceled"]);
        // The termination callback is queued after the canceled work callback
        // releases its activity lease.
        assert!(XTaskQueueDispatch(q, COMPLETION, INFINITE));
        assert_eq!(*lock(&EVENTS), ["canceled", "terminated"]);
        assert!(!XTaskQueueDispatch(q, WORK, 0));
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(note)),
            E_ABORT
        );
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_waits_for_thread_pool_callbacks_and_termination_callback() {
        static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
        extern "system" fn terminated(_: *mut c_void) {
            lock(&EVENTS).push("terminated");
        }
        extern "system" fn note(_: *mut c_void, canceled: bool) {
            lock(&EVENTS).push(if canceled { "canceled" } else { "ran" });
        }

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        let none = std::ptr::null_mut();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(note)),
            S_OK
        );
        assert_eq!(XTaskQueueTerminate(q, true, none, Some(terminated)), S_OK);
        assert_eq!(*lock(&EVENTS), ["canceled", "terminated"]);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn canceling_pending_work_keeps_state_alive_and_scopes_completion_to_its_call() {
        let (started, started_rx) = std::sync::mpsc::channel();
        let (resume, resume_rx) = std::sync::mpsc::channel();
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let identity = 0x79 as *const c_void;
        assert_eq!(
            pending_with(&mut block, identity, move || {
                started.send(()).unwrap();
                resume_rx.recv().unwrap();
                Ok(vec![0x5a])
            }),
            S_OK
        );
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Cancellation removes the call from the block-address lookup, but
        // the accepted worker must keep its provider state alive.
        let pending = call(&mut block).expect("pending call");
        let pending_weak = Arc::downgrade(&pending);
        drop(pending);
        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        assert!(
            pending_weak.upgrade().is_some(),
            "the worker must retain the canceled call until it exits"
        );

        // Reuse the same block while the old worker is still running. Its
        // eventual completion must not complete this new call.
        block.internal = [0; 4];
        extern "system" fn idle(_: u32, _: *const ProviderData) -> HRESULT {
            S_OK
        }
        assert_eq!(
            XAsyncBegin(&mut block, std::ptr::null_mut(), identity, std::ptr::null(), Some(idle)),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);

        resume.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while pending_weak.upgrade().is_some() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(
            pending_weak.upgrade().is_none(),
            "the worker must release the canceled call when it exits"
        );
        assert_eq!(
            XAsyncGetStatus(&mut block, false),
            E_PENDING,
            "the old worker must not complete the reused block's new call"
        );
        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
    }

    #[test]
    fn async_cleanup_waits_for_inflight_provider_callbacks() {
        struct Probe {
            started: std::sync::mpsc::Sender<()>,
            resume: Mutex<std::sync::mpsc::Receiver<()>>,
            finished: std::sync::mpsc::Sender<()>,
            cleaned: std::sync::mpsc::Sender<()>,
        }

        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: the test owns this provider context until OP_CLEANUP.
            let data = unsafe { &*data };
            match op {
                OP_BEGIN => XAsyncSchedule(data.block, 0),
                OP_DO_WORK => {
                    // Clone shared state before blocking so the regression test
                    // does not itself dereference freed memory if cleanup is early.
                    // SAFETY: provider context is a boxed Arc<Probe>.
                    let probe = unsafe { &*data.context.cast::<Arc<Probe>>() }.clone();
                    let _ = probe.started.send(());
                    let _ = lock(&probe.resume).recv();
                    let _ = probe.finished.send(());
                    S_OK
                }
                OP_CANCEL => S_OK,
                OP_CLEANUP => {
                    // SAFETY: the provider context is the Box created below.
                    let probe = unsafe { Box::from_raw(data.context.cast::<Arc<Probe>>()) };
                    let _ = probe.cleaned.send(());
                    drop(probe);
                    S_OK
                }
                _ => S_OK,
            }
        }

        let (started, started_rx) = std::sync::mpsc::channel();
        let (resume, resume_rx) = std::sync::mpsc::channel();
        let (finished, finished_rx) = std::sync::mpsc::channel();
        let (cleaned, cleaned_rx) = std::sync::mpsc::channel();
        let probe = Arc::new(Probe {
            started,
            resume: Mutex::new(resume_rx),
            finished,
            cleaned,
        });
        let context = Box::into_raw(Box::new(probe)) as *mut c_void;
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };

        assert_eq!(
            XAsyncBegin(
                &mut block,
                context,
                0x7a as *const c_void,
                std::ptr::null(),
                Some(provider),
            ),
            S_OK
        );
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        XAsyncCancel(&mut block);
        let cleaned_early = cleaned_rx.try_recv().is_ok();
        resume.send(()).unwrap();
        finished_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        if !cleaned_early {
            cleaned_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        assert!(
            !cleaned_early,
            "OP_CLEANUP ran while OP_DO_WORK callback was still running"
        );
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
    }

    #[test]
    fn terminate_cancels_delayed_callbacks() {
        static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
        extern "system" fn delayed(_: *mut c_void, canceled: bool) {
            lock(&EVENTS).push(if canceled { "canceled" } else { "ran" });
        }
        extern "system" fn terminated(_: *mut c_void) {
            lock(&EVENTS).push("terminated");
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        let none = std::ptr::null_mut();
        let hr = XTaskQueueSubmitDelayedCallback(q, WORK, 50, none, Some(delayed));
        assert_eq!(hr, S_OK);
        assert_eq!(XTaskQueueTerminate(q, true, none, Some(terminated)), S_OK);
        assert_eq!(*lock(&EVENTS), ["canceled", "terminated"]);
        // Its delay passes without it running.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(*lock(&EVENTS), ["canceled", "terminated"]);
        XTaskQueueCloseHandle(q);
    }
}
