use crate::device::{restore_on_reattach, DeviceState, PendingRestore};
use crate::http::{DEVICE_BUSY, OPERATION_WAIT};
use crate::usb_hid::UsbHidError;
use log::{info, warn};
use minidsp_protocol::commands;
use minidsp_protocol::device::dsp::FirFilter;
pub use minidsp_protocol::snapshot::DeviceSnapshot;
use minidsp_protocol::snapshot::{
    hex_token, parse_hex_token, restore_plan, selectors_missing_from_config,
    shadow_from_device_config, snapshot_addresses, source_index, validate, PresetShadowState,
    PresetSnapshot, PresetSource, RestoreOp, SnapshotDevice, SnapshotError, SnapshotMasterState,
    SnapshotTool, SnapshotTransport, TargetDevice, RECOVERY_MODIFICATION_TOKEN,
};
use std::sync::Arc;
use std::time::Duration;

pub const MAX_BODY: usize = 512 * 1024;

// Bus reset to protocol-ready takes about 22 s on a 2x4 HD.
pub const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);

const FIR_READ_CHUNK: usize = 14;
const CAPTURE_ATTEMPTS: usize = 2;

pub struct Reply {
    pub status: u16,
    pub body: String,
}

pub struct RestoreInterrupted {
    pub next: usize,
    pub error: UsbHidError,
}

pub fn export(dev: &DeviceState) -> Reply {
    match dev.capture_device_snapshot() {
        Ok(snapshot) => strictness_reply(&snapshot),
        Err(error) => device_failure("snapshot export failed", &error),
    }
}

pub fn learn(dev: &DeviceState) -> Reply {
    let learned = dev.learn_device_snapshot();
    if !matches!(&learned, Err(UsbHidError::Protocol(message)) if message == DEVICE_BUSY) {
        persist_if_connected(dev);
    }
    match learned {
        Ok(snapshot) => strictness_reply(&snapshot),
        Err(error) => device_failure("snapshot learn failed", &error),
    }
}

pub fn restore(
    dev: Arc<DeviceState>,
    wait_for_device: impl FnOnce(Arc<DeviceState>) -> Result<Arc<DeviceState>, String>,
    body: &[u8],
) -> Reply {
    let Ok(mut snapshot) = serde_json::from_slice::<DeviceSnapshot>(body) else {
        return error_reply(400, "invalid snapshot JSON");
    };
    snapshot.master.volume = crate::settings::SETTINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clamp_db(snapshot.master.volume);
    if let Err(error) = dev.validate_restore(&snapshot) {
        let status = match error {
            SnapshotError::Incomplete => 409,
            SnapshotError::Invalid(_) => 400,
        };
        return error_reply(status, &format!("snapshot restore failed: {error}"));
    }
    let dev = match restore_surviving_stall(dev, wait_for_device, &snapshot) {
        Ok(dev) => dev,
        Err(error) => return error,
    };
    drop(snapshot);
    dev.persist_peq_shadow();
    match dev.capture_device_snapshot() {
        Ok(verified) => snapshot_reply(200, &verified),
        Err(error) => device_failure("snapshot verification export failed", &error),
    }
}

fn restore_surviving_stall(
    mut dev: Arc<DeviceState>,
    wait_for_device: impl FnOnce(Arc<DeviceState>) -> Result<Arc<DeviceState>, String>,
    snapshot: &DeviceSnapshot,
) -> Result<Arc<DeviceState>, Reply> {
    const FAILED: &str = "snapshot restore failed, the device stays muted";
    let serial = dev.serial();
    let keep_muted = || {
        restore_on_reattach(
            serial,
            PendingRestore {
                mute: Some(true),
                ..Default::default()
            },
        )
    };
    let mut wait_for_device = Some(wait_for_device);
    let mut start = 0;
    loop {
        let stopped = match dev.restore_device_snapshot_from(snapshot, start) {
            Ok(()) => return Ok(dev),
            Err(stopped) => stopped,
        };
        let nothing_written = start == 0 && wait_for_device.is_some();
        if nothing_written
            && matches!(&stopped.error, UsbHidError::Protocol(message) if message == DEVICE_BUSY)
        {
            return Err(error_reply(409, DEVICE_BUSY));
        }
        let lost = matches!(
            stopped.error,
            UsbHidError::Timeout | UsbHidError::Disconnected
        );
        let Some(wait) = wait_for_device.take().filter(|_| lost) else {
            if dev.set_mute(true).is_err() {
                keep_muted();
            }
            persist_if_connected(&dev);
            return Err(error_reply(500, &format!("{FAILED}: {}", stopped.error)));
        };
        warn!(
            "snapshot restore stopped at preset {} of {} ({}); resuming when the MiniDSP answers",
            stopped.next,
            snapshot.presets.len(),
            stopped.error
        );
        if dev.assert_connection_current().is_err() {
            dev = wait(dev).map_err(|error| {
                keep_muted();
                error_reply(500, &format!("{FAILED}: {error}"))
            })?;
        }
        start = stopped.next;
    }
}

fn persist_if_connected(dev: &DeviceState) {
    if dev.assert_connection_current().is_ok() {
        dev.persist_peq_shadow();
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
        _ => error_reply(500, &format!("{context}: {error}")),
    }
}

fn busy() -> UsbHidError {
    UsbHidError::Protocol(DEVICE_BUSY.into())
}

fn protocol_error(error: SnapshotError) -> UsbHidError {
    UsbHidError::Protocol(error.to_string())
}

fn recorded_shadow(preset: &PresetSnapshot) -> Result<PresetShadowState, UsbHidError> {
    let mut shadow = preset.shadow.clone().ok_or_else(|| {
        UsbHidError::Protocol(format!(
            "preset {} has no restorable shadow payload",
            preset.slot
        ))
    })?;
    shadow.fir_blocks = preset
        .fir_blocks
        .iter()
        .map(|block| (block.data_start, block.coefficients.clone()))
        .collect();
    Ok(shadow)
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
        self.learn_device_snapshot_locked()
    }

    pub fn restore_device_snapshot_from(
        &self,
        snapshot: &DeviceSnapshot,
        start: usize,
    ) -> Result<(), RestoreInterrupted> {
        let _guard = self
            .begin_operation_with_wait(OPERATION_WAIT)
            .ok_or_else(|| RestoreInterrupted {
                next: start,
                error: busy(),
            })?;
        self.restore_device_snapshot_locked(snapshot, start)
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
        let config = self.read_device_config()?;
        let profile = self.profile();
        let tokens = self.read_modification_tokens()?;
        let mut shadows = self.export_shadow_snapshots();
        let trusted = self.trusted_snapshot_slots();
        let invalidated = self.invalidated_snapshot_slots();
        info!("snapshot export trusted presets: {trusted:?}");

        let master_issues = match &config.readback {
            Some(readback) => readback
                .issues()
                .into_iter()
                .filter(|issue| issue.starts_with("config master_status."))
                .collect(),
            None => vec!["live master config readback provenance is unavailable".into()],
        };

        let presets = (0..profile.presets)
            .map(|slot| {
                let token = tokens.get(&slot).copied();
                let source = if trusted.contains(&slot) {
                    match shadows.remove(&slot) {
                        Some(shadow) => PresetSource::from_shadow(profile, &shadow),
                        None => PresetSource::unavailable(format!(
                            "preset {slot} is marked trusted but no controller shadow is cached"
                        )),
                    }
                } else if token == Some(RECOVERY_MODIFICATION_TOKEN) && !invalidated.contains(&slot)
                {
                    PresetSource::from_default_image(profile)
                } else {
                    PresetSource::unavailable(
                        "no trusted controller snapshot for this preset on the ESP32 target",
                    )
                };
                source.into_preset(slot, token)
            })
            .collect();
        drop(shadows);

        let mut notes = vec![
            "ESP32 snapshot export is controller-shadow-backed and will refuse strict export for presets the board has not learned truthfully.".to_string(),
        ];
        if !trusted.is_empty() {
            notes.push(
                "Trusted preset snapshots came from prior snapshot import/restore, explicit snapshot learning, or device-default rebuilds on this board.".to_string(),
            );
        }

        let master = self.get_master_status()?;
        self.assert_connection_current()?;
        Ok(DeviceSnapshot::assemble(
            profile,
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

    fn live_preset_shadow(&self) -> Result<(PresetShadowState, Vec<String>), UsbHidError> {
        let config = self.read_device_config()?;
        let profile = self.profile();
        let mut issues = match &config.readback {
            Some(readback) => readback.issues(),
            None => vec!["config readback provenance missing".into()],
        };
        let mut shadow = shadow_from_device_config(profile, &config);
        drop(config);
        let known = self.cached_selectors();
        for (path, addr) in selectors_missing_from_config(profile) {
            if profile.has_unreliable_selector_readback {
                if let Some(&value) = known.get(&addr) {
                    shadow.selector.insert(addr, value);
                    continue;
                }
            }
            let value = if path.ends_with(".invert") {
                self.read_channel_invert(addr).map(u16::from)
            } else {
                self.read_dsp_words(addr, 1).and_then(|words| {
                    words
                        .first()
                        .map(|&word| u16::try_from(word).unwrap_or(u16::MAX))
                        .ok_or_else(|| UsbHidError::Protocol("empty read".into()))
                })
            };
            match value {
                Ok(value) => {
                    shadow.selector.insert(addr, value);
                }
                Err(error) => issues.push(format!("{path}: {error}")),
            }
        }
        for fir in snapshot_addresses(profile).fir {
            if let Some(coefficients) = self.read_live_fir(&shadow, fir)? {
                shadow.fir_blocks.insert(fir.data_start, coefficients);
            }
        }
        Ok((shadow, issues))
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
            let chunk = (taps - coefficients.len()).min(FIR_READ_CHUNK);
            let values = self.read_dsp_floats(addr, chunk as u8)?;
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
                self.set_config_with_verify(slot, commands::PRESET_CHANGE_WITHOUT_RESET)?;
                let (shadow, issues) = self.live_preset_shadow()?;
                let source = PresetSource::from_live(profile, shadow.clone(), issues);
                let trust_live = tokens.contains_key(&slot)
                    && !profile.has_unreliable_selector_readback
                    && source.issues.is_empty();
                info!(
                    "snapshot learn slot {slot} trust_live={trust_live} issues={:?}",
                    source.issues
                );
                if trust_live {
                    self.store_preset_shadow_snapshot(slot, shadow);
                    self.mark_snapshot_trusted(slot);
                } else if !self.trusted_snapshot_slots().contains(&slot) {
                    self.store_preset_shadow_snapshot(slot, shadow);
                }
            }
            Ok(())
        })();

        let restore_result =
            self.set_config_with_verify(original_preset, commands::PRESET_CHANGE_WITHOUT_RESET);
        learn_result?;
        restore_result?;
        self.capture_device_snapshot_locked()
    }

    fn restore_device_snapshot_locked(
        &self,
        snapshot: &DeviceSnapshot,
        start: usize,
    ) -> Result<(), RestoreInterrupted> {
        let stopped = |next| move |error| RestoreInterrupted { next, error };
        self.validate_restore(snapshot)
            .map_err(protocol_error)
            .map_err(stopped(start))?;
        self.set_mute(true).map_err(stopped(start))?;

        let mut presets: Vec<&PresetSnapshot> = snapshot.presets.iter().collect();
        presets.sort_by_key(|preset| preset.slot);
        // An earlier connection wrote these, and the MiniDSP acknowledged
        // every write before it stopped answering; this one only records them.
        for preset in presets.iter().take(start) {
            let shadow = recorded_shadow(preset).map_err(stopped(start))?;
            self.store_preset_shadow_snapshot(preset.slot, shadow);
            self.mark_snapshot_trusted(preset.slot);
        }
        for (index, preset) in presets.iter().enumerate().skip(start) {
            self.restore_preset_snapshot(preset)
                .map_err(stopped(index))?;
        }

        let done = presets.len();
        self.restore_master_state(&snapshot.master)
            .map_err(stopped(done))?;
        self.verify_restore(snapshot).map_err(stopped(done))?;
        if !snapshot.master.mute {
            self.set_mute(false).map_err(stopped(done))?;
        }
        Ok(())
    }

    fn restore_preset_snapshot(&self, preset: &PresetSnapshot) -> Result<(), UsbHidError> {
        let shadow = recorded_shadow(preset)?;

        // Selecting the already active slot is a no-op, but the writes below
        // still replace its contents. Invalidate before either, so a partial
        // restore can't keep an earlier mute snapshot or trust.
        self.invalidate_snapshot_context();
        self.set_config_with_verify(preset.slot, commands::PRESET_CHANGE_WITHOUT_RESET)?;
        self.invalidate_snapshot_trust(Some(preset.slot));
        if let Err(error) = self.write_preset_contents(preset) {
            // The last writes may have reached any preset.
            self.invalidate_snapshot_trust(None);
            return Err(error);
        }
        self.end_measurement_if(|slot| slot == preset.slot);
        self.persist_measurement_or_warn();

        if let Some(token) = preset.token.as_deref() {
            self.write_preset_token_exact(
                preset.slot,
                parse_hex_token(token).map_err(protocol_error)?,
            )?;
        }
        self.store_preset_shadow_snapshot(preset.slot, shadow);
        self.mark_snapshot_trusted(preset.slot);
        Ok(())
    }

    /// Fails if the MiniDSP leaves the preset meanwhile, as it does when
    /// someone uses its remote.
    fn write_preset_contents(&self, preset: &PresetSnapshot) -> Result<(), UsbHidError> {
        let left = || {
            UsbHidError::Protocol(format!(
                "the device left preset {} while it was being restored",
                preset.slot
            ))
        };
        let reloads = self.preset_reloads();
        for op in restore_plan(self.profile(), preset) {
            self.apply_restore_op(op)?;
            if self.preset_reloads() != reloads {
                return Err(left());
            }
        }
        let active = self.get_master_status()?.preset;
        if active != preset.slot || self.preset_reloads() != reloads {
            return Err(left());
        }
        Ok(())
    }

    fn apply_restore_op(&self, op: RestoreOp<'_>) -> Result<(), UsbHidError> {
        match op {
            RestoreOp::Gain { addr, db } => self.set_channel_gain_persisted(addr, db),
            RestoreOp::Delay { addr, samples } => {
                self.set_channel_delay_samples_persisted(addr, samples)
            }
            RestoreOp::Polarity { addr, inverted } => self.set_invert(addr, inverted),
            RestoreOp::Biquad { addr, coeffs } => self.write_biquad(addr, &coeffs),
            RestoreOp::FilterBypass { addr, bypass } => self.bypass_filter(addr, bypass),
            RestoreOp::FirLoad { fir, coeffs } => self.load_fir_coefficients(fir, coeffs),
            RestoreOp::FirClear { addr } => {
                self.write_dsp_int_verified(addr, 0, "clear FIR tap count")
            }
            RestoreOp::StatusBypass { addr, bypass } => self.set_status_bypass(addr, bypass),
            RestoreOp::Param { addr, value } => {
                self.write_dsp_verified(addr, value, true, "set compressor")
            }
            RestoreOp::Route {
                input,
                output,
                enabled,
                ..
            } => self.set_routing_enabled(input, output, enabled),
            RestoreOp::Mute { addr, muted } => self.set_channel_mute(addr, muted),
        }
    }

    fn restore_master_state(&self, master: &SnapshotMasterState) -> Result<(), UsbHidError> {
        self.set_config_with_verify(master.active_preset, commands::PRESET_CHANGE_WITHOUT_RESET)?;
        let source = source_index(self.profile(), &master.source).map_err(protocol_error)?;
        self.set_source(source)?;
        self.set_volume_db(master.volume)?;
        if let Some(dirac) = master.dirac {
            self.set_dirac_bypass(!dirac)?;
        }
        Ok(())
    }

    fn verify_restore(&self, snapshot: &DeviceSnapshot) -> Result<(), UsbHidError> {
        let wanted = &snapshot.master;
        let mut mismatches = Vec::new();
        let master = self.get_master_status()?;
        if master.preset != wanted.active_preset {
            mismatches.push("active preset".to_string());
        }
        if master.source != source_index(self.profile(), &wanted.source).map_err(protocol_error)? {
            mismatches.push("source".to_string());
        }
        let volume = crate::settings::SETTINGS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clamp_raw(minidsp_protocol::settings::volume_to_raw(wanted.volume).unwrap_or(u8::MAX));
        if master.volume != volume {
            mismatches.push("volume".to_string());
        }
        if !master.is_muted() {
            mismatches.push("master mute".to_string());
        }
        if let Some(dirac) = wanted.dirac {
            if self.read_dirac_state()? != dirac {
                mismatches.push("dirac".to_string());
            }
        }
        let tokens = self.read_modification_tokens()?;
        for preset in &snapshot.presets {
            let token = tokens.get(&preset.slot).map(|&token| hex_token(token));
            if token != preset.token.as_ref().map(|t| t.to_ascii_lowercase()) {
                mismatches.push(format!("preset {} token", preset.slot));
            }
        }
        if !self.profile().has_unreliable_selector_readback {
            if let Some(preset) = snapshot.preset_by_slot(wanted.active_preset) {
                for op in restore_plan(self.profile(), preset) {
                    if let Some((addr, count)) = op.readback() {
                        if !op.matches(&self.read_dsp_words(addr, count)?) {
                            mismatches.push(format!("value at {addr}"));
                        }
                    }
                }
            }
        }
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(UsbHidError::Protocol(format!(
                "post-restore verification failed: {}",
                mismatches.join("; ")
            )))
        }
    }
}
