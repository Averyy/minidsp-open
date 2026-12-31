use crate::client::{ClientError, MiniDspClient, PresetWatch};
use crate::queue::Priority;
use minidsp_protocol::commands::{self, READ_WORDS_MAX};
use minidsp_protocol::device::DeviceProfile;
use minidsp_protocol::device::dsp::FirFilter;
use minidsp_protocol::reading;
use minidsp_protocol::status::ConfigReadback;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub use minidsp_protocol::snapshot::*;

const CAPTURE_ATTEMPTS: u32 = 2;

impl MiniDspClient {
    /// Read a snapshot of every preset. Fails if the preset changed or the
    /// device reconnected both times it was read.
    pub async fn capture_device_snapshot(&self) -> Result<DeviceSnapshot, ClientError> {
        self.refuse_while_measuring(|_| true).await?;
        for _ in 0..CAPTURE_ATTEMPTS {
            let token = self.queue().snapshot_token();
            let snapshot = self.capture_snapshot_once().await?;
            if self.queue().snapshot_token() == token {
                return Ok(snapshot);
            }
        }
        Err(ClientError::Conflict(
            "the device changed preset or reconnected while the snapshot was read; try again"
                .into(),
        ))
    }

    async fn capture_snapshot_once(&self) -> Result<DeviceSnapshot, ClientError> {
        self.refresh_modification_tokens().await?;
        let mut stored = self.stored_presets().await?;
        let are_stored = !stored.is_empty();
        let (active_config, contents) = self.read_device(reading::preset_settings).await?;
        let profile = self.profile();
        let info = self.device_info();
        let shadow_state = self.export_shadow_state().await;
        let token_map = &shadow_state.preset_tokens;
        let trusted = &shadow_state.trusted_snapshot_presets;
        let invalidated = self.invalidated_snapshot_presets.lock().await.clone();
        let mut official =
            load_official_presets(profile, &info.product_name, info.version.serial, token_map);
        let used_official = !official.is_empty();

        let active_preset = active_config.master_status.preset;
        let issues: Vec<String> = match &active_config.readback {
            Some(report) => report
                .fields
                .iter()
                .filter_map(|field| {
                    let error = field.error.as_ref()?;
                    Some(format!("active config {}: {error}", field.path))
                })
                .collect(),
            None => vec!["active config readback provenance missing".into()],
        };

        let mut presets = Vec::with_capacity(profile.presets as usize);
        for slot in 0..profile.presets {
            let token = token_map.get(&slot).copied();
            let source = if self.unfinished().is_in_pieces(slot) {
                PresetSource::unavailable("a program hasn't finished writing this preset")
            } else if let Some(contents) = stored.remove(&slot) {
                PresetSource::from_live(profile, contents, Vec::new())
            } else if invalidated.contains(&slot) {
                PresetSource::unavailable(
                    "preset contents changed or reload outcome is uncertain; cached/token-derived source is not trusted",
                )
            } else if trusted.contains(&slot) {
                match shadow_state.presets.get(&slot) {
                    // Imports by older versions lack some values that the
                    // token-matched setting file still holds.
                    Some(shadow) => match official.remove(&slot) {
                        Some(mut merged) => {
                            merged.peq.extend(shadow.peq.clone());
                            merged.selector.extend(shadow.selector.clone());
                            merged.scalar.extend(shadow.scalar.clone());
                            merged.fir_blocks.extend(shadow.fir_blocks.clone());
                            PresetSource::from_shadow(profile, &merged)
                        }
                        None => PresetSource::from_shadow(profile, shadow),
                    },
                    None => PresetSource::unavailable(format!(
                        "preset {slot} is marked trusted but no controller snapshot is cached"
                    )),
                }
            } else if token.is_some_and(is_reset_token) {
                PresetSource::from_default_image(profile)
            } else if let Some(shadow) = official.remove(&slot) {
                PresetSource::from_official_xml(profile, shadow)
            } else if slot == active_preset {
                let shadow = self.with_live_firs(contents.clone()).await?;
                let issues = active_config.readback.as_ref();
                let issues = issues.map_or_else(Vec::new, ConfigReadback::issues);
                PresetSource::from_live(profile, shadow, issues)
            } else {
                PresetSource::unavailable(
                    "no token-matched official XML or default-image source for this preset",
                )
            };
            presets.push(source.into_preset(slot, token));
        }

        let mut notes = Vec::new();
        if used_official {
            notes.push(
                "Token-matched official Device Console setting files were used where available."
                    .to_string(),
            );
        }
        if are_stored {
            notes.push("The presets were read from the device's own memory.".to_string());
        } else if !trusted.is_empty() {
            notes.push(
                "Trusted preset snapshots came from prior snapshot learn/import/restore on this controller.".to_string(),
            );
        }
        if !are_stored && token_map.values().any(|&token| is_reset_token(token)) {
            notes.push(
                "Presets carrying the recovery token were exported from the bundled default preset image."
                    .to_string(),
            );
        }
        // A switch made on the device itself only shows in a status read.
        self.get_master_status().await?;

        Ok(DeviceSnapshot::assemble(
            SnapshotTool {
                name: "minidsp-open".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                git_commit: option_env!("MINIDSP_OPEN_GIT_COMMIT").map(str::to_string),
            },
            SnapshotDevice {
                serial: info.version.serial,
                hw_id: info.version.hw_id,
                dsp_version: info.version.dsp_version,
                fw_major: info.version.fw_major,
                fw_minor: info.version.fw_minor,
                product_name: info.product_name,
                preset_count: profile.presets,
            },
            snapshot_transport(self.transport_url()),
            SnapshotMasterState {
                active_preset,
                source: active_config.master_status.source,
                volume: active_config.master_status.volume,
                mute: active_config.master_status.mute,
                dirac: active_config.master_status.dirac,
            },
            presets,
            issues,
            notes,
        ))
    }

    /// The presets as the device has them stored; none if they can't be read.
    async fn stored_presets(&self) -> Result<HashMap<u8, PresetShadowState>, ClientError> {
        let mut presets = HashMap::new();
        for slot in 0..self.profile().presets {
            let _transition = self.state_transition_lock.lock().await;
            presets.extend(
                self.read_stored_preset(slot, true)
                    .await?
                    .map(|preset| (slot, preset)),
            );
        }
        Ok(presets)
    }

    /// `shadow` with the coefficients of its FIR filters, read from the device.
    async fn with_live_firs(
        &self,
        mut shadow: PresetShadowState,
    ) -> Result<PresetShadowState, ClientError> {
        for fir in snapshot_addresses(self.profile()).fir {
            if let Some(coefficients) = self.read_live_fir(&shadow, fir).await? {
                shadow.fir_blocks.insert(fir.data_start, coefficients);
            }
        }
        Ok(shadow)
    }

    async fn read_live_fir(
        &self,
        shadow: &PresetShadowState,
        fir: FirFilter,
    ) -> Result<Option<Vec<f32>>, ClientError> {
        let taps = shadow.selector.get(&fir.taps_count).copied().unwrap_or(0);
        if taps == 0 || taps > fir.max_taps {
            return Ok(None);
        }
        let taps = usize::from(taps);
        let mut coefficients = Vec::with_capacity(taps);
        while coefficients.len() < taps {
            let addr = fir.data_start + coefficients.len() as u16;
            let chunk = (taps - coefficients.len()).min(usize::from(READ_WORDS_MAX));
            let values = self.read_floats(addr, chunk as u8).await?;
            if values.len() != chunk {
                return Err(ClientError::Protocol(format!(
                    "short FIR read at data_start {addr}: expected {chunk} floats, got {}",
                    values.len()
                )));
            }
            coefficients.extend(values);
        }
        Ok(Some(coefficients))
    }

    /// Load every preset and keep what the device reports, unless its stored
    /// presets can be read. Only a complete read becomes trusted, and an incomplete
    /// one never replaces a trusted preset.
    pub async fn learn_device_snapshot(&self) -> Result<DeviceSnapshot, ClientError> {
        self.refuse_while_measuring(|_| true).await?;
        if self.reads_stored_presets().await? {
            return self.capture_device_snapshot().await;
        }
        let original_preset = self.get_master_status().await?.preset;
        self.refresh_modification_tokens().await?;
        for slot in 0..self.profile().presets {
            self.refuse_to_load(slot).await?;
        }

        let learn_result = async {
            for slot in 0..self.profile().presets {
                self.set_config_with_mode(slot, commands::PRESET_CHANGE_RELOAD_SAME_SLOT)
                    .await?;
                let watch = self.watch_reads(slot).await?;
                let (config, contents) = self.read_device(reading::preset_settings).await?;
                let state = self.export_shadow_state().await;
                let shadow = self.with_live_firs(contents).await?;
                watch.unbroken().await?;
                watch.confirm().await?;
                let issues = config.readback.unwrap_or_default().issues();
                let source = PresetSource::from_live(self.profile(), shadow.clone(), issues);
                let trust_live =
                    state.preset_tokens.contains_key(&slot) && source.issues.is_empty();
                if trust_live {
                    self.store_preset_shadow_snapshot(slot, shadow).await;
                    self.mark_snapshot_trusted(slot).await;
                } else if !state.trusted_snapshot_presets.contains(&slot) {
                    self.store_preset_shadow_snapshot(slot, shadow).await;
                }
            }
            Ok::<(), ClientError>(())
        }
        .await;

        let restore_result = self.set_config(original_preset).await;
        match (learn_result, restore_result) {
            (Err(err), _) => Err(err),
            (Ok(()), Err(err)) => Err(err),
            (Ok(()), Ok(_)) => self.capture_device_snapshot().await,
        }
    }

    /// Rewrite every preset and the master state from `snapshot`.
    ///
    /// The master mute is on throughout. It is released only if the snapshot
    /// is unmuted and every write and check succeeded; otherwise the device
    /// stays muted.
    ///
    /// Checked against the device afterwards: preset, source, volume, mute,
    /// the Dirac switch, the modification tokens, and every setting of every
    /// preset. On a model whose stored presets can't be read, only what the
    /// device reports of the active one; see [`minidsp_protocol::reading`].
    /// There only the acknowledgement of each write vouches for the rest.
    pub async fn restore_device_snapshot(
        &self,
        snapshot: &DeviceSnapshot,
    ) -> Result<(), ClientError> {
        let target = TargetDevice {
            serial: self.serial(),
            hw_id: self.hw_id().hw_id,
            dsp_version: self.dsp_version(),
        };
        validate(self.profile(), &target, snapshot)?;
        let master = MasterSettings::of(self.profile(), &snapshot.master)?;
        let mut presets = snapshot.presets.clone();
        presets.sort_by_key(|preset| preset.slot);
        let slots: Vec<u8> = presets.iter().map(|preset| preset.slot).collect();
        self.refuse_while_program_sends()?;
        self.prepare_presets(&slots).await?;
        self.write_presets(&presets, &master, "snapshot restore")
            .await
    }

    /// Copy the active preset to all others, setting by setting.
    pub(crate) async fn copy_active_preset(&self) -> Result<(), ClientError> {
        self.refuse_while_measuring(|_| true).await?;
        let active = self.get_master_status().await?.preset;
        let others: Vec<u8> = (0..self.profile().presets)
            .filter(|&preset| preset != active)
            .collect();
        self.prepare_presets(&others).await?;
        let backup = self.capture_device_snapshot().await?;
        let (copies, master) = backup.copies_of_active_preset()?;
        self.write_presets(&copies, &master, "preset copy").await
    }

    async fn write_presets(
        &self,
        presets: &[PresetSnapshot],
        master: &MasterSettings,
        what: &str,
    ) -> Result<(), ClientError> {
        self.set_mute(true).await?;
        let result = async {
            for preset in presets {
                self.restore_preset_snapshot(preset).await?;
            }
            self.restore_master_state(master).await?;
            self.verify_restore(presets, master).await?;
            if !master.mute {
                self.set_mute(false).await?;
            }
            Ok::<(), ClientError>(())
        }
        .await;

        match result {
            Ok(()) => Ok(()),
            Err(err) => {
                let outcome = match self.set_mute(true).await {
                    Ok(()) => format!("{what} failed, the device stays muted"),
                    Err(mute) => {
                        format!("{what} failed, and the device could not be muted ({mute})")
                    }
                };
                Err(ClientError::Stopped(outcome, err.into()))
            }
        }
    }

    pub(crate) async fn restore_preset_snapshot(
        &self,
        preset: &PresetSnapshot,
    ) -> Result<(), ClientError> {
        let _state_transition_guard = self.state_transition_lock.lock().await;
        let shadow = restored_shadow(self.profile(), preset).ok_or_else(|| {
            ClientError::Protocol(format!(
                "preset {} has no restorable shadow payload",
                preset.slot
            ))
        })?;

        // A bulk payload replacement changes continuity even when selecting
        // the already-active slot is a no-op. Revoke before any attempted
        // mutation, and retain revocation if the restore fails partway.
        self.queue().invalidate_snapshot_context();
        self.set_config_with_mode_locked(preset.slot, commands::PRESET_CHANGE_WITHOUT_RESET)
            .await?;
        self.renew_token_of(preset.slot).await?;
        self.revoke_snapshot_trust(preset.slot).await;
        if let Err(err) = self.write_preset_contents(preset).await {
            if !matches!(err, ClientError::Protocol(_)) {
                self.revoke_all_snapshot_trust().await;
            }
            return Err(err);
        }
        self.end_measurement_if(|slot| slot == preset.slot).await;
        if let Some(token) = restored_token(self.profile(), preset)? {
            self.write_preset_token_exact(preset.slot, token).await?;
        }
        self.store_preset_shadow_snapshot(preset.slot, shadow).await;
        self.mark_snapshot_trusted(preset.slot).await;
        Ok(())
    }

    async fn write_preset_contents(&self, preset: &PresetSnapshot) -> Result<(), ClientError> {
        let mut watch = self.watch_preset_locked(Some(preset.slot)).await?;
        let stored = self.read_stored_preset(preset.slot, true).await?;
        for op in restore_plan(self.profile(), preset, stored.as_ref()) {
            if let Err(err) = self.apply_restore_op(&mut watch, op).await {
                return Err(watch.reason_for(err).await);
            }
            watch.unbroken().await?;
        }
        watch.confirm().await
    }

    async fn apply_restore_op(
        &self,
        watch: &mut PresetWatch<'_>,
        op: RestoreOp<'_>,
    ) -> Result<(), ClientError> {
        match op {
            RestoreOp::Gain { addr, db } => self.set_channel_gain(addr, db, true).await,
            RestoreOp::Delay { addr, samples } => {
                self.set_channel_delay_samples(addr, samples, true).await
            }
            RestoreOp::Polarity { addr, inverted } => self.set_invert(addr, inverted).await,
            RestoreOp::Biquad { addr, coeffs } => self.write_biquad(addr, &coeffs).await,
            RestoreOp::FilterBypass { addr, bypass } => self.bypass_filter(addr, bypass).await,
            RestoreOp::FirLoad { fir, coeffs } => watch.load_fir_coefficients(fir, coeffs).await,
            RestoreOp::StatusBypass { addr, bypass } => self.set_status_bypass(addr, bypass).await,
            RestoreOp::Param { addr, value } => self.set_compressor_value(addr, value).await,
            RestoreOp::Route { addr, enabled } => self.set_route_enabled(addr, enabled, true).await,
            RestoreOp::Mute { addr, muted } => self.set_channel_mute(addr, muted).await,
        }
    }

    async fn restore_master_state(&self, master: &MasterSettings) -> Result<(), ClientError> {
        self.set_config_with_mode(master.preset, commands::PRESET_CHANGE_RELOAD_SAME_SLOT)
            .await?;
        if let Some(source) = master.source {
            self.set_source(source).await?;
        }
        if let Some(volume) = master.volume {
            self.set_volume_db(volume).await?;
        }
        if let Some(dirac) = master.dirac {
            self.set_dirac_bypass(!dirac).await?;
        }
        Ok(())
    }

    /// Compare what the device reports with what was written, with the master mute
    /// still on.
    async fn verify_restore(
        &self,
        presets: &[PresetSnapshot],
        wanted: &MasterSettings,
    ) -> Result<(), ClientError> {
        let mut mismatches = Vec::new();
        let master = self.get_master_status().await?;
        if master.preset != wanted.preset {
            mismatches.push("active preset".to_string());
        }
        if wanted.source.is_some_and(|source| source != master.source) {
            mismatches.push("source".to_string());
        }
        // The maximum volume, here or behind a bridge, may make it quieter.
        if let Some(volume) = wanted.volume {
            let volume = minidsp_protocol::settings::volume_to_raw(volume).unwrap_or(u8::MAX);
            let volume = self.volume_settings().read().await.clamp_raw(volume);
            let bridged = !self.transport_url().starts_with("usb:");
            if master.volume != volume && !(bridged && master.volume > volume) {
                mismatches.push("volume".to_string());
            }
        }
        if !master.is_muted() {
            mismatches.push("master mute".to_string());
        }
        if self.is_silent().await? {
            mismatches.push("the signal processor doesn't run".to_string());
        }
        if wanted.dirac.is_some() && self.dirac_enabled(Priority::Normal).await? != wanted.dirac {
            mismatches.push("dirac".to_string());
        }
        self.refresh_modification_tokens().await?;
        let tokens = self.export_shadow_state().await.preset_tokens;
        for preset in presets {
            let slot = preset.slot;
            if let Some(token) = restored_token(self.profile(), preset)?
                && tokens.get(&slot) != Some(&token)
            {
                mismatches.push(format!("preset {slot} token"));
            }
            if let Some(found) = self.read_stored_preset(slot, true).await?
                && let Some(wanted) = restored_shadow(self.profile(), preset)
            {
                let differences = reading::differences(self.profile(), &wanted, &found);
                mismatches.extend(
                    differences
                        .iter()
                        .map(|path| format!("preset {slot} {path}")),
                );
            }
        }
        let reading = self
            .read_settings(reading::preset_settings(self.profile()), false)
            .await;
        mismatches.extend(reading.differences());
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(ClientError::Protocol(format!(
                "verification failed: {}",
                mismatches.join("; ")
            )))
        }
    }
}

fn snapshot_transport(transport_url: &str) -> SnapshotTransport {
    let kind = if transport_url.starts_with("tcp://") {
        "tcp"
    } else if transport_url.starts_with("ws://") || transport_url.starts_with("http://") {
        "bridge"
    } else if transport_url.starts_with("usb://") || transport_url.starts_with("usb:") {
        "usb"
    } else {
        "unknown"
    };

    SnapshotTransport {
        kind: kind.to_string(),
        target: transport_url.to_string(),
    }
}

/// The presets in the official Device Console's setting files whose
/// modification token matches `tokens`, FIR blocks included. All come from
/// the one directory that fits this unit best.
pub fn load_official_presets(
    profile: &DeviceProfile,
    product_name: &str,
    serial: u32,
    tokens: &HashMap<u8, [u8; 4]>,
) -> HashMap<u8, PresetShadowState> {
    if tokens.is_empty() {
        return HashMap::new();
    }
    let Some(root) = official_app_settings_root() else {
        return HashMap::new();
    };

    let addresses = snapshot_addresses(profile);
    let mut xml_files = Vec::new();
    collect_setting_xml_files(&root, &mut xml_files);

    let product_slug = official_product_slug(product_name);
    let serial_text = serial.to_string();
    let serial_suffix = if serial_text.len() > 5 {
        &serial_text[serial_text.len() - 5..]
    } else {
        &serial_text
    };

    let mut by_dir: HashMap<PathBuf, Vec<(u8, PresetShadowState)>> = HashMap::new();
    let mut scores: HashMap<PathBuf, usize> = HashMap::new();

    for path in xml_files {
        let Some(slot) = official_setting_slot(&path) else {
            continue;
        };
        let Some(token) = tokens.get(&slot).copied() else {
            continue;
        };
        let Some((timestamp, parsed)) =
            parse_official_setting_xml(&path, &addresses, profile.dsp_version)
        else {
            continue;
        };
        if timestamp.to_be_bytes() != token {
            continue;
        }
        let Some(dir) = path.parent().map(Path::to_path_buf) else {
            continue;
        };
        by_dir.entry(dir.clone()).or_default().push((slot, parsed));

        let score = scores.entry(dir.clone()).or_default();
        *score += 100;
        let path_text = dir.to_string_lossy().to_ascii_lowercase();
        if !product_slug.is_empty() && path_text.contains(&product_slug) {
            *score += 10;
        }
        if path_text.contains(&format!("sn{}", serial_text)) {
            *score += 10;
        } else if path_text.contains(&format!("sn{}", serial_suffix)) {
            *score += 5;
        }
    }

    let Some((dir, presets)) = by_dir
        .into_iter()
        .max_by_key(|(dir, presets)| (scores.get(dir).copied().unwrap_or(0), presets.len()))
    else {
        return HashMap::new();
    };

    tracing::debug!(
        "using official Device Console preset files at {} for serial {serial}",
        dir.display()
    );
    presets.into_iter().collect()
}

fn official_app_settings_root() -> Option<PathBuf> {
    let mut path = PathBuf::from(std::env::var_os("HOME")?);
    path.push("Documents");
    path.push("miniDSP");
    path.push("MiniDSP Device Console");
    path.exists().then_some(path)
}

fn collect_setting_xml_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_setting_xml_files(&path, files);
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with("setting") && name.ends_with(".xml") {
            files.push(path);
        }
    }
}

fn official_product_slug(product_name: &str) -> String {
    product_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn official_setting_slot(path: &Path) -> Option<u8> {
    let name = path.file_name()?.to_str()?;
    let digits = name
        .strip_prefix("setting")?
        .strip_suffix(".xml")?
        .parse::<u8>()
        .ok()?;
    digits.checked_sub(1)
}

fn parse_official_setting_xml(
    path: &Path,
    addresses: &SnapshotAddresses,
    expected_dsp_version: u8,
) -> Option<(u32, PresetShadowState)> {
    let content = fs::read_to_string(path).ok()?;

    enum Bucket {
        Selector,
        Scalar,
        Filter,
        Fir,
        Ignore,
    }

    let mut timestamp = None;
    let mut dsp_version = None;
    let mut current_addr: Option<u16> = None;
    let mut current_bucket = Bucket::Ignore;
    let mut current_filter_bypass: Option<bool> = None;
    let mut current_filter_sections: Vec<[f32; 5]> = Vec::new();
    let mut current_fir = Vec::new();
    let mut selector = HashMap::new();
    let mut scalar = HashMap::new();
    let mut peq = HashMap::new();
    let mut fir_blocks = HashMap::new();

    for line in content.lines() {
        let line = line.trim();
        if let Some(text) = extract_simple_tag_text(line, "timestamp") {
            timestamp = text.parse::<u32>().ok();
            continue;
        }
        if let Some(text) = extract_simple_tag_text(line, "dspversion") {
            dsp_version = text.parse::<u8>().ok();
            continue;
        }
        if line.starts_with("<item ") {
            let addr = extract_item_addr(line)?;
            current_addr = Some(addr);
            current_bucket = if addresses.selector.contains(&addr) {
                Bucket::Selector
            } else if addresses.scalar.contains(&addr) {
                Bucket::Scalar
            } else {
                Bucket::Ignore
            };
            continue;
        }
        if line.starts_with("<filter ") {
            current_addr = Some(extract_item_addr(line)?);
            current_bucket = Bucket::Filter;
            current_filter_bypass = None;
            current_filter_sections.clear();
            continue;
        }
        if line.starts_with("<fir ") {
            current_addr = Some(extract_item_addr(line)?);
            current_bucket = Bucket::Fir;
            current_fir.clear();
            continue;
        }

        match current_bucket {
            Bucket::Filter => {
                if let Some(text) = extract_simple_tag_text(line, "bypass") {
                    current_filter_bypass = text.parse::<u8>().ok().map(|v| v != 0);
                    continue;
                }
                if let Some(text) = extract_simple_tag_text(line, "hex") {
                    current_filter_sections = parse_filter_hex_sections(text).unwrap_or_default();
                    continue;
                }
                if line.starts_with("</filter>") {
                    if let Some(addr) = current_addr {
                        for (section, coeffs) in current_filter_sections.drain(..).enumerate() {
                            peq.insert(
                                addr + section as u16 * 5,
                                CachedPeqShadow {
                                    coeffs,
                                    bypass: current_filter_bypass.unwrap_or(false),
                                },
                            );
                        }
                    }
                    current_addr = None;
                    current_bucket = Bucket::Ignore;
                    current_filter_bypass = None;
                }
                continue;
            }
            Bucket::Fir => {
                if let Some(text) = extract_tag_text_with_attrs(line, "subpara") {
                    current_fir.extend(parse_fir_coeff_row(text)?);
                    continue;
                }
                if line.starts_with("</fir>") {
                    if let Some(addr) = current_addr {
                        fir_blocks.insert(addr, current_fir.clone());
                    }
                    current_addr = None;
                    current_bucket = Bucket::Ignore;
                    current_fir.clear();
                }
                continue;
            }
            Bucket::Selector | Bucket::Scalar | Bucket::Ignore => {}
        }

        if let Some(hex) = extract_simple_tag_text(line, "hex") {
            let addr = current_addr?;
            let value = u32::from_str_radix(hex, 16).ok()?;
            match current_bucket {
                Bucket::Selector => {
                    selector.insert(addr, value as u16);
                }
                Bucket::Scalar => {
                    scalar.insert(addr, value);
                }
                Bucket::Filter | Bucket::Fir | Bucket::Ignore => {}
            }
            continue;
        }
        if line.starts_with("</item>") {
            current_addr = None;
            current_bucket = Bucket::Ignore;
        }
    }

    if dsp_version? != expected_dsp_version {
        return None;
    }

    Some((
        timestamp?,
        PresetShadowState {
            peq,
            selector,
            scalar,
            fir_blocks,
        },
    ))
}

fn extract_simple_tag_text<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = line.find(&open)? + open.len();
    let end = line[start..].find(&close)? + start;
    Some(&line[start..end])
}

fn extract_tag_text_with_attrs<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let start = line.find(&open)?;
    let content_start = line[start..].find('>')? + start + 1;
    let close = format!("</{tag}>");
    let content_end = line[content_start..].find(&close)? + content_start;
    Some(&line[content_start..content_end])
}

fn extract_item_addr(line: &str) -> Option<u16> {
    let start = line.find("addr=\"")? + 6;
    let end = line[start..].find('"')? + start;
    line[start..end].parse::<u16>().ok()
}

/// A PEQ filter holds one biquad, a crossover filter four in a row.
fn parse_filter_hex_sections(text: &str) -> Option<Vec<[f32; 5]>> {
    let words = parse_fir_coeff_row(text)?;
    let (sections, rest) = words.as_chunks::<5>();
    rest.is_empty().then(|| sections.to_vec())
}

fn parse_fir_coeff_row(text: &str) -> Option<Vec<f32>> {
    let mut row = Vec::new();
    for word in text.split(',') {
        let bits = u32::from_str_radix(word.trim(), 16).ok()?;
        row.push(f32::from_bits(bits));
    }
    Some(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use minidsp_protocol::device::probe;

    #[test]
    fn parse_official_setting_xml_extracts_shadow_and_fir() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/official-setting-2x4hd-factory-reset.xml");
        let profile = probe::identify(10, 100);
        let addresses = snapshot_addresses(&profile);
        let (timestamp, parsed) =
            parse_official_setting_xml(&path, &addresses, 100).expect("parse xml");

        assert_eq!(timestamp, 0xfacc_93dd);
        assert_eq!(parsed.selector.get(&6), Some(&2));
        assert_eq!(parsed.scalar.get(&40), Some(&(-30.0f32).to_bits()));
        assert_eq!(
            parsed.fir_blocks.get(&85).map(|coeffs| coeffs[0]),
            Some(1.0),
            "FIR_3_0 first tap should decode"
        );
        assert!(parsed.peq.contains_key(&8280), "PEQ_1_1 should be present");
        assert!(
            parsed.peq.contains_key(&8595),
            "all four sections of BPF_3_1 should be present"
        );
        assert_eq!(
            PresetSource::from_official_xml(&profile, parsed).issues,
            Vec::<String>::new()
        );
    }
}
