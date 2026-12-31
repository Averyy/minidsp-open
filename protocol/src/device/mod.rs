//! Device definitions — address tables, capabilities, and identification.
//!
//! Two-stage identification:
//! 1. `hw_id` (from ReadHardwareId) → device family (2x4 HD, Flex, SHD, etc.)
//! 2. `dsp_version` (from EEPROM 0xFFA1) → DSP structure (address table)
//!
//! Together they identify the exact device profile.

pub mod dsp;
pub mod generated_official;
pub mod probe;

pub const STARTUP_TIME: Duration = Duration::from_secs(10);

use crate::commands::{
    self, CMD_BYPASS_FILTER, PRESET_CHANGE_NORMAL, PRESET_CHANGE_RELOAD_SAME_SLOT,
};
use crate::dialect::{Dialect, ValueFormat};
use crate::packet::MAX_PAYLOAD;
use crate::source::SourceMap;
use std::time::Duration;

pub use dsp::DelayRange;

/// Capability tier — determines what operations are available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CapabilityTier {
    /// Volume, mute, source, preset only. No address table.
    Universal,
    /// DSP version known, partial address table. Some PEQ may work.
    DspKnown,
    /// Full address table with all parameters mapped.
    Full,
}

/// Complete device profile — everything needed to control a device.
#[derive(Debug, Clone)]
pub struct DeviceProfile {
    /// Human-readable product name.
    pub name: &'static str,
    /// Hardware ID (from ReadHardwareId).
    pub hw_id: u8,
    /// DSP version (from EEPROM 0xFFA1).
    pub dsp_version: u8,
    /// Wire dialect (address length, value encoding).
    pub dialect: Dialect,
    /// Source map (index → Source variant).
    pub sources: &'static SourceMap,
    /// Number of input channels.
    pub inputs: u8,
    /// Number of output channels.
    pub outputs: u8,
    /// Number of presets (typically 4).
    pub presets: u8,
    /// DSP address table.
    pub dsp_table: Option<&'static dsp::DspTable>,
    /// Capability tier.
    pub tier: CapabilityTier,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Has Dirac Live support.
    pub has_dirac: bool,
    /// Has FIR filter support.
    pub has_fir: bool,
    /// Has display (brightness/idle controls).
    pub has_display: bool,
    /// Has DRE (Dynamic Range Enhancement) option.
    pub has_dre: bool,
    /// Per-source volume offsets supported.
    pub has_volume_offsets: bool,
    /// Device exposes USB audio playback in addition to HID control.
    pub has_usb_audio: bool,
    /// Known not to report its filters, routes, FIR lengths and compressor
    /// values but the threshold, so it isn't asked. Other models haven't been
    /// checked; see [`crate::reading`].
    pub hides_settings: bool,
}

impl DeviceProfile {
    /// Effective delay range for this profile. Returns the `DspTable` delay
    /// range when available, otherwise the conservative
    /// [`DelayRange::fallback`].
    pub fn delay_range(&self) -> DelayRange {
        self.dsp_table
            .map(|t| t.delay_range)
            .unwrap_or_else(DelayRange::fallback)
    }

    /// The older models have no modification tokens.
    pub fn has_tokens(&self) -> bool {
        self.dialect.value_format == ValueFormat::Float32
    }

    /// Whether Device Console, MiniDSP's current app, supports the model.
    fn is_in_device_console(&self) -> bool {
        matches!(self.hw_id, 10 | 14 | 17 | 18 | 21 | 27 | 30 | 31 | 32)
    }

    /// How to load a preset, also the active one. The mode Device Console uses is
    /// only known for the models it supports; the others get the one of minidsp-rs
    /// and MiniDSP's phone app.
    pub fn preset_change_mode(&self) -> u8 {
        if self.is_in_device_console() {
            PRESET_CHANGE_NORMAL
        } else {
            PRESET_CHANGE_RELOAD_SAME_SLOT
        }
    }

    /// Whether the DSP version it names is certainly 0 while its signal processor stands
    /// still, and only then. Seen on a 2x4 HD.
    pub fn tells_when_it_runs(&self) -> bool {
        self.hw_id == 10
    }

    /// The commands that switch several filters to bypass or back. Models that
    /// Device Console supports switch all the filters one command names at once.
    pub fn bypass_filters(&self, filters: &[u16], bypass: bool) -> Vec<Vec<u8>> {
        const MOST_FILTERS: usize = (MAX_PAYLOAD - 2) / 2;
        let at_once = if self.is_in_device_console() {
            MOST_FILTERS
        } else {
            1
        };
        let command = |filters: &[u16]| match *filters {
            [filter] => commands::bypass_filter(filter, bypass, &self.dialect),
            _ => {
                let mut command = vec![CMD_BYPASS_FILTER, if bypass { 0x80 } else { 0x00 }];
                command.extend(filters.iter().flat_map(|filter| filter.to_be_bytes()));
                command
            }
        };
        filters.chunks(at_once).map(command).collect()
    }

    /// `None` for a model without address tables, whose rate is a guess.
    pub fn dsp_info(&self) -> Option<crate::status::DspInfo> {
        let table = self.dsp_table?;
        Some(crate::status::DspInfo {
            sample_rate: self.sample_rate,
            max_output_delay_ms: table
                .outputs
                .iter()
                .any(|output| output.delay.is_some())
                .then_some(table.delay_range.max_ms),
        })
    }

    /// Clamp `delay_ms` into the family's supported delay range. NaN and
    /// infinity are forced to the minimum.
    pub fn clamp_delay_ms(&self, delay_ms: f32) -> f32 {
        self.delay_range().clamp(delay_ms)
    }

    /// `delay` in samples, or why this device can't do it.
    pub fn delay_samples(&self, delay: Duration) -> Result<u32, String> {
        let samples = (delay.as_secs_f64() * f64::from(self.sample_rate)).round();
        if samples > f64::from(self.delay_ms_to_samples(f32::INFINITY)) {
            return Err(format!(
                "longer than the {} ms this device can delay",
                self.delay_range().max_ms
            ));
        }
        Ok(samples as u32)
    }

    /// Convert a delay in milliseconds to a sample count, clamped by this
    /// family's range first. Rounds to the nearest integer. The returned
    /// value is always `<= delay_range.max_ms * sample_rate / 1000`, so any
    /// downstream samples-as-u32 conversion cannot overflow the DSP.
    pub fn delay_ms_to_samples(&self, delay_ms: f32) -> u32 {
        let clamped = self.clamp_delay_ms(delay_ms);
        let samples = clamped * self.sample_rate as f32 / 1000.0;
        samples.round().max(0.0) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use probe::identify;

    #[test]
    fn delay_ms_to_samples_clamps_per_family() {
        // 2x4 HD (DSP100) runs at 96 kHz with 0..80 ms range.
        let p = identify(10, 100);
        assert_eq!(p.delay_ms_to_samples(-5.0), 0);
        assert_eq!(p.delay_ms_to_samples(0.0), 0);
        // 40 ms * 96 kHz = 3840 samples.
        assert_eq!(p.delay_ms_to_samples(40.0), 3840);
        // 80 ms * 96 kHz = 7680 samples.
        assert_eq!(p.delay_ms_to_samples(80.0), 7680);
        // Out-of-range (200 ms) clamps to 80 ms.
        assert_eq!(p.delay_ms_to_samples(200.0), 7680);
        // NaN clamps to the minimum (0 samples).
        assert_eq!(p.delay_ms_to_samples(f32::NAN), 0);
        // +Infinity clamps to max.
        assert_eq!(p.delay_ms_to_samples(f32::INFINITY), 7680);
    }

    #[test]
    fn one_command_switches_several_filters_only_on_models_that_know_it() {
        let filters: Vec<u16> = (0..30).map(|band| 8280 + 5 * band).collect();
        let named = |command: Vec<u8>| (command.len() - 2) / 2;
        let hd = identify(10, 100).bypass_filters(&filters, true);
        assert_eq!(hd[1], [CMD_BYPASS_FILTER, 0x80, 0x20, 0xe9, 0, 0]);
        assert_eq!(hd.into_iter().map(named).collect::<Vec<_>>(), [29, 2]);
        let old = identify(1, 51);
        let single = |&band: &u16| commands::bypass_filter(band, true, &old.dialect);
        let singles: Vec<_> = filters.iter().map(single).collect();
        assert_eq!(old.bypass_filters(&filters, true), singles);
    }

    #[test]
    fn a_delay_the_device_cannot_do_is_refused_and_not_shortened() {
        let ms = Duration::from_millis;
        let hd = identify(10, 100);
        assert_eq!(hd.delay_samples(ms(80)), Ok(7680));
        assert!(hd.delay_samples(ms(81)).is_err());
        let slow_hd = identify(10, 99);
        assert_eq!(slow_hd.delay_samples(ms(160)), Ok(7680));
        assert!(slow_hd.delay_samples(ms(161)).is_err());
        let dirac = identify(10, 101);
        assert_eq!(dirac.delay_samples(ms(30)), Ok(1440));
        assert!(dirac.delay_samples(ms(40)).is_err());
    }

    #[test]
    fn dsp_info_tells_the_96_and_48_khz_2x4_hd_apart() {
        let hd = identify(10, 100).dsp_info().unwrap();
        assert_eq!(
            (hd.sample_rate, hd.max_output_delay_ms),
            (96_000, Some(80.0))
        );
        let ddrc = identify(10, 101).dsp_info().unwrap();
        assert_eq!(
            (ddrc.sample_rate, ddrc.max_output_delay_ms),
            (48_000, Some(30.0))
        );
        assert_eq!(identify(250, 250).dsp_info(), None);
    }

    #[test]
    fn delay_ms_to_samples_respects_tighter_dirac_family_range() {
        // DDRC-24 (DSP101) runs at 48 kHz with 0..30 ms range.
        let p = identify(10, 101);
        // 100 ms clamps to 30 ms → 30 * 48 = 1440 samples.
        assert_eq!(p.delay_ms_to_samples(100.0), 1440);
        assert_eq!(p.delay_ms_to_samples(30.0), 1440);
    }
}
