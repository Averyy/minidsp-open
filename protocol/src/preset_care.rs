//! When to look whether the presets of a device are in order, and when to put them in
//! order. The same in both builds.

use crate::programs::{BrokenWrites, UnfinishedWork};
use crate::whole_presets::{self, Controller};
use std::time::{Duration, Instant};

const FIRST_PAUSE: Duration = Duration::from_secs(20);
const LONGEST_PAUSE: Duration = Duration::from_secs(10 * 60);
/// While someone else is at work on the presets.
const LOOK_INTERVAL: Duration = Duration::from_secs(10);
/// Another controller needs no longer than this between two steps that can be seen in
/// the tokens.
const LONGEST_STEP: Duration = Duration::from_secs(60);

/// What came of the last looks at a device. A new connection starts over, because the
/// device may have been switched off in between.
#[derive(Debug, Default)]
pub struct PresetCare {
    connection: Option<u64>,
    /// Nothing was left to be done at the last look.
    is_in_order: bool,
    /// The same was found broken at every look since.
    broken_since: Option<(BrokenWrites, Instant)>,
    looked_at: Option<Instant>,
    /// The active preset at the last look. Another one may have stopped the signal processor.
    selected: Option<u8>,
    failures: u32,
    failed: Option<Failed>,
}

/// The last try to repair it.
#[derive(Debug)]
struct Failed {
    at: Instant,
    /// For how long nobody tries again.
    pause: Duration,
    selected: Option<u8>,
}

impl PresetCare {
    /// Whether to look, by what is known without asking the device. If it `is_shared`,
    /// another controller can reach it as well.
    pub fn is_due(
        &self,
        connection: u64,
        work: &UnfinishedWork,
        is_shared: bool,
        now: Instant,
    ) -> bool {
        let is_in_use = work.is_sending(now) || work.is_updating(now);
        if is_in_use || self.is_waiting(connection, work, now) {
            return false;
        }
        if self.is_new(connection) {
            return true;
        }
        let is_checked = self.is_in_order && work.selected() == self.selected;
        let is_wrong = !is_checked || !BrokenWrites::new(work, now).is_in_order();
        let can_wait = !is_wrong || is_left_to_others(work, is_shared, now);
        let has_just_looked = self
            .looked_at
            .is_some_and(|at| now.saturating_duration_since(at) < LOOK_INTERVAL);
        let may_be_whole_by_now = is_shared && work.has_own_mute() && work.may_play_mixture();
        let may_have_changed = may_be_whole_by_now || work.may_have_stopped(false);
        (is_wrong || may_have_changed) && !(can_wait && has_just_looked)
    }

    /// Whether nobody has looked at the device on this connection.
    pub fn is_new(&self, connection: u64) -> bool {
        self.connection != Some(connection)
    }

    /// On a new connection, or with another preset, everything can be different. So there no
    /// pause is a long one.
    fn is_waiting(&self, connection: u64, work: &UnfinishedWork, now: Instant) -> bool {
        let Some(failed) = &self.failed else {
            return false;
        };
        let is_same = !self.is_new(connection) && work.selected() == failed.selected;
        let pause = if is_same { failed.pause } else { FIRST_PAUSE };
        now.saturating_duration_since(failed.at) < pause
    }

    /// Look at the device, which nobody else may change meanwhile. Returns what is to be
    /// repaired now.
    pub async fn look<C: Controller>(
        &mut self,
        device: &C,
        is_shared: bool,
    ) -> Result<Option<BrokenWrites>, C::Error> {
        let connection = device.connection();
        if self.is_new(connection) {
            *self = Self {
                connection: Some(connection),
                ..Self::default()
            };
        }
        self.looked_at = Some(device.now());
        let selected = device.unfinished().selected();
        let broken = whole_presets::find(device).await?;
        self.selected = selected;
        let now = device.now();
        if broken.is_in_order() {
            *self = Self {
                connection: self.connection,
                looked_at: self.looked_at,
                selected,
                is_in_order: true,
                ..Self::default()
            };
            return Ok(None);
        }
        self.is_in_order = false;
        let lasted = self.has_been_broken(&broken, now);
        let work = device.unfinished();
        let is_early = work.has_program(now) || lasted < LONGEST_STEP;
        let can_wait = is_early && !broken.is_silent && is_left_to_others(&work, is_shared, now);
        Ok((!can_wait).then_some(broken))
    }

    fn has_been_broken(&mut self, broken: &BrokenWrites, now: Instant) -> Duration {
        let before = self.broken_since.take();
        let since = before.filter(|(before, _)| before == broken);
        let (_, since) = self
            .broken_since
            .insert(since.unwrap_or_else(|| (broken.clone(), now)));
        now.saturating_duration_since(*since)
    }

    /// Whether the device has to be muted before the next try to repair it.
    pub fn has_to_mute(&self, connection: u64, work: &UnfinishedWork, now: Instant) -> bool {
        let is_waiting = self.is_waiting(connection, work, now);
        is_waiting && !work.is_updating(now) && work.has_to_be_muted(now)
    }

    /// Returns the pause until the next try.
    pub fn note_failure(&mut self, work: &UnfinishedWork, now: Instant) -> Duration {
        let pause = FIRST_PAUSE.saturating_mul(1 << self.failures.min(8));
        let pause = pause.min(LONGEST_PAUSE);
        self.failures += 1;
        self.failed = Some(Failed {
            at: now,
            pause,
            selected: work.selected(),
        });
        pause
    }
}

/// Whether somebody else can still be expected to finish what is broken: a program
/// connected here, or another controller.
fn is_left_to_others(work: &UnfinishedWork, is_shared: bool, now: Instant) -> bool {
    work.has_program(now) || is_shared && !work.is_left_behind(now)
}
