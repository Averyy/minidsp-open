//! Pure shadow defaults and raw-write decoding shared by both device clients.
//!
//! These parsers mirror successful raw writes; they are not general command
//! validators. Their accepted payload shapes intentionally match both clients.

use crate::commands;
use crate::device::DeviceProfile;
use crate::dialect::{self, AddrLen, Dialect, ValueFormat};
use std::collections::HashMap;

/// Coefficients and bypass state for a PEQ or crossover biquad.
#[derive(Debug, Clone, Copy)]
pub struct PeqShadow {
    pub coeffs: [f32; 5],
    pub bypass: bool,
}

/// Seed all profile PEQ and crossover biquads with identity coefficients.
pub fn build_peq_shadow(profile: &DeviceProfile) -> HashMap<u16, PeqShadow> {
    let mut shadow = HashMap::new();
    if let Some(table) = profile.dsp_table {
        for input in table.inputs {
            for band in input.peq {
                shadow.insert(
                    band.addr,
                    PeqShadow {
                        coeffs: crate::biquad::BYPASS,
                        bypass: false,
                    },
                );
            }
        }
        for output in table.outputs {
            for band in output.peq {
                shadow.insert(
                    band.addr,
                    PeqShadow {
                        coeffs: crate::biquad::BYPASS,
                        bypass: false,
                    },
                );
            }
            if let Some(crossover) = output.crossover {
                for base in [crossover.lpf_addr, crossover.hpf_addr] {
                    for i in 0..4u16 {
                        shadow.insert(
                            base + i * 5,
                            PeqShadow {
                                coeffs: crate::biquad::BYPASS,
                                bypass: false,
                            },
                        );
                    }
                }
            }
        }
    }
    shadow
}

/// Return a zero fallback for placeholder or invalid scalar readback.
/// `None` leaves the caller to use its existing readback/shadow policy.
pub fn sanitize_shadow_preferred_scalar(raw: u32) -> Option<f32> {
    if raw <= 2 {
        return Some(0.0);
    }

    let value = f32::from_bits(raw);
    if !value.is_finite() || value.abs() > 10_000.0 {
        return Some(0.0);
    }

    None
}

/// Decode the address and control/flag bit of a raw filter or DSP write.
/// Legacy frames carry a 2-byte address whose top bit is the flag; modern
/// frames carry a control byte and then the 2 address bytes.
fn raw_addr(payload: &[u8], dialect: &Dialect) -> Option<(u16, bool)> {
    match dialect.addr_len {
        AddrLen::Two => dialect::decode_addr(payload.get(1..3)?, dialect),
        AddrLen::Three => {
            let addr = u16::from_be_bytes([*payload.get(2)?, *payload.get(3)?]);
            Some((addr, payload[1] & 0x80 != 0))
        }
    }
}

/// Decode the primary coefficients of an unlinked raw biquad write.
pub fn parse_raw_write_biquad(payload: &[u8], dialect: &Dialect) -> Option<(u16, [f32; 5])> {
    let (addr_ok, offset) = match dialect.addr_len {
        AddrLen::Two => (payload.get(1)? & 0x80 != 0, 5),
        AddrLen::Three => (*payload.get(1)? == 0x80, 6),
    };
    if payload[0] != commands::CMD_WRITE_BIQUAD || !addr_ok {
        return None;
    }
    let (words, _) = payload.get(offset..offset + 20)?.as_chunks::<4>();
    let coeffs = std::array::from_fn(|i| dialect::decode_value(&words[i], dialect));
    Some((raw_addr(payload, dialect)?.0, coeffs))
}

/// Decode the primary address and bypass flag of a raw filter write:
/// `19 hi lo` (legacy) or `19 ctrl hi lo`, optionally zero padded (modern).
pub fn parse_raw_bypass_filter(payload: &[u8], dialect: &Dialect) -> Option<(u16, bool)> {
    if payload.first().copied()? != commands::CMD_BYPASS_FILTER {
        return None;
    }
    raw_addr(payload, dialect)
}

/// The word address a raw `WriteDSP` payload changes, whatever its value
/// format or control byte.
pub fn parse_raw_dsp_write_addr(payload: &[u8], dialect: &Dialect) -> Option<u16> {
    let min_len = match dialect.addr_len {
        AddrLen::Two => 7,
        AddrLen::Three => 8,
    };
    if payload.len() < min_len || payload[0] != commands::CMD_WRITE_DSP {
        return None;
    }
    let (addr, flag) = raw_addr(payload, dialect)?;
    (flag || dialect.addr_len == AddrLen::Three).then_some(addr)
}

/// Decode a persisted SHARC selector write with a padded 16-bit value.
pub fn parse_raw_selector_write(payload: &[u8], dialect: &Dialect) -> Option<(u16, u16)> {
    if dialect.value_format != ValueFormat::Float32 {
        return None;
    }
    if payload.first().copied()? != commands::CMD_WRITE_DSP || payload.len() < 8 {
        return None;
    }
    if payload[1] != 0x80 || payload[6] != 0 || payload[7] != 0 {
        return None;
    }
    let addr = u16::from_be_bytes([payload[2], payload[3]]);
    let value = u16::from_le_bytes([payload[4], payload[5]]);
    Some((addr, value))
}

/// Decode the primary address and low 16 value bits of a SHARC linked write.
pub fn parse_raw_linked_selector_write(payload: &[u8], dialect: &Dialect) -> Option<(u16, u16)> {
    if dialect.value_format != ValueFormat::Float32 {
        return None;
    }
    if payload.first().copied()? != commands::CMD_WRITE_BIQUAD || payload.len() < 10 {
        return None;
    }
    let ctrl = payload[1];
    if ctrl < 0x80 {
        return None;
    }
    let linked_count = (ctrl - 0x80) as usize;
    let linked_bytes = if linked_count == 0 {
        2
    } else {
        linked_count * 2
    };
    let value_offset = 4 + linked_bytes;
    let value_bytes: [u8; 4] = payload
        .get(value_offset..value_offset + 4)?
        .try_into()
        .ok()?;
    let addr = u16::from_be_bytes([payload[2], payload[3]]);
    Some((addr, u32::from_le_bytes(value_bytes) as u16))
}

/// Whether a DSP word belongs to the five-word coefficient block (without wrapping).
pub fn coefficient_span_contains(base: u16, word_addr: u16) -> bool {
    let base = u32::from(base);
    let word = u32::from(word_addr);
    word >= base && word < base + 5
}
