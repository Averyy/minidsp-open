//! A 2x4 HD with factory presets that keeps working memory and stored presets
//! apart and, like the real one, still answers with the old values just after a
//! reload was acknowledged, reads every route as 1 and filters, FIR lengths and
//! most compressor values as 0, can't report bypassed filters, reports gains
//! rounded down, and stops delays 16 samples short of 80 ms.
//!
//! It can be any other model, and answer truthfully instead.
use minidsp::transport::{ReconnectFuture, Transport, TransportError};
use minidsp_protocol::commands::*;
use minidsp_protocol::default_preset::default_preset_image_for_dsp;
use minidsp_protocol::device::{DeviceProfile, dsp::BIQUAD_WORDS, probe::identify};
use minidsp_protocol::packet;
use minidsp_protocol::reading::{Kind, preset_settings};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Semaphore, time::Instant};

pub type Words = HashMap<u16, [u8; 4]>;
pub type Matches = fn(&[u8]) -> bool;
pub type Event = fn(&mut Memory);
const RELOAD_STARTS_AFTER: Duration = Duration::from_millis(500);
const BLOCK_FIRMWARE: u8 = 0;
const BLOCK_VALUES: u8 = 1;
const BLOCK_BYPASS: u8 = 2;

const HD: (u8, u8) = (10, 100);

/// A preset being written as a whole.
struct Block {
    id: u8,
    preset: u8,
    bytes: Vec<u8>,
    used: usize,
    /// How often someone wanted to load a preset meanwhile. The second time stops the signal
    /// processor.
    loads: usize,
}

#[derive(Default)]
pub struct Memory {
    /// Hardware id and DSP version, if not those of a 2x4 HD.
    pub model: Option<(u8, u8)>,
    /// The minor version of its firmware for USB.
    pub usb_version: u8,
    /// Report every value as it was written.
    pub truthful: bool,
    /// Has its presets where nobody has found them yet.
    pub hides_presets: bool,
    /// Not seen yet on any model, but only a 2x4 HD was ever asked.
    #[allow(dead_code)]
    pub never_says_it_runs: bool,
    /// The same: doesn't answer when it is to end a block that isn't open.
    #[allow(dead_code)]
    pub ignores_superfluous_ends: bool,
    pub preset: u8,
    /// Attenuation in half dB steps, and mute.
    pub master: [u8; 2],
    pub source: u8,
    dirac_bypassed: u8,
    pub ram: Words,
    pub stored: HashMap<u8, Words>,
    /// The modification tokens of the four presets.
    pub tokens: [u8; 16],
    /// Bypass switches per preset, which this device saves at once.
    pub bypassed: HashMap<(u8, u16), bool>,
    /// Acknowledge writes to this address of a preset, but don't store them.
    pub loses: Option<(u8, u16)>,
    /// Answer writes to this address, or this command, with an error.
    pub refuse: Option<u16>,
    pub refuse_command: Option<u8>,
    /// How long the answers to these commands take.
    pub slow: Option<(Matches, Duration)>,
    /// The answer to this command arrives cut short.
    pub garbled: Option<u8>,
    /// Happens once, right after a command that matches.
    pub event: Option<(Matches, Event)>,
    /// So many commands that match the event pass before it happens.
    pub skips: usize,
    /// What must never be heard, and whether it was after some command.
    pub nuisance: Option<fn(&Memory) -> bool>,
    pub was_heard: bool,
    /// The answer to the latest command never arrives.
    pub lose_answer: bool,
    /// Muted from the start of a FIR load on, as minidsp-rs has seen it.
    pub mutes_for_fir: bool,
    /// Status reads that still report the previous preset after a switch.
    pub slow_switch: usize,
    pub unplugged: bool,
    /// How many have connected to it. Only the last one still is.
    connections: u32,
    pub unsolicited: Vec<Vec<u8>>,
    pub sent: Vec<Vec<u8>>,
    /// Until it is ended, no preset can be loaded.
    block: Option<Block>,
    /// Started with a block open or with a preset that stops it, the signal processor
    /// doesn't run. Single values are refused then, and filters acknowledged but not stored.
    pub is_dead: bool,
    /// How often a command has loaded a preset while the signal processor didn't run.
    /// Each time, the real one thumps loudly, even if it is muted.
    pub thumps: usize,
    /// It was restarted, and has to be connected anew.
    is_restarting: bool,
    /// How many coefficients of a FIR filter have come without another command
    /// in between. After one, the device writes from the start again.
    fir_taken: u16,
    /// The latest firmware. Nobody has tried on a real device whether another command
    /// between two packets spoils it too. Here, it does.
    pub firmware: Vec<u8>,
    firmware_parts: Vec<u8>,
    kinds: HashMap<u16, Kind>,
    pending_preset: Option<(u8, u8)>,
    /// After a copy, a reload waits until nobody asks the device anything.
    puts_reloads_off: bool,
    reload_at: Option<Instant>,
    reply: Option<Vec<u8>>,
    reply_at: Option<Instant>,
    dsp_write: bool,
}

impl Memory {
    /// Select a preset, as the remote does. The latest selection counts.
    pub fn load_preset(&mut self, preset: u8) {
        self.preset = preset;
        self.pending_preset = None;
        if let Some(block) = &mut self.block {
            block.loads += 1;
            self.is_dead |= block.loads > 1;
        } else {
            self.ram = self.stored.get(&preset).cloned().unwrap_or_default();
            self.is_dead = self.has_too_short_filter();
        }
    }

    /// A FIR filter with fewer than 5 taps stops the signal processor if it is on.
    fn has_too_short_filter(&self) -> bool {
        let value = |addr| u32::from_le_bytes(self.word(addr));
        let table = self.profile().dsp_table;
        let mut firs = table.iter().flat_map(|table| table.firs());
        firs.any(|fir| value(fir.bypass) == 2 && value(fir.taps_count) < 5)
    }

    fn load_by_command(&mut self, preset: u8) {
        self.thumps += usize::from(self.is_dead && self.block.is_none());
        self.load_preset(preset);
    }

    /// Its signal processor runs, and no command has started it with a thump.
    #[allow(dead_code)]
    pub fn runs_quietly(&self) -> bool {
        !self.is_dead && self.thumps == 0
    }

    /// Switch the device off and on again.
    pub fn restart(&mut self) {
        self.puts_reloads_off = false;
        self.reload_at = None;
        self.load_preset(self.preset);
        self.is_dead |= self.block.is_some();
        self.is_restarting = true;
    }

    fn profile(&self) -> DeviceProfile {
        let (hw_id, dsp_version) = self.model.unwrap_or(HD);
        identify(hw_id, dsp_version)
    }

    pub fn answer(&mut self, payload: &[u8]) -> Vec<u8> {
        let answer = self.answer_to(payload);
        if self.event.is_some_and(|(at, _)| at(payload)) {
            if self.skips > 0 {
                self.skips -= 1;
            } else if let Some((_, event)) = self.event.take() {
                event(self);
            }
        }
        self.was_heard |= self.master[1] == 0
            && !self.is_dead
            && self.nuisance.is_some_and(|is_heard| is_heard(self));
        answer
    }

    fn answer_to(&mut self, payload: &[u8]) -> Vec<u8> {
        if self.refuse_command == Some(payload[0]) {
            return vec![RESP_ERROR];
        }
        if self.reload_at.take_if(|at| *at <= Instant::now()).is_some() {
            self.load_by_command(self.preset);
        }
        if payload[0] != CMD_FIR_LOAD_DATA {
            self.fir_taken = 0;
        }
        if !matches!(
            payload[0],
            CMD_LOAD_DSP_PROGRAM | CMD_FINISH_FLASH_BLOCK | CMD_COM_FW_UPGRADE
        ) {
            self.firmware_parts.clear();
        }
        match payload[0] {
            CMD_READ_HARDWARE_ID => {
                let hw_id = self.model.unwrap_or(HD).0;
                vec![CMD_READ_HARDWARE_ID, 1, self.usb_version, hw_id]
            }
            CMD_READ_FLASH => match payload[2] {
                0xa1 => vec![CMD_READ_FLASH, self.model.unwrap_or(HD).1],
                0xfe => vec![CMD_READ_FLASH, 0x30, 0x39],
                0xd8 => {
                    if self.slow_switch > 0 {
                        self.slow_switch -= 1;
                    } else if let Some((preset, mode)) = self.pending_preset.take() {
                        if mode == PRESET_CHANGE_WITHOUT_RESET {
                            self.preset = preset;
                        } else {
                            self.load_by_command(preset);
                        }
                    }
                    vec![
                        CMD_READ_FLASH,
                        self.preset,
                        self.source,
                        self.master[0],
                        self.master[1],
                    ]
                }
                0xe0 => vec![CMD_READ_FLASH, self.dirac_bypassed],
                0xc8 => {
                    let mut reply = vec![CMD_READ_FLASH];
                    reply.extend_from_slice(&self.tokens[..payload[3] as usize]);
                    reply
                }
                _ => {
                    let mut reply = vec![CMD_READ_FLASH];
                    reply.resize(1 + payload[3] as usize, 0);
                    reply
                }
            },
            CMD_READ_FLOATS | CMD_WRITE_DSP if self.is_dead => vec![RESP_ERROR],
            CMD_RELOAD_DSP_PARAM if self.is_dead => vec![RESP_EVENT, RESP_ERROR],
            CMD_WRITE_BIQUAD | CMD_BYPASS_FILTER if self.is_dead => vec![RESP_OK],
            CMD_FIR_LOAD_START if self.is_dead => vec![CMD_FIR_LOAD_START, 0, 0],
            CMD_READ_FLOATS => {
                let base = u16::from_be_bytes([payload[1], payload[2]]);
                let mut reply = payload[..3].to_vec();
                let truthful = self.truthful;
                for addr in base..base + u16::from(payload[3]) {
                    let word = self.word(addr);
                    let kind = self.kinds().get(&addr).filter(|_| !truthful);
                    reply.extend(kind.map_or(word, |kind| reported(*kind, word)));
                }
                reply
            }
            CMD_SET_CONFIG => {
                let loads = payload[2] != PRESET_CHANGE_WITHOUT_RESET;
                if loads && self.is_dead && self.block.is_some() {
                    let before = std::mem::replace(&mut self.preset, payload[1]);
                    return vec![RESP_FAILED, 0xf1, payload[1], payload[2], before];
                }
                if payload[2] == PRESET_CHANGE_RELOAD_SAME_SLOT && self.puts_reloads_off {
                    return vec![RESP_PRESET_COMPLETE];
                }
                if payload[2] == PRESET_CHANGE_RELOAD_SAME_SLOT {
                    self.preset = payload[1];
                    self.reload_at = Some(Instant::now() + RELOAD_STARTS_AFTER);
                } else {
                    self.pending_preset = Some((payload[1], payload[2]));
                }
                if payload[2] == PRESET_CHANGE_WITHOUT_RESET {
                    vec![RESP_OK]
                } else {
                    vec![RESP_PRESET_COMPLETE]
                }
            }
            CMD_READ_FLASH_FULL_ADDR => {
                let at = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
                let mut reply = payload[..4].to_vec();
                reply.extend((at..at + u32::from(payload[4])).map(|at| self.flash_byte(at)));
                reply
            }
            CMD_READ_DSP_VERSION => {
                let is_quiet = self.is_dead || self.never_says_it_runs;
                vec![payload[0], if is_quiet { 0 } else { 0x20 }, 0]
            }
            CMD_WRITE_FLASH_BLOCK => {
                let id = payload[1] & 0x7f;
                if id == payload[1] {
                    self.block = Some(Block {
                        id,
                        preset: self.preset,
                        bytes: Vec::new(),
                        used: 0,
                        loads: 0,
                    });
                }
                self.write_block(&payload[2..]);
                vec![RESP_OK]
            }
            CMD_FINISH_FLASH_BLOCK => {
                let ended = self.block.take_if(|block| block.id == payload[1]);
                self.lose_answer |= ended.is_none() && self.ignores_superfluous_ends;
                if payload[1] == BLOCK_FIRMWARE {
                    self.firmware = std::mem::take(&mut self.firmware_parts);
                }
                vec![RESP_EVENT, payload[1]]
            }
            CMD_LOAD_DSP_PROGRAM => {
                self.firmware_parts.extend_from_slice(&payload[1..]);
                vec![RESP_OK]
            }
            CMD_COM_FW_UPGRADE => {
                self.firmware_parts.extend_from_slice(&payload[2..]);
                self.firmware.clone_from(&self.firmware_parts);
                vec![RESP_OK]
            }
            CMD_SET_VOLUME => {
                self.master[0] = payload[1];
                vec![RESP_OK]
            }
            CMD_SET_MUTE => {
                self.master[1] = payload[1];
                vec![RESP_OK]
            }
            CMD_WRITE_FLASH if payload[1] == 0xff && (0xc8..0xd8).contains(&payload[2]) => {
                let start = usize::from(payload[2] - 0xc8);
                self.tokens[start..start + payload.len() - 3].copy_from_slice(&payload[3..]);
                vec![RESP_OK]
            }
            CMD_SET_SOURCE => {
                self.source = payload[1];
                vec![RESP_OK]
            }
            CMD_DIRAC_BYPASS => {
                self.dirac_bypassed = payload[1];
                vec![RESP_OK]
            }
            CMD_COPY_PRESET => {
                self.copy_first_preset();
                vec![RESP_OK]
            }
            CMD_BYPASS_FILTER => {
                for addr in named(&payload[2..]) {
                    self.bypassed
                        .insert((self.preset, addr), payload[1] == 0x80);
                }
                vec![RESP_OK]
            }
            CMD_WRITE_BIQUAD => {
                let linked = usize::from(payload[1] & 0x7f).max(1);
                let (addresses, words) = payload[2..].split_at(2 + 2 * linked);
                for addr in named(addresses) {
                    self.write_words(addr, words, true);
                }
                vec![RESP_OK]
            }
            CMD_WRITE_DSP => {
                let addr = u16::from_be_bytes([payload[2], payload[3]]);
                self.dsp_write = true;
                if self.refuse == Some(addr) {
                    return vec![RESP_ERROR];
                }
                self.write_words(addr, &payload[4..], payload[1] == 0x80);
                vec![RESP_OK]
            }
            CMD_FIR_LOAD_START => {
                self.master[1] |= u8::from(self.mutes_for_fir);
                vec![CMD_FIR_LOAD_START, 8, 0]
            }
            CMD_FIR_LOAD_DATA => {
                let mut firs = self.profile().dsp_table.unwrap().firs();
                let fir = firs.find(|fir| fir.index == payload[1]).unwrap();
                self.write_words(fir.data_start + self.fir_taken, &payload[2..], true);
                self.fir_taken += (payload.len() as u16 - 2) / 4;
                vec![RESP_OK]
            }
            CMD_ENTER_BOOTLOADER => {
                self.restart();
                vec![RESP_RESET_COMPLETE]
            }
            CMD_RELOAD_DSP_PARAM => {
                if self.block.is_some() {
                    return vec![RESP_EVENT, RESP_ERROR];
                }
                self.load_preset(self.preset);
                vec![RESP_EVENT, RESP_OK]
            }
            _ => vec![RESP_OK],
        }
    }

    /// The device copies its first preset, whichever is active. What plays stays.
    fn copy_first_preset(&mut self) {
        let first = self.stored.get(&0).cloned().unwrap_or_default();
        self.bypassed.retain(|&(preset, _), _| preset == 0);
        let switches = self.bypassed.clone();
        for preset in 1..4 {
            self.stored.insert(preset, first.clone());
            let copies = switches.iter();
            self.bypassed
                .extend(copies.map(|(&(_, addr), &bypassed)| ((preset, addr), bypassed)));
        }
        self.puts_reloads_off = true;
    }

    /// What the working memory really holds.
    fn word(&self, addr: u16) -> [u8; 4] {
        let written = self.ram.get(&addr).copied();
        written.unwrap_or_else(|| self.factory_word(addr))
    }

    fn factory_word(&self, addr: u16) -> [u8; 4] {
        let image = default_preset_image_for_dsp(self.model.unwrap_or(HD).1);
        let word = image.and_then(|image| image.word(addr));
        word.unwrap_or_default().to_le_bytes()
    }

    /// The presets as they lie in the flash memory, in two blocks each.
    fn flash_byte(&self, at: u32) -> u8 {
        const PLACES: [(u32, u32); 4] = [
            (0x3_2000, 0x4_4C00),
            (0x4_E200, 0x6_0E00),
            (0x6_7500, 0x7_A100),
            (0x8_0800, 0x9_3400),
        ];
        let image = default_preset_image_for_dsp(self.model.unwrap_or(HD).1);
        let Some(image) = image.filter(|_| !self.hides_presets) else {
            return 0xFF;
        };
        let within = |from: u32| at.checked_sub(from).map(|offset| offset as usize);
        for (preset, (values, bypass)) in (0..).zip(PLACES) {
            let header = image.values_header();
            match within(values) {
                Some(at) if at < header.len() => return header[at],
                Some(at) if at < header.len() + image.params_len() => {
                    let (addr, byte) = ((at - header.len()) / 4, (at - header.len()) % 4);
                    let stored = self.stored.get(&preset);
                    let word = stored.and_then(|words| words.get(&(addr as u16)).copied());
                    return word.unwrap_or_else(|| self.factory_word(addr as u16))[byte];
                }
                _ => {}
            }
            let header = image.bypass_header();
            match within(bypass) {
                Some(at) if at < header.len() => return header[at],
                Some(at) if at < header.len() + image.bypass.len() => {
                    let (record, byte) = ((at - header.len()) / 3, (at - header.len()) % 3);
                    let [kind, hi, lo] = image.bypass.as_chunks::<3>().0[record];
                    let filter = (preset, u16::from_be_bytes([hi, lo]));
                    let bypassed = self.bypassed.get(&filter).copied();
                    let bypassed = bypassed.unwrap_or(kind & 0x80 != 0);
                    return [kind & 0x7F | u8::from(bypassed) << 7, hi, lo][byte];
                }
                _ => {}
            }
        }
        0xFF
    }

    /// What kind of setting is at each address.
    fn kinds(&mut self) -> &HashMap<u16, Kind> {
        if self.kinds.is_empty() {
            for setting in preset_settings(&self.profile()) {
                let words = match setting.kind {
                    Kind::FilterBypass => 0,
                    Kind::Filter { .. } => BIQUAD_WORDS,
                    _ => 1,
                };
                let words = setting.addr..setting.addr + words;
                self.kinds.extend(words.map(|addr| (addr, setting.kind)));
            }
        }
        &self.kinds
    }

    /// A block belongs to the preset that was active when it began.
    fn write_block(&mut self, bytes: &[u8]) {
        let Some(block) = &mut self.block else {
            return;
        };
        block.bytes.extend_from_slice(bytes);
        match block.id {
            BLOCK_VALUES => {
                let words = block.bytes.get(7..).unwrap_or_default();
                let words = words.as_chunks::<4>().0.iter().copied();
                let new = words.enumerate().skip(block.used);
                let stored = self.stored.entry(block.preset).or_default();
                stored.extend(new.map(|(addr, word)| (addr as u16, word)));
                block.used = block.bytes.len().saturating_sub(7) / 4;
            }
            BLOCK_BYPASS => {
                let filters = block.bytes.get(3..).unwrap_or_default();
                let new = filters.as_chunks::<3>().0.iter().skip(block.used);
                for &[kind, hi, lo] in new {
                    let filter = (block.preset, u16::from_be_bytes([hi, lo]));
                    self.bypassed.insert(filter, kind & 0x80 != 0);
                    block.used += 1;
                }
            }
            _ => {}
        }
    }

    fn write_words(&mut self, first: u16, words: &[u8], save: bool) {
        for (addr, word) in (first..).zip(words.as_chunks::<4>().0) {
            self.ram.insert(addr, *word);
            if save && self.loses != Some((self.preset, addr)) {
                let stored = self.stored.entry(self.preset).or_default();
                stored.insert(addr, *word);
            }
        }
    }
}

/// The addresses a write names. A second one of 0 is an unused one.
fn named(addresses: &[u8]) -> impl Iterator<Item = u16> + use<> {
    let addresses = addresses.as_chunks::<2>().0.to_vec();
    let addresses = addresses.into_iter().map(u16::from_be_bytes);
    addresses
        .enumerate()
        .filter_map(|(at, addr)| (at == 0 || addr != 0).then_some(addr))
}

/// What the device sends: its answer over the beginning of the request. The first byte is
/// the length of the answer, unless it has that already.
fn report(request: &[u8], answer: &[u8]) -> Vec<u8> {
    let mut report = packet::encode_frame(request);
    report.resize(64, 0xff);
    let is_complete = matches!(answer[0], RESP_OK | RESP_ERROR | RESP_EVENT | RESP_FAILED);
    let length = (!is_complete).then_some(answer.len() as u8 + 1);
    for (place, byte) in report.iter_mut().zip(length.iter().chain(answer)) {
        *place = *byte;
    }
    report
}

pub struct FakeHd {
    memory: Arc<Mutex<Memory>>,
    acks: Arc<Semaphore>,
    connection: u32,
}

impl FakeHd {
    /// Every DSP write waits for one of the `acks` before it is acknowledged.
    pub fn connect(memory: &Arc<Mutex<Memory>>, acks: &Arc<Semaphore>) -> Box<Self> {
        let mut device = memory.lock().unwrap();
        device.connections += 1;
        device.is_restarting = false;
        Box::new(Self {
            memory: memory.clone(),
            acks: acks.clone(),
            connection: device.connections,
        })
    }
}

fn reported(kind: Kind, word: [u8; 4]) -> [u8; 4] {
    let value = u32::from_le_bytes(word);
    match kind {
        Kind::Route => 1,
        Kind::Filter { .. } | Kind::FirLength { .. } | Kind::CompressorValue => 0,
        Kind::Bypass => 1 + u32::from(value == 2),
        Kind::Gain => reported_gain(f32::from_bits(value)).to_bits(),
        Kind::Delay => value.min(7664),
        _ => value,
    }
    .to_le_bytes()
}

fn reported_gain(db: f32) -> f32 {
    let steps = (f64::from(db) / (20.0 * 2f64.log10()) * 32.0 + 1e-9).floor();
    let octave = (steps / 32.0).floor();
    let mantissa = ((steps / 32.0 - octave).exp2() * 32.0 + 1e-9).floor() / 32.0;
    (20.0 * (mantissa * octave.exp2()).log10()) as f32
}

impl Transport for FakeHd {
    fn send_frame(
        &self,
        payload: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
        let memory = &mut *self.memory.lock().unwrap();
        if memory.unplugged || memory.is_restarting || memory.connections != self.connection {
            return Box::pin(async { Err(TransportError::Disconnected) });
        }
        memory.dsp_write = false;
        memory.sent.push(payload.to_vec());
        let mut reply = memory.answer(payload);
        if memory.garbled == Some(payload[0]) {
            reply.truncate(4);
        }
        memory.reply = Some(report(payload, &reply));
        memory.reply_at = memory
            .slow
            .filter(|(slow, _)| slow(payload))
            .map(|(_, delay)| Instant::now() + delay);
        if std::mem::take(&mut memory.lose_answer) {
            memory.reply_at = Some(Instant::now() + Duration::from_secs(3600));
        }
        Box::pin(async { Ok(()) })
    }
    fn recv_frame(
        &self,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
        Box::pin(async move {
            let give_up = Instant::now() + Duration::from_millis(timeout_ms);
            let (reply_at, dsp_write) = {
                let memory = self.memory.lock().unwrap();
                if memory.unplugged && memory.reply_at.is_some() {
                    return Err(TransportError::Disconnected);
                }
                let reply_at = match memory.reply {
                    Some(_) => memory.reply_at,
                    None => Some(give_up),
                };
                (reply_at, memory.dsp_write)
            };
            if let Some(at) = reply_at {
                tokio::time::sleep_until(at.min(give_up)).await;
                if at >= give_up {
                    return Err(TransportError::Timeout);
                }
            }
            if dsp_write {
                self.acks.acquire().await.unwrap().forget();
            }
            let report = self.memory.lock().unwrap().reply.take().unwrap();
            Ok(packet::decode_hid_response(&report).unwrap())
        })
    }
    fn take_pending(&self) -> Pin<Box<dyn Future<Output = Vec<Vec<u8>>> + Send + '_>> {
        let pending = std::mem::take(&mut self.memory.lock().unwrap().unsolicited);
        Box::pin(async { pending })
    }
    fn is_connected(&self) -> bool {
        true
    }
    fn reconnect(&self, _: Option<u32>) -> ReconnectFuture<'_> {
        Box::pin(async {
            {
                let mut memory = self.memory.lock().unwrap();
                if memory.unplugged || memory.connections != self.connection {
                    return Err(TransportError::NotFound);
                }
                memory.is_restarting = false;
            }
            Ok(Box::new(FakeHd {
                memory: self.memory.clone(),
                acks: self.acks.clone(),
                connection: self.connection,
            }) as Box<dyn Transport>)
        })
    }
    fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn url(&self) -> String {
        "usb:fake-hd".into()
    }
}
