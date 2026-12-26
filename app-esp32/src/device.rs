//! Lightweight MiniDSP device client for ESP32.
//!
//! Wraps the USB HID bus and protocol crate into a device-level API.
//! All methods are blocking and thread-safe (via Arc<UsbHidBus>).

use crate::usb_hid::{UsbHidBus, UsbHidError};
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use log::{debug, info, warn};
use minidsp_protocol::commands::{self, HardwareId, Response};
use minidsp_protocol::default_preset::{default_preset_image_for_dsp, DefaultPresetImage};
use minidsp_protocol::device::probe;
use minidsp_protocol::device::DeviceProfile;
use minidsp_protocol::dialect::{Dialect, ValueFormat};
use minidsp_protocol::eeprom;
use minidsp_protocol::shadow::{
    build_peq_shadow, coefficient_span_contains, parse_raw_bypass_filter, parse_raw_dsp_write_addr,
    parse_raw_linked_selector_write, parse_raw_selector_write, parse_raw_write_biquad,
    sanitize_shadow_preferred_scalar, PeqShadow,
};
use minidsp_protocol::snapshot::{
    default_preset_shadow, CachedPeqShadow, PresetShadowState, RECOVERY_MODIFICATION_TOKEN,
};
use minidsp_protocol::source::Source;
use minidsp_protocol::status::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct SavedPeqState {
    preset: u8,
    bands: Vec<(u16, bool)>,
}

static MEASUREMENTS: Mutex<BTreeMap<u32, SavedPeqState>> = Mutex::new(BTreeMap::new());

/// Units whose stored measurement was read since the start. After that,
/// `MEASUREMENTS` is newer than the stored copy.
static MEASUREMENTS_LOADED: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PendingRestore {
    pub(crate) volume_db: Option<f32>,
    pub(crate) source: Option<u8>,
    pub(crate) mute: Option<bool>,
}

static PENDING_RESTORES: Mutex<BTreeMap<u32, PendingRestore>> = Mutex::new(BTreeMap::new());

pub(crate) fn restore_on_reattach(serial: u32, restore: PendingRestore) {
    let mut pending = PENDING_RESTORES.lock().unwrap_or_else(|e| e.into_inner());
    let entry = pending.entry(serial).or_default();
    entry.volume_db = restore.volume_db.or(entry.volume_db);
    entry.source = restore.source.or(entry.source);
    entry.mute = restore.mute.or(entry.mute);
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
    operation_lock: Mutex<()>,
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
    volatile_scalars: Mutex<HashMap<u16, Option<u32>>>,
    preset_switch: Mutex<()>,
    status_order: Mutex<()>,
    status_read_at: Mutex<Instant>,
    raw_command_at: Mutex<Instant>,
    seen_preset_reloads: AtomicU32,
    preset_shadows: Mutex<HashMap<u8, PresetShadowState>>,
    active_preset: Mutex<Option<u8>>,
    trusted_snapshot_presets: Mutex<HashSet<u8>>,
    invalidated_snapshot_presets: Mutex<HashSet<u8>>,
}

/// Timeout for slow commands that write to flash (preset copy, set_config).
const SLOW_COMMAND_TIMEOUT: Duration = Duration::from_secs(35);
/// FIR load end can legitimately take longer than normal flash-style commands.
const FIR_LOAD_END_TIMEOUT: Duration = Duration::from_secs(60);
const GAIN_VERIFY_TOLERANCE_DB: f32 = 0.2;
const MASTER_STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_STATUS_INTERVAL: Duration = Duration::from_secs(1);
const RAW_COMMAND_QUIET: Duration = Duration::from_secs(2);
const RESET_OPERATION_WAIT: Duration = Duration::from_secs(1);
const IDENTITY_ATTEMPTS: u32 = 5;
const IDENTITY_RETRY_DELAY: Duration = Duration::from_millis(200);
const FLASH_BLOCK_PRESET_VALUES: u8 = 0x01;
const FLASH_BLOCK_PRESET_BYPASS: u8 = 0x02;

fn raw_bridge_timeout_for_payload(payload: &[u8]) -> Duration {
    match payload.first().copied() {
        Some(
            commands::CMD_COPY_PRESET
            | commands::CMD_RESET
            | commands::CMD_ENTER_BOOTLOADER
            | commands::CMD_WRITE_FLASH_BLOCK
            | commands::CMD_FINISH_FLASH_BLOCK,
        ) => SLOW_COMMAND_TIMEOUT,
        _ => Duration::from_secs(5),
    }
}

fn build_preset_values_block(params: &[u8]) -> Vec<u8> {
    let total_len = params.len() + 7;
    let size = (total_len as u32).to_be_bytes();
    let mut block = vec![
        (size[1] & 0xF0) | 0x04,
        size[2],
        size[3],
        0x13,
        0x0F,
        0x00,
        0x00,
    ];
    block.extend_from_slice(params);
    block
}

fn build_preset_bypass_block(bypass: &[u8]) -> Vec<u8> {
    let total_len = bypass.len() + 3;
    let size = (total_len as u32).to_be_bytes();
    let mut block = vec![0x05, size[2], size[3]];
    block.extend_from_slice(bypass);
    block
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

fn require_finite(values: &[f32], what: &str) -> Result<(), UsbHidError> {
    match values.iter().find(|value| !value.is_finite()) {
        None => Ok(()),
        Some(value) => Err(UsbHidError::Protocol(format!(
            "{what} must be a finite number, not {value}"
        ))),
    }
}

fn linked_write(payload: &[u8]) -> Option<(Vec<u16>, u32)> {
    let [commands::CMD_WRITE_BIQUAD, ctrl, _, _, rest @ ..] = payload else {
        return None;
    };
    let count = usize::from(ctrl.checked_sub(0x80)?);
    let links = rest.get(..count * 2)?;
    let word = rest.get(count.max(1) * 2..count.max(1) * 2 + 4)?;
    Some((
        links
            .chunks_exact(2)
            .map(|addr| u16::from_be_bytes([addr[0], addr[1]]))
            .collect(),
        u32::from_le_bytes(word.try_into().ok()?),
    ))
}

fn restore_saved_scalars(scalars: &mut HashMap<u16, u32>, volatile: &HashMap<u16, Option<u32>>) {
    for (&addr, saved) in volatile {
        match saved {
            Some(raw) => scalars.insert(addr, *raw),
            None => scalars.remove(&addr),
        };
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
    const BM_NUM_CHANNELS: u8 = 8;

    pub(crate) fn assert_connection_current(&self) -> Result<(), UsbHidError> {
        if self.bus.connection_epoch() != self.connection_epoch || !self.bus.is_connected() {
            self.invalidate_config_readback_knowledge();
            self.invalidate_snapshot_trust(None);
            return Err(UsbHidError::Disconnected);
        }
        Ok(())
    }

    pub(crate) fn snapshot_token(&self) -> Result<String, UsbHidError> {
        self.assert_connection_current()?;
        let generation = *self
            .snapshot_generation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(format!(
            "{}:{:08x}:{generation:016x}",
            self.snapshot_session, self.connection_epoch
        ))
    }

    pub(crate) fn invalidate_snapshot_context(&self) {
        let mut generation = self
            .snapshot_generation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
        self.sync_device_reloads();
        self.assert_connection_current()?;
        result
    }

    fn command_with_timeout(
        &self,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, UsbHidError> {
        self.assert_connection_current()?;
        let result =
            self.bus
                .command_with_timeout_at_epoch(payload, timeout, self.connection_epoch);
        self.sync_device_reloads();
        self.assert_connection_current()?;
        result
    }

    fn command_keeping_session(
        &self,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, UsbHidError> {
        self.assert_connection_current()?;
        let result =
            self.bus
                .command_keeping_session_at_epoch(payload, timeout, self.connection_epoch);
        self.sync_device_reloads();
        self.assert_connection_current()?;
        result
    }

    fn sync_device_reloads(&self) {
        let reloads = self.bus.preset_reloads();
        if self.seen_preset_reloads.swap(reloads, Ordering::SeqCst) != reloads {
            self.invalidate_snapshot_context();
            self.forget_volatile_scalars();
            self.invalidate_config_readback_knowledge();
        }
    }

    fn hold_preset(&self) -> MutexGuard<'_, ()> {
        self.preset_switch.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn note_scalar_write(&self, addr: u16, raw: u32, saved: bool) {
        let previous = self
            .scalar_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr, raw);
        let mut volatile = self
            .volatile_scalars
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if saved {
            volatile.remove(&addr);
        } else {
            volatile.entry(addr).or_insert(previous);
        }
        drop(volatile);
        self.known_scalar
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr);
    }

    fn forget_volatile_scalars(&self) {
        let volatile = std::mem::take(
            &mut *self
                .volatile_scalars
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        restore_saved_scalars(
            &mut self.scalar_shadow.lock().unwrap_or_else(|e| e.into_inner()),
            &volatile,
        );
        let mut known = self.known_scalar.lock().unwrap_or_else(|e| e.into_inner());
        for addr in volatile.keys() {
            known.remove(addr);
        }
    }

    fn expect_write_ok_with_timeout(
        &self,
        payload: &[u8],
        timeout: Duration,
        context: &str,
    ) -> Result<(), UsbHidError> {
        let field_write = self.invalidate_before_state_transition(payload);
        let result = self
            .command_with_timeout(payload, timeout)
            .and_then(|resp| self.expect_ack(payload, &resp, context));
        self.after_write_attempt(field_write, result)
    }

    fn expect_write_ok(&self, payload: &[u8], context: &str) -> Result<(), UsbHidError> {
        let field_write = self.invalidate_before_state_transition(payload);
        let result = self
            .command(payload)
            .and_then(|resp| self.expect_ack(payload, &resp, context));
        self.after_write_attempt(field_write, result)
    }

    fn expect_ack(&self, payload: &[u8], resp: &[u8], context: &str) -> Result<(), UsbHidError> {
        match commands::parse_response_for_request(payload, resp, self.dialect()) {
            Response::Ack | Response::PresetComplete | Response::ResetComplete => Ok(()),
            Response::Error(data) => Err(UsbHidError::Protocol(format!(
                "{context}: device error {data:02x?}"
            ))),
            other => Err(UsbHidError::Protocol(format!(
                "{context}: unexpected response {other:?}"
            ))),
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

    fn revoke_active_snapshot_trust(&self) {
        self.invalidate_snapshot_trust(
            *self.active_preset.lock().unwrap_or_else(|e| e.into_inner()),
        );
    }

    fn expect_write_ok_slow(&self, payload: &[u8], context: &str) -> Result<(), UsbHidError> {
        self.expect_write_ok_with_timeout(payload, SLOW_COMMAND_TIMEOUT, context)
    }

    fn send_reboot_command(&self, payload: &[u8], context: &str) -> Result<(), UsbHidError> {
        const SEND_TIMEOUT: Duration = Duration::from_secs(2);

        self.invalidate_before_state_transition(payload);
        match self.command_with_timeout(payload, SEND_TIMEOUT) {
            Ok(resp) => {
                match commands::parse_response_for_request(payload, &resp, self.dialect()) {
                    Response::Ack | Response::ResetComplete => Ok(()),
                    Response::Error(data) => Err(UsbHidError::Protocol(format!(
                        "{context}: device error {data:02x?}"
                    ))),
                    other => Err(UsbHidError::Protocol(format!(
                        "{context}: unexpected response {other:?}"
                    ))),
                }
            }
            Err(UsbHidError::Timeout)
            | Err(UsbHidError::Disconnected)
            | Err(UsbHidError::Transfer(_)) => {
                debug!(
                    "{context}: device dropped transport during reboot, waiting for physical USB disconnect"
                );
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    pub fn probe_with_timeout(bus: Arc<UsbHidBus>, timeout: Duration) -> Result<Self, UsbHidError> {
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
        let state = DeviceState {
            bus,
            connection_epoch,
            snapshot_session,
            snapshot_generation: Mutex::new(0),
            profile,
            hw_id,
            dsp_version,
            serial,
            operation_lock: Mutex::new(()),
            nvs: OnceLock::new(),
            peq_shadow: Mutex::new(peq_shadow),
            known_peq_coeff: Mutex::new(HashSet::new()),
            known_peq_bypass: Mutex::new(HashSet::new()),
            selector_shadow: Mutex::new(HashMap::new()),
            scalar_shadow: Mutex::new(HashMap::new()),
            known_scalar: Mutex::new(HashSet::new()),
            known_selector: Mutex::new(HashSet::new()),
            fir_shadow: Mutex::new(HashMap::new()),
            volatile_scalars: Mutex::new(HashMap::new()),
            preset_switch: Mutex::new(()),
            status_order: Mutex::new(()),
            status_read_at: Mutex::new(Instant::now()),
            raw_command_at: Mutex::new(Instant::now()),
            seen_preset_reloads,
            preset_shadows: Mutex::new(HashMap::new()),
            active_preset: Mutex::new(None),
            trusted_snapshot_presets: Mutex::new(HashSet::new()),
            invalidated_snapshot_presets: Mutex::new(HashSet::new()),
        };

        // Seed the active preset cache early so preset-scoped shadow state
        // does not get wiped the first time status is polled after boot.
        let _ = state.get_master_status();

        state.assert_connection_current()?;
        state.apply_pending_restore();
        Ok(state)
    }

    fn apply_pending_restore(&self) {
        let pending = PENDING_RESTORES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.serial);
        let Some(mut pending) = pending else {
            return;
        };
        info!("restoring master settings after a reconnect: {pending:?}");
        if pending.mute.is_some_and(|mute| self.set_mute(mute).is_ok()) {
            pending.mute = None;
        }
        if pending
            .volume_db
            .is_some_and(|db| self.set_volume_db(db).is_ok())
        {
            pending.volume_db = None;
        }
        if pending
            .source
            .is_some_and(|source| self.set_source(source).is_ok())
        {
            pending.source = None;
        }
        if pending.mute.is_some() || pending.volume_db.is_some() || pending.source.is_some() {
            warn!("restore after reconnect incomplete: {pending:?}");
            restore_on_reattach(self.serial, pending);
        }
    }

    pub fn try_begin_operation(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        match self.operation_lock.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(err)) => Some(err.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    pub fn begin_operation_with_wait(
        &self,
        timeout: std::time::Duration,
    ) -> Option<std::sync::MutexGuard<'_, ()>> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(guard) = self.try_begin_operation() {
                return Some(guard);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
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
        let peq = self
            .peq_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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
        let selector = self
            .selector_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut scalar = self
            .scalar_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        restore_saved_scalars(
            &mut scalar,
            &self
                .volatile_scalars
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let fir_blocks = self
            .fir_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        PresetShadowState {
            peq,
            selector,
            scalar,
            fir_blocks,
        }
    }

    fn invalidate_config_readback_knowledge(&self) {
        self.known_scalar
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.known_selector
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.known_peq_coeff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.known_peq_bypass
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Returns whether `payload` writes a DSP field of the active preset.
    fn invalidate_before_state_transition(&self, payload: &[u8]) -> bool {
        if commands::invalidates_snapshot_context(payload) {
            self.invalidate_snapshot_context();
        }
        // A lost ACK cannot prove the prior value survived. Remove only the
        // field being attempted; successful ACK handling below reestablishes it.
        let mut field_write = false;
        if let Some((addr, _)) = parse_raw_write_biquad(payload, self.dialect()) {
            field_write = true;
            self.known_peq_coeff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
        }
        if let Some((addr, _)) = parse_raw_bypass_filter(payload, self.dialect()) {
            field_write = true;
            self.known_peq_bypass
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
        }
        if let Some((addr, _)) = parse_raw_selector_write(payload, self.dialect())
            .or_else(|| parse_raw_linked_selector_write(payload, self.dialect()))
        {
            field_write = true;
            let linked = linked_write(payload).map(|(links, _)| links);
            let mut selector = self
                .known_selector
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut scalar = self.known_scalar.lock().unwrap_or_else(|e| e.into_inner());
            for addr in std::iter::once(addr).chain(linked.into_iter().flatten()) {
                selector.remove(&addr);
                scalar.remove(&addr);
            }
        }
        if payload.first().copied() == Some(commands::CMD_FIR_LOAD_DATA) {
            field_write = true;
        }
        if let Some(addr) = parse_raw_dsp_write_addr(payload, self.dialect()) {
            field_write = true;
            // A word-level write invalidates the cached five-word biquad even
            // when its base address is different from the written address.
            self.known_peq_coeff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|base| !coefficient_span_contains(*base, addr));
            self.known_scalar
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
            // Any control byte: a RAM-only write (0xA0) is not parsed as a
            // selector write, but it still changes the selector's value.
            self.known_selector
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
        }
        // Switching, reloading, resetting or rebooting leaves the stored presets
        // as they were, so their trust stays. A copy replaces a stored preset.
        if payload.first().copied() == Some(commands::CMD_COPY_PRESET) {
            self.invalidate_snapshot_trust(None);
        }
        if payload
            .first()
            .copied()
            .is_some_and(commands::invalidates_config_readback)
        {
            // Clear BEFORE sending: timeout/error can still follow a device-side
            // transition, including a reload of the currently selected slot.
            if payload.first().copied() != Some(commands::CMD_COPY_PRESET) {
                self.forget_volatile_scalars();
            }
            self.invalidate_config_readback_knowledge();
        }
        field_write
    }

    fn apply_active_shadow_snapshot(&self, snapshot: Option<PresetShadowState>) {
        self.invalidate_config_readback_knowledge();
        self.volatile_scalars
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        {
            let mut peq_shadow = self.peq_shadow.lock().unwrap_or_else(|e| e.into_inner());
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
            let mut selector_shadow = self
                .selector_shadow
                .lock()
                .unwrap_or_else(|e| e.into_inner());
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
            let mut scalar_shadow = self.scalar_shadow.lock().unwrap_or_else(|e| e.into_inner());
            scalar_shadow.clear();
            if let Some(snapshot) = &snapshot {
                scalar_shadow.extend(snapshot.scalar.iter().map(|(&addr, &value)| (addr, value)));
            }
        }
        {
            let mut fir_shadow = self.fir_shadow.lock().unwrap_or_else(|e| e.into_inner());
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
        let previous = {
            let mut active_preset = self.active_preset.lock().unwrap_or_else(|e| e.into_inner());
            if *active_preset == Some(preset) {
                return;
            }
            let previous = *active_preset;
            *active_preset = Some(preset);
            previous
        };

        self.invalidate_snapshot_context();
        if let Some(previous) = previous {
            self.forget_volatile_scalars();
            let snapshot = self.capture_active_shadow();
            let mut preset_shadows = self
                .preset_shadows
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let trusted = self
                .trusted_snapshot_presets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&previous);
            let snapshot = if trusted {
                preset_shadows
                    .get(&previous)
                    .cloned()
                    .map(|existing| merge_trusted_snapshot(existing, snapshot.clone()))
                    .unwrap_or(snapshot)
            } else {
                snapshot
            };
            preset_shadows.insert(previous, snapshot);
        }

        let snapshot = self
            .preset_shadows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&preset)
            .cloned();
        self.apply_active_shadow_snapshot(snapshot);
    }

    pub(crate) fn store_preset_shadow_snapshot(&self, preset: u8, snapshot: PresetShadowState) {
        self.preset_shadows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(preset, snapshot.clone());
        if *self.active_preset.lock().unwrap_or_else(|e| e.into_inner()) == Some(preset) {
            self.apply_active_shadow_snapshot(Some(snapshot));
        }
    }

    pub(crate) fn invalidate_snapshot_trust(&self, slot: Option<u8>) {
        let mut trusted = self
            .trusted_snapshot_presets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut invalidated = self
            .invalidated_snapshot_presets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for preset in 0..self.profile.presets {
            if slot.is_none_or(|slot| slot == preset) {
                trusted.remove(&preset);
                invalidated.insert(preset);
            }
        }
    }

    pub(crate) fn invalidated_snapshot_slots(&self) -> HashSet<u8> {
        self.invalidated_snapshot_presets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn mark_snapshot_trusted(&self, preset: u8) {
        self.invalidated_snapshot_presets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&preset);
        self.trusted_snapshot_presets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(preset);
    }

    pub(crate) fn trusted_snapshot_slots(&self) -> HashSet<u8> {
        self.trusted_snapshot_presets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn export_shadow_snapshots(&self) -> HashMap<u8, PresetShadowState> {
        let active_preset = *self.active_preset.lock().unwrap_or_else(|e| e.into_inner());
        let mut presets = self
            .preset_shadows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(active_preset) = active_preset {
            let captured = self.capture_active_shadow();
            let trusted = self
                .trusted_snapshot_presets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&active_preset);
            let snapshot = if trusted {
                presets
                    .remove(&active_preset)
                    .map(|existing| merge_trusted_snapshot(existing, captured.clone()))
                    .unwrap_or(captured)
            } else {
                captured
            };
            presets.insert(active_preset, snapshot);
        }
        presets
    }

    fn prefers_scalar_shadow_for_addr(&self, addr: u16) -> bool {
        if !self.profile.has_unreliable_selector_readback {
            return false;
        }
        let Some(table) = self.profile.dsp_table else {
            return false;
        };
        if table
            .inputs
            .iter()
            .filter_map(|input| input.gain)
            .any(|gain| gain == addr)
        {
            return true;
        }

        if table.outputs.iter().any(|output| {
            output.gain == addr
                || output.delay == Some(addr)
                || output.compressor.is_some_and(|comp| {
                    [
                        comp.threshold,
                        comp.gain,
                        comp.ratio,
                        comp.knee,
                        comp.attack,
                        comp.release,
                    ]
                    .contains(&addr)
                })
        }) {
            return true;
        }

        let routing_span = table.routing.rows as u16 * table.routing.cols as u16;
        addr >= table.routing.gain_base && addr < table.routing.gain_base + routing_span
    }

    // -- Master status --

    pub fn get_master_status(&self) -> Result<eeprom::MasterStatusRaw, UsbHidError> {
        const MASTER_STATUS_RETRIES: usize = 6;
        const MASTER_STATUS_RETRY_DELAY: Duration = Duration::from_millis(100);

        let mut last_err = None;
        for attempt in 0..MASTER_STATUS_RETRIES {
            match self.read_master_status_once(false) {
                Ok(status) => return Ok(status),
                Err(UsbHidError::Protocol(err)) => {
                    last_err = Some(err);
                    if attempt + 1 < MASTER_STATUS_RETRIES {
                        std::thread::sleep(MASTER_STATUS_RETRY_DELAY);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        Err(UsbHidError::Protocol(
            last_err.unwrap_or_else(|| "master status retry exhausted".into()),
        ))
    }

    fn read_master_status_once(
        &self,
        keep_session: bool,
    ) -> Result<eeprom::MasterStatusRaw, UsbHidError> {
        let _order = self.status_order.lock().unwrap_or_else(|e| e.into_inner());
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
                *self
                    .status_read_at
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Instant::now();
                Ok(master)
            }
            other => Err(UsbHidError::Protocol(format!("master status: {other:?}"))),
        }
    }

    pub fn poll_active_preset(&self) {
        let elapsed = |at: &Mutex<Instant>| at.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
        if elapsed(&self.status_read_at) < IDLE_STATUS_INTERVAL
            || elapsed(&self.raw_command_at) < RAW_COMMAND_QUIET
        {
            return;
        }
        if self.try_begin_operation().is_none() {
            return;
        }
        let Ok(_bank) = self.preset_switch.try_lock() else {
            return;
        };
        if let Err(err) = self.read_master_status_once(false) {
            debug!("idle status read failed: {err}");
        }
    }

    pub fn get_status_summary(&self) -> Result<StatusSummary, UsbHidError> {
        let ms = self.get_master_status()?;
        let source_name = self
            .profile
            .sources
            .source_for_index(ms.source)
            .map(|s| s.pascal_case().to_string())
            .unwrap_or_else(|| format!("Source{}", ms.source));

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

    pub fn read_device_config(&self) -> Result<DeviceConfig, UsbHidError> {
        self.assert_connection_current()?;
        let table = self
            .profile
            .dsp_table
            .ok_or_else(|| UsbHidError::Protocol("config read unsupported".into()))?;

        let mut readback = ConfigReadback::default();
        let master_raw = self.get_master_status()?;
        let preset_reloads = self.bus.preset_reloads();
        let snapshot_token = self.snapshot_token()?;
        let source_name = self
            .profile
            .sources
            .source_for_index(master_raw.source)
            .map(|s| s.pascal_case().to_string())
            .unwrap_or_else(|| format!("Unknown({})", master_raw.source));
        for field in ["preset", "source", "volume", "mute"] {
            readback.record(
                format!("master_status.{field}"),
                ConfigReadbackSource::Device,
                None,
            );
        }
        let dirac = if self.profile.has_dirac {
            match self.read_flash_data(0xFF, 0xE0, 1) {
                Ok(data) => {
                    readback.record(
                        "master_status.dirac",
                        if data.is_empty() {
                            ConfigReadbackSource::Default
                        } else {
                            ConfigReadbackSource::Device
                        },
                        if data.is_empty() {
                            Some("empty Dirac state readback".into())
                        } else {
                            None
                        },
                    );
                    Some(data.first().copied().unwrap_or(1) == 0)
                }
                Err(error) => {
                    readback.record(
                        "master_status.dirac",
                        ConfigReadbackSource::Unavailable,
                        Some(error.to_string()),
                    );
                    None
                }
            }
        } else {
            None
        };

        let mut inputs = Vec::new();
        for (ch_idx, input) in table.inputs.iter().enumerate() {
            let prefix = format!("inputs.{ch_idx}");
            let mut peq = Vec::new();
            for (band_idx, band) in input.peq.iter().enumerate() {
                let coeffs = self.config_peq_coeff(
                    &mut readback,
                    format!("{prefix}.peq.{band_idx}.coeff"),
                    band.addr,
                );
                let bypass = self.config_peq_bypass(
                    &mut readback,
                    format!("{prefix}.peq.{band_idx}.bypass"),
                    band.addr,
                );
                if let Ok(coeffs) = coeffs {
                    peq.push(PeqBandConfig {
                        index: band_idx as u8,
                        coeff: BiquadCoeffs::from_array(&coeffs),
                        bypass,
                    });
                }
            }

            let gain = input.gain.and_then(|addr| {
                self.config_gain_value(&mut readback, format!("{prefix}.gain"), addr)
            });
            let mute = input.mute.and_then(|addr| {
                self.config_value(
                    &mut readback,
                    format!("{prefix}.mute"),
                    self.config_selector_evidence(addr, false)
                        .map(|(v, s)| (Some(v), s)),
                    None,
                )
            });
            let mut routing_entries = Vec::new();
            let matrix = table.routing;
            if ch_idx < matrix.rows as usize {
                for output in 0..matrix.cols {
                    let flat_idx = ch_idx as u16 * matrix.cols as u16 + output as u16;
                    let status_addr = matrix.status_base + flat_idx;
                    let gain_addr = matrix.gain_base + flat_idx;
                    let route = format!("{prefix}.routing.{output}");
                    let enabled = self.config_value(
                        &mut readback,
                        format!("{route}.enabled"),
                        self.config_routing_evidence(status_addr),
                        false,
                    );
                    let gain_db = self
                        .config_gain_value(&mut readback, format!("{route}.gain_db"), gain_addr)
                        .unwrap_or(0.0);
                    let polarity_inverted = matrix.polarity_base.and_then(|base| {
                        self.config_value(
                            &mut readback,
                            format!("{route}.polarity_inverted"),
                            self.read_channel_invert(base + flat_idx)
                                .map(|v| (Some(v), ConfigReadbackSource::Device)),
                            None,
                        )
                    });
                    routing_entries.push(RoutingConfig {
                        output,
                        enabled,
                        gain_db,
                        polarity_inverted,
                    });
                }
            }

            inputs.push(InputChannelConfig {
                index: ch_idx as u8,
                peq,
                gain,
                mute,
                routing: routing_entries,
            });
        }

        let mut outputs = Vec::new();
        for (ch_idx, output) in table.outputs.iter().enumerate() {
            let prefix = format!("outputs.{ch_idx}");
            let mut peq = Vec::new();
            for (band_idx, band) in output.peq.iter().enumerate() {
                let coeffs = self.config_peq_coeff(
                    &mut readback,
                    format!("{prefix}.peq.{band_idx}.coeff"),
                    band.addr,
                );
                let bypass = self.config_peq_bypass(
                    &mut readback,
                    format!("{prefix}.peq.{band_idx}.bypass"),
                    band.addr,
                );
                if let Ok(coeffs) = coeffs {
                    peq.push(PeqBandConfig {
                        index: band_idx as u8,
                        coeff: BiquadCoeffs::from_array(&coeffs),
                        bypass,
                    });
                }
            }

            let mut crossover = Vec::new();
            if let Some(xover) = output.crossover {
                for (group_idx, base_addr) in [(0u8, xover.lpf_addr), (1u8, xover.hpf_addr)] {
                    let mut filters = Vec::new();
                    for band_idx in 0..4u8 {
                        let addr = base_addr + band_idx as u16 * 5;
                        if let Ok(coeffs) = self.config_peq_coeff(
                            &mut readback,
                            format!("{prefix}.crossover.{group_idx}.filters.{band_idx}.coeff"),
                            addr,
                        ) {
                            filters.push(IndexedBiquadConfig {
                                index: band_idx,
                                coeff: BiquadCoeffs::from_array(&coeffs),
                            });
                        }
                    }
                    crossover.push(CrossoverGroupConfig {
                        index: group_idx,
                        filters,
                        bypass: self.config_peq_bypass(
                            &mut readback,
                            format!("{prefix}.crossover.{group_idx}.bypass"),
                            base_addr,
                        ),
                    });
                }
            }

            let fir = output.fir.map(|fir| FirConfig {
                bypass: self.config_value(
                    &mut readback,
                    format!("{prefix}.fir.bypass"),
                    self.config_selector_evidence(fir.bypass, true),
                    false,
                ),
                active_taps: self.config_value(
                    &mut readback,
                    format!("{prefix}.fir.active_taps"),
                    self.config_fir_taps(fir),
                    0,
                ),
            });

            let compressor = output.compressor.as_ref().map(|comp| CompressorConfig {
                bypass: self.config_value(
                    &mut readback,
                    format!("{prefix}.compressor.bypass"),
                    self.config_selector_evidence(comp.bypass, true),
                    false,
                ),
                threshold: self
                    .config_gain_value(
                        &mut readback,
                        format!("{prefix}.compressor.threshold"),
                        comp.threshold,
                    )
                    .unwrap_or(0.0),
                gain: self
                    .config_gain_value(
                        &mut readback,
                        format!("{prefix}.compressor.gain"),
                        comp.gain,
                    )
                    .unwrap_or(0.0),
                ratio: self
                    .config_gain_value(
                        &mut readback,
                        format!("{prefix}.compressor.ratio"),
                        comp.ratio,
                    )
                    .unwrap_or(0.0),
                knee: self
                    .config_gain_value(
                        &mut readback,
                        format!("{prefix}.compressor.knee"),
                        comp.knee,
                    )
                    .unwrap_or(0.0),
                attack: self
                    .config_gain_value(
                        &mut readback,
                        format!("{prefix}.compressor.attack"),
                        comp.attack,
                    )
                    .unwrap_or(0.0),
                release: self
                    .config_gain_value(
                        &mut readback,
                        format!("{prefix}.compressor.release"),
                        comp.release,
                    )
                    .unwrap_or(0.0),
            });

            let delay = if let Some(delay_addr) = output.delay {
                self.config_value(
                    &mut readback,
                    format!("{prefix}.delay"),
                    self.config_delay_evidence(delay_addr),
                    0.0,
                )
            } else {
                readback.record(
                    format!("{prefix}.delay"),
                    ConfigReadbackSource::Default,
                    None,
                );
                0.0
            };

            outputs.push(OutputChannelConfig {
                index: ch_idx as u8,
                gain: self
                    .config_gain_value(&mut readback, format!("{prefix}.gain"), output.gain)
                    .unwrap_or(0.0),
                mute: self.config_value(
                    &mut readback,
                    format!("{prefix}.mute"),
                    self.config_selector_evidence(output.mute, false),
                    false,
                ),
                delay,
                peq,
                crossover,
                fir,
                compressor,
            });
        }

        if self.assert_connection_current().is_err() || self.bus.preset_reloads() != preset_reloads
        {
            readback.invalidate("device reconnected or reloaded its preset during config readback");
        } else if self.snapshot_token()? != snapshot_token {
            readback.invalidate("the active preset changed during config readback");
        } else {
            readback.snapshot_token = Some(snapshot_token);
        }
        Ok(DeviceConfig {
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
        })
    }

    fn config_value<T>(
        &self,
        report: &mut ConfigReadback,
        path: String,
        result: Result<(T, ConfigReadbackSource), UsbHidError>,
        fallback: T,
    ) -> T {
        match result {
            Ok((value, source)) => {
                report.record(path, source, None);
                value
            }
            Err(error) => {
                report.record(path, ConfigReadbackSource::Default, Some(error.to_string()));
                fallback
            }
        }
    }

    fn config_peq_coeff(
        &self,
        report: &mut ConfigReadback,
        path: String,
        addr: u16,
    ) -> Result<[f32; 5], UsbHidError> {
        let mut error = None;
        if !self.profile.has_unreliable_selector_readback {
            match self.read_floats(addr, 5) {
                Ok(v) if v.len() >= 5 && v[..5] != [0.0; 5] => {
                    report.record(
                        path,
                        ConfigReadbackSource::Device,
                        if v[..5].iter().all(|v| v.is_finite()) {
                            None
                        } else {
                            Some("nonfinite biquad readback".into())
                        },
                    );
                    return Ok([v[0], v[1], v[2], v[3], v[4]]);
                }
                Ok(_) => error = Some("empty, short or all-zero biquad readback".into()),
                Err(e) => error = Some(e.to_string()),
            }
        }
        let shadow = match self.peq_shadow.lock() {
            Ok(shadow) => shadow,
            Err(_) => {
                report.record(
                    path,
                    ConfigReadbackSource::Unavailable,
                    Some("peq shadow poisoned".into()),
                );
                return Err(UsbHidError::Protocol("peq shadow poisoned".into()));
            }
        };
        let value = shadow
            .get(&addr)
            .map(|s| s.coeffs)
            .unwrap_or(minidsp_protocol::biquad::BYPASS);
        let known = self
            .known_peq_coeff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&addr);
        if !value.iter().all(|v| v.is_finite()) {
            error = Some(match error {
                Some(previous) => format!("{previous}; nonfinite shadow biquad"),
                None => "nonfinite shadow biquad".into(),
            });
        }
        report.record(
            path,
            if known {
                ConfigReadbackSource::Shadow
            } else {
                ConfigReadbackSource::Default
            },
            error,
        );
        Ok(value)
    }

    fn config_peq_bypass(&self, report: &mut ConfigReadback, path: String, addr: u16) -> bool {
        let value = self.read_peq_bypass(addr);
        let known = value.is_some()
            && self
                .known_peq_bypass
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&addr);
        report.record(
            path,
            if known {
                ConfigReadbackSource::Shadow
            } else {
                ConfigReadbackSource::Default
            },
            None,
        );
        value.unwrap_or(false)
    }

    fn shadow_source(&self, addr: u16, selector: bool) -> ConfigReadbackSource {
        let known = if selector {
            &self.known_selector
        } else {
            &self.known_scalar
        };
        if known
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&addr)
        {
            ConfigReadbackSource::Shadow
        } else {
            ConfigReadbackSource::Default
        }
    }

    fn config_gain_value(
        &self,
        report: &mut ConfigReadback,
        path: String,
        addr: u16,
    ) -> Option<f32> {
        match self.config_gain_evidence(addr) {
            Ok((value, source, error)) => {
                report.record(
                    path,
                    source,
                    if value.is_finite() {
                        error
                    } else {
                        Some("nonfinite gain readback".into())
                    },
                );
                Some(value)
            }
            Err(error) => {
                report.record(path, ConfigReadbackSource::Default, Some(error.to_string()));
                None
            }
        }
    }

    fn config_gain_evidence(
        &self,
        addr: u16,
    ) -> Result<(f32, ConfigReadbackSource, Option<String>), UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::Float32
            && self.prefers_scalar_shadow_for_addr(addr)
        {
            if let Some(raw) = self
                .scalar_shadow
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&addr)
                .copied()
            {
                return Ok((f32::from_bits(raw), self.shadow_source(addr, false), None));
            }
            let raw = self.read_param_word(addr)?;
            if let Some(value) = sanitize_shadow_preferred_scalar(raw) {
                return Ok((
                    value,
                    ConfigReadbackSource::Default,
                    Some("placeholder or invalid scalar readback was replaced by zero".into()),
                ));
            }
            return Ok((f32::from_bits(raw), ConfigReadbackSource::Device, None));
        }
        self.read_config_gain_db(addr)
            .map(|v| (v, ConfigReadbackSource::Device, None))
    }

    fn config_selector_evidence(
        &self,
        addr: u16,
        bypass: bool,
    ) -> Result<(bool, ConfigReadbackSource), UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            return self
                .read_config_mute(addr)
                .map(|v| (v, ConfigReadbackSource::Device));
        }
        let raw = self.read_param_word(addr)? as u16;
        let shadow = self.selector_shadow_value(addr);
        Ok(config_selector_value(
            raw,
            shadow,
            self.shadow_source(addr, true),
            self.profile.has_unreliable_selector_readback,
            bypass,
        ))
    }

    /// A 2x4 HD doesn't report how many taps are in use.
    fn config_fir_taps(
        &self,
        fir: minidsp_protocol::device::dsp::FirFilter,
    ) -> Result<(u16, ConfigReadbackSource), UsbHidError> {
        if self.profile.has_unreliable_selector_readback {
            return Ok((
                self.selector_shadow_value(fir.taps_count).unwrap_or(0),
                self.shadow_source(fir.taps_count, true),
            ));
        }
        let taps = self.read_param_word(fir.taps_count)?;
        u16::try_from(taps)
            .ok()
            .filter(|taps| *taps <= fir.max_taps)
            .map(|taps| (taps, ConfigReadbackSource::Device))
            .ok_or_else(|| UsbHidError::Protocol(format!("implausible FIR tap count {taps}")))
    }

    fn config_routing_evidence(
        &self,
        addr: u16,
    ) -> Result<(bool, ConfigReadbackSource), UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::Float32 {
            if let Some(value) = self.selector_shadow_value(addr) {
                return Ok((value == 2, self.shadow_source(addr, true)));
            }
        }
        self.read_param_word(addr).map(|v| {
            (
                v != 0,
                if v == 1 && self.profile.has_unreliable_selector_readback {
                    ConfigReadbackSource::Default
                } else {
                    ConfigReadbackSource::Device
                },
            )
        })
    }

    fn config_delay_evidence(&self, addr: u16) -> Result<(f32, ConfigReadbackSource), UsbHidError> {
        if self.profile.dialect.value_format == ValueFormat::Float32
            && self.prefers_scalar_shadow_for_addr(addr)
        {
            if let Some(raw) = self
                .scalar_shadow
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&addr)
                .copied()
            {
                return Ok((
                    std::time::Duration::from_secs_f32(
                        raw as f32 / self.profile.sample_rate as f32,
                    )
                    .as_secs_f32()
                        * 1000.0,
                    self.shadow_source(addr, false),
                ));
            }
            let raw = self.read_param_word(addr)?;
            if raw <= 2 {
                return Ok((0.0, ConfigReadbackSource::Default));
            }
            return Ok((
                std::time::Duration::from_secs_f32(raw as f32 / self.profile.sample_rate as f32)
                    .as_secs_f32()
                    * 1000.0,
                ConfigReadbackSource::Device,
            ));
        }
        self.read_config_delay(addr)
            .map(|v| (v.as_secs_f32() * 1000.0, ConfigReadbackSource::Device))
    }

    /// Read float values from DSP memory starting at `addr`.
    fn read_floats(&self, addr: u16, count: u8) -> Result<Vec<f32>, UsbHidError> {
        let req = commands::read_floats(addr, count, self.dialect());
        let resp = self.command(&req)?;
        match commands::parse_response_for_request(&req, &resp, self.dialect()) {
            Response::Floats(values) => Ok(values),
            other => Err(UsbHidError::Protocol(format!("read_floats: {other:?}"))),
        }
    }

    pub fn read_dsp_floats(&self, addr: u16, count: u8) -> Result<Vec<f32>, UsbHidError> {
        self.read_floats(addr, count)
    }

    fn read_param_words(&self, addr: u16, count: u8) -> Result<Vec<u32>, UsbHidError> {
        let req = commands::read_floats(addr, count, self.dialect());
        let resp = self.command(&req)?;
        commands::parse_param_words_response_for_request(&req, &resp)
            .ok_or_else(|| UsbHidError::Protocol("typed read_floats parse failed".into()))
    }

    fn read_param_words_be(&self, addr: u16, count: u8) -> Result<Vec<u32>, UsbHidError> {
        let req = commands::read_floats(addr, count, self.dialect());
        let resp = self.command(&req)?;
        commands::parse_param_words_be_response_for_request(&req, &resp).ok_or_else(|| {
            UsbHidError::Protocol("big-endian typed read_floats parse failed".into())
        })
    }

    pub fn read_dsp_words(&self, addr: u16, count: u8) -> Result<Vec<u32>, UsbHidError> {
        self.read_param_words(addr, count)
    }

    fn read_param_word(&self, addr: u16) -> Result<u32, UsbHidError> {
        self.read_param_words(addr, 1)?
            .into_iter()
            .next()
            .ok_or_else(|| UsbHidError::Protocol("empty typed param response".into()))
    }

    fn read_param_scalar_u32(&self, addr: u16) -> Result<u32, UsbHidError> {
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => self.read_param_word(addr),
            ValueFormat::FixedPoint => self
                .read_param_words_be(addr, 1)?
                .into_iter()
                .next()
                .ok_or_else(|| UsbHidError::Protocol("empty integer param response".into())),
        }
    }

    fn read_peq_bypass(&self, addr: u16) -> Option<bool> {
        self.peq_shadow.lock().ok()?.get(&addr).map(|s| s.bypass)
    }

    fn read_config_gain_db(&self, addr: u16) -> Result<f32, UsbHidError> {
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => {
                if self.prefers_scalar_shadow_for_addr(addr) {
                    if let Some(raw) = self
                        .scalar_shadow
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&addr)
                        .copied()
                    {
                        return Ok(f32::from_bits(raw));
                    }
                }
                let raw = self.read_param_word(addr)?;
                if self.prefers_scalar_shadow_for_addr(addr) {
                    if let Some(value) = sanitize_shadow_preferred_scalar(raw) {
                        return Ok(value);
                    }
                }
                Ok(f32::from_bits(raw))
            }
            ValueFormat::FixedPoint => {
                let linear = self
                    .read_floats(addr, 1)?
                    .into_iter()
                    .next()
                    .ok_or_else(|| UsbHidError::Protocol("empty gain response".into()))?;
                Ok(20.0 * linear.max(1e-10).log10())
            }
        }
    }

    fn read_config_mute(&self, addr: u16) -> Result<bool, UsbHidError> {
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => Ok(self.read_selector_word(addr)? == 1),
            ValueFormat::FixedPoint => {
                let value = self
                    .read_floats(addr, 1)?
                    .into_iter()
                    .next()
                    .ok_or_else(|| UsbHidError::Protocol("empty mute response".into()))?;
                Ok(value == 0.0)
            }
        }
    }

    fn read_config_delay(&self, addr: u16) -> Result<std::time::Duration, UsbHidError> {
        let samples = match self.profile.dialect.value_format {
            ValueFormat::Float32 => {
                let prefers_shadow = self.prefers_scalar_shadow_for_addr(addr);
                let shadowed = self
                    .scalar_shadow
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&addr)
                    .copied()
                    .filter(|_| prefers_shadow);
                match shadowed {
                    Some(raw) => raw as f32,
                    None => {
                        let raw = self.read_param_word(addr)?;
                        if prefers_shadow && raw <= 2 {
                            0.0
                        } else {
                            raw as f32
                        }
                    }
                }
            }
            ValueFormat::FixedPoint => self
                .read_param_words_be(addr, 1)?
                .into_iter()
                .next()
                .ok_or_else(|| UsbHidError::Protocol("empty delay response".into()))?
                as f32,
        };
        Ok(std::time::Duration::from_secs_f32(
            samples / self.profile.sample_rate as f32,
        ))
    }

    fn read_config_invert(&self, addr: u16) -> Result<bool, UsbHidError> {
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => Ok(self.read_param_word(addr)? != 0),
            ValueFormat::FixedPoint => {
                let value = self
                    .read_floats(addr, 1)?
                    .into_iter()
                    .next()
                    .ok_or_else(|| UsbHidError::Protocol("empty invert response".into()))?;
                Ok(value < 0.0)
            }
        }
    }

    pub fn read_channel_invert(&self, addr: u16) -> Result<bool, UsbHidError> {
        self.read_config_invert(addr)
    }

    fn read_selector_word(&self, addr: u16) -> Result<u16, UsbHidError> {
        let raw = self.read_param_word(addr)? as u16;
        if raw == 1 {
            if let Some(&shadow) = self
                .selector_shadow
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&addr)
            {
                if shadow != 1 {
                    return Ok(shadow);
                }
            }
        }
        Ok(raw)
    }

    fn selector_shadow_value(&self, addr: u16) -> Option<u16> {
        self.selector_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&addr)
            .copied()
    }

    /// Read meter values from an array of DSP addresses and convert to dB.
    /// Batches contiguous addresses into single CMD_READ_FLOATS calls (max 14 per call).
    fn read_meters(&self, addrs: &[u16]) -> Result<Vec<f32>, UsbHidError> {
        if addrs.is_empty() {
            return Ok(vec![]);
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
                if !v.is_finite() || v <= -140.0 || v.abs() < 1e-10 {
                    -140.0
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

    pub fn set_mute(&self, muted: bool) -> Result<(), UsbHidError> {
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
        // Route through the verify path so HTTP + CLI callers share the same
        // dropped-PresetComplete fallback as the TCP bridge. 2x4 HD hardware
        // occasionally skips the completion frame after a preset switch.
        self.set_config_with_verify(preset, commands::PRESET_CHANGE_NORMAL)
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

    pub fn copy_preset(&self) -> Result<(), UsbHidError> {
        self.refuse_copy_of_measurement()?;
        self.expect_write_ok_slow(&commands::copy_preset(true), "copy preset")?;
        // Mirror Device Console's verifyProgram check: read 0xFFA3 and bail if
        // the device reports a failed flash persist (status > 0x0D).
        let status = self.read_verify_program_status()?;
        if !eeprom::is_verify_program_ok(status) {
            return Err(UsbHidError::Protocol(format!(
                "verifyProgram failed after CopyPreset: status=0x{:02X} > 0x{:02X}",
                status,
                eeprom::VERIFY_PROGRAM_OK_MAX
            )));
        }
        self.end_replaced_measurement();
        self.persist_peq_shadow();
        Ok(())
    }

    fn default_preset_image(&self) -> Result<&'static DefaultPresetImage, UsbHidError> {
        default_preset_image_for_dsp(self.dsp_version)
            .ok_or_else(|| UsbHidError::Protocol("default preset reset not supported".into()))
    }

    fn write_flash_image_block(
        &self,
        block_id: u8,
        block: &[u8],
        context: &str,
    ) -> Result<(), UsbHidError> {
        for (chunk_idx, chunk) in block.chunks(0x20).enumerate() {
            self.expect_write_ok_slow(
                &commands::write_flash_block(block_id, chunk, chunk_idx == 0),
                context,
            )?;
        }
        self.expect_write_ok_slow(&commands::finish_flash_block(block_id), context)?;
        Ok(())
    }

    fn write_preset_defaults_locked(&self) -> Result<(), UsbHidError> {
        let image = self.default_preset_image()?;
        let active = *self.active_preset.lock().unwrap_or_else(|e| e.into_inner());
        self.invalidate_snapshot_trust(active);
        self.end_measurement_if(|preset| Some(preset) == active);
        self.persist_measurement_or_warn();
        self.write_flash_image_block(
            FLASH_BLOCK_PRESET_VALUES,
            &build_preset_values_block(image.params),
            "write default preset values",
        )?;
        self.write_flash_image_block(
            FLASH_BLOCK_PRESET_BYPASS,
            &build_preset_bypass_block(image.bypass),
            "write default preset bypass",
        )?;
        let status = self.read_verify_program_status()?;
        if !eeprom::is_verify_program_ok(status) {
            return Err(UsbHidError::Protocol(format!(
                "verifyProgram failed after default preset write: status=0x{:02X} > 0x{:02X}",
                status,
                eeprom::VERIFY_PROGRAM_OK_MAX
            )));
        }
        Ok(())
    }

    fn save_preset_token_locked(&self, preset: u8, token: [u8; 4]) -> Result<(), UsbHidError> {
        let (hi, lo) = eeprom::token_addr_for_slot(preset);
        self.expect_write_ok(
            &commands::write_flash(hi, lo, &token),
            "save modification token",
        )
    }

    pub fn supports_default_preset_reset(&self) -> bool {
        self.default_preset_image().is_ok()
    }

    pub fn reset_active_preset_to_defaults(&self) -> Result<u8, UsbHidError> {
        let _guard = self
            .begin_operation_with_wait(RESET_OPERATION_WAIT)
            .ok_or_else(|| UsbHidError::Protocol("device busy".into()))?;
        let preset = self.get_master_status()?.preset;
        self.write_preset_defaults_locked()?;
        let token = random_token_bytes()?;
        self.save_preset_token_locked(preset, token)?;
        self.set_config_with_verify(preset, commands::PRESET_CHANGE_RELOAD_SAME_SLOT)?;
        let snapshot = default_preset_shadow(self.profile(), self.default_preset_image()?);
        self.store_preset_shadow_snapshot(preset, snapshot);
        self.mark_snapshot_trusted(preset);
        self.persist_peq_shadow();
        Ok(preset)
    }

    pub fn reset_preset_to_defaults(&self, preset: u8) -> Result<(), UsbHidError> {
        let _guard = self
            .begin_operation_with_wait(RESET_OPERATION_WAIT)
            .ok_or_else(|| UsbHidError::Protocol("device busy".into()))?;
        self.set_config_with_verify(preset, commands::PRESET_CHANGE_WITHOUT_RESET)?;
        self.write_preset_defaults_locked()?;
        let token = random_token_bytes()?;
        self.save_preset_token_locked(preset, token)?;
        self.set_config_with_verify(preset, commands::PRESET_CHANGE_RELOAD_SAME_SLOT)?;
        let snapshot = default_preset_shadow(self.profile(), self.default_preset_image()?);
        self.store_preset_shadow_snapshot(preset, snapshot);
        self.mark_snapshot_trusted(preset);
        self.persist_peq_shadow();
        Ok(())
    }

    pub fn initialize_all_presets_to_defaults(&self, reboot: bool) -> Result<(), UsbHidError> {
        let _guard = self
            .begin_operation_with_wait(RESET_OPERATION_WAIT)
            .ok_or_else(|| UsbHidError::Protocol("device busy".into()))?;
        self.set_config_with_verify(0, commands::PRESET_CHANGE_WITHOUT_RESET)?;
        self.write_preset_defaults_locked()?;
        self.save_preset_token_locked(0, RECOVERY_MODIFICATION_TOKEN)?;
        self.set_config_with_verify(0, commands::PRESET_CHANGE_RELOAD_SAME_SLOT)?;
        self.copy_preset()?;

        let mut all_tokens = Vec::with_capacity(self.profile.presets as usize * 4);
        for _ in 0..self.profile.presets {
            all_tokens.extend_from_slice(&RECOVERY_MODIFICATION_TOKEN);
        }
        self.expect_write_ok(
            &commands::write_flash(eeprom::TOKENS_ADDR.0, eeprom::TOKENS_ADDR.1, &all_tokens),
            "write recovery modification tokens",
        )?;

        let snapshot = default_preset_shadow(self.profile(), self.default_preset_image()?);
        for preset in 0..self.profile.presets {
            self.store_preset_shadow_snapshot(preset, snapshot.clone());
            self.mark_snapshot_trusted(preset);
        }
        self.persist_peq_shadow();

        if reboot {
            self.reboot_device()?;
        }
        Ok(())
    }

    pub fn reboot_device(&self) -> Result<(), UsbHidError> {
        self.send_reboot_command(&commands::enter_bootloader(), "enter bootloader reboot")
    }

    pub fn supports_bass_management(&self) -> bool {
        self.profile
            .dsp_table
            .and_then(|table| table.bass_management)
            .is_some()
    }

    fn require_bm_table(
        &self,
    ) -> Result<&'static minidsp_protocol::device::dsp::BassManagement, UsbHidError> {
        self.profile
            .dsp_table
            .and_then(|table| table.bass_management)
            .ok_or_else(|| UsbHidError::Protocol("device does not support bass management".into()))
    }

    fn check_bm_channel(ch: u8) -> Result<(), UsbHidError> {
        if ch >= Self::BM_NUM_CHANNELS {
            return Err(UsbHidError::Protocol(format!(
                "bm channel {ch} out of range (0..{})",
                Self::BM_NUM_CHANNELS
            )));
        }
        Ok(())
    }

    pub fn read_bm_channel(&self, ch: u8) -> Result<BmChannelConfig, UsbHidError> {
        let bm = self.require_bm_table()?;
        Self::check_bm_channel(ch)?;
        let status_addr = bm.gain_status_base + ch as u16;
        let gain_addr = bm.gain_base + ch as u16;
        let muted = self.read_param_word(status_addr)? as u16 == 1;
        let gain_db = self.read_config_gain_db(gain_addr)?;
        Ok(BmChannelConfig {
            index: ch,
            muted,
            gain_db,
        })
    }

    pub fn set_bm_channel_gain(&self, ch: u8, gain_db: f32) -> Result<(), UsbHidError> {
        let bm = self.require_bm_table()?;
        Self::check_bm_channel(ch)?;
        let addr = bm.gain_base + ch as u16;
        self.set_channel_gain(addr, gain_db)
    }

    pub fn set_bm_channel_mute(&self, ch: u8, muted: bool) -> Result<(), UsbHidError> {
        let bm = self.require_bm_table()?;
        Self::check_bm_channel(ch)?;
        let addr = bm.gain_status_base + ch as u16;
        self.set_channel_mute(addr, muted)
    }

    pub fn read_bm_mixer_cell(&self, row: u8, col: u8) -> Result<BmMixerCellConfig, UsbHidError> {
        let bm = self.require_bm_table()?;
        let mixer = bm.bm_routing;
        let status_addr = mixer.status_addr(row, col).ok_or_else(|| {
            UsbHidError::Protocol(format!(
                "bm mixer cell ({row},{col}) out of range ({}x{})",
                mixer.rows, mixer.cols
            ))
        })?;
        let gain_addr = mixer.gain_addr(row, col).expect("validated by status_addr");
        let polarity_addr = mixer
            .polarity_addr(row, col)
            .expect("validated by status_addr");
        Ok(BmMixerCellConfig {
            row,
            col,
            enabled: self.read_param_word(status_addr)? as u16 == 2,
            gain_db: self.read_config_gain_db(gain_addr)?,
            polarity_inverted: self.read_param_word(polarity_addr)? as u16 != 0,
        })
    }

    pub fn set_bm_mixer_cell(
        &self,
        row: u8,
        col: u8,
        patch: BmMixerCellPatch,
    ) -> Result<(), UsbHidError> {
        let bm = self.require_bm_table()?;
        let mixer = bm.bm_routing;
        let status_addr = mixer.status_addr(row, col).ok_or_else(|| {
            UsbHidError::Protocol(format!(
                "bm mixer cell ({row},{col}) out of range ({}x{})",
                mixer.rows, mixer.cols
            ))
        })?;
        let gain_addr = mixer.gain_addr(row, col).expect("validated by status_addr");
        let polarity_addr = mixer
            .polarity_addr(row, col)
            .expect("validated by status_addr");
        if let Some(gain_db) = patch.gain_db {
            self.set_channel_gain(gain_addr, gain_db)?;
        }
        if let Some(enabled) = patch.enabled {
            self.write_dsp_selector_u32(status_addr, if enabled { 2 } else { 1 })?;
        }
        if let Some(polarity_inverted) = patch.polarity_inverted {
            self.set_invert(polarity_addr, polarity_inverted)?;
        }
        Ok(())
    }

    pub fn set_bm_channel(&self, ch: u8, patch: BmChannelPatch) -> Result<(), UsbHidError> {
        if let Some(gain_db) = patch.gain_db {
            self.set_bm_channel_gain(ch, gain_db)?;
        }
        if let Some(muted) = patch.muted {
            self.set_bm_channel_mute(ch, muted)?;
        }
        Ok(())
    }

    pub fn read_bass_management_state(&self) -> Result<BmStateConfig, UsbHidError> {
        let bm = self.require_bm_table()?;
        let mixer = bm.bm_routing;
        let mut channels = Vec::with_capacity(Self::BM_NUM_CHANNELS as usize);
        for ch in 0..Self::BM_NUM_CHANNELS {
            channels.push(self.read_bm_channel(ch)?);
        }
        let mut mixer_cells = Vec::with_capacity(mixer.cell_count() as usize);
        for row in 0..mixer.rows {
            for col in 0..mixer.cols {
                mixer_cells.push(self.read_bm_mixer_cell(row, col)?);
            }
        }
        Ok(BmStateConfig {
            channels,
            mixer: mixer_cells,
            rows: mixer.rows,
            cols: mixer.cols,
        })
    }

    pub fn read_verify_program_status(&self) -> Result<u8, UsbHidError> {
        let (hi, lo) = eeprom::VERIFY_PROGRAM_ADDR;
        let req = commands::read_flash(hi, lo, 1);
        let resp = self.command_with_timeout(&req, SLOW_COMMAND_TIMEOUT)?;
        match commands::parse_response_for_request(&req, &resp, self.dialect()) {
            Response::FlashData(data) if !data.is_empty() => Ok(data[0]),
            Response::FlashData(_) => Err(UsbHidError::Protocol(
                "verify-program read returned empty payload".into(),
            )),
            other => Err(UsbHidError::Protocol(format!(
                "verify-program ReadFlash unexpected response: {other:?}"
            ))),
        }
    }

    // -- DSP writes --

    pub fn write_biquad(&self, addr: u16, coeffs: &[f32; 5]) -> Result<(), UsbHidError> {
        require_finite(coeffs, "filter coefficients")?;
        let _bank = self.hold_preset();
        debug!("write_biquad start addr=0x{addr:04x}");
        self.expect_write_ok(
            &commands::write_biquad(addr, coeffs, self.dialect()),
            "write biquad",
        )?;
        debug!("write_biquad done addr=0x{addr:04x}");
        if let Ok(mut shadow) = self.peq_shadow.lock() {
            let entry = shadow.entry(addr).or_insert(PeqShadow {
                coeffs: minidsp_protocol::biquad::BYPASS,
                bypass: false,
            });
            entry.coeffs = *coeffs;
            self.known_peq_coeff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(addr);
        }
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
        if let Ok(mut shadow) = self.peq_shadow.lock() {
            let entry = shadow.entry(addr).or_insert(PeqShadow {
                coeffs: minidsp_protocol::biquad::BYPASS,
                bypass: false,
            });
            entry.bypass = bypass;
            self.known_peq_bypass
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(addr);
        }
        Ok(())
    }

    // -- Measurement mode --

    /// Bypass every PEQ band, remembering which bands already were bypassed.
    /// Refused while a measurement is active, and when the current switches
    /// aren't known: the 2x4 HD can't be asked for them, and guessing would
    /// activate filters the user had switched off.
    pub fn enter_measurement_mode(&self) -> Result<(), UsbHidError> {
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

        let mut bands = Vec::new();
        {
            let trusted = self.trusted_snapshot_slots().contains(&preset);
            let known = self
                .known_peq_bypass
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let peq = table
                .inputs
                .iter()
                .flat_map(|input| input.peq)
                .chain(table.outputs.iter().flat_map(|output| output.peq));
            for band in peq {
                match self.read_peq_bypass(band.addr) {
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

        MEASUREMENTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                self.serial,
                SavedPeqState {
                    preset,
                    bands: bands.clone(),
                },
            );
        if let Err(err) = self.persist_measurement() {
            self.end_measurement_if(|_| true);
            return Err(err);
        }
        for &(addr, _) in &bands {
            self.write_filter_bypass(addr, true)?;
        }
        info!("measurement mode: bypassed {} PEQ bands", bands.len());
        Ok(())
    }

    /// Put back the bypass switches saved by `enter_measurement_mode`. They
    /// stay saved until every write succeeded.
    pub fn restore_measurement_mode(&self) -> Result<(), UsbHidError> {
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
        for &(addr, bypass) in &saved.bands {
            self.write_filter_bypass(addr, bypass)?;
        }
        MEASUREMENTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.serial);
        info!("measurement mode: restored {} PEQ bands", saved.bands.len());
        Ok(())
    }

    fn saved_measurement(&self) -> Option<SavedPeqState> {
        MEASUREMENTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.serial)
            .cloned()
    }

    pub(crate) fn is_measuring(&self) -> bool {
        self.saved_measurement().is_some()
    }

    /// A switch written on purpose during a measurement keeps its new value
    /// when the measurement ends.
    fn keep_out_of_measurement(&self, addr: u16) {
        let active = *self.active_preset.lock().unwrap_or_else(|e| e.into_inner());
        let mut measurements = MEASUREMENTS.lock().unwrap_or_else(|e| e.into_inner());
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
        let active = self.get_master_status()?.preset;
        self.refuse_while_measuring(|preset| preset == active)
    }

    /// A preset copy replaced every preset but the active one.
    fn end_replaced_measurement(&self) {
        let copied = *self.active_preset.lock().unwrap_or_else(|e| e.into_inner());
        if copied.is_some() {
            self.end_measurement_if(|preset| Some(preset) != copied);
        }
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
        if !MEASUREMENTS_LOADED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.serial)
        {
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
        MEASUREMENTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.serial, saved);
    }

    pub(crate) fn end_measurement_if(&self, replaced: impl Fn(u8) -> bool) {
        let mut measurements = MEASUREMENTS.lock().unwrap_or_else(|e| e.into_inner());
        if measurements
            .get(&self.serial)
            .is_some_and(|state| replaced(state.preset))
        {
            measurements.remove(&self.serial);
        }
    }

    // -- PEQ shadow NVS persistence --
    //
    // The in-memory `peq_shadow` is re-read from the device on every boot,
    // which is fine for selector-reliable hardware. On the 2x4 HD / DSP100
    // class of devices the live readback is unreliable (see
    // `has_unreliable_selector_readback`), so losing the shadow on reboot
    // effectively loses the user's last ezBEQ load. Persisting the shadow
    // to NVS closes that gap without adding any always-on flash wear — we
    // only write on explicit commit boundaries (full-config POST,
    // measurement-mode transitions).

    /// Changes whenever the MiniDSP reloads a preset by itself.
    pub(crate) fn preset_reloads(&self) -> u32 {
        self.bus.preset_reloads()
    }

    pub(crate) fn cached_selectors(&self) -> HashMap<u16, u16> {
        self.selector_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Load the PEQ shadow from NVS, merging entries onto whatever
    /// `build_peq_shadow` seeded. Missing keys or decode failures are
    /// non-fatal — we just log and keep the in-memory default.
    pub fn load_peq_shadow_from_nvs(&self, nvs: &EspDefaultNvsPartition) {
        let _ = self.nvs.set(nvs.clone());
        self.load_measurement(nvs);
        let ns = match EspNvs::<NvsDefault>::new(nvs.clone(), PEQ_NVS_NAMESPACE, false) {
            Ok(ns) => ns,
            Err(e) => {
                warn!("peq shadow NVS open (ro) failed: {e}");
                return;
            }
        };
        let key = peq_nvs_key(self.serial);
        // Size the buffer to the blob: a fixed 8 KiB buffer plus a decoded
        // copy cost 12 KB of RAM at every reconnect.
        let len = match ns.blob_len(&key) {
            Ok(Some(len)) if len <= PEQ_SHADOW_MAX_BYTES => len,
            Ok(Some(len)) => {
                warn!("peq shadow NVS blob under key {key} is {len} bytes — ignoring");
                return;
            }
            Ok(None) => {
                debug!("peq shadow: no NVS blob under {key}");
                return;
            }
            Err(e) => {
                warn!("peq shadow NVS read failed: {e}");
                return;
            }
        };
        let mut buf = vec![0u8; len];
        match ns.get_blob(&key, &mut buf) {
            Ok(Some(blob)) => {
                // Unknown addresses are inserted too, so later reads see them.
                let mut shadow = self.peq_shadow.lock().unwrap_or_else(|e| e.into_inner());
                let active = *self.active_preset.lock().unwrap_or_else(|e| e.into_inner());
                match decode_peq_shadow_into(blob, active, &mut shadow) {
                    Some(merged) => {
                        info!("peq shadow: restored {merged} bands from NVS (key {key})")
                    }
                    None => {
                        warn!("peq shadow NVS blob under key {key} is unreadable or belongs to another preset — ignoring")
                    }
                }
            }
            Ok(None) => {
                debug!("peq shadow: no NVS blob under {key}");
            }
            Err(e) => {
                warn!("peq shadow NVS read failed: {e}");
            }
        }
    }

    /// Save the current PEQ shadow to NVS. Intended to be called at commit
    /// boundaries — on every `/config` POST tail, after measurement-mode
    /// enter/restore, etc. — not on every individual biquad write.
    pub(crate) fn persist_peq_shadow(&self) {
        self.persist_measurement_or_warn();
        let Some(nvs) = self.nvs.get() else {
            return;
        };
        let ns = match EspNvs::<NvsDefault>::new(nvs.clone(), PEQ_NVS_NAMESPACE, true) {
            Ok(ns) => ns,
            Err(e) => {
                warn!("peq shadow NVS open (rw) failed: {e}");
                return;
            }
        };
        let key = peq_nvs_key(self.serial);
        let shadow = self.peq_shadow.lock().unwrap_or_else(|e| e.into_inner());
        let active = *self.active_preset.lock().unwrap_or_else(|e| e.into_inner());
        let blob = encode_peq_shadow(&shadow, active);
        drop(shadow);
        if blob.len() > PEQ_SHADOW_MAX_BYTES {
            warn!(
                "peq shadow NVS encode too large ({} > {PEQ_SHADOW_MAX_BYTES}) — skipping persist",
                blob.len()
            );
            return;
        }
        match ns.set_blob(&key, &blob) {
            Ok(()) => debug!(
                "peq shadow: persisted {} bytes to NVS key {key}",
                blob.len()
            ),
            Err(e) => warn!("peq shadow NVS write failed: {e}"),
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
        // The 2x4 HD can take several seconds to emit `RESP_PRESET_COMPLETE`,
        // and about as long to answer the first status read after the ACK.
        const SEND_TIMEOUT: Duration = Duration::from_secs(12);
        const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
        const VERIFY_POLL_DELAY: Duration = Duration::from_millis(100);
        const POST_SET_CONFIG_SETTLE_DELAY: Duration = Duration::from_secs(1);

        if preset >= self.profile.presets {
            return Err(UsbHidError::Protocol(format!(
                "preset {} out of range (max {})",
                preset,
                self.profile.presets - 1
            )));
        }

        let _bank = self.hold_preset();
        // Fast path: already on the requested preset. A same-slot reload still
        // needs to be sent because the reset flow uses it to activate a
        // freshly-written preset image.
        if let Ok(before) = self.read_master_status_once(false) {
            if before.preset == preset && reset_mode != commands::PRESET_CHANGE_RELOAD_SAME_SLOT {
                self.update_active_preset(preset);
                return Ok(());
            }
        }

        let payload = commands::set_config(preset, reset_mode);
        self.invalidate_before_state_transition(&payload);
        match self.command_with_timeout(&payload, SEND_TIMEOUT) {
            Ok(_) => {}
            Err(UsbHidError::Timeout) => {
                debug!("set_config send timed out — verifying via master status");
            }
            Err(err) => return Err(err),
        }

        let deadline = Instant::now() + VERIFY_TIMEOUT;
        loop {
            std::thread::sleep(VERIFY_POLL_DELAY);
            self.assert_connection_current()?;
            if let Ok(status) = self.read_master_status_once(true) {
                if status.preset == preset {
                    self.update_active_preset(preset);
                    std::thread::sleep(POST_SET_CONFIG_SETTLE_DELAY);
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                return Err(UsbHidError::Protocol(format!(
                    "set_config did not persist (expected preset {preset})"
                )));
            }
        }
    }

    pub fn write_dsp(&self, addr: u16, value: f32, save: bool) -> Result<(), UsbHidError> {
        require_finite(&[value], "DSP parameter")?;
        let _bank = self.hold_preset();
        self.expect_write_ok(
            &commands::write_dsp(addr, value, save, self.dialect()),
            "write dsp",
        )?;
        if self.profile.dialect.value_format == ValueFormat::Float32 {
            self.note_scalar_write(addr, value.to_bits(), save);
        }
        Ok(())
    }

    pub fn write_dsp_verified(
        &self,
        addr: u16,
        value: f32,
        save: bool,
        context: &str,
    ) -> Result<(), UsbHidError> {
        if self.profile.dialect.value_format != ValueFormat::Float32 {
            return self.write_dsp(addr, value, save);
        }
        let before = self.read_param_word(addr)?;
        let expected = value.to_bits();
        self.write_dsp(addr, value, save)?;
        let after = self.read_param_word(addr).inspect_err(|_| {
            self.known_scalar
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
        })?;
        if after != expected {
            if self.prefers_scalar_shadow_for_addr(addr) {
                debug!(
                    "accepting shadow-backed scalar write at addr {addr} despite non-authoritative live readback (before=0x{before:08X}, expected=0x{expected:08X}, after=0x{after:08X})"
                );
                return Ok(());
            }
            self.known_scalar
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
            return Err(UsbHidError::Protocol(format!(
                "{context} at addr {addr} did not persist (before=0x{before:08X}, expected=0x{expected:08X}, after=0x{after:08X})"
            )));
        }
        Ok(())
    }

    pub(crate) fn write_dsp_int_verified(
        &self,
        addr: u16,
        value: u16,
        context: &str,
    ) -> Result<(), UsbHidError> {
        let _bank = self.hold_preset();
        self.expect_write_ok(&commands::write_dsp_int(addr, value), context)?;
        self.selector_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr, value);
        self.known_selector
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr);
        Ok(())
    }

    pub fn write_dsp_delay(&self, addr: u16, samples: u32, save: bool) -> Result<(), UsbHidError> {
        let _bank = self.hold_preset();
        self.expect_write_ok(
            &commands::write_dsp_delay(addr, samples, save, self.dialect()),
            "write dsp delay",
        )?;
        if self.profile.dialect.value_format == ValueFormat::Float32 {
            self.note_scalar_write(addr, samples.min(u16::MAX as u32), save);
        }
        Ok(())
    }

    pub fn write_dsp_selector_u32(&self, addr: u16, value: u32) -> Result<(), UsbHidError> {
        let _bank = self.hold_preset();
        self.expect_write_ok(
            &commands::write_dsp_u32_le_with_ctrl(addr, value, 0x80),
            "write dsp selector",
        )?;
        self.selector_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr, value as u16);
        self.known_selector
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr);
        Ok(())
    }

    pub fn set_status_bypass(&self, addr: u16, bypass: bool) -> Result<(), UsbHidError> {
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => self.write_dsp_selector_u32(addr, if bypass { 3 } else { 2 }),
            ValueFormat::FixedPoint => self.write_dsp(addr, if bypass { 1.0 } else { 0.0 }, true),
        }
    }

    pub fn set_invert(&self, addr: u16, inverted: bool) -> Result<(), UsbHidError> {
        let _bank = self.hold_preset();
        self.expect_write_ok(
            &commands::write_polarity(addr, inverted, self.dialect()),
            "set invert",
        )?;
        let (expected, after) = match self.profile.dialect.value_format {
            ValueFormat::Float32 => (u32::from(inverted), self.read_param_word(addr)?),
            ValueFormat::FixedPoint => (
                u32::from(inverted),
                u32::from(self.read_channel_invert(addr)?),
            ),
        };
        if after != expected {
            return Err(UsbHidError::Protocol(format!(
                "set invert at addr {addr} did not persist (expected={expected}, after={after})"
            )));
        }
        if self.profile.dialect.value_format == ValueFormat::Float32 {
            self.selector_shadow
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(addr, u16::from(inverted));
            self.known_selector
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(addr);
        }
        Ok(())
    }

    pub fn set_channel_gain(&self, addr: u16, db: f32) -> Result<(), UsbHidError> {
        require_finite(&[db], "gain")?;
        let before = self.read_config_gain_db(addr)?;
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => self.write_dsp(addr, db, false),
            ValueFormat::FixedPoint => self.write_dsp(addr, 10.0f32.powf(db / 20.0), true),
        }?;
        let after = self.read_config_gain_db(addr).inspect_err(|_| {
            self.known_scalar
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
        })?;
        if (after - db).abs() > GAIN_VERIFY_TOLERANCE_DB {
            if self.prefers_scalar_shadow_for_addr(addr) {
                debug!(
                    "accepting shadow-backed gain write at addr {addr} despite non-authoritative live readback (before={before:.6}, expected={db:.6}, after={after:.6})"
                );
                return Ok(());
            }
            self.known_scalar
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
            return Err(UsbHidError::Protocol(format!(
                "set channel gain at addr {addr} did not persist (before={before:.6}, expected={db:.6}, after={after:.6})"
            )));
        }
        Ok(())
    }

    pub fn set_channel_gain_persisted(&self, addr: u16, db: f32) -> Result<(), UsbHidError> {
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => self.write_dsp_verified(addr, db, true, "set channel gain"),
            ValueFormat::FixedPoint => self.set_channel_gain(addr, db),
        }
    }

    fn routing_cell(
        &self,
        input: u8,
        output: u8,
    ) -> Result<(minidsp_protocol::device::dsp::RoutingMatrix, u16), UsbHidError> {
        let routing = self
            .profile
            .dsp_table
            .ok_or_else(|| UsbHidError::Protocol("routing unsupported".into()))?
            .routing;
        if input >= routing.rows || output >= routing.cols {
            return Err(UsbHidError::Protocol(format!(
                "routing index ({input}, {output}) out of range (max {}x{})",
                routing.rows, routing.cols
            )));
        }
        Ok((routing, input as u16 * routing.cols as u16 + output as u16))
    }

    pub fn set_routing_gain(
        &self,
        input: u8,
        output: u8,
        gain_db: f32,
        persist: bool,
    ) -> Result<(), UsbHidError> {
        let (routing, cell) = self.routing_cell(input, output)?;
        if persist {
            self.set_channel_gain_persisted(routing.gain_base + cell, gain_db)
        } else {
            self.set_channel_gain(routing.gain_base + cell, gain_db)
        }
    }

    /// Switch a route on or off. The status word can't confirm it: the
    /// 2x4 HD reads 1 for both states.
    pub fn set_routing_enabled(
        &self,
        input: u8,
        output: u8,
        enabled: bool,
    ) -> Result<(), UsbHidError> {
        let (routing, cell) = self.routing_cell(input, output)?;
        let addr = routing.status_base + cell;
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => self.write_dsp_selector_u32(addr, if enabled { 2 } else { 1 }),
            ValueFormat::FixedPoint => self.write_dsp(addr, if enabled { 1.0 } else { 0.0 }, true),
        }
    }

    pub fn set_channel_mute(&self, addr: u16, muted: bool) -> Result<(), UsbHidError> {
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => {
                // Mute status: 1=muted, 2=unmuted (matches minidsp-rs WriteInt).
                let val = if muted { 1u32 } else { 2u32 };
                self.write_dsp_selector_u32(addr, val)
            }
            ValueFormat::FixedPoint => {
                let val = if muted { 0.0 } else { 1.0 };
                self.write_dsp(addr, val, true)
            }
        }
    }

    pub fn set_channel_delay_samples(&self, addr: u16, samples: u32) -> Result<(), UsbHidError> {
        let before = self.read_param_scalar_u32(addr)?;
        let expected = match self.profile.dialect.value_format {
            ValueFormat::Float32 => samples.min(u16::MAX as u32),
            ValueFormat::FixedPoint => samples,
        };
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => self.write_dsp_delay(addr, samples, false),
            ValueFormat::FixedPoint => self.write_dsp_delay(addr, samples, true),
        }?;
        let after = self.read_param_scalar_u32(addr).inspect_err(|_| {
            self.known_scalar
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
        })?;
        if after != expected {
            if self.prefers_scalar_shadow_for_addr(addr) {
                debug!(
                    "accepting shadow-backed delay write at addr {addr} despite non-authoritative live readback (before={before}, expected={expected}, after={after})"
                );
                return Ok(());
            }
            self.known_scalar
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&addr);
            return Err(UsbHidError::Protocol(format!(
                "set channel delay at addr {addr} did not persist (before={before}, expected={expected}, after={after})"
            )));
        }
        Ok(())
    }

    pub fn set_channel_delay_samples_persisted(
        &self,
        addr: u16,
        samples: u32,
    ) -> Result<(), UsbHidError> {
        match self.profile.dialect.value_format {
            ValueFormat::Float32 => {
                let before = self.read_param_scalar_u32(addr)?;
                let expected = samples.min(u16::MAX as u32);
                self.write_dsp_delay(addr, samples, true)?;
                let after = self.read_param_scalar_u32(addr).inspect_err(|_| {
                    self.known_scalar
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&addr);
                })?;
                if after != expected {
                    if self.prefers_scalar_shadow_for_addr(addr) {
                        debug!(
                            "accepting shadow-backed delay write at addr {addr} despite non-authoritative live readback (before={before}, expected={expected}, after={after})"
                        );
                        return Ok(());
                    }
                    self.known_scalar
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&addr);
                    return Err(UsbHidError::Protocol(format!(
                        "set channel delay at addr {addr} did not persist (before={before}, expected={expected}, after={after})"
                    )));
                }
                Ok(())
            }
            ValueFormat::FixedPoint => self.set_channel_delay_samples(addr, samples),
        }
    }

    pub fn load_fir_coefficients(
        &self,
        fir: minidsp_protocol::device::dsp::FirFilter,
        coeffs: &[f32],
    ) -> Result<(), UsbHidError> {
        if coeffs.len() > fir.max_taps as usize {
            return Err(UsbHidError::Protocol(format!(
                "FIR has {} taps but device maximum is {}",
                coeffs.len(),
                fir.max_taps
            )));
        }

        require_finite(coeffs, "FIR coefficients")?;
        let _bank = self.hold_preset();
        let master = self.get_master_status()?;
        let mut touched = false;
        let Err(err) = self.transfer_fir(fir, coeffs, &mut touched) else {
            self.fir_shadow
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(fir.data_start, coeffs.to_vec());
            self.selector_shadow
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(fir.taps_count, coeffs.len() as u16);
            self.known_selector
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(fir.taps_count);
            return self.set_mute(master.is_muted());
        };

        self.fir_shadow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&fir.data_start);
        let active = *self.active_preset.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(preset) = active {
            self.invalidate_snapshot_trust(Some(preset));
            self.preset_shadows
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&preset);
        }
        if let Err(end) = self.expect_write_ok_with_timeout(
            &commands::fir_load_end(),
            FIR_LOAD_END_TIMEOUT,
            "abort fir load",
        ) {
            warn!("failed to end FIR transfer after error: {end}");
        }
        if !touched {
            self.set_mute(master.is_muted())?;
            return Err(err);
        }
        if let Err(mute) = self.set_mute(true) {
            warn!("failed to mute after an incomplete FIR transfer: {mute}");
            restore_on_reattach(
                self.serial,
                PendingRestore {
                    mute: Some(true),
                    ..Default::default()
                },
            );
            return Err(err);
        }
        Err(UsbHidError::Protocol(format!(
            "the FIR filter is incomplete, so the device was muted; load the filter again, then unmute: {err}"
        )))
    }

    fn transfer_fir(
        &self,
        fir: minidsp_protocol::device::dsp::FirFilter,
        coeffs: &[f32],
        touched: &mut bool,
    ) -> Result<(), UsbHidError> {
        let start = commands::fir_load_start(fir.index);
        let start_resp = self.command(&start)?;
        let max_coeffs =
            match commands::parse_response_for_request(&start, &start_resp, self.dialect()) {
                Response::FirLoadInfo { max_coeffs } => max_coeffs,
                Response::Error(data) => {
                    return Err(UsbHidError::Protocol(format!(
                        "fir load start: device error {data:02x?}"
                    )));
                }
                other => {
                    return Err(UsbHidError::Protocol(format!(
                        "fir load start: unexpected response {other:?}"
                    )));
                }
            };
        if coeffs.len() > max_coeffs as usize {
            return Err(UsbHidError::Protocol(format!(
                "FIR has {} taps but device reported runtime maximum {}",
                coeffs.len(),
                max_coeffs
            )));
        }

        *touched = true;
        self.expect_write_ok(
            &commands::write_dsp_int(fir.taps_count, coeffs.len() as u16),
            "set fir tap count",
        )?;
        for chunk in coeffs.chunks(14) {
            self.expect_write_ok(&commands::fir_load_data(fir.index, chunk), "fir load data")?;
        }
        self.expect_write_ok_with_timeout(
            &commands::fir_load_end(),
            FIR_LOAD_END_TIMEOUT,
            "fir load end",
        )
    }

    pub fn reset_all_peq_to_defaults(&self) -> Result<usize, UsbHidError> {
        let table = self
            .profile
            .dsp_table
            .ok_or_else(|| UsbHidError::Protocol("config read unsupported".into()))?;
        let mut touched = 0usize;
        for input in table.inputs {
            for band in input.peq {
                self.write_biquad(band.addr, &minidsp_protocol::biquad::BYPASS)?;
                self.bypass_filter(band.addr, false)?;
                touched += 1;
            }
        }
        for output in table.outputs {
            for band in output.peq {
                self.write_biquad(band.addr, &minidsp_protocol::biquad::BYPASS)?;
                self.bypass_filter(band.addr, false)?;
                touched += 1;
            }
        }
        Ok(touched)
    }

    pub fn default_peq_frequencies(&self) -> &'static [u32; 10] {
        minidsp_protocol::device::dsp::default_peq_frequencies()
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
            other => Err(UsbHidError::Protocol(format!("flash read: {other:?}"))),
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
        Ok(data.first().copied().unwrap_or(1) == 0) // 0 = active, 1 = bypassed
    }

    // -- Tokens (EEPROM 0xFFC8) --

    pub fn read_tokens(&self) -> Result<Vec<u8>, UsbHidError> {
        let (hi, lo) = eeprom::TOKENS_ADDR;
        self.read_flash_data(hi, lo, 16)
    }

    pub(crate) fn read_modification_tokens(&self) -> Result<HashMap<u8, [u8; 4]>, UsbHidError> {
        let bytes = self.read_tokens()?;
        let mut tokens = HashMap::new();
        for (preset, chunk) in bytes.chunks_exact(4).enumerate() {
            tokens.insert(preset as u8, [chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        Ok(tokens)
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
        self.save_preset_token_locked(preset, token)
    }

    // -- Raw command --

    /// Execute a raw command and mirror successful write side-effects into
    /// the in-memory shadow state so `/config` reflects TCP bridge /
    /// WebSocket activity.
    pub fn raw_command(&self, payload: &[u8]) -> Result<Vec<u8>, UsbHidError> {
        if payload.first() == Some(&commands::CMD_COPY_PRESET) {
            self.refuse_copy_of_measurement()?;
        }
        if matches!(
            payload.first().copied(),
            Some(
                commands::CMD_WRITE_FLASH
                    | commands::CMD_WRITE_FLASH_FULL_ADDR
                    | commands::CMD_WRITE_FLASH_BLOCK
                    | commands::CMD_FINISH_FLASH_BLOCK
                    | commands::CMD_ERASE_FLASH
            )
        ) && commands::invalidates_snapshot_context(payload)
        {
            self.invalidate_snapshot_trust(None);
            self.invalidate_config_readback_knowledge();
        }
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

        if payload.first().copied() == Some(commands::CMD_SET_CONFIG) && payload.len() >= 2 {
            let preset = payload[1];
            let reset_mode = payload
                .get(2)
                .copied()
                .unwrap_or(commands::PRESET_CHANGE_NORMAL);
            self.set_config_with_verify(preset, reset_mode)?;
            return Ok(vec![
                if reset_mode == commands::PRESET_CHANGE_WITHOUT_RESET {
                    commands::RESP_OK
                } else {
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

        if !matches!(
            payload.first().copied(),
            Some(commands::CMD_READ_FLOATS | commands::CMD_READ_FLASH)
        ) {
            *self
                .raw_command_at
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Instant::now();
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

        let field_write = self.invalidate_before_state_transition(payload);
        if payload.first() == Some(&commands::CMD_FIR_LOAD_DATA) {
            self.revoke_active_snapshot_trust();
        }
        let mut resp = self.after_write_attempt(
            field_write,
            self.command_with_timeout(payload, raw_bridge_timeout_for_payload(payload)),
        )?;
        // Trim HID echo garbage: for write commands, real DSP100/2x4 HD hardware
        // returns an unframed 0x01-prefixed echo of the full 64-byte HID buffer.
        // decode_hid_response strips the 0x01 prefix but returns all 63 trailing
        // bytes including garbage. Trim to the original request length so TCP
        // bridge clients (Device Console, minidsp-rs) only see the echoed command.
        if let Some(opcode) = payload.first().copied() {
            if commands::is_write_command(opcode)
                && resp.first().copied() == payload.first().copied()
                && resp.len() > payload.len()
            {
                resp.truncate(payload.len());
            }
        }
        let parsed = commands::parse_response_for_request(payload, &resp, self.dialect());
        if matches!(
            parsed,
            Response::Ack | Response::PresetComplete | Response::ResetComplete
        ) {
            self.mirror_raw_to_shadow(payload);
        } else if field_write {
            self.revoke_active_snapshot_trust();
        }
        Ok(resp)
    }

    /// Parse a raw write payload and update in-memory shadow state for
    /// successful bridge / WebSocket writes.
    fn mirror_raw_to_shadow(&self, payload: &[u8]) {
        if payload.first() == Some(&commands::CMD_COPY_PRESET) {
            self.end_replaced_measurement();
            return;
        }
        if let Some((addr, coeffs)) = parse_raw_write_biquad(payload, self.dialect()) {
            if let Ok(mut shadow) = self.peq_shadow.lock() {
                if let Some(entry) = shadow.get_mut(&addr) {
                    entry.coeffs = coeffs;
                    self.known_peq_coeff
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(addr);
                }
            }
            return;
        }

        if let Some((addr, bypass)) = parse_raw_bypass_filter(payload, self.dialect()) {
            if let Ok(mut shadow) = self.peq_shadow.lock() {
                if let Some(entry) = shadow.get_mut(&addr) {
                    entry.bypass = bypass;
                    self.known_peq_bypass
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(addr);
                }
            }
            self.keep_out_of_measurement(addr);
            return;
        }

        if let Some((addr, value)) = parse_raw_selector_write(payload, self.dialect())
            .or_else(|| parse_raw_linked_selector_write(payload, self.dialect()))
        {
            let (links, word) = linked_write(payload).unwrap_or((Vec::new(), u32::from(value)));
            for addr in std::iter::once(addr).chain(links) {
                if self.prefers_scalar_shadow_for_addr(addr) {
                    self.note_scalar_write(addr, word, true);
                } else {
                    self.selector_shadow
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(addr, value);
                    self.known_selector
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(addr);
                }
            }
            return;
        }

        if self.profile.dialect.value_format == ValueFormat::Float32
            && payload.first().copied() == Some(commands::CMD_WRITE_DSP)
            && payload.len() >= 8
        {
            let addr = u16::from_be_bytes([payload[2], payload[3]]);
            let raw = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            self.note_scalar_write(addr, raw, payload[1] == 0x80);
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
        if existing.peq.contains_key(&addr)
            || entry.coeffs != minidsp_protocol::biquad::BYPASS
            || entry.bypass
        {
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
    use super::{encode_tcp_bridge_response, raw_bridge_timeout_for_payload, SLOW_COMMAND_TIMEOUT};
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

    #[test]
    fn raw_bridge_flash_commands_use_slow_timeout() {
        assert_eq!(
            raw_bridge_timeout_for_payload(&commands::write_flash_block(0x01, &[0x04, 0x88], true)),
            SLOW_COMMAND_TIMEOUT
        );
        assert_eq!(
            raw_bridge_timeout_for_payload(&commands::finish_flash_block(0x02)),
            SLOW_COMMAND_TIMEOUT
        );
        assert_eq!(
            raw_bridge_timeout_for_payload(&commands::copy_preset(true)),
            SLOW_COMMAND_TIMEOUT
        );
        assert_eq!(
            raw_bridge_timeout_for_payload(&commands::enter_bootloader()),
            SLOW_COMMAND_TIMEOUT
        );
    }
}

/// Preserve compatibility selector values while identifying ambiguous/cached evidence.
fn config_selector_value(
    raw: u16,
    shadow: Option<u16>,
    shadow_source: ConfigReadbackSource,
    unreliable: bool,
    bypass: bool,
) -> (bool, ConfigReadbackSource) {
    let (value, source) = if raw == 1 && shadow.is_some_and(|v| v != 1) {
        (shadow.unwrap(), shadow_source)
    } else if raw == 1 && unreliable {
        (
            raw,
            if shadow == Some(1) {
                shadow_source
            } else {
                ConfigReadbackSource::Default
            },
        )
    } else {
        (raw, ConfigReadbackSource::Device)
    };
    (
        if bypass {
            matches!(value, 1 | 3)
        } else {
            value == 1
        },
        source,
    )
}

// -- PEQ shadow NVS encoding helpers --

/// NVS namespace used for PEQ shadow blobs. Max 15 chars.
const PEQ_NVS_NAMESPACE: &str = "peqshad";

/// Soft cap on the encoded PEQ shadow blob. NVS auto-chunks blobs bigger
/// than one page (~4000 bytes) so we can comfortably go above the
/// single-chunk boundary; 8 KiB fits the biggest supported device
/// (Flex HT with every PEQ band populated = ~160 bands × 23 bytes + 3
/// header ≈ 3.7 KiB) with healthy headroom. Increase if we add devices
/// with more bands.
const PEQ_SHADOW_MAX_BYTES: usize = 8192;

/// Blob format versions. V1 doesn't name the preset its bands belong to.
const PEQ_SHADOW_FORMAT_V1: u8 = 0x01;
const PEQ_SHADOW_FORMAT_V2: u8 = 0x02;
const PEQ_SHADOW_PRESET_UNKNOWN: u8 = 0xFF;

fn peq_nvs_key(serial: u32) -> String {
    format!("s{serial:08x}")
}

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

/// Binary-encode the PEQ shadow for NVS persistence. Layout:
///
/// ```text
/// [0]       : format version (0x02)
/// [1]       : preset, 0xFF if unknown (absent in version 0x01)
/// [2..4]    : little-endian u16 band count
/// [4..]     : band count × 23 bytes
///   [0..2]    : LE u16 address
///   [2..22]   : 5 × LE f32 biquad coefficients
///   [22]      : bypass flag (0 = off, 1 = on)
/// ```
///
/// Entries are sorted by address so two back-to-back encodes of the same
/// logical state produce the same blob — avoids unnecessary NVS writes.
fn encode_peq_shadow(shadow: &HashMap<u16, PeqShadow>, preset: Option<u8>) -> Vec<u8> {
    let mut sorted: Vec<_> = shadow.iter().collect();
    sorted.sort_by_key(|(addr, _)| **addr);

    let mut buf = Vec::with_capacity(4 + sorted.len() * 23);
    buf.push(PEQ_SHADOW_FORMAT_V2);
    buf.push(preset.unwrap_or(PEQ_SHADOW_PRESET_UNKNOWN));
    buf.extend_from_slice(&(sorted.len() as u16).to_le_bytes());
    for (&addr, entry) in sorted {
        buf.extend_from_slice(&addr.to_le_bytes());
        for coeff in entry.coeffs {
            buf.extend_from_slice(&coeff.to_le_bytes());
        }
        buf.push(if entry.bypass { 1 } else { 0 });
    }
    buf
}

/// Decode a PEQ shadow blob produced by [`encode_peq_shadow`]. Returns
/// `None` on any structural error — the caller should log and fall back to
/// the default shadow.
#[cfg(test)]
fn decode_peq_shadow(data: &[u8]) -> Option<HashMap<u16, PeqShadow>> {
    let mut shadow = HashMap::new();
    decode_peq_shadow_into(data, Some(0), &mut shadow).map(|_| shadow)
}

/// Decode a persisted PEQ shadow into `shadow`, returning the band count.
/// A malformed blob, or one of a preset other than `active`, leaves `shadow`
/// untouched.
fn decode_peq_shadow_into(
    data: &[u8],
    active: Option<u8>,
    shadow: &mut HashMap<u16, PeqShadow>,
) -> Option<usize> {
    let data = match data {
        [PEQ_SHADOW_FORMAT_V1, rest @ ..] => rest,
        [PEQ_SHADOW_FORMAT_V2, preset, rest @ ..]
            if *preset == PEQ_SHADOW_PRESET_UNKNOWN || active == Some(*preset) =>
        {
            rest
        }
        _ => return None,
    };
    if data.len() < 2 {
        return None;
    }
    let count = u16::from_le_bytes([data[0], data[1]]) as usize;
    if data.len() < 2 + count * 23 {
        return None;
    }

    let mut offset = 2;
    for _ in 0..count {
        let addr = u16::from_le_bytes([data[offset], data[offset + 1]]);
        offset += 2;

        let mut coeffs = [0.0f32; 5];
        for coeff in &mut coeffs {
            let bytes = [
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ];
            *coeff = f32::from_le_bytes(bytes);
            offset += 4;
        }

        let bypass = data[offset] != 0;
        offset += 1;

        shadow.insert(addr, PeqShadow { coeffs, bypass });
    }
    Some(count)
}

#[cfg(test)]
mod peq_shadow_tests {
    #[test]
    fn config_selector_provenance_preserves_values_without_promoting_defaults() {
        use minidsp_protocol::status::ConfigReadbackSource::{Default, Device, Shadow};
        // DSP100's collapsed live selector cannot establish mute or bypass.
        assert_eq!(
            super::config_selector_value(1, None, Default, true, false),
            (true, Default)
        );
        assert_eq!(
            super::config_selector_value(1, Some(2), Default, true, false),
            (false, Default)
        );
        // The same returned value is known only after an acknowledged write.
        assert_eq!(
            super::config_selector_value(1, Some(2), Shadow, true, false),
            (false, Shadow)
        );
        assert_eq!(
            super::config_selector_value(1, Some(3), Shadow, true, true),
            (true, Shadow)
        );
        assert_eq!(
            super::config_selector_value(2, None, Default, true, true),
            (false, Device)
        );
        assert_eq!(
            super::config_selector_value(1, None, Default, false, false),
            (true, Device)
        );
    }

    use super::*;

    #[test]
    fn roundtrip_is_lossless() {
        let mut original = HashMap::new();
        original.insert(
            0x1000,
            PeqShadow {
                coeffs: [1.0, 0.5, -0.25, 0.125, -0.0625],
                bypass: false,
            },
        );
        original.insert(
            0x1001,
            PeqShadow {
                coeffs: [0.0; 5],
                bypass: true,
            },
        );

        let blob = encode_peq_shadow(&original, Some(0));
        let decoded = decode_peq_shadow(&blob).expect("decode");
        assert_eq!(decoded.len(), 2);
        let entry = decoded[&0x1000];
        assert_eq!(entry.coeffs, [1.0, 0.5, -0.25, 0.125, -0.0625]);
        assert!(!entry.bypass);
        let bypassed = decoded[&0x1001];
        assert!(bypassed.bypass);
    }

    #[test]
    fn decode_rejects_wrong_version() {
        let blob = vec![0xFF, 0, 0];
        assert!(decode_peq_shadow(&blob).is_none());
    }

    #[test]
    fn decode_rejects_truncated() {
        let blob = vec![PEQ_SHADOW_FORMAT_V1, 2, 0];
        assert!(decode_peq_shadow(&blob).is_none());
    }

    #[test]
    fn sanitize_shadow_preferred_scalar_clamps_placeholder_and_absurd_values() {
        assert_eq!(sanitize_shadow_preferred_scalar(0), Some(0.0));
        assert_eq!(sanitize_shadow_preferred_scalar(2), Some(0.0));
        assert_eq!(sanitize_shadow_preferred_scalar(0x4A03_9901), Some(0.0));
        assert_eq!(sanitize_shadow_preferred_scalar(9.5f32.to_bits()), None);
    }

    #[test]
    fn parse_raw_selector_write_extracts_selector_value() {
        let payload = commands::write_dsp_u32_le_with_ctrl(0x1234, 2, 0x80);
        let parsed = parse_raw_selector_write(&payload, &Dialect::NEW);
        assert_eq!(parsed, Some((0x1234, 2)));
    }

    #[test]
    fn parse_raw_linked_selector_write_extracts_primary_value() {
        let payload = commands::write_dsp_linked_u32(0x1234, 3, &[0x2000, 0x2001]);
        let parsed = parse_raw_linked_selector_write(&payload, &Dialect::NEW);
        assert_eq!(parsed, Some((0x1234, 3)));
    }
}
