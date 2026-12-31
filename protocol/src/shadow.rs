//! What raw writes change in the active preset, and what is remembered of it.
//! Shared by both device clients.

use crate::biquad;
use crate::commands::{CMD_BYPASS_FILTER, CMD_WRITE_BIQUAD, CMD_WRITE_DSP};
use crate::device::DeviceProfile;
use crate::device::dsp::{BIQUAD_WORDS, DspTable};
use crate::dialect::{self, AddrLen, Dialect};
use std::collections::HashMap;

/// Coefficients and bypass state for a PEQ or crossover biquad.
#[derive(Debug, Clone, Copy)]
pub struct PeqShadow {
    pub coeffs: [f32; 5],
    pub bypass: bool,
}

/// Seed all profile PEQ and crossover biquads with identity coefficients.
pub fn build_peq_shadow(profile: &DeviceProfile) -> HashMap<u16, PeqShadow> {
    let identity = PeqShadow {
        coeffs: biquad::BYPASS,
        bypass: false,
    };
    let biquads = profile
        .dsp_table
        .into_iter()
        .flat_map(|table| table.biquads());
    biquads.map(|addr| (addr, identity)).collect()
}

/// Bring back the saved values of settings that were only changed for now.
/// `temporary` has the saved value of each, if it was known.
pub fn restore_saved(
    temporary: &HashMap<u16, Option<u32>>,
    table: Option<&DspTable>,
    scalars: &mut HashMap<u16, u32>,
    selectors: &mut HashMap<u16, u16>,
) {
    for (&addr, &saved) in temporary {
        scalars.remove(&addr);
        selectors.remove(&addr);
        let Some(raw) = saved else {
            continue;
        };
        if table.is_some_and(|table| table.is_scalar(addr)) {
            scalars.insert(addr, raw);
        } else {
            selectors.insert(addr, raw as u16);
        }
    }
}

/// One change a raw write makes to the active preset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RawChange {
    Filter {
        addr: u16,
        coeffs: [f32; 5],
    },
    FilterBypass {
        addr: u16,
        bypass: bool,
    },
    /// One coefficient of the filter at `addr`.
    Coefficient {
        addr: u16,
        index: u16,
        value: f32,
    },
    /// Any other word, as a little-endian number. Without `saved`, the device
    /// drops it when it loads its preset again.
    Word {
        addr: u16,
        raw: u32,
        saved: bool,
    },
    /// Something in the preset, but it can't be told what.
    Unknown,
}

struct RawWrite<'a> {
    addresses: Vec<u16>,
    switched_on: bool,
    saved: bool,
    words: &'a [[u8; 4]],
}

fn decode<'a>(payload: &'a [u8], dialect: &Dialect) -> Option<RawWrite<'a>> {
    let (&opcode, rest) = payload.split_first()?;
    let (control, first, rest) = match dialect.addr_len {
        AddrLen::Two => {
            let (addr, flag) = dialect::decode_addr(rest, dialect)?;
            (if flag { 0x80 } else { 0 }, addr, &rest[2..])
        }
        AddrLen::Three => {
            let (&[control, hi, lo], rest) = rest.split_first_chunk()?;
            (control, u16::from_be_bytes([hi, lo]), rest)
        }
    };
    let links = match (opcode, control) {
        (CMD_WRITE_DSP, 0x80 | 0xA0) => 0,
        (CMD_WRITE_BIQUAD, 0x80..) => usize::from(control - 0x80).max(1),
        (CMD_BYPASS_FILTER, _) => rest.len() / 2,
        _ => return None,
    };
    let (links, words) = rest.split_at_checked(2 * links)?;
    let links = links.as_chunks().0.iter().map(|&at| u16::from_be_bytes(at));
    let counted = opcode == CMD_WRITE_BIQUAD && control > 0x80;
    let links = links.filter(|&link| counted || link != 0);
    Some(RawWrite {
        addresses: std::iter::once(first).chain(links).collect(),
        switched_on: control & 0x80 != 0,
        saved: control != 0xA0 || opcode != CMD_WRITE_DSP,
        words: words.as_chunks().0,
    })
}

/// What a raw write changes in the active preset; nothing for another command.
///
/// One write can name several addresses, and its words go to consecutive
/// addresses from each of them. MiniDSP's own app uses that for linked
/// channels. A single second address of 0 is an unused one.
pub fn raw_changes(profile: &DeviceProfile, payload: &[u8]) -> Vec<RawChange> {
    let opcode = payload.first().copied();
    if !matches!(
        opcode,
        Some(CMD_WRITE_DSP | CMD_WRITE_BIQUAD | CMD_BYPASS_FILTER)
    ) {
        return Vec::new();
    }
    let Some(write) = decode(payload, &profile.dialect) else {
        return vec![RawChange::Unknown];
    };
    let addresses = write.addresses.iter().copied();
    if opcode == Some(CMD_BYPASS_FILTER) {
        let bypass = write.switched_on;
        return addresses
            .map(|addr| RawChange::FilterBypass { addr, bypass })
            .collect();
    }
    if write.words.is_empty() {
        return vec![RawChange::Unknown];
    }
    addresses
        .flat_map(|first| word_changes(profile, first, write.words, write.saved))
        .collect()
}

fn word_changes(
    profile: &DeviceProfile,
    first: u16,
    words: &[[u8; 4]],
    saved: bool,
) -> Vec<RawChange> {
    let number = |word: &[u8; 4]| dialect::decode_value(word, &profile.dialect);
    let mut changes = Vec::new();
    let mut at = 0;
    while let Some(word) = words.get(at) {
        let Some(addr) = first.checked_add(at as u16) else {
            changes.push(RawChange::Unknown);
            break;
        };
        let table = profile.dsp_table;
        let filter = table.and_then(|table| {
            let mut filters = table.biquads();
            filters.find(|&filter| (filter..filter + BIQUAD_WORDS).contains(&addr))
        });
        let whole = words[at..].first_chunk::<{ BIQUAD_WORDS as usize }>();
        let mut count = 1;
        changes.push(match (filter, whole) {
            (Some(filter), Some(coeffs)) if filter == addr => {
                count = coeffs.len();
                let coeffs = coeffs.each_ref().map(number);
                RawChange::Filter { addr, coeffs }
            }
            (Some(filter), _) => RawChange::Coefficient {
                addr: filter,
                index: addr - filter,
                value: number(word),
            },
            (None, _) if table.is_some_and(|table| table.is_fir_coefficient(addr)) => {
                RawChange::Unknown
            }
            (None, _) => RawChange::Word {
                addr,
                raw: u32::from_le_bytes(*word),
                saved,
            },
        });
        at += count;
    }
    changes
}
