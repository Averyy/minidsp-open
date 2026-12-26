use super::*;
use minidsp_protocol::shadow::{
    parse_raw_bypass_filter, parse_raw_dsp_write_addr, parse_raw_linked_selector_write,
    parse_raw_selector_write, parse_raw_write_biquad,
};

pub(super) fn ensure_write_batch(
    responses: Vec<Response>,
    context: &str,
) -> Result<(), ClientError> {
    for resp in responses {
        MiniDspClient::ensure_write_response(resp, context)?;
    }
    Ok(())
}

/// The other destinations of a `[0x30][0x80 + count][addr][linked...][word]`
/// write.
fn linked_addresses(payload: &[u8]) -> Vec<u16> {
    match payload {
        [commands::CMD_WRITE_BIQUAD, ctrl, _, _, rest @ ..] if *ctrl > 0x80 => rest
            .as_chunks::<2>()
            .0
            .iter()
            .take(usize::from(ctrl - 0x80))
            .map(|&addr| u16::from_be_bytes(addr))
            .collect(),
        _ => Vec::new(),
    }
}

fn merge_trusted_snapshot(
    mut existing: PresetShadowState,
    captured: PresetShadowState,
) -> PresetShadowState {
    existing.peq.extend(captured.peq);
    existing.selector.extend(captured.selector);
    existing.scalar.extend(captured.scalar);
    existing.fir_blocks.extend(captured.fir_blocks);
    existing
}

pub(super) async fn mirror_raw_command_to_shadow<F>(
    payload: &[u8],
    dialect: &minidsp_protocol::dialect::Dialect,
    peq_shadow: &Arc<Mutex<HashMap<u16, PeqShadow>>>,
    scalar_shadow: &Arc<Mutex<HashMap<u16, u32>>>,
    selector_shadow: &Arc<Mutex<HashMap<u16, u16>>>,
    prefer_scalar_shadow_for_addr: F,
) where
    F: Fn(u16) -> bool,
{
    if let Some((addr, coeffs)) = parse_raw_write_biquad(payload, dialect) {
        let mut shadow = peq_shadow.lock().await;
        if let Some(entry) = shadow.get_mut(&addr) {
            entry.coeffs = coeffs;
        }
        return;
    }

    if let Some((addr, bypass)) = parse_raw_bypass_filter(payload, dialect) {
        let mut shadow = peq_shadow.lock().await;
        if let Some(entry) = shadow.get_mut(&addr) {
            entry.bypass = bypass;
        }
        return;
    }

    if let Some((addr, value)) = parse_raw_selector_write(payload, dialect)
        .or_else(|| parse_raw_linked_selector_write(payload, dialect))
    {
        for addr in std::iter::once(addr).chain(linked_addresses(payload)) {
            if prefer_scalar_shadow_for_addr(addr) {
                scalar_shadow.lock().await.insert(addr, value as u32);
            } else {
                selector_shadow.lock().await.insert(addr, value);
            }
        }
        return;
    }

    if dialect.value_format == ValueFormat::Float32
        && payload.first().copied() == Some(commands::CMD_WRITE_DSP)
        && payload.len() >= 8
    {
        let addr = u16::from_be_bytes([payload[2], payload[3]]);
        let raw = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
        scalar_shadow.lock().await.insert(addr, raw);
    }
}

fn restore_saved_scalars(scalars: &mut HashMap<u16, u32>, volatile: &HashMap<u16, Option<u32>>) {
    for (&addr, saved) in volatile {
        match saved {
            Some(raw) => scalars.insert(addr, *raw),
            None => scalars.remove(&addr),
        };
    }
}

impl MiniDspClient {
    /// Record a scalar the device acknowledged. `saved` is false for a value
    /// that only lives in the device's RAM.
    pub(super) async fn note_scalar_write(&self, addr: u16, raw: u32, saved: bool) {
        let previous = self.scalar_shadow.lock().await.insert(addr, raw);
        let mut volatile = self.volatile_scalars.lock().await;
        if saved {
            volatile.remove(&addr);
        } else {
            volatile.entry(addr).or_insert(previous);
        }
        drop(volatile);
        self.scalar_readback_known.lock().await.insert(addr);
    }

    /// A reload, restart or preset switch brings the saved values back.
    pub(super) async fn forget_volatile_scalars(&self) {
        let volatile = std::mem::take(&mut *self.volatile_scalars.lock().await);
        restore_saved_scalars(&mut *self.scalar_shadow.lock().await, &volatile);
    }

    /// The active preset as saved on the device, without RAM-only values.
    async fn capture_active_shadow(&self) -> PresetShadowState {
        let peq = self
            .peq_shadow
            .lock()
            .await
            .iter()
            .map(|(&addr, entry)| {
                (
                    addr,
                    CachedPeqShadow {
                        coeffs: entry.coeffs,
                        bypass: entry.bypass,
                    },
                )
            })
            .collect();
        let selector = self.selector_shadow.lock().await.clone();
        let mut scalar = self.scalar_shadow.lock().await.clone();
        restore_saved_scalars(&mut scalar, &*self.volatile_scalars.lock().await);
        let fir_blocks = self.fir_shadow.lock().await.clone();
        PresetShadowState {
            peq,
            selector,
            scalar,
            fir_blocks,
        }
    }

    async fn apply_active_shadow_snapshot(&self, snapshot: Option<PresetShadowState>) {
        // Older persisted shadows include seeded identities without provenance.
        self.invalidate_readback_knowledge().await;
        self.volatile_scalars.lock().await.clear();
        {
            let mut peq_shadow = self.peq_shadow.lock().await;
            *peq_shadow = build_peq_shadow(&self.profile);
            if let Some(snapshot) = &snapshot {
                for (&addr, entry) in &snapshot.peq {
                    peq_shadow.insert(
                        addr,
                        PeqShadow {
                            coeffs: entry.coeffs,
                            bypass: entry.bypass,
                        },
                    );
                }
            }
        }
        {
            let mut selector_shadow = self.selector_shadow.lock().await;
            selector_shadow.clear();
            if let Some(snapshot) = &snapshot {
                selector_shadow.extend(
                    snapshot
                        .selector
                        .iter()
                        .map(|(&addr, &value)| (addr, value)),
                );
            }
        }
        {
            let mut scalar_shadow = self.scalar_shadow.lock().await;
            scalar_shadow.clear();
            if let Some(snapshot) = &snapshot {
                scalar_shadow.extend(snapshot.scalar.iter().map(|(&addr, &value)| (addr, value)));
            }
        }
        {
            let mut fir_shadow = self.fir_shadow.lock().await;
            fir_shadow.clear();
            if let Some(snapshot) = &snapshot {
                fir_shadow.extend(
                    snapshot
                        .fir_blocks
                        .iter()
                        .map(|(&addr, coeffs)| (addr, coeffs.clone())),
                );
            }
        }
    }

    /// `sequence` orders status answers whose callers may run out of order: an
    /// older one must not switch the preset back.
    pub(super) async fn update_active_preset(&self, preset: u8, sequence: u64) {
        let mut seen = self.status_sequence.lock().await;
        if sequence < *seen {
            return;
        }
        *seen = sequence;
        let previous = {
            let mut active_preset = self.active_preset.lock().await;
            if *active_preset == Some(preset) {
                return;
            }
            let previous = *active_preset;
            *active_preset = Some(preset);
            previous
        };

        if let Some(previous) = previous {
            self.queue.invalidate_snapshot_context();
            self.forget_volatile_scalars().await;
            let skip_capture = {
                self.skip_trusted_shadow_capture_once
                    .lock()
                    .await
                    .remove(&previous)
            };
            if !skip_capture {
                let snapshot = self.capture_active_shadow().await;
                let trusted = self
                    .trusted_snapshot_presets
                    .lock()
                    .await
                    .contains(&previous);
                let snapshot = if trusted {
                    self.preset_shadows
                        .lock()
                        .await
                        .get(&previous)
                        .cloned()
                        .map(|existing| merge_trusted_snapshot(existing, snapshot.clone()))
                        .unwrap_or(snapshot)
                } else {
                    snapshot
                };
                self.preset_shadows.lock().await.insert(previous, snapshot);
            }
        }

        let snapshot = self.preset_shadows.lock().await.get(&preset).cloned();
        self.apply_active_shadow_snapshot(snapshot).await;
    }

    pub(crate) async fn store_preset_shadow_snapshot(
        &self,
        preset: u8,
        snapshot: PresetShadowState,
    ) {
        self.preset_shadows
            .lock()
            .await
            .insert(preset, snapshot.clone());
        if *self.active_preset.lock().await == Some(preset) {
            self.apply_active_shadow_snapshot(Some(snapshot)).await;
        }
    }

    pub(super) async fn set_preset_token(&self, preset: u8, token: [u8; 4]) {
        self.preset_tokens.lock().await.insert(preset, token);
    }

    pub(crate) async fn mark_snapshot_trusted(&self, preset: u8) {
        self.trusted_snapshot_presets.lock().await.insert(preset);
        self.invalidated_snapshot_presets
            .lock()
            .await
            .remove(&preset);
        if *self.active_preset.lock().await == Some(preset) {
            self.skip_trusted_shadow_capture_once
                .lock()
                .await
                .insert(preset);
        }
    }

    /// The preset's stored contents are uncertain: drop its trust and keep the
    /// token and default-image paths from vouching for it.
    pub(crate) async fn revoke_snapshot_trust(&self, preset: u8) {
        self.trusted_snapshot_presets.lock().await.remove(&preset);
        self.invalidated_snapshot_presets
            .lock()
            .await
            .insert(preset);
    }

    pub async fn revoke_all_snapshot_trust(&self) {
        self.trusted_snapshot_presets.lock().await.clear();
        self.invalidated_snapshot_presets
            .lock()
            .await
            .extend(0..self.profile.presets);
    }

    pub(super) async fn note_preset_mutation(&self) {
        if let Some(preset) = *self.active_preset.lock().await {
            self.skip_trusted_shadow_capture_once
                .lock()
                .await
                .remove(&preset);
        }
    }

    /// Reconnection can replace volatile state without changing the preset number.
    pub(super) async fn synchronize_readback_epoch(&self) -> u64 {
        let mut observed = self.readback_epoch.lock().await;
        let current = self.queue.volatile_epoch();
        // Stored presets survive a reconnect, so snapshot trust stays; only
        // this session's acknowledged-field knowledge is lost.
        if *observed != current {
            self.forget_volatile_scalars().await;
            self.invalidate_readback_knowledge().await;
            *observed = current;
        }
        current
    }

    pub(super) async fn invalidate_active_snapshot_readback(&self) {
        let active = *self.active_preset.lock().await;
        if let Some(preset) = active {
            self.revoke_snapshot_trust(preset).await;
        }
    }

    /// Invalidate acknowledged knowledge before dispatch, including lost-ACK writes.
    pub async fn invalidate_config_readback_for_write(&self, payload: &[u8]) {
        self.synchronize_readback_epoch().await;
        // A same-slot reload/reset can replace state without changing the preset
        // number. Failed responses also leave the prior state uncertain.
        self.invalidate_readback_for_command(payload).await;
        if let Some((addr, _)) = parse_raw_write_biquad(payload, &self.profile.dialect) {
            self.peq_readback_known
                .lock()
                .await
                .entry(addr)
                .or_default()
                .0 = false;
        }
        if let Some((addr, _)) = parse_raw_bypass_filter(payload, &self.profile.dialect) {
            self.peq_readback_known
                .lock()
                .await
                .entry(addr)
                .or_default()
                .1 = false;
        }
        if let Some((addr, _)) = parse_raw_selector_write(payload, &self.profile.dialect)
            .or_else(|| parse_raw_linked_selector_write(payload, &self.profile.dialect))
        {
            self.scalar_readback_known.lock().await.remove(&addr);
            self.selector_readback_known.lock().await.remove(&addr);
        } else if let Some(addr) = parse_raw_dsp_write_addr(payload, &self.profile.dialect) {
            // Any control byte: a RAM-only write (0xA0) is not parsed as a
            // selector write, but it still changes the selector's value.
            self.scalar_readback_known.lock().await.remove(&addr);
            self.selector_readback_known.lock().await.remove(&addr);
        }
        // Linked integer writes can change destinations even if their ACK is lost.
        for addr in linked_addresses(payload) {
            self.scalar_readback_known.lock().await.remove(&addr);
            self.selector_readback_known.lock().await.remove(&addr);
        }
        if let Some(addr) = parse_raw_dsp_write_addr(payload, &self.profile.dialect) {
            for (&base, known) in self.peq_readback_known.lock().await.iter_mut() {
                if minidsp_protocol::shadow::coefficient_span_contains(base, addr) {
                    known.0 = false;
                }
            }
        }
    }

    /// A field write that fails or goes unacknowledged leaves the active
    /// preset's contents uncertain, so its snapshot trust goes with it.
    pub async fn revoke_trust_after_failed_write(&self, payload: &[u8]) {
        if matches!(
            payload.first(),
            Some(&commands::CMD_WRITE_DSP)
                | Some(&commands::CMD_WRITE_BIQUAD)
                | Some(&commands::CMD_BYPASS_FILTER)
                | Some(&commands::CMD_FIR_LOAD_DATA)
        ) {
            self.invalidate_active_snapshot_readback().await;
        }
    }

    /// Mirror the side effects of a successful raw-bridge write into the
    /// client's shadow state so `/config` can reflect raw WS/TCP activity.
    pub async fn mirror_raw_command_if_success(&self, payload: &[u8], raw_response: &[u8]) {
        self.invalidate_config_readback_for_write(payload).await;
        if payload.first() == Some(&commands::CMD_FIR_LOAD_DATA) {
            self.invalidate_active_snapshot_readback().await;
        }
        let parsed =
            commands::parse_response_for_request(payload, raw_response, &self.profile.dialect);
        if matches!(
            parsed,
            Response::Ack | Response::PresetComplete | Response::ResetComplete
        ) {
            if matches!(
                payload.first(),
                Some(&commands::CMD_WRITE_DSP)
                    | Some(&commands::CMD_WRITE_BIQUAD)
                    | Some(&commands::CMD_BYPASS_FILTER)
            ) {
                self.note_preset_mutation().await;
            }
            if payload.first() == Some(&commands::CMD_COPY_PRESET) {
                self.end_replaced_measurement().await;
            }
            if let Some((addr, _)) = parse_raw_write_biquad(payload, &self.profile.dialect) {
                self.peq_readback_known
                    .lock()
                    .await
                    .entry(addr)
                    .or_default()
                    .0 = true;
            }
            if let Some((addr, _)) = parse_raw_bypass_filter(payload, &self.profile.dialect) {
                self.peq_readback_known
                    .lock()
                    .await
                    .entry(addr)
                    .or_default()
                    .1 = true;
                self.keep_out_of_measurement(addr).await;
            }
            if let Some((addr, _)) = parse_raw_selector_write(payload, &self.profile.dialect)
                .or_else(|| parse_raw_linked_selector_write(payload, &self.profile.dialect))
            {
                for addr in std::iter::once(addr).chain(linked_addresses(payload)) {
                    if self.prefers_scalar_shadow_for_addr(addr) {
                        self.volatile_scalars.lock().await.remove(&addr);
                        self.scalar_readback_known.lock().await.insert(addr);
                    } else {
                        self.selector_readback_known.lock().await.insert(addr);
                    }
                }
            } else if self.profile.dialect.value_format == ValueFormat::Float32
                && payload.first().copied() == Some(commands::CMD_WRITE_DSP)
                && payload.len() >= 8
            {
                self.note_scalar_write(
                    u16::from_be_bytes([payload[2], payload[3]]),
                    u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]),
                    payload[1] == 0x80,
                )
                .await;
            }
            mirror_raw_command_to_shadow(
                payload,
                &self.profile.dialect,
                &self.peq_shadow,
                &self.scalar_shadow,
                &self.selector_shadow,
                |addr| self.prefers_scalar_shadow_for_addr(addr),
            )
            .await;
        } else {
            self.revoke_trust_after_failed_write(payload).await;
        }
    }

    pub async fn export_shadow_state(&self) -> DeviceShadowState {
        self.synchronize_readback_epoch().await;
        let active_shadow = self.capture_active_shadow().await;
        let active_preset = *self.active_preset.lock().await;
        let mut presets = self.preset_shadows.lock().await.clone();
        if let Some(active_preset) = active_preset {
            presets.insert(active_preset, active_shadow.clone());
        }
        let preset_tokens = self.preset_tokens.lock().await.clone();
        let trusted_snapshot_presets = self.trusted_snapshot_presets.lock().await.clone();
        DeviceShadowState {
            presets,
            peq: active_shadow.peq,
            selector: active_shadow.selector,
            scalar: active_shadow.scalar,
            preset_tokens,
            trusted_snapshot_presets,
            measurement: self.saved_peq.lock().await.clone(),
        }
    }

    pub async fn apply_shadow_state(&self, state: &DeviceShadowState) {
        let active_preset = *self.active_preset.lock().await;
        let legacy_shadow = (!state.peq.is_empty()
            || !state.selector.is_empty()
            || !state.scalar.is_empty())
        .then(|| PresetShadowState {
            peq: state.peq.clone(),
            selector: state.selector.clone(),
            scalar: state.scalar.clone(),
            fir_blocks: HashMap::new(),
        });

        {
            let mut preset_shadows = self.preset_shadows.lock().await;
            *preset_shadows = state.presets.clone();
            if preset_shadows.is_empty()
                && let Some(active_preset) = active_preset
                && let Some(legacy_shadow) = legacy_shadow.clone()
            {
                preset_shadows.insert(active_preset, legacy_shadow);
            }
        }
        {
            let mut preset_tokens = self.preset_tokens.lock().await;
            *preset_tokens = state.preset_tokens.clone();
        }
        {
            let mut trusted_snapshot_presets = self.trusted_snapshot_presets.lock().await;
            *trusted_snapshot_presets = state.trusted_snapshot_presets.clone();
        }
        {
            self.skip_trusted_shadow_capture_once.lock().await.clear();
        }
        *self.saved_peq.lock().await = state.measurement.clone();

        let snapshot = if let Some(active_preset) = active_preset {
            self.preset_shadows
                .lock()
                .await
                .get(&active_preset)
                .cloned()
                .or(legacy_shadow)
        } else {
            legacy_shadow
        };
        self.apply_active_shadow_snapshot(snapshot).await;
    }

    pub(super) fn prefers_scalar_shadow_for_addr(&self, addr: u16) -> bool {
        if !self.profile.has_unreliable_selector_readback {
            return false;
        }
        let Some(table) = self.profile.dsp_table else {
            return false;
        };
        if table
            .inputs
            .iter()
            .filter_map(|input| input.gain)
            .any(|gain| gain == addr)
        {
            return true;
        }

        if table.outputs.iter().any(|output| {
            output.gain == addr
                || output.delay == Some(addr)
                || output.compressor.is_some_and(|comp| {
                    [
                        comp.threshold,
                        comp.gain,
                        comp.ratio,
                        comp.knee,
                        comp.attack,
                        comp.release,
                    ]
                    .contains(&addr)
                })
        }) {
            return true;
        }

        let routing_span = table.routing.rows as u16 * table.routing.cols as u16;
        addr >= table.routing.gain_base && addr < table.routing.gain_base + routing_span
    }

    pub async fn refresh_modification_tokens(&self) -> Result<(), ClientError> {
        let resp = self
            .queue
            .execute(
                commands::read_flash(eeprom::TOKENS_ADDR.0, eeprom::TOKENS_ADDR.1, 16),
                Priority::Normal,
            )
            .await?;
        let Response::FlashData(data) = resp else {
            return Err(ClientError::Protocol(
                "unexpected response to read modification tokens".into(),
            ));
        };

        let mut tokens = HashMap::new();
        for (slot, chunk) in data.chunks(4).enumerate() {
            if chunk.len() == 4 {
                tokens.insert(slot as u8, [chunk[0], chunk[1], chunk[2], chunk[3]]);
            }
        }
        let previous = self.preset_tokens.lock().await.clone();
        let changed: Vec<u8> = self
            .trusted_snapshot_presets
            .lock()
            .await
            .iter()
            .copied()
            .filter(|slot| !previous.contains_key(slot) || previous.get(slot) != tokens.get(slot))
            .collect();
        for slot in changed {
            self.trusted_snapshot_presets.lock().await.remove(&slot);
            self.preset_shadows.lock().await.remove(&slot);
            if *self.active_preset.lock().await == Some(slot) {
                self.apply_active_shadow_snapshot(None).await;
                self.skip_trusted_shadow_capture_once
                    .lock()
                    .await
                    .insert(slot);
            } else {
                self.skip_trusted_shadow_capture_once
                    .lock()
                    .await
                    .remove(&slot);
            }
        }
        *self.preset_tokens.lock().await = tokens;
        Ok(())
    }

    pub async fn active_preset_token(&self) -> Result<(u8, [u8; 4]), ClientError> {
        let preset = self.get_master_status().await?.preset;
        self.refresh_modification_tokens().await?;
        self.preset_tokens
            .lock()
            .await
            .get(&preset)
            .copied()
            .map(|token| (preset, token))
            .ok_or_else(|| {
                ClientError::Protocol(format!(
                    "missing modification token for active preset {preset}"
                ))
            })
    }

    pub async fn save_active_preset_token(&self) -> Result<(u8, [u8; 4]), ClientError> {
        let preset = self.get_master_status().await?.preset;
        let token = generate_modification_token()?;
        let addr_lo = eeprom::TOKENS_ADDR.1 + preset.saturating_mul(4);
        self.execute_write(
            commands::write_flash(eeprom::TOKENS_ADDR.0, addr_lo, &token),
            Priority::High,
            "save modification token",
        )
        .await?;
        self.preset_tokens.lock().await.insert(preset, token);
        Ok((preset, token))
    }

    pub async fn write_preset_token_exact(
        &self,
        preset: u8,
        token: [u8; 4],
    ) -> Result<(), ClientError> {
        if preset >= self.profile.presets {
            return Err(ClientError::Protocol(format!(
                "preset {} out of range (max {})",
                preset,
                self.profile.presets.saturating_sub(1)
            )));
        }
        let addr_lo = eeprom::TOKENS_ADDR.1 + preset.saturating_mul(4);
        self.execute_write(
            commands::write_flash(eeprom::TOKENS_ADDR.0, addr_lo, &token),
            Priority::High,
            "restore modification token",
        )
        .await?;
        self.preset_tokens.lock().await.insert(preset, token);
        Ok(())
    }
}
