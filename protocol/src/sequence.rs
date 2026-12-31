//! Packets that carry no position.
//!
//! The device writes each packet of a FIR filter behind the one before. After any other
//! command in between, it goes on at the start of the filter. Nobody has tried what becomes
//! of a firmware then.

use crate::commands::{
    CMD_ENTER_BOOTLOADER, CMD_FIR_LOAD_DATA, CMD_FIR_LOAD_START, is_firmware_packet,
};
use std::time::{Duration, Instant};

/// While a program sends such packets, everybody else waits this long for its next one.
pub const PACKETS_APART: Duration = Duration::from_secs(3);
/// A device with only a part of a firmware may not start any more.
const FIRMWARE_PACKETS_APART: Duration = Duration::from_secs(30);
/// A device with a new firmware may be busy before it restarts.
const LONGEST_FAREWELL: Duration = Duration::from_secs(30);

pub const INTERRUPTED: &str =
    "another command got between the packets of this FIR filter; begin it again";

/// Whether `payload` is such a packet.
pub fn awaits_next_packet(payload: &[u8]) -> bool {
    payload.first() == Some(&CMD_FIR_LOAD_DATA) || is_firmware_packet(payload)
}

/// Who has the next turn after `payload` from `program`, and how long everybody else waits
/// for that. Nobody, if the device is about to restart. None if anybody can go on.
pub fn next_turn(program: u32, payload: &[u8]) -> Option<(Option<u32>, Duration)> {
    match *payload.first()? {
        CMD_FIR_LOAD_DATA => Some((Some(program), PACKETS_APART)),
        CMD_ENTER_BOOTLOADER => Some((None, LONGEST_FAREWELL)),
        _ if is_firmware_packet(payload) => Some((Some(program), FIRMWARE_PACKETS_APART)),
        _ => None,
    }
}

/// Which program on a bridge is sending such packets.
#[derive(Debug, Default)]
pub struct Sequence {
    /// Who has the next turn, and until when everybody else waits for that.
    awaited: Option<(Option<u32>, Instant)>,
    /// It took longer, and somebody else had a turn.
    interrupted: Option<u32>,
}

impl Sequence {
    pub fn awaited(&self, now: Instant) -> Option<(Option<u32>, Instant)> {
        self.awaited.filter(|&(_, until)| now < until)
    }

    /// Until when `program`, or someone who isn't on a bridge, has to wait for another one.
    pub fn waits_until(&self, program: Option<u32>, now: Instant) -> Option<Instant> {
        let (next, until) = self.awaited(now)?;
        (next.is_none() || program != next).then_some(until)
    }

    /// Everybody but `next` waits until then.
    pub fn await_next(&mut self, next: Option<u32>, until: Instant) {
        self.awaited = Some((next, until));
    }

    /// `program` has gone, or goes on with something else. Nobody has to wait for it any
    /// more, itself included if it begins again on a new connection.
    pub fn end_packets_of(&mut self, program: u32) {
        self.awaited
            .take_if(|(awaited, _)| *awaited == Some(program));
    }

    /// The device is about to get something from `program`, or from nobody on a bridge.
    pub fn note_turn_of(&mut self, program: Option<u32>) {
        if let Some((awaited, _)) = self.awaited.take()
            && program != awaited
        {
            self.interrupted = awaited;
        }
    }

    /// Whether `payload` from `program` goes on with a FIR filter that was interrupted. The
    /// device would write it to a wrong place.
    pub fn is_misplaced(&mut self, program: u32, payload: &[u8]) -> bool {
        let begins = payload.first() == Some(&CMD_FIR_LOAD_START);
        self.interrupted.take_if(|it| *it == program && begins);
        self.interrupted == Some(program) && payload.first() == Some(&CMD_FIR_LOAD_DATA)
    }
}
