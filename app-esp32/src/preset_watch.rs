//! Writes that belong together in one preset.

use crate::device::DeviceState;
use crate::usb_hid::UsbHidError;
use minidsp_protocol::biquad;
use minidsp_protocol::commands::SELECTIONS_APART;
use minidsp_protocol::eeprom::MasterStatusRaw;
use std::time::Instant;

/// The preset such writes go to. The caller holds the device operation guard,
/// so no other request changes it, but someone can with the MiniDSP's remote,
/// and the rest would end up in the other preset.
pub(crate) struct PresetWatch<'a> {
    pub(crate) device: &'a DeviceState,
    pub(crate) preset: u8,
    /// The reloads there had been when the preset was last seen active, and when
    /// that was.
    seen: (u32, Instant),
    /// Something was written, so the last of it may have reached the preset that
    /// was selected meanwhile.
    pub(crate) wrote: bool,
}

impl DeviceState {
    /// Begin writes that belong together in the active preset. That must be
    /// `selected`, if the caller has just switched to one.
    pub(crate) fn watch_preset(
        &self,
        selected: Option<u8>,
    ) -> Result<PresetWatch<'_>, UsbHidError> {
        let (status, seen) = self.settled_status()?;
        let mut watch = PresetWatch {
            device: self,
            preset: selected.unwrap_or(status.preset),
            seen,
            wrote: false,
        };
        watch.expect(status.preset)?;
        watch.wrote = true;
        Ok(watch)
    }

    /// Run `writes`, which belong together in the active preset. That must be
    /// `selected`, if the caller has just switched to one.
    pub(crate) fn in_one_preset<T>(
        &self,
        selected: Option<u8>,
        writes: impl FnOnce(&mut PresetWatch<'_>) -> Result<T, UsbHidError>,
    ) -> Result<T, UsbHidError> {
        let mut watch = self.watch_preset(selected)?;
        let done = writes(&mut watch).map_err(|err| watch.reason_for(err))?;
        watch.confirm()?;
        Ok(done)
    }

    /// The master status, how many reloads the MiniDSP had announced when it was
    /// read, and when that was.
    fn settled_status(&self) -> Result<(MasterStatusRaw, (u32, Instant)), UsbHidError> {
        loop {
            let seen = (self.preset_reloads(), Instant::now());
            let status = self.get_master_status()?;
            if self.preset_reloads() == seen.0 {
                return Ok((status, seen));
            }
        }
    }
}

impl PresetWatch<'_> {
    /// Fails once the MiniDSP has announced another preset. For after each write.
    pub(crate) fn check(&mut self) -> Result<(), UsbHidError> {
        if self.device.preset_reloads() != self.seen.0 {
            let (status, seen) = self.device.settled_status()?;
            self.expect(status.preset)?;
            self.seen = seen;
        }
        Ok(())
    }

    /// Like `check`, for writes that only make sense in one go: also fails when
    /// the MiniDSP has loaded the same preset again.
    pub(crate) fn unbroken(&self) -> Result<(), UsbHidError> {
        if self.device.preset_reloads() == self.seen.0 {
            return Ok(());
        }
        self.confirm()?;
        Err(UsbHidError::Protocol(
            "the device loaded its preset again in the middle of it; try again".into(),
        ))
    }

    /// Fails if another preset is active now. For after the last write: not
    /// every model announces it.
    pub(crate) fn confirm(&self) -> Result<(), UsbHidError> {
        self.expect(self.device.get_master_status()?.preset)
    }

    /// What to report for a write that failed: a value read back from another
    /// preset looks like one the MiniDSP didn't take.
    pub(crate) fn reason_for(&self, err: UsbHidError) -> UsbHidError {
        if !matches!(err, UsbHidError::Protocol(_)) {
            return err;
        }
        match self.confirm() {
            Err(switched @ UsbHidError::Protocol(_)) => switched,
            _ => err,
        }
    }

    /// Give filters new coefficients. Those that get none become neutral and stay
    /// bypassed. All of them are off meanwhile: some of the old ones together
    /// with some of the new ones can be much louder than either.
    pub(crate) fn replace_filters(
        &mut self,
        filters: &[(u16, Option<[f32; 5]>)],
    ) -> Result<(), UsbHidError> {
        let all: Vec<u16> = filters.iter().map(|&(addr, _)| addr).collect();
        self.device.bypass_filters(&all, true)?;
        self.check()?;
        for &(addr, coeffs) in filters {
            let coeffs = coeffs.unwrap_or(biquad::BYPASS);
            self.device.write_biquad(addr, &coeffs)?;
            self.check()?;
        }
        let used = filters.iter().filter(|(_, coeffs)| coeffs.is_some());
        let used: Vec<u16> = used.map(|&(addr, _)| addr).collect();
        self.device.bypass_filters(&used, false)
    }

    fn expect(&self, active: u8) -> Result<(), UsbHidError> {
        if active == self.preset {
            return Ok(());
        }
        if !self.wrote {
            return Err(UsbHidError::Protocol(format!(
                "the device was switched to preset {active} meanwhile, and this is for preset {}",
                self.preset
            )));
        }
        let (reloads, at) = self.seen;
        if self.device.preset_reloads() == reloads.wrapping_add(1)
            || at.elapsed() < SELECTIONS_APART
        {
            self.device.invalidate_snapshot_trust(Some(self.preset));
            self.device.invalidate_snapshot_trust(Some(active));
        } else {
            self.device.invalidate_snapshot_trust(None);
        }
        Err(UsbHidError::Protocol(format!(
            "the device was switched to preset {active} while preset {} was being written; the last change may have reached preset {active}",
            self.preset
        )))
    }
}
