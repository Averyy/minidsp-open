//! Loading FIR filters.

use crate::device::DeviceState;
use crate::preset_watch::PresetWatch;
use crate::restores::{self, Restore};
use crate::usb_hid::UsbHidError;
use log::warn;
use minidsp_protocol::device::dsp::FirFilter;
use minidsp_protocol::{commands, harmful};
use std::time::Duration;

/// Ending a FIR load can take longer than the other slow commands.
const LOAD_END_TIMEOUT: Duration = Duration::from_secs(60);
const COEFFICIENTS_PER_PACKET: usize = 14;

struct FirLoad {
    /// The device has been told that a filter follows.
    begun: bool,
    /// The filter in the device may have changed.
    touched: bool,
    was_muted: bool,
    muted_itself: bool,
}

impl DeviceState {
    /// Load FIR coefficients using the device's staged FIR transfer protocol.
    pub(crate) fn load_fir_coefficients(
        &self,
        fir: FirFilter,
        coeffs: &[f32],
    ) -> Result<(), UsbHidError> {
        self.watch_preset(None)?.load_fir_coefficients(fir, coeffs)
    }
}

impl PresetWatch<'_> {
    /// The 2x4 HD plays on during a FIR load, but minidsp-rs has seen devices
    /// that mute themselves and stay muted. Such a device is unmuted again.
    /// Everything else about the mute is left alone, except that a filter that
    /// got there only in part can send a driver what it can't take: then the
    /// device is muted.
    pub(crate) fn load_fir_coefficients(
        &mut self,
        fir: FirFilter,
        coeffs: &[f32],
    ) -> Result<(), UsbHidError> {
        let device = self.device;
        let coeffs = &*harmful::loadable_fir(coeffs);
        if coeffs.len() > usize::from(fir.max_taps) {
            return Err(UsbHidError::Protocol(format!(
                "FIR has {} taps but device maximum is {}",
                coeffs.len(),
                fir.max_taps
            )));
        }
        crate::device::require_finite(coeffs, "FIR coefficients")?;
        device.refuse_to_load(self.preset)?;

        let mut load = FirLoad {
            begun: false,
            touched: false,
            was_muted: device.get_master_status()?.is_muted(),
            muted_itself: false,
        };
        let Err(err) = self.transfer_fir(fir, coeffs, &mut load) else {
            device.note_fir(fir, coeffs);
            return device.end_own_mute(&load);
        };
        if !load.begun {
            return Err(err);
        }
        if load.touched {
            device.forget_fir(fir, self.preset);
            let _ = device.set_mute(true);
        }
        if let Err(end) = end_transfer(device, "abort fir load") {
            warn!("failed to end FIR transfer after error: {end}");
        }
        if !load.touched {
            let unmuted = device
                .note_own_mute(&mut load)
                .and_then(|()| device.end_own_mute(&load));
            if let Err(mute) = unmuted {
                warn!("the MiniDSP may have muted itself: {mute}");
            }
            return Err(err);
        }
        if let Err(mute) = device.set_mute(true) {
            warn!("failed to mute after an incomplete FIR transfer: {mute}");
            restores::on_reattach(
                device.serial(),
                Restore {
                    mute: Some(true),
                    ..Default::default()
                },
            );
            return Err(err);
        }
        Err(UsbHidError::Protocol(format!(
            "the FIR filter is incomplete, so the device was muted; load the filter again, then unmute: {err}"
        )))
    }

    fn transfer_fir(
        &mut self,
        fir: FirFilter,
        coeffs: &[f32],
        load: &mut FirLoad,
    ) -> Result<(), UsbHidError> {
        let device = self.device;
        let start = device.fir_load_start(fir)?;
        load.begun = true;
        let max_coeffs = device.begin_fir_load(&start)?;
        if coeffs.len() > max_coeffs {
            return Err(UsbHidError::Protocol(format!(
                "FIR has {} taps but device reported runtime maximum {max_coeffs}",
                coeffs.len()
            )));
        }
        load.touched = true;
        device.expect_write_ok(
            &commands::write_dsp_int(fir.taps_count, coeffs.len() as u16),
            "set fir tap count",
        )?;
        self.unbroken()?;
        for chunk in coeffs.chunks(COEFFICIENTS_PER_PACKET) {
            device.expect_write_ok(&commands::fir_load_data(fir.index, chunk), "fir load data")?;
            self.unbroken()?;
        }
        device.note_own_mute(load)?;
        end_transfer(device, "fir load end")?;
        self.check()?;
        self.confirm()
    }
}

/// Makes the MiniDSP load its preset again, with the new filter.
fn end_transfer(device: &DeviceState, context: &str) -> Result<(), UsbHidError> {
    device.expect_write_ok_with_timeout(&commands::fir_load_end(), LOAD_END_TIMEOUT, context)
}

impl DeviceState {
    fn note_own_mute(&self, load: &mut FirLoad) -> Result<(), UsbHidError> {
        load.muted_itself = !load.was_muted && self.get_master_status()?.is_muted();
        Ok(())
    }

    fn end_own_mute(&self, load: &FirLoad) -> Result<(), UsbHidError> {
        if load.muted_itself {
            self.set_mute(false)?;
        }
        Ok(())
    }
}
