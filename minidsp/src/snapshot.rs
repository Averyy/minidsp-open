use crate::client::{ClientError, MiniDspClient};
use minidsp_protocol::commands;
use minidsp_protocol::device::DeviceProfile;
use minidsp_protocol::device::dsp::FirFilter;
use minidsp_protocol::status::DeviceConfig;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub use minidsp_protocol::snapshot::*;

const CAPTURE_ATTEMPTS: u32 = 2;
const FIR_READ_CHUNK: usize = 14;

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
        let active_config = self.read_device_config().await?;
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
            let source = if invalidated.contains(&slot) {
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
            } else if token == Some(RECOVERY_MODIFICATION_TOKEN) {
                PresetSource::from_default_image(profile)
            } else if let Some(shadow) = official.remove(&slot) {
                PresetSource::from_official_xml(profile, shadow)
            } else if slot == active_preset {
                let (shadow, issues) = self
                    .live_preset_shadow(&active_config, &shadow_state.selector)
                    .await?;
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
        if !trusted.is_empty() {
            notes.push(
                "Trusted preset snapshots came from prior snapshot learn/import/restore on this controller.".to_string(),
            );
        }
        if token_map
            .values()
            .any(|token| *token == RECOVERY_MODIFICATION_TOKEN)
        {
            notes.push(
                "Presets carrying the recovery token were exported from the bundled default preset image."
                    .to_string(),
            );
        }
        // A switch made on the device itself only shows in a status read.
        self.get_master_status().await?;

        Ok(DeviceSnapshot::assemble(
            profile,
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

    /// The active preset as the device reports it, and what couldn't be read.
    async fn live_preset_shadow(
        &self,
        config: &DeviceConfig,
        known_selectors: &HashMap<u16, u16>,
    ) -> Result<(PresetShadowState, Vec<String>), ClientError> {
        let profile = self.profile();
        let mut issues = match &config.readback {
            Some(report) => report.issues(),
            None => vec!["config readback provenance missing".into()],
        };
        let mut shadow = shadow_from_device_config(profile, config);
        for (path, addr) in selectors_missing_from_config(profile) {
            if profile.has_unreliable_selector_readback
                && let Some(&value) = known_selectors.get(&addr)
            {
                shadow.selector.insert(addr, value);
                continue;
            }
            match self.read_param_words(addr, 1).await {
                Ok(words) if !words.is_empty() => {
                    let value = u16::try_from(words[0]).unwrap_or(u16::MAX);
                    shadow.selector.insert(addr, value);
                }
                Ok(_) => issues.push(format!("{path}: empty read")),
                Err(err) => issues.push(format!("{path}: {err}")),
            }
        }
        for fir in snapshot_addresses(profile).fir {
            if let Some(coefficients) = self.read_live_fir(&shadow, fir).await? {
                shadow.fir_blocks.insert(fir.data_start, coefficients);
            }
        }
        Ok((shadow, issues))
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
            let chunk = (taps - coefficients.len()).min(FIR_READ_CHUNK);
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

    /// Visit every preset and keep what the device reports. Only a complete
    /// read from a device with reliable readback becomes trusted, and an
    /// unreliable one never replaces a trusted preset.
    pub async fn learn_device_snapshot(&self) -> Result<DeviceSnapshot, ClientError> {
        self.refuse_while_measuring(|_| true).await?;
        let original_preset = self.get_master_status().await?.preset;
        self.refresh_modification_tokens().await?;

        let learn_result = async {
            for slot in 0..self.profile().presets {
                self.set_config(slot).await?;
                let config = self.read_device_config().await?;
                let state = self.export_shadow_state().await;
                let (shadow, issues) = self.live_preset_shadow(&config, &state.selector).await?;
                let source = PresetSource::from_live(self.profile(), shadow.clone(), issues);
                let trust_live = state.preset_tokens.contains_key(&slot)
                    && !self.profile().has_unreliable_selector_readback
                    && source.issues.is_empty();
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
    /// the Dirac switch, the modification tokens, and on profiles with
    /// reliable readback the active preset's values. Not checked: filter
    /// bypass switches and FIR coefficients, the presets that aren't active,
    /// and on a 2x4 HD (and other profiles with
    /// `has_unreliable_selector_readback`) any preset value. There only the
    /// acknowledgement of each write vouches for it.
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

        self.set_mute(true).await?;
        let result = async {
            let mut presets: Vec<&PresetSnapshot> = snapshot.presets.iter().collect();
            presets.sort_by_key(|preset| preset.slot);
            for preset in presets {
                self.restore_preset_snapshot(preset).await?;
            }
            self.restore_master_state(&snapshot.master).await?;
            self.verify_restore(snapshot).await?;
            if !snapshot.master.mute {
                self.set_mute(false).await?;
            }
            Ok::<(), ClientError>(())
        }
        .await;

        match result {
            Ok(()) => Ok(()),
            Err(err) => {
                if let Err(mute_err) = self.set_mute(true).await {
                    tracing::warn!("failed to mute after a failed restore: {mute_err}");
                }
                Err(ClientError::Protocol(format!(
                    "snapshot restore failed, the device stays muted: {err}"
                )))
            }
        }
    }

    pub(crate) async fn restore_preset_snapshot(
        &self,
        preset: &PresetSnapshot,
    ) -> Result<(), ClientError> {
        let _state_transition_guard = self.state_transition_lock.lock().await;
        let shadow = preset.shadow.as_ref().ok_or_else(|| {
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
        self.revoke_snapshot_trust(preset.slot).await;
        if let Err(err) = self.write_preset_contents(preset).await {
            // The last writes may have reached any preset.
            self.revoke_all_snapshot_trust().await;
            return Err(err);
        }
        self.end_measurement_if(|slot| slot == preset.slot).await;
        if let Some(token) = preset.token.as_deref() {
            self.write_preset_token_exact(preset.slot, parse_hex_token(token)?)
                .await?;
        }
        let mut stored_shadow = shadow.clone();
        stored_shadow.fir_blocks = preset
            .fir_blocks
            .iter()
            .map(|block| (block.data_start, block.coefficients.clone()))
            .collect();
        self.store_preset_shadow_snapshot(preset.slot, stored_shadow)
            .await;
        self.mark_snapshot_trusted(preset.slot).await;
        Ok(())
    }

    /// Fails if the device leaves the preset meanwhile, as it does when
    /// someone uses its remote.
    async fn write_preset_contents(&self, preset: &PresetSnapshot) -> Result<(), ClientError> {
        let left = || {
            ClientError::Protocol(format!(
                "the device left preset {} while it was being restored",
                preset.slot
            ))
        };
        let epoch = self.queue().volatile_epoch();
        for op in restore_plan(self.profile(), preset) {
            self.apply_restore_op(op).await?;
            if self.queue().volatile_epoch() != epoch {
                return Err(left());
            }
        }
        let active = self.get_master_status().await?.preset;
        if active != preset.slot || self.queue().volatile_epoch() != epoch {
            return Err(left());
        }
        Ok(())
    }

    async fn apply_restore_op(&self, op: RestoreOp<'_>) -> Result<(), ClientError> {
        match op {
            RestoreOp::Gain { addr, db } => self.set_channel_gain_persisted(addr, db).await,
            RestoreOp::Delay { addr, samples } => {
                self.set_channel_delay_samples_persisted(addr, samples)
                    .await
            }
            RestoreOp::Polarity { addr, inverted } => self.set_invert(addr, inverted).await,
            RestoreOp::Biquad { addr, coeffs } => self.write_biquad(addr, &coeffs).await,
            RestoreOp::FilterBypass { addr, bypass } => self.bypass_filter(addr, bypass).await,
            RestoreOp::FirLoad { fir, coeffs } => {
                self.load_fir_coefficients_locked(fir, coeffs).await
            }
            RestoreOp::FirClear { addr } => {
                if self.profile().has_unreliable_selector_readback {
                    self.write_dsp_int(addr, 0, "set fir tap count").await
                } else {
                    self.write_dsp_int_verified(addr, 0, "set fir tap count")
                        .await
                }
            }
            RestoreOp::StatusBypass { addr, bypass } => self.set_status_bypass(addr, bypass).await,
            RestoreOp::Param { addr, value } => {
                self.write_dsp_verified(addr, value, true, "compressor")
                    .await
            }
            RestoreOp::Route {
                input,
                output,
                enabled,
                ..
            } => self.set_routing_enabled(input, output, enabled).await,
            RestoreOp::Mute { addr, muted } => self.set_channel_mute(addr, muted).await,
        }
    }

    async fn restore_master_state(&self, master: &SnapshotMasterState) -> Result<(), ClientError> {
        self.set_config_with_mode(master.active_preset, commands::PRESET_CHANGE_WITHOUT_RESET)
            .await?;
        self.set_source(source_index(self.profile(), &master.source)?)
            .await?;
        self.set_volume_db(master.volume).await?;
        if let Some(dirac) = master.dirac {
            self.set_dirac_bypass(!dirac).await?;
        }
        Ok(())
    }

    /// Compare what the device reports with `snapshot`, with the master mute
    /// still on.
    async fn verify_restore(&self, snapshot: &DeviceSnapshot) -> Result<(), ClientError> {
        let wanted = &snapshot.master;
        let mut mismatches = Vec::new();
        let master = self.get_master_status().await?;
        if master.preset != wanted.active_preset {
            mismatches.push("active preset".to_string());
        }
        if master.source != source_index(self.profile(), &wanted.source)? {
            mismatches.push("source".to_string());
        }
        // The maximum volume, here or behind a bridge, may make it quieter.
        let volume = minidsp_protocol::settings::volume_to_raw(wanted.volume).unwrap_or(u8::MAX);
        let volume = self.volume_settings().read().await.clamp_raw(volume);
        let bridged = !self.transport_url().starts_with("usb:");
        if master.volume != volume && !(bridged && master.volume > volume) {
            mismatches.push("volume".to_string());
        }
        if !master.is_muted() {
            mismatches.push("master mute".to_string());
        }
        if let Some(dirac) = wanted.dirac {
            let bypass = self.read_flash_full_addr(0xFFE0, 1).await?;
            if bypass.first().map(|&value| value == 0) != Some(dirac) {
                mismatches.push("dirac".to_string());
            }
        }
        self.refresh_modification_tokens().await?;
        let tokens = self.export_shadow_state().await.preset_tokens;
        for preset in &snapshot.presets {
            let token = tokens.get(&preset.slot).map(|&token| hex_token(token));
            if token != preset.token.as_ref().map(|t| t.to_ascii_lowercase()) {
                mismatches.push(format!("preset {} token", preset.slot));
            }
        }
        if !self.profile().has_unreliable_selector_readback
            && let Some(preset) = snapshot.preset_by_slot(wanted.active_preset)
        {
            for op in restore_plan(self.profile(), preset) {
                if let Some((addr, count)) = op.readback()
                    && !op.matches(&self.read_param_words(addr, count).await?)
                {
                    mismatches.push(format!("value at {addr}"));
                }
            }
        }
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(ClientError::Protocol(format!(
                "post-restore verification failed: {}",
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

    let (selector_addrs, scalar_addrs) = official_xml_shadow_addrs(profile);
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
            parse_official_setting_xml(&path, &selector_addrs, &scalar_addrs, profile.dsp_version)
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

fn official_xml_shadow_addrs(profile: &DeviceProfile) -> (HashSet<u16>, HashSet<u16>) {
    let mut selector = HashSet::new();
    let mut scalar = HashSet::new();
    let Some(table) = profile.dsp_table else {
        return (selector, scalar);
    };

    for input in table.inputs {
        if let Some(mute) = input.mute {
            selector.insert(mute);
        }
        if let Some(gain) = input.gain {
            scalar.insert(gain);
        }
        if let Some(polarity) = input.polarity {
            selector.insert(polarity);
        }
        if let Some(fir) = input.fir {
            selector.insert(fir.bypass);
            selector.insert(fir.taps_count);
        }
    }

    for output in table.outputs {
        selector.insert(output.mute);
        scalar.insert(output.gain);
        if let Some(delay) = output.delay {
            scalar.insert(delay);
        }
        if let Some(polarity) = output.polarity {
            selector.insert(polarity);
        }
        if let Some(fir) = output.fir {
            selector.insert(fir.bypass);
            selector.insert(fir.taps_count);
        }
        if let Some(comp) = output.compressor {
            selector.insert(comp.bypass);
            scalar.insert(comp.threshold);
            scalar.insert(comp.gain);
            scalar.insert(comp.ratio);
            scalar.insert(comp.knee);
            scalar.insert(comp.attack);
            scalar.insert(comp.release);
        }
    }

    let routing_cells = table.routing.rows as u16 * table.routing.cols as u16;
    for offset in 0..routing_cells {
        selector.insert(table.routing.status_base + offset);
        scalar.insert(table.routing.gain_base + offset);
        if let Some(polarity_base) = table.routing.polarity_base {
            selector.insert(polarity_base + offset);
        }
    }

    (selector, scalar)
}

fn parse_official_setting_xml(
    path: &Path,
    selector_addrs: &HashSet<u16>,
    scalar_addrs: &HashSet<u16>,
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
            current_bucket = if selector_addrs.contains(&addr) {
                Bucket::Selector
            } else if scalar_addrs.contains(&addr) {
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
        let (selector_addrs, scalar_addrs) = official_xml_shadow_addrs(&profile);
        let (timestamp, parsed) =
            parse_official_setting_xml(&path, &selector_addrs, &scalar_addrs, 100)
                .expect("parse xml");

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
