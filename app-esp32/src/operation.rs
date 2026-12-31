//! The MiniDSP does one operation at a time. This lock hands it from one thread
//! to the next.
//!
//! Waiting must not use the processor. The main task holds the lock while it
//! saves presets and has the lowest priority, so a waiting thread that loops
//! would keep it from finishing. `std::thread::sleep` for less than a scheduler
//! tick (10 ms) is such a loop on ESP-IDF.

use minidsp_protocol::sequence::Sequence;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Use {
    taken: bool,
    packets: Sequence,
}

#[derive(Default)]
pub struct OperationLock {
    used: Mutex<Use>,
    freed: Condvar,
}

/// Holds the MiniDSP until it is dropped.
pub struct Operation<'a>(&'a OperationLock);

impl OperationLock {
    pub fn try_begin(&self) -> Option<Operation<'_>> {
        self.take(self.used(), None)
    }

    /// Doesn't wait for a program whose next command is awaited: the caller may
    /// be the thread that has to pass that command on.
    pub fn begin_within(&self, limit: Duration) -> Option<Operation<'_>> {
        self.begin(None, limit)
    }

    /// Also waits for such a program, so not for that thread.
    pub fn begin_after_programs(&self, limit: Duration) -> Option<Operation<'_>> {
        const RETRY: Duration = Duration::from_millis(50);
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let operation = self.begin_within(left);
            if operation.is_some() || Instant::now() >= deadline {
                return operation;
            }
            std::thread::sleep(RETRY);
        }
    }

    /// The same as `begin_within`, for a program on the bridge.
    pub fn begin_for(&self, program: u32, limit: Duration) -> Option<Operation<'_>> {
        self.begin(Some(program), limit)
    }

    /// Nobody waits for this program's next command any more.
    pub fn note_gone(&self, program: u32) {
        self.used().packets.end_packets_of(program);
    }

    fn begin(&self, program: Option<u32>, limit: Duration) -> Option<Operation<'_>> {
        let (used, _) = self
            .freed
            .wait_timeout_while(self.used(), limit, |used| used.taken)
            .unwrap_or_else(PoisonError::into_inner);
        self.take(used, program)
    }

    fn take(&self, mut used: MutexGuard<Use>, program: Option<u32>) -> Option<Operation<'_>> {
        let has_to_wait = used.packets.waits_until(program, Instant::now());
        if used.taken || has_to_wait.is_some() {
            return None;
        }
        used.taken = true;
        used.packets.note_turn_of(program);
        Some(Operation(self))
    }

    fn used(&self) -> MutexGuard<'_, Use> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Operation<'_> {
    /// Whether the MiniDSP would write this packet from `program` to a wrong place.
    pub fn is_misplaced(&self, program: u32, payload: &[u8]) -> bool {
        self.0.used().packets.is_misplaced(program, payload)
    }

    /// Ends this operation. Within `limit` only the program `next` gets another
    /// one, or nobody.
    pub fn end_awaiting(self, next: Option<u32>, limit: Duration) {
        let until = Instant::now() + limit;
        self.0.used().packets.await_next(next, until);
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        self.0.used().taken = false;
        self.0.freed.notify_one();
    }
}
