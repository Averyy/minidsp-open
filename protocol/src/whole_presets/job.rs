//! Work on presets that takes several commands.

use super::*;

/// The first packet of each block, by preset and block.
type Heads = BTreeMap<(u8, u8), Vec<u8>>;

/// It ends with one preset playing, or with the device muted if that one is only partly
/// written.
pub(super) struct Job<'a, C> {
    device: &'a C,
    /// The program on a bridge that this is done for.
    program: Option<u32>,
    connection: u64,
    /// The preset that was active before.
    pub(super) start: u8,
    /// The preset this job has selected. If another one is active, someone has selected
    /// that one, and wants to hear it.
    selected: u8,
    selected_meanwhile: Option<u8>,
    /// The tokens from before this job.
    before: BTreeMap<u8, Token>,
    /// Presets that this job has written something to.
    written: BTreeSet<u8>,
    /// The selected preset may not be the one that plays: a block may have been open when
    /// someone selected it, or another one was selected for a while.
    must_load: bool,
    /// The signal processor stands still.
    is_silent: bool,
    /// What all presets had before this job, on a device that shows them.
    heads: Heads,
    /// The caller goes on with the device muted.
    pub(super) keeps_mute: bool,
}

impl<'a, C: Controller> Job<'a, C> {
    pub(super) fn new(device: &'a C, program: Option<u32>, start: u8) -> Self {
        Self {
            device,
            program,
            connection: device.connection(),
            start,
            selected: start,
            selected_meanwhile: None,
            before: BTreeMap::new(),
            written: BTreeSet::new(),
            must_load: false,
            is_silent: false,
            heads: Heads::new(),
            keeps_mute: false,
        }
    }

    pub(super) async fn begin(device: &'a C, broken: &BrokenWrites) -> Result<Self, C::Error> {
        device.unfinished().take_over();
        note_state(device).await?;
        let is_doubtful = device.unfinished().is_doubtful();
        let start = mute_for(device, broken).await?.preset;
        device.read_tokens().await?;
        let mut job = Self::new(device, None, start);
        job.must_load = is_doubtful;
        job.is_silent = broken.is_silent;
        job.end_blocks().await?;
        let mut unmarked = broken.half_written.clone();
        unmarked.retain(|preset| {
            let work = device.unfinished();
            work.is_in_pieces(*preset) && !work.is_marked(*preset)
        });
        mark(device, &unmarked, UNFINISHED_SAVE_TOKEN).await?;
        job.before = device.unfinished().tokens();
        Ok(job)
    }

    /// A model that has no block open and doesn't answer to that is connected anew.
    async fn end_blocks(&mut self) -> Result<(), C::Error> {
        end_blocks(self.device).await?;
        self.look().await?;
        let connection = self.device.connection();
        self.must_load |= connection != self.connection;
        self.connection = connection;
        Ok(())
    }

    async fn look(&mut self) -> Result<(), C::Error> {
        let active = mute_mixture(self.device).await?.preset;
        self.see(active);
        Ok(())
    }

    fn see(&mut self, active: u8) {
        if active != self.selected {
            self.selected = active;
            self.selected_meanwhile = Some(active);
        }
    }

    /// Select `preset` without loading it.
    async fn select(&mut self, preset: u8) -> Result<(), C::Error> {
        for _ in 0..SELECTION_ATTEMPTS {
            self.look().await?;
            if self.selected == preset {
                return Ok(());
            }
            self.change_to(preset, PRESET_CHANGE_WITHOUT_RESET).await?;
        }
        Err(keeps_changing())
    }

    async fn change_to(&mut self, preset: u8, mode: u8) -> Result<(), C::Error> {
        let active = self.device.select(preset, mode).await?;
        self.must_load = mode == PRESET_CHANGE_WITHOUT_RESET;
        self.selected = preset;
        self.see(active);
        Ok(())
    }

    pub(super) async fn mute_for_now(&self) -> Result<(), C::Error> {
        let status = self.device.status().await?;
        mute(self.device, &status).await
    }

    /// A device that is too busy to tell counts as one that doesn't.
    async fn shows_presets(&self) -> Result<bool, C::Error> {
        match shows_presets(self.device).await {
            Err(err) if err.is_refusal() => Ok(false),
            shown => shown,
        }
    }

    /// Nothing was written to these `presets`, so they are what they were.
    async fn unmark(&self, presets: &[u8]) -> Result<(), C::Error> {
        owe(self.device, presets, &self.before);
        pay(self.device).await
    }

    /// Put in order whatever is still broken. What the device refuses is left for the next
    /// time.
    pub(super) async fn mend(&mut self) -> Result<(), C::Error> {
        let device = self.device;
        let now = device.now();
        let broken = BrokenWrites::new(&device.unfinished(), now);
        let mut outcome = Ok(());
        let mut lost = broken.half_written.clone();
        if default_image(device).is_some() {
            let reset = self.reset(&broken.resets, None).await;
            go_on(&mut outcome, reset)?;
        } else {
            lost.extend(&broken.resets);
        }
        let is_first_lost =
            lost.contains(&COPIED_PRESET) || broken.given_up.contains(&COPIED_PRESET);
        if is_first_lost || !broken.is_copy_wanted(device.profile().presets) {
            lost.extend(&broken.copies);
        } else if !device.unfinished().is_in_pieces(COPIED_PRESET) {
            let copied = self.copy().await;
            go_on(&mut outcome, copied)?;
        }
        for preset in lost {
            let given_up = self.give_up(preset).await;
            go_on(&mut outcome, given_up)?;
        }
        outcome
    }

    /// Nobody here knows what `preset` was to hold. Where the write stopped, a filter may
    /// be made of two. That one becomes flat, because the remote control and other
    /// controllers can still load the preset.
    async fn give_up(&mut self, preset: u8) -> Result<(), C::Error> {
        let device = self.device;
        device.give_up_knowledge_of(preset).await;
        if shows_presets(device).await? {
            let torn = torn_in(device, preset).await?;
            if torn.count() > 0 {
                let mut blocks = self.read_blocks(preset).await?;
                let [(_, values), _] = &mut blocks;
                torn.make_flat(values);
                self.write_blocks(preset, blocks).await?;
                let count = torn.count();
                device.warn(&format!("preset {preset}: {count} filter(s) made flat"));
            }
        }
        device.warn(&format!(
            "preset {preset} stays only partly written until it is saved, restored or reset"
        ));
        mark(device, &[preset], PARTLY_WRITTEN_TOKEN).await
    }

    async fn read_blocks(&mut self, preset: u8) -> Result<Blocks, C::Error> {
        let places = places_of(self.device, preset)?;
        let mut blocks = places.map(|(id, ..)| (id, Vec::new()));
        for ((_, block), (_, at, len)) in blocks.iter_mut().zip(places) {
            block.reserve_exact(len);
            while block.len() < len {
                self.look().await?;
                let part = (len - block.len()).min(READ_BETWEEN_LOOKS);
                block.extend(read(self.device, at + block.len() as u32, part).await?);
            }
        }
        Ok(blocks)
    }

    async fn write_blocks(&mut self, preset: u8, blocks: Blocks) -> Result<(), C::Error> {
        self.read_heads(&BLOCKS, BLOCK_PACKET).await?;
        for (id, block) in blocks {
            let written = self.write_block(preset, id, &block).await;
            if written.as_ref().is_err_and(Failure::is_refusal) {
                self.end_blocks().await?;
            }
            written?;
        }
        verify_program(self.device, "the write of a preset").await
    }

    async fn write_block(&mut self, preset: u8, id: u8, block: &[u8]) -> Result<(), C::Error> {
        let (head, rest) = block.split_at(block.len().min(BLOCK_PACKET));
        self.begin_block(preset, id, head).await?;
        for packet in rest.chunks(BLOCK_PACKET) {
            self.write_packet(id, packet, false).await?;
        }
        let end = commands::finish_flash_block(id);
        send(self.device, self.program, &end, "end preset block").await?;
        Ok(())
    }

    async fn write_packet(&self, id: u8, packet: &[u8], begins: bool) -> Result<Vec<u8>, C::Error> {
        let request = commands::write_flash_block(id, packet, begins);
        let answer = send(self.device, self.program, &request, "write preset").await?;
        let is_same = self.device.connection() == self.connection;
        is_same.then_some(answer).ok_or_else(Failure::disconnected)
    }

    /// If another preset is active after the first packet, the block may have begun in
    /// either of them. So that one gets back what it had, and `preset` its turn again.
    /// Returns the device's answer to the packet.
    pub(super) async fn begin_block(
        &mut self,
        preset: u8,
        id: u8,
        head: &[u8],
    ) -> Result<Vec<u8>, C::Error> {
        let device = self.device;
        for _ in 0..SELECTION_ATTEMPTS {
            self.select(preset).await?;
            let before = device.unfinished().before_block(preset);
            let begun = self.write_packet(id, head, true).await;
            if begun.as_ref().is_err_and(Failure::is_refusal) {
                device.unfinished().undo_block(preset, before);
            }
            let answer = begun?;
            self.written.insert(preset);
            self.look().await?;
            if self.selected == preset {
                if let Some(known) = self.heads.get_mut(&(preset, id)) {
                    *known = head.to_vec();
                }
                return Ok(answer);
            }
            cut_off(device, self.program, id).await?;
            self.put_heads_back(preset, id).await?;
        }
        Err(keeps_changing())
    }

    /// What these `blocks` of all presets begin with now.
    pub(super) async fn read_heads(&mut self, blocks: &[u8], len: usize) -> Result<(), C::Error> {
        if !self.heads.is_empty() || !self.shows_presets().await? {
            return Ok(());
        }
        for preset in all_presets(self.device) {
            for (id, at, _) in places_of(self.device, preset)? {
                if blocks.contains(&id) {
                    let head = read(self.device, at, len).await?;
                    self.heads.insert((preset, id), head);
                }
            }
        }
        Ok(())
    }

    /// The first packet of a block was meant for `preset`, and may have gone to another one.
    async fn put_heads_back(&mut self, preset: u8, id: u8) -> Result<(), C::Error> {
        let device = self.device;
        let mut hit = self.selected;
        if !self.heads.is_empty() {
            for _ in 0..SELECTION_ATTEMPTS {
                let Some((damaged, head)) = self.damaged_head(preset, id).await? else {
                    return Ok(());
                };
                hit = damaged;
                self.select(damaged).await?;
                let before = device.unfinished().before_block(damaged);
                self.write_packet(id, &head, true).await?;
                cut_off(device, self.program, id).await?;
                device.unfinished().undo_block(damaged, before);
            }
        }
        if device.unfinished().is_in_pieces(hit) {
            return Ok(());
        }
        if device.profile().has_tokens() {
            device.unfinished().note_torn(hit);
            mark(device, &[hit], UNFINISHED_SAVE_TOKEN).await?;
        }
        Err(C::Error::refused(format!(
            "someone selected preset {hit} at the same moment, so that one may be damaged too; reset or restore both"
        )))
    }

    async fn damaged_head(&self, preset: u8, id: u8) -> Result<Option<(u8, Vec<u8>)>, C::Error> {
        let mut heads = self.heads.clone();
        heads.retain(|&(other, block), _| other != preset && block == id);
        for ((other, _), head) in heads {
            for (block, at, _) in places_of(self.device, other)? {
                if block == id && read(self.device, at, head.len()).await? != head {
                    return Ok(Some((other, head)));
                }
            }
        }
        Ok(None)
    }

    /// If the device refuses one of them, the ones after that stay as they are.
    pub(super) async fn reset(
        &mut self,
        presets: &[u8],
        token: Option<Token>,
    ) -> Result<(), C::Error> {
        let device = self.device;
        let image = default_image(device).ok_or_else(Failure::unsupported)?;
        mark(device, presets, UNFINISHED_RESET_TOKEN).await?;
        for (index, &preset) in presets.iter().enumerate() {
            device.give_up_knowledge_of(preset).await;
            let Err(err) = self.write_blocks(preset, image.blocks()).await else {
                note_whole(device, preset, token)?;
                let contents = default_preset_shadow(device.profile(), image);
                device.remember(preset, contents).await;
                continue;
            };
            let is_untouched = err.is_refusal() && !self.written.contains(&preset);
            if err.is_refusal() {
                let untouched = &presets[index + usize::from(!is_untouched)..];
                self.unmark(untouched).await?;
            }
            let how_far = if is_untouched { "not" } else { "only partly" };
            return Err(err.after(format!("preset {preset} is {how_far} reset")));
        }
        Ok(())
    }

    pub(super) async fn copy(&mut self) -> Result<(), C::Error> {
        let device = self.device;
        let copies: Vec<u8> = (COPIED_PRESET + 1..device.profile().presets).collect();
        for &preset in &copies {
            device.give_up_knowledge_of(preset).await;
        }
        mark(device, &copies, UNFINISHED_COPY_TOKEN).await?;
        let copied = send(device, None, &commands::copy_preset(true), "copy preset").await;
        if copied.as_ref().is_err_and(Failure::is_refusal) {
            self.unmark(&copies).await?;
        }
        copied?;
        verify_program(device, "CopyPreset").await?;
        for preset in copies {
            note_whole(device, preset, None)?;
        }
        device.finish_preset_copy().await;
        Ok(())
    }

    /// Let a preset play again and give the presets their tokens, however the work went,
    /// unless the connection is broken. `preset` plays if all went well and nobody has
    /// selected another one.
    pub(super) async fn conclude(
        mut self,
        worked: Result<(), C::Error>,
        preset: u8,
    ) -> Result<(), C::Error> {
        let device = self.device;
        if worked.as_ref().is_err_and(|err| !err.is_refusal()) {
            return worked;
        }
        let preset = if worked.is_ok() { preset } else { self.start };
        self.keeps_mute &= worked.is_ok();
        let finished = self.finish(preset).await;
        if let (Err(_), Err(err)) = (&worked, &finished) {
            device.warn(&format!("after broken off work on presets: {err}"));
        }
        worked.and(finished)
    }

    async fn finish(mut self, preset: u8) -> Result<(), C::Error> {
        let device = self.device;
        if device.unfinished().has_open_block() {
            self.end_blocks().await?;
        }
        let mut is_settled = false;
        for _ in 0..SETTLING_STEPS {
            self.look().await?;
            let wanted = self.instead_of(self.selected_meanwhile.unwrap_or(preset));
            if self.selected != wanted {
                self.change_to(wanted, PRESET_CHANGE_WITHOUT_RESET).await?;
            } else if self.settle().await? && !self.has_stopped().await? {
                is_settled = true;
                break;
            }
        }
        if !is_settled {
            return Err(keeps_changing());
        }
        pay(device).await?;
        let is_stopped = self.is_silent && device.unfinished().expects_processor();
        let keeps_mute = is_stopped || self.keeps_mute;
        if !keeps_mute && device.unfinished().can_end_own_mute() {
            device.mute(false).await?;
            device.unfinished().give_up_own_mute();
        }
        let stopped_by = device.unfinished().stopped_by();
        let Some(reason) = stopped_by.map(doesnt_run_with) else {
            return Ok(());
        };
        if is_stopped {
            return Err(C::Error::refused(reason));
        }
        device.unfinished().accept_silence();
        device.warn(&format!("{reason}. Or this model never says that it runs"));
        Ok(())
    }

    /// What to select for someone who `wanted` this preset. If it is only partly written,
    /// better the one that plays, unless that is no better.
    fn instead_of(&self, wanted: u8) -> u8 {
        let work = self.device.unfinished();
        if self.is_silent || !work.is_in_pieces(wanted) || work.may_play_mixture() {
            return wanted;
        }
        let playing = work.loaded().map(|loaded| loaded.preset);
        let is_whole = |preset: &u8| !work.is_in_pieces(*preset);
        playing.filter(is_whole).unwrap_or(wanted)
    }

    /// One step towards the selected preset playing, or towards silence if that one is
    /// only partly written. True if nothing is left to be done.
    async fn settle(&mut self) -> Result<bool, C::Error> {
        let device = self.device;
        if device.unfinished().stopped_by().is_some() {
            return Ok(true);
        }
        let preset = self.selected;
        let is_known = !self.must_load && device.connection() == self.connection;
        let is_whole = !device.unfinished().is_in_pieces(preset);
        let is_selected_loaded = device.unfinished().is_selected_loaded();
        let is_loaded = is_known && is_selected_loaded;
        let may_play_mixture = device.unfinished().may_play_mixture();
        let was_muted = device.unfinished().loaded().is_some_and(|it| it.was_muted);
        let is_wanted = is_selected_loaded && was_muted;
        if is_whole && self.is_silent {
            let has_suspect = device.unfinished().has_suspect();
            if has_suspect {
                self.mute_for_now().await?;
            }
            self.revive().await?;
            return Ok(false);
        }
        if is_whole {
            if !is_loaded || may_play_mixture {
                self.load(preset).await?;
                return Ok(false);
            }
            return Ok(true);
        }
        if !self.is_silent && is_known && !may_play_mixture {
            return Ok(true);
        }
        if !self.is_silent && is_wanted {
            if !is_loaded {
                self.load(preset).await?;
                device.unfinished().note_muted();
            }
            return Ok(is_loaded);
        }
        self.settle_in_silence(preset, is_loaded).await
    }

    /// `preset` is only partly written, and better not heard. Its stored version is flat
    /// where it was torn, and someone may unmute the device, so better that one than what is
    /// loaded.
    async fn settle_in_silence(&mut self, preset: u8, is_loaded: bool) -> Result<bool, C::Error> {
        let device = self.device;
        self.mute_for_now().await?;
        let is_shown = self.shows_presets().await?;
        if is_shown && torn_in(device, preset).await?.count() > 0 {
            let mut work = device.unfinished();
            work.note_torn(preset);
            work.note_muted();
            return Ok(true);
        }
        if self.is_silent {
            self.revive().await?;
            return Ok(false);
        }
        let is_settled = is_loaded || !is_shown;
        if !is_settled {
            self.load(preset).await?;
        }
        device.unfinished().note_muted();
        Ok(is_settled)
    }

    /// Unless the signal processor has stopped meanwhile, or nobody knows. Then it has to be
    /// revived.
    async fn load(&mut self, preset: u8) -> Result<(), C::Error> {
        if self.has_stopped().await? || self.device.unfinished().may_stand_still() {
            self.is_silent = true;
            return Ok(());
        }
        self.connection = self.device.connection();
        self.change_to(preset, PRESET_CHANGE_RELOAD_SAME_SLOT).await
    }

    /// Someone may have picked two presets while a block was open.
    async fn has_stopped(&mut self) -> Result<bool, C::Error> {
        let is_known = self.device.unfinished().stopped_by().is_some();
        let has_stopped = !is_known && is_silent(self.device).await?;
        self.is_silent |= has_stopped;
        Ok(has_stopped)
    }

    /// Get the signal processor to run again. To load a preset would do that too, but with a
    /// thump. If a restart hasn't helped, the device may have refused to end a block before.
    async fn revive(&mut self) -> Result<(), C::Error> {
        let device = self.device;
        if processor_starts(device).await? {
            self.must_load = true;
        } else if !runs_without_saying_so(device).await? {
            if device.unfinished().restarts() > 0 {
                end_blocks(device).await?;
            }
            device.warn("the signal processor stands still, so the device is restarted");
            device.unfinished().note_restart();
            let restarted = device.restart().await;
            if restarted.as_ref().is_err_and(Failure::is_refusal) {
                device.unfinished().undo_restart();
            }
            restarted?;
            self.connection = device.connection();
            self.must_load = false;
            if !processor_starts(device).await? {
                return Ok(());
            }
        }
        self.is_silent = false;
        let suspect = device.unfinished().convict_suspect();
        match suspect {
            Some(suspect) => self.give_up(suspect).await,
            None => Ok(()),
        }
    }
}
