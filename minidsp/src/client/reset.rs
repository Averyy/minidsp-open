//! Resets to the default presets, preset copies, and what to do about work on
//! presets that broke off. How that goes is in [`minidsp_protocol::whole_presets`].

use super::*;
use minidsp_protocol::commands::COPIED_PRESET;
use minidsp_protocol::default_preset::default_preset_image_for_dsp;
use minidsp_protocol::preset_care::PresetCare;
use minidsp_protocol::programs::{BridgeProgram, BrokenWrites};
use minidsp_protocol::snapshot::RECOVERY_MODIFICATION_TOKEN;
use minidsp_protocol::whole_presets::{self, Controller, Failure};
use std::collections::BTreeMap;
use std::sync::{MutexGuard, PoisonError};

/// A look at a device that was just put in order can still find something.
const REPAIR_ROUNDS: u32 = 3;

impl Failure for ClientError {
    fn refused(reason: String) -> Self {
        Self::Protocol(reason)
    }

    fn conflict(reason: String) -> Self {
        Self::Conflict(reason)
    }

    fn unsupported() -> Self {
        Self::Unsupported
    }

    fn disconnected() -> Self {
        TransportError::Disconnected.into()
    }

    fn after(self, what: String) -> Self {
        Self::Stopped(what, self.into())
    }

    fn is_refusal(&self) -> bool {
        match self {
            Self::Stopped(_, cause) => cause.is_refusal(),
            Self::Protocol(_) | Self::Conflict(_) => true,
            _ => false,
        }
    }

    fn is_silence(&self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::Transport(TransportError::Timeout)
        )
    }
}

/// A copy of the first preset that a program has asked for. Nobody else changes presets
/// while this lives.
pub struct ProgramCopy<'a> {
    tokens_before: BTreeMap<u8, [u8; 4]>,
    _transition: tokio::sync::MutexGuard<'a, ()>,
}

/// The caller holds the state transition lock.
impl Controller for MiniDspClient {
    type Error = ClientError;

    fn profile(&self) -> &DeviceProfile {
        &self.profile
    }

    fn unfinished(&self) -> MutexGuard<'_, UnfinishedWork> {
        let mut work = self
            .unfinished
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.queue.take_doubt() {
            work.note_doubt();
        }
        work
    }

    fn connection(&self) -> u64 {
        self.queue.reconnect_epoch()
    }

    fn now(&self) -> std::time::Instant {
        Instant::now().into_std()
    }

    fn random_token(&self) -> Result<[u8; 4], ClientError> {
        generate_modification_token()
    }

    fn warn(&self, message: &str) {
        tracing::warn!("{message}");
    }

    async fn pause(&self, time: Duration) {
        tokio::time::sleep(time).await;
    }

    async fn status(&self) -> Result<eeprom::MasterStatusRaw, ClientError> {
        self.get_master_status().await
    }

    async fn send(
        &self,
        program: Option<u32>,
        request: &[u8],
        what: &str,
    ) -> Result<Vec<u8>, ClientError> {
        self.invalidate_readback_for_command(request).await;
        let payload = request.to_vec();
        let Some(program) = program else {
            let answer = self.queue.execute(payload, Priority::Critical).await?;
            Self::ensure_write_response(answer, what)?;
            return Ok(Vec::new());
        };
        let sent = self
            .queue
            .execute_raw_for(program, payload, Priority::Normal);
        let answer = sent.await?;
        let dialect = &self.profile.dialect;
        let parsed = commands::parse_response_for_request(request, &answer, dialect);
        Self::ensure_write_response(parsed, what)?;
        Ok(answer)
    }

    async fn dsp_version(&self) -> Result<Vec<u8>, ClientError> {
        let request = commands::read_dsp_version();
        Ok(self.queue.execute_raw(request, Priority::Normal).await?)
    }

    async fn verify_program(&self) -> Result<u8, ClientError> {
        self.read_verify_program_status().await
    }

    async fn select(&self, preset: u8, mode: u8) -> Result<u8, ClientError> {
        Ok(self.switch_preset_locked(preset, mode).await?.preset)
    }

    async fn mute(&self, muted: bool) -> Result<(), ClientError> {
        self.write_mute(muted).await
    }

    async fn restart(&self) -> Result<(), ClientError> {
        self.reboot_with_verification_locked().await
    }

    async fn read_tokens(&self) -> Result<(), ClientError> {
        if self.profile.has_tokens() {
            self.refresh_modification_tokens().await?;
        }
        Ok(())
    }

    async fn write_tokens(&self, first: u8, tokens: &[[u8; 4]]) -> Result<(), ClientError> {
        let request = self.token_write(first, tokens);
        let response = self.queue.execute(request.clone(), Priority::High).await?;
        Self::ensure_write_response(response, "write modification token")?;
        self.unfinished().note_taken(&request);
        Ok(())
    }

    async fn shows_presets(&self) -> Result<bool, ClientError> {
        self.check_stored_presets().await
    }

    async fn stored_preset(&self, preset: u8) -> Result<PresetShadowState, ClientError> {
        let stored = self.read_stored_preset(preset, false).await?;
        stored.ok_or_else(|| ClientError::Protocol(format!("preset {preset} can't be read")))
    }

    async fn read_flash(&self, at: u32, count: u8) -> Result<Vec<u8>, ClientError> {
        self.read_flash_patiently(at, count).await
    }

    async fn give_up_knowledge_of(&self, preset: u8) {
        self.forget_preset(preset).await;
        self.revoke_snapshot_trust(preset).await;
        self.end_measurement_if(|measured| measured == preset).await;
    }

    async fn remember(&self, preset: u8, contents: PresetShadowState) {
        self.token_care.lock().await.start_over();
        self.store_preset_shadow_snapshot(preset, contents).await;
        self.mark_snapshot_trusted(preset).await;
    }

    async fn finish_preset_copy(&self) {
        self.note_preset_copy().await;
    }
}

impl MiniDspClient {
    /// The work on this device that isn't finished.
    pub fn unfinished(&self) -> MutexGuard<'_, UnfinishedWork> {
        Controller::unfinished(self)
    }

    /// The connection to `program` has ended.
    pub fn note_gone(&self, program: u32) {
        self.queue.end_packets_of(program);
        self.unfinished().note_gone(program);
    }

    /// What broke off on this device is still in pieces when it is connected again. For
    /// `go_on_with` of the next client.
    pub fn leave_work(&self) -> UnfinishedWork {
        let mut unfinished = std::mem::take(&mut *self.unfinished());
        unfinished.note_disconnected();
        unfinished
    }

    pub fn go_on_with(&self, work: UnfinishedWork) {
        let mut unfinished = self.unfinished();
        let active = unfinished.selected();
        *unfinished = work;
        if let Some(preset) = active {
            unfinished.note_active(preset);
        }
    }

    /// For before the tokens of presets that follow one another are written.
    pub(super) fn token_write(&self, first: u8, tokens: &[[u8; 4]]) -> Vec<u8> {
        let (hi, lo) = eeprom::token_addr_for_slot(first);
        let request = commands::write_flash(hi, lo, &tokens.concat());
        let now = self.now();
        self.unfinished().note_sent(None, &request, true, now);
        request
    }

    /// Returns true when this profile has an exact default-preset image
    /// bundled for device-side reset/recovery.
    pub fn supports_default_preset_reset(&self) -> bool {
        default_preset_image_for_dsp(self.dsp_version).is_some()
    }

    /// Rebuild the active preset from the official default preset image.
    pub async fn reset_active_preset_to_defaults(&self) -> Result<u8, ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        let preset = self.get_master_status().await?.preset;
        whole_presets::reset(self, &[preset], None).await?;
        Ok(preset)
    }

    /// Rebuild a preset from the official default preset image, and load it. If
    /// someone selects another one meanwhile, that one is loaded instead.
    pub async fn reset_preset_to_defaults(&self, preset: u8) -> Result<(), ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        whole_presets::reset(self, &[preset], None).await
    }

    /// The same for all presets. The device can be restarted afterwards.
    pub async fn initialize_all_presets_to_defaults(
        &self,
        reboot: bool,
    ) -> Result<(), ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        let presets: Vec<u8> = (0..self.profile.presets).collect();
        whole_presets::reset(self, &presets, Some(RECOVERY_MODIFICATION_TOKEN)).await?;
        if reboot {
            self.reboot_with_verification_locked().await?;
        }
        Ok(())
    }

    /// Copy the active preset to all others, and check that they were saved. Where
    /// presets can be read, only the settings that differ are written.
    pub async fn copy_preset_verified(&self) -> Result<(), ClientError> {
        let transition = self.state_transition_lock.lock().await;
        let active = self.get_master_status().await?.preset;
        self.refuse_to_load(active).await?;
        if active == COPIED_PRESET && !self.reads_stored_presets().await? {
            self.refuse_copy_of_measurement().await?;
            return whole_presets::copy_first(self).await;
        }
        drop(transition);
        self.copy_active_preset().await
    }

    /// Take note of what a program on the bridge is about to send.
    pub fn note_sent(&self, program: u32, payload: &[u8]) {
        whole_presets::note_sent(self, program, payload);
    }

    /// For the `packet` with which `program` begins a block of a preset. Returns the
    /// device's answer.
    pub async fn begin_block_for(
        &self,
        program: u32,
        packet: &[u8],
    ) -> Result<Vec<u8>, ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        whole_presets::begin_block_for(self, program, packet).await
    }

    /// For before `program` lets the device copy its first preset. If its answer gets
    /// lost, there is no `end_copy`, and the presets keep their marks.
    pub async fn begin_copy(&self, program: u32) -> Result<ProgramCopy<'_>, ClientError> {
        let transition = self.state_transition_lock.lock().await;
        Ok(ProgramCopy {
            tokens_before: whole_presets::begin_copy(self, program).await?,
            _transition: transition,
        })
    }

    pub async fn end_copy(&self, copy: ProgramCopy<'_>, is_made: bool) -> Result<(), ClientError> {
        whole_presets::end_copy(self, copy.tokens_before, is_made).await
    }

    /// The device has taken `payload` from `program`. If that completes a preset, it gets
    /// a new token.
    pub async fn note_taken(&self, program: u32, payload: &[u8]) -> Result<(), ClientError> {
        whole_presets::note_taken(self, program, payload).await
    }

    pub fn refuse_while_program_sends(&self) -> Result<(), ClientError> {
        whole_presets::refuse_while_program_sends(self)
    }

    pub(crate) async fn refuse_to_load(&self, preset: u8) -> Result<(), ClientError> {
        whole_presets::refuse_to_load(self, preset).await
    }

    pub(super) async fn refuse_unless_whole(&self, preset: u8) -> Result<(), ClientError> {
        whole_presets::refuse_unless_whole(self, preset).await
    }

    pub(super) async fn refuse_while_stopped(&self) -> Result<(), ClientError> {
        whole_presets::refuse_while_stopped(self).await
    }

    pub async fn refuse_to_play(&self) -> Result<(), ClientError> {
        whole_presets::refuse_to_play(self).await
    }

    pub async fn refuse_from_bridge(
        &self,
        payload: &[u8],
        program: &BridgeProgram,
    ) -> Result<(), ClientError> {
        whole_presets::refuse_from_bridge(self, program.id(), payload).await
    }

    /// `program` has selected a preset without loading it.
    pub fn leave_to(&self, program: u32) {
        let now = self.now();
        self.unfinished().leave_to(program, now);
    }

    /// A program is sending a preset or a FIR filter, and anything else in between
    /// could damage it.
    pub fn is_program_sending(&self) -> bool {
        self.unfinished().is_sending(self.now())
    }

    /// Whether the signal processor stands still.
    pub(crate) async fn is_silent(&self) -> Result<bool, ClientError> {
        whole_presets::is_silent(self).await
    }

    /// For before the device is asked for settings or levels, which it refuses to tell
    /// while its signal processor stands still.
    pub(crate) async fn has_stopped(&self) -> bool {
        matches!(whole_presets::has_stopped(self).await, Ok(true))
    }

    /// Whether `repair_broken_writes` can do something about a refused command, as far as is
    /// known without asking the device.
    pub fn can_be_put_in_order(&self) -> bool {
        let broken = BrokenWrites::new(&self.unfinished(), self.now());
        broken.is_silent || broken.marked().next().is_some()
    }

    /// Look for what work that broke off has left behind, here or in another
    /// controller.
    pub async fn find_broken_writes(&self) -> Result<BrokenWrites, ClientError> {
        whole_presets::find(self).await
    }

    /// The same, as often as `care` finds necessary. Returns what is to be repaired now.
    pub async fn look_after(
        &self,
        care: &mut PresetCare,
        is_shared: bool,
    ) -> Result<Option<BrokenWrites>, ClientError> {
        care.look(self, is_shared).await
    }

    /// Put in order what `look_after` has found.
    pub async fn repair(&self, broken: &BrokenWrites) -> Result<(), ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        whole_presets::repair(self, broken).await
    }

    /// Put in order what `find_broken_writes` finds. Afterwards the selected preset
    /// plays, unless it stays partly written.
    pub async fn repair_broken_writes(&self) -> Result<(), ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        for _ in 0..REPAIR_ROUNDS {
            let broken = whole_presets::find(self).await?;
            if broken.is_in_order() {
                break;
            }
            whole_presets::repair(self, &broken).await?;
        }
        Ok(())
    }

    /// Mute the device if it may play a preset that is only partly written.
    pub async fn mute_mixture(&self) -> Result<(), ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        whole_presets::mute_mixture(self).await?;
        Ok(())
    }

    /// For before a job that writes the settings of these `presets` one by one.
    pub(crate) async fn prepare_presets(&self, presets: &[u8]) -> Result<(), ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        whole_presets::prepare(self, presets).await
    }

    /// A program may have left a block open before this device was connected here.
    pub async fn end_open_blocks(&self) -> Result<(), ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        whole_presets::end_open_blocks(self).await
    }
}
