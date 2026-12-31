//! Lightweight MiniDSP device client for ESP32.
//!
//! Wraps the USB HID bus and protocol crate into a device-level API.
//! All methods are blocking and thread-safe (via Arc<UsbHidBus>).

use crate::known_presets::{self, KnownPreset};
use crate::operation::{Operation, OperationLock};
use crate::restores::{self, Restore};
use crate::usb_hid::{UsbHidBus, UsbHidError};
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use log::{debug, info, warn};
use minidsp_protocol::biquad;
use minidsp_protocol::commands::{self, HardwareId, PresetChange, Response};
use minidsp_protocol::device::dsp::{BmMixer, FirFilter, Route, RoutingMatrix};
use minidsp_protocol::device::probe;
use minidsp_protocol::device::DeviceProfile;
use minidsp_protocol::dialect::{Dialect, ValueFormat};
use minidsp_protocol::eeprom;
use minidsp_protocol::harmful;
use minidsp_protocol::programs::BridgeProgram;
use minidsp_protocol::reading::{self, Answers, Kind, Memory, Reading, Setting};
use minidsp_protocol::shadow::{
    build_peq_shadow, raw_changes, restore_saved, PeqShadow, RawChange,
};
use minidsp_protocol::snapshot::{
    default_presets, is_reset_token, CachedPeqShadow, PresetShadowState,
};
use minidsp_protocol::source::Source;
use minidsp_protocol::status::*;
use minidsp_protocol::whole_presets::STANDS_STILL;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

mod reset;
mod stored;

pub(crate) use reset::unfinished;

#[derive(Debug, Clone)]
struct SavedPeqState {
    preset: u8,
    bands: Vec<(u16, bool)>,
}

static MEASUREMENTS: Mutex<BTreeMap<u32, SavedPeqState>> = Mutex::new(BTreeMap::new());

/// Units whose stored measurement was read since the start. After that,
/// `MEASUREMENTS` is newer than the stored copy.
static MEASUREMENTS_LOADED: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

static SAVING_PRESETS: Mutex<()> = Mutex::new(());

pub(crate) fn wait_for_running_saves() {
    drop(lock(&SAVING_PRESETS));
    restores::wait_for_running_save();
}

#[derive(Default)]
struct PresetRecords {
    renewed: HashSet<u8>,
    /// Presets that were stored as incomplete, usually because a write got lost
    /// with the last connection.
    in_doubt: HashSet<u8>,
    /// Presets that have changed since they were stored on the board. On a MiniDSP
    /// whose presets can be read: since that was done.
    unsaved: BTreeSet<u8>,
    save_at: Option<Instant>,
}

/// Device state — holds the USB bus, device profile, and identification info.
pub struct DeviceState {
    bus: Arc<UsbHidBus>,
    connection_epoch: u32,
    snapshot_session: String,
    snapshot_generation: Mutex<u64>,
    profile: DeviceProfile,
    hw_id: HardwareId,
    dsp_version: u8,
    serial: u32,
    operation_lock: OperationLock,
    nvs: OnceLock<EspDefaultNvsPartition>,
    peq_shadow: Mutex<HashMap<u16, PeqShadow>>,
    // Seeded/NVS identities carry no evidence of a successful per-field write.
    known_peq_coeff: Mutex<HashSet<u16>>,
    known_peq_bypass: Mutex<HashSet<u16>>,
    selector_shadow: Mutex<HashMap<u16, u16>>,
    scalar_shadow: Mutex<HashMap<u16, u32>>,
    known_scalar: Mutex<HashSet<u16>>,
    known_selector: Mutex<HashSet<u16>>,
    fir_shadow: Mutex<HashMap<u16, Vec<f32>>>,
    /// The saved values of settings that were only changed for now.
    temporary: Mutex<HashMap<u16, Option<u32>>>,
    preset_switch: Mutex<()>,
    status_order: Mutex<()>,
    status_read_at: Mutex<Instant>,
    last_status: Mutex<Option<eeprom::MasterStatusRaw>>,
    raw_command_at: Mutex<Instant>,
    seen_preset_reloads: AtomicU32,
    status_reloads: AtomicU32,
    records: Mutex<PresetRecords>,
    preset_shadows: Mutex<HashMap<u8, PresetShadowState>>,
    stored_presets: Mutex<stored::StoredPresets>,
    active_preset: Mutex<Option<u8>>,
    /// Until then the MiniDSP may play on what it had loaded before.
    loading_until: Mutex<Option<Instant>>,
    trusted_snapshot_presets: Mutex<HashSet<u8>>,
    unanswered_parameter: AtomicBool,
}

/// Timeout for slow commands that write to flash (preset copy, set_config).
const SLOW_COMMAND_TIMEOUT: Duration = Duration::from_secs(35);
const SAVE_DELAY: Duration = Duration::from_secs(2);
const SAVE_RETRY_DELAY: Duration = Duration::from_secs(60);
const MASTER_STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const PARAMETER_READ_TIMEOUT: Duration = Duration::from_secs(5);
const RAW_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const SILENT_METER_DB: f32 = -140.0;
const IDLE_STATUS_INTERVAL: Duration = Duration::from_secs(1);
const RAW_COMMAND_QUIET: Duration = Duration::from_secs(2);
const IDENTITY_ATTEMPTS: u32 = 5;
const IDENTITY_RETRY_DELAY: Duration = Duration::from_millis(200);

/// The MiniDSP sometimes answers a read with an error for a moment.
fn read_patiently<T>(mut read: impl FnMut() -> Result<T, UsbHidError>) -> Result<T, UsbHidError> {
    const RETRIES: usize = 5;
    const RETRY_DELAY: Duration = Duration::from_millis(100);
    for _ in 0..RETRIES {
        match read() {
            Err(UsbHidError::Protocol(_)) => std::thread::sleep(RETRY_DELAY),
            done => return done,
        }
    }
    read()
}

fn read_identity<T>(
    bus: &UsbHidBus,
    request: &[u8],
    timeout: Duration,
    epoch: u32,
    what: &str,
    parse: impl Fn(Response) -> Option<T>,
) -> Result<T, UsbHidError> {
    for attempt in 0..IDENTITY_ATTEMPTS {
        if attempt > 0 {
            crate::auth::responsive_sleep(IDENTITY_RETRY_DELAY);
        }
        let resp = bus.command_with_timeout_at_epoch(request, timeout, epoch)?;
        let parsed = commands::parse_response_for_request(request, &resp, &Dialect::NEW);
        if let Some(value) = parse(parsed) {
            return Ok(value);
        }
        debug!("{what}: unusable reply {resp:02x?}");
    }
    warn!("USB: the device did not report its {what}; not attaching to it");
    Err(UsbHidError::Protocol(format!(
        "the device did not report its {what}"
    )))
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn accept(refusal: Option<&str>) -> Result<(), UsbHidError> {
    refusal.map_or(Ok(()), |reason| Err(UsbHidError::Protocol(reason.into())))
}

pub(crate) fn require_finite(values: &[f32], what: &str) -> Result<(), UsbHidError> {
    match values.iter().find(|value| !value.is_finite()) {
        None => Ok(()),
        Some(value) => Err(UsbHidError::Protocol(format!(
            "{what} must be a finite number, not {value}"
        ))),
    }
}

fn random_token_bytes() -> Result<[u8; 4], UsbHidError> {
    let mut token = [0u8; 4];
    unsafe {
        esp_idf_sys::esp_fill_random(token.as_mut_ptr().cast(), token.len());
    }
    if token == [0u8; 4] {
        return Err(UsbHidError::Protocol(
            "failed to generate nonzero modification token".into(),
        ));
    }
    Ok(token)
}

impl DeviceState {
    pub(crate) fn assert_connection_current(&self) -> Result<(), UsbHidError> {
        if self.bus.connection_epoch() != self.connection_epoch || !self.bus.is_connected() {
            return Err(UsbHidError::Disconnected);
        }
        Ok(())
    }

    /// Differs for each time a MiniDSP was connected.
    pub(crate) fn connection_epoch(&self) -> u32 {
        self.connection_epoch
    }

    pub(crate) fn snapshot_token(&self) -> Result<String, UsbHidError> {
        self.assert_connection_current()?;
        let generation = *lock(&self.snapshot_generation);
        Ok(format!(
            "{}:{:08x}:{generation:016x}",
            self.snapshot_session, self.connection_epoch
        ))
    }

    pub(crate) fn invalidate_snapshot_context(&self) {
        let mut generation = lock(&self.snapshot_generation);
        *generation = generation
            .checked_add(1)
            .expect("snapshot generation exhausted");
    }

    /// Caller holds the device operation guard through the complete mute batch.
    /// Refresh physical preset before comparing; the bus guard also binds each
    /// subsequent command to the probed connection (no reconnect replay).
    pub(crate) fn assert_snapshot_token(&self, expected: &str) -> Result<(), UsbHidError> {
        self.get_master_status()?;
        if self.snapshot_token()? != expected {
            return Err(UsbHidError::Protocol(
                "snapshot context changed; mute restoration rejected".into(),
            ));
        }
        Ok(())
    }

    fn command(&self, payload: &[u8]) -> Result<Vec<u8>, UsbHidError> {
        self.assert_connection_current()?;
        let result = self.bus.command_at_epoch(payload, self.connection_epoch);
        self.finished(payload, result)
    }

    /// The bus is reset after an unanswered command, which still is a timeout
    /// and no lost device.
    fn finished(
        &self,
        payload: &[u8],
        result: Result<Vec<u8>, UsbHidError>,
    ) -> Result<Vec<u8>, UsbHidError> {
        self.sync_device_reloads();
        if !matches!(result, Err(UsbHidError::Timeout)) {
            self.assert_connection_current()?;
        }
        if let Ok(answer @ [commands::RESP_ERROR | commands::RESP_FAILED, ..]) = result.as_deref() {
            let answer = commands::parse_response_for_request(payload, answer, self.dialect());
            debug!("{payload:02x?}: {answer}");
            if commands::says_processor_stopped(payload, &answer) {
                unfinished().note_doubt();
            }
        }
        result
    }

    fn command_with_timeout(
        &self,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, UsbHidError> {
        self.assert_connection_current()?;
        let epoch = self.connection_epoch;
        let result = (self.bus).command_with_timeout_at_epoch(payload, timeout, epoch);
        self.finished(payload, result)
    }

    fn command_keeping_session(
        &self,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, UsbHidError> {
        self.assert_connection_current()?;
        let epoch = self.connection_epoch;
        let result = (self.bus).command_keeping_session_at_epoch(payload, timeout, epoch);
        self.finished(payload, result)
    }

    fn sync_device_reloads(&self) {
        let reloads = self.bus.preset_reloads();
        if self.seen_preset_reloads.swap(reloads, Ordering::SeqCst) != reloads {
            self.invalidate_snapshot_context();
            self.forget_temporary();
            self.invalidate_config_readback_knowledge();
        }
    }

    pub(crate) fn hold_preset(&self) -> MutexGuard<'_, ()> {
        lock(&self.preset_switch)
    }

    /// Record a scalar or switch the device acknowledged. One that isn't
    /// `saved` only counts until the device loads its preset again.
    fn note_word(&self, addr: u16, raw: u32, saved: bool) {
        let previous = if self.is_scalar(addr) {
            lock(&self.known_scalar).insert(addr);
            lock(&self.scalar_shadow).insert(addr, raw)
        } else {
            lock(&self.known_selector).insert(addr);
            let previous = lock(&self.selector_shadow).insert(addr, raw as u16);
            previous.map(u32::from)
        };
        let mut temporary = lock(&self.temporary);
        if saved {
            temporary.remove(&addr);
        } else {
            temporary.entry(addr).or_insert(previous);
        }
    }

    fn note_coefficients(&self, addr: u16, coeffs: [f32; 5]) {
        if let Some(filter) = lock(&self.peq_shadow).get_mut(&addr) {
            filter.coeffs = coeffs;
            lock(&self.known_peq_coeff).insert(addr);
        }
    }

    fn note_filter_bypass(&self, addr: u16, bypass: bool) {
        if let Some(filter) = lock(&self.peq_shadow).get_mut(&addr) {
            filter.bypass = bypass;
            lock(&self.known_peq_bypass).insert(addr);
        }
    }

    /// A reload, restart or preset switch brings the saved values back.
    fn forget_temporary(&self) {
        let temporary = std::mem::take(&mut *lock(&self.temporary));
        restore_saved(
            &temporary,
            self.profile.dsp_table,
            &mut lock(&self.scalar_shadow),
            &mut lock(&self.selector_shadow),
        );
        for known in [&self.known_scalar, &self.known_selector] {
            lock(known).retain(|addr| !temporary.contains_key(addr));
        }
    }

    pub(crate) fn expect_write_ok_with_timeout(
        &self,
        payload: &[u8],
        timeout: Duration,
        context: &str,
    ) -> Result<(), UsbHidError> {
        self.prepare_preset_change(payload, None)?;
        let field_write = self.invalidate_before_state_transition(payload);
        let result = self
            .command_with_timeout(payload, timeout)
            .and_then(|resp| self.expect_ack(payload, &resp, context));
        self.after_write_attempt(field_write, result)
    }

    pub(crate) fn expect_write_ok(&self, payload: &[u8], context: &str) -> Result<(), UsbHidError> {
        self.prepare_preset_change(payload, None)?;
        let field_write = self.invalidate_before_state_transition(payload);
        let result = self
            .command(payload)
            .and_then(|resp| self.expect_ack(payload, &resp, context));
        self.after_write_attempt(field_write, result)
    }

    fn expect_ack(&self, payload: &[u8], resp: &[u8], context: &str) -> Result<(), UsbHidError> {
        self.check_ack(payload, resp, context)?;
        self.adopt_written_tokens(payload);
        unfinished().note_taken(payload);
        Ok(())
    }

    fn check_ack(&self, payload: &[u8], resp: &[u8], context: &str) -> Result<(), UsbHidError> {
        match commands::parse_response_for_request(payload, resp, self.dialect()) {
            Response::Ack | Response::PresetComplete | Response::ResetComplete => Ok(()),
            other => Err(UsbHidError::Protocol(format!("{context}: {other}"))),
        }
    }

    /// A field write that fails or goes unacknowledged leaves the active
    /// preset's contents uncertain, so its snapshot trust goes with it.
    fn after_write_attempt<T>(
        &self,
        field_write: bool,
        result: Result<T, UsbHidError>,
    ) -> Result<T, UsbHidError> {
        if field_write && result.is_err() {
            self.revoke_active_snapshot_trust();
        }
        result
    }

    /// A request that lost its connection has written everything again. That
    /// settles the write that was in doubt, so presets known before are known
    /// again, unless something happened to them on this connection.
    pub(crate) fn settle_lost_write(&self, known_before: &HashSet<u8>) {
        let in_doubt = std::mem::take(&mut self.records().in_doubt);
        for &slot in in_doubt.intersection(known_before) {
            self.mark_snapshot_trusted(slot);
            self.note_unsaved(slot);
        }
    }

    pub(crate) fn trusted_presets(&self) -> HashSet<u8> {
        lock(&self.trusted_snapshot_presets).clone()
    }

    fn revoke_active_snapshot_trust(&self) {
        self.invalidate_snapshot_trust(*lock(&self.active_preset));
    }

    fn records(&self) -> MutexGuard<'_, PresetRecords> {
        lock(&self.records)
    }

    fn note_unsaved(&self, slot: u8) {
        let mut records = self.records();
        records.unsaved.insert(slot);
        records.save_at = Some(Instant::now() + SAVE_DELAY);
    }

    /// For before the MiniDSP gets `payload`, from a `program` on a bridge or from
    /// this board itself. The tokens of a copy are the business of `begin_copy` and
    /// `end_copy`, and those of a preset that is written as a whole the business of
    /// `begin_block_for` and `note_taken`.
    fn prepare_preset_change(
        &self,
        payload: &[u8],
        program: Option<&mut BridgeProgram>,
    ) -> Result<(), UsbHidError> {
        if commands::touches_tokens(payload) {
            self.records().renewed.clear();
        }
        let program_id = program.as_ref().map(|program| program.id());
        let keeps_tokens = program.is_some_and(|program| program.keeps_tokens(payload));
        let Some(change) = commands::preset_change(payload, self.dialect()) else {
            if payload.first() == Some(&commands::CMD_WRITE_DSP) {
                self.refuse_while_stopped()?;
            }
            return Ok(());
        };
        let renews = self.profile.has_tokens() && !keeps_tokens;
        let active = match self.last_known_preset() {
            Some(preset)
                if self.status_reloads.load(Ordering::SeqCst) == self.bus.preset_reloads() =>
            {
                preset
            }
            _ => self.get_master_status()?.preset,
        };
        if renews {
            self.read_unknown_tokens();
        }
        let is_writing = program_id.is_some_and(|id| unfinished().is_writing(id, active));
        if change == PresetChange::Values && !is_writing {
            self.refuse_unless_whole(active)?;
        }
        let renews = renews && matches!(change, PresetChange::Values | PresetChange::All);
        for slot in (0..self.profile.presets).filter(|&slot| change.affects(slot, active)) {
            self.note_unsaved(slot);
            if renews && self.needs_new_token(slot, change) {
                self.write_new_token(slot)?;
            }
            if change != PresetChange::Values {
                self.forget_preset(slot);
            }
            if matches!(change, PresetChange::Active | PresetChange::Copies) {
                self.note_replaced(slot, None);
            }
        }
        Ok(())
    }

    /// A device that shows its presets is asked and not remembered.
    fn needs_new_token(&self, slot: u8, change: PresetChange) -> bool {
        if self.records().renewed.contains(&slot) {
            return false;
        }
        let is_remembered = !self.has_read_stored_presets() && self.is_trusted(slot);
        change != PresetChange::Values || is_remembered || self.was_reset(slot)
    }

    /// A device that refuses new tokens can still be changed.
    pub(crate) fn write_new_token(&self, slot: u8) -> Result<(), UsbHidError> {
        if !self.profile.has_tokens() {
            return Ok(());
        }
        match self.write_tokens_from(slot, &[random_token_bytes()?]) {
            Err(UsbHidError::Protocol(err)) => {
                warn!("preset {slot} keeps its old modification token: {err}");
                self.invalidate_snapshot_trust(Some(slot));
            }
            written => written?,
        }
        self.records().renewed.insert(slot);
        Ok(())
    }

    /// Write the tokens of presets that follow one another.
    fn write_tokens_from(&self, first: u8, tokens: &[[u8; 4]]) -> Result<(), UsbHidError> {
        let (hi, lo) = eeprom::token_addr_for_slot(first);
        let request = commands::write_flash(hi, lo, &tokens.concat());
        unfinished().note_sent(None, &request, true, Instant::now());
        let response = self.command(&request)?;
        self.expect_ack(&request, &response, "write modification token")
    }

    /// A token can say that a preset holds the defaults.
    fn adopt_written_tokens(&self, payload: &[u8]) {
        let tokens = commands::written_tokens(payload).into_iter().collect();
        for (slot, contents) in default_presets(&self.profile, &tokens) {
            if !self.is_trusted(slot) {
                self.store_preset_shadow_snapshot(slot, contents);
                self.mark_snapshot_trusted(slot);
            }
        }
    }

    fn forget_preset(&self, slot: u8) {
        self.invalidate_snapshot_trust(Some(slot));
        lock(&self.preset_shadows).remove(&slot);
        if self.last_known_preset() == Some(slot) {
            self.apply_active_shadow_snapshot(None);
        }
    }

    /// The MiniDSP has copied its first preset to all others.
    fn note_preset_copy(&self) {
        const COPIED: u8 = commands::COPIED_PRESET;
        self.end_measurement_if(|preset| preset != COPIED);
        let contents = self.preset_contents(COPIED);
        let trusted = self.is_trusted(COPIED);
        for slot in COPIED + 1..self.profile.presets {
            self.note_replaced(slot, Some(COPIED));
            let Some(contents) = &contents else {
                self.forget_preset(slot);
                continue;
            };
            self.store_preset_shadow_snapshot(slot, contents.clone());
            if trusted {
                self.mark_snapshot_trusted(slot);
            }
        }
    }

    fn send_reboot_command(&self, payload: &[u8], context: &str) -> Result<(), UsbHidError> {
        const SEND_TIMEOUT: Duration = Duration::from_secs(5);

        let has_new_firmware = unfinished().is_updating(Instant::now());
        let timeout = commands::longest_answer(payload).filter(|_| has_new_firmware);
        self.invalidate_before_state_transition(payload);
        self.bus.expect_device_start();
        match self.command_with_timeout(payload, timeout.unwrap_or(SEND_TIMEOUT)) {
            Ok(resp) => self.expect_ack(payload, &resp, context)?,
            Err(UsbHidError::Disconnected | UsbHidError::Transfer(_)) => {
                debug!(
                    "{context}: device dropped transport during reboot, waiting for physical USB disconnect"
                );
            }
            Err(err) => return Err(err),
        }
        unfinished().note_restarted();
        Ok(())
    }

    pub fn probe_with_timeout(
        bus: Arc<UsbHidBus>,
        timeout: Duration,
    ) -> Result<Arc<Self>, UsbHidError> {
        let connection_epoch = bus.connection_epoch();
        // Bind the entire probe to its starting connection, not the last reply.
        // Bare ReadHardwareId is the proven-good probe used by the last known
        // stable ESP32 build. Sending extra probe bytes here can leave the HID
        // endpoint in recovery before we ever identify the device.
        let hw_id = read_identity(
            &bus,
            &commands::read_hardware_id(),
            timeout,
            connection_epoch,
            "hardware ID",
            |response| match response {
                Response::HardwareId(id) => Some(id),
                _ => None,
            },
        )?;
        debug!(
            "hw_id: fw={}.{}, hw={}",
            hw_id.fw_major, hw_id.fw_minor, hw_id.hw_id
        );

        // Read DSP version from EEPROM 0xFFA1
        let (addr_hi, addr_lo) = eeprom::DSP_VERSION_ADDR;
        let dsp_version = read_identity(
            &bus,
            &commands::read_flash(addr_hi, addr_lo, 1),
            timeout,
            connection_epoch,
            "DSP version",
            |response| match response {
                Response::FlashData(data) => eeprom::parse_dsp_version(&data),
                _ => None,
            },
        )?;
        debug!("dsp_version: {dsp_version}");

        // Read serial from EEPROM 0xFFFE
        let (addr_hi, addr_lo) = eeprom::SERIAL_ADDR;
        let serial = read_identity(
            &bus,
            &commands::read_flash(addr_hi, addr_lo, 2),
            timeout,
            connection_epoch,
            "serial number",
            |response| match response {
                Response::FlashData(data) => eeprom::parse_serial(&data),
                _ => None,
            },
        )?;
        debug!("serial: {serial}");
        reset::begin_work_on(serial);

        // Identify device
        let profile = probe::identify(hw_id.hw_id, dsp_version);
        let peq_shadow = build_peq_shadow(&profile);

        let mut snapshot_session = String::new();
        for _ in 0..4 {
            for byte in random_token_bytes()? {
                snapshot_session.push_str(&format!("{byte:02x}"));
            }
        }
        let seen_preset_reloads = AtomicU32::new(bus.preset_reloads());
        let status_reloads = AtomicU32::new(bus.preset_reloads());
        let state = Arc::new(DeviceState {
            bus,
            connection_epoch,
            snapshot_session,
            snapshot_generation: Mutex::new(0),
            profile,
            hw_id,
            dsp_version,
            serial,
            operation_lock: OperationLock::default(),
            nvs: OnceLock::new(),
            peq_shadow: Mutex::new(peq_shadow),
            known_peq_coeff: Mutex::new(HashSet::new()),
            known_peq_bypass: Mutex::new(HashSet::new()),
            selector_shadow: Mutex::new(HashMap::new()),
            scalar_shadow: Mutex::new(HashMap::new()),
            known_scalar: Mutex::new(HashSet::new()),
            known_selector: Mutex::new(HashSet::new()),
            fir_shadow: Mutex::new(HashMap::new()),
            temporary: Mutex::new(HashMap::new()),
            preset_switch: Mutex::new(()),
            status_order: Mutex::new(()),
            status_read_at: Mutex::new(Instant::now()),
            last_status: Mutex::new(None),
            raw_command_at: Mutex::new(Instant::now()),
            seen_preset_reloads,
            status_reloads,
            records: Mutex::default(),
            preset_shadows: Mutex::new(HashMap::new()),
            stored_presets: Mutex::default(),
            active_preset: Mutex::new(None),
            loading_until: Mutex::new(None),
            trusted_snapshot_presets: Mutex::new(HashSet::new()),
            unanswered_parameter: AtomicBool::new(false),
        });

        // Seed the active preset cache early so preset-scoped shadow state
        // does not get wiped the first time status is polled after boot.
        let _ = state.get_master_status();

        state.assert_connection_current()?;
        state.apply_pending_restore();
        Ok(state)
    }

    pub(crate) fn apply_pending_restore(&self) {
        let Some(pending) = restores::take(self.serial) else {
            return;
        };
        info!("restoring master settings after a reconnect: {pending:?}");
        let status = match self.get_master_status() {
            Ok(status) => status,
            Err(err) => {
                warn!("cannot restore master settings yet: {err}");
                restores::on_reattach(self.serial, pending);
                return;
            }
        };
        let usb = self.profile.sources.index_for_source(Source::Usb);
        let mut pending = pending.unless_changed_since(&status, usb);
        if pending.mute.is_some_and(|mute| self.set_mute(mute).is_ok()) {
            pending.mute = None;
        }
        if pending
            .volume
            .is_some_and(|volume| self.set_volume_db(volume.previous_db).is_ok())
        {
            pending.volume = None;
        }
        let too_loud = pending
            .volume
            .is_some_and(|volume| volume.previous_db < volume.session_db);
        if !too_loud
            && pending
                .source
                .is_some_and(|source| self.set_source(source).is_ok())
        {
            pending.source = None;
        }
        if pending != Restore::default() {
            warn!("restore after reconnect incomplete: {pending:?}");
            restores::on_reattach(self.serial, pending);
        }
    }

    pub fn try_begin_operation(&self) -> Option<Operation<'_>> {
        self.operation_lock.try_begin()
    }

    pub fn begin_operation_with_wait(&self, limit: Duration) -> Option<Operation<'_>> {
        self.operation_lock.begin_within(limit)
    }

    pub fn begin_operation_after_programs(&self, limit: Duration) -> Option<Operation<'_>> {
        self.operation_lock.begin_after_programs(limit)
    }

    pub fn begin_operation_for(
        &self,
        program: &BridgeProgram,
        limit: Duration,
    ) -> Option<Operation<'_>> {
        self.operation_lock.begin_for(program.id(), limit)
    }

    /// The connection to `program` has ended.
    pub fn note_gone(&self, program: &BridgeProgram) {
        self.operation_lock.note_gone(program.id());
        unfinished().note_gone(program.id());
    }

    // -- Accessors --

    pub fn hw_id(&self) -> &HardwareId {
        &self.hw_id
    }
    pub fn dsp_version(&self) -> u8 {
        self.dsp_version
    }
    pub fn serial(&self) -> u32 {
        self.serial
    }
    pub fn profile(&self) -> &DeviceProfile {
        &self.profile
    }
    pub fn product_name(&self) -> &str {
        probe::product_name(self.hw_id.hw_id, self.dsp_version)
    }

    pub fn current_source(&self) -> Result<Option<Source>, UsbHidError> {
        let status = self.get_master_status()?;
        Ok(self.profile.sources.source_for_index(status.source))
    }
    pub(crate) fn dialect(&self) -> &Dialect {
        &self.profile.dialect
    }

    fn capture_active_shadow(&self) -> PresetShadowState {
        let peq = lock(&self.peq_shadow)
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
        let mut selector = lock(&self.selector_shadow).clone();
        let mut scalar = lock(&self.scalar_shadow).clone();
        restore_saved(
            &lock(&self.temporary),
            self.profile.dsp_table,
            &mut scalar,
            &mut selector,
        );
        let fir_blocks = lock(&self.fir_shadow).clone();
        PresetShadowState {
            peq,
            selector,
            scalar,
            fir_blocks,
        }
    }

    fn invalidate_config_readback_knowledge(&self) {
        lock(&self.known_scalar).clear();
        lock(&self.known_selector).clear();
        lock(&self.known_peq_coeff).clear();
        lock(&self.known_peq_bypass).clear();
    }

    /// Returns whether `payload` writes a DSP field of the active preset.
    fn invalidate_before_state_transition(&self, payload: &[u8]) -> bool {
        if commands::invalidates_snapshot_context(payload) {
            self.invalidate_snapshot_context();
        }
        // A lost ACK cannot prove the prior value survived. Remove only the
        // field being attempted; successful ACK handling below reestablishes it.
        let changes = raw_changes(&self.profile, payload);
        for change in &changes {
            match change {
                RawChange::Filter { addr, .. } | RawChange::Coefficient { addr, .. } => {
                    lock(&self.known_peq_coeff).remove(addr);
                }
                RawChange::FilterBypass { addr, .. } => {
                    lock(&self.known_peq_bypass).remove(addr);
                }
                RawChange::Word { addr, .. } => {
                    lock(&self.known_scalar).remove(addr);
                    lock(&self.known_selector).remove(addr);
                }
                RawChange::Unknown => {}
            }
        }
        // Cleared BEFORE sending: timeout/error can still follow a device-side
        // transition, including a reload of the currently selected slot.
        let command = payload.first().copied();
        let replaces = command.is_some_and(commands::invalidates_config_readback);
        if replaces && command != Some(commands::CMD_COPY_PRESET)
            || command == Some(commands::CMD_RELOAD_DSP_PARAM)
        {
            self.forget_temporary();
        }
        if replaces {
            self.invalidate_config_readback_knowledge();
        }
        !changes.is_empty() || command == Some(commands::CMD_FIR_LOAD_DATA)
    }

    fn apply_active_shadow_snapshot(&self, snapshot: Option<PresetShadowState>) {
        self.invalidate_config_readback_knowledge();
        lock(&self.temporary).clear();
        {
            let mut peq_shadow = lock(&self.peq_shadow);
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
            let mut selector_shadow = lock(&self.selector_shadow);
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
            let mut scalar_shadow = lock(&self.scalar_shadow);
            scalar_shadow.clear();
            if let Some(snapshot) = &snapshot {
                scalar_shadow.extend(snapshot.scalar.iter().map(|(&addr, &value)| (addr, value)));
            }
        }
        {
            let mut fir_shadow = lock(&self.fir_shadow);
            fir_shadow.clear();
            if let Some(snapshot) = &snapshot {
                fir_shadow.extend(
                    snapshot
                        .fir_blocks
                        .iter()
                        .map(|(&data_start, coeffs)| (data_start, coeffs.clone())),
                );
            }
        }
    }

    fn update_active_preset(&self, preset: u8) {
        unfinished().note_active(preset);
        let previous = self.last_known_preset();
        if previous == Some(preset) {
            return;
        }
        if let Some((previous, contents)) =
            previous.and_then(|slot| Some((slot, self.preset_contents(slot)?)))
        {
            lock(&self.preset_shadows).insert(previous, contents);
        }
        *lock(&self.active_preset) = Some(preset);
        if previous.is_some() {
            *lock(&self.loading_until) = Some(Instant::now() + commands::LONGEST_PRESET_LOAD);
        }
        self.invalidate_snapshot_context();

        let snapshot = lock(&self.preset_shadows).get(&preset).cloned();
        self.apply_active_shadow_snapshot(snapshot);
    }

    pub(crate) fn store_preset_shadow_snapshot(&self, preset: u8, snapshot: PresetShadowState) {
        self.note_unsaved(preset);
        self.remember_preset(preset, snapshot);
    }

    fn remember_preset(&self, preset: u8, snapshot: PresetShadowState) {
        lock(&self.preset_shadows).insert(preset, snapshot.clone());
        if *lock(&self.active_preset) == Some(preset) {
            self.apply_active_shadow_snapshot(Some(snapshot));
        }
    }

    pub(crate) fn invalidate_snapshot_trust(&self, slot: Option<u8>) {
        let affected = |preset: u8| slot.is_none_or(|slot| slot == preset);
        self.records().in_doubt.retain(|&preset| !affected(preset));
        let revoked: Vec<u8> = lock(&self.trusted_snapshot_presets)
            .extract_if(|&preset| affected(preset))
            .collect();
        for preset in revoked {
            self.note_unsaved(preset);
        }
    }

    pub(crate) fn mark_snapshot_trusted(&self, preset: u8) {
        lock(&self.trusted_snapshot_presets).insert(preset);
    }

    pub(crate) fn is_trusted(&self, preset: u8) -> bool {
        lock(&self.trusted_snapshot_presets).contains(&preset)
    }

    /// Whether nothing was changed in the preset since its last reset.
    pub(crate) fn was_reset(&self, preset: u8) -> bool {
        let token = unfinished().tokens().get(&preset).copied();
        self.profile.has_tokens() && token.is_some_and(is_reset_token)
    }

    pub(crate) fn preset_contents(&self, preset: u8) -> Option<PresetShadowState> {
        let stored = lock(&self.preset_shadows).get(&preset).cloned();
        if self.last_known_preset() != Some(preset) {
            return stored;
        }
        let captured = self.capture_active_shadow();
        Some(match stored {
            Some(stored) if self.is_trusted(preset) => merge_trusted_snapshot(stored, captured),
            _ => captured,
        })
    }

    fn is_scalar(&self, addr: u16) -> bool {
        let table = self.profile.dsp_table;
        table.is_some_and(|table| table.is_scalar(addr))
    }

    // -- Master status --

    pub(crate) fn last_status(&self) -> Option<eeprom::MasterStatusRaw> {
        *lock(&self.last_status)
    }

    pub fn get_master_status(&self) -> Result<eeprom::MasterStatusRaw, UsbHidError> {
        self.read_master_status().inspect_err(|_| {
            *lock(&self.last_status) = None;
        })
    }

    fn read_master_status(&self) -> Result<eeprom::MasterStatusRaw, UsbHidError> {
        read_patiently(|| self.read_master_status_once(false))
    }

    fn read_master_status_once(
        &self,
        keep_session: bool,
    ) -> Result<eeprom::MasterStatusRaw, UsbHidError> {
        let _order = lock(&self.status_order);
        let reloads = self.bus.preset_reloads();
        let (hi, lo) = eeprom::MASTER_STATUS_ADDR;
        let req = commands::read_flash(hi, lo, 4);
        let resp = if keep_session {
            self.command_keeping_session(&req, MASTER_STATUS_TIMEOUT)?
        } else {
            self.command_with_timeout(&req, MASTER_STATUS_TIMEOUT)?
        };
        match commands::parse_response_for_request(&req, &resp, self.dialect()) {
            Response::FlashData(data) if data.len() >= 4 => {
                let master = eeprom::MasterStatusRaw::from_bytes(&data)
                    .ok_or_else(|| UsbHidError::Protocol("bad master status".into()))?;
                self.update_active_preset(master.preset);
                self.status_reloads.store(reloads, Ordering::SeqCst);
                *lock(&self.status_read_at) = Instant::now();
                *lock(&self.last_status) = Some(master);
                Ok(master)
            }
            other => Err(UsbHidError::Protocol(format!("master status: {other}"))),
        }
    }

    pub fn poll_active_preset(&self) {
        let elapsed = |at: &Mutex<Instant>| at.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
        if elapsed(&self.status_read_at) < IDLE_STATUS_INTERVAL
            || elapsed(&self.raw_command_at) < RAW_COMMAND_QUIET
            || unfinished().is_updating(Instant::now())
        {
            return;
        }
        let Some(_operation) = self.try_begin_operation() else {
            return;
        };
        let Ok(_bank) = self.preset_switch.try_lock() else {
            return;
        };
        if let Err(err) = self.read_master_status_once(false) {
            debug!("idle status read failed: {err}");
        }
    }

    pub fn get_status_summary(&self) -> Result<StatusSummary, UsbHidError> {
        let ms = self.get_master_status()?;
        let source_name = self.profile.sources.name_for_index(ms.source).to_string();

        let dirac = if self.profile.has_dirac {
            self.read_dirac_state().ok()
        } else {
            None
        };

        // Read level meters if DSP table is available
        let (input_levels, output_levels) = if let Some(table) = self.profile.dsp_table {
            let il = match self.read_meters(table.meters.input) {
                Ok(values) => values,
                Err(e) => {
                    warn!("input meter read failed: {e}");
                    vec![]
                }
            };
            let ol = match self.read_meters(table.meters.output) {
                Ok(values) => values,
                Err(e) => {
                    warn!("output meter read failed: {e}");
                    vec![]
                }
            };
            (il, ol)
        } else {
            (vec![], vec![])
        };

        Ok(StatusSummary {
            master: MasterStatusView {
                preset: ms.preset,
                source: source_name,
                volume: ms.volume_db(),
                mute: ms.is_muted(),
                dirac,
            },
            input_levels,
            output_levels,
        })
    }

    /// Ask the device for `settings` and put its answers together with what is
    /// remembered, or has just been read `from_device`. Fails with what ended the
    /// connection, if something did.
    pub(crate) fn read_settings(
        &self,
        settings: Vec<Setting>,
        from_device: bool,
    ) -> Result<Reading, UsbHidError> {
        let has_stopped = self.has_stopped();
        let mut answers = Answers::default();
        for (addr, count) in reading::reads(&self.profile, &settings) {
            let words = if has_stopped {
                Err(STANDS_STILL.to_string())
            } else {
                match self.read_param_words(addr, count) {
                    Err(error) if self.assert_connection_current().is_err() => return Err(error),
                    words => words.map_err(|error| error.to_string()),
                }
            };
            answers.add((addr, count), words);
        }
        let memory = Memory {
            from_device,
            ..self.memory(&settings)
        };
        Ok(Reading::new(&self.profile, settings, &answers, &memory))
    }

    fn memory(&self, settings: &[Setting]) -> Memory {
        let written = |known: &Mutex<HashSet<u16>>| -> Vec<u16> {
            let known = lock(known);
            let addresses = settings.iter().map(|setting| setting.addr);
            addresses.filter(|addr| known.contains(addr)).collect()
        };
        let mut fresh = HashSet::new();
        fresh.extend(written(&self.known_scalar));
        fresh.extend(written(&self.known_selector));
        fresh.extend(written(&self.known_peq_coeff));
        let fresh_bypasses = written(&self.known_peq_bypass).into_iter().collect();
        let filters = reading::entries(&lock(&self.peq_shadow), settings);
        let scalars = reading::entries(&lock(&self.scalar_shadow), settings);
        let selectors = reading::entries(&lock(&self.selector_shadow), settings);
        Memory {
            from_device: false,
            filters,
            scalars,
            selectors,
            fresh,
            fresh_bypasses,
        }
    }

    /// Until a preset selected with the remote is loaded, the device reports values
    /// of the previous one.
    fn wait_until_loaded(&self) {
        const POLL: Duration = Duration::from_millis(50);
        while lock(&self.loading_until).is_some_and(|until| Instant::now() < until) {
            std::thread::sleep(POLL);
        }
    }

    /// Read settings of the active preset. If the device reports something else
    /// than is remembered, another program has changed the preset, and what was
    /// stored about it doesn't count any more.
    fn read_active(
        &self,
        settings: impl Fn(&DeviceProfile) -> Vec<Setting>,
    ) -> Result<Reading, UsbHidError> {
        self.wait_until_loaded();
        let active = self.last_known_preset();
        let reloads = self.bus.preset_reloads();
        let is_stored = self.refresh_active_preset()?;
        let reading = self.read_settings(settings(&self.profile), is_stored)?;
        self.assert_connection_current()?;
        let is_outdated = !is_stored && !reading.outdated.is_empty();
        let Some(active) = active.filter(|_| is_outdated) else {
            return Ok(reading);
        };
        if self.get_master_status()?.preset == active && self.bus.preset_reloads() == reloads {
            let paths: Vec<&str> = reading.outdated.iter().map(|(_, path)| &path[..]).collect();
            warn!(
                "preset {active} was changed by another program ({}); what was stored about it is not used",
                paths.join(", ")
            );
            self.note_unsaved(active);
            self.invalidate_snapshot_trust(Some(active));
            for &(addr, _) in &reading.outdated {
                self.forget_setting(addr);
            }
        }
        Ok(reading)
    }

    fn forget_setting(&self, addr: u16) {
        lock(&self.temporary).remove(&addr);
        for shadow in [
            &self.known_scalar,
            &self.known_selector,
            &self.known_peq_coeff,
        ] {
            lock(shadow).remove(&addr);
        }
        lock(&self.scalar_shadow).remove(&addr);
        lock(&self.selector_shadow).remove(&addr);
        if let Some(active) = self.last_known_preset() {
            if let Some(stored) = lock(&self.preset_shadows).get_mut(&active) {
                stored.scalar.remove(&addr);
                stored.selector.remove(&addr);
            }
        }
        if let Some(filter) = lock(&self.peq_shadow).get_mut(&addr) {
            filter.coeffs = biquad::BYPASS;
        }
    }

    /// Read the active preset and the master settings.
    pub fn read_device_config(&self) -> Result<DeviceConfig, UsbHidError> {
        Ok(self.read_device(reading::config_settings)?.0)
    }

    /// The device's configuration, and of the active preset `settings` as a
    /// backup holds them. The report covers all of them.
    pub(crate) fn read_device(
        &self,
        settings: impl Fn(&DeviceProfile) -> Vec<Setting>,
    ) -> Result<(DeviceConfig, PresetShadowState), UsbHidError> {
        self.unanswered_parameter.store(false, Ordering::Relaxed);
        self.assert_connection_current()?;
        if self.profile.dsp_table.is_none() {
            return Err(UsbHidError::Protocol("config read unsupported".into()));
        }

        let mut readback = ConfigReadback::default();
        let master_raw = self.get_master_status()?;
        let preset_reloads = self.bus.preset_reloads();
        let snapshot_token = self.snapshot_token()?;
        let source_name = self
            .profile
            .sources
            .name_for_index(master_raw.source)
            .to_string();
        for field in ["preset", "source", "volume", "mute"] {
            readback.record(
                format!("master_status.{field}"),
                ConfigReadbackSource::Device,
                None,
            );
        }
        let dirac = if self.profile.has_dirac {
            let (state, source, error) = match self.read_dirac_state() {
                Ok(state) => (Some(state), ConfigReadbackSource::Device, None),
                Err(error) if self.assert_connection_current().is_err() => return Err(error),
                Err(error) => {
                    let error = Some(error.to_string());
                    (None, ConfigReadbackSource::Unavailable, error)
                }
            };
            readback.record("master_status.dirac", source, error);
            state
        } else {
            None
        };

        let mut reading = self.read_active(settings)?;
        reading.report_to(&mut readback);
        let (inputs, outputs) = reading::config_channels(&self.profile, &reading.contents);
        if self.bus.preset_reloads() != preset_reloads {
            readback.invalidate("the device reloaded its preset during config readback");
        } else if self.snapshot_token()? != snapshot_token {
            readback.invalidate("the active preset changed during config readback");
        } else {
            readback.snapshot_token = Some(snapshot_token);
        }
        let config = DeviceConfig {
            master_status: MasterStatusView {
                preset: master_raw.preset,
                source: source_name,
                volume: master_raw.volume_db(),
                mute: master_raw.is_muted(),
                dirac,
            },
            inputs,
            outputs,
            readback: Some(readback),
        };
        Ok((config, reading.contents))
    }

    /// The fixed-point models may not answer parameter reads at all. One that
    /// goes unanswered must not reset the bus there, and ends the reading of a
    /// configuration: at 5 s for each value it would take many minutes.
    fn read_parameters(&self, request: &[u8]) -> Result<Vec<u8>, UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::Float32 {
            return self.command(request);
        }
        if self.unanswered_parameter.load(Ordering::Relaxed) {
            return Err(UsbHidError::Timeout);
        }
        let answer = self.command_keeping_session(request, PARAMETER_READ_TIMEOUT);
        if matches!(answer, Err(UsbHidError::Timeout)) {
            self.unanswered_parameter.store(true, Ordering::Relaxed);
        }
        answer
    }

    /// Read float values from DSP memory starting at `addr`.
    pub fn read_floats(&self, addr: u16, count: u8) -> Result<Vec<f32>, UsbHidError> {
        let req = commands::read_floats(addr, count, self.dialect());
        let resp = self.read_parameters(&req)?;
        match commands::parse_response_for_request(&req, &resp, self.dialect()) {
            Response::Floats(values) => Ok(values),
            other => Err(UsbHidError::Protocol(format!("read settings: {other}"))),
        }
    }

    pub fn read_param_words(&self, addr: u16, count: u8) -> Result<Vec<u32>, UsbHidError> {
        let req = commands::read_floats(addr, count, self.dialect());
        let resp = self.read_parameters(&req)?;
        commands::parse_param_words_response_for_request(&req, &resp).ok_or_else(|| {
            let answer = commands::parse_response_for_request(&req, &resp, self.dialect());
            UsbHidError::Protocol(format!("read settings: {answer}"))
        })
    }

    /// Read meter values from an array of DSP addresses and convert to dB.
    /// Batches contiguous addresses into single CMD_READ_FLOATS calls (max 14 per call).
    fn read_meters(&self, addrs: &[u16]) -> Result<Vec<f32>, UsbHidError> {
        if addrs.is_empty() {
            return Ok(vec![]);
        }
        if self.has_stopped() {
            return Ok(vec![SILENT_METER_DB; addrs.len()]);
        }

        let mut all_values = Vec::with_capacity(addrs.len());

        // Check if addresses are contiguous for a single bulk read
        let is_contiguous = addrs.len() <= 14 && addrs.windows(2).all(|w| w[1] == w[0] + 1);

        if is_contiguous {
            let values = self.read_floats(addrs[0], addrs.len() as u8)?;
            all_values.extend(values);
        } else {
            // Find contiguous runs and read each in bulk
            let mut i = 0;
            while i < addrs.len() {
                let start = i;
                while i + 1 < addrs.len() && addrs[i + 1] == addrs[i] + 1 && (i - start + 1) < 14 {
                    i += 1;
                }
                let count = (i - start + 1).min(14);
                let values = self.read_floats(addrs[start], count as u8)?;
                all_values.extend(values);
                i += 1;
            }
        }

        // SHARC-family meter registers already report dB-like float values.
        // Re-applying log10() here turns valid negative readings like -120 dB
        // into misleading positive numbers (~41.58). Return the raw meter
        // values and only clamp pathological silence / NaN cases.
        let db_values: Vec<f32> = all_values
            .iter()
            .map(|&v| {
                if !v.is_finite() || v <= SILENT_METER_DB || v.abs() < 1e-10 {
                    SILENT_METER_DB
                } else {
                    v
                }
            })
            .collect();
        Ok(db_values)
    }

    // -- Control commands --

    pub fn set_volume(&self, value: u8) -> Result<(), UsbHidError> {
        let settings = crate::settings::SETTINGS
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        self.expect_write_ok(
            &commands::set_volume(settings.clamp_raw(value)),
            "set volume",
        )
    }

    /// Caller holds the settings lock, preventing an older volume write after lowering.
    pub fn enforce_volume_settings(
        &self,
        settings: minidsp_protocol::settings::Settings,
    ) -> Result<(), UsbHidError> {
        if settings.max_volume_db().is_some() {
            let current = self.get_master_status()?.volume;
            let bounded = settings.clamp_raw(current);
            if bounded != current {
                self.expect_write_ok(&commands::set_volume(bounded), "lower master volume")?;
            }
        }
        Ok(())
    }

    pub fn set_volume_db(&self, db: f32) -> Result<(), UsbHidError> {
        let value = minidsp_protocol::settings::volume_to_raw(db)
            .ok_or_else(|| UsbHidError::Protocol(format!("volume must be a number, not {db}")))?;
        self.set_volume(value)
    }

    /// Set the volume only if that makes it quieter.
    pub fn lower_volume_db(&self, db: f32) -> Result<(), UsbHidError> {
        let value = minidsp_protocol::settings::volume_to_raw(db)
            .ok_or_else(|| UsbHidError::Protocol(format!("volume must be a number, not {db}")))?;
        if self.get_master_status()?.volume >= value {
            return Ok(());
        }
        self.set_volume(value)
    }

    /// For someone who wants it, so a repair that has muted the device leaves it so.
    pub fn set_mute(&self, muted: bool) -> Result<(), UsbHidError> {
        unfinished().give_up_own_mute();
        self.write_mute(muted)
    }

    fn write_mute(&self, muted: bool) -> Result<(), UsbHidError> {
        self.expect_write_ok(&commands::set_mute(muted), "set mute")
    }

    pub fn set_source(&self, source: u8) -> Result<(), UsbHidError> {
        if self.profile.sources.source_for_index(source).is_none() {
            return Err(UsbHidError::Protocol(format!(
                "source {source} not available on this device"
            )));
        }

        if let Ok(before) = self.read_master_status_once(false) {
            if before.source == source {
                return Ok(());
            }
        }

        self.expect_write_ok(&commands::set_source(source), "set source")
    }

    pub fn set_preset(&self, preset: u8) -> Result<(), UsbHidError> {
        self.refuse_to_load(preset)?;
        // Route through the verify path so HTTP + CLI callers share the same
        // dropped-PresetComplete fallback as the TCP bridge. 2x4 HD hardware
        // occasionally skips the completion frame after a preset switch.
        let mode = self.profile.preset_change_mode();
        if mode == commands::PRESET_CHANGE_RELOAD_SAME_SLOT
            && self.get_master_status()?.preset == preset
            && unfinished().is_selected_loaded()
        {
            return Ok(());
        }
        self.set_config_with_verify(preset, mode)
    }

    pub fn set_dirac_bypass(&self, bypass: bool) -> Result<(), UsbHidError> {
        self.expect_write_ok(&commands::dirac_bypass(bypass), "set dirac bypass")
    }

    pub fn set_display_brightness(&self, level: u8) -> Result<(), UsbHidError> {
        self.expect_write_ok(
            &commands::set_display_brightness(level),
            "set display brightness",
        )
    }

    pub fn set_display_idle_time(&self, secs: u8) -> Result<(), UsbHidError> {
        self.expect_write_ok(
            &commands::set_display_idle_time(secs),
            "set display idle time",
        )
    }

    pub fn set_dre(&self, enabled: bool) -> Result<(), UsbHidError> {
        self.expect_write_ok(&commands::set_dre(enabled), "set dre")
    }

    pub fn reboot_device(&self) -> Result<(), UsbHidError> {
        self.send_reboot_command(&commands::enter_bootloader(), "enter bootloader reboot")
    }

    pub fn supports_bass_management(&self) -> bool {
        self.bm_matrix(BmMixer::Output).is_ok()
    }

    fn bm_matrix(&self, mixer: BmMixer) -> Result<RoutingMatrix, UsbHidError> {
        let table = self.profile.dsp_table;
        table
            .and_then(|table| table.bm_mixer(mixer))
            .ok_or_else(|| UsbHidError::Protocol("bass management unsupported".into()))
    }

    /// The mute and gain addresses of a bass-management channel.
    fn bm_channel(&self, ch: u8) -> Result<(u16, u16), UsbHidError> {
        self.bm_matrix(BmMixer::Bass)?;
        let table = self.profile.dsp_table;
        let input = table.and_then(|table| table.inputs.get(usize::from(ch)));
        input
            .and_then(|input| input.mute.zip(input.gain))
            .ok_or_else(|| UsbHidError::OutOfRange(format!("bm channel {ch} out of range")))
    }

    fn read_bm(
        &self,
        settings: impl Fn(&DeviceProfile) -> Vec<Setting>,
    ) -> Result<(PresetShadowState, ConfigReadback), UsbHidError> {
        let mut reading = self.read_active(settings)?;
        let mut readback = ConfigReadback::default();
        reading.report_to(&mut readback);
        match readback.fields.iter().find_map(|field| field.error.clone()) {
            Some(error) => Err(UsbHidError::Protocol(error)),
            None => Ok((reading.contents, readback)),
        }
    }

    /// Read what one input adds to the bass sum.
    pub fn read_bm_channel(&self, ch: u8) -> Result<BmChannelConfig, UsbHidError> {
        self.bm_channel(ch)?;
        let settings = |profile: &DeviceProfile| reading::bm_channel_settings(profile, ch);
        let contents = self.read_bm(settings)?.0;
        reading::bm_channel(&self.profile, &contents, ch)
            .ok_or_else(|| UsbHidError::Protocol("bass management unsupported".into()))
    }

    /// Set what one input adds to the bass sum; only the fields `patch` has.
    pub fn set_bm_channel(&self, ch: u8, patch: BmChannelPatch) -> Result<(), UsbHidError> {
        let (mute, gain) = self.bm_channel(ch)?;
        if patch.muted == Some(true) {
            self.set_channel_mute(mute, true)?;
        }
        if let Some(gain_db) = patch.gain_db {
            self.set_channel_gain(gain, gain_db, true)?;
        }
        if patch.muted == Some(false) {
            self.set_channel_mute(mute, false)?;
        }
        Ok(())
    }

    fn bm_cell(&self, mixer: BmMixer, row: u8, col: u8) -> Result<Route, UsbHidError> {
        let matrix = self.bm_matrix(mixer)?;
        matrix.route(row, col).ok_or_else(|| {
            UsbHidError::OutOfRange(format!(
                "bm mixer cell ({row},{col}) out of range ({}x{})",
                matrix.inputs(),
                matrix.outputs()
            ))
        })
    }

    /// Read one cell of a bass-management matrix.
    pub fn read_bm_mixer_cell(
        &self,
        mixer: BmMixer,
        row: u8,
        col: u8,
    ) -> Result<BmMixerCellConfig, UsbHidError> {
        self.bm_cell(mixer, row, col)?;
        let settings = |profile: &DeviceProfile| reading::bm_row_settings(profile, mixer, row);
        let contents = self.read_bm(settings)?.0;
        let cells = reading::bm_row(&self.profile, &contents, mixer, row);
        cells
            .into_iter()
            .find(|cell| cell.col == col)
            .ok_or_else(|| UsbHidError::Protocol("bass management unsupported".into()))
    }

    /// Set one cell of a bass-management matrix; only the fields `patch` has.
    pub fn set_bm_mixer_cell(
        &self,
        mixer: BmMixer,
        row: u8,
        col: u8,
        patch: BmMixerCellPatch,
    ) -> Result<(), UsbHidError> {
        let cell = self.bm_cell(mixer, row, col)?;
        if patch.polarity_inverted.is_some() && cell.polarity.is_none() {
            return Err(UsbHidError::Protocol(
                "polarity of a mixer cell is unsupported on this model".into(),
            ));
        }
        if patch.enabled == Some(false) {
            self.set_route_enabled(cell.status, false, true)?;
        }
        if let (Some(gain_db), Some(addr)) = (patch.gain_db, cell.gain) {
            self.set_channel_gain(addr, gain_db, true)?;
        }
        if let (Some(inverted), Some(addr)) = (patch.polarity_inverted, cell.polarity) {
            self.set_invert(addr, inverted)?;
        }
        if patch.enabled == Some(true) {
            self.set_route_enabled(cell.status, true, true)?;
        }
        Ok(())
    }

    /// Read the whole bass management: the channels and both matrices.
    pub fn read_bass_management_state(&self) -> Result<BmStateConfig, UsbHidError> {
        self.bm_matrix(BmMixer::Bass)?;
        let (contents, readback) = self.read_bm(reading::bass_management_settings)?;
        reading::bass_management(&self.profile, &contents)
            .map(|state| BmStateConfig {
                readback: Some(readback),
                ..state
            })
            .ok_or_else(|| UsbHidError::Protocol("bass management unsupported".into()))
    }

    pub fn read_verify_program_status(&self) -> Result<u8, UsbHidError> {
        let (hi, lo) = eeprom::VERIFY_PROGRAM_ADDR;
        let req = commands::read_flash(hi, lo, 1);
        let resp = self.command_with_timeout(&req, SLOW_COMMAND_TIMEOUT)?;
        match commands::parse_response_for_request(&req, &resp, self.dialect()) {
            Response::FlashData(data) if !data.is_empty() => Ok(data[0]),
            other => Err(UsbHidError::Protocol(format!("verifyProgram: {other}"))),
        }
    }

    // -- DSP writes --

    pub fn write_biquad(&self, addr: u16, coeffs: &[f32; 5]) -> Result<(), UsbHidError> {
        accept(biquad::refusal(coeffs))?;
        let _bank = self.hold_preset();
        debug!("write_biquad start addr=0x{addr:04x}");
        self.expect_write_ok(
            &commands::write_biquad(addr, coeffs, self.dialect()),
            "write biquad",
        )?;
        debug!("write_biquad done addr=0x{addr:04x}");
        self.note_coefficients(addr, *coeffs);
        Ok(())
    }

    pub fn bypass_filter(&self, addr: u16, bypass: bool) -> Result<(), UsbHidError> {
        self.write_filter_bypass(addr, bypass)?;
        self.keep_out_of_measurement(addr);
        Ok(())
    }

    fn write_filter_bypass(&self, addr: u16, bypass: bool) -> Result<(), UsbHidError> {
        let _bank = self.hold_preset();
        debug!("bypass_filter start addr=0x{addr:04x} bypass={bypass}");
        self.expect_write_ok(
            &commands::bypass_filter(addr, bypass, self.dialect()),
            "bypass filter",
        )?;
        debug!("bypass_filter done addr=0x{addr:04x} bypass={bypass}");
        self.note_filter_bypass(addr, bypass);
        Ok(())
    }

    /// Switch several filters to bypass or back, on most models at once.
    pub fn bypass_filters(&self, addrs: &[u16], bypass: bool) -> Result<(), UsbHidError> {
        let _bank = self.hold_preset();
        for write in self.profile.bypass_filters(addrs, bypass) {
            self.expect_write_ok(&write, "bypass filters")?;
        }
        for &addr in addrs {
            self.note_filter_bypass(addr, bypass);
            self.keep_out_of_measurement(addr);
        }
        Ok(())
    }

    // -- Measurement mode --

    /// Bypass every PEQ band, remembering which bands already were bypassed.
    /// Refused while a measurement is active, and when the current switches
    /// aren't known: guessing would activate filters the user had switched off.
    pub fn begin_measurement(&self) -> Result<(), UsbHidError> {
        let table = self
            .profile
            .dsp_table
            .ok_or_else(|| UsbHidError::Protocol("measurement mode unsupported".into()))?;
        if let Some(saved) = self.saved_measurement() {
            return Err(UsbHidError::Conflict(format!(
                "measurement mode is already active on preset {}",
                saved.preset
            )));
        }
        let preset = self.get_master_status()?.preset;
        let is_stored = self.refresh_active_preset()?;

        let mut bands = Vec::new();
        {
            let trusted = is_stored || self.is_trusted(preset);
            let known = lock(&self.known_peq_bypass).clone();
            let peq = table
                .inputs
                .iter()
                .flat_map(|input| input.peq)
                .chain(table.outputs.iter().flat_map(|output| output.peq));
            for band in peq {
                let bypass = lock(&self.peq_shadow).get(&band.addr).map(|s| s.bypass);
                match bypass {
                    Some(bypass) if trusted || known.contains(&band.addr) => {
                        bands.push((band.addr, bypass));
                    }
                    _ => {
                        return Err(UsbHidError::Conflict(
                            "it isn't known which filters of this preset are bypassed; import a snapshot, reset the filters or write them with their bypass state first"
                                .into(),
                        ));
                    }
                }
            }
        }

        lock(&MEASUREMENTS).insert(self.serial, SavedPeqState { preset, bands });
        if let Err(err) = self.persist_measurement() {
            self.end_measurement_if(|_| true);
            return Err(err);
        }
        Ok(())
    }

    /// The second half of entering measurement mode. It can be repeated.
    pub fn bypass_measured_filters(&self) -> Result<(), UsbHidError> {
        let saved = self.measurement_on_active_preset()?;
        self.in_one_preset(Some(saved.preset), |watch| {
            saved.bands.iter().try_for_each(|&(addr, _)| {
                self.write_filter_bypass(addr, true)?;
                watch.check()
            })
        })?;
        info!("measurement mode: bypassed {} PEQ bands", saved.bands.len());
        Ok(())
    }

    fn measurement_on_active_preset(&self) -> Result<SavedPeqState, UsbHidError> {
        let saved = self
            .saved_measurement()
            .ok_or_else(|| UsbHidError::Conflict("measurement mode is not active".into()))?;
        let preset = self.get_master_status()?.preset;
        if preset != saved.preset {
            return Err(UsbHidError::Conflict(format!(
                "measurement mode was entered on preset {}, but preset {preset} is active",
                saved.preset
            )));
        }
        Ok(saved)
    }

    /// Put back the bypass switches saved by `begin_measurement`. They stay
    /// saved until every write succeeded.
    pub fn restore_measurement_mode(&self) -> Result<(), UsbHidError> {
        let saved = self.measurement_on_active_preset()?;
        self.in_one_preset(Some(saved.preset), |watch| {
            saved.bands.iter().try_for_each(|&(addr, bypass)| {
                self.write_filter_bypass(addr, bypass)?;
                watch.check()
            })
        })?;
        lock(&MEASUREMENTS).remove(&self.serial);
        info!("measurement mode: restored {} PEQ bands", saved.bands.len());
        Ok(())
    }

    fn saved_measurement(&self) -> Option<SavedPeqState> {
        lock(&MEASUREMENTS).get(&self.serial).cloned()
    }

    pub(crate) fn is_measuring(&self) -> bool {
        self.saved_measurement().is_some()
    }

    /// A switch written on purpose during a measurement keeps its new value
    /// when the measurement ends.
    fn keep_out_of_measurement(&self, addr: u16) {
        let active = *lock(&self.active_preset);
        let mut measurements = lock(&MEASUREMENTS);
        if let Some(state) = measurements
            .get_mut(&self.serial)
            .filter(|state| active == Some(state.preset))
        {
            state.bands.retain(|&(band, _)| band != addr);
            if state.bands.is_empty() {
                measurements.remove(&self.serial);
            }
        }
    }

    /// Every filter is bypassed during a measurement. A copy made meanwhile
    /// would lose which ones the user had switched on.
    pub(crate) fn refuse_while_measuring(
        &self,
        copied: impl Fn(u8) -> bool,
    ) -> Result<(), UsbHidError> {
        match self.saved_measurement() {
            Some(saved) if copied(saved.preset) => Err(UsbHidError::Conflict(format!(
                "measurement mode is active on preset {}; end it first",
                saved.preset
            ))),
            _ => Ok(()),
        }
    }

    fn refuse_copy_of_measurement(&self) -> Result<(), UsbHidError> {
        self.refuse_while_measuring(|preset| preset == commands::COPIED_PRESET)
    }

    /// The filters stay bypassed over a restart, so the switches to put back
    /// must survive it too. Writes only on a change.
    fn persist_measurement(&self) -> Result<(), UsbHidError> {
        let Some(nvs) = self.nvs.get() else {
            return Ok(());
        };
        let key = measurement_nvs_key(self.serial);
        EspNvs::<NvsDefault>::new(nvs.clone(), PEQ_NVS_NAMESPACE, true)
            .and_then(|ns| {
                let Some(saved) = self.saved_measurement() else {
                    return ns.remove(&key).map(|_| ());
                };
                let blob = encode_measurement(&saved);
                let mut stored = vec![0u8; ns.blob_len(&key)?.unwrap_or(0)];
                if ns.get_blob(&key, &mut stored)? == Some(blob.as_slice()) {
                    return Ok(());
                }
                ns.set_blob(&key, &blob)
            })
            .map_err(|err| {
                UsbHidError::Protocol(format!("cannot save the measurement state: {err}"))
            })
    }

    pub(crate) fn persist_measurement_or_warn(&self) {
        if let Err(err) = self.persist_measurement() {
            warn!("{err}");
        }
    }

    fn load_measurement(&self, nvs: &EspDefaultNvsPartition) {
        if !lock(&MEASUREMENTS_LOADED).insert(self.serial) {
            return;
        }
        let key = measurement_nvs_key(self.serial);
        let Ok(ns) = EspNvs::<NvsDefault>::new(nvs.clone(), PEQ_NVS_NAMESPACE, false) else {
            return;
        };
        let Ok(Some(len)) = ns.blob_len(&key) else {
            return;
        };
        let mut stored = vec![0u8; len];
        let blob = ns.get_blob(&key, &mut stored).ok().flatten();
        let Some(saved) = blob.and_then(decode_measurement) else {
            warn!("the saved measurement state is unreadable");
            return;
        };
        info!(
            "measurement mode is still active on preset {}",
            saved.preset
        );
        lock(&MEASUREMENTS).insert(self.serial, saved);
    }

    /// Returns whether there was one to end.
    pub(crate) fn end_measurement_if(&self, replaced: impl Fn(u8) -> bool) -> bool {
        let mut measurements = lock(&MEASUREMENTS);
        let is_over = measurements
            .get(&self.serial)
            .is_some_and(|state| replaced(state.preset));
        if is_over {
            measurements.remove(&self.serial);
        }
        is_over
    }

    /// The preset the last status answer or preset change named.
    pub(crate) fn last_known_preset(&self) -> Option<u8> {
        *lock(&self.active_preset)
    }

    /// Changes whenever the MiniDSP reloads a preset by itself.
    pub(crate) fn preset_reloads(&self) -> u32 {
        self.bus.preset_reloads()
    }

    pub fn load_known_presets(&self, nvs: &EspDefaultNvsPartition) {
        let _ = self.nvs.set(nvs.clone());
        self.load_measurement(nvs);
        let tokens = match read_patiently(|| self.read_modification_tokens()) {
            Ok(tokens) => tokens,
            Err(err) => {
                warn!("cannot read the modification tokens: {err}");
                return;
            }
        };
        let root = crate::storage::full_path("");
        let root = Path::new(&root);
        if let Err(err) = self.forget_what_old_versions_changed(nvs, root, &tokens) {
            warn!("cannot store that the presets are unknown: {err}");
            return;
        }
        if self.reads_stored_presets().unwrap_or(false) {
            let forgotten = known_presets::forget(root, self.serial, self.profile.presets);
            if let Err(err) = forgotten {
                warn!("cannot delete what was stored about the presets: {err}");
            }
            return;
        }
        let known = known_presets::load(root, &self.profile, self.serial, &tokens);
        for (slot, preset) in known {
            info!(
                "preset {slot}: contents {}",
                if preset.complete {
                    "known"
                } else {
                    "not known completely"
                }
            );
            self.store_preset_shadow_snapshot(slot, preset.contents);
            if preset.complete {
                self.mark_snapshot_trusted(slot);
            } else {
                self.records().in_doubt.insert(slot);
            }
        }
        self.records().unsaved.clear();
    }

    fn forget_what_old_versions_changed(
        &self,
        nvs: &EspDefaultNvsPartition,
        root: &Path,
        tokens: &HashMap<u8, [u8; 4]>,
    ) -> std::io::Result<()> {
        let Ok(copies) = EspNvs::<NvsDefault>::new(nvs.clone(), PEQ_NVS_NAMESPACE, true) else {
            return Ok(());
        };
        let copy = format!("s{:08x}", self.serial);
        if !matches!(copies.blob_len(&copy), Ok(Some(_))) {
            return Ok(());
        }
        info!("an older version changed filters without a new token: no preset is known");
        known_presets::mark_unknown(root, self.serial, tokens)?;
        let _ = copies.remove(&copy);
        Ok(())
    }

    /// Store what is known about presets that have changed, or read one of them if
    /// the MiniDSP shows its presets. Returns whether that brought anything new.
    pub fn save_changed_presets_when_due(&self) -> bool {
        let is_due = {
            let records = self.records();
            !records.unsaved.is_empty() && records.save_at.is_none_or(|at| Instant::now() >= at)
        };
        if !is_due || unfinished().is_updating(Instant::now()) {
            return false;
        }
        let _saving = lock(&SAVING_PRESETS);
        let Some(operation) = self.try_begin_operation() else {
            return false;
        };
        if self.has_read_stored_presets() {
            return self.read_changed_preset();
        }
        let changed = self.take_changed_presets();
        drop(operation);
        self.save_presets(changed, crate::is_playing);
        true
    }

    /// Others get the MiniDSP before the next preset is read.
    fn read_changed_preset(&self) -> bool {
        self.persist_measurement_or_warn();
        let Some(preset) = self.records().unsaved.pop_first() else {
            return false;
        };
        if let Err(err) = self.refresh_preset(preset) {
            warn!("cannot read preset {preset}: {err}");
            let mut records = self.records();
            records.unsaved.insert(preset);
            records.save_at = Some(Instant::now() + SAVE_RETRY_DELAY);
            return false;
        }
        if !self.records().unsaved.is_empty() {
            crate::wake_main_loop();
        }
        true
    }

    pub fn save_changed_presets(&self) {
        let _saving = lock(&SAVING_PRESETS);
        if self.has_read_stored_presets() {
            self.persist_measurement_or_warn();
            return;
        }
        self.save_presets(self.take_changed_presets(), || false);
    }

    fn take_changed_presets(&self) -> Vec<(u8, KnownPreset)> {
        let (slots, tokens, unconfirmed) = {
            let mut records = self.records();
            let slots = std::mem::take(&mut records.unsaved);
            records.renewed.retain(|slot| !slots.contains(slot));
            let unfinished = unfinished();
            (slots, unfinished.tokens(), unfinished.unconfirmed())
        };
        let reports_changes = self.profile.dialect.value_format == ValueFormat::Float32;
        slots
            .into_iter()
            .filter_map(|slot| {
                let preset = KnownPreset {
                    token: *tokens.get(&slot)?,
                    unconfirmed_token: unconfirmed.get(&slot).copied(),
                    complete: reports_changes && self.is_trusted(slot),
                    contents: self.preset_contents(slot).unwrap_or_default(),
                };
                Some((slot, preset))
            })
            .collect()
    }

    fn save_presets(&self, changed: Vec<(u8, KnownPreset)>, wait: fn() -> bool) {
        if changed.is_empty() {
            return;
        }
        self.persist_measurement_or_warn();
        let root = crate::storage::full_path("");
        for (slot, preset) in changed {
            if wait() {
                self.records().unsaved.insert(slot);
                continue;
            }
            match known_presets::save(Path::new(&root), self.serial, slot, &preset) {
                Ok(()) => debug!("preset {slot} saved, complete: {}", preset.complete),
                Err(err) => {
                    warn!("cannot save what is known about preset {slot}: {err}");
                    let mut records = self.records();
                    records.unsaved.insert(slot);
                    records.save_at = Some(Instant::now() + SAVE_RETRY_DELAY);
                }
            }
        }
    }

    // -- Bridge command verification (SetConfig / Reset) --

    /// Switch presets with master-status verification.
    ///
    /// Mirrors the desktop daemon's `set_config_with_mode` so the TCP
    /// bridge path returns a successful completion frame even on 2x4 HD
    /// hardware that sometimes drops `RESP_PRESET_COMPLETE` after the
    /// switch. The command send is allowed to time out — we then confirm
    /// the switch actually happened by polling master status.
    pub fn set_config_with_verify(&self, preset: u8, reset_mode: u8) -> Result<(), UsbHidError> {
        let active = self.switch_preset(preset, reset_mode)?;
        if active != preset {
            return Err(UsbHidError::Protocol(format!(
                "the device was switched to preset {active} at the same moment"
            )));
        }
        Ok(())
    }

    /// Returns the active preset after the switch: another one if someone has
    /// selected it at the same moment.
    fn switch_preset(&self, preset: u8, reset_mode: u8) -> Result<u8, UsbHidError> {
        // The 2x4 HD can take several seconds to emit `RESP_PRESET_COMPLETE`,
        // and about as long to answer the first status read after the ACK.
        const SEND_TIMEOUT: Duration = Duration::from_secs(12);
        const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
        const VERIFY_POLL_DELAY: Duration = Duration::from_millis(100);

        if preset >= self.profile.presets {
            return Err(UsbHidError::Protocol(format!(
                "preset {} out of range (max {})",
                preset,
                self.profile.presets - 1
            )));
        }

        let _bank = self.hold_preset();
        let before = self.read_master_status_once(false).ok();
        let before = before.map(|status| status.preset);
        let playing = unfinished().loaded();
        let is_loaded = unfinished().is_selected_loaded();
        let loads = reset_mode != commands::PRESET_CHANGE_WITHOUT_RESET;
        let is_forced = reset_mode == commands::PRESET_CHANGE_RELOAD_SAME_SLOT;
        if before == Some(preset) && !is_forced && (!loads || is_loaded) {
            return Ok(preset);
        }
        let reset_mode = if loads && (is_forced || before == Some(preset)) {
            self.profile.preset_change_mode()
        } else {
            reset_mode
        };

        let payload = commands::set_config(preset, reset_mode);
        self.invalidate_before_state_transition(&payload);
        match self.command_with_timeout(&payload, SEND_TIMEOUT) {
            Ok(answer) => {
                let answer =
                    commands::parse_response_for_request(&payload, &answer, self.dialect());
                if matches!(answer, Response::Error | Response::Failed(_)) {
                    return Err(UsbHidError::Protocol(format!("set config: {answer}")));
                }
            }
            Err(UsbHidError::Timeout) => {
                debug!("set_config send timed out — verifying via master status");
            }
            Err(err) => return Err(err),
        }
        if reset_mode == commands::PRESET_CHANGE_RELOAD_SAME_SLOT {
            std::thread::sleep(commands::RELOAD_STARTS_WITHIN);
        }

        let note_active = |active: u8| {
            unfinished().note_selected(playing, active, loads || active != preset);
            active
        };
        let deadline = Instant::now() + VERIFY_TIMEOUT;
        loop {
            std::thread::sleep(VERIFY_POLL_DELAY);
            self.assert_connection_current()?;
            // The last read ends the session if it gets no answer, so callers
            // see a lost connection and not a refused preset.
            let last = Instant::now() >= deadline;
            match self.read_master_status_once(!last) {
                Ok(status) if status.preset == preset => {
                    *lock(&self.loading_until) = None;
                    return Ok(note_active(preset));
                }
                Ok(status) if before.is_some_and(|before| before != status.preset) => {
                    return Ok(note_active(status.preset));
                }
                Err(err) if last => return Err(err),
                _ if last => {
                    return Err(UsbHidError::Protocol(format!(
                        "set_config did not persist (expected preset {preset})"
                    )));
                }
                _ => {}
            }
        }
    }

    pub fn write_dsp(&self, addr: u16, value: f32, save: bool) -> Result<(), UsbHidError> {
        require_finite(&[value], "DSP parameter")?;
        accept(harmful::refused_value(&self.profile, addr, value))?;
        let _bank = self.hold_preset();
        self.expect_write_ok(
            &commands::write_dsp(addr, value, save, self.dialect()),
            "write dsp",
        )?;
        if self.profile.dialect.value_format == ValueFormat::Float32 {
            self.note_word(addr, value.to_bits(), save);
        }
        Ok(())
    }

    /// Fail if the device reports something else than was just written to
    /// `addr`; then that setting isn't known any more.
    fn confirm(&self, kind: Kind, addr: u16, what: &str) -> Result<(), UsbHidError> {
        let settings = vec![Setting {
            path: String::new(),
            addr,
            kind,
        }];
        let mut answers = Answers::default();
        for (addr, count) in reading::reads(&self.profile, &settings) {
            answers.add((addr, count), Ok(self.read_param_words(addr, count)?));
        }
        let memory = self.memory(&settings);
        let reading = Reading::new(&self.profile, settings, &answers, &memory);
        let Some(difference) = reading.differences().pop() else {
            return Ok(());
        };
        self.forget_setting(addr);
        self.revoke_active_snapshot_trust();
        Err(UsbHidError::Protocol(format!(
            "{what} at addr {addr} did not persist{difference}"
        )))
    }

    /// Set a float value of a compressor.
    pub fn set_compressor_value(&self, addr: u16, value: f32) -> Result<(), UsbHidError> {
        self.write_dsp(addr, value, true)?;
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            return Ok(());
        }
        let table = self.profile.dsp_table;
        let compressor = table.and_then(|table| table.compressor_at(addr));
        let kind = if compressor.is_some_and(|compressor| compressor.threshold == addr) {
            Kind::Threshold
        } else {
            Kind::CompressorValue
        };
        self.confirm(kind, addr, "set compressor")
    }

    pub fn write_dsp_delay(&self, addr: u16, samples: u32, save: bool) -> Result<(), UsbHidError> {
        let _bank = self.hold_preset();
        self.expect_write_ok(
            &commands::write_dsp_delay(addr, samples, save, self.dialect()),
            "write dsp delay",
        )?;
        if self.profile.dialect.value_format == ValueFormat::Float32 {
            self.note_word(addr, samples.min(u16::MAX as u32), save);
        }
        Ok(())
    }

    /// Set a switch of a float32 model.
    fn write_switch(
        &self,
        kind: Kind,
        addr: u16,
        word: u16,
        save: bool,
        what: &str,
    ) -> Result<(), UsbHidError> {
        let _bank = self.hold_preset();
        let word = u32::from(word);
        let control = if save { 0x80 } else { 0xA0 };
        let write = commands::write_dsp_u32_le_with_ctrl(addr, word, control);
        self.expect_write_ok(&write, what)?;
        self.note_word(addr, word, save);
        self.confirm(kind, addr, what)
    }

    /// Switch a FIR filter or compressor off or on.
    pub fn set_status_bypass(&self, addr: u16, bypass: bool) -> Result<(), UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            return self.write_dsp(addr, if bypass { 1.0 } else { 0.0 }, true);
        }
        let word = if bypass { 3 } else { 2 };
        self.write_switch(Kind::Bypass, addr, word, true, "set bypass status")
    }

    /// Set the polarity of a channel or a route.
    pub fn set_invert(&self, addr: u16, inverted: bool) -> Result<(), UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            let _bank = self.hold_preset();
            let write = commands::write_polarity(addr, inverted, self.dialect());
            return self.expect_write_ok(&write, "set invert");
        }
        self.write_switch(
            Kind::Polarity,
            addr,
            u16::from(inverted),
            true,
            "set invert",
        )
    }

    /// Set the gain of a channel or a route. Without `save`, a float32 device
    /// drops it with the next preset change.
    pub fn set_channel_gain(&self, addr: u16, db: f32, save: bool) -> Result<(), UsbHidError> {
        require_finite(&[db], "gain")?;
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            let linear = 10f64.powf(f64::from(db) / 20.0) as f32;
            return self.write_dsp(addr, linear, true);
        }
        self.write_dsp(addr, db, save)?;
        self.confirm(Kind::Gain, addr, "set channel gain")
    }

    fn route(&self, input: u8, output: u8) -> Result<Route, UsbHidError> {
        let table = self
            .profile
            .dsp_table
            .ok_or_else(|| UsbHidError::Protocol("routing unsupported".into()))?;
        table.routing.route(input, output).ok_or_else(|| {
            UsbHidError::OutOfRange(format!(
                "routing index ({input}, {output}) out of range (max {}x{})",
                table.routing.inputs(),
                table.routing.outputs()
            ))
        })
    }

    pub fn set_routing_gain(
        &self,
        input: u8,
        output: u8,
        gain_db: f32,
        save: bool,
    ) -> Result<(), UsbHidError> {
        let addr = self
            .route(input, output)?
            .gain
            .ok_or_else(|| UsbHidError::Protocol("routes have no gain".into()))?;
        self.set_channel_gain(addr, gain_db, save)
    }

    /// Switch one input->output route on or off without touching its gain.
    pub fn set_routing_enabled(
        &self,
        input: u8,
        output: u8,
        enabled: bool,
        save: bool,
    ) -> Result<(), UsbHidError> {
        self.set_route_enabled(self.route(input, output)?.status, enabled, save)
    }

    /// Switch the route at `addr`. Without `save`, a float32 device drops it
    /// with the next preset change.
    pub(crate) fn set_route_enabled(
        &self,
        addr: u16,
        enabled: bool,
        save: bool,
    ) -> Result<(), UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            return self.write_dsp(addr, if enabled { 1.0 } else { 0.0 }, true);
        }
        let word = if enabled { 2 } else { 1 };
        self.write_switch(Kind::Route, addr, word, save, "set routing status")
    }

    /// Mute or unmute a channel.
    pub fn set_channel_mute(&self, addr: u16, muted: bool) -> Result<(), UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            return self.write_dsp(addr, if muted { 0.0 } else { 1.0 }, true);
        }
        let word = if muted { 1 } else { 2 };
        self.write_switch(Kind::Mute, addr, word, true, "set channel mute")
    }

    /// Set the delay of an output. Without `save`, a float32 device drops it
    /// with the next preset change.
    pub fn set_channel_delay_samples(
        &self,
        addr: u16,
        samples: u32,
        save: bool,
    ) -> Result<(), UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            return self.write_dsp_delay(addr, samples, true);
        }
        self.write_dsp_delay(addr, samples, save)?;
        self.confirm(Kind::Delay, addr, "set channel delay")
    }

    /// The FIR filter at `data_start` holds `coeffs` now.
    pub(crate) fn note_fir(&self, fir: FirFilter, coeffs: &[f32]) {
        lock(&self.fir_shadow).insert(fir.data_start, coeffs.to_vec());
        lock(&self.selector_shadow).insert(fir.taps_count, coeffs.len() as u16);
        lock(&self.known_selector).insert(fir.taps_count);
    }

    /// Some of the FIR filter may have been replaced, and with it the preset.
    pub(crate) fn forget_fir(&self, fir: FirFilter, preset: u8) {
        lock(&self.fir_shadow).remove(&fir.data_start);
        self.invalidate_snapshot_trust(Some(preset));
        lock(&self.preset_shadows).remove(&preset);
    }

    /// What begins a load, for a preset that may be changed.
    pub(crate) fn fir_load_start(&self, fir: FirFilter) -> Result<Vec<u8>, UsbHidError> {
        let start = commands::fir_load_start(fir.index);
        self.prepare_preset_change(&start, None)?;
        Ok(start)
    }

    /// Begin a load, and learn how many coefficients the FIR filter can hold.
    pub(crate) fn begin_fir_load(&self, start: &[u8]) -> Result<usize, UsbHidError> {
        let answer = self.command(start)?;
        match commands::parse_response_for_request(start, &answer, self.dialect()) {
            Response::FirLoadInfo { max_coeffs } => Ok(max_coeffs.into()),
            other => Err(UsbHidError::Protocol(format!("fir load start: {other}"))),
        }
    }

    pub fn reset_all_peq_to_defaults(&self) -> Result<usize, UsbHidError> {
        let table = self
            .profile
            .dsp_table
            .ok_or_else(|| UsbHidError::Protocol("config read unsupported".into()))?;
        let inputs = table.inputs.iter().flat_map(|input| input.peq);
        let outputs = table.outputs.iter().flat_map(|output| output.peq);
        let bands = inputs.chain(outputs).map(|band| band.addr);
        let bands: Vec<_> = bands.map(|addr| (addr, Some(biquad::BYPASS))).collect();
        self.in_one_preset(None, |watch| {
            self.note_replaced(watch.preset, None);
            watch.replace_filters(&bands)
        })?;
        Ok(bands.len())
    }

    // -- Flash reads --

    pub fn read_flash_data(
        &self,
        addr_hi: u8,
        addr_lo: u8,
        count: u8,
    ) -> Result<Vec<u8>, UsbHidError> {
        let req = commands::read_flash(addr_hi, addr_lo, count);
        let resp = self.command(&req)?;
        match commands::parse_response_for_request(&req, &resp, self.dialect()) {
            Response::FlashData(data) => Ok(data),
            other => Err(UsbHidError::Protocol(format!("flash read: {other}"))),
        }
    }

    // -- Display (EEPROM 0xFFE8) --

    pub fn read_display(&self) -> Result<(u8, u8), UsbHidError> {
        let data = self.read_flash_data(0xFF, 0xE8, 2)?;
        Ok((
            data.first().copied().unwrap_or(0), // idle_time
            data.get(1).copied().unwrap_or(0),  // brightness
        ))
    }

    // -- DRE (EEPROM 0xFFED) --

    pub fn read_dre(&self) -> Result<bool, UsbHidError> {
        let data = self.read_flash_data(0xFF, 0xED, 1)?;
        Ok(data.first().copied().unwrap_or(0) != 0)
    }

    // -- Dirac (EEPROM 0xFFE0) --

    pub fn read_dirac_state(&self) -> Result<bool, UsbHidError> {
        let data = self.read_flash_data(0xFF, 0xE0, 1)?;
        match data.first() {
            Some(bypassed) => Ok(*bypassed == 0),
            None => Err(UsbHidError::Protocol("empty Dirac state".into())),
        }
    }

    // -- Tokens (EEPROM 0xFFC8) --

    pub fn read_tokens(&self) -> Result<Vec<u8>, UsbHidError> {
        self.records().renewed.clear();
        let (hi, lo) = eeprom::TOKENS_ADDR;
        self.read_flash_data(hi, lo, 16)
    }

    pub(crate) fn read_modification_tokens(&self) -> Result<HashMap<u8, [u8; 4]>, UsbHidError> {
        let bytes = self.read_tokens()?;
        let tokens = bytes.chunks_exact(4).enumerate();
        let mut unfinished = unfinished();
        unfinished.note_tokens(tokens.map(|(preset, chunk)| {
            let token = [chunk[0], chunk[1], chunk[2], chunk[3]];
            (preset as u8, token)
        }));
        Ok(unfinished.tokens().into_iter().collect())
    }

    pub(crate) fn write_preset_token_exact(
        &self,
        preset: u8,
        token: [u8; 4],
    ) -> Result<(), UsbHidError> {
        if preset >= self.profile.presets {
            return Err(UsbHidError::Protocol(format!(
                "preset {} out of range (max {})",
                preset,
                self.profile.presets.saturating_sub(1)
            )));
        }
        self.records().renewed.clear();
        self.write_tokens_from(preset, &[token])
    }

    // -- Raw command --

    /// Execute a raw command and mirror successful write side-effects into
    /// the in-memory shadow state so `/config` reflects TCP bridge /
    /// WebSocket activity.
    pub fn raw_command(
        &self,
        program: &mut BridgeProgram,
        payload: &[u8],
    ) -> Result<Vec<u8>, UsbHidError> {
        accept(harmful::refused_command(&self.profile, payload))?;
        if payload.first() == Some(&commands::CMD_COPY_PRESET) {
            self.refuse_copy_of_measurement()?;
        }
        self.refuse_from_bridge(program.id(), payload)?;
        // Only volume commands need a policy lock or a modified payload. The
        // bus rebuilds the HID frame length/checksum from the bounded payload.
        let settings = (payload.first() == Some(&commands::CMD_SET_VOLUME)).then(|| {
            crate::settings::SETTINGS
                .lock()
                .unwrap_or_else(|err| err.into_inner())
        });
        let mut bounded;
        let payload = if let Some(settings) = &settings {
            bounded = payload.to_vec();
            settings.clamp_payload(&mut bounded);
            bounded.as_slice()
        } else {
            payload
        };

        if !matches!(
            payload.first().copied(),
            Some(commands::CMD_READ_FLOATS | commands::CMD_READ_FLASH)
        ) {
            *lock(&self.raw_command_at) = Instant::now();
        }
        self.note_sent(program.id(), payload);
        if commands::begins_preset_block(payload) {
            return self.begin_block_for(program.id(), payload);
        }

        if payload.first().copied() == Some(commands::CMD_SET_CONFIG) && payload.len() >= 2 {
            let preset = payload[1];
            let reset_mode = payload
                .get(2)
                .copied()
                .unwrap_or(commands::PRESET_CHANGE_NORMAL);
            self.set_config_with_verify(preset, reset_mode)?;
            return Ok(vec![
                if reset_mode == commands::PRESET_CHANGE_WITHOUT_RESET {
                    unfinished().leave_to(program.id(), Instant::now());
                    commands::RESP_OK
                } else {
                    self.note_taken(program.id(), payload);
                    commands::RESP_PRESET_COMPLETE
                },
            ]);
        }

        if payload.first().copied() == Some(commands::CMD_ENTER_BOOTLOADER) {
            self.reboot_device()?;
            return Ok(vec![commands::RESP_RESET_COMPLETE]);
        }

        if payload.first().copied() == Some(commands::CMD_RESET) {
            self.send_reboot_command(payload, "reset")?;
            return Ok(vec![commands::RESP_RESET_COMPLETE]);
        }

        let _bank = matches!(
            payload.first().copied(),
            Some(
                commands::CMD_WRITE_DSP
                    | commands::CMD_WRITE_BIQUAD
                    | commands::CMD_BYPASS_FILTER
                    | commands::CMD_FIR_LOAD_DATA
            )
        )
        .then(|| self.hold_preset());

        self.prepare_preset_change(payload, Some(program))?;
        let field_write = self.invalidate_before_state_transition(payload);
        if payload.first() == Some(&commands::CMD_FIR_LOAD_DATA) {
            self.revoke_active_snapshot_trust();
        }
        let copied = if payload.first() == Some(&commands::CMD_COPY_PRESET) {
            Some(self.begin_copy(program.id())?)
        } else {
            None
        };
        let limit = commands::longest_answer(payload).unwrap_or(RAW_COMMAND_TIMEOUT);
        let answer = self
            .command_with_timeout(payload, limit)
            .inspect_err(|_| unfinished().note_lost(payload));
        let resp = self.after_write_attempt(field_write, answer)?;
        let parsed = commands::parse_response_for_request(payload, &resp, self.dialect());
        if matches!(
            parsed,
            Response::Ack | Response::PresetComplete | Response::ResetComplete
        ) {
            self.mirror_raw_to_shadow(payload);
        } else if field_write {
            self.revoke_active_snapshot_trust();
        }
        let is_taken = !matches!(parsed, Response::Error | Response::Failed(_));
        if let Some(before) = copied {
            self.end_copy(before, is_taken);
        }
        if is_taken {
            self.note_taken(program.id(), payload);
        }
        Ok(resp)
    }

    /// Parse a raw write payload and update in-memory shadow state for
    /// successful bridge / WebSocket writes.
    fn mirror_raw_to_shadow(&self, payload: &[u8]) {
        if payload.first() == Some(&commands::CMD_COPY_PRESET) {
            self.note_preset_copy();
            return;
        }
        self.adopt_written_tokens(payload);
        for change in raw_changes(&self.profile, payload) {
            match change {
                RawChange::Filter { addr, coeffs } => self.note_coefficients(addr, coeffs),
                RawChange::FilterBypass { addr, bypass } => {
                    self.note_filter_bypass(addr, bypass);
                    self.keep_out_of_measurement(addr);
                }
                RawChange::Word { addr, raw, saved } => {
                    if self.profile.dialect.value_format == ValueFormat::Float32 {
                        self.note_word(addr, raw, saved);
                    }
                }
                RawChange::Coefficient { .. } | RawChange::Unknown => {
                    self.revoke_active_snapshot_trust();
                }
            }
        }
    }

    // -- Device info --

    pub fn device_info(&self) -> DeviceInfo {
        minidsp_protocol::status::device_info(
            format!("usb://0x{:04x}:0x{:04x}", self.bus.vid(), self.bus.pid()),
            &self.hw_id,
            self.dsp_version,
            self.serial,
        )
    }
}

fn merge_trusted_snapshot(
    mut existing: PresetShadowState,
    captured: PresetShadowState,
) -> PresetShadowState {
    for (addr, entry) in captured.peq {
        if existing.peq.contains_key(&addr) || entry.coeffs != biquad::BYPASS || entry.bypass {
            existing.peq.insert(addr, entry);
        }
    }
    existing.selector.extend(captured.selector);
    existing.scalar.extend(captured.scalar);
    existing.fir_blocks.extend(captured.fir_blocks);
    existing
}

#[cfg(test)]
fn encode_tcp_bridge_response(request: &[u8], raw_resp: &[u8], dialect: &Dialect) -> Vec<u8> {
    minidsp_protocol::packet::encode_device_console_tcp_response(request, raw_resp, dialect)
}

#[cfg(test)]
mod tcp_bridge_tests {
    use super::encode_tcp_bridge_response;
    use minidsp_protocol::commands;
    use minidsp_protocol::dialect::Dialect;

    #[test]
    fn tcp_bridge_write_flash_block_echo_becomes_ok_frame() {
        let request = [0x06u8, 0x01, 0x04, 0x88, 0x97, 0x13, 0x0f, 0x00, 0x00];
        let raw_resp = request;
        assert_eq!(
            encode_tcp_bridge_response(&request, &raw_resp, &Dialect::NEW),
            vec![1]
        );
    }

    #[test]
    fn tcp_bridge_finish_flash_block_echo_becomes_block_event() {
        let request = [0x07u8, 0x02];
        let raw_resp = request;
        assert_eq!(
            encode_tcp_bridge_response(&request, &raw_resp, &Dialect::NEW),
            vec![2, 0x02]
        );
    }

    #[test]
    fn tcp_bridge_finish_flash_block_event_stays_block_event() {
        let request = [0x07u8, 0x02];
        let raw_resp = [commands::RESP_EVENT, 0x02];
        assert_eq!(
            encode_tcp_bridge_response(&request, &raw_resp, &Dialect::NEW),
            vec![2, 0x02]
        );
    }

    #[test]
    fn tcp_bridge_finish_flash_block_bare_event_uses_request_block_id() {
        let request = [0x07u8, 0x02];
        let raw_resp = [commands::RESP_EVENT];
        assert_eq!(
            encode_tcp_bridge_response(&request, &raw_resp, &Dialect::NEW),
            vec![2, 0x02]
        );
    }

    #[test]
    fn tcp_bridge_preset_complete_stays_event_frame() {
        let request = commands::set_config(0, commands::PRESET_CHANGE_RELOAD_SAME_SLOT);
        let raw_resp = [commands::RESP_PRESET_COMPLETE];
        assert_eq!(
            encode_tcp_bridge_response(&request, &raw_resp, &Dialect::NEW),
            vec![2, commands::RESP_PRESET_COMPLETE]
        );
    }

    #[test]
    fn tcp_bridge_read_flash_keeps_command_response_shape() {
        let request = commands::read_flash(0xff, 0xa3, 1);
        let raw_resp = [commands::CMD_READ_FLASH, 0xff, 0xa3, 0x03];
        assert_eq!(
            encode_tcp_bridge_response(&request, &raw_resp, &Dialect::NEW),
            vec![5, commands::CMD_READ_FLASH, 0xff, 0xa3, 0x03]
        );
    }

    #[test]
    fn tcp_bridge_error_becomes_single_byte_error_frame() {
        let request = commands::write_flash(0xff, 0xc8, &[0x12, 0x34, 0x56, 0x78]);
        let raw_resp = [commands::RESP_ERROR, 0x71];
        assert_eq!(
            encode_tcp_bridge_response(&request, &raw_resp, &Dialect::NEW),
            vec![0]
        );
    }

    #[test]
    fn tcp_bridge_set_config_without_reset_becomes_ok_frame() {
        let request = commands::set_config(0, commands::PRESET_CHANGE_WITHOUT_RESET);
        let raw_resp = [commands::RESP_OK];
        assert_eq!(
            encode_tcp_bridge_response(&request, &raw_resp, &Dialect::NEW),
            vec![1]
        );
    }
}

const PEQ_NVS_NAMESPACE: &str = "peqshad";

fn measurement_nvs_key(serial: u32) -> String {
    format!("m{serial:08x}")
}

/// The preset, then an address and a bypass switch per band.
fn encode_measurement(saved: &SavedPeqState) -> Vec<u8> {
    let mut blob = vec![saved.preset];
    for &(addr, bypass) in &saved.bands {
        blob.extend(addr.to_le_bytes());
        blob.push(bypass.into());
    }
    blob
}

fn decode_measurement(blob: &[u8]) -> Option<SavedPeqState> {
    let (&preset, bands) = blob.split_first()?;
    if bands.is_empty() || bands.len() % 3 != 0 {
        return None;
    }
    let bands = bands
        .chunks_exact(3)
        .map(|band| (u16::from_le_bytes([band[0], band[1]]), band[2] != 0))
        .collect();
    Some(SavedPeqState { preset, bands })
}
