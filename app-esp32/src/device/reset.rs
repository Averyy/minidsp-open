//! Resets to the default presets, preset copies, and what to do about work on
//! presets that broke off. How that goes is in [`minidsp_protocol::whole_presets`].
//!
//! The caller holds the device operation guard.

use super::*;
use minidsp_protocol::default_preset::default_preset_image_for_dsp;
use minidsp_protocol::preset_care::PresetCare;
use minidsp_protocol::programs::{BrokenWrites, UnfinishedWork};
use minidsp_protocol::snapshot::RECOVERY_MODIFICATION_TOKEN;
use minidsp_protocol::whole_presets::{self, run_now, Controller, Failure};

/// A model may give no answer when it is to end a block that isn't open, or to load a preset
/// without a signal processor. That is no reason to connect it anew.
const DOUBTFUL_ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// It leaves the bus within 1.3 s when it restarts.
const LONGEST_LEAVE: Duration = Duration::from_secs(10);

/// The serial number of the MiniDSP that the two below are about. They outlive the
/// connection.
static WORKED_ON: AtomicU32 = AtomicU32::new(0);
static UNFINISHED: Mutex<UnfinishedWork> = Mutex::new(UnfinishedWork::new());
/// Presets with other contents than before. For a copy, the preset that had them
/// before that.
static REPLACED: Mutex<BTreeMap<u8, Option<u8>>> = Mutex::new(BTreeMap::new());

/// The work on the connected MiniDSP that isn't finished.
pub(crate) fn unfinished() -> MutexGuard<'static, UnfinishedWork> {
    lock(&UNFINISHED)
}

/// Another MiniDSP than the last one may be connected now.
pub(super) fn begin_work_on(serial: u32) {
    if WORKED_ON.swap(serial, Ordering::Relaxed) != serial {
        *unfinished() = UnfinishedWork::new();
        lock(&REPLACED).clear();
    }
}

impl Failure for UsbHidError {
    fn refused(reason: String) -> Self {
        Self::Protocol(reason)
    }

    fn conflict(reason: String) -> Self {
        Self::Conflict(reason)
    }

    fn unsupported() -> Self {
        Self::Protocol("default preset reset not supported".into())
    }

    fn disconnected() -> Self {
        Self::Disconnected
    }

    fn after(self, what: String) -> Self {
        match self {
            Self::Protocol(reason) => Self::Protocol(format!("{what}: {reason}")),
            other => other,
        }
    }

    fn is_refusal(&self) -> bool {
        matches!(self, Self::Protocol(_) | Self::Conflict(_))
    }

    fn is_silence(&self) -> bool {
        matches!(self, Self::Timeout)
    }
}

/// Every call blocks.
impl Controller for DeviceState {
    type Error = UsbHidError;

    fn profile(&self) -> &DeviceProfile {
        &self.profile
    }

    fn unfinished(&self) -> MutexGuard<'_, UnfinishedWork> {
        unfinished()
    }

    /// Never changes: once the connection is lost, every command fails.
    fn connection(&self) -> u64 {
        self.connection_epoch.into()
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn random_token(&self) -> Result<[u8; 4], UsbHidError> {
        random_token_bytes()
    }

    fn warn(&self, message: &str) {
        warn!("{message}");
    }

    async fn pause(&self, time: Duration) {
        std::thread::sleep(time);
    }

    async fn status(&self) -> Result<eeprom::MasterStatusRaw, UsbHidError> {
        self.get_master_status()
    }

    async fn send(
        &self,
        _program: Option<u32>,
        request: &[u8],
        what: &str,
    ) -> Result<Vec<u8>, UsbHidError> {
        self.invalidate_before_state_transition(request);
        let is_doubtful = matches!(
            request.first(),
            Some(&commands::CMD_FINISH_FLASH_BLOCK | &commands::CMD_RELOAD_DSP_PARAM)
        );
        let answer = if is_doubtful {
            self.command_keeping_session(request, DOUBTFUL_ANSWER_TIMEOUT)
        } else {
            self.command_with_timeout(request, SLOW_COMMAND_TIMEOUT)
        }?;
        self.check_ack(request, &answer, what)?;
        Ok(answer)
    }

    async fn dsp_version(&self) -> Result<Vec<u8>, UsbHidError> {
        self.command_keeping_session(&commands::read_dsp_version(), PARAMETER_READ_TIMEOUT)
    }

    async fn verify_program(&self) -> Result<u8, UsbHidError> {
        self.read_verify_program_status()
    }

    async fn select(&self, preset: u8, mode: u8) -> Result<u8, UsbHidError> {
        self.switch_preset(preset, mode)
    }

    async fn mute(&self, muted: bool) -> Result<(), UsbHidError> {
        self.write_mute(muted)
    }

    /// Once the MiniDSP is back, another `DeviceState` goes on with it.
    async fn restart(&self) -> Result<(), UsbHidError> {
        self.reboot_device()?;
        let deadline = Instant::now() + LONGEST_LEAVE;
        while self.assert_connection_current().is_ok() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(UsbHidError::Disconnected)
    }

    async fn read_tokens(&self) -> Result<(), UsbHidError> {
        if self.profile.has_tokens() {
            self.read_modification_tokens()?;
        }
        Ok(())
    }

    async fn write_tokens(&self, first: u8, tokens: &[[u8; 4]]) -> Result<(), UsbHidError> {
        self.write_tokens_from(first, tokens)
    }

    async fn shows_presets(&self) -> Result<bool, UsbHidError> {
        self.check_stored_presets()
    }

    async fn stored_preset(&self, preset: u8) -> Result<PresetShadowState, UsbHidError> {
        let stored = self.read_stored_preset(preset, false)?;
        stored.ok_or_else(|| UsbHidError::Protocol(format!("preset {preset} can't be read")))
    }

    async fn read_flash(&self, at: u32, count: u8) -> Result<Vec<u8>, UsbHidError> {
        read_patiently(|| self.read_flash_full_addr(at, count))
    }

    async fn give_up_knowledge_of(&self, preset: u8) {
        self.invalidate_snapshot_context();
        self.forget_preset(preset);
        self.note_unsaved(preset);
        self.note_replaced(preset, None);
        if self.end_measurement_if(|measured| measured == preset) {
            self.persist_measurement_or_warn();
        }
    }

    async fn remember(&self, preset: u8, contents: PresetShadowState) {
        self.records().renewed.clear();
        self.store_preset_shadow_snapshot(preset, contents);
        self.mark_snapshot_trusted(preset);
    }

    async fn finish_preset_copy(&self) {
        self.note_preset_copy();
    }
}

impl DeviceState {
    pub fn supports_default_preset_reset(&self) -> bool {
        default_preset_image_for_dsp(self.dsp_version).is_some()
    }

    /// Rebuild a preset from the official default preset image, and load it. If
    /// someone selects another one meanwhile, that one is loaded instead.
    pub fn reset_preset_to_defaults(&self, preset: u8) -> Result<(), UsbHidError> {
        self.refuse_while_program_sends()?;
        run_now(whole_presets::reset(self, &[preset], None))
    }

    /// The same for all presets. The device can be restarted afterwards.
    pub fn initialize_all_presets_to_defaults(&self, reboot: bool) -> Result<(), UsbHidError> {
        self.refuse_while_program_sends()?;
        let presets: Vec<u8> = (0..self.profile.presets).collect();
        let token = Some(RECOVERY_MODIFICATION_TOKEN);
        run_now(whole_presets::reset(self, &presets, token))?;
        if reboot {
            self.reboot_device()?;
        }
        Ok(())
    }

    /// Let the MiniDSP copy its first preset to all others, the only copy it can
    /// make.
    pub(crate) fn copy_first_preset(&self) -> Result<(), UsbHidError> {
        self.refuse_copy_of_measurement()?;
        run_now(whole_presets::copy_first(self))
    }

    /// Whether the signal processor stands still.
    pub(crate) fn is_silent(&self) -> Result<bool, UsbHidError> {
        run_now(whole_presets::is_silent(self))
    }

    /// For before the MiniDSP is asked for settings or levels, which it refuses to tell
    /// while its signal processor stands still.
    pub(super) fn has_stopped(&self) -> bool {
        matches!(run_now(whole_presets::has_stopped(self)), Ok(true))
    }

    /// Look for what work that broke off has left behind, as often as `care` finds
    /// necessary. Returns what is to be repaired now.
    pub(crate) fn look_after(
        &self,
        care: &mut PresetCare,
    ) -> Result<Option<BrokenWrites>, UsbHidError> {
        run_now(care.look(self, false))
    }

    /// Put in order what `look_after` has found. Afterwards the selected preset plays,
    /// unless it stays partly written.
    pub(crate) fn repair(&self, broken: &BrokenWrites) -> Result<(), UsbHidError> {
        run_now(whole_presets::repair(self, broken))
    }

    /// Mute the MiniDSP if it may play a preset that is only partly written.
    pub(crate) fn mute_mixture(&self) -> Result<(), UsbHidError> {
        run_now(whole_presets::mute_mixture(self)).map(drop)
    }

    /// For before anything that would damage what a program is sending.
    pub(crate) fn refuse_while_program_sends(&self) -> Result<(), UsbHidError> {
        whole_presets::refuse_while_program_sends(self)
    }

    /// For before `preset` is loaded for someone, or copied to others.
    pub(crate) fn refuse_to_load(&self, preset: u8) -> Result<(), UsbHidError> {
        run_now(whole_presets::refuse_to_load(self, preset))
    }

    pub(super) fn refuse_unless_whole(&self, preset: u8) -> Result<(), UsbHidError> {
        run_now(whole_presets::refuse_unless_whole(self, preset))
    }

    pub(super) fn refuse_while_stopped(&self) -> Result<(), UsbHidError> {
        run_now(whole_presets::refuse_while_stopped(self))
    }

    /// For before a signal is played.
    pub(crate) fn refuse_to_play(&self) -> Result<(), UsbHidError> {
        run_now(whole_presets::refuse_to_play(self))
    }

    /// For before a `payload` of `program` is passed on.
    pub(super) fn refuse_from_bridge(
        &self,
        program: u32,
        payload: &[u8],
    ) -> Result<(), UsbHidError> {
        run_now(whole_presets::refuse_from_bridge(self, program, payload))
    }

    pub(super) fn read_unknown_tokens(&self) {
        run_now(whole_presets::read_unknown_tokens(self));
    }

    /// For before a job that writes the settings of these `presets` one by one.
    pub(crate) fn prepare_presets(&self, presets: &[u8]) -> Result<(), UsbHidError> {
        run_now(whole_presets::prepare(self, presets))
    }

    /// Take note of what `program` is about to send.
    pub(super) fn note_sent(&self, program: u32, payload: &[u8]) {
        whole_presets::note_sent(self, program, payload);
    }

    /// For the `packet` with which `program` begins a block of a preset. Returns the
    /// MiniDSP's answer.
    pub(super) fn begin_block_for(
        &self,
        program: u32,
        packet: &[u8],
    ) -> Result<Vec<u8>, UsbHidError> {
        run_now(whole_presets::begin_block_for(self, program, packet))
    }

    /// For before `program` lets the MiniDSP copy its first preset. Returns the tokens
    /// from before. Without an `end_copy` the presets keep their marks.
    pub(super) fn begin_copy(&self, program: u32) -> Result<BTreeMap<u8, [u8; 4]>, UsbHidError> {
        run_now(whole_presets::begin_copy(self, program))
    }

    pub(super) fn end_copy(&self, before: BTreeMap<u8, [u8; 4]>, is_made: bool) {
        if let Err(err) = run_now(whole_presets::end_copy(self, before, is_made)) {
            warn!("the other presets don't have their tokens yet after a copy: {err}");
        }
    }

    /// The MiniDSP has taken `payload` from `program`. If that completes a preset, it
    /// gets a new token.
    pub(super) fn note_taken(&self, program: u32, payload: &[u8]) {
        if let Err(err) = run_now(whole_presets::note_taken(self, program, payload)) {
            warn!("a preset doesn't have its token yet although it is whole: {err}");
        }
    }

    /// A program may have left a block open before this MiniDSP was connected here.
    pub(crate) fn end_open_blocks(&self) -> Result<(), UsbHidError> {
        run_now(whole_presets::end_open_blocks(self))
    }

    /// `preset` gets other contents: those of preset `copied`, or nobody can say
    /// where they are from.
    pub(crate) fn note_replaced(&self, preset: u8, copied: Option<u8>) {
        let mut replaced = lock(&REPLACED);
        let origin = copied.and_then(|from| replaced.get(&from).copied().unwrap_or(Some(from)));
        replaced.insert(preset, origin);
    }

    pub(crate) fn has_replaced_presets(&self) -> bool {
        !lock(&REPLACED).is_empty()
    }

    pub(crate) fn take_replaced_presets(&self) -> BTreeMap<u8, Option<u8>> {
        std::mem::take(&mut *lock(&REPLACED))
    }
}
