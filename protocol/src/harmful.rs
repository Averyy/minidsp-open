//! Writes that stop the signal processor or break an output until the MiniDSP
//! restarts, as measured on a 2x4 HD (`docs/ref-device-state-recovery.md`).

use crate::biquad;
use crate::device::DeviceProfile;
use crate::device::dsp::Compressor;
use crate::dialect::ValueFormat;
use crate::shadow::{RawChange, raw_changes};
use alloc::borrow::Cow;

/// The vendor's shortest FIR filter. The processor stops at fewer than five taps.
pub const MIN_FIR_TAPS: usize = 6;
pub(crate) const FEWEST_TAPS: u32 = 5;

const PASSTHROUGH_FIR: [f32; MIN_FIR_TAPS] = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0];

/// What to load for a FIR filter: zeros extend one that is too short, which
/// doesn't change it. No coefficients at all make it pass the signal unchanged.
pub fn loadable_fir(coeffs: &[f32]) -> Cow<'_, [f32]> {
    match coeffs.len() {
        0 => Cow::Borrowed(&PASSTHROUGH_FIR),
        MIN_FIR_TAPS.. => Cow::Borrowed(coeffs),
        _ => {
            let mut taps = coeffs.to_vec();
            taps.resize(MIN_FIR_TAPS, 0.0);
            Cow::Owned(taps)
        }
    }
}

/// Why the float `value` must not be written to `addr`.
pub fn refused_value(profile: &DeviceProfile, addr: u16, value: f32) -> Option<&'static str> {
    let table = profile.dsp_table?;
    let compressor = table.compressor_at(addr);
    if compressor.is_none() && !table.is_gain(addr) {
        return None;
    }
    if !value.is_finite() {
        return Some("not a finite number");
    }
    let Compressor {
        ratio,
        attack,
        release,
        ..
    } = compressor?;
    if addr == ratio && value < 1.0 {
        Some("a compressor's ratio must be at least 1")
    } else if (addr == attack || addr == release) && value < 0.0 {
        Some("a compressor's times can't be negative")
    } else {
        None
    }
}

/// Why a raw command from a network client must not reach the device.
pub fn refused_command(profile: &DeviceProfile, payload: &[u8]) -> Option<&'static str> {
    let table = profile.dsp_table?;
    let float = profile.dialect.value_format == ValueFormat::Float32;
    let mut changes = raw_changes(profile, payload).into_iter();
    changes.find_map(|change| match change {
        RawChange::Filter { coeffs, .. } => biquad::refusal(&coeffs),
        RawChange::Coefficient { index, value, .. } => biquad::refused_coefficient(index, value),
        RawChange::Word { addr, raw, .. } if float => {
            if raw < FEWEST_TAPS && table.firs().any(|fir| fir.taps_count == addr) {
                return Some("a FIR filter needs at least 5 taps");
            }
            refused_value(profile, addr, f32::from_bits(raw))
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{
        CMD_WRITE_BIQUAD, CMD_WRITE_DSP, write_biquad, write_dsp, write_dsp_int,
        write_dsp_linked_u32,
    };
    use crate::device::probe::identify;
    use crate::dialect::AddrLen;

    #[test]
    fn a_short_fir_filter_is_extended_without_changing_it() {
        assert_eq!(
            *loadable_fir(&[0.5, -0.25]),
            [0.5, -0.25, 0.0, 0.0, 0.0, 0.0]
        );
        assert_eq!(*loadable_fir(&[]), [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(loadable_fir(&[0.1; 7]).len(), 7);
    }

    #[test]
    fn raw_writes_that_break_the_device_are_refused() {
        let hd = identify(10, 100);
        let table = hd.dsp_table.unwrap();
        let output = table.outputs[2];
        let fir = output.fir.unwrap();
        let compressor = output.compressor.unwrap();
        let crossover = output.crossover[1].addr + 15;
        let good: [f32; 5] = [1.0003468, -1.9990215, 0.9986773, 1.9990215, -0.9990241];
        let bad = [good[0], good[1], good[2], -good[3], -good[4]];
        let filter = |addr, coeffs| write_biquad(addr, coeffs, &hd.dialect);
        let value = |addr, value| write_dsp(addr, value, false, &hd.dialect);
        let linked = |addr, value: f32| write_dsp_linked_u32(9999, value.to_bits(), &[5, addr]);
        let words = |control: &[u8], addresses: &[u16], values: &[f32]| {
            let mut write = control.to_vec();
            write.extend(addresses.iter().flat_map(|addr| addr.to_be_bytes()));
            write.extend(values.iter().flat_map(|value| value.to_le_bytes()));
            write
        };
        let linked_filters = |control| {
            let addresses = [output.peq[1].addr, output.peq[3].addr];
            words(&[CMD_WRITE_BIQUAD, control], &addresses, &bad)
        };
        let several = |addr, values: &[f32]| words(&[CMD_WRITE_DSP, 0x80], &[addr], values);

        for refused in [
            filter(output.peq[0].addr, &bad),
            filter(crossover, &bad),
            linked_filters(0x80),
            linked_filters(0x81),
            several(
                output.peq[0].addr - 1,
                &[1.0, bad[0], bad[1], bad[2], bad[3], bad[4]],
            ),
            several(output.peq[0].addr + 3, &[1.9, -1.0]),
            several(compressor.gain, &[0.0, 0.5]),
            write_dsp_int(fir.taps_count, 4),
            write_dsp_int(fir.taps_count, 0),
            value(compressor.ratio, 0.5),
            value(compressor.attack, -5.0),
            value(compressor.release, -5.0),
            linked(compressor.ratio, 0.0),
            value(output.gain, f32::NAN),
        ] {
            assert!(refused_command(&hd, &refused).is_some(), "{refused:02x?}");
        }
        for accepted in [
            filter(output.peq[0].addr, &good),
            filter(crossover, &biquad::BYPASS),
            write_dsp_int(fir.taps_count, 5),
            write_dsp_int(fir.bypass, 2),
            write_dsp_int(output.delay.unwrap(), 0),
            value(compressor.ratio, 1.0),
            value(compressor.release, 0.0),
            value(compressor.threshold, -30.0),
            value(output.gain, -127.0),
            write_dsp_linked_u32(output.mute, 1, &[]),
            several(output.peq[0].addr + 3, &[1.9, -0.95]),
            several(compressor.gain, &[0.0, 1.5]),
            crate::commands::read_floats(compressor.ratio, 1, &hd.dialect),
            vec![CMD_WRITE_DSP],
            vec![],
        ] {
            assert_eq!(refused_command(&hd, &accepted), None, "{accepted:02x?}");
        }
    }

    #[test]
    fn a_legacy_device_is_protected_from_unstable_filters_too() {
        let old = identify(2, 22);
        let band = old.dsp_table.unwrap().outputs[0].peq[0].addr;
        let raw = |a1, a2| write_biquad(band, &[1.0, 0.0, 0.0, a1, a2], &old.dialect);
        assert_eq!(old.dialect.addr_len, AddrLen::Two);
        assert!(refused_command(&old, &raw(-1.9, 0.95)).is_some());
        assert_eq!(refused_command(&old, &raw(1.9, -0.95)), None);
    }
}
