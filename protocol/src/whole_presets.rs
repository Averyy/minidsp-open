//! Work on whole presets, the same in both builds: resets to the default image, the
//! copy a device makes itself, what programs write, and putting in order what broke off.
//!
//! A preset is written in two blocks. Each goes to the preset that is active when it
//! begins, and each packet is stored at once, also while the signal processor stands
//! still. Nothing of it plays before the preset is loaded. While a block is open, the
//! device takes note of a newly selected preset but doesn't load it. Switched off
//! then, it starts without its signal processor. A preset loaded in that state makes
//! the speakers thump as loudly as they can, even if the device is muted. So nothing here
//! ever does that: the block is ended, and the device restarted.
//!
//! In place of its modification token, a preset gets a mark before the first packet,
//! and keeps one until it is whole and the device plays again. Found later, the mark
//! tells what broke off. A reset or a copy is made again. Of what a program saved, only
//! that program knew the rest: the preset stays partly written, and marked, until
//! someone writes it anew. Such a preset can hold the old levels and the new filters,
//! and be far louder than either. So it isn't loaded, and if it may play all the same,
//! the device is muted.

use crate::commands::{
    self, BLOCK_PRESET_BYPASS, BLOCK_PRESET_VALUES, COPIED_PRESET, PRESET_CHANGE_RELOAD_SAME_SLOT,
    PRESET_CHANGE_WITHOUT_RESET,
};
use crate::default_preset::{DefaultPresetImage, default_preset_image_for_dsp};
use crate::device::DeviceProfile;
use crate::eeprom::{self, MasterStatusRaw};
use crate::programs::{
    BrokenWrites, FIRMWARE_IS_UNFINISHED, PROGRAM_IS_SENDING, UnfinishedWork, only_partly_written,
};
use crate::snapshot::{
    PARTLY_WRITTEN_TOKEN, PresetShadowState, UNFINISHED_COPY_TOKEN, UNFINISHED_RESET_TOKEN,
    UNFINISHED_SAVE_TOKEN, default_preset_shadow, needs_mending,
};
use crate::stored::{self, Torn};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::MutexGuard;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

mod job;

use job::Job;

/// The signal processor may not run for a moment while it loads a preset.
const PROCESSOR_CHECKS: u32 = 3;
const PROCESSOR_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Nor for this long after the device has started.
const LONGEST_START: Duration = Duration::from_secs(15);
pub const STANDS_STILL: &str = "the signal processor stands still";
const STARTS_AGAIN: &str =
    "the signal processor stands still; that is being put in order, try again in a minute";
const SELECTION_ATTEMPTS: u32 = 5;
/// A device can be too busy for a moment to end a block.
const END_ATTEMPTS: u32 = 3;
const END_PAUSE: Duration = Duration::from_secs(1);
const SETTLING_STEPS: u32 = 20;
const BLOCK_PACKET: usize = 0x20;
const BLOCKS: [u8; 2] = [BLOCK_PRESET_VALUES, BLOCK_PRESET_BYPASS];
/// While a preset is read, someone may load it.
const READ_BETWEEN_LOOKS: usize = 0x1000;

type Token = [u8; 4];
type Blocks = [(u8, Vec<u8>); 2];
/// The id, address and length of a preset's two blocks.
type Places = [(u8, u32, usize); 2];

/// How a build tells what went wrong.
pub trait Failure: fmt::Display + Sized + Send {
    /// The device refuses something, or isn't in the state it should be in.
    fn refused(reason: String) -> Self;
    /// Nothing was sent, because the device is in the middle of something.
    fn conflict(reason: String) -> Self;
    fn unsupported() -> Self;
    fn disconnected() -> Self;
    /// `what` became of a preset, because of this.
    fn after(self, what: String) -> Self;
    /// The device has answered, so there is still a connection.
    fn is_refusal(&self) -> bool;
    /// The device hasn't answered in time.
    fn is_silence(&self) -> bool;
}

/// A device, as the work on whole presets needs it. The caller sees to it that nobody
/// else changes presets meanwhile, except by the buttons or the remote control.
pub trait Controller: Sync {
    type Error: Failure;

    fn profile(&self) -> &DeviceProfile;
    fn unfinished(&self) -> MutexGuard<'_, UnfinishedWork>;
    /// Another one after a lost connection, once the device has answered again.
    fn connection(&self) -> u64;
    fn now(&self) -> Instant;
    fn random_token(&self) -> Result<Token, Self::Error>;
    fn warn(&self, message: &str);
    fn pause(&self, time: Duration) -> impl Future<Output = ()> + Send;

    /// `unfinished` learns the active preset from it.
    fn status(&self) -> impl Future<Output = Result<MasterStatusRaw, Self::Error>> + Send;
    /// Send a command, for a `program` on a bridge or for this controller itself. Returns
    /// the answer if the device acknowledges it.
    fn send(
        &self,
        program: Option<u32>,
        request: &[u8],
        what: &str,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;
    /// The answer to a question about the signal processor.
    fn dsp_version(&self) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;
    fn verify_program(&self) -> impl Future<Output = Result<u8, Self::Error>> + Send;
    /// Returns the active preset after the change: another one if someone has selected
    /// it at the same moment.
    fn select(&self, preset: u8, mode: u8) -> impl Future<Output = Result<u8, Self::Error>> + Send;
    /// Mute or unmute for a repair, and not because someone wants it.
    fn mute(&self, muted: bool) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// Restart the device and wait until it answers. An error if only another controller can
    /// go on after that.
    fn restart(&self) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// `unfinished` learns the tokens. A model without tokens has none.
    fn read_tokens(&self) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// Write the tokens of presets that follow one another. `unfinished` learns them.
    fn write_tokens(
        &self,
        first: u8,
        tokens: &[Token],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Whether the presets can be read as they are stored. An error if the device was too
    /// busy to tell.
    fn shows_presets(&self) -> impl Future<Output = Result<bool, Self::Error>> + Send;
    /// The stored settings of a preset, on a device that shows them.
    fn stored_preset(
        &self,
        preset: u8,
    ) -> impl Future<Output = Result<PresetShadowState, Self::Error>> + Send;
    fn read_flash(
        &self,
        at: u32,
        count: u8,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;

    /// The contents of `preset` are about to change as a whole.
    fn give_up_knowledge_of(&self, preset: u8) -> impl Future<Output = ()> + Send;
    /// This is what `preset` holds now.
    fn remember(&self, preset: u8, contents: PresetShadowState) -> impl Future<Output = ()> + Send;
    /// The device has copied its first preset to all others.
    fn finish_preset_copy(&self) -> impl Future<Output = ()> + Send;
}

/// Finish work that never has to wait, because every call of its controller blocks. What it
/// keeps in mind meanwhile would be much for a small stack.
pub fn run_now<F: Future>(work: F) -> F::Output {
    let mut work = Box::into_pin(Box::new(work));
    match work.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(done) => done,
        Poll::Pending => unreachable!("a blocking controller never waits"),
    }
}

/// Look for what work that broke off has left behind, here or in another controller.
pub async fn find<C: Controller>(device: &C) -> Result<BrokenWrites, C::Error> {
    let status = note_state(device).await?;
    device.read_tokens().await?;
    if !status.is_muted() {
        device.unfinished().give_up_own_mute();
    }
    let mut is_silent = is_silent(device).await?;
    if is_silent || device.unfinished().has_suspect() {
        is_silent = explain_silence(device, status.preset, is_silent).await?;
    }
    let now = device.now();
    let mut work = device.unfinished();
    let mut broken = BrokenWrites::new(&work, now);
    broken.is_silent = is_silent;
    if broken.is_in_order() {
        work.trust();
    }
    Ok(broken)
}

async fn note_state<C: Controller>(device: &C) -> Result<MasterStatusRaw, C::Error> {
    let status = device.status().await?;
    let connection = device.connection();
    device.unfinished().note_connection(connection);
    Ok(status)
}

/// Whether the signal processor stands still. A model that never says that it runs
/// counts as running once everything was done for that.
pub async fn is_silent<C: Controller>(device: &C) -> Result<bool, C::Error> {
    if default_image(device).is_none() {
        return Ok(false);
    }
    let is_expected = device.unfinished().expects_processor();
    let checks = if is_expected { PROCESSOR_CHECKS } else { 1 };
    Ok(!processor_runs(device, checks).await? && is_expected)
}

/// The signal processor stands still, or did at the start: a block may have been open when
/// the device was switched off. Without a mark, only a filter made of two tells in which
/// preset. If there is none, it was most likely the selected one. Returns whether the
/// signal processor still stands still.
async fn explain_silence<C: Controller>(
    device: &C,
    selected: u8,
    mut is_silent: bool,
) -> Result<bool, C::Error> {
    let is_shown = shows_presets(device).await?;
    if is_silent && device.unfinished().has_run_here() {
        device.unfinished().drop_suspect();
        if is_shown && torn_in(device, selected).await?.stops_processor() {
            device.unfinished().note_torn(selected);
        }
        return Ok(true);
    }
    let presets = all_presets(device);
    for preset in presets.iter().copied().filter(|_| is_shown) {
        let is_known = device.unfinished().is_marked(preset);
        if !is_known && torn_in(device, preset).await?.count() > 0 {
            device.unfinished().note_torn(preset);
        }
    }
    {
        let mut work = device.unfinished();
        let is_begun = |preset: &u8| {
            work.is_marked(*preset) || work.mark_of(*preset).is_some_and(needs_mending)
        };
        let is_explained = presets.iter().any(is_begun) || work.is_in_pieces(selected);
        if is_explained && !work.is_suspect_confirmed() {
            work.drop_suspect();
            return Ok(is_silent);
        }
        if is_silent {
            work.note_suspect(selected);
        }
    }
    if is_silent {
        is_silent = !processor_starts(device).await?;
    }
    if is_silent {
        device.unfinished().confirm_suspect();
    } else {
        device.status().await?;
        device.unfinished().convict_suspect();
    }
    Ok(is_silent)
}

/// Put in order what `find` has found. Afterwards the selected preset plays, unless it
/// stays partly written.
pub async fn repair<C: Controller>(device: &C, broken: &BrokenWrites) -> Result<(), C::Error> {
    let mut job = Job::begin(device, broken).await?;
    let selected = job.start;
    let mended = job.mend().await;
    job.conclude(mended, selected).await?;
    if device.unfinished().owed().is_empty() {
        return Ok(());
    }
    Err(C::Error::refused(
        "the device keeps tokens that are wrong by now".into(),
    ))
}

/// Mute a device that may play a preset which is only partly written. Whoever wants to
/// hear it all the same can unmute the device: that stays as it is.
pub async fn mute_mixture<C: Controller>(device: &C) -> Result<MasterStatusRaw, C::Error> {
    mute_for(device, &BrokenWrites::default()).await
}

async fn mute<C: Controller>(device: &C, status: &MasterStatusRaw) -> Result<(), C::Error> {
    if !status.is_muted() {
        device.unfinished().note_own_mute();
        device.mute(true).await?;
    }
    Ok(())
}

/// For before the settings of `presets` are written one by one. One of them that is only
/// partly written, or stops the signal processor, gets the defaults first. If that is the
/// selected one, the device is muted afterwards, because nobody has asked for the defaults.
/// Settings are only stored while the signal processor runs, but a model that never says so
/// counts as running.
pub async fn prepare<C: Controller>(device: &C, presets: &[u8]) -> Result<(), C::Error> {
    let has_image = default_image(device).is_some();
    let is_ready = |broken: &BrokenWrites| {
        let is_whole = |preset: &u8| !has_image || !broken.is_in_pieces(*preset);
        !broken.is_silent && presets.iter().all(is_whole)
    };
    device.unfinished().take_over();
    end_open_blocks(device).await?;
    let broken = find(device).await?;
    if broken.is_in_order() && is_ready(&broken) {
        return Ok(());
    }
    let mut job = Job::begin(device, &broken).await?;
    if !broken.marked().all(|preset| presets.contains(&preset))
        && let Err(err) = job.mend().await
    {
        if !err.is_refusal() {
            return Err(err);
        }
        device.warn(&err.to_string());
    }
    let mut unusable = presets.to_vec();
    unusable.retain(|preset| {
        let work = device.unfinished();
        has_image && (work.is_in_pieces(*preset) || work.stopped_by() == Some(*preset))
    });
    if unusable.contains(&job.start) {
        job.mute_for_now().await?;
        job.keeps_mute = true;
    }
    let written = if unusable.is_empty() {
        Ok(())
    } else {
        job.reset(&unusable, None).await
    };
    let selected = job.start;
    match job.conclude(written, selected).await {
        Err(err) if err.is_refusal() && is_ready(&find(device).await?) => {
            device.warn(&err.to_string());
            Ok(())
        }
        prepared => prepared,
    }
}

/// Fill `presets` with the defaults, and load the first of them. If someone selects
/// another one meanwhile, that one is loaded instead. They get `token`, or new ones.
pub async fn reset<C: Controller>(
    device: &C,
    presets: &[u8],
    token: Option<Token>,
) -> Result<(), C::Error> {
    if default_image(device).is_none() {
        return Err(Failure::unsupported());
    }
    device.unfinished().take_over();
    let broken = match find(device).await {
        Err(err) if err.is_refusal() => {
            device.warn(&format!(
                "reset without a check of the other presets: {err}"
            ));
            BrokenWrites::default()
        }
        broken => broken?,
    };
    let mut job = Job::begin(device, &broken).await?;
    let written = job.reset(presets, token).await;
    job.conclude(written, presets[0]).await
}

/// Let the device copy its first preset to all others, the only copy it can make.
pub async fn copy_first<C: Controller>(device: &C) -> Result<(), C::Error> {
    device.unfinished().take_over();
    let broken = find(device).await?;
    let mut job = Job::begin(device, &broken).await?;
    let selected = job.start;
    let copied = job.copy().await;
    job.conclude(copied, selected).await
}

/// For before `program` lets the device copy its first preset to all others. The marks
/// tell if that breaks off. Returns the tokens from before.
pub async fn begin_copy<C: Controller>(
    device: &C,
    program: u32,
) -> Result<BTreeMap<u8, Token>, C::Error> {
    device.read_tokens().await?;
    let has_tokens = device.profile().has_tokens();
    let mut before = device.unfinished().tokens();
    before.retain(|preset, _| has_tokens && *preset != COPIED_PRESET);
    let copies: Vec<u8> = before.keys().copied().collect();
    match mark(device, &copies, UNFINISHED_COPY_TOKEN).await {
        Err(err) if err.is_refusal() => {
            device.warn(&format!("a copy can't be marked as begun: {err}"));
        }
        marked => marked?,
    }
    let now = device.now();
    device.unfinished().note_begun(program, copies, now);
    Ok(before)
}

/// The device has made that copy, or refused it.
pub async fn end_copy<C: Controller>(
    device: &C,
    before: BTreeMap<u8, Token>,
    is_made: bool,
) -> Result<(), C::Error> {
    for (preset, token) in before {
        let token = if is_made {
            device.random_token()?
        } else {
            token
        };
        note_whole(device, preset, Some(token))?;
    }
    pay(device).await
}

/// For before `program` gets its `payload` through to the device. A block that it begins is
/// only announced here, and noted once `begin_block_for` knows where it goes.
pub fn note_sent<C: Controller>(device: &C, program: u32, payload: &[u8]) {
    let has_tokens = device.profile().has_tokens();
    let now = device.now();
    let mut work = device.unfinished();
    if commands::begins_preset_block(payload) {
        work.announce(program, now);
    } else {
        work.note_sent(Some(program), payload, has_tokens, now);
    }
}

/// For a `packet` with which `program` begins a block. The preset it is meant for is
/// selected again if someone has just picked another one on the device, and gets a mark
/// first. Returns the device's answer.
pub async fn begin_block_for<C: Controller>(
    device: &C,
    program: u32,
    packet: &[u8],
) -> Result<Vec<u8>, C::Error> {
    let &[_, id, ref head @ ..] = packet else {
        return Err(C::Error::refused("this is no block of a preset".into()));
    };
    let active = device.status().await?.preset;
    let now = device.now();
    let target = device.unfinished().target_of(program, now);
    let preset = target.unwrap_or(active);
    let mut job = Job::new(device, Some(program), active);
    job.read_heads(&[id], head.len()).await?;
    mark_as_begun(device, preset).await?;
    device.give_up_knowledge_of(preset).await;
    let begun = job.begin_block(preset, id, head).await;
    if begun.as_ref().is_err_and(Failure::is_refusal) {
        pay(device).await?;
    }
    begun
}

/// Until the program that writes `preset` has finished it, the mark tells any controller,
/// also after a restart.
async fn mark_as_begun<C: Controller>(device: &C, preset: u8) -> Result<(), C::Error> {
    if !device.profile().has_tokens() {
        return Ok(());
    }
    read_unknown_tokens(device).await;
    let token = device.unfinished().tokens().get(&preset).copied();
    let Some(token) = token.filter(|_| !device.unfinished().is_marked(preset)) else {
        return Ok(());
    };
    device.unfinished().expect_block(preset, token);
    match write_tokens(device, &BTreeMap::from([(preset, UNFINISHED_SAVE_TOKEN)])).await {
        Err(err) if err.is_refusal() => {
            device.unfinished().owe(preset, token);
            device.warn(&format!("preset {preset} can't be marked as begun: {err}"));
            Ok(())
        }
        marked => marked,
    }
}

/// The device has taken `payload` from `program`. If that completes a preset, it gets a new
/// token. One that the program writes itself replaces it.
pub async fn note_taken<C: Controller>(
    device: &C,
    program: u32,
    payload: &[u8],
) -> Result<(), C::Error> {
    let complete = {
        let mut work = device.unfinished();
        let written = work.note_taken(payload);
        written.or_else(|| work.note_loaded_by(program, payload))
    };
    let Some(preset) = complete else {
        return Ok(());
    };
    note_whole(device, preset, None)?;
    pay(device).await
}

/// `preset` is written completely. It gets `token` or a new one, if the model has tokens.
fn note_whole<C: Controller>(device: &C, preset: u8, token: Option<Token>) -> Result<(), C::Error> {
    let has_tokens = device.profile().has_tokens();
    let token = has_tokens.then(|| token.map_or_else(|| device.random_token(), Ok));
    device.unfinished().note_whole(preset, token.transpose()?);
    Ok(())
}

/// Another program may have left a block open before this device was connected here. If the
/// signal processor stands still because of that, it is left open for now: once it is ended,
/// a restart or the remote control gets the device to play, and nobody could tell any more
/// what had happened.
pub async fn end_open_blocks<C: Controller>(device: &C) -> Result<(), C::Error> {
    let status = note_state(device).await?;
    if is_silent(device).await? {
        device.unfinished().note_suspect(status.preset);
        return Ok(());
    }
    read_unknown_tokens(device).await;
    let now = device.now();
    let broken = BrokenWrites::new(&device.unfinished(), now);
    mute_for(device, &broken).await?;
    end_blocks(device).await
}

/// Mute the device before a repair, if it may play what is only partly written, or could
/// soon: when a block is ended, the remote control or a power failure can load any preset.
async fn mute_for<C: Controller>(
    device: &C,
    broken: &BrokenWrites,
) -> Result<MasterStatusRaw, C::Error> {
    let status = note_state(device).await?;
    let now = device.now();
    let may_play_mixture = device.unfinished().has_to_be_muted(now);
    if may_play_mixture || broken.is_silent || broken.marked().next().is_some() {
        mute(device, &status).await?;
    }
    if may_play_mixture {
        device.unfinished().note_muted();
    }
    Ok(status)
}

/// A device that has no block open may refuse to end one, or not answer at all. But if its
/// signal processor stands still, one probably is. A preset isn't complete because of this.
async fn end_blocks<C: Controller>(device: &C) -> Result<(), C::Error> {
    if default_image(device).is_none() && !device.unfinished().has_open_block() {
        return Ok(());
    }
    for block in BLOCKS {
        let is_open = device.unfinished().is_open(block);
        let may_be_open = is_open || device.unfinished().may_stand_still();
        let mut ended = cut_off(device, None, block).await;
        for _ in 1..END_ATTEMPTS {
            if !may_be_open || !ended.as_ref().is_err_and(Failure::is_refusal) {
                break;
            }
            device.pause(END_PAUSE).await;
            ended = cut_off(device, None, block).await;
        }
        match ended {
            Err(err) if is_open || !err.is_refusal() && !err.is_silence() => return Err(err),
            _ => device.unfinished().note_cut_off(block),
        }
    }
    Ok(())
}

/// End a block that nobody has written to its end.
async fn cut_off<C: Controller>(
    device: &C,
    program: Option<u32>,
    block: u8,
) -> Result<(), C::Error> {
    let end = commands::finish_flash_block(block);
    device.send(program, &end, "end preset block").await?;
    device.unfinished().note_cut_off(block);
    Ok(())
}

/// For before anything that would damage what a program is sending.
pub fn refuse_while_program_sends<C: Controller>(device: &C) -> Result<(), C::Error> {
    let now = device.now();
    let reason = {
        let work = device.unfinished();
        let is_unfinished = work.is_updating(now).then_some(FIRMWARE_IS_UNFINISHED);
        work.is_sending(now)
            .then_some(PROGRAM_IS_SENDING)
            .or(is_unfinished)
    };
    reason.map_or(Ok(()), |reason| Err(C::Error::conflict(reason.into())))
}

/// For before `preset` is loaded for someone, or copied to others.
pub async fn refuse_to_load<C: Controller>(device: &C, preset: u8) -> Result<(), C::Error> {
    refuse_while_program_sends(device)?;
    read_unknown_tokens(device).await;
    refuse_to_start(device, preset).await?;
    refuse_unless_whole(device, preset).await
}

/// For before the device loads `preset` for someone, which would start a signal processor
/// that stands still with a thump. If another preset stops it, or may do so, the device is
/// restarted with this one.
async fn refuse_to_start<C: Controller>(device: &C, preset: u8) -> Result<(), C::Error> {
    if default_image(device).is_none() || processor_runs(device, 1).await? {
        return Ok(());
    }
    let (stopped_by, stands_still) = {
        let work = device.unfinished();
        (work.stopped_by(), work.stands_still())
    };
    if stopped_by == Some(preset) {
        return Err(C::Error::conflict(doesnt_run_with(preset)));
    }
    let is_unexplained = stands_still && stopped_by.is_none();
    if is_unexplained && !runs_without_saying_so(device).await? {
        return Err(C::Error::conflict(STARTS_AGAIN.into()));
    }
    if !device.unfinished().may_stand_still() {
        return Ok(());
    }
    refuse_in_pieces(device, preset).await?;
    let broken = BrokenWrites {
        is_silent: true,
        ..find(device).await?
    };
    let job = Job::begin(device, &broken).await?;
    job.conclude(Ok(()), preset).await
}

/// Some models may never say that their signal processor runs. But only a running one can load
/// its settings again.
async fn runs_without_saying_so<C: Controller>(device: &C) -> Result<bool, C::Error> {
    if device.unfinished().tells_when_it_runs() {
        return Ok(false);
    }
    let reload = [commands::CMD_RELOAD_DSP_PARAM];
    match send(device, None, &reload, "load the preset again").await {
        Err(err) if !err.is_refusal() && !err.is_silence() => Err(err),
        Err(_) => Ok(false),
        Ok(_) => {
            device.unfinished().note_quiet_processor();
            Ok(true)
        }
    }
}

/// For before a signal is played. The device is muted if its preset is only partly
/// written, and could be far too loud if someone unmutes it.
pub async fn refuse_to_play<C: Controller>(device: &C) -> Result<(), C::Error> {
    refuse_while_program_sends(device)?;
    let selected = device.unfinished().selected();
    match selected {
        Some(preset) => refuse_unless_whole(device, preset).await,
        None => Ok(()),
    }
}

/// Nobody may play a preset that is only partly written, and what someone sets in it would
/// be gone once that is put in order.
pub async fn refuse_unless_whole<C: Controller>(device: &C, preset: u8) -> Result<(), C::Error> {
    refuse_while_stopped(device).await?;
    refuse_in_pieces(device, preset).await
}

/// While its signal processor stands still, the device refuses some settings, and loses
/// others although it acknowledges them.
pub async fn refuse_while_stopped<C: Controller>(device: &C) -> Result<(), C::Error> {
    if !has_stopped(device).await? {
        return Ok(());
    }
    let stopped_by = device.unfinished().stopped_by();
    let reason = stopped_by.map_or_else(|| STARTS_AGAIN.into(), doesnt_run_with);
    Err(C::Error::conflict(reason))
}

/// Whether the signal processor stands still. Asks the device only if something may have
/// stopped it since it last said that it runs.
pub async fn has_stopped<C: Controller>(device: &C) -> Result<bool, C::Error> {
    let tells_when_it_runs = device.profile().tells_when_it_runs();
    let may_have_stopped = device.unfinished().may_have_stopped(tells_when_it_runs);
    Ok(may_have_stopped && !processor_runs(device, 1).await?)
}

async fn refuse_in_pieces<C: Controller>(device: &C, preset: u8) -> Result<(), C::Error> {
    if device.unfinished().is_in_pieces(preset) {
        try_to_read_tokens(device).await;
    }
    let mark = device.unfinished().mark_of(preset);
    mark.map_or(Ok(()), |mark| {
        Err(C::Error::conflict(only_partly_written(preset, mark)))
    })
}

/// For before a `payload` of `program` is passed on. Refuses what would damage what another
/// program is sending, and what would load or copy a preset that isn't whole, or let it
/// pass for whole, unless `program` is still at work on it.
pub async fn refuse_from_bridge<C: Controller>(
    device: &C,
    program: u32,
    payload: &[u8],
) -> Result<(), C::Error> {
    let now = device.now();
    let refusal = device.unfinished().refusal(program, payload, now);
    if let Some(reason) = refusal {
        return Err(C::Error::conflict(reason.into()));
    }
    if let &[_, preset, ..] = payload
        && commands::loads_preset(payload)
    {
        refuse_to_start(device, preset).await?;
    }
    let presets = device.unfinished().needs_whole(program, payload);
    for preset in presets {
        refuse_unless_whole(device, preset).await?;
    }
    Ok(())
}

async fn try_to_read_tokens<C: Controller>(device: &C) {
    if let Err(err) = device.read_tokens().await {
        device.warn(&format!("cannot read the modification tokens: {err}"));
    }
}

pub async fn read_unknown_tokens<C: Controller>(device: &C) {
    if device.profile().has_tokens() && !device.unfinished().knows_tokens() {
        try_to_read_tokens(device).await;
    }
}

fn default_image<C: Controller>(device: &C) -> Option<&'static DefaultPresetImage> {
    default_preset_image_for_dsp(device.profile().dsp_version)
}

fn all_presets<C: Controller>(device: &C) -> Vec<u8> {
    (0..device.profile().presets).collect()
}

fn doesnt_run_with(preset: u8) -> String {
    format!("the signal processor doesn't run with preset {preset}; select another one or reset it")
}

fn keeps_changing<E: Failure>() -> E {
    E::refused("someone keeps selecting other presets".into())
}

/// If it says so, the record knows from then on that this model does. A device that refuses
/// to answer counts as running, unless it was found standing still before.
async fn processor_runs<C: Controller>(device: &C, checks: u32) -> Result<bool, C::Error> {
    let mut stands_still = false;
    for check in 0..checks {
        if check > 0 {
            device.pause(PROCESSOR_CHECK_INTERVAL).await;
        }
        match commands::signal_processor_runs(&device.dsp_version().await?) {
            Some(true) => {
                device.unfinished().note_running_processor();
                return Ok(true);
            }
            Some(false) => {
                let tells_when_it_runs = device.profile().tells_when_it_runs();
                let now = device.now();
                let mut work = device.unfinished();
                work.note_silent_processor(tells_when_it_runs, now);
                stands_still = true;
            }
            None => stands_still |= device.unfinished().stands_still(),
        }
    }
    Ok(!stands_still)
}

/// The same, but a device that has just started gets the time it needs.
async fn processor_starts<C: Controller>(device: &C) -> Result<bool, C::Error> {
    while !processor_runs(device, 1).await? {
        let now = device.now();
        let is_starting = {
            let work = device.unfinished();
            !work.has_run_here() && work.silence(now) < LONGEST_START
        };
        if !is_starting {
            return Ok(false);
        }
        device.pause(PROCESSOR_CHECK_INTERVAL).await;
    }
    Ok(true)
}

/// What Device Console checks after it has saved a preset.
async fn verify_program<C: Controller>(device: &C, after: &str) -> Result<(), C::Error> {
    let status = device.verify_program().await?;
    if eeprom::is_verify_program_ok(status) {
        return Ok(());
    }
    Err(C::Error::refused(format!(
        "verifyProgram failed after {after}: status=0x{status:02X} > 0x{:02X}",
        eeprom::VERIFY_PROGRAM_OK_MAX
    )))
}

async fn shows_presets<C: Controller>(device: &C) -> Result<bool, C::Error> {
    let shows_presets = device.shows_presets().await?;
    device.unfinished().note_shown(shows_presets);
    Ok(shows_presets)
}

fn places_of<C: Controller>(device: &C, preset: u8) -> Result<Places, C::Error> {
    stored::blocks_of(device.profile(), preset).ok_or_else(Failure::unsupported)
}

async fn read<C: Controller>(device: &C, at: u32, len: usize) -> Result<Vec<u8>, C::Error> {
    let mut bytes = Vec::with_capacity(len);
    while bytes.len() < len {
        let count = (len - bytes.len()).min(usize::from(commands::FLASH_FULL_ADDR_CHUNK_MAX));
        let part = device.read_flash(at + bytes.len() as u32, count as u8);
        bytes.extend(part.await?);
    }
    Ok(bytes)
}

/// On a device that shows its presets.
async fn torn_in<C: Controller>(device: &C, preset: u8) -> Result<Torn, C::Error> {
    let contents = device.stored_preset(preset).await?;
    Ok(Torn::find(device.profile(), &contents))
}

/// Send a command and take note of what it does.
async fn send<C: Controller>(
    device: &C,
    program: Option<u32>,
    request: &[u8],
    what: &str,
) -> Result<Vec<u8>, C::Error> {
    let has_tokens = device.profile().has_tokens();
    let now = device.now();
    device
        .unfinished()
        .note_sent(program, request, has_tokens, now);
    let answer = device.send(program, request, what).await;
    match &answer {
        Ok(_) => {
            device.unfinished().note_taken(request);
        }
        Err(err) if !err.is_refusal() => device.unfinished().note_lost(request),
        Err(_) => {}
    }
    answer
}

async fn write_tokens<C: Controller>(
    device: &C,
    tokens: &BTreeMap<u8, Token>,
) -> Result<(), C::Error> {
    if !device.profile().has_tokens() {
        return Ok(());
    }
    let tokens: Vec<_> = tokens.iter().collect();
    for run in tokens.chunk_by(|(before, _), (preset, _)| **before + 1 == **preset) {
        let first = *run[0].0;
        let run: Vec<Token> = run.iter().map(|(_, token)| **token).collect();
        device.write_tokens(first, &run).await?;
    }
    Ok(())
}

/// Write the tokens that are still owed. What the device refuses is left for the next look.
async fn pay<C: Controller>(device: &C) -> Result<(), C::Error> {
    let owed = device.unfinished().owed();
    match write_tokens(device, &owed).await {
        Err(err) if err.is_refusal() => {
            device.warn(&format!("the device keeps old tokens for now: {err}"));
            Ok(())
        }
        paid => paid,
    }
}

/// For before the contents of `presets` change. If the device refuses a mark, all of them
/// are to have the tokens from before.
async fn mark<C: Controller>(device: &C, presets: &[u8], mark: Token) -> Result<(), C::Error> {
    let before = device.unfinished().tokens();
    device.unfinished().note_marks(presets);
    let marks = presets.iter().map(|&preset| (preset, mark)).collect();
    let marked = write_tokens(device, &marks).await;
    if marked.as_ref().is_err_and(Failure::is_refusal) {
        owe(device, presets, &before);
    }
    marked
}

fn owe<C: Controller>(device: &C, presets: &[u8], tokens: &BTreeMap<u8, Token>) {
    let mut work = device.unfinished();
    for preset in presets {
        if let Some(token) = tokens.get(preset) {
            work.owe(*preset, *token);
        }
    }
}

/// After a refusal the rest can still be done. The first one is what is reported.
fn go_on<E: Failure>(outcome: &mut Result<(), E>, step: Result<(), E>) -> Result<(), E> {
    match step {
        Err(err) if err.is_refusal() => {
            if outcome.is_ok() {
                *outcome = Err(err);
            }
            Ok(())
        }
        step => step,
    }
}
