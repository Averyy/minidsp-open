use super::*;
use crate::snapshot::{default_presets, load_official_presets};
use minidsp_protocol::programs::BridgeProgram;
use minidsp_protocol::shadow::{RawChange, raw_changes, restore_saved};
use minidsp_protocol::whole_presets::{Controller, read_unknown_tokens};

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

impl MiniDspClient {
    /// Record a scalar or switch the device acknowledged. One that isn't
    /// `saved` only counts until the device loads its preset again.
    pub(super) async fn note_word(&self, addr: u16, raw: u32, saved: bool) {
        self.preset_writes.fetch_add(1, Ordering::Relaxed);
        self.remember_word(addr, raw, saved).await;
    }

    pub(super) async fn remember_word(&self, addr: u16, raw: u32, saved: bool) {
        let previous = if self.is_scalar(addr) {
            self.scalar_readback_known.lock().await.insert(addr);
            self.scalar_shadow.lock().await.insert(addr, raw)
        } else {
            self.selector_readback_known.lock().await.insert(addr);
            let previous = self.selector_shadow.lock().await.insert(addr, raw as u16);
            previous.map(u32::from)
        };
        let mut temporary = self.temporary.lock().await;
        if saved {
            temporary.remove(&addr);
        } else {
            temporary.entry(addr).or_insert(previous);
        }
    }

    pub(super) async fn note_coefficients(&self, addr: u16, coeffs: [f32; 5]) {
        self.preset_writes.fetch_add(1, Ordering::Relaxed);
        if let Some(filter) = self.peq_shadow.lock().await.get_mut(&addr) {
            filter.coeffs = coeffs;
        }
        let mut known = self.peq_readback_known.lock().await;
        known.entry(addr).or_default().0 = true;
    }

    pub(super) async fn note_filter_bypass(&self, addr: u16, bypass: bool) {
        self.preset_writes.fetch_add(1, Ordering::Relaxed);
        if let Some(filter) = self.peq_shadow.lock().await.get_mut(&addr) {
            filter.bypass = bypass;
        }
        let mut known = self.peq_readback_known.lock().await;
        known.entry(addr).or_default().1 = true;
    }

    /// A reload, restart or preset switch brings the saved values back.
    pub(super) async fn forget_temporary(&self) {
        let temporary = std::mem::take(&mut *self.temporary.lock().await);
        restore_saved(
            &temporary,
            self.profile.dsp_table,
            &mut *self.scalar_shadow.lock().await,
            &mut *self.selector_shadow.lock().await,
        );
        let mut scalars = self.scalar_readback_known.lock().await;
        let mut selectors = self.selector_readback_known.lock().await;
        for addr in temporary.keys() {
            scalars.remove(addr);
            selectors.remove(addr);
        }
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
        let mut selector = self.selector_shadow.lock().await.clone();
        let mut scalar = self.scalar_shadow.lock().await.clone();
        restore_saved(
            &*self.temporary.lock().await,
            self.profile.dsp_table,
            &mut scalar,
            &mut selector,
        );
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
        self.temporary.lock().await.clear();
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
        self.unfinished().note_active(preset);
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
            self.set_loading(Some(Instant::now() + commands::LONGEST_PRESET_LOAD));
            self.queue.invalidate_snapshot_context();
            self.forget_temporary().await;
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
        self.unsaved_revocation.store(true, Ordering::Relaxed);
        self.trusted_snapshot_presets.lock().await.remove(&preset);
        self.invalidated_snapshot_presets
            .lock()
            .await
            .insert(preset);
    }

    pub(crate) async fn revoke_all_snapshot_trust(&self) {
        self.unsaved_revocation.store(true, Ordering::Relaxed);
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
            self.forget_temporary().await;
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
        if payload.first() == Some(&commands::CMD_SET_MUTE) {
            self.mute_requests.fetch_add(1, Ordering::Relaxed);
        }
        self.synchronize_readback_epoch().await;
        // A same-slot reload/reset can replace state without changing the preset
        // number. Failed responses also leave the prior state uncertain.
        self.invalidate_readback_for_command(payload).await;
        for change in raw_changes(&self.profile, payload) {
            self.preset_writes.fetch_add(1, Ordering::Relaxed);
            match change {
                RawChange::Filter { addr, .. } | RawChange::Coefficient { addr, .. } => {
                    let mut known = self.peq_readback_known.lock().await;
                    known.entry(addr).or_default().0 = false;
                }
                RawChange::FilterBypass { addr, .. } => {
                    let mut known = self.peq_readback_known.lock().await;
                    known.entry(addr).or_default().1 = false;
                }
                RawChange::Word { addr, .. } => {
                    self.scalar_readback_known.lock().await.remove(&addr);
                    self.selector_readback_known.lock().await.remove(&addr);
                }
                RawChange::Unknown => {}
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
            let changes = raw_changes(&self.profile, payload);
            if !changes.is_empty() {
                self.note_preset_mutation().await;
            }
            if payload.first() == Some(&commands::CMD_COPY_PRESET) {
                self.note_preset_copy().await;
            }
            self.adopt_written_tokens(payload).await;
            for change in changes {
                self.note_raw_change(change).await;
            }
        } else {
            self.revoke_trust_after_failed_write(payload).await;
        }
    }

    async fn note_raw_change(&self, change: RawChange) {
        match change {
            RawChange::Filter { addr, coeffs } => self.note_coefficients(addr, coeffs).await,
            RawChange::FilterBypass { addr, bypass } => {
                self.note_filter_bypass(addr, bypass).await;
                self.keep_out_of_measurement(addr).await;
            }
            RawChange::Word { addr, raw, saved } => {
                if self.profile.dialect.value_format == ValueFormat::Float32 {
                    self.note_word(addr, raw, saved).await;
                }
            }
            RawChange::Coefficient { .. } | RawChange::Unknown => {
                self.invalidate_active_snapshot_readback().await;
            }
        }
    }

    /// Whether a preset has stopped being known since the last call.
    pub fn take_unsaved_revocation(&self) -> bool {
        self.unsaved_revocation.swap(false, Ordering::Relaxed)
    }

    pub async fn export_shadow_state(&self) -> DeviceShadowState {
        self.synchronize_readback_epoch().await;
        self.token_care.lock().await.start_over();
        let active_shadow = self.capture_active_shadow().await;
        let active_preset = *self.active_preset.lock().await;
        let mut presets = self.preset_shadows.lock().await.clone();
        if let Some(active_preset) = active_preset {
            presets.insert(active_preset, active_shadow.clone());
        }
        let preset_tokens = self.known_tokens().await;
        let trusted_snapshot_presets = self.trusted_snapshot_presets.lock().await.clone();
        let invalidated_snapshot_presets = self.invalidated_snapshot_presets.lock().await.clone();
        DeviceShadowState {
            presets,
            peq: active_shadow.peq,
            selector: active_shadow.selector,
            scalar: active_shadow.scalar,
            preset_tokens,
            trusted_snapshot_presets,
            invalidated_snapshot_presets,
            measurement: self.saved_peq.lock().await.clone(),
        }
    }

    /// What to store for the next start. Presets that can be read from the device
    /// aren't stored.
    pub async fn state_to_keep(&self) -> DeviceShadowState {
        let state = self.export_shadow_state().await;
        if !self.has_read_stored_presets().await {
            return state;
        }
        DeviceShadowState {
            measurement: state.measurement,
            ..Default::default()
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
        *self.remembered_tokens.lock().await = state.preset_tokens.clone();
        {
            let mut trusted_snapshot_presets = self.trusted_snapshot_presets.lock().await;
            *trusted_snapshot_presets = state.trusted_snapshot_presets.clone();
        }
        *self.invalidated_snapshot_presets.lock().await =
            state.invalidated_snapshot_presets.clone();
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

    fn is_scalar(&self, addr: u16) -> bool {
        self.profile
            .dsp_table
            .is_some_and(|table| table.is_scalar(addr))
    }

    /// What is known about a preset goes with this token of it.
    async fn known_tokens(&self) -> HashMap<u8, [u8; 4]> {
        let mut tokens = self.remembered_tokens.lock().await.clone();
        tokens.extend(self.unfinished().tokens());
        tokens
    }

    pub async fn refresh_modification_tokens(&self) -> Result<(), ClientError> {
        let resp = self
            .queue
            .execute(
                commands::read_flash(eeprom::TOKENS_ADDR.0, eeprom::TOKENS_ADDR.1, 16),
                Priority::Normal,
            )
            .await?;
        let data = match resp {
            Response::FlashData(data) => data,
            other => {
                return Err(ClientError::Protocol(format!(
                    "read modification tokens: {other}"
                )));
            }
        };

        let mut tokens = HashMap::new();
        for (slot, chunk) in data.chunks(4).enumerate() {
            if chunk.len() == 4 {
                tokens.insert(slot as u8, [chunk[0], chunk[1], chunk[2], chunk[3]]);
            }
        }
        let previous = self.known_tokens().await;
        self.unfinished().note_tokens(tokens);
        let tokens = self.unfinished().tokens();
        let trusted = self.trusted_snapshot_presets.lock().await.clone();
        for slot in 0..self.profile.presets {
            let changed = match previous.get(&slot) {
                Some(token) => tokens.get(&slot) != Some(token),
                None => trusted.contains(&slot),
            };
            if changed {
                self.forget_preset(slot).await;
                self.invalidated_snapshot_presets.lock().await.remove(&slot);
            }
        }
        Ok(())
    }

    pub async fn renew_tokens_for(&self, payload: &[u8]) -> Result<(), ClientError> {
        self.prepare_preset_change(payload, None).await
    }

    pub async fn renew_tokens_for_bridge(
        &self,
        payload: &[u8],
        program: &mut BridgeProgram,
    ) -> Result<(), ClientError> {
        self.prepare_preset_change(payload, Some(program)).await
    }

    /// For before and after the device gets `payload`. The tokens of a copy are the
    /// business of `begin_copy` and `end_copy`, and those of a preset that is written
    /// as a whole the business of `begin_block_for` and `note_taken`.
    async fn prepare_preset_change(
        &self,
        payload: &[u8],
        program: Option<&mut BridgeProgram>,
    ) -> Result<(), ClientError> {
        let mut care = self.token_care.lock().await;
        if commands::touches_tokens(payload) {
            care.start_over();
        }
        let program_id = program.as_ref().map(|program| program.id());
        let keeps_tokens = program.is_some_and(|program| program.keeps_tokens(payload));
        let Some(change) = commands::preset_change(payload, &self.profile.dialect) else {
            if payload.first() == Some(&commands::CMD_WRITE_DSP) {
                self.refuse_while_stopped().await?;
            }
            return Ok(());
        };
        let renews = self.profile.has_tokens() && !keeps_tokens;
        let is_in_order = {
            let work = self.unfinished();
            let tells_when_it_runs = self.profile.tells_when_it_runs();
            !work.is_any_in_pieces() && !work.may_have_stopped(tells_when_it_runs)
        };
        if change == PresetChange::Values && !renews && is_in_order {
            return Ok(());
        }
        let epoch = self.queue.volatile_epoch();
        let known = *self.active_preset.lock().await;
        let active = match known {
            Some(preset) if care.epoch == epoch => preset,
            _ => self.get_master_status().await?.preset,
        };
        if care.epoch != epoch {
            care.start_over();
            care.epoch = epoch;
        }
        if change == PresetChange::Values && renews {
            let is_trusted = self.trusted_snapshot_presets.lock().await.contains(&active);
            if !is_trusted && !care.unknown.contains(&active) {
                read_unknown_tokens(self).await;
            }
        }
        let is_writing = program_id.is_some_and(|id| self.unfinished().is_writing(id, active));
        if change == PresetChange::Values && !is_writing {
            self.refuse_unless_whole(active).await?;
        }
        let renews = renews && matches!(change, PresetChange::Values | PresetChange::All);
        for slot in (0..self.profile.presets).filter(|&slot| change.affects(slot, active)) {
            if renews && self.needs_new_token(slot, change, &mut care).await {
                self.write_new_token(slot).await?;
                care.renewed.insert(slot);
            }
            if change != PresetChange::Values {
                self.revoke_snapshot_trust(slot).await;
                self.forget_preset(slot).await;
            }
        }
        Ok(())
    }

    async fn needs_new_token(&self, slot: u8, change: PresetChange, care: &mut TokenCare) -> bool {
        if care.renewed.contains(&slot) {
            return false;
        }
        if change != PresetChange::Values {
            return true;
        }
        if care.unknown.contains(&slot) {
            return false;
        }
        let vouched_for = self.is_vouched_for(slot, &care.stored).await;
        if !vouched_for {
            care.unknown.insert(slot);
        }
        vouched_for
    }

    pub(super) async fn forget_preset(&self, slot: u8) {
        self.trusted_snapshot_presets.lock().await.remove(&slot);
        self.preset_shadows.lock().await.remove(&slot);
        let active = *self.active_preset.lock().await == Some(slot);
        if active {
            self.apply_active_shadow_snapshot(None).await;
        }
        let mut skip = self.skip_trusted_shadow_capture_once.lock().await;
        if active {
            skip.insert(slot);
        } else {
            skip.remove(&slot);
        }
    }

    pub(crate) async fn renew_token_of(&self, slot: u8) -> Result<(), ClientError> {
        if self.profile.has_tokens() {
            self.write_new_token(slot).await?;
            self.token_care.lock().await.renewed.insert(slot);
        }
        Ok(())
    }

    /// A device that refuses new tokens can still be changed.
    async fn write_new_token(&self, slot: u8) -> Result<(), ClientError> {
        let token = generate_modification_token()?;
        match self.write_tokens(slot, &[token]).await {
            Err(ClientError::Protocol(err)) => {
                tracing::warn!("preset {slot} keeps its old modification token: {err}");
                self.revoke_snapshot_trust(slot).await;
                Ok(())
            }
            result => result,
        }
    }

    async fn is_vouched_for(&self, slot: u8, stored: &HashMap<u8, [u8; 4]>) -> bool {
        // A device that shows its presets is asked and not remembered.
        let is_remembered = !self.has_read_stored_presets().await;
        if is_remembered && self.trusted_snapshot_presets.lock().await.contains(&slot) {
            return true;
        }
        read_unknown_tokens(self).await;
        let Some(token) = self.known_tokens().await.get(&slot).copied() else {
            return false;
        };
        is_reset_token(token)
            || is_remembered && stored.get(&slot) == Some(&token)
            || !load_official_presets(
                &self.profile,
                &self.device_info().product_name,
                self.serial,
                &HashMap::from([(slot, token)]),
            )
            .is_empty()
    }

    pub async fn note_stored_tokens(&self, tokens: HashMap<u8, [u8; 4]>) {
        self.token_care.lock().await.stored = tokens;
    }

    async fn adopt_written_tokens(&self, payload: &[u8]) {
        let tokens: HashMap<_, _> = commands::written_tokens(payload).into_iter().collect();
        for slot in tokens.keys() {
            self.invalidated_snapshot_presets.lock().await.remove(slot);
        }
        for (slot, contents) in default_presets(&self.profile, &tokens) {
            if !self.trusted_snapshot_presets.lock().await.contains(&slot) {
                self.store_preset_shadow_snapshot(slot, contents).await;
                self.mark_snapshot_trusted(slot).await;
            }
        }
    }

    /// The device has copied its first preset to all others.
    pub(super) async fn note_preset_copy(&self) {
        const COPIED: u8 = commands::COPIED_PRESET;
        self.end_measurement_if(|preset| preset != COPIED).await;
        let trusted = self.trusted_snapshot_presets.lock().await.contains(&COPIED);
        let contents = if *self.active_preset.lock().await == Some(COPIED) {
            Some(self.capture_active_shadow().await)
        } else {
            self.preset_shadows.lock().await.get(&COPIED).cloned()
        };
        for slot in COPIED + 1..self.profile.presets {
            let Some(contents) = &contents else {
                self.forget_preset(slot).await;
                continue;
            };
            self.store_preset_shadow_snapshot(slot, contents.clone())
                .await;
            if trusted {
                self.mark_snapshot_trusted(slot).await;
            }
        }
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
        let request = self.token_write(preset, &[token]);
        self.execute_write(request, Priority::High, "restore modification token")
            .await
    }
}
