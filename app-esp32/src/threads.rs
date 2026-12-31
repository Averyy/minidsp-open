//! Thread spawning helpers: PSRAM stacks, and long-lived workers for
//! recurring jobs.

use esp_idf_hal::task::thread::{MallocCap, ThreadSpawnConfiguration};
use log::warn;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

fn copy_thread_spawn_configuration(conf: &ThreadSpawnConfiguration) -> ThreadSpawnConfiguration {
    ThreadSpawnConfiguration {
        name: conf.name,
        stack_size: conf.stack_size,
        priority: conf.priority,
        inherit: conf.inherit,
        pin_to_core: conf.pin_to_core,
        stack_alloc_caps: conf.stack_alloc_caps,
    }
}

pub struct AtPriority(u32);

impl AtPriority {
    pub fn new(priority: u32) -> Self {
        let own = unsafe { esp_idf_svc::sys::uxTaskPriorityGet(core::ptr::null_mut()) };
        unsafe { esp_idf_svc::sys::vTaskPrioritySet(core::ptr::null_mut(), priority) };
        Self(own)
    }
}

impl Drop for AtPriority {
    fn drop(&mut self) {
        unsafe { esp_idf_svc::sys::vTaskPrioritySet(core::ptr::null_mut(), self.0) };
    }
}

/// Spawn a std thread whose stack lives in PSRAM. Only for threads that never
/// touch flash (NVS, LittleFS, OTA): reads disable the cache as well as
/// writes, and a task can't run on a PSRAM stack while it's off.
pub fn spawn_psram_thread<F>(
    conf_name: &'static std::ffi::CStr,
    builder_name: &str,
    stack_size: usize,
    f: F,
) -> Result<std::thread::JoinHandle<()>, String>
where
    F: FnOnce() + Send + 'static,
{
    spawn_thread(conf_name, builder_name, stack_size, MallocCap::Spiram, f)
}

pub fn spawn_internal_thread<F>(
    conf_name: &'static std::ffi::CStr,
    builder_name: &str,
    stack_size: usize,
    f: F,
) -> Result<std::thread::JoinHandle<()>, String>
where
    F: FnOnce() + Send + 'static,
{
    spawn_thread(conf_name, builder_name, stack_size, MallocCap::Internal, f)
}

fn spawn_thread<F>(
    conf_name: &'static std::ffi::CStr,
    builder_name: &str,
    stack_size: usize,
    stack_memory: MallocCap,
    f: F,
) -> Result<std::thread::JoinHandle<()>, String>
where
    F: FnOnce() + Send + 'static,
{
    let previous_conf = ThreadSpawnConfiguration::get();
    let mut spawn_conf = previous_conf
        .as_ref()
        .map(copy_thread_spawn_configuration)
        .unwrap_or_default();
    spawn_conf.name = Some(conf_name);
    spawn_conf.stack_size = stack_size;
    spawn_conf.stack_alloc_caps = stack_memory | MallocCap::Cap8bit;
    spawn_conf
        .set()
        .map_err(|err| format!("set {builder_name} thread config: {err}"))?;

    let spawn_result = std::thread::Builder::new()
        .name(builder_name.into())
        .stack_size(stack_size)
        .spawn(f);

    let restore_result = previous_conf
        .as_ref()
        .map(ThreadSpawnConfiguration::set)
        .unwrap_or_else(|| ThreadSpawnConfiguration::default().set());
    if let Err(err) = restore_result {
        warn!("failed to restore pthread config after {builder_name} spawn: {err}");
    }

    spawn_result.map_err(|err| err.to_string())
}

pub struct Queue<T> {
    waiting: Mutex<VecDeque<T>>,
    arrived: Condvar,
}

impl<T> Queue<T> {
    pub const fn new() -> Self {
        Self {
            waiting: Mutex::new(VecDeque::new()),
            arrived: Condvar::new(),
        }
    }

    pub fn push(&self, item: T) {
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(item);
        self.arrived.notify_one();
    }

    pub fn pop(&self) -> T {
        let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = waiting.pop_front() {
                return item;
            }
            waiting = self
                .arrived
                .wait(waiting)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct ReplySlot<T> {
    state: Mutex<ReplyState<T>>,
    changed: Condvar,
}

struct ReplyState<T> {
    answer: Option<T>,
    senders: usize,
}

pub struct ReplySender<T>(Arc<ReplySlot<T>>);
pub struct ReplyReceiver<T>(Arc<ReplySlot<T>>);

/// For one answer from another thread. `std::sync::mpsc` can crash its caller
/// here (docs/bug-stack-realignment.md).
pub fn reply<T>() -> (ReplySender<T>, ReplyReceiver<T>) {
    let slot = Arc::new(ReplySlot {
        state: Mutex::new(ReplyState {
            answer: None,
            senders: 1,
        }),
        changed: Condvar::new(),
    });
    (ReplySender(slot.clone()), ReplyReceiver(slot))
}

impl<T> ReplySlot<T> {
    fn change(&self, change: impl FnOnce(&mut ReplyState<T>)) {
        change(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
        self.changed.notify_all();
    }
}

impl<T> ReplySender<T> {
    pub fn send(&self, answer: T) {
        self.0.change(|state| {
            state.answer.get_or_insert(answer);
        });
    }
}

impl<T> Clone for ReplySender<T> {
    fn clone(&self) -> Self {
        self.0.change(|state| state.senders += 1);
        Self(self.0.clone())
    }
}

impl<T> Drop for ReplySender<T> {
    fn drop(&mut self) {
        self.0.change(|state| state.senders -= 1);
    }
}

impl<T> ReplyReceiver<T> {
    /// `None` when every sender is gone without an answer.
    pub fn wait(self) -> Option<T> {
        let state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        self.0
            .changed
            .wait_while(state, |state| state.answer.is_none() && state.senders > 0)
            .unwrap_or_else(|e| e.into_inner())
            .answer
            .take()
    }
}

pub type WorkerJob = Box<dyn FnOnce() + Send>;

/// A long-lived PSRAM-stack thread that runs submitted jobs in order.
///
/// On ESP-IDF every thread that exits leaks its std `Thread` handle, about
/// 180 B of internal RAM (found with a heap trace): std's deferred thread
/// cleanup reads the handle from a TLS key that IDF's pthread exit has
/// already freed, so the handle is never dropped. Recurring work (a playback
/// per `/play`, a WebSocket poller per connection) reuses one of these
/// instead of spawning a thread each time.
pub struct Worker {
    name: &'static std::ffi::CStr,
    label: &'static str,
    stack_size: usize,
    started: Mutex<bool>,
    jobs: Queue<WorkerJob>,
}

impl Worker {
    pub const fn new(
        name: &'static std::ffi::CStr,
        label: &'static str,
        stack_size: usize,
    ) -> Self {
        Self {
            name,
            label,
            stack_size,
            started: Mutex::new(false),
            jobs: Queue::new(),
        }
    }

    /// Queue `job`, starting the thread on first use.
    pub fn run(&'static self, job: impl FnOnce() + Send + 'static) -> Result<(), String> {
        self.start()?.push(Box::new(job));
        Ok(())
    }

    /// The jobs of the thread, which runs from now on.
    pub fn start(&'static self) -> Result<&'static Queue<WorkerJob>, String> {
        let mut started = self.started.lock().unwrap_or_else(|e| e.into_inner());
        if !*started {
            spawn_psram_thread(self.name, self.label, self.stack_size, || loop {
                self.jobs.pop()();
            })?;
            *started = true;
        }
        Ok(&self.jobs)
    }
}
