//! Puts presets in order when work on them broke off: a reset or copy that lost the
//! MiniDSP, or a program that left the bridge in the middle of a preset. When that is
//! due is in [`minidsp_protocol::preset_care`].
//!
//! The main loop does this, because it can take a minute and all other threads have
//! someone waiting for them.

use crate::device::{unfinished, DeviceState};
use crate::http;
use crate::usb_hid::UsbHidError;
use log::{info, warn};
use minidsp_protocol::preset_care::PresetCare;
use std::time::Instant;

pub fn look_after(care: &mut PresetCare, dev: &DeviceState) {
    let connection = dev.connection_epoch().into();
    let has_to_mute = !is_in_use() && care.has_to_mute(connection, &unfinished(), Instant::now());
    if !has_to_mute && !is_due(care, dev) {
        return;
    }
    let Some(_operation) = dev.try_begin_operation() else {
        return;
    };
    if !has_to_mute {
        check(care, dev);
    } else if let Err(err) = dev.mute_mixture() {
        warn!("can't mute a preset that is only partly written: {err}");
    }
}

pub fn is_due(care: &PresetCare, dev: &DeviceState) -> bool {
    let connection = dev.connection_epoch().into();
    !is_in_use() && care.is_due(connection, &unfinished(), false, Instant::now())
}

fn is_in_use() -> bool {
    crate::is_playing() || http::is_changing_device()
}

/// The caller holds the device operation guard.
pub fn check(care: &mut PresetCare, dev: &DeviceState) {
    if care.is_new(dev.connection_epoch().into()) {
        if let Err(err) = dev.end_open_blocks() {
            warn!("can't end what a program may have left open: {err}");
        }
    }
    let restarts = unfinished().restarts();
    let Err(err) = put_in_order(care, dev) else {
        return;
    };
    if unfinished().restarts() > restarts {
        info!("the work on the presets goes on when the MiniDSP is back");
        return;
    }
    let pause = care.note_failure(&unfinished(), Instant::now()).as_secs();
    warn!("the presets aren't in order yet, next try in {pause} s: {err}");
}

fn put_in_order(care: &mut PresetCare, dev: &DeviceState) -> Result<(), UsbHidError> {
    let Some(broken) = dev.look_after(care)? else {
        return Ok(());
    };
    warn!("putting the presets in order: {broken:?}");
    dev.repair(&broken)?;
    info!("the work on the presets is done");
    Ok(())
}
