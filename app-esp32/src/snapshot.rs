use crate::device::{unfinished, DeviceState};
use crate::http::{usb_status, DEVICE_BUSY, OPERATION_WAIT};
use crate::preset_watch::PresetWatch;
use crate::restores::{self, Restore};
use crate::service_input::parse_json;
use crate::usb_hid::UsbHidError;
use log::{info, warn};
use minidsp_protocol::commands::{self, COPIED_PRESET, READ_WORDS_MAX};
use minidsp_protocol::device::dsp::FirFilter;
use minidsp_protocol::reading;
use minidsp_protocol::settings::volume_to_raw;
use minidsp_protocol::snapshot::{
    restore_plan, restored_shadow, restored_token, snapshot_addresses, validate, DeviceSnapshot,
    MasterSettings, PresetShadowState, PresetSnapshot, PresetSource, RestoreOp, SnapshotDevice,
    SnapshotError, SnapshotMasterState, SnapshotTool, SnapshotTransport, TargetDevice,
};
use std::sync::Arc;
use std::time::Duration;

pub const MAX_BODY: usize = 512 * 1024;

// Bus reset to protocol-ready takes about 22 s on a 2x4 HD.
pub const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

const CAPTURE_ATTEMPTS: usize = 2;

pub struct Reply {
    pub status: u16,
    pub body: String,
}

struct Interrupted {
    next: usize,
    error: UsbHidError,
    /// This run has written nothing of its own yet.
    is_refused: bool,
}

pub fn export(dev: &DeviceState) -> Reply {
    match dev.capture_device_snapshot() {
        Ok(snapshot) => strictness_reply(&snapshot),
        Err(error) => device_failure("snapshot export failed", &error),
    }
}

pub fn learn(dev: &DeviceState) -> Reply {
    match dev.learn_device_snapshot() {
        Ok(snapshot) => strictness_reply(&snapshot),
        Err(error) => device_failure("snapshot learn failed", &error),
    }
}

pub fn restore(
    dev: Arc<DeviceState>,
    wait_for_device: impl FnOnce(Arc<DeviceState>) -> Result<Arc<DeviceState>, String>,
    body: &[u8],
) -> Reply {
    let Ok(mut snapshot) = parse_json::<DeviceSnapshot>(body) else {
        return error_reply(400, "invalid snapshot JSON");
    };
    snapshot.master.volume = crate::settings::SETTINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clamp_db(snapshot.master.volume);
    let checked = dev.validate_restore(&snapshot);
    let master = match checked.and_then(|()| MasterSettings::of(dev.profile(), &snapshot.master)) {
        Ok(master) => master,
        Err(error) => {
            let message = format!("snapshot restore failed: {error}");
            return error_reply(snapshot_status(&error), &message);
        }
    };
    let mut presets = snapshot.presets;
    presets.sort_unstable_by_key(|preset| preset.slot);
    let written =
        restore_surviving_stall(dev, wait_for_device, &presets, &master, "snapshot restore");
    let dev = match written {
        Ok(dev) => dev,
        Err(stopped) => return stopped,
    };
    match dev.capture_device_snapshot() {
        Ok(verified) => snapshot_reply(200, &verified),
        Err(error) => error_reply(
            500,
            &format!("the snapshot is restored, but it could not be exported to compare: {error}"),
        ),
    }
}

/// Copy the active preset to all others. The MiniDSP itself can only copy its first
/// one, which takes 23 s; where presets can be read, writing the settings that differ
/// is faster.
pub fn copy_active_preset(
    dev: Arc<DeviceState>,
    wait_for_device: impl FnOnce(Arc<DeviceState>) -> Result<Arc<DeviceState>, String>,
) -> Result<(), Reply> {
    let refused = |error| device_failure("preset copy failed", &error);
    let backup = {
        let guard = dev.begin_operation_with_wait(OPERATION_WAIT);
        let _guard = guard.ok_or_else(|| refused(busy()))?;
        let active = dev.get_master_status().map_err(refused)?.preset;
        dev.refuse_to_load(active).map_err(refused)?;
        if active == COPIED_PRESET && !dev.reads_stored_presets().map_err(refused)? {
            return dev.copy_first_preset().map_err(refused);
        }
        dev.refuse_while_measuring(|_| true).map_err(refused)?;
        let others: Vec<u8> = (0..dev.profile().presets)
            .filter(|&slot| slot != active)
            .collect();
        dev.prepare_presets(&others).map_err(refused)?;
        dev.capture_device_snapshot_locked().map_err(refused)?
    };
    let (copies, master) = backup
        .copies_of_active_preset()
        .map_err(|error| error_reply(snapshot_status(&error), &error.to_string()))?;
    let dev = restore_surviving_stall(dev, wait_for_device, &copies, &master, "preset copy")?;
    for copy in &copies {
        dev.note_replaced(copy.slot, Some(master.preset));
    }
    Ok(())
}

fn restore_surviving_stall(
    mut dev: Arc<DeviceState>,
    wait_for_device: impl FnOnce(Arc<DeviceState>) -> Result<Arc<DeviceState>, String>,
    presets: &[PresetSnapshot],
    master: &MasterSettings,
    what: &str,
) -> Result<Arc<DeviceState>, Reply> {
    let serial = dev.serial();
    let keep_muted = || {
        restores::on_reattach(
            serial,
            Restore {
                mute: Some(true),
                ..Default::default()
            },
        )
    };
    let mut wait_for_device = Some(wait_for_device);
    let mut start = 0;
    loop {
        let stopped = match dev.write_presets_from(presets, master, start) {
            Ok(()) => return Ok(dev),
            Err(stopped) => stopped,
        };
        let lost = matches!(
            stopped.error,
            UsbHidError::Timeout | UsbHidError::Disconnected
        );
        let is_first_run = wait_for_device.is_some();
        if stopped.is_refused && is_first_run && !lost {
            return Err(device_failure(&format!("{what} failed"), &stopped.error));
        }
        let failed = |reason: &dyn std::fmt::Display| {
            let message = format!("{what} failed, the device stays muted: {reason}");
            error_reply(500, &message)
        };
        let Some(wait) = wait_for_device.take().filter(|_| lost) else {
            if dev.set_mute(true).is_err() {
                keep_muted();
            }
            return Err(failed(&stopped.error));
        };
        warn!(
            "{what} stopped after {} of {} presets ({}); resuming when the MiniDSP answers",
            stopped.next,
            presets.len(),
            stopped.error
        );
        if dev.assert_connection_current().is_err() {
            dev = wait(dev).map_err(|error| {
                keep_muted();
                failed(&error)
            })?;
        }
        if dev.serial() != serial {
            keep_muted();
            return Err(failed(&"another MiniDSP is connected now"));
        }
        start = stopped.next;
    }
}

fn snapshot_reply(status: u16, snapshot: &DeviceSnapshot) -> Reply {
    match serde_json::to_string(snapshot) {
        Ok(body) => Reply { status, body },
        Err(error) => error_reply(500, &format!("snapshot encoding failed: {error}")),
    }
}

fn strictness_reply(snapshot: &DeviceSnapshot) -> Reply {
    let status = if snapshot.is_strict_complete() {
        200
    } else {
        409
    };
    snapshot_reply(status, snapshot)
}

fn error_reply(status: u16, message: &str) -> Reply {
    Reply {
        status,
        body: serde_json::json!({ "error": message }).to_string(),
    }
}

fn device_failure(context: &str, error: &UsbHidError) -> Reply {
    match error {
        UsbHidError::Protocol(message) if message == DEVICE_BUSY => error_reply(409, DEVICE_BUSY),
        UsbHidError::Conflict(message) => error_reply(409, message),
        _ => error_reply(usb_status(error), &format!("{context}: {error}")),
    }
}

fn snapshot_status(error: &SnapshotError) -> u16 {
    match error {
        SnapshotError::Incomplete | SnapshotError::UnknownPreset(_) => 409,
        SnapshotError::Invalid(_) => 400,
    }
}

fn busy() -> UsbHidError {
    UsbHidError::Protocol(DEVICE_BUSY.into())
}

fn protocol_error(error: SnapshotError) -> UsbHidError {
    UsbHidError::Protocol(error.to_string())
}

impl DeviceState {
    pub fn capture_device_snapshot(&self) -> Result<DeviceSnapshot, UsbHidError> {
        let _guard = self
            .begin_operation_with_wait(OPERATION_WAIT)
            .ok_or_else(busy)?;
        self.refuse_while_measuring(|_| true)?;
        self.capture_device_snapshot_locked()
    }

    pub fn learn_device_snapshot(&self) -> Result<DeviceSnapshot, UsbHidError> {
        let _guard = self
            .begin_operation_with_wait(OPERATION_WAIT)
            .ok_or_else(busy)?;
        self.refuse_while_measuring(|_| true)?;
        if self.reads_stored_presets()? {
            return self.capture_device_snapshot_locked();
        }
        for slot in 0..self.profile().presets {
            self.refuse_to_load(slot)?;
        }
        self.learn_device_snapshot_locked()
    }

    fn validate_restore(&self, snapshot: &DeviceSnapshot) -> Result<(), SnapshotError> {
        let target = TargetDevice {
            serial: self.serial(),
            hw_id: self.hw_id().hw_id,
            dsp_version: self.dsp_version(),
        };
        validate(self.profile(), &target, snapshot)
    }

    fn capture_device_snapshot_locked(&self) -> Result<DeviceSnapshot, UsbHidError> {
        for _ in 0..CAPTURE_ATTEMPTS {
            let before = self.snapshot_token()?;
            let snapshot = self.capture_once()?;
            if self.snapshot_token()? == before {
                return Ok(snapshot);
            }
        }
        Err(UsbHidError::Conflict(
            "the device changed preset or reconnected while the snapshot was read; try again"
                .into(),
        ))
    }

    fn capture_once(&self) -> Result<DeviceSnapshot, UsbHidError> {
        let config = self.read_device(reading::preset_settings)?.0;
        let profile = self.profile();
        let tokens = self.read_modification_tokens()?;

        let master_issues = match &config.readback {
            Some(readback) => readback
                .issues()
                .into_iter()
                .filter(|issue| issue.starts_with("config master_status."))
                .collect(),
            None => vec!["live master config readback provenance is unavailable".into()],
        };

        let mut presets = Vec::new();
        for slot in 0..profile.presets {
            let source = self.preset_source(slot)?;
            presets.push(source.into_preset(slot, tokens.get(&slot).copied()));
        }
        let mut notes = Vec::new();
        if self.reads_stored_presets()? {
            notes.push("The presets were read from the device's own memory.".to_string());
        } else {
            notes.push("ESP32 snapshot export is controller-shadow-backed and will refuse strict export for presets the board has not learned truthfully.".to_string());
            if (0..profile.presets).any(|slot| self.is_trusted(slot)) {
                notes.push(
                    "Trusted preset snapshots came from prior snapshot import/restore, explicit snapshot learning, or device-default rebuilds on this board.".to_string(),
                );
            }
        }

        let master = self.get_master_status()?;
        self.assert_connection_current()?;
        Ok(DeviceSnapshot::assemble(
            SnapshotTool {
                name: "minidsp-open".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                git_commit: option_env!("MINIDSP_OPEN_GIT_COMMIT").map(str::to_string),
            },
            SnapshotDevice {
                serial: self.serial(),
                hw_id: self.hw_id().hw_id,
                dsp_version: self.dsp_version(),
                fw_major: self.hw_id().fw_major,
                fw_minor: self.hw_id().fw_minor,
                product_name: self.product_name().to_string(),
                preset_count: profile.presets,
            },
            SnapshotTransport {
                kind: "bridge".to_string(),
                target: "esp32://self".to_string(),
            },
            SnapshotMasterState {
                active_preset: master.preset,
                source: config.master_status.source,
                volume: config.master_status.volume,
                mute: config.master_status.mute,
                dirac: config.master_status.dirac,
            },
            presets,
            master_issues,
            notes,
        ))
    }

    fn preset_source(&self, slot: u8) -> Result<PresetSource, UsbHidError> {
        let is_in_pieces = unfinished().is_in_pieces(slot);
        if is_in_pieces {
            return Ok(PresetSource::unavailable(
                "a program hasn't finished writing this preset",
            ));
        }
        if let Some(contents) = self.read_stored_preset(slot, true)? {
            return Ok(PresetSource::from_live(
                self.profile(),
                contents,
                Vec::new(),
            ));
        }
        let known = self.is_trusted(slot).then(|| self.preset_contents(slot));
        Ok(match known.flatten() {
            Some(contents) => PresetSource::from_shadow(self.profile(), &contents),
            None => PresetSource::unavailable(
                "no trusted controller snapshot for this preset on the ESP32 target",
            ),
        })
    }

    /// `shadow` with the coefficients of its FIR filters, read from the device.
    fn with_live_firs(
        &self,
        mut shadow: PresetShadowState,
    ) -> Result<PresetShadowState, UsbHidError> {
        for fir in snapshot_addresses(self.profile()).fir {
            if let Some(coefficients) = self.read_live_fir(&shadow, fir)? {
                shadow.fir_blocks.insert(fir.data_start, coefficients);
            }
        }
        Ok(shadow)
    }

    fn read_live_fir(
        &self,
        shadow: &PresetShadowState,
        fir: FirFilter,
    ) -> Result<Option<Vec<f32>>, UsbHidError> {
        let taps = shadow.selector.get(&fir.taps_count).copied().unwrap_or(0);
        if taps == 0 || taps > fir.max_taps {
            return Ok(None);
        }
        let taps = usize::from(taps);
        let mut coefficients = Vec::with_capacity(taps);
        while coefficients.len() < taps {
            let addr = fir.data_start + coefficients.len() as u16;
            let chunk = (taps - coefficients.len()).min(usize::from(READ_WORDS_MAX));
            let values = self.read_floats(addr, chunk as u8)?;
            if values.len() != chunk {
                return Err(UsbHidError::Protocol(format!(
                    "short FIR read at data_start {addr}: expected {chunk} floats, got {}",
                    values.len()
                )));
            }
            coefficients.extend(values);
        }
        Ok(Some(coefficients))
    }

    fn learn_device_snapshot_locked(&self) -> Result<DeviceSnapshot, UsbHidError> {
        let original_preset = self.get_master_status()?.preset;
        let profile = self.profile();
        let tokens = self.read_modification_tokens()?;

        let learn_result = (|| -> Result<(), UsbHidError> {
            for slot in 0..profile.presets {
                self.set_config_with_verify(slot, commands::PRESET_CHANGE_RELOAD_SAME_SLOT)?;
                let mut watch = self.watch_preset(Some(slot))?;
                watch.wrote = false;
                let (config, contents) = self.read_device(reading::preset_settings)?;
                let shadow = self.with_live_firs(contents)?;
                watch.unbroken()?;
                watch.confirm()?;
                let issues = config.readback.unwrap_or_default().issues();
                let source = PresetSource::from_live(profile, shadow.clone(), issues);
                let trust_live = tokens.contains_key(&slot) && source.issues.is_empty();
                info!(
                    "snapshot learn slot {slot} trust_live={trust_live} issues={:?}",
                    source.issues
                );
                if trust_live {
                    self.store_preset_shadow_snapshot(slot, shadow);
                    self.mark_snapshot_trusted(slot);
                } else if !self.is_trusted(slot) {
                    self.store_preset_shadow_snapshot(slot, shadow);
                }
            }
            Ok(())
        })();

        let restore_result = self.set_preset(original_preset);
        learn_result?;
        restore_result?;
        self.capture_device_snapshot_locked()
    }

    /// Write `presets` from the one at `start` on, then `master`, muted throughout.
    /// An earlier connection wrote those before, and the MiniDSP acknowledged every
    /// write until it stopped answering; this one only records them.
    fn write_presets_from(
        &self,
        presets: &[PresetSnapshot],
        master: &MasterSettings,
        start: usize,
    ) -> Result<(), Interrupted> {
        let refused = |error| Interrupted {
            next: start,
            error,
            is_refused: true,
        };
        let stopped = |next| {
            move |error| Interrupted {
                next,
                error,
                is_refused: false,
            }
        };
        let guard = self.begin_operation_with_wait(OPERATION_WAIT);
        let _guard = guard.ok_or_else(busy).map_err(refused)?;
        self.refuse_while_program_sends().map_err(refused)?;
        let slots: Vec<u8> = presets.iter().map(|preset| preset.slot).collect();
        self.prepare_presets(&slots).map_err(refused)?;
        self.set_mute(true).map_err(stopped(start))?;
        for preset in presets.iter().take(start) {
            let shadow = self.shadow_after(preset).map_err(stopped(start))?;
            self.store_preset_shadow_snapshot(preset.slot, shadow);
            self.mark_snapshot_trusted(preset.slot);
        }
        for (index, preset) in presets.iter().enumerate().skip(start) {
            self.restore_preset_snapshot(preset)
                .map_err(stopped(index))?;
        }

        let done = presets.len();
        self.restore_master_state(master).map_err(stopped(done))?;
        self.verify_restore(presets, master)
            .map_err(stopped(done))?;
        if !master.mute {
            self.set_mute(false).map_err(stopped(done))?;
        }
        Ok(())
    }

    fn shadow_after(&self, preset: &PresetSnapshot) -> Result<PresetShadowState, UsbHidError> {
        restored_shadow(self.profile(), preset).ok_or_else(|| {
            UsbHidError::Protocol(format!(
                "preset {} has no restorable shadow payload",
                preset.slot
            ))
        })
    }

    fn restore_preset_snapshot(&self, preset: &PresetSnapshot) -> Result<(), UsbHidError> {
        let shadow = self.shadow_after(preset)?;

        // Selecting the already active slot is a no-op, but the writes below
        // still replace its contents. Invalidate before either, so a partial
        // restore can't keep an earlier mute snapshot or trust.
        self.invalidate_snapshot_context();
        self.set_config_with_verify(preset.slot, commands::PRESET_CHANGE_WITHOUT_RESET)?;
        self.note_replaced(preset.slot, None);
        self.write_new_token(preset.slot)?;
        self.invalidate_snapshot_trust(Some(preset.slot));
        if let Err(error) = self.write_preset_contents(preset) {
            if !matches!(error, UsbHidError::Protocol(_)) {
                // The last writes may have reached any preset.
                self.invalidate_snapshot_trust(None);
            }
            return Err(error);
        }
        self.end_measurement_if(|slot| slot == preset.slot);
        self.persist_measurement_or_warn();

        if let Some(token) = restored_token(self.profile(), preset).map_err(protocol_error)? {
            self.write_preset_token_exact(preset.slot, token)?;
        }
        self.store_preset_shadow_snapshot(preset.slot, shadow);
        self.mark_snapshot_trusted(preset.slot);
        Ok(())
    }

    fn write_preset_contents(&self, preset: &PresetSnapshot) -> Result<(), UsbHidError> {
        self.in_one_preset(Some(preset.slot), |watch| {
            let stored = self.read_stored_preset(preset.slot, true)?;
            for op in restore_plan(self.profile(), preset, stored.as_ref()) {
                self.apply_restore_op(watch, op)?;
                watch.check()?;
            }
            Ok(())
        })
    }

    fn apply_restore_op(
        &self,
        watch: &mut PresetWatch<'_>,
        op: RestoreOp<'_>,
    ) -> Result<(), UsbHidError> {
        match op {
            RestoreOp::Gain { addr, db } => self.set_channel_gain(addr, db, true),
            RestoreOp::Delay { addr, samples } => {
                self.set_channel_delay_samples(addr, samples, true)
            }
            RestoreOp::Polarity { addr, inverted } => self.set_invert(addr, inverted),
            RestoreOp::Biquad { addr, coeffs } => self.write_biquad(addr, &coeffs),
            RestoreOp::FilterBypass { addr, bypass } => self.bypass_filter(addr, bypass),
            RestoreOp::FirLoad { fir, coeffs } => watch.load_fir_coefficients(fir, coeffs),
            RestoreOp::StatusBypass { addr, bypass } => self.set_status_bypass(addr, bypass),
            RestoreOp::Param { addr, value } => self.set_compressor_value(addr, value),
            RestoreOp::Route { addr, enabled } => self.set_route_enabled(addr, enabled, true),
            RestoreOp::Mute { addr, muted } => self.set_channel_mute(addr, muted),
        }
    }

    fn restore_master_state(&self, master: &MasterSettings) -> Result<(), UsbHidError> {
        self.set_config_with_verify(master.preset, commands::PRESET_CHANGE_RELOAD_SAME_SLOT)?;
        if let Some(source) = master.source {
            self.set_source(source)?;
        }
        if let Some(volume) = master.volume {
            self.set_volume_db(volume)?;
        }
        if let Some(dirac) = master.dirac {
            self.set_dirac_bypass(!dirac)?;
        }
        Ok(())
    }

    fn verify_restore(
        &self,
        presets: &[PresetSnapshot],
        wanted: &MasterSettings,
    ) -> Result<(), UsbHidError> {
        let mut mismatches = Vec::new();
        let master = self.get_master_status()?;
        if master.preset != wanted.preset {
            mismatches.push("active preset".to_string());
        }
        if wanted.source.is_some_and(|source| source != master.source) {
            mismatches.push("source".to_string());
        }
        if let Some(volume) = wanted.volume {
            let volume = crate::settings::SETTINGS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clamp_raw(volume_to_raw(volume).unwrap_or(u8::MAX));
            if master.volume != volume {
                mismatches.push("volume".to_string());
            }
        }
        if !master.is_muted() {
            mismatches.push("master mute".to_string());
        }
        if self.is_silent()? {
            mismatches.push("the signal processor doesn't run".to_string());
        }
        if let Some(dirac) = wanted.dirac {
            if self.read_dirac_state()? != dirac {
                mismatches.push("dirac".to_string());
            }
        }
        let tokens = self.read_modification_tokens()?;
        for preset in presets {
            let slot = preset.slot;
            let restored = restored_token(self.profile(), preset).map_err(protocol_error)?;
            if restored.is_some() && restored != tokens.get(&slot).copied() {
                mismatches.push(format!("preset {slot} token"));
            }
            if let Some(found) = self.read_stored_preset(slot, true)? {
                let wanted = self.shadow_after(preset)?;
                let differences = reading::differences(self.profile(), &wanted, &found);
                let paths = differences.iter();
                mismatches.extend(paths.map(|path| format!("preset {slot} {path}")));
            }
        }
        let reading = self.read_settings(reading::preset_settings(self.profile()), false)?;
        self.assert_connection_current()?;
        mismatches.extend(reading.differences());
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(UsbHidError::Protocol(format!(
                "verification failed: {}",
                mismatches.join("; ")
            )))
        }
    }
}
