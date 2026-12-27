//! ezBEQ integration: filter load/clear, slot state, REST API handlers.
//!
//! Reads biquad coefficients from the binary catalogue index on LittleFS,
//! writes them to MiniDSP input PEQ bands via USB HID.
//!
//! Entry lookup uses digest-based binary search (BEQ v3; v2 read compatibility).
//! The browser fetches the full catalogue through the board's same-origin
//! `/database.json` endpoint. The board stores a compressed metadata listing
//! and a binary coefficient index, plus a sorted feed used for slot metadata.

use crate::device::DeviceState;
use crate::http::{
    read_request_body, usb_status, write_surviving_stall, write_surviving_stall_if,
    SharedDeviceState, StoppedWrite, OPERATION_WAIT,
};
use crate::resume::Stopped;
use crate::service_input::{parse_digest_prefix, truncate_utf8};
use crate::storage;
use log::info;
use minidsp_protocol::eeprom::MasterStatusRaw;
use minidsp_protocol::status::StatusSummary;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

/// Number of ezBEQ slots (matches MiniDSP presets 1-4).
const NUM_SLOTS: usize = 4;

/// Bypass biquad: identity filter [1, 0, 0, 0, 0].
const BYPASS_COEFFS: [f32; 5] = [1.0, 0.0, 0.0, 0.0, 0.0];

/// Per-slot state tracking.
#[derive(Clone, Default)]
pub struct SlotState {
    pub id: String,
    pub last: String,
    pub active: bool,
    pub author: Option<String>,
    pub gains: Vec<ChannelValue<f32>>,
    pub mutes: Vec<ChannelValue<bool>>,
    pub can_activate: bool,
    pub inputs: u8,
    pub outputs: u8,
    pub optimise: bool,
    pub coefficients: Option<String>,
    pub profile: Option<String>,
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
        // An empty slot carries no coefficient provenance, whatever was last loaded.
        let loaded = self.last != "Empty";
        let coefficients = self.coefficients.as_ref().filter(|_| loaded);
        let profile = self.profile.as_ref().filter(|_| loaded);
        let mut slot = serializer.serialize_struct("SlotState", 14)?;
        slot.serialize_field("id", &self.id)?;
        slot.serialize_field("last", &self.last)?;
        slot.serialize_field("active", &active)?;
        slot.serialize_field("author", &self.author)?;
        slot.serialize_field("gains", &self.gains)?;
        slot.serialize_field("mutes", &self.mutes)?;
        slot.serialize_field("canActivate", &self.can_activate)?;
        slot.serialize_field("inputs", &self.inputs)?;
        slot.serialize_field("outputs", &self.outputs)?;
        slot.serialize_field("optimise", &self.optimise)?;
        match coefficients {
            Some(coefficients) => slot.serialize_field("coefficients", coefficients)?,
            None => slot.skip_field("coefficients")?,
        }
        match profile {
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

pub enum PresetChange {
    Reset(usize),
    ResetAll,
    Copied(usize),
}

/// Shared ezBEQ state.
pub struct EzBeqState {
    pub slots: [SlotState; NUM_SLOTS],
    device: Option<(u32, u8, u8)>,
    pub has_clients: bool,
    pub pending_state: Option<String>,
    pub pending_error: Option<String>,
    pub refresh: bool,
}

pub type SharedEzBeqState = Arc<Mutex<EzBeqState>>;

fn empty_slots(inputs: u8, outputs: u8) -> [SlotState; NUM_SLOTS] {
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
        last: "Empty".into(),
        active: i == 0,
        author: None,
        gains: channels(inputs),
        mutes: channels(inputs),
        can_activate: true,
        inputs,
        outputs,
        optimise: true,
        coefficients: None,
        profile: None,
        output_gains: channels(outputs),
        output_mutes: channels(outputs),
    })
}

impl EzBeqState {
    pub fn new(inputs: u8, outputs: u8) -> Self {
        Self {
            slots: empty_slots(inputs, outputs),
            device: None,
            has_clients: false,
            pending_state: None,
            pending_error: None,
            refresh: false,
        }
    }

    pub fn device_connected(&mut self, serial: u32, inputs: u8, outputs: u8) {
        let device = Some((serial, inputs, outputs));
        if self.device != device {
            self.slots = empty_slots(inputs, outputs);
            self.device = device;
        }
        self.refresh = true;
    }

    pub fn presets_changed(&mut self, change: PresetChange) {
        match change {
            PresetChange::Reset(preset) if preset < NUM_SLOTS => {
                reset_slot(&mut self.slots[preset]);
                self.activate(preset);
            }
            PresetChange::Reset(_) => return,
            PresetChange::ResetAll => {
                self.slots.iter_mut().for_each(reset_slot);
                self.activate(0);
            }
            PresetChange::Copied(from) if from < NUM_SLOTS => {
                let source = self.slots[from].clone();
                for slot in &mut self.slots {
                    *slot = SlotState {
                        id: std::mem::take(&mut slot.id),
                        active: slot.active,
                        ..source.clone()
                    };
                }
            }
            PresetChange::Copied(_) => return,
        }
        self.refresh = true;
    }

    fn activate(&mut self, slot_idx: usize) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            slot.active = i == slot_idx;
        }
    }
}

type EntryBiquads = (u8, f32, Vec<[f32; 5]>, bool);

/// Read biquad coefficients for an entry by digest hash (binary search).
///
/// Returns (filter_count, mv_adjust, coefficients[filter_count][5]).
pub fn read_entry_biquads_by_digest(
    digest_hex: &str,
    expected_rate: u32,
) -> Result<EntryBiquads, Box<dyn std::error::Error>> {
    let target = parse_digest_prefix(digest_hex)?;

    let mut file = std::fs::File::open(storage::full_path("catalogue.bin"))?;
    let entry = command_text::read_entry(&mut file, &target, Some(expected_rate))?;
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

fn prepare_filter(device: &DeviceState, digest: &str) -> Result<Filter, String> {
    let (title, author) = entry_metadata(digest)?;
    let (_, mv_adjust, coeffs, optimised) =
        read_entry_biquads_by_digest(digest, device.profile().sample_rate)
            .map_err(|e| e.to_string())?;
    let table = device
        .profile()
        .dsp_table
        .ok_or("device has no DSP table")?;

    if table.inputs.is_empty() || table.inputs.iter().any(|ch| ch.peq.len() < coeffs.len()) {
        return Err("device has insufficient input PEQ bands for this catalogue entry".into());
    }
    if optimised
        && device.profile().dialect.value_format != minidsp_protocol::dialect::ValueFormat::Float32
    {
        return Err("optimised catalogue coefficients require a float32 DSP".into());
    }
    Ok(Filter {
        title,
        author,
        mv_adjust,
        coeffs,
        optimised,
    })
}

/// Write a filter to the input PEQ bands of every input channel. Unused bands
/// are set to bypass (identity filter).
fn write_filter(device: &DeviceState, filter: &Filter) -> Result<(), String> {
    let table = device
        .profile()
        .dsp_table
        .ok_or("device has no DSP table")?;
    info!(
        "loading BEQ: {} ({} filters, mv={:+.1}dB)",
        filter.title,
        filter.coeffs.len(),
        filter.mv_adjust
    );

    for input in table.inputs {
        for (band_idx, band) in input.peq.iter().enumerate() {
            let coeffs = filter.coeffs.get(band_idx);
            device
                .write_biquad(band.addr, coeffs.unwrap_or(&BYPASS_COEFFS))
                .map_err(|e| e.to_string())?;
            device
                .bypass_filter(band.addr, coeffs.is_none())
                .map_err(|e| e.to_string())?;
        }
    }

    Ok(())
}

/// Clear all input PEQ bands (set to bypass).
pub fn clear_filter(device: &DeviceState) -> Result<(), String> {
    let table = device
        .profile()
        .dsp_table
        .ok_or("device has no DSP table")?;

    for input in table.inputs {
        for band in input.peq {
            device
                .write_biquad(band.addr, &BYPASS_COEFFS)
                .map_err(|e| e.to_string())?;
            device
                .bypass_filter(band.addr, true)
                .map_err(|e| e.to_string())?;
        }
        // Match ezBEQ clear: reset input gain and mute.
        if let Some(gain_addr) = input.gain {
            device
                .set_channel_gain_persisted(gain_addr, 0.0)
                .map_err(|e| e.to_string())?;
        }
        if let Some(mute_addr) = input.mute {
            device
                .set_channel_mute(mute_addr, false)
                .map_err(|e| e.to_string())?;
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

fn set_input_gain_mute_state(
    device: &DeviceState,
    gains: &[ChannelValue<f32>],
    mutes: &[ChannelValue<bool>],
) -> Result<(), String> {
    let table = device
        .profile()
        .dsp_table
        .ok_or("device has no DSP table")?;

    for gain in gains {
        if !gain.value.is_finite() || !(-72.0..=12.0).contains(&gain.value) {
            return Err(format!(
                "gain for input {} out of range (-72 to 12 dB)",
                gain.id
            ));
        }
        let ch = gain
            .id
            .parse::<usize>()
            .map_err(|_| format!("invalid gain channel id '{}'", gain.id))?;
        let input = table
            .inputs
            .get(ch.checked_sub(1).ok_or("channel ids start at 1")?)
            .ok_or_else(|| format!("gain channel {} out of range", gain.id))?;
        let addr = input
            .gain
            .ok_or_else(|| format!("input {} has no gain control", gain.id))?;
        device
            .set_channel_gain_persisted(addr, gain.value)
            .map_err(|e| format!("set input {} gain: {e}", gain.id))?;
    }

    for mute in mutes {
        let ch = mute
            .id
            .parse::<usize>()
            .map_err(|_| format!("invalid mute channel id '{}'", mute.id))?;
        let input = table
            .inputs
            .get(ch.checked_sub(1).ok_or("channel ids start at 1")?)
            .ok_or_else(|| format!("mute channel {} out of range", mute.id))?;
        let addr = input
            .mute
            .ok_or_else(|| format!("input {} has no mute control", mute.id))?;
        device
            .set_channel_mute(addr, mute.value)
            .map_err(|e| format!("set input {} mute: {e}", mute.id))?;
    }

    Ok(())
}

fn set_provenance(slot: &mut SlotState, optimised: bool) {
    slot.coefficients = Some(if optimised { "optimised" } else { "standard" }.into());
    slot.profile = optimised.then(|| "float32-96k".into());
}

fn set_output_gain_mute_state(
    device: &DeviceState,
    gains: &[ChannelValue<f32>],
    mutes: &[ChannelValue<bool>],
) -> Result<(), String> {
    let table = device
        .profile()
        .dsp_table
        .ok_or("device has no DSP table")?;
    for gain in gains {
        let ch = gain
            .id
            .parse::<usize>()
            .map_err(|_| "invalid output channel")?;
        let output = table
            .outputs
            .get(ch.checked_sub(1).ok_or("channel ids start at 1")?)
            .ok_or("output channel out of range")?;
        device
            .set_channel_gain_persisted(output.gain, gain.value)
            .map_err(|e| e.to_string())?;
    }
    for mute in mutes {
        let ch = mute
            .id
            .parse::<usize>()
            .map_err(|_| "invalid output channel")?;
        let output = table
            .outputs
            .get(ch.checked_sub(1).ok_or("channel ids start at 1")?)
            .ok_or("output channel out of range")?;
        device
            .set_channel_mute(output.mute, mute.value)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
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
                        let input = table.inputs.get(idx).ok_or("input channel out of range")?;
                        if (gain && input.gain.is_none()) || (!gain && input.mute.is_none()) {
                            return Err("input has no requested control".into());
                        }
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

fn sync_slot_state(
    slot: &mut SlotState,
    title: Option<&str>,
    author: Option<&str>,
    gains: &[ChannelValue<f32>],
    mutes: &[ChannelValue<bool>],
) {
    if let Some(title) = title {
        slot.last = if title.is_empty() {
            "Empty".into()
        } else {
            title.to_string()
        };
    }
    if let Some(author) = author {
        slot.author = if author.is_empty() {
            None
        } else {
            Some(author.to_string())
        };
    }

    for gain in gains {
        if let Some(existing) = slot.gains.iter_mut().find(|ch| ch.id == gain.id) {
            existing.value = gain.value;
        }
    }
    for mute in mutes {
        if let Some(existing) = slot.mutes.iter_mut().find(|ch| ch.id == mute.id) {
            existing.value = mute.value;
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
    DeviceStateBody {
        kind: "minidsp",
        name: "master",
        master_volume: ms.as_ref().map(|m| m.volume_db()).unwrap_or(-10.0),
        mute: ms.as_ref().map(|m| m.is_muted()).unwrap_or(false),
        connected: ms.is_some(),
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
pub fn device_state_json(device: &DeviceState, beq_state: &SharedEzBeqState) -> String {
    let status = device.get_master_status().ok();
    let beq_state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
    let body = serde_json::to_string(&device_state_body(status, &beq_state)).unwrap_or_default();
    state_message(&body)
}

/// Sending stays with the WebSocket worker: detached sends wait for the httpd task.
pub fn publish(device: Option<&DeviceState>, beq_state: &SharedEzBeqState) -> String {
    let status = device.and_then(|device| device.get_master_status().ok());
    let mut beq_state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
    let body = serde_json::to_string(&device_state_body(status, &beq_state)).unwrap_or_default();
    if beq_state.has_clients {
        beq_state.pending_state = Some(state_message(&body));
    }
    body
}

/// Answers for a slot write that didn't finish. Its filters are unknown then,
/// unless the device was busy and nothing was written.
fn send_stopped_slot<C: esp_idf_svc::http::server::Connection>(
    beq: &SharedEzBeqState,
    req: esp_idf_svc::http::server::Request<C>,
    slot_idx: usize,
    stopped: StoppedWrite<String>,
) -> Result<(), C::Error> {
    match stopped {
        Stopped::Busy => send_beq_error(beq, req, 409, crate::http::DEVICE_BUSY),
        Stopped::Failed { device, error, .. } => {
            fail_slots(device.as_deref(), beq, &[slot_idx]);
            send_beq_error(beq, req, 500, &error)
        }
    }
}

fn fail_slots(device: Option<&DeviceState>, beq_state: &SharedEzBeqState, failed: &[usize]) {
    let device = device.filter(|device| device.assert_connection_current().is_ok());
    if let Some(device) = device {
        if let Some(_op) = device.begin_operation_with_wait(OPERATION_WAIT) {
            device.persist_peq_shadow();
        }
    }
    let mut state = beq_state.lock().unwrap_or_else(|e| e.into_inner());
    for &slot_idx in failed {
        let slot = &mut state.slots[slot_idx];
        slot.last = "ERROR".into();
        slot.author = None;
        slot.coefficients = None;
        slot.profile = None;
    }
    drop(state);
    publish(device, beq_state);
}

fn clear_slot(slot: &mut SlotState) {
    slot.last = "Empty".into();
    slot.author = None;
    slot.coefficients = None;
    slot.profile = None;
    for gain in &mut slot.gains {
        gain.value = 0.0;
    }
    for mute in &mut slot.mutes {
        mute.value = false;
    }
}

fn reset_slot(slot: &mut SlotState) {
    clear_slot(slot);
    for gain in &mut slot.output_gains {
        gain.value = 0.0;
    }
    for mute in &mut slot.output_mutes {
        mute.value = false;
    }
}

fn channel_values<T: Clone + serde::de::DeserializeOwned>(
    patch: &serde_json::Value,
    key: &str,
) -> Result<Vec<ChannelValue<T>>, String> {
    patch.get(key).map_or_else(
        || Ok(Vec::new()),
        |value| serde_json::from_value(value.clone()).map_err(|_| format!("invalid slot {key}")),
    )
}

fn apply_slot(
    device: &DeviceState,
    patch: &serde_json::Value,
    steps: &[command_text::SlotStep],
    slot_idx: usize,
    slot: &mut SlotState,
) -> Result<(), String> {
    device
        .set_preset(slot_idx as u8)
        .map_err(|e| format!("set_preset: {e}"))?;
    for step in steps {
        match step {
            command_text::SlotStep::Inputs => {
                let gains = channel_values::<f32>(patch, "gains")?;
                let mutes = channel_values::<bool>(patch, "mutes")?;
                set_input_gain_mute_state(device, &gains, &mutes)?;
                sync_slot_state(slot, None, None, &gains, &mutes);
            }
            command_text::SlotStep::Outputs => {
                let gains = channel_values::<f32>(patch, "outputGains")?;
                let mutes = channel_values::<bool>(patch, "outputMutes")?;
                set_output_gain_mute_state(device, &gains, &mutes)?;
                for gain in gains {
                    if let Some(ch) = slot.output_gains.iter_mut().find(|ch| ch.id == gain.id) {
                        ch.value = gain.value;
                    }
                }
                for mute in mutes {
                    if let Some(ch) = slot.output_mutes.iter_mut().find(|ch| ch.id == mute.id) {
                        ch.value = mute.value;
                    }
                }
            }
            command_text::SlotStep::Entry => {
                let Some(entry) = patch.get("entry") else {
                    continue;
                };
                let digest = entry.as_str().ok_or("slot entry must be a string")?;
                if digest.is_empty() {
                    clear_filter(device)?;
                    clear_slot(slot);
                } else {
                    let filter = prepare_filter(device, digest)?;
                    write_filter(device, &filter)?;
                    set_provenance(slot, filter.optimised);
                    slot.last = filter.title;
                    slot.author = (!filter.author.is_empty()).then_some(filter.author);
                }
            }
            // Every mutation above already selects this preset.
            command_text::SlotStep::Activate => {}
        }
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
    nvs: &esp_idf_svc::nvs::EspDefaultNvsPartition,
    error: &str,
) -> Result<(), C::Error> {
    let started =
        crate::updater::trigger_background_refresh(nvs.clone(), "catalogue entry unavailable");
    let body = serde_json::json!({"error": error, "refreshStarted": started});
    crate::http::send_json(req, 404, &body.to_string())
}

// ---------------------------------------------------------------------------
// HTTP route registration
// ---------------------------------------------------------------------------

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
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        server.fn_handler("/api/2/devices", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 200, "{}"),
            };
            let _op = match dev.begin_operation_with_wait(OPERATION_WAIT) {
                Some(op) => op,
                None => return send_error(req, 409, crate::http::DEVICE_BUSY),
            };
            let json = device_state_json_rest(&dev, &beq);
            send_json(req, 200, &json)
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
        let nvs = nvs.clone();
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
            let json: serde_json::Value = match serde_json::from_slice(&body) {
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
                Err(e) if needs_refresh(&e) => return send_refreshing(req, &nvs, &e),
                Err(e) => return send_beq_error(&beq, req, 400, &e),
            };
            let loaded = write_surviving_stall(&st, dev, "BEQ load", |dev| {
                dev.set_preset(slot_idx as u8)
                    .map_err(|e| format!("set_preset: {e}"))?;
                write_filter(dev, &filter)?;
                dev.persist_peq_shadow();
                let mut beq_guard = beq.lock().unwrap_or_else(|e| e.into_inner());
                let slot = &mut beq_guard.slots[slot_idx];
                set_provenance(slot, filter.optimised);
                slot.last = filter.title.clone();
                slot.author = Some(filter.author.clone());
                beq_guard.activate(slot_idx);
                drop(beq_guard);
                Ok(publish(Some(dev), &beq))
            });
            match loaded {
                Ok((_, body)) => send_json(req, 200, &body),
                Err(stopped) => send_stopped_slot(&beq, req, slot_idx, stopped),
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
            let cleared = write_surviving_stall(&st, dev, "BEQ clear", |dev| {
                dev.set_preset(slot_idx as u8)
                    .map_err(|e| format!("set_preset: {e}"))?;
                clear_filter(dev)?;
                dev.persist_peq_shadow();
                let mut beq_guard = beq.lock().unwrap_or_else(|e| e.into_inner());
                clear_slot(&mut beq_guard.slots[slot_idx]);
                beq_guard.activate(slot_idx);
                drop(beq_guard);
                Ok(publish(Some(dev), &beq))
            });
            match cleared {
                Ok((_, body)) => send_json(req, 200, &body),
                Err(stopped) => send_stopped_slot(&beq, req, slot_idx, stopped),
            }
        })?;
    }

    // PATCH /api/3/devices/master — device control (volume, mute)
    {
        let st = device_state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        let nvs = nvs.clone();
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
            let json: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => return send_beq_error(&beq, req, 400, "invalid JSON"),
            };
            if let Err(e) = validate_patch(&dev, &json) {
                if needs_refresh(&e) {
                    crate::updater::trigger_background_refresh(
                        nvs.clone(),
                        "catalogue entry unavailable",
                    );
                }
                return send_beq_error(&beq, req, 400, &e);
            }

            // Only the slots start over after a reconnect: someone may have
            // turned the volume down or muted since.
            let mut levels_done = false;
            let mut unfinished = Vec::new();
            let patched = write_surviving_stall_if(
                &st,
                dev,
                "ezBEQ change",
                |error: &PatchError| error.in_slot,
                |dev| {
                    if !levels_done {
                        if let Some(db) = json.get("masterVolume").and_then(|v| v.as_f64()) {
                            dev.set_volume_db(db as f32).map_err(|e| {
                                PatchError::new(usb_status(&e), format!("set_volume: {e}"))
                            })?;
                        }
                        if let Some(muted) = json.get("mute").and_then(|v| v.as_bool()) {
                            dev.set_mute(muted).map_err(|e| {
                                PatchError::new(usb_status(&e), format!("set_mute: {e}"))
                            })?;
                        }
                        levels_done = true;
                    }
                    let slots = json.get("slots").and_then(|v| v.as_array());
                    for slot in slots.into_iter().flatten() {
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
                        // The WebSocket handlers on the web server's own task need this
                        // lock, so it isn't held while the MiniDSP is being written.
                        let mut updated =
                            beq.lock().unwrap_or_else(|e| e.into_inner()).slots[slot_idx].clone();
                        unfinished.push(slot_idx);
                        let applied = apply_slot(dev, slot, &steps, slot_idx, &mut updated);
                        let mut beq_guard = beq.lock().unwrap_or_else(|e| e.into_inner());
                        beq_guard.slots[slot_idx] = updated;
                        beq_guard.activate(slot_idx);
                        drop(beq_guard);
                        applied.map_err(|message| PatchError {
                            in_slot: true,
                            status: 500,
                            message,
                        })?;
                        unfinished.retain(|&failed| failed != slot_idx);
                    }
                    dev.persist_peq_shadow();
                    Ok(publish(Some(dev), &beq))
                },
            );
            match patched {
                Ok((_, body)) => send_json(req, 200, &body),
                Err(Stopped::Busy) => send_beq_error(&beq, req, 409, crate::http::DEVICE_BUSY),
                Err(Stopped::Failed {
                    device: dev, error, ..
                }) => {
                    if !unfinished.is_empty() {
                        fail_slots(dev.as_deref(), &beq, &unfinished);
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
            let json: serde_json::Value = match serde_json::from_slice(&body) {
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
            let written = write_surviving_stall(&st, dev, "coefficient upload", |dev| {
                dev.set_preset(slot_idx as u8)
                    .map_err(|e| format!("set_preset: {e}"))?;
                for bands in &targets {
                    for action in command_text::band_actions(&biquads, overwrite, bands.len()) {
                        match action {
                            command_text::BandAction::Write { index, coefficients } => dev
                                .write_biquad(bands[index].addr, &coefficients)
                                .and_then(|_| dev.bypass_filter(bands[index].addr, false)),
                            command_text::BandAction::Bypass { index } => {
                                dev.bypass_filter(bands[index].addr, true)
                            }
                        }
                        .map_err(|e| format!("write biquad: {e}"))?;
                    }
                }
                dev.persist_peq_shadow();
                let mut guard = beq.lock().unwrap_or_else(|e| e.into_inner());
                guard.activate(slot_idx);
                if has_inputs {
                    let slot = &mut guard.slots[slot_idx];
                    slot.last = "CUSTOM".into();
                    slot.author = None;
                    slot.coefficients = Some("standard".into());
                    slot.profile = None;
                }
                drop(guard);
                Ok(publish(Some(dev), &beq))
            });
            match written {
                Ok((_, body)) => send_json(req, 200, &body),
                Err(stopped) => send_stopped_slot(&beq, req, slot_idx, stopped),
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
            let _op = match dev.begin_operation_with_wait(OPERATION_WAIT) {
                Some(op) => op,
                None => return send_beq_error(&beq, req, 409, crate::http::DEVICE_BUSY),
            };
            if let Err(e) = dev.set_preset(slot_idx as u8) {
                return send_beq_error(&beq, req, usb_status(&e), &format!("set_preset: {e}"));
            }
            let mut beq_guard = beq.lock().unwrap_or_else(|e| e.into_inner());
            beq_guard.activate(slot_idx);
            drop(beq_guard);
            let body = publish(Some(&dev), &beq);
            send_json(req, 200, &body)
        })?;
    }

    // GET /api/1/search — catalogue search (handled client-side by shim, return empty)
    server.fn_handler("/api/1/search", Method::Get, |req| {
        send_json(req, 200, "[]")
    })?;

    info!("ezBEQ API routes registered");
    Ok(())
}

/// Build REST response for GET /api/2/devices (different envelope than WS).
fn device_state_json_rest(device: &DeviceState, beq_state: &SharedEzBeqState) -> String {
    #[derive(serde::Serialize)]
    struct Devices<'a> {
        master: DeviceStateBody<'a>,
    }
    let status = device.get_master_status().ok();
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
