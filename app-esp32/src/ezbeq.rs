//! ezBEQ integration: filter load/clear, slot state, REST API handlers.
//!
//! Reads biquad coefficients from the binary catalogue index on LittleFS,
//! writes them to MiniDSP PEQ bands via USB HID.
//!
//! Entry lookup uses digest-based binary search (BEQ v3; v2 read compatibility).
//! The browser fetches the full catalogue through the board's same-origin
//! `/database.json` endpoint. The board stores a compressed metadata listing
//! and a binary coefficient index, plus a sorted feed used for slot metadata.

use crate::device::DeviceState;
use crate::http::{
    change_preset, read_request_body, usb_status, write_surviving_stall, write_surviving_stall_if,
    SharedDeviceState, StoppedWrite, OPERATION_WAIT,
};
use crate::known_presets::{self, LoadedFilm, LoadedFilms};
use crate::preset_watch::PresetWatch;
use crate::resume::{status_after_writes, Stopped};
use crate::service_input::{parse_digest_prefix, parse_json, truncate_utf8};
use crate::storage;
use crate::usb_hid::UsbHidError;
use log::{info, warn};
use minidsp_protocol::device::dsp::DspTable;
use minidsp_protocol::eeprom::MasterStatusRaw;
use minidsp_protocol::reading::{self, Level};
use minidsp_protocol::status::StatusSummary;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Number of ezBEQ slots (matches MiniDSP presets 1-4).
const NUM_SLOTS: usize = 4;

/// Per-slot state tracking.
#[derive(Clone, Default)]
pub struct SlotState {
    pub id: String,
    pub film: Option<LoadedFilm>,
    pub active: bool,
    pub gains: Vec<ChannelValue<f32>>,
    pub mutes: Vec<ChannelValue<bool>>,
    pub can_activate: bool,
    pub inputs: u8,
    pub outputs: u8,
    pub optimise: bool,
    pub output_gains: Vec<ChannelValue<f32>>,
    pub output_mutes: Vec<ChannelValue<bool>>,
}

/// Writes the ezBEQ slot shape straight to the output. A `serde_json::Value`
/// tree of the four slots took ~60 KB of small allocations, which drained
/// internal RAM on every state push.
impl serde::Serialize for SlotState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.serialize_with_active(self.active, serializer)
    }
}

impl SlotState {
    fn serialize_with_active<S: serde::Serializer>(
        &self,
        active: bool,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let film = self.film.as_ref();
        let mut slot = serializer.serialize_struct("SlotState", 14)?;
        slot.serialize_field("id", &self.id)?;
        slot.serialize_field("last", film.map_or("Empty", |film| &film.title))?;
        slot.serialize_field("active", &active)?;
        slot.serialize_field("author", &film.and_then(|film| film.author.as_ref()))?;
        slot.serialize_field("gains", &self.gains)?;
        slot.serialize_field("mutes", &self.mutes)?;
        slot.serialize_field("canActivate", &self.can_activate)?;
        slot.serialize_field("inputs", &self.inputs)?;
        slot.serialize_field("outputs", &self.outputs)?;
        slot.serialize_field("optimise", &self.optimise)?;
        match film.and_then(|film| film.coefficients.as_ref()) {
            Some(coefficients) => slot.serialize_field("coefficients", coefficients)?,
            None => slot.skip_field("coefficients")?,
        }
        match film.and_then(|film| film.profile.as_ref()) {
            Some(profile) => slot.serialize_field("profile", profile)?,
            None => slot.skip_field("profile")?,
        }
        slot.serialize_field("outputGains", &self.output_gains)?;
        slot.serialize_field("outputMutes", &self.output_mutes)?;
        slot.end()
    }
}

/// The slots as sent to ezBEQ, with `active` read from the device's current
/// preset. Presets also change through the HTTP API, the TCP bridge, a
/// snapshot restore or the MiniDSP's remote, and none of those update the
/// stored slot state; the stored flag is the fallback when the read fails.
struct SlotsView<'a> {
    slots: &'a [SlotState],
    active_preset: Option<u8>,
}

impl serde::Serialize for SlotsView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Slot<'a>(&'a SlotState, bool);
        impl serde::Serialize for Slot<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.0.serialize_with_active(self.1, serializer)
            }
        }
        serializer.collect_seq(self.slots.iter().enumerate().map(|(i, slot)| {
            Slot(
                slot,
                self.active_preset
                    .map_or(slot.active, |preset| usize::from(preset) == i),
            )
        }))
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ChannelValue<T: Clone> {
    pub id: String,
    pub value: T,
}

/// Shared ezBEQ state.
pub struct EzBeqState {
    pub slots: [SlotState; NUM_SLOTS],
    stored_films: LoadedFilms,
    device: Option<(u32, Channels)>,
    pub has_clients: bool,
    pub pending_state: Option<String>,
    pub pending_error: Option<String>,
    status: Option<MasterStatusRaw>,
    shown: Option<MasterStatusRaw>,
    pub refresh: bool,
}

pub type SharedEzBeqState = Arc<Mutex<EzBeqState>>;

/// The channels the page offers.
#[derive(Clone, Copy, PartialEq)]
pub struct Channels {
    /// Inputs that take filters.
    inputs: u8,
    /// Inputs with a gain and mute.
    levels: u8,
    outputs: u8,
}

impl Channels {
    /// What a 2x4 HD has, shown until a device is known.
    pub const DEFAULT: Self = Self {
        inputs: 2,
        levels: 2,
        outputs: 4,
    };

    pub fn of(table: &DspTable) -> Self {
        let inputs = table.inputs.iter().enumerate();
        let levels = inputs
            .clone()
            .filter(|(i, _)| table.input_level(*i).is_some());
        Self {
            inputs: inputs.filter(|(_, input)| !input.peq.is_empty()).count() as u8,
            levels: levels.count() as u8,
            outputs: table.outputs.len() as u8,
        }
    }
}

fn empty_slots(shown: Channels) -> [SlotState; NUM_SLOTS] {
    fn channels<T: Clone + Default>(count: u8) -> Vec<ChannelValue<T>> {
        (0..count)
            .map(|ch| ChannelValue {
                id: (ch + 1).to_string(),
                value: T::default(),
            })
            .collect()
    }
    core::array::from_fn(|i| SlotState {
        id: (i + 1).to_string(),
        film: None,
        active: i == 0,
        gains: channels(shown.levels),
        mutes: channels(shown.levels),
        can_activate: true,
        inputs: shown.inputs,
        outputs: shown.outputs,
        optimise: true,
        output_gains: channels(shown.outputs),
        output_mutes: channels(shown.outputs),
    })
}

impl EzBeqState {
    pub fn new() -> Self {
        Self {
            slots: empty_slots(Channels::DEFAULT),
            stored_films: LoadedFilms::default(),
            device: None,
            has_clients: false,
            pending_state: None,
            pending_error: None,
            status: None,
            shown: None,
            refresh: false,
        }
    }

    pub fn is_outdated(&self, seen: Option<MasterStatusRaw>) -> bool {
        let visible = |status: MasterStatusRaw| (status.preset, status.volume, status.mute);
        seen.map(visible) != self.shown.map(visible)
    }

    fn show(&mut self, status: Option<MasterStatusRaw>) {
        self.shown = status;
        self.status = status.or(self.status);
    }

    fn activate(&mut self, slot_idx: usize) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            slot.active = i == slot_idx;
        }
    }

    fn show_levels(&mut self, levels: Vec<Option<Levels>>) {
        for (slot, levels) in self.slots.iter_mut().zip(levels) {
            let Some((inputs, outputs)) = levels else {
                continue;
            };
            let shown_inputs = slot.gains.iter_mut().zip(&mut slot.mutes);
            let shown_outputs = slot.output_gains.iter_mut().zip(&mut slot.output_mutes);
            let shown = shown_inputs.zip(inputs).chain(shown_outputs.zip(outputs));
            for ((gain, mute), known) in shown {
                let known = (known.0.unwrap_or(gain.value), known.1.unwrap_or(mute.value));
                self.refresh |= (gain.value, mute.value) != known;
                (gain.value, mute.value) = known;
            }
        }
    }
}

type Levels = (Vec<Level>, Vec<Level>);

fn known_levels(device: &DeviceState) -> Vec<Option<Levels>> {
    let known = (0..NUM_SLOTS as u8).map(|preset| device.preset_contents(preset));
    known
        .map(|contents| Some(reading::channel_levels(device.profile(), &contents?)))
        .collect()
}

/// Show what was loaded into the presets of a MiniDSP that was connected.
pub fn device_connected(beq_state: &SharedEzBeqState, device: &DeviceState) {
    let Some(table) = device.profile().dsp_table else {
        return;
    };
    save_films(beq_state);
    let connected = (device.serial(), Channels::of(table));
    let films = known_presets::load_films(Path::new(&storage::full_path("")), connected.0);
    let mut state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
    if state.device != Some(connected) {
        state.slots = empty_slots(connected.1);
        state.device = Some(connected);
        state.status = None;
        for (slot, film) in state.slots.iter_mut().zip(&films) {
            slot.film.clone_from(film);
        }
        state.stored_films = films;
    }
    for (preset, slot) in (0..).zip(&mut state.slots) {
        slot.film.take_if(|_| device.was_reset(preset));
    }
    state.refresh = true;
    drop(state);
    show_known_presets(beq_state, device);
}

/// Show gains and mutes that were set elsewhere, such as in `/config` or by another
/// program. Of a preset with other contents than before nobody can say which film its
/// filters belong to, unless it is a copy.
pub fn show_known_presets(beq_state: &SharedEzBeqState, device: &DeviceState) {
    let levels = known_levels(device);
    let selected = device.last_known_preset();
    let mut state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
    if state
        .device
        .is_none_or(|(shown, _)| shown != device.serial())
    {
        return;
    }
    let films = state.slots.each_ref().map(|slot| slot.film.clone());
    for (preset, origin) in device.take_replaced_presets() {
        if let Some(slot) = state.slots.get_mut(usize::from(preset)) {
            slot.film = origin.and_then(|from| films.get(usize::from(from))?.clone());
            state.refresh = true;
        }
    }
    state.show_levels(levels);
    if let Some(preset) = selected {
        state.activate(preset.into());
    }
}

/// Store what is loaded if that changed, so it is known after a restart.
pub fn save_films(beq_state: &SharedEzBeqState) {
    let (serial, films) = {
        let mut state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
        let mut stored = state.slots.iter().zip(&state.stored_films);
        let Some((serial, _)) = state.device else {
            return;
        };
        if stored.all(|(slot, stored)| slot.film == *stored) {
            return;
        }
        state.stored_films = state.slots.each_ref().map(|slot| slot.film.clone());
        (serial, state.stored_films.clone())
    };
    let root = storage::full_path("");
    if let Err(err) = known_presets::save_films(Path::new(&root), serial, &films) {
        warn!("cannot store which films are loaded: {err}");
    }
}

type EntryBiquads = (u8, f32, Vec<[f32; 5]>, bool);

/// Read biquad coefficients for an entry by digest hash (binary search).
///
/// Returns (filter_count, mv_adjust, coefficients[filter_count][5]).
pub fn read_entry_biquads_by_digest(
    digest_hex: &str,
    device_rate: u32,
) -> Result<EntryBiquads, Box<dyn std::error::Error>> {
    let target = parse_digest_prefix(digest_hex)?;

    let mut file = std::fs::File::open(storage::full_path("catalogue.bin"))?;
    let entry = command_text::read_entry(&mut file, &target, Some(device_rate))?;
    Ok((
        entry.coefficients.len() as u8,
        entry.mv,
        entry.coefficients,
        entry.optimised,
    ))
}

const INDEX_MISMATCH: &str = "catalogue metadata/index mismatch; update the bundle";

fn needs_refresh(error: &str) -> bool {
    error.contains("not found") || error.contains("No such file") || error == INDEX_MISMATCH
}

/// Resolve display metadata on the board, using the same binary index as the
/// coefficients. The record points into the existing sorted feed, avoiding a
/// second copy of every title/author in flash and all browser request rewriting.
fn entry_metadata(digest: &str) -> Result<(String, String), String> {
    let target = parse_digest_prefix(digest)?;
    let mut file =
        std::fs::File::open(storage::full_path("catalogue.bin")).map_err(|e| e.to_string())?;
    let entry = command_text::read_entry(&mut file, &target, None)?;
    let Some(offset) = entry.metadata_offset else {
        // Compatibility with old BEQ v2 bundles until their next data update.
        return Ok((digest.to_string(), String::new()));
    };
    let mut feed = std::io::BufReader::new(
        std::fs::File::open(storage::full_path("entry-metadata.jsonl"))
            .map_err(|e| e.to_string())?,
    );
    feed.seek(SeekFrom::Start(offset as u64))
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    feed.take(4096)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    // A stale offset usually lands inside a row, which doesn't parse.
    let row: Vec<serde_json::Value> = serde_json::from_str(&line).map_err(|_| INDEX_MISMATCH)?;
    if row.first().and_then(|v| v.as_str()) != Some(digest) {
        return Err(INDEX_MISMATCH.into());
    }
    let title = row
        .get(1)
        .and_then(|v| v.as_str())
        .ok_or("missing entry title")?;
    let author = row.get(2).and_then(|v| v.as_str()).unwrap_or("");
    Ok((
        truncate_utf8(title, 256).to_string(),
        truncate_utf8(author, 256).to_string(),
    ))
}

struct Filter {
    title: String,
    author: String,
    mv_adjust: f32,
    coeffs: Vec<[f32; 5]>,
    optimised: bool,
}

impl Filter {
    fn loaded(&self) -> LoadedFilm {
        LoadedFilm {
            title: self.title.clone(),
            author: Some(self.author.clone()).filter(|author| !author.is_empty()),
            coefficients: Some(
                if self.optimised {
                    "optimised"
                } else {
                    "standard"
                }
                .into(),
            ),
            profile: self.optimised.then(|| "float32-96k".into()),
        }
    }
}

fn beq_bands(device: &DeviceState) -> Result<Vec<Vec<u16>>, String> {
    let table = device
        .profile()
        .dsp_table
        .ok_or("device has no DSP table")?;
    let outputs = crate::settings::beq_outputs(device.serial());
    Ok(command_text::beq_bands(table, &outputs))
}

fn prepare_filter(device: &DeviceState, digest: &str) -> Result<Filter, String> {
    let (title, author) = entry_metadata(digest)?;
    let (_, mv_adjust, coeffs, optimised) =
        read_entry_biquads_by_digest(digest, device.profile().sample_rate)
            .map_err(|e| e.to_string())?;
    bands_for(device, coeffs.len())?;
    Ok(Filter {
        title,
        author,
        mv_adjust,
        coeffs,
        optimised,
    })
}

/// The bands of an entry with `filters` filters, or why it doesn't fit.
fn bands_for(device: &DeviceState, filters: usize) -> Result<Vec<Vec<u16>>, String> {
    let bands = beq_bands(device)?;
    if bands.is_empty() {
        return Err("the inputs of this miniDSP have no filters; choose outputs for BEQ filters on the board's status page".into());
    }
    if bands.len() < filters {
        return Err(format!(
            "this entry has {filters} filters and the inputs hold {}; choose outputs for the rest on the board's status page",
            bands.len()
        ));
    }
    Ok(bands)
}

/// Select a slot's preset and run `writes`, which belong together there and get the
/// slot to show what they have written. The state isn't locked meanwhile: the web
/// server's own task needs it too.
fn in_slot(
    beq_state: &SharedEzBeqState,
    device: &DeviceState,
    slot_idx: usize,
    writes: impl FnOnce(&mut PresetWatch<'_>, &mut SlotState) -> Result<(), UsbHidError>,
) -> Result<(), UsbHidError> {
    let preset = slot_idx as u8;
    device.set_preset(preset)?;
    show_known_presets(beq_state, device);
    let state = || beq_state.lock().unwrap_or_else(|e| e.into_inner());
    let mut slot = state().slots[slot_idx].clone();
    let written = device.in_one_preset(Some(preset), |watch| writes(watch, &mut slot));
    let mut state = state();
    state.slots[slot_idx] = slot;
    state.activate(slot_idx);
    written
}

/// Write a filter to its bands. Unused bands are set to bypass (identity filter).
fn write_filter(watch: &mut PresetWatch<'_>, filter: &Filter) -> Result<(), UsbHidError> {
    info!(
        "loading BEQ: {} ({} filters, mv={:+.1}dB)",
        filter.title,
        filter.coeffs.len(),
        filter.mv_adjust
    );
    let bands = bands_for(watch.device, filter.coeffs.len()).map_err(UsbHidError::Protocol)?;
    write_bands(watch, &bands, &filter.coeffs)
}

fn write_bands(
    watch: &mut PresetWatch<'_>,
    bands: &[Vec<u16>],
    filters: &[[f32; 5]],
) -> Result<(), UsbHidError> {
    let bands = bands.iter().enumerate().flat_map(|(index, channels)| {
        let coeffs = filters.get(index).copied();
        channels.iter().map(move |&addr| (addr, coeffs))
    });
    watch.replace_filters(&bands.collect::<Vec<_>>())
}

/// Set every band that BEQ filters use to bypass, and reset the inputs.
fn clear_filter(watch: &mut PresetWatch<'_>) -> Result<(), UsbHidError> {
    let device = watch.device;
    let bands = beq_bands(device).map_err(UsbHidError::Protocol)?;
    write_bands(watch, &bands, &[])?;
    let table = device.profile().dsp_table;
    for index in 0..table.map_or(0, |table| table.inputs.len()) {
        // Match ezBEQ clear: reset input gain and mute.
        if let Some((mute, gain)) = table.and_then(|table| table.input_level(index)) {
            device.set_channel_gain(gain, 0.0, true)?;
            device.set_channel_mute(mute, false)?;
            watch.check()?;
        }
    }
    Ok(())
}

fn parse_slot_index(slot_id: &str) -> Result<usize, String> {
    let slot_num = slot_id
        .parse::<usize>()
        .map_err(|_| format!("invalid slot id '{slot_id}'"))?;
    if !(1..=NUM_SLOTS).contains(&slot_num) {
        return Err(format!("slot id {slot_num} out of range (1..={NUM_SLOTS})"));
    }
    Ok(slot_num - 1)
}

/// Set gains and mutes of channels, whose mute and gain `addresses` gives. What
/// makes it quieter comes first.
fn set_levels(
    device: &DeviceState,
    gains: &[ChannelValue<f32>],
    mutes: &[ChannelValue<bool>],
    addresses: impl Fn(usize) -> Option<(u16, u16)>,
) -> Result<(), UsbHidError> {
    let of = |id: &str| {
        let index = id.parse::<usize>().ok().and_then(|id| id.checked_sub(1));
        index
            .and_then(&addresses)
            .ok_or_else(|| UsbHidError::Protocol(format!("channel {id} has no gain or mute")))
    };
    let set_mutes = |muted: bool| {
        let mut mutes = mutes.iter().filter(|mute| mute.value == muted);
        mutes.try_for_each(|mute| device.set_channel_mute(of(&mute.id)?.0, muted))
    };
    set_mutes(true)?;
    for gain in gains {
        device.set_channel_gain(of(&gain.id)?.1, gain.value, true)?;
    }
    set_mutes(false)
}

/// Validate advertised PATCH fields before changing the active preset or DSP.
fn validate_patch(device: &DeviceState, json: &serde_json::Value) -> Result<(), String> {
    let fields = json.as_object().ok_or("device patch must be an object")?;
    for key in fields.keys() {
        if !["masterVolume", "mute", "slots"].contains(&key.as_str()) {
            return Err(format!("unsupported device patch field {key}"));
        }
    }
    if let Some(vol) = json.get("masterVolume") {
        let vol = vol.as_f64().ok_or("masterVolume must be a number")?;
        if !vol.is_finite() || !(-127.0..=0.0).contains(&vol) {
            return Err("masterVolume must be between -127 and 0 dB".into());
        }
    }
    if json.get("mute").is_some_and(|v| !v.is_boolean()) {
        return Err("mute must be a boolean".into());
    }
    let Some(slots) = json.get("slots") else {
        return Ok(());
    };
    let table = device
        .profile()
        .dsp_table
        .ok_or("device has no DSP table")?;
    for slot in slots.as_array().ok_or("slots must be an array")? {
        let fields = slot.as_object().ok_or("slot must be an object")?;
        parse_slot_index(
            slot.get("id")
                .and_then(|v| v.as_str())
                .ok_or("slot patch missing id")?,
        )?;
        for key in fields.keys() {
            if ![
                "id",
                "entry",
                "title",
                "author",
                "gains",
                "mutes",
                "outputGains",
                "outputMutes",
                "optimise",
                "active",
            ]
            .contains(&key.as_str())
            {
                return Err(format!("unsupported slot patch field {key}"));
            }
        }
        command_text::slot_steps(slot)?;
        if let Some(value) = slot.get("optimise") {
            if value.as_bool() != Some(true) {
                return Err("this bundle always selects published optimised coefficients; disabling optimisation is unsupported".into());
            }
        }
        if let Some(entry) = slot.get("entry") {
            let digest = entry.as_str().ok_or("slot entry must be a string")?;
            if !digest.is_empty() {
                prepare_filter(device, digest)?;
            }
        }
        for key in ["title", "author"] {
            if slot
                .get(key)
                .is_some_and(|v| !v.is_string() || v.as_str().unwrap().len() > 256)
            {
                return Err(format!("{key} must be a string of at most 256 bytes"));
            }
        }
        for (key, output, gain) in [
            ("gains", false, true),
            ("mutes", false, false),
            ("outputGains", true, true),
            ("outputMutes", true, false),
        ] {
            if let Some(values) = slot.get(key) {
                for value in values
                    .as_array()
                    .ok_or_else(|| format!("{key} must be an array"))?
                {
                    let ch = value
                        .get("id")
                        .and_then(|v| v.as_str())
                        .ok_or("channel id must be a string")?
                        .parse::<usize>()
                        .map_err(|_| "invalid channel id")?;
                    let idx = ch.checked_sub(1).ok_or("channel ids start at 1")?;
                    if output {
                        if table.outputs.get(idx).is_none() {
                            return Err("output channel out of range".into());
                        }
                    } else {
                        table.input_level(idx).ok_or("input has no gain or mute")?;
                    }
                    if gain {
                        let number = value
                            .get("value")
                            .and_then(|v| v.as_f64())
                            .ok_or("gain must be a number")?;
                        if !number.is_finite() || !(-72.0..=12.0).contains(&number) {
                            return Err("gain out of range".into());
                        }
                    } else if !value.get("value").is_some_and(|v| v.is_boolean()) {
                        return Err("mute must be a boolean".into());
                    }
                }
            }
        }
    }
    Ok(())
}

#[path = "ezbeq_contract.rs"]
mod command_text;

fn show_changes<T: Clone>(shown: &mut [ChannelValue<T>], changes: Vec<ChannelValue<T>>) {
    for change in changes {
        if let Some(channel) = shown.iter_mut().find(|channel| channel.id == change.id) {
            channel.value = change.value;
        }
    }
}

/// The ezBEQ device object, borrowed from the slot state and serialized directly.
#[derive(serde::Serialize)]
struct DeviceStateBody<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'static str,
    #[serde(rename = "masterVolume")]
    master_volume: f32,
    mute: bool,
    connected: bool,
    // Null is understood by: hide the sticky toggle and profile
    // comparisons, while still rendering each loaded slot's provenance chip.
    optimisation: (),
    slots: SlotsView<'a>,
}

/// Callers read the status before they take the ezBEQ lock: the MiniDSP can
/// take seconds to answer, and the web server's own task needs the lock.
fn device_state_body(ms: Option<MasterStatusRaw>, beq_state: &EzBeqState) -> DeviceStateBody<'_> {
    let connected = ms.is_some();
    let ms = ms.or(beq_state.status);
    DeviceStateBody {
        kind: "minidsp",
        name: "master",
        master_volume: ms.as_ref().map(|m| m.volume_db()).unwrap_or(-10.0),
        mute: ms.as_ref().map(|m| m.is_muted()).unwrap_or(false),
        connected,
        optimisation: (),
        slots: SlotsView {
            slots: &beq_state.slots,
            active_preset: ms.as_ref().map(|m| m.preset),
        },
    }
}

fn state_message(body: &str) -> String {
    format!(r#"{{"message":"DeviceState","data":{body}}}"#)
}

/// Build the DeviceState JSON for the ezBEQ WebSocket protocol.
pub fn device_state_json(device: Option<&DeviceState>, beq_state: &SharedEzBeqState) -> String {
    let status = device.and_then(|device| device.get_master_status().ok());
    let mut beq_state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
    beq_state.show(status);
    let body = serde_json::to_string(&device_state_body(status, &beq_state)).unwrap_or_default();
    let message = state_message(&body);
    if let Some(waiting) = &mut beq_state.pending_state {
        waiting.clone_from(&message);
    }
    message
}

/// Sending stays with the WebSocket worker: detached sends wait for the httpd task.
fn publish(status: Option<MasterStatusRaw>, beq_state: &SharedEzBeqState) -> String {
    let mut beq_state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
    beq_state.show(status);
    let body = serde_json::to_string(&device_state_body(status, &beq_state)).unwrap_or_default();
    if beq_state.has_clients {
        beq_state.pending_state = Some(state_message(&body));
    }
    body
}

/// Answers for a slot write that didn't finish. Its filters are unknown then,
/// unless it was refused before anything was written.
fn send_stopped_slot<C: esp_idf_svc::http::server::Connection>(
    beq: &SharedEzBeqState,
    req: esp_idf_svc::http::server::Request<C>,
    serial: u32,
    slot_idx: usize,
    stopped: StoppedWrite<UsbHidError>,
) -> Result<(), C::Error> {
    match stopped {
        Stopped::Busy => send_beq_error(beq, req, 409, crate::http::DEVICE_BUSY),
        Stopped::Failed {
            error: error @ UsbHidError::Conflict(_),
            started_over: false,
            ..
        } => send_beq_error(beq, req, 409, &error.to_string()),
        Stopped::Failed { device, error, .. } => {
            fail_slots(device.as_deref(), beq, serial, &[slot_idx]);
            send_beq_error(beq, req, 500, &error.to_string())
        }
    }
}

/// Another MiniDSP than the one with `serial` may be connected by now.
fn fail_slots(
    device: Option<&DeviceState>,
    beq_state: &SharedEzBeqState,
    serial: u32,
    failed: &[usize],
) {
    let mut state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
    if state.device.is_none_or(|(shown, _)| shown != serial) {
        return;
    }
    for &slot_idx in failed {
        state.slots[slot_idx].film = Some(LoadedFilm {
            title: "ERROR".into(),
            ..Default::default()
        });
    }
    drop(state);
    publish(device.and_then(status_without_waiting), beq_state);
}

fn clear_slot(slot: &mut SlotState) {
    slot.film = None;
    for gain in &mut slot.gains {
        gain.value = 0.0;
    }
    for mute in &mut slot.mutes {
        mute.value = false;
    }
}

fn channel_values<T: Clone + serde::de::DeserializeOwned>(
    patch: &serde_json::Value,
    key: &str,
) -> Result<Vec<ChannelValue<T>>, UsbHidError> {
    patch.get(key).map_or_else(
        || Ok(Vec::new()),
        |value| {
            serde_json::from_value(value.clone())
                .map_err(|_| UsbHidError::Protocol(format!("invalid slot {key}")))
        },
    )
}

fn apply_slot(
    watch: &mut PresetWatch<'_>,
    patch: &serde_json::Value,
    steps: &[command_text::SlotStep],
    slot: &mut SlotState,
) -> Result<(), UsbHidError> {
    let device = watch.device;
    let table = device.profile().dsp_table;
    for step in steps {
        match step {
            command_text::SlotStep::Inputs => {
                let gains = channel_values::<f32>(patch, "gains")?;
                let mutes = channel_values::<bool>(patch, "mutes")?;
                set_levels(device, &gains, &mutes, |index| table?.input_level(index))?;
                show_changes(&mut slot.gains, gains);
                show_changes(&mut slot.mutes, mutes);
            }
            command_text::SlotStep::Outputs => {
                let gains = channel_values::<f32>(patch, "outputGains")?;
                let mutes = channel_values::<bool>(patch, "outputMutes")?;
                set_levels(device, &gains, &mutes, |index| {
                    let output = table?.outputs.get(index)?;
                    Some((output.mute, output.gain))
                })?;
                show_changes(&mut slot.output_gains, gains);
                show_changes(&mut slot.output_mutes, mutes);
            }
            command_text::SlotStep::Entry => {
                let Some(entry) = patch.get("entry") else {
                    continue;
                };
                let digest = entry.as_str().unwrap_or_default();
                if digest.is_empty() {
                    clear_filter(watch)?;
                    clear_slot(slot);
                } else {
                    let filter = prepare_filter(device, digest).map_err(UsbHidError::Protocol)?;
                    write_filter(watch, &filter)?;
                    slot.film = Some(filter.loaded());
                }
            }
            command_text::SlotStep::Activate => {}
        }
        watch.check()?;
    }
    Ok(())
}

fn storage_json_or_default(path: &str, default: &str) -> String {
    storage::read_file(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_else(|| default.to_string())
}

/// Stream compact, build-time-sorted rows with bounded RAM, including arbitrary
/// since/limit queries. The browser receives the upstream object representation.
fn send_recent_changes<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
) -> Result<(), C::Error> {
    use esp_idf_svc::io::Write;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    // ESP32 may boot without a synchronised wall clock. The feed/listing are
    // built at the same instant; use that snapshot time until a real clock exists.
    let now = if now >= 1_600_000_000 {
        now
    } else {
        storage::read_file("catalogue-built-at.txt")
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(now)
    };
    let mut since = now - 14 * 24 * 60 * 60;
    let mut limit = 50i64;
    if let Some((_, query)) = req.uri().split_once('?') {
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            if key == "since" || key == "limit" {
                let number = match value.parse::<i64>() {
                    Ok(number) => number,
                    Err(_) => {
                        return crate::http::send_error(
                            req,
                            400,
                            "since and limit must be integers",
                        )
                    }
                };
                if key == "since" {
                    since = number;
                } else {
                    limit = number;
                }
            }
        }
    }
    let file = match std::fs::File::open(storage::full_path("recent-changes.jsonl")) {
        Ok(file) => file,
        Err(_) => return crate::http::send_json(req, 200, "[]"),
    };
    let mut resp = req.into_response(
        200,
        None,
        &[
            ("Content-Type", "application/json"),
            ("Cache-Control", "no-store"),
        ],
    )?;
    resp.write_all(b"[")?;
    let mut count = 0i64;
    for (idx, line) in std::io::BufReader::new(file).lines().enumerate() {
        // A read error repeats forever, so it ends the listing.
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                log::warn!("recent-changes read failed: {e}");
                break;
            }
        };
        let row = serde_json::from_str::<Vec<serde_json::Value>>(&line).ok();
        let Some(row) = row.filter(|row| row.len() == 10) else {
            log::warn!("invalid recent-changes row");
            continue;
        };
        let created = row[7].as_i64().unwrap_or(0);
        let updated = row[8].as_i64().unwrap_or(0);
        if created.max(updated) < since {
            break;
        }
        let mut entry = serde_json::Map::new();
        for (key, value) in [
            "id",
            "formattedTitle",
            "year",
            "author",
            "content_type",
            "audioTypes",
            "language",
            "created_at",
            "updated_at",
            "freshness",
        ]
        .into_iter()
        .zip(row)
        {
            if !value.is_null() && value != "" && value != 0 && value != serde_json::json!([]) {
                entry.insert(key.into(), value);
            }
        }
        if let Some(content) = entry.get("content_type").cloned() {
            entry.insert("contentType".into(), content);
        }
        if count > 0 {
            resp.write_all(b",")?;
        }
        resp.write_all(serde_json::Value::Object(entry).to_string().as_bytes())?;
        count += 1;
        if limit > 0 && count >= limit {
            break;
        }
        if idx % 32 == 31 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    resp.write_all(b"]")?;
    Ok(())
}

/// The stock UI reports HTTP status but discards error bodies. Its state socket
/// already understands Error messages, so surface the explanation there without
/// rewriting browser fetch() or changing upstream UI code.
fn send_beq_error<C: esp_idf_svc::http::server::Connection>(
    beq: &SharedEzBeqState,
    req: esp_idf_svc::http::server::Request<C>,
    status: u16,
    message: &str,
) -> Result<(), C::Error> {
    let mut state = beq.lock().unwrap_or_else(|e| e.into_inner());
    if state.has_clients {
        state.pending_error = Some(
            serde_json::json!({"message": "Error", "data": message, "persistent": false})
                .to_string(),
        );
    }
    drop(state);
    crate::http::send_error(req, status, message)
}

struct PatchError {
    in_slot: bool,
    status: u16,
    message: String,
}

impl PatchError {
    fn new(status: u16, message: String) -> Self {
        Self {
            in_slot: false,
            status,
            message,
        }
    }
}

impl std::fmt::Display for PatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn send_refreshing<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    error: &str,
) -> Result<(), C::Error> {
    let started = crate::updater::trigger_background_refresh("catalogue entry unavailable");
    let body = serde_json::json!({"error": error, "refreshStarted": started});
    crate::http::send_json(req, 404, &body.to_string())
}

// ---------------------------------------------------------------------------
// HTTP route registration
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BeqOutputs {
    outputs: Vec<usize>,
    /// The MiniDSP they were chosen for.
    serial: Option<u32>,
}

fn beq_outputs_json(device: &DeviceState) -> String {
    let table = device.profile().dsp_table;
    serde_json::json!({
        "inputBands": table.map_or(0, |table| command_text::beq_bands(table, &[]).len()),
        "outputCount": table.map_or(0, |table| table.outputs.len()),
        "outputs": crate::settings::beq_outputs(device.serial()),
        "serial": device.serial(),
    })
    .to_string()
}

/// Register ezBEQ REST API routes on the HTTP server.
pub fn register_routes(
    server: &mut esp_idf_svc::http::server::EspHttpServer<'static>,
    device_state: SharedDeviceState,
    audio_state: crate::usb_audio::SharedAudioState,
    beq_state: SharedEzBeqState,
    nvs: esp_idf_svc::nvs::EspDefaultNvsPartition,
) -> Result<(), esp_idf_svc::sys::EspError> {
    use crate::http::{get_device, reject_hid_during_playback, send_error, send_json};
    use esp_idf_svc::http::Method;

    {
        let st = device_state.clone();
        server.fn_handler(
            "/settings/beq-outputs",
            Method::Get,
            move |req| match get_device(&st) {
                Some(dev) => send_json(req, 200, &beq_outputs_json(&dev)),
                None => send_error(req, 503, "no device"),
            },
        )?;
    }
    {
        let st = device_state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        let partition = nvs;
        server.fn_handler("/settings/beq-outputs", Method::Post, move |req| {
            let mut req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let body = match read_request_body(&mut req, 512) {
                Ok(body) => body,
                Err((status, message)) => return send_error(req, status, message),
            };
            let Some(dev) = get_device(&st) else {
                return send_error(req, 503, "no device");
            };
            let choice: BeqOutputs = match parse_json(&body) {
                Ok(choice) => choice,
                Err(err) => return send_error(req, 400, &format!("invalid outputs: {err}")),
            };
            if choice.serial.is_some_and(|serial| serial != dev.serial()) {
                return send_error(req, 409, "Another MiniDSP is connected now. Reload the page.");
            }
            let table = dev.profile().dsp_table;
            let count = table.map_or(0, |table| table.outputs.len());
            if choice.outputs.iter().any(|&output| output >= count) {
                return send_error(req, 400, &format!("outputs are 0 to {}", count.max(1) - 1));
            }
            let Some(_operation) = dev.begin_operation_with_wait(OPERATION_WAIT) else {
                return send_error(req, 409, crate::http::DEVICE_BUSY);
            };
            let bands = |outputs: &[usize]| {
                table.map_or(Vec::new(), |table| command_text::beq_bands(table, outputs).concat())
            };
            let now = bands(&crate::settings::beq_outputs(dev.serial()));
            let kept = bands(&choice.outputs);
            let is_loaded = |slot: &SlotState| slot.film.is_some();
            if now.iter().any(|band| !kept.contains(band))
                && (beq.lock().unwrap_or_else(|e| e.into_inner()).slots.iter()).any(is_loaded)
            {
                return send_error(req, 409, "Clear the loaded films first. Their filters would stay on the outputs you remove.");
            }
            match crate::settings::save_beq_outputs(&partition, dev.serial(), &choice.outputs) {
                Ok(()) => send_json(req, 200, &beq_outputs_json(&dev)),
                Err(err) => send_error(req, 500, &format!("saving the outputs failed: {err}")),
            }
        })?;
    }

    // GET /api/1/version
    server.fn_handler("/api/1/version", Method::Get, |req| {
        let version = env!("CARGO_PKG_VERSION");
        let body = format!(r#"{{"version":"{version}"}}"#);
        send_json(req, 200, &body)
    })?;

    // Catalogue filter metadata endpoints — served from the flashed/updater-managed bundle.
    for (path, storage_path) in [
        ("/api/1/authors", "authors.json"),
        ("/api/1/filterauthors", "filterauthors.json"),
        ("/api/1/years", "years.json"),
        ("/api/1/audiotypes", "audiotypes.json"),
        ("/api/1/contenttypes", "contenttypes.json"),
        ("/api/1/languages", "languages.json"),
    ] {
        server.fn_handler(path, Method::Get, move |req| {
            let body = storage_json_or_default(storage_path, "[]");
            send_json(req, 200, &body)
        })?;
    }

    server.fn_handler("/api/1/whats-new", Method::Get, |req| {
        send_recent_changes(req)
    })?;
    // Parameter comparisons require authored filter parameters, which are not stored.
    server.fn_handler("/api/1/catalogue/filters", Method::Get, |req| {
        send_error(
            req,
            404,
            "filter parameter comparisons are unavailable on this device",
        )
    })?;

    // GET /api/2/devices — device list with ezBEQ state
    {
        let st = device_state.clone();
        let beq = beq_state.clone();
        server.fn_handler("/api/2/devices", Method::Get, move |req| {
            let status = get_device(&st).and_then(|dev| status_without_waiting(&dev));
            send_json(req, 200, &device_state_json_rest(status, &beq))
        })?;
    }

    // GET /api/1/devices/master/levels — direct level snapshot in upstream ezBEQ shape
    {
        let st = device_state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/api/1/devices/master/levels", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let _op = match dev.begin_operation_with_wait(OPERATION_WAIT) {
                Some(op) => op,
                None => return send_error(req, 409, crate::http::DEVICE_BUSY),
            };
            match dev.get_status_summary() {
                Ok(status) => send_json(req, 200, &levels_json("master", &status)),
                Err(e) => send_error(req, usb_status(&e), &format!("read_levels: {e}")),
            }
        })?;
    }

    // PUT /api/1/devices/master/filter/{slot} — load a BEQ filter by digest
    for slot_idx in 0..NUM_SLOTS {
        let st = device_state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        let path = format!("/api/1/devices/master/filter/{}", slot_idx + 1);
        server.fn_handler(&path, Method::Put, move |mut req| {
            req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };

            // Stock UI body: {"entryId": "<digest>"}; metadata resolves locally.
            let body = match read_request_body(&mut req, 1024) {
                Ok(body) => body,
                Err((status, message)) => return send_beq_error(&beq, req, status, message),
            };
            let json: serde_json::Value = match parse_json(&body) {
                Ok(v) => v,
                Err(_) => return send_beq_error(&beq, req, 400, "invalid JSON"),
            };

            let digest = match json.get("entryId").and_then(|v| v.as_str()) {
                Some(id) => id,
                None => return send_beq_error(&beq, req, 400, "missing entryId"),
            };

            if let Err(e) = parse_digest_prefix(digest) {
                return send_beq_error(&beq, req, 400, &e);
            }
            let filter = match prepare_filter(&dev, digest) {
                Ok(filter) => filter,
                Err(e) if needs_refresh(&e) => return send_refreshing(req, &e),
                Err(e) => return send_beq_error(&beq, req, 400, &e),
            };
            let serial = dev.serial();
            let loaded = write_surviving_stall(&st, dev, "BEQ load", |dev| {
                in_slot(&beq, dev, slot_idx, |watch, slot| {
                    write_filter(watch, &filter)?;
                    slot.film = Some(filter.loaded());
                    Ok(())
                })?;
                Ok(publish(dev.get_master_status().ok(), &beq))
            });
            match loaded {
                Ok((_, body)) => send_json(req, 200, &body),
                Err(stopped) => send_stopped_slot(&beq, req, serial, slot_idx, stopped),
            }
        })?;
    }

    // DELETE /api/1/devices/master/filter/{slot} — clear a BEQ filter
    for slot_idx in 0..NUM_SLOTS {
        let st = device_state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        let path = format!("/api/1/devices/master/filter/{}", slot_idx + 1);
        server.fn_handler(&path, Method::Delete, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let serial = dev.serial();
            let cleared = write_surviving_stall(&st, dev, "BEQ clear", |dev| {
                in_slot(&beq, dev, slot_idx, |watch, slot| {
                    clear_filter(watch)?;
                    clear_slot(slot);
                    Ok(())
                })?;
                Ok(publish(dev.get_master_status().ok(), &beq))
            });
            match cleared {
                Ok((_, body)) => send_json(req, 200, &body),
                Err(stopped) => send_stopped_slot(&beq, req, serial, slot_idx, stopped),
            }
        })?;
    }

    // PATCH /api/3/devices/master — device control (volume, mute)
    {
        let st = device_state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        server.fn_handler("/api/3/devices/master", Method::Patch, move |mut req| {
            req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let body = match read_request_body(&mut req, 4096) {
                Ok(body) => body,
                Err((status, message)) => return send_beq_error(&beq, req, status, message),
            };
            let json: serde_json::Value = match parse_json(&body) {
                Ok(v) => v,
                Err(_) => return send_beq_error(&beq, req, 400, "invalid JSON"),
            };
            if let Err(e) = validate_patch(&dev, &json) {
                if needs_refresh(&e) {
                    crate::updater::trigger_background_refresh("catalogue entry unavailable");
                }
                return send_beq_error(&beq, req, 400, &e);
            }

            let slots = json.get("slots").and_then(|v| v.as_array());
            let slots = slots.map_or(&[][..], Vec::as_slice);
            let volume = json.get("masterVolume").and_then(|v| v.as_f64());
            let volume = volume.map(|db| db as f32);
            let mute = json.get("mute").and_then(|v| v.as_bool());
            let raises_levels = volume.is_some() || mute == Some(false);
            let mut lowered = false;
            let mut has_written = false;
            let mut unfinished = Vec::new();
            let serial = dev.serial();
            let failed = |what: &str, e: UsbHidError| {
                let status = usb_status(&e);
                let status = if slots.is_empty() {
                    status
                } else {
                    status_after_writes(status)
                };
                PatchError::new(status, format!("{what}: {e}"))
            };
            let patched = write_surviving_stall_if(
                &st,
                dev,
                "ezBEQ change",
                |error: &PatchError| error.in_slot && !raises_levels,
                |dev| {
                    if !std::mem::replace(&mut lowered, true) {
                        if mute == Some(true) {
                            dev.set_mute(true).map_err(|e| failed("set_mute", e))?;
                            has_written = true;
                        } else if let Some(db) = volume.filter(|_| !slots.is_empty()) {
                            dev.lower_volume_db(db)
                                .map_err(|e| failed("set_volume", e))?;
                            has_written = true;
                        }
                    }
                    for slot in slots {
                        let slot_idx = slot
                            .get("id")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| "slot patch missing id".to_string())
                            .and_then(parse_slot_index)
                            .map_err(|e| PatchError::new(400, e))?;
                        let steps = command_text::slot_steps(slot).unwrap(); // validated above
                        if steps.is_empty() {
                            continue;
                        }
                        let applied = in_slot(&beq, dev, slot_idx, |watch, shown| {
                            apply_slot(watch, slot, &steps, shown)
                        });
                        if !matches!(applied, Err(UsbHidError::Conflict(_))) {
                            has_written = true;
                            unfinished.retain(|&failed| failed != slot_idx);
                            unfinished.extend(applied.is_err().then_some(slot_idx));
                        }
                        applied.map_err(|error| PatchError {
                            in_slot: true,
                            status: if has_written { 500 } else { 409 },
                            message: error.to_string(),
                        })?;
                    }
                    if let Some(db) = volume {
                        dev.set_volume_db(db).map_err(|e| failed("set_volume", e))?;
                    }
                    if mute == Some(false) {
                        dev.set_mute(false).map_err(|e| failed("set_mute", e))?;
                    }
                    Ok(publish(dev.get_master_status().ok(), &beq))
                },
            );
            match patched {
                Ok((_, body)) => send_json(req, 200, &body),
                Err(Stopped::Busy) => send_beq_error(&beq, req, 409, crate::http::DEVICE_BUSY),
                Err(Stopped::Failed {
                    device: dev, error, ..
                }) => {
                    if !unfinished.is_empty() {
                        fail_slots(dev.as_deref(), &beq, serial, &unfinished);
                    }
                    send_beq_error(&beq, req, error.status, &error.message)
                }
            }
        })?;
    }

    // PUT /commands — upstream coefficient uploads (one-based channels/slot).
    {
        let st = device_state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        server.fn_handler("/api/1/devices/master/commands", Method::Put, move |mut req| {
            req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_beq_error(&beq, req, 503, "no device"),
            };
            let body = match read_request_body(&mut req, 16 * 1024) {
                Ok(body) => body,
                Err((status, message)) => return send_beq_error(&beq, req, status, message),
            };
            let json: serde_json::Value = match parse_json(&body) {
                Ok(v) => v,
                Err(_) => return send_beq_error(&beq, req, 400, "invalid JSON"),
            };
            if json.get("commandType").and_then(|v| v.as_str()) != Some("bq") {
                return send_beq_error(&beq, req, 400, "only commandType 'bq' is supported; export miniDSP biquad coefficient text (filt/rs filter design is unavailable)");
            }
            let Some(text) = json.get("commands").and_then(|v| v.as_str()) else {
                return send_beq_error(&beq, req, 400, "commands must contain coefficient text");
            };
            let biquads = match command_text::parse_biquads(text) {
                Ok(biquads) => biquads,
                Err(e) => return send_beq_error(&beq, req, 400, &e),
            };
            let slot_idx = match json.get("slot").and_then(|v| v.as_str()).ok_or("missing slot")
                .and_then(|id| parse_slot_index(id).map_err(|_| "slot must be 1-4")) {
                Ok(idx) => idx,
                Err(e) => return send_beq_error(&beq, req, 400, e),
            };
            let Some(overwrite) = json.get("overwrite").and_then(|v| v.as_bool()) else {
                return send_beq_error(&beq, req, 400, "overwrite must be a boolean");
            };
            let Some(table) = dev.profile().dsp_table else {
                return send_beq_error(&beq, req, 400, "device has no DSP table");
            };
            let mut targets = Vec::new();
            let mut has_inputs = false;
            for (key, output) in [("inputs", false), ("outputs", true)] {
                let Some(channels) = json.get(key).and_then(|v| v.as_array()) else {
                    return send_beq_error(&beq, req, 400, "inputs and outputs must be channel arrays");
                };
                for ch in channels {
                    let Some(idx) = ch.as_u64().and_then(|ch| ch.checked_sub(1)).and_then(|ch| usize::try_from(ch).ok()) else {
                        return send_beq_error(&beq, req, 400, "channel ids must be positive integers");
                    };
                    let bands = if output { table.outputs.get(idx).map(|ch| ch.peq) }
                                else { table.inputs.get(idx).map(|ch| ch.peq) };
                    let Some(bands) = bands else {
                        return send_beq_error(&beq, req, 400, "channel out of range");
                    };
                    if bands.len() < biquads.len() {
                        return send_beq_error(&beq, req, 400, "too many biquads for selected channel");
                    }
                    targets.push(bands);
                    has_inputs |= !output;
                }
            }
            if targets.is_empty() {
                return send_beq_error(&beq, req, 400, "select at least one input or output channel");
            }
            let (mut touched, mut new) = (Vec::new(), Vec::new());
            for bands in &targets {
                for action in command_text::band_actions(&biquads, overwrite, bands.len()) {
                    let index = match action {
                        command_text::BandAction::Write { index, coefficients } => {
                            new.push((bands[index].addr, Some(coefficients)));
                            index
                        }
                        command_text::BandAction::Bypass { index } => index,
                    };
                    touched.push(bands[index].addr);
                }
            }
            let serial = dev.serial();
            let written = write_surviving_stall(&st, dev, "coefficient upload", |dev| {
                in_slot(&beq, dev, slot_idx, |watch, slot| {
                    dev.bypass_filters(&touched, true)?;
                    watch.replace_filters(&new)?;
                    if has_inputs {
                        slot.film = Some(LoadedFilm {
                            title: "CUSTOM".into(),
                            coefficients: Some("standard".into()),
                            ..Default::default()
                        });
                    }
                    Ok(())
                })?;
                Ok(publish(dev.get_master_status().ok(), &beq))
            });
            match written {
                Ok((_, body)) => send_json(req, 200, &body),
                Err(stopped) => send_stopped_slot(&beq, req, serial, slot_idx, stopped),
            }
        })?;
    }

    // PUT /api/1/devices/master/config/{slot}/active — activate a slot
    for slot_idx in 0..NUM_SLOTS {
        let st = device_state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        let path = format!("/api/1/devices/master/config/{}/active", slot_idx + 1);
        server.fn_handler(&path, Method::Put, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let changed = change_preset(&st, dev, slot_idx as u8, |dev| {
                show_known_presets(&beq, dev);
                Ok(publish(dev.get_master_status().ok(), &beq))
            });
            let stopped = match changed {
                Ok(body) => return send_json(req, 200, &body),
                Err(stopped) => stopped,
            };
            let reason = match &stopped {
                Stopped::Busy => crate::http::DEVICE_BUSY.into(),
                Stopped::Failed { error, .. } => format!("set_preset: {error}"),
            };
            send_beq_error(&beq, req, stopped.status(usb_status), &reason)
        })?;
    }

    // GET /api/1/search — catalogue search (handled client-side by shim, return empty)
    server.fn_handler("/api/1/search", Method::Get, |req| {
        send_json(req, 200, "[]")
    })?;

    info!("ezBEQ API routes registered");
    Ok(())
}

/// A page opened during a film load, a restore or playback shows what is known
/// instead of an error, as ezBEQ does.
fn status_without_waiting(dev: &DeviceState) -> Option<MasterStatusRaw> {
    const LEVEL_READS_TAKE: Duration = Duration::from_millis(100);
    if crate::is_playing() {
        return dev.last_status();
    }
    match dev.begin_operation_with_wait(LEVEL_READS_TAKE) {
        Some(_op) => dev.get_master_status().ok(),
        None => dev.last_status(),
    }
}

/// Build REST response for GET /api/2/devices (different envelope than WS).
fn device_state_json_rest(status: Option<MasterStatusRaw>, beq_state: &SharedEzBeqState) -> String {
    #[derive(serde::Serialize)]
    struct Devices<'a> {
        master: DeviceStateBody<'a>,
    }
    let beq_state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
    serde_json::to_string(&Devices {
        master: device_state_body(status, &beq_state),
    })
    .unwrap_or_default()
}

pub(crate) fn levels_json(name: &str, status: &StatusSummary) -> String {
    let mut levels = serde_json::Map::new();
    for (i, &v) in status.input_levels.iter().enumerate() {
        levels.insert(format!("I{i}"), serde_json::Value::from(v));
    }
    for (i, &v) in status.output_levels.iter().enumerate() {
        levels.insert(format!("O{i}"), serde_json::Value::from(v));
    }

    let ts = (unsafe { esp_idf_sys::esp_timer_get_time() } as f64) / 1_000_000.0;
    serde_json::to_string(&serde_json::json!({
        "name": name,
        "ts": ts,
        "levels": levels,
    }))
    .unwrap_or_default()
}
