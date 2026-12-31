//! Reading presets out of the MiniDSP's flash memory, on models that have them where
//! [`minidsp_protocol::stored`] expects them. There nothing has to be remembered
//! about a preset, and what another program changed is seen too.
//!
//! The caller holds the device operation guard.

use super::*;
use minidsp_protocol::stored::StoredPreset;

/// A device can be too busy to answer, so one refusal settles nothing, and none counts
/// unless the device answers something else right afterwards.
const MOST_REFUSALS: u32 = 3;

#[derive(Default)]
pub(super) struct StoredPresets {
    /// Whether the presets are where they are expected, once that is known.
    are_readable: Option<bool>,
    /// Each after several tries.
    refusals: u32,
}

impl DeviceState {
    /// Whether this device's presets can be read, loaded or not. Until that is certain,
    /// they can't.
    pub(crate) fn reads_stored_presets(&self) -> Result<bool, UsbHidError> {
        match self.check_stored_presets() {
            Err(UsbHidError::Protocol(_) | UsbHidError::Timeout) => Ok(false),
            checked => checked,
        }
    }

    /// The same, but an error as long as the device hasn't refused often enough.
    pub(super) fn check_stored_presets(&self) -> Result<bool, UsbHidError> {
        let known = lock(&self.stored_presets).are_readable;
        if let Some(known) = known {
            return Ok(known);
        }
        let Some(mut first) = StoredPreset::new(&self.profile, 0) else {
            lock(&self.stored_presets).are_readable = Some(false);
            return Ok(false);
        };
        for (at, count) in first.header_reads() {
            match read_patiently(|| self.read_flash_full_addr(at, count)) {
                Ok(bytes) => first.add(at, bytes),
                Err(err @ (UsbHidError::Protocol(_) | UsbHidError::Timeout)) => {
                    self.get_master_status()?;
                    let mut stored = lock(&self.stored_presets);
                    stored.refusals += 1;
                    if stored.refusals < MOST_REFUSALS {
                        return Err(err);
                    }
                    stored.are_readable = Some(false);
                    return Ok(false);
                }
                Err(err) => return Err(err),
            }
        }
        let checked = first.check();
        match &checked {
            Ok(()) => self.records().unsaved.extend(0..self.profile.presets),
            Err(reason) => info!("stored presets can't be read: {reason}"),
        }
        lock(&self.stored_presets).are_readable = Some(checked.is_ok());
        Ok(checked.is_ok())
    }

    pub(super) fn has_read_stored_presets(&self) -> bool {
        lock(&self.stored_presets).are_readable == Some(true)
    }

    /// The preset as the device has it stored, or `None` if that can't be read. The
    /// coefficients of FIR filters take longest and are only read `with_firs`.
    pub(crate) fn read_stored_preset(
        &self,
        preset: u8,
        with_firs: bool,
    ) -> Result<Option<PresetShadowState>, UsbHidError> {
        if !self.reads_stored_presets()? {
            return Ok(None);
        }
        let Some(mut found) = StoredPreset::new(&self.profile, preset) else {
            return Ok(None);
        };
        let read = |at, count| read_patiently(|| self.read_flash_full_addr(at, count));
        for (at, count) in found.setting_reads() {
            found.add(at, read(at, count)?);
        }
        if found.check().is_err() {
            warn!("preset {preset} isn't stored where the others are");
            return Ok(None);
        }
        for (at, count) in found.fir_reads().into_iter().filter(|_| with_firs) {
            found.add(at, read(at, count)?);
        }
        Ok(Some(found.contents()))
    }

    /// Make what is remembered about `preset` what the device has stored. Values that
    /// were only changed for now stay on top. False if its presets can't be read.
    pub(super) fn refresh_preset(&self, preset: u8) -> Result<bool, UsbHidError> {
        let _bank = self.hold_preset();
        let Some(contents) = self.read_stored_preset(preset, false)? else {
            return Ok(false);
        };
        let is_active = self.last_known_preset() == Some(preset);
        let unsaved = if is_active {
            self.unsaved_words()
        } else {
            Vec::new()
        };
        self.remember_preset(preset, contents);
        for (addr, raw) in unsaved {
            self.note_word(addr, raw, false);
        }
        Ok(true)
    }

    pub(super) fn refresh_active_preset(&self) -> Result<bool, UsbHidError> {
        self.last_known_preset()
            .map_or(Ok(false), |active| self.refresh_preset(active))
    }

    fn unsaved_words(&self) -> Vec<(u16, u32)> {
        let changed: Vec<u16> = lock(&self.temporary).keys().copied().collect();
        let scalars = lock(&self.scalar_shadow);
        let selectors = lock(&self.selector_shadow);
        let word = |addr: u16| {
            let scalar = scalars.get(&addr).copied();
            scalar.or_else(|| selectors.get(&addr).copied().map(u32::from))
        };
        let words = changed.into_iter();
        words
            .filter_map(|addr| word(addr).map(|raw| (addr, raw)))
            .collect()
    }

    pub(super) fn read_flash_full_addr(&self, at: u32, count: u8) -> Result<Vec<u8>, UsbHidError> {
        let request = commands::read_flash_full_addr(at, count);
        let answer = self.command_keeping_session(&request, PARAMETER_READ_TIMEOUT)?;
        match commands::parse_response_for_request(&request, &answer, self.dialect()) {
            Response::FlashData(data) => Ok(data),
            other => Err(UsbHidError::Protocol(format!("flash read: {other}"))),
        }
    }
}
