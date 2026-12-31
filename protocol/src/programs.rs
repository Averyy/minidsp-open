//! Programs on the TCP bridge and the raw WebSocket, and work on the device that
//! takes several commands. Whoever stops in the middle of it leaves something
//! behind that has to be put in order.

use crate::commands::*;
use crate::sequence::{PACKETS_APART, awaits_next_packet};
use crate::snapshot::{
    PARTLY_WRITTEN_TOKEN, UNFINISHED_COPY_TOKEN, UNFINISHED_RESET_TOKEN, UNFINISHED_SAVE_TOKEN,
    is_unfinished, needs_mending,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// A program that stops in the middle of a preset for this long has given up, even if
/// it stays connected.
const LONGEST_SILENCE: Duration = Duration::from_secs(60);
/// A device with only a part of a firmware may not start any more. For this long, nobody
/// but a program on a bridge restarts it, and the firmware can be sent again.
const LONGEST_UPDATE_PAUSE: Duration = Duration::from_secs(10 * 60);
/// The values and the bypass switches.
const BLOCKS_OF_A_PRESET: usize = 2;
/// If the signal processor doesn't run after so many, the selected preset stops it. The
/// device may not have got the first one.
const RESTARTS: u32 = 2;

pub const PROGRAM_IS_SENDING: &str =
    "another program is writing a preset, FIR filter or firmware; try again when it is done";
pub const FIRMWARE_IS_UNFINISHED: &str =
    "the device may have only a part of its new firmware; write that again, or wait 10 minutes";

type Token = [u8; 4];

/// Why nobody can use or change `preset`, which has this `mark`.
pub fn only_partly_written(preset: u8, mark: Token) -> String {
    let way_out = if needs_mending(mark) {
        "that is being put in order, try again in a minute"
    } else {
        "save it again, restore a backup or reset it"
    };
    format!("preset {preset} is only partly written; {way_out}")
}

/// A program connected to the TCP bridge or WebSocket. One that reads or writes
/// the modification tokens looks after them itself, for as long as it is
/// connected.
#[derive(Debug)]
pub struct BridgeProgram {
    id: u32,
    keeps_tokens: bool,
}

impl Default for BridgeProgram {
    fn default() -> Self {
        static PROGRAMS: AtomicU32 = AtomicU32::new(0);
        Self {
            id: PROGRAMS.fetch_add(1, Ordering::Relaxed),
            keeps_tokens: false,
        }
    }
}

impl BridgeProgram {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Whether the program looks after the tokens itself, now that it has sent
    /// `payload`.
    pub fn keeps_tokens(&mut self, payload: &[u8]) -> bool {
        self.keeps_tokens |= touches_tokens(payload);
        self.keeps_tokens
    }
}

/// The preset a device has loaded, and what became of that one since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loaded {
    pub(crate) preset: u8,
    /// `preset` has new contents now.
    pub(crate) is_outdated: bool,
    /// Whether it was only partly written then. None: just as it is stored now.
    is_partly_written: Option<bool>,
    /// The device may have been switched off since. Then it plays the selected preset.
    is_doubtful: bool,
    /// The device was muted because of it. If it isn't any more, someone wants to hear it.
    pub(crate) was_muted: bool,
}

impl Loaded {
    fn new(preset: u8) -> Self {
        Self {
            preset,
            is_outdated: false,
            is_partly_written: None,
            is_doubtful: false,
            was_muted: false,
        }
    }
}

/// The preset a program has selected, or has begun to write.
#[derive(Debug, Clone, Copy)]
struct Target {
    program: u32,
    preset: u8,
    since: Instant,
}

/// The preset that was selected when the signal processor was found standing still.
#[derive(Debug, Clone, Copy)]
struct Suspect {
    preset: u8,
    /// The device has had enough time to start.
    is_confirmed: bool,
}

/// The device was muted for a repair and is to play again after it.
#[derive(Debug, Clone, Copy)]
struct OwnMute {
    /// Until then it played this preset although that one is only partly written, because
    /// someone wanted to hear it.
    wanted: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
struct OpenBlock {
    id: u8,
    /// The preset it goes to.
    preset: Option<u8>,
    /// Nobody knows whether the device got one of its packets. The next one could end up
    /// in the wrong place.
    is_damaged: bool,
}

/// What was known before a block was begun.
#[derive(Debug, Clone, Default)]
pub struct BeforeBlock {
    begun: Option<BTreeSet<u8>>,
    open_block: Option<OpenBlock>,
    owed: Option<Token>,
}

/// What a device has stored and loaded, as far as someone has begun to change it and
/// may not have finished.
#[derive(Debug, Clone, Default)]
pub struct UnfinishedWork {
    /// The connection on which somebody last looked.
    connection: Option<u64>,
    /// The program that is at it. Nobody, if that one is gone.
    program: Option<u32>,
    /// The program that sent the latest part of a preset, FIR filter or firmware, and when.
    sender: Option<(u32, Instant)>,
    /// When the latest packet of a firmware was sent. None once the device has started since
    /// and answers.
    firmware_at: Option<Instant>,
    target: Option<Target>,
    /// The active preset.
    selected: Option<u8>,
    loaded: Option<Loaded>,
    /// The tokens as the device has them.
    tokens: BTreeMap<u8, Token>,
    are_tokens_read: bool,
    /// Tokens that were sent, in case the answer to that got lost.
    unconfirmed: BTreeMap<u8, Token>,
    /// What is still to be written in place of tokens that are wrong by now.
    owed: BTreeMap<u8, Token>,
    /// Presets that may only be written in part, each with its complete blocks. Some of
    /// them have no mark yet.
    begun: BTreeMap<u8, BTreeSet<u8>>,
    /// The block that was begun last. Until it is ended, the device loads no preset.
    open_block: Option<OpenBlock>,
    own_mute: Option<OwnMute>,
    suspect: Option<Suspect>,
    /// Whether the presets can be read, once the device was asked on this connection.
    shows_presets: Option<bool>,
    /// Since the device last named the active preset, a block was open or presets were
    /// copied. One that was picked in that time may not be loaded, or not as it is stored.
    was_busy: bool,
    /// The preset with which the device was restarted because its signal processor stood
    /// still, and how often that hasn't helped.
    restarts: Option<(u8, u32)>,
    /// This model tells when its signal processor runs.
    tells_when_it_runs: bool,
    /// The signal processor has said on this connection that it runs.
    has_run_here: bool,
    /// It has said so, and nothing has happened since that could have stopped it.
    is_running: bool,
    /// Since then it hasn't said so any more, or not yet.
    silent_since: Option<Instant>,
    /// It runs all the same.
    runs_without_a_word: bool,
    /// Nothing gets it to say that it runs, but this model may never do.
    is_silence_accepted: bool,
}

impl UnfinishedWork {
    pub const fn new() -> Self {
        Self {
            connection: None,
            program: None,
            sender: None,
            firmware_at: None,
            target: None,
            selected: None,
            loaded: None,
            tokens: BTreeMap::new(),
            are_tokens_read: false,
            unconfirmed: BTreeMap::new(),
            owed: BTreeMap::new(),
            begun: BTreeMap::new(),
            open_block: None,
            own_mute: None,
            suspect: None,
            shows_presets: None,
            was_busy: false,
            restarts: None,
            tells_when_it_runs: false,
            has_run_here: false,
            is_running: false,
            runs_without_a_word: false,
            is_silence_accepted: false,
            silent_since: None,
        }
    }

    /// For before anybody goes by what is known here. On a new connection, the device can
    /// play something else, and its signal processor may have been revived.
    pub fn note_connection(&mut self, connection: u64) {
        if self.connection.replace(connection) != Some(connection) {
            if let Some(loaded) = &mut self.loaded {
                loaded.is_doubtful = true;
                loaded.was_muted = false;
            }
            if let Some(mute) = &mut self.own_mute {
                mute.wanted = None;
            }
            self.are_tokens_read = false;
            self.shows_presets = None;
            self.note_started();
        }
    }

    /// Its signal processor may run by now, or not any more.
    fn note_started(&mut self) {
        self.has_run_here = false;
        self.is_running = false;
        self.silent_since = None;
        self.runs_without_a_word = false;
        self.is_silence_accepted = false;
    }

    /// The next connection is a new one, even if it has the same number.
    pub fn note_disconnected(&mut self) {
        self.connection = None;
    }

    /// The device says that `preset` is the active one. If nobody here has selected it,
    /// someone has picked it on the device or its remote control. That loads it, unless the
    /// device was busy, maybe with a block that nobody here knows of yet.
    pub fn note_active(&mut self, preset: u8) {
        let was_busy = std::mem::replace(&mut self.was_busy, self.open_block.is_some());
        let is_doubtful = was_busy || self.is_doubtful();
        if self.selected.is_none() {
            self.selected = Some(preset);
            self.loaded = Some(Loaded::new(preset));
        } else if self.selected != Some(preset) {
            self.note_selected(self.loaded(), preset, !was_busy);
            if let Some(loaded) = &mut self.loaded {
                loaded.is_doubtful = is_doubtful;
            }
        }
    }

    pub fn selected(&self) -> Option<u8> {
        self.selected
    }

    /// `selected` became the active preset, by a command that `loads` it or one that
    /// doesn't. Until then the device played `before`.
    pub fn note_selected(&mut self, before: Option<Loaded>, selected: u8, loads: bool) {
        self.selected = Some(selected);
        self.is_running = false;
        self.loaded = before;
        if loads && self.open_block.is_none() {
            self.loaded = Some(Loaded::new(selected));
        }
        self.settle();
    }

    /// What plays while someone selects another preset. If there are two possibilities,
    /// the worse one.
    pub fn loaded(&self) -> Option<Loaded> {
        let mut loaded = self.loaded?;
        if loaded.is_doubtful {
            loaded.is_partly_written = Some(self.may_play_mixture());
            loaded.is_outdated |= self.selected != Some(loaded.preset);
            loaded.is_doubtful = false;
        }
        Some(loaded)
    }

    pub fn is_selected_loaded(&self) -> bool {
        self.loaded
            .is_none_or(|loaded| self.selected == Some(loaded.preset) && !loaded.is_outdated)
    }

    /// For before the contents of `preset` change as a whole. What plays stays what it is.
    fn keep_loaded(&mut self, preset: u8) {
        let Some(loaded) = self.loaded else { return };
        if loaded.preset == preset || loaded.is_doubtful && self.selected == Some(preset) {
            let plays_mixture = self.may_play_mixture();
            self.loaded = self.loaded();
            if let Some(loaded) = &mut self.loaded {
                loaded.is_partly_written.get_or_insert(plays_mixture);
            }
        }
    }

    /// If `preset` plays, that is no longer what is stored in it.
    fn note_changed(&mut self, preset: u8) {
        if let Some(loaded) = &mut self.loaded {
            loaded.is_outdated |= loaded.preset == preset;
        }
    }

    /// The device has started, and loaded the selected preset if it could.
    pub fn note_restarted(&mut self) {
        self.note_started();
        self.loaded = self.selected.map(Loaded::new);
        self.settle();
    }

    /// The device answers, and it has started at this time.
    pub fn note_start_at(&mut self, start: Instant) {
        if self.firmware_at.take_if(|at| *at <= start).is_some() {
            self.sender = None;
        }
    }

    /// Whether the device may play something else than what is known here.
    pub fn is_doubtful(&self) -> bool {
        self.loaded.is_some_and(|loaded| loaded.is_doubtful)
    }

    /// Everything was found in order, so the device plays what is known here.
    pub fn trust(&mut self) {
        if let Some(loaded) = &mut self.loaded {
            loaded.is_doubtful = false;
        }
    }

    /// The preset that plays was only partly written when it was loaded.
    fn plays_mixture(&self) -> bool {
        self.loaded.is_some_and(|loaded| {
            let is_stored_so = || self.is_in_pieces(loaded.preset);
            loaded.is_partly_written.unwrap_or_else(is_stored_so)
        })
    }

    /// The same, or nobody knows.
    pub fn may_play_mixture(&self) -> bool {
        let selected = self.selected.filter(|_| self.is_doubtful());
        self.plays_mixture() || selected.is_some_and(|preset| self.is_in_pieces(preset))
    }

    /// While a program is at work, what is only possible is no reason to interfere.
    pub fn has_to_be_muted(&self, now: Instant) -> bool {
        let was_muted = self.loaded.is_some_and(|loaded| loaded.was_muted);
        let plays_mixture = if self.has_program(now) {
            self.plays_mixture()
        } else {
            self.may_play_mixture()
        };
        plays_mixture && !was_muted
    }

    /// The device is muted because of what it plays, or someone wants to hear that all the
    /// same.
    pub fn note_muted(&mut self) {
        self.loaded = self.loaded();
        if let Some(loaded) = &mut self.loaded {
            loaded.was_muted = true;
        }
    }

    /// The device has these tokens. One that nobody here has written comes from another
    /// controller. If it replaces a mark, that controller has finished the preset.
    pub fn note_tokens(&mut self, read: impl IntoIterator<Item = (u8, Token)>) {
        self.are_tokens_read = true;
        for (preset, token) in read {
            let before = self.tokens.get(&preset).copied();
            let is_own = self.unconfirmed.remove(&preset) == Some(token);
            if before != Some(token) && is_own {
                self.note_written_token(preset, token);
            } else if before != Some(token) {
                if before.is_some_and(is_unfinished) && !is_unfinished(token) {
                    self.note_finished_elsewhere(preset);
                }
                if before.is_some() {
                    self.owed.remove(&preset);
                }
                self.tokens.insert(preset, token);
            }
        }
        self.owed
            .retain(|preset, token| self.tokens.get(preset) != Some(token));
    }

    /// It has loaded the preset as well, or does so in a moment. What the device was muted
    /// for isn't played until then.
    fn note_finished_elsewhere(&mut self, preset: u8) {
        if self.own_mute.is_some() {
            self.keep_loaded(preset);
            self.note_changed(preset);
        } else if self.loaded.is_some_and(|loaded| loaded.preset == preset) {
            self.loaded = Some(Loaded::new(preset));
        }
        self.begun.remove(&preset);
    }

    fn note_written_token(&mut self, preset: u8, token: Token) {
        self.tokens.insert(preset, token);
        if !needs_mending(token) {
            self.owed.remove(&preset);
            if self.open_block.is_none() {
                self.begun.remove(&preset);
            }
        }
    }

    /// Whether someone has read them on this connection.
    pub fn knows_tokens(&self) -> bool {
        self.are_tokens_read
    }

    /// The tokens as they are to be. A wrong one doesn't count until it is replaced.
    pub fn tokens(&self) -> BTreeMap<u8, Token> {
        let mut tokens = self.tokens.clone();
        tokens.extend(&self.owed);
        tokens
    }

    pub fn owed(&self) -> BTreeMap<u8, Token> {
        self.owed.clone()
    }

    /// The device may have these, but hasn't said so.
    pub fn unconfirmed(&self) -> BTreeMap<u8, Token> {
        self.unconfirmed.clone()
    }

    /// `preset` is to have `token` from now on, whenever the device takes it.
    pub fn owe(&mut self, preset: u8, token: Token) {
        if self.tokens.get(&preset) == Some(&token) {
            self.owed.remove(&preset);
        } else {
            self.owed.insert(preset, token);
        }
    }

    /// For before `preset` gets a mark because a block of it is about to begin. If nothing
    /// comes of that, it is to have `token` again.
    pub fn expect_block(&mut self, preset: u8, token: Token) {
        self.owed.insert(preset, token);
    }

    /// Whether the device has a mark for `preset` that says that something is left to be
    /// done.
    pub fn is_marked(&self, preset: u8) -> bool {
        self.tokens
            .get(&preset)
            .is_some_and(|token| needs_mending(*token))
    }

    /// `preset` was written completely, and gets `token`. None on a model without tokens.
    pub fn note_whole(&mut self, preset: u8, token: Option<Token>) {
        self.begun.remove(&preset);
        self.suspect.take_if(|suspect| suspect.preset == preset);
        self.restarts
            .take_if(|(stopped_by, _)| *stopped_by == preset);
        if let Some(token) = token {
            self.owe(preset, token);
        }
        self.settle();
    }

    /// For before these `presets` get a mark because their contents are about to change.
    pub fn note_marks(&mut self, presets: &[u8]) {
        for preset in presets {
            self.keep_loaded(*preset);
            self.owed.remove(preset);
        }
    }

    /// `preset` is only partly written, although nobody here has begun it.
    pub fn note_torn(&mut self, preset: u8) {
        self.begun.entry(preset).or_default();
        self.suspect.take_if(|suspect| suspect.preset == preset);
    }

    /// The mark of a preset that isn't written completely.
    pub fn mark_of(&self, preset: u8) -> Option<Token> {
        let token = self.owed.get(&preset).or(self.tokens.get(&preset)).copied();
        let mark = token.filter(|token| is_unfinished(*token));
        let is_begun = self.begun.contains_key(&preset);
        let own = is_begun.then_some(UNFINISHED_SAVE_TOKEN);
        mark.filter(|mark| needs_mending(*mark)).or(own).or(mark)
    }

    pub fn is_in_pieces(&self, preset: u8) -> bool {
        self.mark_of(preset).is_some()
    }

    pub fn is_any_in_pieces(&self) -> bool {
        let marked = self.tokens.keys().chain(self.begun.keys());
        marked.copied().any(|preset| self.is_in_pieces(preset))
    }

    /// For before `payload` is sent, because its answer can get lost. A block goes to the
    /// active preset. Without tokens nobody could tell for long that a preset is only
    /// partly written, so there it isn't noted. Another controller announces its work on
    /// presets with their tokens.
    pub fn note_sent(
        &mut self,
        program: Option<u32>,
        payload: &[u8],
        has_tokens: bool,
        now: Instant,
    ) {
        match *payload {
            [
                CMD_WRITE_FLASH_BLOCK,
                block @ (BLOCK_PRESET_VALUES | BLOCK_PRESET_BYPASS),
                ..,
            ] => {
                if let Some(preset) = self.selected.filter(|_| has_tokens) {
                    self.keep_loaded(preset);
                    self.begun.entry(preset).or_default().remove(&block);
                    self.owed.remove(&preset);
                }
                self.open_block = Some(OpenBlock {
                    id: block,
                    preset: self.selected,
                    is_damaged: false,
                });
                self.was_busy = true;
                self.program = program;
                self.aim(program, self.selected, now);
            }
            [CMD_WRITE_FLASH, ..] => {
                let mut tokens = written_tokens(payload);
                self.unconfirmed.extend(tokens.iter().copied());
                tokens.retain(|&(_, token)| needs_mending(token));
                if program.is_none() || tokens.is_empty() {
                    return;
                }
                for (preset, _) in tokens {
                    self.keep_loaded(preset);
                    self.begun.entry(preset).or_default();
                    self.owed.remove(&preset);
                }
                self.program = program;
            }
            [CMD_COPY_PRESET, ..] => {
                let loaded = self.loaded.map(|loaded| loaded.preset);
                for preset in [self.selected, loaded].into_iter().flatten() {
                    if preset != COPIED_PRESET {
                        self.keep_loaded(preset);
                        self.note_changed(preset);
                    }
                }
                if !self.is_selected_loaded() {
                    self.program = program;
                }
                self.was_busy = true;
                return;
            }
            [CMD_SET_CONFIG, preset, ..] => {
                self.aim(program, Some(preset), now);
                return;
            }
            [CMD_SET_MUTE, ..] => {
                self.own_mute = None;
                return;
            }
            [
                CMD_WRITE_FLASH_BLOCK | CMD_FINISH_FLASH_BLOCK | CMD_FIR_LOAD_START,
                ..,
            ] => {}
            _ if is_firmware_packet(payload) => self.firmware_at = Some(now),
            _ if awaits_next_packet(payload) => {}
            _ => return,
        }
        self.sender = program.map(|program| (program, now));
    }

    fn aim(&mut self, program: Option<u32>, preset: Option<u8>, now: Instant) {
        if let (Some(program), Some(preset)) = (program, preset) {
            self.target = Some(Target {
                program,
                preset,
                since: now,
            });
        }
    }

    /// The preset that `program` means when it begins a block, even if someone has picked
    /// another one on the remote control since. None: the active one.
    pub fn target_of(&self, program: u32, now: Instant) -> Option<u8> {
        let target = self.target.filter(|target| target.program == program)?;
        let is_at_it = self.is_writing(program, target.preset) && self.is_sending(now);
        let has_just_begun = now.saturating_duration_since(target.since) < PACKETS_APART;
        (is_at_it || has_just_begun).then_some(target.preset)
    }

    /// `program` is about to begin a block. That takes several commands, and nobody else
    /// may select a preset between them.
    pub fn announce(&mut self, program: u32, now: Instant) {
        self.sender = Some((program, now));
    }

    /// `program` is about to replace these `presets`.
    pub fn note_begun(
        &mut self,
        program: u32,
        presets: impl IntoIterator<Item = u8>,
        now: Instant,
    ) {
        for preset in presets {
            self.keep_loaded(preset);
            self.begun.entry(preset).or_default();
        }
        self.leave_to(program, now);
    }

    /// For before a block of `preset` is begun.
    pub fn before_block(&self, preset: u8) -> BeforeBlock {
        BeforeBlock {
            begun: self.begun.get(&preset).cloned(),
            open_block: self.open_block,
            owed: self.owed.get(&preset).copied(),
        }
    }

    /// Nothing has come of the block that was begun: the device has refused it, or `preset`
    /// has got back what it had.
    pub fn undo_block(&mut self, preset: u8, before: BeforeBlock) {
        self.open_block = before.open_block;
        match before.begun {
            Some(blocks) => self.begun.insert(preset, blocks),
            None => self.begun.remove(&preset),
        };
        if let Some(token) = before.owed {
            self.owe(preset, token);
        }
        self.settle();
    }

    /// The device has acknowledged `payload`. A preset is written completely when its two
    /// blocks are, or when it gets a token that isn't a mark. Returns the preset whose
    /// second block is complete with this.
    pub fn note_taken(&mut self, payload: &[u8]) -> Option<u8> {
        let mut complete = None;
        match *payload {
            [CMD_WRITE_FLASH_BLOCK, ..] => {
                if let Some(preset) = self.open_block.and_then(|open| open.preset) {
                    self.note_changed(preset);
                }
            }
            [CMD_FINISH_FLASH_BLOCK, block, ..] => {
                let ended = self.end_block(block);
                complete = ended.and_then(|preset| self.note_ended(preset, block));
            }
            [CMD_WRITE_FLASH, ..] => {
                for (preset, token) in written_tokens(payload) {
                    self.unconfirmed.remove(&preset);
                    self.note_written_token(preset, token);
                }
            }
            [CMD_RELOAD_DSP_PARAM, ..] => {
                self.loaded = self.selected.map(Loaded::new);
                self.sender = None;
            }
            _ => return None,
        }
        self.settle();
        complete
    }

    /// The device hasn't answered to `payload`.
    pub fn note_lost(&mut self, payload: &[u8]) {
        if let ([CMD_WRITE_FLASH_BLOCK, ..], Some(open)) = (payload, &mut self.open_block) {
            open.is_damaged = true;
        }
    }

    /// Returns the preset the block belonged to, if it was open.
    fn end_block(&mut self, block: u8) -> Option<u8> {
        let ended = self.open_block.take_if(|open| open.id == block);
        ended.and_then(|open| open.preset)
    }

    fn note_ended(&mut self, preset: u8, block: u8) -> Option<u8> {
        let ended = self.begun.get_mut(&preset)?;
        ended.insert(block);
        if ended.len() < BLOCKS_OF_A_PRESET {
            return None;
        }
        self.begun.remove(&preset);
        Some(preset)
    }

    /// `block` isn't open any more, but nobody has written the rest of it.
    pub fn note_cut_off(&mut self, block: u8) {
        self.end_block(block);
        self.settle();
    }

    /// Why `payload` from `program` can't be sent now, whatever preset it is about.
    pub fn refusal(&self, program: u32, payload: &[u8], now: Instant) -> Option<&'static str> {
        if self.is_in_the_way(program, payload, now) {
            return Some(PROGRAM_IS_SENDING);
        }
        self.continues_nothing(payload).then_some(
            "this block isn't open any more, or a part of it got lost; begin the preset again",
        )
    }

    /// The presets that have to be whole for `payload`: those the device would load or
    /// copy, and those that would get a token as if they were, which some programs write
    /// for a new name alone. Only the program that is writing a preset may do that before.
    pub fn needs_whole(&self, program: u32, payload: &[u8]) -> Vec<u8> {
        let copied = payload.first() == Some(&CMD_COPY_PRESET);
        let mut presets: Vec<u8> = copied
            .then_some(COPIED_PRESET)
            .or_else(|| loaded_preset(payload, self.selected))
            .into_iter()
            .collect();
        for (preset, token) in written_tokens(payload) {
            if !is_unfinished(token) {
                presets.push(preset);
            }
        }
        presets.retain(|&preset| !self.is_writing(program, preset));
        presets
    }

    /// Whether `payload` continues a block that isn't open, for instance because
    /// someone else has ended it, or one that is damaged. Nobody knows where the device
    /// would write it.
    fn continues_nothing(&self, payload: &[u8]) -> bool {
        const CONTINUES: u8 = 0x80;
        match *payload {
            [CMD_WRITE_FLASH_BLOCK, id, ..] if id & CONTINUES != 0 => {
                let open = self.open_block.filter(|open| !open.is_damaged);
                open.map(|open| open.id | CONTINUES) != Some(id)
            }
            _ => false,
        }
    }

    pub fn has_open_block(&self) -> bool {
        self.open_block.is_some()
    }

    pub fn is_open(&self, block: u8) -> bool {
        self.open_block.is_some_and(|open| open.id == block)
    }

    /// The device has done what `payload` from `program` asks. If that has loaded the
    /// preset this program was writing, the program has written all it wanted to. Returns
    /// that preset.
    pub fn note_loaded_by(&mut self, program: u32, payload: &[u8]) -> Option<u8> {
        let preset = loaded_preset(payload, self.selected)?;
        if self.open_block.is_some() || !self.is_writing(program, preset) {
            return None;
        }
        self.begun.remove(&preset);
        self.settle();
        Some(preset)
    }

    /// `program` has selected a preset without loading it. If anything is unfinished
    /// now, it will finish it.
    pub fn leave_to(&mut self, program: u32, now: Instant) {
        if !self.is_written_and_loaded() {
            self.program = Some(program);
            self.sender = Some((program, now));
        }
    }

    /// Whatever a program had begun, someone else goes on with it.
    pub fn take_over(&mut self) {
        self.program = None;
        self.sender = None;
        self.target = None;
    }

    pub fn note_gone(&mut self, program: u32) {
        self.program.take_if(|working| *working == program);
        self.sender.take_if(|(sender, _)| *sender == program);
        self.target.take_if(|target| target.program == program);
    }

    /// Whether a program can still be expected to finish it.
    pub fn has_program(&self, now: Instant) -> bool {
        let has_given_up = self.is_in_the_middle() && !self.has_sent_within(LONGEST_SILENCE, now);
        self.program.is_some() && !has_given_up
    }

    fn is_in_the_middle(&self) -> bool {
        !self.begun.is_empty() || self.open_block.is_some()
    }

    /// Whether `program` has begun to write `preset` as a whole.
    pub fn is_writing(&self, program: u32, preset: u8) -> bool {
        self.program == Some(program) && self.begun.contains_key(&preset)
    }

    /// Whether a program is sending a preset, FIR filter or firmware at the moment. It would
    /// be damaged if anybody else selected a preset or wrote one now, also between its blocks.
    pub fn is_sending(&self, now: Instant) -> bool {
        let is_in_a_preset = self.program.is_some() && self.is_in_the_middle();
        let longest_pause = if is_in_a_preset || self.is_updating(now) {
            LONGEST_SILENCE
        } else {
            PACKETS_APART
        };
        self.has_sent_within(longest_pause, now)
    }

    /// Whether the device may have only a part of a firmware.
    pub fn is_updating(&self, now: Instant) -> bool {
        self.firmware_at
            .is_some_and(|at| now.saturating_duration_since(at) < LONGEST_UPDATE_PAUSE)
    }

    /// Whether `payload` would damage what another program is sending.
    fn is_in_the_way(&self, program: u32, payload: &[u8], now: Instant) -> bool {
        let is_another = self.sender.is_some_and(|(sender, _)| sender != program);
        let interferes = match *payload {
            [
                CMD_SET_CONFIG
                | CMD_COPY_PRESET
                | CMD_WRITE_FLASH_BLOCK
                | CMD_FINISH_FLASH_BLOCK
                | CMD_FIR_LOAD_START
                | CMD_RELOAD_DSP_PARAM
                | CMD_RESET
                | CMD_ENTER_BOOTLOADER,
                ..,
            ] => true,
            _ if awaits_next_packet(payload) => true,
            _ => {
                let tokens = written_tokens(payload);
                let is_begun = |preset| self.begun.contains_key(preset);
                tokens.iter().any(|(preset, _)| is_begun(preset))
            }
        };
        is_another && interferes && self.is_sending(now)
    }

    fn has_sent_within(&self, time: Duration, now: Instant) -> bool {
        self.sender
            .is_some_and(|(_, at)| now.saturating_duration_since(at) < time)
    }

    /// Something is unfinished here, and no program will finish it.
    pub fn is_left_behind(&self, now: Instant) -> bool {
        let is_finished =
            self.is_written_and_loaded() && !self.can_end_own_mute() && self.owed.is_empty();
        !is_finished && !self.has_program(now)
    }

    fn is_written_and_loaded(&self) -> bool {
        !self.is_in_the_middle() && self.is_selected_loaded()
    }

    fn settle(&mut self) {
        if self.is_written_and_loaded()
            && let Some(program) = self.program.take()
        {
            self.sender.take_if(|(sender, _)| *sender == program);
        }
    }

    /// Whether the selected preset is to be loaded, or the one that plays to be selected
    /// again. If the selected one is only partly written, its old contents play on, and so
    /// does another preset that is whole. What the device was muted for makes way for what
    /// is stored now, because someone may unmute the device.
    fn wants_to_load(&self) -> bool {
        let (Some(selected), Some(loaded)) = (self.selected, self.loaded) else {
            return false;
        };
        if !self.is_in_pieces(selected) {
            !self.is_selected_loaded()
        } else if self.may_play_mixture() {
            loaded.is_outdated && self.shows_presets != Some(false)
        } else {
            loaded.preset != selected && !self.is_in_pieces(loaded.preset)
        }
    }

    /// For before the device is muted for a repair.
    pub fn note_own_mute(&mut self) {
        let heard = self.loaded.filter(|loaded| loaded.was_muted);
        self.own_mute = Some(OwnMute {
            wanted: heard.map(|loaded| loaded.preset),
        });
    }

    pub fn has_own_mute(&self) -> bool {
        self.own_mute.is_some()
    }

    /// Whether the device can play again: not what is only partly written, unless someone
    /// wanted to hear that before.
    pub fn can_end_own_mute(&self) -> bool {
        self.own_mute.is_some_and(|mute| {
            let is_wanted = mute.wanted.is_some() && self.loaded.map(|it| it.preset) == mute.wanted;
            is_wanted || !self.may_play_mixture()
        })
    }

    /// The mute isn't the repair's any more: someone else has muted or unmuted the
    /// device, or it is to stay muted.
    pub fn give_up_own_mute(&mut self) {
        self.own_mute = None;
    }

    /// Whether the presets can be read on this connection.
    pub fn note_shown(&mut self, shows_presets: bool) {
        self.shows_presets = Some(shows_presets);
    }

    /// The signal processor stands still, and nothing here explains it: the device may
    /// have been switched off while another controller wrote the `selected` preset.
    pub fn note_suspect(&mut self, selected: u8) {
        self.suspect.get_or_insert(Suspect {
            preset: selected,
            is_confirmed: false,
        });
    }

    /// The device has had enough time to start.
    pub fn confirm_suspect(&mut self) {
        if let Some(suspect) = &mut self.suspect {
            suspect.is_confirmed = true;
        }
    }

    pub fn has_suspect(&self) -> bool {
        self.suspect.is_some()
    }

    pub fn is_suspect_confirmed(&self) -> bool {
        self.suspect.is_some_and(|suspect| suspect.is_confirmed)
    }

    /// Something else explains it.
    pub fn drop_suspect(&mut self) {
        self.suspect = None;
    }

    /// The signal processor runs now. If it had stood still for longer than a start takes,
    /// the suspect is only partly written. Returns that one.
    pub fn convict_suspect(&mut self) -> Option<u8> {
        let suspect = self.suspect.take()?;
        suspect.is_confirmed.then(|| {
            self.note_torn(suspect.preset);
            suspect.preset
        })
    }

    /// For before the device is told to restart because its signal processor stands still.
    pub fn note_restart(&mut self) {
        let times = self.restarts() + 1;
        self.restarts = self.selected.map(|preset| (preset, times));
    }

    /// The device has refused to.
    pub fn undo_restart(&mut self) {
        if let Some((_, times)) = &mut self.restarts {
            *times -= 1;
        }
    }

    /// How often that was done with the selected preset, and hasn't helped.
    pub fn restarts(&self) -> u32 {
        let restarts = self.restarts;
        let with_selected = restarts.filter(|(preset, _)| self.selected == Some(*preset));
        with_selected.map_or(0, |(_, times)| times)
    }

    /// The selected preset, if that is what stops the signal processor.
    pub fn stopped_by(&self) -> Option<u8> {
        self.selected.filter(|_| self.restarts() >= RESTARTS)
    }

    /// Whether this model is known to tell when its signal processor runs.
    pub fn tells_when_it_runs(&self) -> bool {
        self.tells_when_it_runs
    }

    /// Whether it has said so on this connection. If it stands still all the same, that has
    /// nothing to do with a block that was open when the device started.
    pub fn has_run_here(&self) -> bool {
        self.has_run_here
    }

    /// Whether it was found standing still. Until it runs, the device stores no single
    /// settings.
    pub fn stands_still(&self) -> bool {
        self.may_stand_still() && self.expects_processor()
    }

    /// The same, or nobody knows because of the model.
    pub fn may_stand_still(&self) -> bool {
        self.silent_since.is_some() && !self.runs_without_a_word
    }

    /// Whether the signal processor should say that it runs. On a model that never did, not
    /// even after restarts, it may run all the same.
    pub fn expects_processor(&self) -> bool {
        let is_explained = self.runs_without_a_word || self.is_silence_accepted;
        self.tells_when_it_runs || !is_explained && self.stopped_by().is_none()
    }

    pub fn note_running_processor(&mut self) {
        self.note_started();
        self.tells_when_it_runs = true;
        self.has_run_here = true;
        self.is_running = true;
        self.restarts = None;
    }

    /// The device has answered as it does while its signal processor stands still.
    pub fn note_doubt(&mut self) {
        self.is_running = false;
    }

    /// Whether the signal processor may stand still by now, so that the device has to be
    /// asked. That makes sense only if this model `tells_when_it_runs`.
    pub fn may_have_stopped(&self, tells_when_it_runs: bool) -> bool {
        let tells_when_it_runs = tells_when_it_runs || self.tells_when_it_runs;
        self.stands_still() || tells_when_it_runs && !self.is_running
    }

    /// It doesn't say that it runs. Whether that means anything depends on the model.
    pub fn note_silent_processor(&mut self, tells_when_it_runs: bool, now: Instant) {
        self.tells_when_it_runs |= tells_when_it_runs;
        self.silent_since.get_or_insert(now);
    }

    /// For how long the signal processor has been standing still.
    pub fn silence(&self, now: Instant) -> Duration {
        let since = self.silent_since.unwrap_or(now);
        now.saturating_duration_since(since)
    }

    /// It runs without saying so. Unless a restart was needed for that, nothing is
    /// suspicious.
    pub fn note_quiet_processor(&mut self) {
        self.runs_without_a_word = true;
        if self.restarts.take().is_none() {
            self.suspect = None;
        }
    }

    /// Nothing gets this model to say that it runs, so it may never do.
    pub fn accept_silence(&mut self) {
        self.is_silence_accepted = true;
        self.suspect = None;
    }
}

/// The preset that the device loads because of `payload` while `active` is selected.
fn loaded_preset(payload: &[u8], active: Option<u8>) -> Option<u8> {
    match *payload {
        [CMD_SET_CONFIG, preset, ..] if loads_preset(payload) => Some(preset),
        [CMD_RELOAD_DSP_PARAM, ..] => active,
        _ => None,
    }
}

/// What work that broke off has left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrokenWrites {
    /// Presets whose reset isn't finished.
    pub resets: Vec<u8>,
    /// Presets to which the first one isn't completely copied.
    pub copies: Vec<u8>,
    /// Presets of which a program wrote only a part.
    pub half_written: Vec<u8>,
    /// Presets that stay so until someone writes them anew. Nothing is left to be done
    /// about them.
    pub given_up: Vec<u8>,
    /// The device has refused tokens that are still to be written.
    pub owes_tokens: bool,
    /// The device loads no preset before a block is ended.
    pub is_block_open: bool,
    /// The selected preset has to be loaded, or the one that plays selected again.
    pub is_other_playing: bool,
    /// A preset may play although it was only partly written when it was loaded.
    pub is_to_be_muted: bool,
    /// The device was muted for a repair, and can play again.
    pub is_muted: bool,
    /// The signal processor doesn't run, so the device is silent.
    pub is_silent: bool,
}

impl BrokenWrites {
    /// Going by the `work` known here, and by the presets' tokens, which also tell about
    /// work in another controller or before the last start.
    pub fn new(work: &UnfinishedWork, now: Instant) -> Self {
        let mut broken = Self {
            is_to_be_muted: work.has_to_be_muted(now),
            is_silent: work.stands_still(),
            ..Self::default()
        };
        for (preset, token) in work.tokens() {
            match token {
                UNFINISHED_RESET_TOKEN => broken.resets.push(preset),
                UNFINISHED_COPY_TOKEN => broken.copies.push(preset),
                UNFINISHED_SAVE_TOKEN => broken.half_written.push(preset),
                PARTLY_WRITTEN_TOKEN => broken.given_up.push(preset),
                _ => {}
            }
        }
        if work.has_program(now) {
            return broken;
        }
        let begun = work.begun.keys().copied();
        let mut unmarked: Vec<u8> = begun.filter(|preset| !broken.has_mark(*preset)).collect();
        broken.given_up.retain(|preset| !unmarked.contains(preset));
        broken.half_written.append(&mut unmarked);
        broken.half_written.sort_unstable();
        broken.owes_tokens = !work.owed.is_empty();
        broken.is_block_open = work.open_block.is_some();
        broken.is_other_playing = work.wants_to_load();
        broken.is_muted = work.can_end_own_mute();
        broken
    }

    /// Nothing is left to be done.
    pub fn is_in_order(&self) -> bool {
        let is_playing_right = !self.is_block_open
            && !self.is_other_playing
            && !self.is_to_be_muted
            && !self.is_muted
            && !self.is_silent;
        is_playing_right && !self.owes_tokens && self.marked().next().is_none()
    }

    pub fn is_in_pieces(&self, preset: u8) -> bool {
        self.given_up.contains(&preset) || self.has_mark(preset)
    }

    /// Whether the first preset is to be copied again. Not if someone has set up one of
    /// the others since.
    pub fn is_copy_wanted(&self, count: u8) -> bool {
        !self.copies.is_empty() && self.copies.iter().copied().eq(COPIED_PRESET + 1..count)
    }

    pub fn has_mark(&self, preset: u8) -> bool {
        self.marked().any(|marked| marked == preset)
    }

    /// The presets that something can still be done about.
    pub fn marked(&self) -> impl Iterator<Item = u8> {
        let presets = [&self.resets, &self.copies, &self.half_written];
        presets.into_iter().flatten().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAM: Option<u32> = Some(7);

    fn begin(block: u8) -> Vec<u8> {
        write_flash_block(block, &[0; 32], true)
    }

    fn token_of(slot: u8) -> Vec<u8> {
        write_flash(0xFF, 0xC8 + 4 * slot, &[1, 2, 3, 4])
    }

    fn plays(preset: u8) -> UnfinishedWork {
        let mut work = UnfinishedWork::new();
        work.note_active(preset);
        work
    }

    /// A program has begun a block of `preset`.
    fn begun(preset: u8, now: Instant) -> UnfinishedWork {
        let mut work = plays(preset);
        work.note_sent(PROGRAM, &begin(BLOCK_PRESET_VALUES), true, now);
        work
    }

    fn select(work: &mut UnfinishedWork, preset: u8, loads: bool) {
        work.note_selected(work.loaded(), preset, loads);
    }

    fn left_by(work: &UnfinishedWork, now: Instant) -> Vec<u8> {
        BrokenWrites::new(work, now).half_written
    }

    #[test]
    fn a_program_that_finishes_its_work_leaves_nothing_behind() {
        let now = Instant::now();
        let mut work = plays(0);
        select(&mut work, 2, false);
        work.leave_to(7, now);
        for (block, complete) in [(BLOCK_PRESET_VALUES, None), (BLOCK_PRESET_BYPASS, Some(2))] {
            work.note_sent(PROGRAM, &begin(block), true, now);
            work.note_taken(&begin(block));
            assert!(work.is_in_pieces(2));
            assert_eq!(work.note_taken(&finish_flash_block(block)), complete);
        }
        assert!(!work.is_in_pieces(2));
        assert!(work.has_program(now));
        select(&mut work, 2, true);
        assert!(!work.has_program(now));
        work.note_gone(7);
        assert!(!work.is_left_behind(now));
    }

    #[test]
    fn whatever_a_program_has_begun_is_left_behind_when_it_goes() {
        let now = Instant::now();
        let lost_answer = begun(1, now);
        let mut token_in_an_open_block = begun(1, now);
        token_in_an_open_block.note_taken(&token_of(1));
        let mut one_block_of_two = begun(1, now);
        one_block_of_two.note_taken(&finish_flash_block(BLOCK_PRESET_VALUES));

        let mut not_loaded = plays(0);
        select(&mut not_loaded, 1, false);
        not_loaded.leave_to(7, now);

        for (mut work, presets) in [
            (lost_answer, vec![1]),
            (token_in_an_open_block, vec![1]),
            (one_block_of_two, vec![1]),
            (not_loaded, vec![]),
        ] {
            assert!(!work.is_left_behind(now));
            work.note_gone(8);
            assert!(!work.is_left_behind(now));
            work.note_gone(7);
            assert!(work.is_left_behind(now));
            assert_eq!(left_by(&work, now), presets);
        }
    }

    #[test]
    fn a_program_that_falls_silent_within_a_preset_has_given_up() {
        let start = Instant::now();
        let mut work = begun(1, start);
        let later = start + Duration::from_secs(50);
        assert!(!work.is_left_behind(later));
        let next = write_flash_block(BLOCK_PRESET_VALUES, &[0; 32], false);
        work.note_sent(PROGRAM, &next, true, later);
        assert!(!work.is_left_behind(later + Duration::from_secs(50)));
        assert!(work.is_left_behind(later + Duration::from_secs(61)));

        let mut only_selected = plays(0);
        select(&mut only_selected, 1, false);
        only_selected.leave_to(7, start);
        assert!(!only_selected.is_left_behind(start + Duration::from_secs(3600)));
    }

    #[test]
    fn nothing_gets_between_two_packets_of_a_program() {
        let start = Instant::now();
        let mut sends_fir = plays(0);
        sends_fir.note_sent(PROGRAM, &fir_load_start(0), true, start);
        for (work, pause) in [(begun(1, start), 59), (sends_fir, 2)] {
            let during = start + Duration::from_secs(pause);
            assert!(work.is_sending(during));
            for payload in [
                set_config(2, 1),
                copy_preset(true),
                begin(1),
                fir_load_end(),
            ] {
                let refusal = work.refusal(8, &payload, during);
                assert_eq!(refusal, Some(PROGRAM_IS_SENDING), "{payload:02x?}");
                assert_eq!(work.refusal(7, &payload, during), None, "{payload:02x?}");
            }
            assert_eq!(work.refusal(8, &set_mute(true), during), None);
            assert!(!work.is_sending(during + Duration::from_secs(2)));
        }
    }

    /// Its packets don't say where they belong.
    #[test]
    fn a_block_is_only_continued_if_it_is_open_and_nothing_got_lost() {
        let now = Instant::now();
        let first = begin(BLOCK_PRESET_VALUES);
        let next = write_flash_block(BLOCK_PRESET_VALUES, &[0; 32], false);
        let end = finish_flash_block(BLOCK_PRESET_VALUES);
        for is_ended in [true, false] {
            let mut work = begun(1, now);
            assert_eq!(work.refusal(7, &next, now), None);
            if is_ended {
                work.note_taken(&end);
            } else {
                work.note_lost(&next);
            }
            assert!(work.refusal(7, &next, now).is_some());
            assert_eq!(work.refusal(7, &first, now), None);
            work.note_sent(PROGRAM, &first, true, now);
            assert_eq!(work.refusal(7, &next, now), None);
        }
    }

    #[test]
    fn a_controller_that_marks_a_preset_is_at_work_on_it() {
        let now = Instant::now();
        let mut work = plays(0);
        let mark = write_flash(0xFF, 0xCC, &UNFINISHED_RESET_TOKEN);
        work.note_sent(PROGRAM, &mark, true, now);
        assert_eq!(work.refusal(8, &token_of(1), now), Some(PROGRAM_IS_SENDING));
        work.note_taken(&mark);
        assert!(work.has_program(now));
        work.note_gone(7);
        let broken = BrokenWrites::new(&work, now);
        assert_eq!((broken.resets, broken.half_written), (vec![1], vec![]));
        work.note_taken(&token_of(1));
        assert!(!work.is_left_behind(now));
    }

    /// A program was about to begin a preset, and the device got the mark, but its answer
    /// was lost.
    #[test]
    fn a_token_is_owed_until_the_device_has_it() {
        let mut work = plays(1);
        work.note_tokens([(0, [1; 4]), (1, [2; 4])]);
        work.expect_block(1, [2; 4]);
        let mark = write_flash(0xFF, 0xCC, &UNFINISHED_SAVE_TOKEN);
        work.note_sent(None, &mark, true, Instant::now());
        work.note_tokens([(0, [1; 4]), (1, UNFINISHED_SAVE_TOKEN)]);
        assert_eq!(work.owed(), [(1, [2; 4])].into());
        assert!(!work.is_in_pieces(1));
        work.note_tokens([(0, [1; 4]), (1, [2; 4])]);
        assert!(work.owed().is_empty());
    }

    #[test]
    fn selecting_what_still_plays_leaves_nothing_to_load() {
        let mut work = plays(0);
        select(&mut work, 1, false);
        select(&mut work, 2, false);
        assert!(!work.is_selected_loaded());
        select(&mut work, 0, false);
        assert!(work.is_selected_loaded());

        select(&mut work, 2, true);
        work.note_sent(PROGRAM, &copy_preset(true), true, Instant::now());
        select(&mut work, 0, false);
        select(&mut work, 2, false);
        assert!(!work.is_selected_loaded());
        select(&mut work, 2, true);
        assert!(work.is_selected_loaded());
    }

    #[test]
    fn no_preset_is_loaded_while_a_block_is_open() {
        let mut work = begun(0, Instant::now());
        select(&mut work, 3, true);
        assert!(!work.is_selected_loaded());
        work.note_taken(&finish_flash_block(BLOCK_PRESET_VALUES));
        select(&mut work, 3, true);
        assert!(work.is_selected_loaded());
    }

    #[test]
    fn only_a_partly_written_preset_that_may_play_is_muted() {
        let now = Instant::now();
        let is_wrong = |work: &UnfinishedWork| {
            let broken = BrokenWrites::new(work, now);
            (broken.is_other_playing, broken.is_to_be_muted)
        };

        let mut work = plays(0);
        work.note_tokens([(1, PARTLY_WRITTEN_TOKEN)]);
        let mut plays_another = work.clone();
        work.note_active(1);
        assert_eq!(is_wrong(&work), (false, true));
        work.note_muted();
        assert_eq!(is_wrong(&work), (false, false));
        work.note_active(0);
        assert_eq!(is_wrong(&work), (false, false));
        work.note_active(1);
        assert_eq!(is_wrong(&work), (false, true));

        select(&mut plays_another, 1, false);
        assert_eq!(is_wrong(&plays_another), (true, false));

        let mut plays_its_old_contents = begun(1, now);
        plays_its_old_contents.note_taken(&begin(BLOCK_PRESET_VALUES));
        plays_its_old_contents.note_gone(7);
        plays_its_old_contents.note_taken(&finish_flash_block(BLOCK_PRESET_VALUES));
        plays_its_old_contents.note_taken(&write_flash(0xFF, 0xCC, &PARTLY_WRITTEN_TOKEN));
        assert_eq!(is_wrong(&plays_its_old_contents), (false, false));
        plays_its_old_contents.note_connection(2);
        assert_eq!(is_wrong(&plays_its_old_contents), (true, true));
    }
}
