//! High-level MiniDSP client — wraps transport + command queue + device profile.

use crate::queue::{CommandQueue, Priority};
use crate::transport::{Identity, Transport, TransportError};
use getrandom::getrandom;
use minidsp_protocol::commands::{self, HardwareId, PresetChange, Response};
use minidsp_protocol::device::DeviceProfile;
use minidsp_protocol::device::dsp::{BmMixer, FirFilter, Route, RoutingMatrix};
use minidsp_protocol::device::probe;
use minidsp_protocol::dialect::ValueFormat;
use minidsp_protocol::eeprom;
use minidsp_protocol::programs::UnfinishedWork;
use minidsp_protocol::reading::{self, Answers, Kind, Memory, Reading, Setting};
use minidsp_protocol::shadow::{PeqShadow, build_peq_shadow};
pub use minidsp_protocol::snapshot::{CachedPeqShadow, PresetShadowState};
use minidsp_protocol::snapshot::{SnapshotError, is_reset_token};
use minidsp_protocol::status::{
    BmChannelConfig, BmChannelPatch, BmMixerCellConfig, BmMixerCellPatch, BmStateConfig,
    ConfigReadback, ConfigReadbackSource, DeviceConfig, DeviceInfo, MasterStatusView,
    StatusSummary,
};
use minidsp_protocol::whole_presets::STANDS_STILL;
use minidsp_protocol::{biquad, harmful};
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

#[path = "client/fir.rs"]
mod fir;
#[path = "client/preset_watch.rs"]
mod preset_watch;
#[path = "client/reset.rs"]
mod reset;
#[path = "client/shadow.rs"]
mod shadow;
#[path = "client/stored.rs"]
mod stored;
pub use minidsp_protocol::programs::BrokenWrites;
pub use preset_watch::PresetWatch;

/// Error type for client operations.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("device busy")]
    Busy,
    #[error("timeout")]
    Timeout,
    #[error("unsupported operation for this device")]
    Unsupported,
    /// A channel, route or preset this device doesn't have.
    #[error("{0}")]
    OutOfRange(String),
    /// Refused because of the device's current state, before any write.
    #[error("{0}")]
    Conflict(String),
    /// A snapshot refused before anything was written.
    #[error("{0}")]
    Snapshot(#[from] SnapshotError),
    /// What became of a longer job, and why.
    #[error("{0}: {1}")]
    Stopped(String, #[source] Box<ClientError>),
}

/// Level reads, by address and count, whose latest try got no usable answer.
#[derive(Default)]
struct UnansweredLevels {
    last: bool,
    runs: HashSet<(u16, usize)>,
}

/// The PEQ bypass switches measurement mode changed. Coefficients are left
/// alone, so a filter this controller never saw can't be lost.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SavedPeqState {
    pub preset: u8,
    /// (address, bypassed) per band.
    pub bands: Vec<(u16, bool)>,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DeviceShadowState {
    #[serde(default)]
    pub presets: HashMap<u8, PresetShadowState>,
    #[serde(default)]
    pub peq: HashMap<u16, CachedPeqShadow>,
    #[serde(default)]
    pub selector: HashMap<u16, u16>,
    #[serde(default)]
    pub scalar: HashMap<u16, u32>,
    #[serde(default)]
    pub preset_tokens: HashMap<u8, [u8; 4]>,
    #[serde(default)]
    pub trusted_snapshot_presets: HashSet<u8>,
    /// Changed by another program without a new token, or left half written:
    /// their token says nothing about them.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub invalidated_snapshot_presets: HashSet<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement: Option<SavedPeqState>,
}

const MASTER_STATUS_VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
// A louder write through a bridge that is already at its volume ceiling leaves
// the volume unchanged; accept that after this long instead of the full timeout.
const BRIDGED_CEILING_SETTLE: Duration = Duration::from_secs(2);
const MASTER_STATUS_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MASTER_STATUS_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
// Raw TCP/WS bridge implementations may verify the preset switch before they
// reply, so `SetConfig` cannot assume an immediate transport ack.
const SET_CONFIG_RESPONSE_TIMEOUT: Duration = Duration::from_secs(12);
const RESET_RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
const RESET_VERIFY_TIMEOUT: Duration = Duration::from_secs(35);
/// Behind a network bridge the MiniDSP comes back later than on local USB:
/// an ESP32 on version 0.2.1 or older waits 20 s after the device re-attaches
/// before opening it, and answers about 27 s after the reboot command.
const BRIDGED_RESET_VERIFY_TIMEOUT: Duration = Duration::from_secs(45);
const RESET_STATUS_READ_TIMEOUT: Duration = Duration::from_millis(250);
const RESET_MIN_OUTAGE: Duration = Duration::from_millis(500);
const FIR_LOAD_END_TIMEOUT: Duration = Duration::from_secs(60);
const SILENT_METER_DB: f32 = -140.0;
/// Longer than the 3.3 s a 2x4 HD can stay silent while it loads a preset: a
/// missed answer costs a reconnect, and with it everything known about the device.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const LOADING_POLL: Duration = Duration::from_millis(50);
const MOST_READS: u32 = 5;
/// For level reads after one that got no answer, so that a device without
/// readable levels doesn't hold up a mute.
const UNANSWERED_LEVEL_TIMEOUT: Duration = Duration::from_millis(750);
const IDENTITY_ATTEMPTS: u32 = 5;
const IDENTITY_RETRY_DELAY: Duration = Duration::from_millis(200);

fn generate_modification_token() -> Result<[u8; 4], ClientError> {
    let mut token = [0u8; 4];
    getrandom(&mut token).map_err(|err| {
        ClientError::Protocol(format!("failed to generate modification token: {err}"))
    })?;
    Ok(token)
}

/// An error reply must not pass for an identity: a wrong profile means wrong
/// register addresses for as long as the client lives. A busy bridge answers
/// with an error for a moment, so ask a few times.
async fn read_identity<T>(
    queue: &CommandQueue,
    request: Vec<u8>,
    what: &str,
    parse: impl Fn(Response) -> Option<T>,
) -> Result<T, ClientError> {
    for attempt in 0..IDENTITY_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(IDENTITY_RETRY_DELAY).await;
        }
        let response = queue.execute(request.clone(), Priority::Critical).await?;
        if let Some(value) = parse(response) {
            return Ok(value);
        }
    }
    Err(ClientError::Protocol(format!(
        "the device did not report its {what}"
    )))
}

fn accept(refusal: Option<&str>) -> Result<(), ClientError> {
    refusal.map_or(Ok(()), |reason| Err(ClientError::Protocol(reason.into())))
}

fn require_finite(values: &[f32], what: &str) -> Result<(), ClientError> {
    match values.iter().find(|value| !value.is_finite()) {
        None => Ok(()),
        Some(value) => Err(ClientError::Protocol(format!(
            "{what} must be a finite number, not {value}"
        ))),
    }
}

/// Tells what another program has changed from what a request has written between
/// the read and the comparison: the difference must be there twice in a row, with
/// no write since the first of these reads began.
struct Comparison<'a> {
    client: &'a MiniDspClient,
    since: (u64, u64),
    seen: bool,
    reads_left: u32,
}

impl<'a> Comparison<'a> {
    fn new(client: &'a MiniDspClient) -> Self {
        Self {
            client,
            since: client.writes(),
            seen: false,
            reads_left: MOST_READS,
        }
    }

    /// `None`: read again.
    fn judge(&mut self, differs: bool) -> Option<bool> {
        let writes = self.client.writes();
        let is_quiet = writes == self.since;
        self.reads_left -= 1;
        if !differs || is_quiet && self.seen || self.reads_left == 0 {
            return Some(differs && is_quiet && self.seen);
        }
        self.since = writes;
        self.seen = is_quiet;
        None
    }
}

#[derive(Debug, Default)]
struct TokenCare {
    epoch: u64,
    renewed: HashSet<u8>,
    unknown: HashSet<u8>,
    stored: HashMap<u8, [u8; 4]>,
}

impl TokenCare {
    fn start_over(&mut self) {
        self.renewed.clear();
        self.unknown.clear();
    }
}

/// Connected MiniDSP device client.
pub struct MiniDspClient {
    volume_settings:
        std::sync::RwLock<Arc<tokio::sync::RwLock<minidsp_protocol::settings::Settings>>>,
    queue: Arc<CommandQueue>,
    transport_url: String,
    profile: DeviceProfile,
    hw_id: HardwareId,
    dsp_version: u8,
    serial: u32,
    /// Saved PEQ state from measurement mode entry, for later restore.
    saved_peq: Mutex<Option<SavedPeqState>>,
    /// Shadow state for PEQ bands when the device does not expose live coeff readback.
    peq_shadow: Arc<Mutex<HashMap<u16, PeqShadow>>>,
    peq_readback_known: Mutex<HashMap<u16, (bool, bool)>>,
    scalar_readback_known: Mutex<HashSet<u16>>,
    /// Settings changed for now only, with the value the device has saved.
    temporary: Mutex<HashMap<u16, Option<u32>>>,
    selector_readback_known: Mutex<HashSet<u16>>,
    pub(crate) invalidated_snapshot_presets: Mutex<HashSet<u8>>,
    /// A preset isn't known any more, and nobody has stored that yet.
    unsaved_revocation: AtomicBool,
    readback_epoch: Mutex<u64>,
    /// Shadow state for selector-style integer slots and other SHARC integer
    /// controls whose live DSP100 readback can collapse or stay at `0`.
    selector_shadow: Arc<Mutex<HashMap<u16, u16>>>,
    /// Shadow state for scalar float32 config writes on paths where live
    /// DSP100 readback is not authoritative.
    scalar_shadow: Arc<Mutex<HashMap<u16, u32>>>,
    /// Shadowed FIR coefficient blocks keyed by the block start address.
    fir_shadow: Arc<Mutex<HashMap<u16, Vec<f32>>>>,
    /// Shadow state snapshots keyed by preset slot so non-authoritative DSP100
    /// values do not leak across preset switches.
    preset_shadows: Arc<Mutex<HashMap<u8, PresetShadowState>>>,
    /// The tokens that the presets had when they were stored for this controller.
    remembered_tokens: Mutex<HashMap<u8, [u8; 4]>>,
    token_care: Mutex<TokenCare>,
    stored_presets: Mutex<stored::StoredPresets>,
    /// Preset snapshots known to be complete and trustworthy for strict export.
    trusted_snapshot_presets: Arc<Mutex<HashSet<u8>>>,
    /// Presets whose freshly stored trusted snapshot should survive the next
    /// preset switch without being re-captured from the active shadow.
    skip_trusted_shadow_capture_once: Arc<Mutex<HashSet<u8>>>,
    /// Last observed active preset slot.
    active_preset: Mutex<Option<u8>>,
    /// Newest status answer applied to `active_preset`.
    status_sequence: Mutex<u64>,
    /// Until then the device may play on what it had loaded before.
    loading_until: std::sync::Mutex<Option<Instant>>,
    /// Raised before and after each write to the preset's settings.
    preset_writes: AtomicU64,
    unfinished: std::sync::Mutex<UnfinishedWork>,
    unanswered_levels: std::sync::Mutex<UnansweredLevels>,
    unanswered_parameter: AtomicBool,
    /// Raised before and after each request to mute or unmute, so that a FIR
    /// load also sees one that was under way when it began.
    mute_requests: AtomicU64,
    /// Serializes state transitions so overlapping preset/reset calls cannot
    /// race against stale status while the device is still applying one.
    pub(crate) state_transition_lock: Mutex<()>,
}

impl MiniDspClient {
    fn ensure_write_response(resp: Response, context: &str) -> Result<(), ClientError> {
        match resp {
            Response::Ack | Response::PresetComplete | Response::ResetComplete => Ok(()),
            other => Err(ClientError::Protocol(format!("{context}: {other}"))),
        }
    }

    /// Send a write, and fail unless the device acknowledges it.
    pub async fn execute_write(
        &self,
        payload: Vec<u8>,
        priority: Priority,
        context: &str,
    ) -> Result<(), ClientError> {
        let mutates_preset = matches!(
            payload.first(),
            Some(&commands::CMD_WRITE_DSP)
                | Some(&commands::CMD_WRITE_BIQUAD)
                | Some(&commands::CMD_BYPASS_FILTER)
                | Some(&commands::CMD_FIR_LOAD_DATA)
        );
        self.renew_tokens_for(&payload).await?;
        self.invalidate_config_readback_for_write(&payload).await;
        let result = async {
            let response = self.queue.execute(payload.clone(), priority).await?;
            Self::ensure_write_response(response, context)?;
            self.renew_tokens_for(&payload).await
        }
        .await;
        if result.is_err() {
            self.revoke_trust_after_failed_write(&payload).await;
        }
        result?;
        self.unfinished().note_taken(&payload);
        if mutates_preset {
            self.note_preset_mutation().await;
        }
        Ok(())
    }

    async fn execute_write_with_timeout(
        &self,
        payload: Vec<u8>,
        priority: Priority,
        timeout: Duration,
        context: &str,
    ) -> Result<(), ClientError> {
        self.renew_tokens_for(&payload).await?;
        self.invalidate_config_readback_for_write(&payload).await;
        let result = match self
            .queue
            .execute_with_timeout(payload.clone(), priority, timeout)
            .await
        {
            Ok(resp) => Self::ensure_write_response(resp, context),
            Err(err) => Err(err.into()),
        };
        match result {
            Ok(()) => {
                self.unfinished().note_taken(&payload);
            }
            Err(_) => self.revoke_trust_after_failed_write(&payload).await,
        }
        result
    }

    pub async fn close(&self) -> Result<(), ClientError> {
        self.queue.close().await?;
        Ok(())
    }

    /// Connect to a device via transport, probe its identity, and return a client.
    pub async fn connect(transport: Box<dyn Transport>) -> Result<Self, ClientError> {
        let transport_url = transport.url();
        let queue = Arc::new(CommandQueue::new(transport));

        let hw_id = read_identity(
            &queue,
            commands::read_hardware_id(),
            "hardware ID",
            |response| match response {
                Response::HardwareId(id) => Some(id),
                _ => None,
            },
        )
        .await?;
        let (page, addr) = eeprom::DSP_VERSION_ADDR;
        let dsp_version = read_identity(
            &queue,
            commands::read_flash(page, addr, 1),
            "DSP version",
            |response| match response {
                Response::FlashData(data) => eeprom::parse_dsp_version(&data),
                _ => None,
            },
        )
        .await?;
        let (page, addr) = eeprom::SERIAL_ADDR;
        let serial = read_identity(
            &queue,
            commands::read_flash(page, addr, 2),
            "serial number",
            |response| match response {
                Response::FlashData(data) => eeprom::parse_serial(&data),
                _ => None,
            },
        )
        .await?;
        queue.set_identity(Identity {
            hw_id,
            dsp_version,
            serial,
        });

        let client = Self::new(queue, transport_url, hw_id, dsp_version, serial);
        client.queue.set_dialect(client.profile.dialect).await;

        // Seed the active preset cache early so shadow snapshots can stay
        // preset-scoped even before the daemon starts polling status.
        let _ = client.get_master_status().await;

        Ok(client)
    }

    fn new(
        queue: Arc<CommandQueue>,
        transport_url: String,
        hw_id: HardwareId,
        dsp_version: u8,
        serial: u32,
    ) -> Self {
        let profile = probe::identify(hw_id.hw_id, dsp_version);
        Self {
            queue,
            transport_url,
            hw_id,
            dsp_version,
            serial,
            saved_peq: Mutex::default(),
            volume_settings: Default::default(),
            peq_shadow: Arc::new(Mutex::new(build_peq_shadow(&profile))),
            profile,
            peq_readback_known: Mutex::default(),
            scalar_readback_known: Mutex::default(),
            temporary: Mutex::default(),
            selector_readback_known: Mutex::default(),
            invalidated_snapshot_presets: Mutex::default(),
            unsaved_revocation: AtomicBool::default(),
            readback_epoch: Mutex::default(),
            selector_shadow: Arc::default(),
            scalar_shadow: Arc::default(),
            fir_shadow: Arc::default(),
            preset_shadows: Arc::default(),
            remembered_tokens: Mutex::default(),
            token_care: Mutex::default(),
            stored_presets: Mutex::default(),
            trusted_snapshot_presets: Arc::default(),
            skip_trusted_shadow_capture_once: Arc::default(),
            active_preset: Mutex::default(),
            status_sequence: Mutex::default(),
            loading_until: Default::default(),
            preset_writes: AtomicU64::default(),
            unfinished: Default::default(),
            unanswered_levels: Default::default(),
            unanswered_parameter: Default::default(),
            mute_requests: AtomicU64::default(),
            state_transition_lock: Mutex::default(),
        }
    }

    pub fn profile(&self) -> &DeviceProfile {
        &self.profile
    }

    /// With the version of its USB firmware, which can be replaced meanwhile.
    pub fn hw_id(&self) -> HardwareId {
        let identity = self.queue.identity();
        identity.map_or(self.hw_id, |identity| identity.hw_id)
    }

    pub fn serial(&self) -> u32 {
        self.serial
    }

    pub fn dsp_version(&self) -> u8 {
        self.dsp_version
    }

    /// Get device info for the /devices list endpoint.
    pub fn device_info(&self) -> DeviceInfo {
        minidsp_protocol::status::device_info(
            self.transport_url.clone(),
            &self.hw_id(),
            self.dsp_version,
            self.serial,
        )
    }

    pub fn transport_url(&self) -> &str {
        &self.transport_url
    }

    fn reset_verify_timeout(&self) -> Duration {
        if self.transport_url.starts_with("usb:") {
            RESET_VERIFY_TIMEOUT
        } else {
            BRIDGED_RESET_VERIFY_TIMEOUT
        }
    }

    /// Increments each time the queue reconnects its transport.
    pub fn reconnect_epoch(&self) -> u64 {
        self.queue.reconnect_epoch()
    }

    async fn get_master_status_with_priority(
        &self,
        priority: Priority,
    ) -> Result<eeprom::MasterStatusRaw, ClientError> {
        self.get_master_status_with_timeout_and_priority(priority, MASTER_STATUS_COMMAND_TIMEOUT)
            .await
    }

    async fn get_master_status_with_timeout_and_priority(
        &self,
        priority: Priority,
        timeout: Duration,
    ) -> Result<eeprom::MasterStatusRaw, ClientError> {
        let (resp, sequence) = self
            .queue
            .execute_sequenced(
                commands::read_flash(
                    eeprom::MASTER_STATUS_ADDR.0,
                    eeprom::MASTER_STATUS_ADDR.1,
                    4,
                ),
                priority,
                timeout,
            )
            .await?;
        match resp {
            Response::FlashData(data) => {
                let master = eeprom::MasterStatusRaw::from_bytes(&data)
                    .ok_or_else(|| ClientError::Protocol("failed to parse master status".into()))?;
                self.update_active_preset(master.preset, sequence).await;
                Ok(master)
            }
            other => Err(ClientError::Protocol(format!("master status: {other}"))),
        }
    }

    /// Read master status from EEPROM.
    pub async fn get_master_status(&self) -> Result<eeprom::MasterStatusRaw, ClientError> {
        self.get_master_status_with_priority(Priority::Normal).await
    }

    /// The active preset as the device last reported it.
    pub async fn last_known_preset(&self) -> Option<u8> {
        *self.active_preset.lock().await
    }

    /// Notice a preset that was changed on the device itself, also when no
    /// client is asking.
    pub async fn poll_active_preset(&self) -> Result<(), ClientError> {
        if !self.queue.is_levels_paused() {
            self.get_master_status_with_timeout_and_priority(Priority::Low, READ_TIMEOUT)
                .await?;
        }
        Ok(())
    }

    async fn get_master_status_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<eeprom::MasterStatusRaw, ClientError> {
        self.get_master_status_with_timeout_and_priority(Priority::Normal, timeout)
            .await
    }

    async fn wait_for_master_status_until<F>(
        &self,
        timeout: Duration,
        mut matches: F,
    ) -> Result<eeprom::MasterStatusRaw, ClientError>
    where
        F: FnMut(&eeprom::MasterStatusRaw) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut last_status = None;

        loop {
            match self.get_master_status().await {
                Ok(master) => {
                    let matched = matches(&master);
                    last_status = Some(master);
                    if matched {
                        return Ok(last_status.expect("just set"));
                    }
                }
                Err(err @ ClientError::Transport(TransportError::Disconnected)) => {
                    return Err(err);
                }
                Err(_) => {}
            }

            if Instant::now() >= deadline {
                return if let Some(status) = last_status {
                    Ok(status)
                } else {
                    Err(ClientError::Timeout)
                };
            }

            tokio::time::sleep(MASTER_STATUS_POLL_INTERVAL).await;
        }
    }

    async fn wait_for_reset_recovery_until(
        &self,
        timeout: Duration,
        initial_disconnect_epoch: u64,
    ) -> Result<(), ClientError> {
        let deadline = Instant::now() + timeout;
        let mut outage_started: Option<Instant> = None;
        let mut transient_failures = 0usize;
        let mut saw_disconnect = false;
        let mut last_err = None;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(last_err.unwrap_or_else(|| {
                    ClientError::Protocol(
                        "reset verification never observed device recovery".into(),
                    )
                }));
            }

            match self
                .get_master_status_with_timeout(remaining.min(RESET_STATUS_READ_TIMEOUT))
                .await
            {
                Ok(_) => {
                    if self.queue.disconnect_epoch() != initial_disconnect_epoch {
                        return Ok(());
                    }

                    if let Some(started) = outage_started {
                        let outage_duration = started.elapsed();
                        if saw_disconnect
                            || transient_failures >= 2
                            || outage_duration >= RESET_MIN_OUTAGE
                        {
                            return Ok(());
                        }

                        outage_started = None;
                        transient_failures = 0;
                        saw_disconnect = false;
                        last_err = None;
                    }
                }
                Err(_) if self.queue.is_outdated() => return Ok(()),
                Err(err @ ClientError::Transport(TransportError::Disconnected)) => {
                    saw_disconnect = true;
                    transient_failures += 1;
                    outage_started.get_or_insert_with(Instant::now);
                    last_err = Some(err);
                }
                Err(
                    err @ (ClientError::Transport(TransportError::Timeout)
                    | ClientError::Transport(TransportError::Hid(_))
                    | ClientError::Transport(TransportError::Io(_))
                    | ClientError::Protocol(_)
                    | ClientError::Timeout),
                ) => {
                    transient_failures += 1;
                    outage_started.get_or_insert_with(Instant::now);
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }

            tokio::time::sleep(MASTER_STATUS_POLL_INTERVAL).await;
        }
    }

    async fn get_status_summary_with_priority(
        &self,
        priority: Priority,
    ) -> Result<StatusSummary, ClientError> {
        let master = self.get_master_status_with_priority(priority).await?;
        let source_name = self
            .profile
            .sources
            .name_for_index(master.source)
            .to_string();

        // Read level meters if available
        let (input_levels, output_levels) = if let Some(table) = self.profile.dsp_table {
            let input_levels = self
                .read_status_meters_with_priority(table.meters.input, priority)
                .await;
            let output_levels = self
                .read_status_meters_with_priority(table.meters.output, priority)
                .await;
            (input_levels, output_levels)
        } else {
            (vec![], vec![])
        };

        let dirac = self.dirac_enabled(priority).await.unwrap_or_default();

        Ok(StatusSummary {
            master: MasterStatusView {
                preset: master.preset,
                source: source_name,
                volume: master.volume_db(),
                mute: master.is_muted(),
                dirac,
            },
            input_levels,
            output_levels,
        })
    }

    /// Get full status summary (compatible with minidsp-rs StatusSummary).
    pub async fn get_status_summary(&self) -> Result<StatusSummary, ClientError> {
        self.get_status_summary_with_priority(Priority::Normal)
            .await
    }

    /// Get a status summary using the specified queue priority.
    pub async fn get_status_summary_polled(&self) -> Result<StatusSummary, ClientError> {
        self.get_status_summary_with_priority(Priority::Low).await
    }

    /// Bind a daemon's live policy; direct clients default to no ceiling.
    pub fn bind_volume_settings(
        &self,
        settings: Arc<tokio::sync::RwLock<minidsp_protocol::settings::Settings>>,
    ) {
        *self
            .volume_settings
            .write()
            .unwrap_or_else(|e| e.into_inner()) = settings;
    }

    pub(crate) fn volume_settings(
        &self,
    ) -> Arc<tokio::sync::RwLock<minidsp_protocol::settings::Settings>> {
        self.volume_settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Only lowers volume.
    pub async fn enforce_volume_settings(
        &self,
        settings: minidsp_protocol::settings::Settings,
    ) -> Result<(), ClientError> {
        if settings.max_volume_db().is_some() {
            let current = self.get_master_status().await?.volume;
            let bounded = settings.clamp_raw(current);
            if bounded != current {
                self.set_volume_unchecked(bounded).await?;
            }
        }
        Ok(())
    }

    /// Set volume (raw byte value, gain = -0.5 * value).
    pub async fn set_volume(&self, value: u8) -> Result<(), ClientError> {
        let settings = self.volume_settings();
        let mut bounded = settings.read().await.clamp_raw(value);
        loop {
            self.set_volume_unchecked(bounded).await?;
            // The lock is not held during device work, so the maximum may
            // have been lowered meanwhile. Larger raw values are quieter.
            let now = settings.read().await.clamp_raw(value);
            if now <= bounded {
                return Ok(());
            }
            bounded = now;
        }
    }

    async fn set_volume_unchecked(&self, value: u8) -> Result<(), ClientError> {
        let before = self.get_master_status().await?;
        if before.volume == value {
            return Ok(());
        }

        self.execute_write(commands::set_volume(value), Priority::High, "set volume")
            .await?;
        // A minidsp-open daemon or board between this client and the device
        // may clamp the write to its maximum volume, which this client can't
        // see. Larger raw values are quieter. Direct USB stays strict.
        let bridged = !self.transport_url.starts_with("usb:");
        let louder = value < before.volume;
        let timeout = if bridged && louder {
            BRIDGED_CEILING_SETTLE
        } else {
            MASTER_STATUS_VERIFY_TIMEOUT
        };
        let after = self
            .wait_for_master_status_until(timeout, |master| {
                master.volume == value || (bridged && master.volume != before.volume)
            })
            .await?;

        if after.volume == value {
            Ok(())
        } else if bridged && after.volume > value {
            tracing::warn!(
                "volume is {:.1} dB, quieter than the requested {:.1} dB; the controller's maximum volume may have limited it",
                -0.5 * f64::from(after.volume),
                -0.5 * f64::from(value)
            );
            Ok(())
        } else {
            Err(ClientError::Protocol(format!(
                "set volume did not persist (before={}, expected={}, after={})",
                before.volume, value, after.volume
            )))
        }
    }

    /// Set volume in dB.
    pub async fn set_volume_db(&self, db: f32) -> Result<(), ClientError> {
        let value = minidsp_protocol::settings::volume_to_raw(db)
            .ok_or_else(|| ClientError::Protocol(format!("volume must be a number, not {db}")))?;
        self.set_volume(value).await
    }

    /// Set the volume only if that makes it quieter.
    pub async fn lower_volume_db(&self, db: f32) -> Result<(), ClientError> {
        let value = minidsp_protocol::settings::volume_to_raw(db)
            .ok_or_else(|| ClientError::Protocol(format!("volume must be a number, not {db}")))?;
        if self.get_master_status().await?.volume >= value {
            return Ok(());
        }
        self.set_volume(value).await
    }

    /// Set mute state.
    pub async fn set_mute(&self, muted: bool) -> Result<(), ClientError> {
        self.unfinished().give_up_own_mute();
        self.mute_requests.fetch_add(1, Ordering::Relaxed);
        let result = self.write_mute(muted).await;
        self.mute_requests.fetch_add(1, Ordering::Relaxed);
        result
    }

    async fn write_mute(&self, muted: bool) -> Result<(), ClientError> {
        let before = self.get_master_status().await?;
        if before.is_muted() == muted {
            return Ok(());
        }

        self.execute_write(commands::set_mute(muted), Priority::High, "set mute")
            .await?;
        let after = self
            .wait_for_master_status_until(MASTER_STATUS_VERIFY_TIMEOUT, |master| {
                master.is_muted() == muted
            })
            .await?;

        if after.is_muted() == muted {
            Ok(())
        } else {
            Err(ClientError::Protocol(format!(
                "set mute did not persist (before={}, expected={}, after={})",
                before.is_muted(),
                muted,
                after.is_muted()
            )))
        }
    }

    /// Switch preset (0-3). Selecting the active one doesn't load it again.
    pub async fn set_config(&self, preset: u8) -> Result<eeprom::MasterStatusRaw, ClientError> {
        let _state_transition_guard = self.state_transition_lock.lock().await;
        self.refuse_to_load(preset).await?;
        self.set_config_locked(preset).await
    }

    async fn set_config_locked(&self, preset: u8) -> Result<eeprom::MasterStatusRaw, ClientError> {
        let mode = self.profile.preset_change_mode();
        if mode == commands::PRESET_CHANGE_RELOAD_SAME_SLOT {
            let status = self.get_master_status().await?;
            if status.preset == preset && self.unfinished().is_selected_loaded() {
                return Ok(status);
            }
        }
        self.set_config_with_mode_locked(preset, mode).await
    }

    pub(crate) async fn set_config_with_mode_locked(
        &self,
        preset: u8,
        reset_mode: u8,
    ) -> Result<eeprom::MasterStatusRaw, ClientError> {
        let after = self.switch_preset_locked(preset, reset_mode).await?;
        if after.preset != preset {
            return Err(ClientError::Protocol(format!(
                "the device was switched to preset {} at the same moment",
                after.preset
            )));
        }
        Ok(after)
    }

    /// Returns the master status after the switch. If someone has selected another
    /// preset at the same moment, that one is active.
    async fn switch_preset_locked(
        &self,
        preset: u8,
        reset_mode: u8,
    ) -> Result<eeprom::MasterStatusRaw, ClientError> {
        if preset >= self.profile.presets {
            return Err(ClientError::OutOfRange(format!(
                "preset {} out of range (max {})",
                preset,
                self.profile.presets - 1
            )));
        }
        let before = self.get_master_status().await?;
        let playing = self.unfinished().loaded();
        let is_loaded = self.unfinished().is_selected_loaded();
        let loads = reset_mode != commands::PRESET_CHANGE_WITHOUT_RESET;
        let is_forced = reset_mode == commands::PRESET_CHANGE_RELOAD_SAME_SLOT;
        if before.preset == preset && !is_forced && (!loads || is_loaded) {
            return Ok(before);
        }
        let reset_mode = if loads && (is_forced || before.preset == preset) {
            self.profile.preset_change_mode()
        } else {
            reset_mode
        };
        self.invalidate_readback_for_command(&commands::set_config(preset, reset_mode))
            .await;
        let _levels = self.queue.pause_levels();
        let _writes = self.queue.hold_preset_writes();

        async {
            match self
                .execute_write_with_timeout(
                    commands::set_config(preset, reset_mode),
                    Priority::Critical,
                    SET_CONFIG_RESPONSE_TIMEOUT,
                    "set config",
                )
                .await
            {
                Ok(()) => {}
                Err(ClientError::Transport(TransportError::Timeout)) => {
                    tracing::debug!(
                        "set config response timed out for preset {} (mode {:#04x}); verifying via master status",
                        preset,
                        reset_mode
                    );
                }
                Err(err) => return Err(err),
            }
            if reset_mode == commands::PRESET_CHANGE_RELOAD_SAME_SLOT {
                tokio::time::sleep(commands::RELOAD_STARTS_WITHIN).await;
            }
            let is_over = |master: &eeprom::MasterStatusRaw| {
                before.preset == preset || master.preset != before.preset
            };
            let after = self
                .wait_for_master_status_until(MASTER_STATUS_VERIFY_TIMEOUT, is_over)
                .await?;
            if !is_over(&after) {
                return Err(ClientError::Protocol(format!(
                    "set config did not persist (before={}, expected={preset}, after={})",
                    before.preset, after.preset
                )));
            }
            if after.preset == preset {
                self.set_loading(None);
            }
            let is_loaded = loads || after.preset != preset;
            self.unfinished()
                .note_selected(playing, after.preset, is_loaded);
            Ok(after)
        }
        .await
    }

    /// Switch preset (0-3) using an explicit device reset mode.
    pub async fn set_config_with_mode(
        &self,
        preset: u8,
        reset_mode: u8,
    ) -> Result<eeprom::MasterStatusRaw, ClientError> {
        let _state_transition_guard = self.state_transition_lock.lock().await;
        self.set_config_with_mode_locked(preset, reset_mode).await
    }

    /// Reset the device and verify that it becomes temporarily unavailable and
    /// then responsive again when the hardware does not return `ResetComplete`.
    async fn reset_with_verification_locked(&self) -> Result<(), ClientError> {
        self.invalidate_readback_for_command(&commands::reset())
            .await;
        let _levels = self.queue.pause_levels();
        let disconnect_epoch = self.queue.disconnect_epoch();

        async {
            match self
                .execute_write_with_timeout(
                    commands::reset(),
                    Priority::Critical,
                    RESET_RESPONSE_TIMEOUT,
                    "reset",
                )
                .await
            {
                Ok(()) => {}
                Err(ClientError::Transport(TransportError::Disconnected))
                | Err(ClientError::Transport(TransportError::Timeout))
                | Err(ClientError::Transport(TransportError::Hid(_)))
                | Err(ClientError::Transport(TransportError::Io(_)))
                | Err(ClientError::Timeout) => {
                    tracing::debug!(
                        "reset response dropped during device reset; verifying via master-status recovery"
                    );
                    self.wait_for_reset_recovery_until(self.reset_verify_timeout(), disconnect_epoch)
                        .await?;
                }
                Err(err) => {
                    tracing::warn!("reset command failed before recovery verification: {err}");
                    return Err(err);
                }
            }
            self.unfinished().note_restarted();
            Ok(())
        }
        .await
    }

    /// Reboot the device using the official initialize-all flow semantics:
    /// `EnterBootloader (0x3E)` followed by an expected temporary outage and
    /// master-status recovery.
    async fn reboot_with_verification_locked(&self) -> Result<(), ClientError> {
        self.invalidate_readback_for_command(&commands::enter_bootloader())
            .await;
        let _levels = self.queue.pause_levels();
        let disconnect_epoch = self.queue.disconnect_epoch();

        async {
            match self
                .execute_write_with_timeout(
                    commands::enter_bootloader(),
                    Priority::Critical,
                    RESET_RESPONSE_TIMEOUT,
                    "enter bootloader reboot",
                )
                .await
            {
                Ok(()) => {
                    tracing::debug!(
                        "enter bootloader returned an explicit response; verifying recovery"
                    );
                }
                Err(ClientError::Transport(TransportError::Timeout))
                | Err(ClientError::Transport(TransportError::Disconnected))
                | Err(ClientError::Transport(TransportError::Hid(_)))
                | Err(ClientError::Transport(TransportError::Io(_)))
                | Err(ClientError::Timeout) => {
                    tracing::debug!(
                        "enter bootloader response dropped during reboot; verifying via master-status recovery"
                    );
                }
                Err(err) => {
                    tracing::warn!("reboot command failed before recovery verification: {err}");
                    return Err(err);
                }
            }

            if let Err(err) = self
                .wait_for_reset_recovery_until(self.reset_verify_timeout(), disconnect_epoch)
                .await
            {
                tracing::warn!("reboot recovery verification failed: {err}");
                return Err(err);
            }
            let mut work = self.unfinished();
            work.note_restarted();
            work.note_start_at(Instant::now().into_std());
            Ok(())
        }
        .await
    }

    /// Reset the device and verify that it becomes temporarily unavailable and
    /// then responsive again when the hardware does not return `ResetComplete`.
    pub async fn reset_with_verification(&self) -> Result<(), ClientError> {
        let _state_transition_guard = self.state_transition_lock.lock().await;
        self.reset_with_verification_locked().await
    }

    /// Set source by index.
    pub async fn set_source(&self, source: u8) -> Result<(), ClientError> {
        let before = self.get_master_status().await?;
        if before.source == source {
            return Ok(());
        }

        let _levels = self.queue.pause_levels();

        async {
            self.execute_write(commands::set_source(source), Priority::High, "set source")
                .await?;
            let after = self
                .wait_for_master_status_until(MASTER_STATUS_VERIFY_TIMEOUT, |master| {
                    master.source == source
                })
                .await?;

            if after.source == source {
                Ok(())
            } else {
                Err(ClientError::Protocol(format!(
                    "set source did not persist (before={}, expected={}, after={})",
                    before.source, source, after.source
                )))
            }
        }
        .await
    }

    /// Whether the Dirac Live filters are on, `None` on a model without them.
    pub async fn dirac_enabled(&self, priority: Priority) -> Result<Option<bool>, ClientError> {
        if !self.profile.has_dirac {
            return Ok(None);
        }
        let request = commands::read_flash(0xFF, 0xE0, 1);
        match self.queue.execute(request, priority).await? {
            Response::FlashData(data) if !data.is_empty() => Ok(Some(data[0] == 0)),
            other => Err(ClientError::Protocol(format!("Dirac state: {other}"))),
        }
    }

    /// Set Dirac bypass state.
    pub async fn set_dirac_bypass(&self, bypass: bool) -> Result<(), ClientError> {
        if !self.profile.has_dirac {
            return Err(ClientError::Unsupported);
        }
        self.execute_write(
            commands::dirac_bypass(bypass),
            Priority::High,
            "set dirac bypass",
        )
        .await
    }

    /// Restore output mute values only if device/preset continuity still matches.
    /// Queue serialization covers raw bridge commands too; no replay after lost ACK.
    pub async fn restore_output_mutes_if_snapshot(
        &self,
        values: &[(u8, bool)],
        expected: &str,
    ) -> Result<(), ClientError> {
        if values.is_empty()
            || expected.is_empty()
            || expected.len() > 256
            || !expected.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return Err(ClientError::Protocol(
                "invalid conditional mute restoration".into(),
            ));
        }
        let table = self.profile.dsp_table.ok_or(ClientError::Unsupported)?;
        let mut seen = HashSet::new();
        let mut payloads = Vec::with_capacity(values.len());
        for &(index, muted) in values {
            if !seen.insert(index) {
                return Err(ClientError::Protocol("duplicate output index".into()));
            }
            let output = table
                .outputs
                .get(index as usize)
                .ok_or_else(|| ClientError::Protocol("invalid output index".into()))?;
            let payload = match self.profile.dialect.value_format {
                ValueFormat::Float32 => commands::write_dsp_u32_le_with_ctrl(
                    output.mute,
                    if muted { 1 } else { 2 },
                    0x80,
                ),
                ValueFormat::FixedPoint => commands::write_dsp(
                    output.mute,
                    if muted { 0.0 } else { 1.0 },
                    true,
                    &self.profile.dialect,
                ),
            };
            payloads.push(payload);
        }
        // Observe a changed device-selected preset before queueing any restoration.
        let started_in = self.get_master_status().await?.preset;
        for payload in &payloads {
            self.renew_tokens_for(payload).await?;
            self.invalidate_config_readback_for_write(payload).await;
        }
        let responses = match self
            .queue
            .execute_batch_with_snapshot(payloads.clone(), Priority::Critical, expected)
            .await
        {
            Ok(responses) => responses,
            Err(err) => {
                // Earlier mutes in the batch may have been written, into the
                // preset that was active when the restore began.
                self.revoke_snapshot_trust(started_in).await;
                self.invalidate_active_snapshot_readback().await;
                return Err(err.into());
            }
        };
        if self.queue.snapshot_token().as_deref() != Some(expected) {
            self.invalidate_readback_knowledge().await;
            return Err(TransportError::PreconditionFailed.into());
        }
        for (payload, response) in payloads.iter().zip(responses) {
            let done = Self::ensure_write_response(response, "conditional output mute restoration");
            if done.is_err() {
                self.revoke_trust_after_failed_write(payload).await;
            }
            done?;
            self.mirror_raw_command_if_success(payload, &[commands::RESP_OK])
                .await;
        }
        if self.queue.snapshot_token().as_deref() != Some(expected) {
            self.invalidate_readback_knowledge().await;
            return Err(TransportError::PreconditionFailed.into());
        }
        Ok(())
    }

    /// Mute or unmute a channel.
    pub async fn set_channel_mute(&self, addr: u16, muted: bool) -> Result<(), ClientError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            let on = if muted { 0.0 } else { 1.0 };
            return self.write_dsp(addr, on, true).await;
        }
        let word = if muted { 1 } else { 2 };
        self.write_switch(Kind::Mute, addr, word, true, "set channel mute")
            .await
    }

    /// Set the gain of a channel or a route. Without `save`, a float32 device
    /// drops it with the next preset change.
    pub async fn set_channel_gain(
        &self,
        addr: u16,
        db: f32,
        save: bool,
    ) -> Result<(), ClientError> {
        require_finite(&[db], "gain")?;
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            let linear = 10f64.powf(f64::from(db) / 20.0) as f32;
            return self.write_dsp(addr, linear, true).await;
        }
        self.write_dsp(addr, db, save).await?;
        self.confirm(Kind::Gain, addr, "set channel gain").await
    }

    fn route(&self, input: u8, output: u8) -> Result<Route, ClientError> {
        let table = self.profile.dsp_table.ok_or(ClientError::Unsupported)?;
        table.routing.route(input, output).ok_or_else(|| {
            ClientError::OutOfRange(format!(
                "routing index ({input}, {output}) out of range (max {}x{})",
                table.routing.inputs(),
                table.routing.outputs()
            ))
        })
    }

    /// Set the gain of a route; see [`Self::set_channel_gain`].
    pub async fn set_routing_gain(
        &self,
        input: u8,
        output: u8,
        gain_db: f32,
        save: bool,
    ) -> Result<(), ClientError> {
        let addr = self
            .route(input, output)?
            .gain
            .ok_or(ClientError::Unsupported)?;
        self.set_channel_gain(addr, gain_db, save).await
    }

    /// Switch one input->output route on or off without touching its gain.
    /// See [`Self::set_channel_gain`] for `save`.
    pub async fn set_routing_enabled(
        &self,
        input: u8,
        output: u8,
        enabled: bool,
        save: bool,
    ) -> Result<(), ClientError> {
        let addr = self.route(input, output)?.status;
        self.set_route_enabled(addr, enabled, save).await
    }

    /// Switch the route at `addr`.
    pub(crate) async fn set_route_enabled(
        &self,
        addr: u16,
        enabled: bool,
        save: bool,
    ) -> Result<(), ClientError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            let on = if enabled { 1.0 } else { 0.0 };
            return self.write_dsp(addr, on, true).await;
        }
        let word = if enabled { 2 } else { 1 };
        self.write_switch(Kind::Route, addr, word, save, "set routing status")
            .await
    }

    /// Set per-cell polarity inversion for the main routing matrix.
    ///
    /// Only DSP_110 (Flex Eight), DSP_113 / DSP_115 (Flex HT/HTx) and the
    /// C-DSP 8x12 v2 have this. Returns [`ClientError::Unsupported`] for other
    /// families.
    pub async fn set_routing_polarity(
        &self,
        input: u8,
        output: u8,
        inverted: bool,
    ) -> Result<(), ClientError> {
        let addr = self
            .route(input, output)?
            .polarity
            .ok_or(ClientError::Unsupported)?;
        self.set_invert(addr, inverted).await
    }

    pub fn supports_bass_management(&self) -> bool {
        self.bm_matrix(BmMixer::Output).is_ok()
    }

    fn bm_matrix(&self, mixer: BmMixer) -> Result<RoutingMatrix, ClientError> {
        let table = self.profile.dsp_table;
        table
            .and_then(|table| table.bm_mixer(mixer))
            .ok_or(ClientError::Unsupported)
    }

    /// The mute and gain addresses of a bass-management channel.
    fn bm_channel(&self, ch: u8) -> Result<(u16, u16), ClientError> {
        self.bm_matrix(BmMixer::Bass)?;
        let table = self.profile.dsp_table;
        let input = table.and_then(|table| table.inputs.get(usize::from(ch)));
        input
            .and_then(|input| input.mute.zip(input.gain))
            .ok_or_else(|| ClientError::OutOfRange(format!("bm channel {ch} out of range")))
    }

    /// Read what one input adds to the bass sum.
    pub async fn read_bm_channel(&self, ch: u8) -> Result<BmChannelConfig, ClientError> {
        self.bm_channel(ch)?;
        let settings = |profile: &DeviceProfile| reading::bm_channel_settings(profile, ch);
        let contents = self.read_bm(settings).await?.0;
        reading::bm_channel(&self.profile, &contents, ch).ok_or(ClientError::Unsupported)
    }

    /// A device that is gone fails with that error, not with the first setting's.
    async fn read_bm(
        &self,
        settings: impl Fn(&DeviceProfile) -> Vec<Setting>,
    ) -> Result<(PresetShadowState, ConfigReadback), ClientError> {
        let mut reading = self.read_active(settings).await?;
        let mut readback = ConfigReadback::default();
        reading.report_to(&mut readback);
        if let Some(error) = readback.fields.iter().find_map(|field| field.error.clone()) {
            self.get_master_status().await?;
            return Err(ClientError::Protocol(error));
        }
        Ok((reading.contents, readback))
    }

    /// Set what one input adds to the bass sum; only the fields `patch` has.
    pub async fn set_bm_channel(&self, ch: u8, patch: BmChannelPatch) -> Result<(), ClientError> {
        let (mute, gain) = self.bm_channel(ch)?;
        if patch.muted == Some(true) {
            self.set_channel_mute(mute, true).await?;
        }
        if let Some(gain_db) = patch.gain_db {
            self.set_channel_gain(gain, gain_db, true).await?;
        }
        if patch.muted == Some(false) {
            self.set_channel_mute(mute, false).await?;
        }
        Ok(())
    }

    fn bm_cell(&self, mixer: BmMixer, row: u8, col: u8) -> Result<Route, ClientError> {
        let matrix = self.bm_matrix(mixer)?;
        matrix.route(row, col).ok_or_else(|| {
            ClientError::OutOfRange(format!(
                "bm mixer cell ({row},{col}) out of range ({}x{})",
                matrix.inputs(),
                matrix.outputs()
            ))
        })
    }

    /// Read one cell of a bass-management matrix.
    pub async fn read_bm_mixer_cell(
        &self,
        mixer: BmMixer,
        row: u8,
        col: u8,
    ) -> Result<BmMixerCellConfig, ClientError> {
        self.bm_cell(mixer, row, col)?;
        let settings = |profile: &DeviceProfile| reading::bm_row_settings(profile, mixer, row);
        let contents = self.read_bm(settings).await?.0;
        let cells = reading::bm_row(&self.profile, &contents, mixer, row);
        let mut cells = cells.into_iter().filter(|cell| cell.col == col);
        cells.next().ok_or(ClientError::Unsupported)
    }

    /// Set one cell of a bass-management matrix; only the fields `patch` has.
    pub async fn set_bm_mixer_cell(
        &self,
        mixer: BmMixer,
        row: u8,
        col: u8,
        patch: BmMixerCellPatch,
    ) -> Result<(), ClientError> {
        let cell = self.bm_cell(mixer, row, col)?;
        if patch.polarity_inverted.is_some() && cell.polarity.is_none() {
            return Err(ClientError::Unsupported);
        }
        if patch.enabled == Some(false) {
            self.set_route_enabled(cell.status, false, true).await?;
        }
        if let (Some(gain_db), Some(addr)) = (patch.gain_db, cell.gain) {
            self.set_channel_gain(addr, gain_db, true).await?;
        }
        if let (Some(inverted), Some(addr)) = (patch.polarity_inverted, cell.polarity) {
            self.set_invert(addr, inverted).await?;
        }
        if patch.enabled == Some(true) {
            self.set_route_enabled(cell.status, true, true).await?;
        }
        Ok(())
    }

    /// Read the whole bass management: the channels and both matrices.
    pub async fn read_bass_management_state(&self) -> Result<BmStateConfig, ClientError> {
        self.bm_matrix(BmMixer::Bass)?;
        let (contents, readback) = self.read_bm(reading::bass_management_settings).await?;
        let state = reading::bass_management(&self.profile, &contents);
        state
            .map(|state| BmStateConfig {
                readback: Some(readback),
                ..state
            })
            .ok_or(ClientError::Unsupported)
    }

    /// Write biquad coefficients to a PEQ band or crossover filter.
    pub async fn write_biquad(&self, addr: u16, coeffs: &[f32; 5]) -> Result<(), ClientError> {
        accept(biquad::refusal(coeffs))?;
        self.execute_write(
            commands::write_biquad(addr, coeffs, &self.profile.dialect),
            Priority::High,
            "write biquad",
        )
        .await?;
        self.note_coefficients(addr, *coeffs).await;
        Ok(())
    }

    /// Set PEQ bypass state.
    pub async fn bypass_filter(&self, addr: u16, bypass: bool) -> Result<(), ClientError> {
        self.execute_write(
            commands::bypass_filter(addr, bypass, &self.profile.dialect),
            Priority::High,
            "set peq bypass",
        )
        .await?;
        self.note_filter_bypass(addr, bypass).await;
        self.keep_out_of_measurement(addr).await;
        Ok(())
    }

    /// Switch several filters to bypass or back, on most models at once.
    pub async fn bypass_filters(&self, addrs: &[u16], bypass: bool) -> Result<(), ClientError> {
        for write in self.profile.bypass_filters(addrs, bypass) {
            self.execute_write(write, Priority::High, "set peq bypass")
                .await?;
        }
        for &addr in addrs {
            self.note_filter_bypass(addr, bypass).await;
            self.keep_out_of_measurement(addr).await;
        }
        Ok(())
    }

    /// Set the polarity of a channel or a route.
    pub async fn set_invert(&self, addr: u16, inverted: bool) -> Result<(), ClientError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            let write = commands::write_polarity(addr, inverted, &self.profile.dialect);
            return self
                .execute_write(write, Priority::High, "set invert")
                .await;
        }
        self.write_switch(
            Kind::Polarity,
            addr,
            u16::from(inverted),
            true,
            "set invert",
        )
        .await
    }

    /// Write DSP parameter.
    pub async fn write_dsp(&self, addr: u16, value: f32, save: bool) -> Result<(), ClientError> {
        require_finite(&[value], "DSP parameter")?;
        accept(harmful::refused_value(&self.profile, addr, value))?;
        self.execute_write(
            commands::write_dsp(addr, value, save, &self.profile.dialect),
            Priority::High,
            "write dsp",
        )
        .await?;
        if self.profile.dialect.value_format == ValueFormat::Float32 {
            self.note_word(addr, value.to_bits(), save).await;
        }
        Ok(())
    }

    /// Set a float value of a compressor.
    pub async fn set_compressor_value(&self, addr: u16, value: f32) -> Result<(), ClientError> {
        self.write_dsp(addr, value, true).await?;
        let table = self.profile.dsp_table;
        let compressor = table.and_then(|table| table.compressor_at(addr));
        let kind = if compressor.is_some_and(|compressor| compressor.threshold == addr) {
            Kind::Threshold
        } else {
            Kind::CompressorValue
        };
        self.confirm(kind, addr, "set compressor").await
    }

    /// Write a raw 32-bit DSP/config parameter word.
    pub async fn write_dsp_u32(
        &self,
        addr: u16,
        value: u32,
        save: bool,
    ) -> Result<(), ClientError> {
        self.execute_write(
            commands::write_dsp_u32(addr, value, save),
            Priority::High,
            "write dsp u32",
        )
        .await
    }

    /// Set a switch of a float32 model. Without `save`, the device drops it
    /// with the next preset change.
    async fn write_switch(
        &self,
        kind: Kind,
        addr: u16,
        word: u16,
        save: bool,
        what: &str,
    ) -> Result<(), ClientError> {
        let word = u32::from(word);
        let control = if save { 0x80 } else { 0xA0 };
        let write = commands::write_dsp_u32_le_with_ctrl(addr, word, control);
        self.execute_write(write, Priority::High, what).await?;
        self.note_word(addr, word, save).await;
        self.confirm(kind, addr, what).await
    }

    /// Switch a FIR filter or compressor off or on.
    pub async fn set_status_bypass(&self, addr: u16, bypass: bool) -> Result<(), ClientError> {
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            let off = if bypass { 1.0 } else { 0.0 };
            return self.write_dsp(addr, off, true).await;
        }
        let word = if bypass { 3 } else { 2 };
        self.write_switch(Kind::Bypass, addr, word, true, "set bypass status")
            .await
    }

    /// Write a linked-int 32-bit DSP/config parameter word.
    pub async fn write_dsp_linked_u32(
        &self,
        addr: u16,
        value: u32,
        linked_addrs: &[u16],
    ) -> Result<(), ClientError> {
        self.execute_write(
            commands::write_dsp_linked_u32(addr, value, linked_addrs),
            Priority::High,
            "write dsp linked u32",
        )
        .await
    }

    /// Read float values from DSP memory.
    pub async fn read_floats(&self, addr: u16, count: u8) -> Result<Vec<f32>, ClientError> {
        self.parameter_read(self.read_floats_within(addr, count, Priority::Normal, READ_TIMEOUT))
            .await
    }

    /// The fixed-point models may not answer parameter reads at all. One that
    /// goes unanswered ends the reading of a configuration there: at 5 s for
    /// each value it would take many minutes.
    async fn parameter_read<T>(
        &self,
        read: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        if self.unanswered_parameter.load(Ordering::Relaxed) {
            return Err(TransportError::Timeout.into());
        }
        let result = read.await;
        if self.profile.dialect.value_format == ValueFormat::FixedPoint
            && matches!(result, Err(ClientError::Transport(TransportError::Timeout)))
        {
            self.unanswered_parameter.store(true, Ordering::Relaxed);
        }
        result
    }

    async fn read_floats_within(
        &self,
        addr: u16,
        count: u8,
        priority: Priority,
        timeout: Duration,
    ) -> Result<Vec<f32>, ClientError> {
        let resp = self
            .queue
            .execute_with_timeout(
                commands::read_floats(addr, count, &self.profile.dialect),
                priority,
                timeout,
            )
            .await?;
        match resp {
            Response::Floats(values) => Ok(values),
            other => Err(ClientError::Protocol(format!("read settings: {other}"))),
        }
    }

    /// Read typed 32-bit DSP/config parameter words.
    pub async fn read_param_words(&self, addr: u16, count: u8) -> Result<Vec<u32>, ClientError> {
        let req = commands::read_floats(addr, count, &self.profile.dialect);
        let raw = self.read_parameters_raw(&req).await?;
        commands::parse_param_words_response_for_request(&req, &raw).ok_or_else(|| {
            let answer = commands::parse_response_for_request(&req, &raw, &self.profile.dialect);
            ClientError::Protocol(format!("read settings: {answer}"))
        })
    }

    async fn read_parameters_raw(&self, request: &[u8]) -> Result<Vec<u8>, ClientError> {
        self.parameter_read(async {
            Ok(self
                .queue
                .execute_typed_raw_with_timeout(request.to_vec(), Priority::Normal, READ_TIMEOUT)
                .await?)
        })
        .await
    }

    /// Read the verify-program status byte (0xFFA3) and return it.
    ///
    /// Mirrors Device Console's `verifyProgram()` flow: after a preset save
    /// the device writes a status code into [`eeprom::VERIFY_PROGRAM_ADDR`];
    /// values `<= 0x0D` mean the flash block was persisted cleanly.
    pub async fn read_verify_program_status(&self) -> Result<u8, ClientError> {
        let (hi, lo) = eeprom::VERIFY_PROGRAM_ADDR;
        let resp = self
            .queue
            .execute(commands::read_flash(hi, lo, 1), Priority::Critical)
            .await?;
        match resp {
            Response::FlashData(data) if !data.is_empty() => Ok(data[0]),
            other => Err(ClientError::Protocol(format!("verifyProgram: {other}"))),
        }
    }

    /// Manual reboot of the MiniDSP unit.
    pub async fn reboot_device(&self) -> Result<(), ClientError> {
        let _state_transition_guard = self.state_transition_lock.lock().await;
        self.reboot_with_verification_locked().await
    }

    /// Read raw bytes from the device's full flash-address space.
    pub async fn read_flash_full_addr(&self, addr: u32, count: u8) -> Result<Vec<u8>, ClientError> {
        let request = commands::read_flash_full_addr(addr, count);
        let resp = self
            .queue
            .execute_with_timeout(request, Priority::Normal, READ_TIMEOUT)
            .await?;
        match resp {
            Response::FlashData(data) => Ok(data),
            other => Err(ClientError::Protocol(format!("flash read: {other}"))),
        }
    }

    /// Set the delay of an output. Without `save`, a float32 device drops it
    /// with the next preset change.
    pub async fn set_channel_delay_samples(
        &self,
        addr: u16,
        samples: u32,
        save: bool,
    ) -> Result<(), ClientError> {
        let write = |save| commands::write_dsp_delay(addr, samples, save, &self.profile.dialect);
        if self.profile.dialect.value_format == ValueFormat::FixedPoint {
            return self
                .execute_write(write(true), Priority::High, "write dsp delay")
                .await;
        }
        self.execute_write(write(save), Priority::High, "write dsp delay")
            .await?;
        self.note_word(addr, samples.min(u32::from(u16::MAX)), save)
            .await;
        self.confirm(Kind::Delay, addr, "set channel delay").await
    }

    /// Ask the device for `settings` and put its answers together with what is
    /// remembered.
    pub(crate) async fn read_settings(&self, settings: Vec<Setting>, from_device: bool) -> Reading {
        let has_stopped = self.has_stopped().await;
        let mut answers = Answers::default();
        for (addr, count) in reading::reads(&self.profile, &settings) {
            let words = if has_stopped {
                Err(STANDS_STILL.to_string())
            } else {
                let words = self.read_param_words(addr, count).await;
                words.map_err(|error| error.to_string())
            };
            answers.add((addr, count), words);
        }
        let memory = Memory {
            from_device,
            ..self.memory(&settings).await
        };
        Reading::new(&self.profile, settings, &answers, &memory)
    }

    async fn memory(&self, settings: &[Setting]) -> Memory {
        let addresses = || settings.iter().map(|setting| setting.addr);
        let mut fresh = HashSet::new();
        for known in [&self.scalar_readback_known, &self.selector_readback_known] {
            let known = known.lock().await;
            fresh.extend(addresses().filter(|addr| known.contains(addr)));
        }
        let mut fresh_bypasses = HashSet::new();
        let filters = self.peq_readback_known.lock().await;
        for addr in addresses() {
            let (coefficients, bypass) = filters.get(&addr).copied().unwrap_or_default();
            fresh.extend(coefficients.then_some(addr));
            fresh_bypasses.extend(bypass.then_some(addr));
        }
        drop(filters);
        Memory {
            from_device: false,
            filters: reading::entries(&*self.peq_shadow.lock().await, settings),
            scalars: reading::entries(&*self.scalar_shadow.lock().await, settings),
            selectors: reading::entries(&*self.selector_shadow.lock().await, settings),
            fresh,
            fresh_bypasses,
        }
    }

    fn writes(&self) -> (u64, u64) {
        let writes = self.preset_writes.load(Ordering::Relaxed);
        (writes, self.queue.volatile_epoch())
    }

    fn set_loading(&self, until: Option<Instant>) {
        *self.loading_until.lock().unwrap_or_else(|e| e.into_inner()) = until;
    }

    /// Until a preset selected elsewhere is loaded, the device reports values of
    /// the previous one.
    async fn wait_until_loaded(&self) {
        let is_loading = || {
            let until = self.loading_until.lock().unwrap_or_else(|e| e.into_inner());
            until.is_some_and(|until| Instant::now() < until)
        };
        while is_loading() {
            tokio::time::sleep(LOADING_POLL).await;
        }
    }

    /// Read settings of the active preset. If the device reports something else
    /// than is remembered, another program has changed the preset, and what was
    /// stored about it doesn't count any more.
    async fn read_active(
        &self,
        settings: impl Fn(&DeviceProfile) -> Vec<Setting>,
    ) -> Result<Reading, ClientError> {
        self.wait_until_loaded().await;
        let active = *self.active_preset.lock().await;
        self.synchronize_readback_epoch().await;
        let is_stored = self.refresh_active_preset().await?;
        let mut comparison = Comparison::new(self);
        let (reading, changed) = loop {
            self.synchronize_readback_epoch().await;
            let settings = settings(&self.profile);
            let reading = self.read_settings(settings, is_stored).await;
            if let Some(changed) = comparison.judge(!reading.outdated.is_empty()) {
                break (reading, changed);
            }
        };
        if let Some(active) = active
            && changed
            && !is_stored
            && self.get_master_status().await?.preset == active
        {
            let paths: Vec<&str> = reading.outdated.iter().map(|(_, path)| &path[..]).collect();
            tracing::warn!(
                "preset {active} was changed by another program ({}); what was stored about it is not used",
                paths.join(", ")
            );
            self.revoke_snapshot_trust(active).await;
            for &(addr, _) in &reading.outdated {
                self.forget_setting(addr).await;
            }
        }
        Ok(reading)
    }

    async fn forget_setting(&self, addr: u16) {
        self.scalar_shadow.lock().await.remove(&addr);
        self.temporary.lock().await.remove(&addr);
        self.scalar_readback_known.lock().await.remove(&addr);
        self.selector_shadow.lock().await.remove(&addr);
        self.selector_readback_known.lock().await.remove(&addr);
        if let Some(filter) = self.peq_shadow.lock().await.get_mut(&addr) {
            filter.coeffs = biquad::BYPASS;
        }
        if let Some(known) = self.peq_readback_known.lock().await.get_mut(&addr) {
            known.0 = false;
        }
    }

    /// Fail if the device reports something else than was just written to
    /// `addr`; then that setting isn't known any more.
    async fn confirm(&self, kind: Kind, addr: u16, what: &str) -> Result<(), ClientError> {
        let setting = Setting {
            path: String::new(),
            addr,
            kind,
        };
        let mut comparison = Comparison::new(self);
        let difference = loop {
            let settings = vec![setting.clone()];
            let mut answers = Answers::default();
            for (addr, count) in reading::reads(&self.profile, &settings) {
                let words = self.read_param_words(addr, count).await?;
                answers.add((addr, count), Ok(words));
            }
            let memory = self.memory(&settings).await;
            let reading = Reading::new(&self.profile, settings, &answers, &memory);
            let difference = reading.differences().pop();
            match comparison.judge(difference.is_some()) {
                None => {}
                Some(false) => return Ok(()),
                Some(true) => break difference.unwrap_or_default(),
            }
        };
        self.forget_setting(addr).await;
        self.invalidate_active_snapshot_readback().await;
        Err(ClientError::Protocol(format!(
            "{what} at addr {addr} did not persist{difference}"
        )))
    }

    /// Reset every PEQ band on every input and output channel to the
    /// passthrough identity biquad and clear all bypass flags. This matches
    /// the official Device Console "Initialize to default Settings" action,
    /// which writes the same identity biquad (`<dec>1,0,0,0,0</dec>`) to
    /// every PEQ slot per
    /// `protocol/assets/audio_firmware/{family}/DSP_default_parameters.xml`
    /// `<filter name="PEQ_*_*">` defaults.
    ///
    /// Returns the number of bands that were touched.
    pub async fn reset_all_peq_to_defaults(&self) -> Result<usize, ClientError> {
        let table = self.profile.dsp_table.ok_or(ClientError::Unsupported)?;
        let inputs = table.inputs.iter().flat_map(|input| input.peq);
        let outputs = table.outputs.iter().flat_map(|output| output.peq);
        let bands: Vec<u16> = inputs.chain(outputs).map(|band| band.addr).collect();
        let mut watch = self.watch_preset(None).await?;
        self.bypass_filters(&bands, true).await?;
        watch.check().await?;
        for &band in &bands {
            self.write_biquad(band, &biquad::BYPASS).await?;
            watch.check().await?;
        }
        self.bypass_filters(&bands, false).await?;
        watch.confirm().await?;
        Ok(bands.len())
    }

    /// Send raw command payload. For advanced/raw access.
    pub async fn raw_command(
        &self,
        payload: Vec<u8>,
        priority: Priority,
    ) -> Result<Response, ClientError> {
        self.renew_tokens_for(&payload).await?;
        Ok(self.queue.execute(payload, priority).await?)
    }

    /// Access the command queue directly.
    pub fn queue(&self) -> &Arc<CommandQueue> {
        &self.queue
    }

    /// Override the device profile (for --force-kind).
    pub async fn override_profile(&mut self, profile: DeviceProfile) {
        self.queue.set_dialect(profile.dialect).await;
        self.profile = profile;
    }

    /// Bypass every PEQ band, remembering which bands already were bypassed.
    /// Refused while a measurement is active, and when the current switches
    /// aren't known: the 2x4 HD can't be asked for them, and guessing would
    /// activate filters the user had switched off.
    pub async fn enter_measurement_mode(&self) -> Result<(), ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        let table = self.profile.dsp_table.ok_or(ClientError::Unsupported)?;
        self.synchronize_readback_epoch().await;
        if let Some(saved) = self.saved_peq.lock().await.as_ref() {
            return Err(ClientError::Conflict(format!(
                "measurement mode is already active on preset {}",
                saved.preset
            )));
        }
        let mut watch = self.watch_preset_locked(None).await?;
        let preset = watch.preset;
        let is_stored = self.refresh_active_preset().await?;

        let mut bands = Vec::new();
        {
            let trusted = is_stored || self.trusted_snapshot_presets.lock().await.contains(&preset);
            let known = self.peq_readback_known.lock().await;
            let shadow = self.peq_shadow.lock().await;
            let peq = table
                .inputs
                .iter()
                .flat_map(|input| input.peq)
                .chain(table.outputs.iter().flat_map(|output| output.peq));
            for band in peq {
                match shadow.get(&band.addr) {
                    Some(entry)
                        if trusted || known.get(&band.addr).is_some_and(|known| known.1) =>
                    {
                        bands.push((band.addr, entry.bypass));
                    }
                    _ => {
                        return Err(ClientError::Conflict(
                            "it isn't known which filters of this preset are bypassed; import a snapshot, reset the filters or write them with their bypass state first"
                                .into(),
                        ));
                    }
                }
            }
        }

        *self.saved_peq.lock().await = Some(SavedPeqState {
            preset,
            bands: bands.clone(),
        });
        let bypassed: Vec<_> = bands.iter().map(|&(addr, _)| (addr, true)).collect();
        self.write_peq_bypass(&mut watch, &bypassed, "enter measurement mode")
            .await?;
        tracing::info!("measurement mode: bypassed {} PEQ bands", bands.len());
        Ok(())
    }

    /// Put back the bypass switches saved by `enter_measurement_mode`. They
    /// stay saved until every write succeeded.
    pub async fn restore_measurement_mode(&self) -> Result<(), ClientError> {
        let _transition = self.state_transition_lock.lock().await;
        let saved = self
            .saved_peq
            .lock()
            .await
            .clone()
            .ok_or_else(|| ClientError::Conflict("measurement mode is not active".into()))?;
        let mut watch = self.watch_preset_locked(None).await?;
        let preset = watch.preset;
        if preset != saved.preset {
            return Err(ClientError::Conflict(format!(
                "measurement mode was entered on preset {}, but preset {preset} is active",
                saved.preset
            )));
        }
        self.write_peq_bypass(&mut watch, &saved.bands, "restore measurement mode")
            .await?;
        *self.saved_peq.lock().await = None;
        tracing::info!("measurement mode: restored {} PEQ bands", saved.bands.len());
        Ok(())
    }

    /// Check if measurement mode is active.
    pub async fn has_saved_measurement_state(&self) -> bool {
        self.saved_peq.lock().await.is_some()
    }

    /// A switch written on purpose during a measurement keeps its new value
    /// when the measurement ends.
    pub(super) async fn keep_out_of_measurement(&self, addr: u16) {
        let active = *self.active_preset.lock().await;
        let mut saved = self.saved_peq.lock().await;
        if let Some(state) = saved.as_mut().filter(|state| active == Some(state.preset)) {
            state.bands.retain(|&(band, _)| band != addr);
            if state.bands.is_empty() {
                *saved = None;
            }
        }
    }

    /// Every filter is bypassed during a measurement. A copy made meanwhile
    /// would lose which ones the user had switched on.
    pub(crate) async fn refuse_while_measuring(
        &self,
        copied: impl Fn(u8) -> bool,
    ) -> Result<(), ClientError> {
        match self.saved_peq.lock().await.as_ref() {
            Some(saved) if copied(saved.preset) => Err(ClientError::Conflict(format!(
                "measurement mode is active on preset {}; end it first",
                saved.preset
            ))),
            _ => Ok(()),
        }
    }

    pub async fn refuse_copy_of_measurement(&self) -> Result<(), ClientError> {
        self.refuse_while_measuring(|preset| preset == commands::COPIED_PRESET)
            .await
    }

    pub(crate) async fn end_measurement_if(&self, replaced: impl Fn(u8) -> bool) {
        self.saved_peq
            .lock()
            .await
            .take_if(|state| replaced(state.preset));
    }

    async fn write_peq_bypass(
        &self,
        watch: &mut PresetWatch<'_>,
        bands: &[(u16, bool)],
        context: &str,
    ) -> Result<(), ClientError> {
        for &(addr, bypass) in bands {
            let write = commands::bypass_filter(addr, bypass, &self.profile.dialect);
            self.execute_write(write, Priority::Critical, context)
                .await?;
            self.note_filter_bypass(addr, bypass).await;
            watch.check().await?;
        }
        watch.confirm().await
    }

    pub(super) async fn invalidate_readback_for_command(&self, payload: &[u8]) {
        let Some(&command) = payload.first() else {
            return;
        };
        let replaces = commands::invalidates_config_readback(command);
        if replaces && command != commands::CMD_COPY_PRESET
            || command == commands::CMD_RELOAD_DSP_PARAM
        {
            self.forget_temporary().await;
        }
        if !replaces {
            return;
        }
        self.invalidate_readback_knowledge().await;
        // Switching, reloading, resetting or rebooting leaves the stored presets
        // as they were, so their trust stays. A copy replaces all but the first.
        if payload.first() == Some(&commands::CMD_COPY_PRESET) {
            for slot in commands::COPIED_PRESET + 1..self.profile.presets {
                self.revoke_snapshot_trust(slot).await;
            }
        }
    }

    pub(super) async fn invalidate_readback_knowledge(&self) {
        self.peq_readback_known.lock().await.clear();
        self.scalar_readback_known.lock().await.clear();
        self.selector_readback_known.lock().await.clear();
    }

    /// Read the active preset and the master settings.
    pub async fn read_device_config(&self) -> Result<DeviceConfig, ClientError> {
        Ok(self.read_device(reading::config_settings).await?.0)
    }

    /// The device's configuration, and of the active preset `settings` as a
    /// backup holds them. The report covers all of them.
    pub(crate) async fn read_device(
        &self,
        settings: impl Fn(&DeviceProfile) -> Vec<Setting>,
    ) -> Result<(DeviceConfig, PresetShadowState), ClientError> {
        self.unanswered_parameter.store(false, Ordering::Relaxed);
        let read_epoch = self.synchronize_readback_epoch().await;
        let master_raw = self.get_master_status().await?;
        let snapshot_token = self.queue.snapshot_token();
        let mut readback = ConfigReadback::default();
        for field in ["preset", "source", "volume", "mute"] {
            readback.record(
                format!("master_status.{field}"),
                ConfigReadbackSource::Device,
                None,
            );
        }
        let source_name = self
            .profile
            .sources
            .name_for_index(master_raw.source)
            .to_string();
        let dirac = self.dirac_enabled(Priority::Normal).await;
        if self.profile.has_dirac {
            let (source, error) = match &dirac {
                Ok(_) => (ConfigReadbackSource::Device, None),
                Err(error) => (ConfigReadbackSource::Unavailable, Some(error.to_string())),
            };
            readback.record("master_status.dirac", source, error);
        }
        let master_status = MasterStatusView {
            preset: master_raw.preset,
            source: source_name,
            volume: master_raw.volume_db(),
            mute: master_raw.is_muted(),
            dirac: dirac.unwrap_or_default(),
        };
        let mut reading = self.read_active(settings).await?;
        reading.report_to(&mut readback);
        let (inputs, outputs) = reading::config_channels(&self.profile, &reading.contents);
        if self.queue.volatile_epoch() != read_epoch {
            self.synchronize_readback_epoch().await;
            readback.invalidate("device reconnected or reloaded its preset during config readback");
        } else if self.queue.snapshot_token() != snapshot_token {
            readback.invalidate("the active preset changed during config readback");
        } else {
            readback.snapshot_token = snapshot_token;
        }
        let config = DeviceConfig {
            readback: Some(readback),
            master_status,
            inputs,
            outputs,
        };
        Ok((config, reading.contents))
    }

    async fn read_meters_with_priority(
        &self,
        addrs: &[u16],
        priority: Priority,
    ) -> Result<Vec<f32>, ClientError> {
        if addrs.is_empty() {
            return Ok(vec![]);
        }
        let mut all_values = Vec::with_capacity(addrs.len());

        // Check if addresses are contiguous for bulk read
        let is_contiguous = addrs.len() <= 14 && addrs.windows(2).all(|w| w[1] == w[0] + 1);

        if is_contiguous {
            all_values.extend(
                self.read_meter_run_best_effort(addrs[0], addrs.len(), priority)
                    .await,
            );
        } else {
            // Find contiguous runs and read each run in bulk
            let mut i = 0;
            while i < addrs.len() {
                let start = i;
                while i + 1 < addrs.len() && addrs[i + 1] == addrs[i] + 1 && (i - start + 1) < 14 {
                    i += 1;
                }
                let count = (i - start + 1).min(14);
                all_values.extend(
                    self.read_meter_run_best_effort(addrs[start], count, priority)
                        .await,
                );
                i += 1;
            }
        }

        Ok(sanitize_meter_values(&all_values))
    }

    async fn read_status_meters_with_priority(
        &self,
        addrs: &[u16],
        priority: Priority,
    ) -> Vec<f32> {
        if self.has_stopped().await {
            return vec![SILENT_METER_DB; addrs.len()];
        }
        match self.read_meters_with_priority(addrs, priority).await {
            Ok(values) => values,
            Err(err) => {
                tracing::warn!(
                    transport = %self.transport_url,
                    ?addrs,
                    ?priority,
                    "status meter read failed, using silence fallback: {err}"
                );
                vec![SILENT_METER_DB; addrs.len()]
            }
        }
    }

    async fn read_meter_run_with_priority(
        &self,
        addr: u16,
        count: usize,
        priority: Priority,
    ) -> Result<Vec<f32>, ClientError> {
        let unanswered = || {
            self.unanswered_levels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        let known = {
            let unanswered = unanswered();
            unanswered.last || unanswered.runs.contains(&(addr, count))
        };
        let timeout = if known {
            UNANSWERED_LEVEL_TIMEOUT
        } else {
            READ_TIMEOUT
        };
        let result = self
            .read_floats_within(addr, count as u8, priority, timeout)
            .await;
        {
            let mut unanswered = unanswered();
            unanswered.last = result.is_err();
            if result.is_err() {
                unanswered.runs.insert((addr, count));
            } else {
                unanswered.runs.remove(&(addr, count));
            }
        }
        let values = result?;
        if values.len() != count {
            return Err(ClientError::Protocol(format!(
                "meter read at addr {addr} returned {} values, expected {count}",
                values.len()
            )));
        }
        Ok(values)
    }

    async fn read_meter_run_best_effort(
        &self,
        addr: u16,
        count: usize,
        priority: Priority,
    ) -> Vec<f32> {
        match self
            .read_meter_run_with_priority(addr, count, priority)
            .await
        {
            Ok(values) => values,
            Err(_) if self.has_stopped().await => vec![SILENT_METER_DB; count],
            Err(err) => {
                tracing::warn!(
                    transport = %self.transport_url,
                    addr,
                    count,
                    ?priority,
                    "bulk meter read failed, retrying per-address: {err}"
                );
                let mut values = Vec::with_capacity(count);
                for offset in 0..count {
                    let current_addr = addr + offset as u16;
                    match self
                        .read_meter_run_with_priority(current_addr, 1, priority)
                        .await
                    {
                        Ok(mut single) => values.push(single.remove(0)),
                        Err(single_err) => {
                            tracing::warn!(
                                transport = %self.transport_url,
                                addr = current_addr,
                                ?priority,
                                "single meter read failed, using silence fallback: {single_err}"
                            );
                            values.push(SILENT_METER_DB);
                        }
                    }
                }
                values
            }
        }
    }
}

fn sanitize_meter_values(values: &[f32]) -> Vec<f32> {
    // SHARC-family meter registers already report dB-like float values.
    // Re-applying log10() here turns valid negative readings like -120 dB
    // into misleading positive numbers (~41.58). Return the raw meter
    // values and only clamp pathological silence / NaN cases.
    values
        .iter()
        .map(|&v| {
            if !v.is_finite() || v <= SILENT_METER_DB || v.abs() < 1e-10 {
                SILENT_METER_DB
            } else {
                v
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

    struct DummyTransport;

    impl crate::transport::Transport for DummyTransport {
        fn send_frame(
            &self,
            _payload: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }

        fn recv_frame(
            &self,
            _timeout_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            Box::pin(async { Err(TransportError::Timeout) })
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }

        fn url(&self) -> String {
            "mock://shadow".into()
        }
    }

    struct DelayedPresetTransport {
        current_preset: Arc<AtomicU8>,
        last_payload: Arc<Mutex<Vec<u8>>>,
        set_config_targets: Arc<Mutex<Vec<u8>>>,
    }

    impl DelayedPresetTransport {
        fn new(initial_preset: u8) -> Self {
            Self {
                current_preset: Arc::new(AtomicU8::new(initial_preset)),
                last_payload: Arc::new(Mutex::new(Vec::new())),
                set_config_targets: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl crate::transport::Transport for DelayedPresetTransport {
        fn send_frame(
            &self,
            payload: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            let payload = payload.to_vec();
            let current_preset = self.current_preset.clone();
            let last_payload = self.last_payload.clone();
            let set_config_targets = self.set_config_targets.clone();

            Box::pin(async move {
                if payload.first().copied() == Some(commands::CMD_SET_CONFIG) && payload.len() >= 2
                {
                    let target = payload[1];
                    set_config_targets.lock().await.push(target);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        current_preset.store(target, Ordering::SeqCst);
                    });
                }

                *last_payload.lock().await = payload;
                Ok(())
            })
        }

        fn recv_frame(
            &self,
            _timeout_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            let current_preset = self.current_preset.clone();
            let last_payload = self.last_payload.clone();

            Box::pin(async move {
                let payload = last_payload.lock().await.clone();
                match payload.first().copied() {
                    Some(commands::CMD_SET_CONFIG) => Ok(payload),
                    Some(commands::CMD_READ_FLASH)
                        if payload.len() >= 4
                            && payload[1] == eeprom::MASTER_STATUS_ADDR.0
                            && payload[2] == eeprom::MASTER_STATUS_ADDR.1 =>
                    {
                        Ok(vec![
                            commands::CMD_READ_FLASH,
                            current_preset.load(Ordering::SeqCst),
                            0,
                            0,
                            0,
                        ])
                    }
                    Some(commands::CMD_READ_FLASH) if payload.len() >= 4 => {
                        let mut reply = vec![commands::CMD_READ_FLASH];
                        reply.resize(1 + usize::from(payload[3]), 0);
                        Ok(reply)
                    }
                    Some(commands::CMD_READ_DSP_VERSION) => {
                        Ok(vec![commands::CMD_READ_DSP_VERSION, 0x20, 0])
                    }
                    Some(opcode) => Err(TransportError::Io(format!(
                        "unexpected transport payload {opcode:#04x}: {payload:02x?}"
                    ))),
                    None => Err(TransportError::Io("missing transport payload".into())),
                }
            })
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }

        fn url(&self) -> String {
            "mock://preset-race".into()
        }
    }

    #[derive(Clone)]
    struct TimeoutingPresetTransport {
        current_preset: Arc<AtomicU8>,
        last_payload: Arc<Mutex<Vec<u8>>>,
    }

    impl TimeoutingPresetTransport {
        fn new(initial_preset: u8) -> Self {
            Self {
                current_preset: Arc::new(AtomicU8::new(initial_preset)),
                last_payload: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl crate::transport::Transport for TimeoutingPresetTransport {
        fn send_frame(
            &self,
            payload: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            let payload = payload.to_vec();
            let current_preset = self.current_preset.clone();
            let last_payload = self.last_payload.clone();

            Box::pin(async move {
                if payload.first().copied() == Some(commands::CMD_SET_CONFIG) && payload.len() >= 2
                {
                    let target = payload[1];
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        current_preset.store(target, Ordering::SeqCst);
                    });
                }

                *last_payload.lock().await = payload;
                Ok(())
            })
        }

        fn recv_frame(
            &self,
            timeout_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            let current_preset = self.current_preset.clone();
            let last_payload = self.last_payload.clone();

            Box::pin(async move {
                let payload = last_payload.lock().await.clone();
                match payload.first().copied() {
                    Some(commands::CMD_SET_CONFIG) => {
                        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                        Err(TransportError::Timeout)
                    }
                    Some(commands::CMD_READ_FLASH)
                        if payload.len() >= 4
                            && payload[1] == eeprom::MASTER_STATUS_ADDR.0
                            && payload[2] == eeprom::MASTER_STATUS_ADDR.1 =>
                    {
                        Ok(vec![
                            commands::CMD_READ_FLASH,
                            current_preset.load(Ordering::SeqCst),
                            0,
                            0,
                            0,
                        ])
                    }
                    Some(commands::CMD_READ_DSP_VERSION) => {
                        Ok(vec![commands::CMD_READ_DSP_VERSION, 0x20, 0])
                    }
                    Some(opcode) => Err(TransportError::Io(format!(
                        "unexpected transport payload {opcode:#04x}: {payload:02x?}"
                    ))),
                    None => Err(TransportError::Io("missing transport payload".into())),
                }
            })
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }

        fn reconnect(
            &self,
            _: Option<u32>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Box<dyn crate::transport::Transport>, TransportError>>
                    + Send
                    + '_,
            >,
        > {
            let transport = self.clone();
            Box::pin(async move { Ok(Box::new(transport) as Box<dyn crate::transport::Transport>) })
        }

        fn url(&self) -> String {
            "mock://preset-timeout".into()
        }
    }

    #[derive(Clone)]
    struct RecoveringResetTransport {
        last_payload: Arc<Mutex<Vec<u8>>>,
        read_timeouts_remaining: Arc<AtomicUsize>,
        status_unavailable: Arc<AtomicBool>,
    }

    impl RecoveringResetTransport {
        fn new(read_timeouts_remaining: usize) -> Self {
            Self {
                last_payload: Arc::new(Mutex::new(Vec::new())),
                read_timeouts_remaining: Arc::new(AtomicUsize::new(read_timeouts_remaining)),
                status_unavailable: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl crate::transport::Transport for RecoveringResetTransport {
        fn send_frame(
            &self,
            payload: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            let payload = payload.to_vec();
            let last_payload = self.last_payload.clone();
            let status_unavailable = self.status_unavailable.clone();
            let read_timeouts_remaining = self.read_timeouts_remaining.clone();

            Box::pin(async move {
                if payload.first() == Some(&commands::CMD_READ_FLASH) {
                    let unavailable = read_timeouts_remaining
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                            remaining.checked_sub(1)
                        })
                        .is_ok();
                    status_unavailable.store(unavailable, Ordering::SeqCst);
                }
                *last_payload.lock().await = payload;
                Ok(())
            })
        }

        fn recv_frame(
            &self,
            timeout_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            let last_payload = self.last_payload.clone();
            let status_unavailable = self.status_unavailable.clone();

            Box::pin(async move {
                let payload = last_payload.lock().await.clone();
                match payload.first().copied() {
                    Some(commands::CMD_RESET) => {
                        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                        Err(TransportError::Timeout)
                    }
                    Some(commands::CMD_READ_FLASH)
                        if payload.len() >= 4
                            && payload[1] == eeprom::MASTER_STATUS_ADDR.0
                            && payload[2] == eeprom::MASTER_STATUS_ADDR.1 =>
                    {
                        if status_unavailable.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                            Err(TransportError::Timeout)
                        } else {
                            Ok(vec![commands::CMD_READ_FLASH, 0, 0, 0, 0])
                        }
                    }
                    Some(opcode) => Err(TransportError::Io(format!(
                        "unexpected transport payload {opcode:#04x}: {payload:02x?}"
                    ))),
                    None => Err(TransportError::Io("missing transport payload".into())),
                }
            })
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }

        fn reconnect(
            &self,
            _: Option<u32>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Box<dyn crate::transport::Transport>, TransportError>>
                    + Send
                    + '_,
            >,
        > {
            let transport = self.clone();
            Box::pin(async move { Ok(Box::new(transport) as Box<dyn crate::transport::Transport>) })
        }

        fn url(&self) -> String {
            "mock://reset-timeout".into()
        }
    }

    #[derive(Clone)]
    struct RebootCommandDropTransport {
        last_payload: Arc<Mutex<Vec<u8>>>,
        drop_reboot_send_once: Arc<AtomicBool>,
        reopen_failures_remaining: Arc<AtomicUsize>,
    }

    impl RebootCommandDropTransport {
        fn new() -> Self {
            Self {
                last_payload: Arc::new(Mutex::new(Vec::new())),
                drop_reboot_send_once: Arc::new(AtomicBool::new(true)),
                reopen_failures_remaining: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl crate::transport::Transport for RebootCommandDropTransport {
        fn send_frame(
            &self,
            payload: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            let payload = payload.to_vec();
            let last_payload = self.last_payload.clone();
            let drop_reboot_send_once = self.drop_reboot_send_once.clone();

            Box::pin(async move {
                *last_payload.lock().await = payload.clone();
                if matches!(
                    payload.first().copied(),
                    Some(commands::CMD_ENTER_BOOTLOADER | commands::CMD_RESET)
                ) && drop_reboot_send_once.swap(false, Ordering::SeqCst)
                {
                    return Err(TransportError::Hid(
                        "device vanished while reboot command was in flight".into(),
                    ));
                }
                Ok(())
            })
        }

        fn recv_frame(
            &self,
            _timeout_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            let last_payload = self.last_payload.clone();

            Box::pin(async move {
                let payload = last_payload.lock().await.clone();
                match payload.first().copied() {
                    Some(commands::CMD_READ_FLASH)
                        if payload.len() >= 4
                            && payload[1] == eeprom::MASTER_STATUS_ADDR.0
                            && payload[2] == eeprom::MASTER_STATUS_ADDR.1 =>
                    {
                        Ok(vec![commands::CMD_READ_FLASH, 0, 0, 0, 0])
                    }
                    Some(opcode) => Err(TransportError::Io(format!(
                        "unexpected transport payload {opcode:#04x}: {payload:02x?}"
                    ))),
                    None => Err(TransportError::Io("missing transport payload".into())),
                }
            })
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }

        fn reconnect(
            &self,
            _: Option<u32>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Box<dyn crate::transport::Transport>, TransportError>>
                    + Send
                    + '_,
            >,
        > {
            let transport = self.clone();
            Box::pin(async move {
                if transport
                    .reopen_failures_remaining
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                        remaining.checked_sub(1)
                    })
                    .is_ok()
                {
                    return Err(TransportError::NotFound);
                }
                Ok(Box::new(transport) as Box<dyn crate::transport::Transport>)
            })
        }

        fn url(&self) -> String {
            "mock://reboot-command-drop".into()
        }
    }

    /// A 2x4 HD with preset 0 active.
    fn test_client(transport: Box<dyn crate::transport::Transport>) -> MiniDspClient {
        let url = transport.url();
        let mut client = MiniDspClient::new(
            Arc::new(CommandQueue::new(transport)),
            url,
            HardwareId {
                fw_major: 1,
                fw_minor: 0,
                hw_id: 10,
            },
            100,
            912345,
        );
        *client.active_preset.get_mut() = Some(0);
        client.token_care.get_mut().renewed = (0..client.profile.presets).collect();
        client
    }

    /// A device behind a bridge that clamps volume writes to `ceiling` (raw).
    #[derive(Clone)]
    struct CeilingTransport {
        volume: Arc<AtomicU8>,
        ceiling: u8,
        url: &'static str,
        last_payload: Arc<Mutex<Vec<u8>>>,
    }

    impl crate::transport::Transport for CeilingTransport {
        fn send_frame(
            &self,
            payload: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            let payload = payload.to_vec();
            Box::pin(async move {
                if payload.first() == Some(&commands::CMD_SET_VOLUME) {
                    self.volume
                        .store(payload[1].max(self.ceiling), Ordering::SeqCst);
                }
                *self.last_payload.lock().await = payload;
                Ok(())
            })
        }

        fn recv_frame(
            &self,
            _timeout_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            Box::pin(async move {
                let payload = self.last_payload.lock().await.clone();
                match payload.first().copied() {
                    Some(commands::CMD_SET_VOLUME) => Ok(payload),
                    Some(commands::CMD_READ_FLASH) => Ok(vec![
                        commands::CMD_READ_FLASH,
                        0,
                        0,
                        self.volume.load(Ordering::SeqCst),
                        0,
                    ]),
                    other => Err(TransportError::Io(format!(
                        "unexpected transport payload {other:02x?}"
                    ))),
                }
            })
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }

        fn url(&self) -> String {
            self.url.into()
        }
    }

    fn ceiling_client(
        url: &'static str,
        volume: u8,
        ceiling: u8,
    ) -> (MiniDspClient, Arc<AtomicU8>) {
        let volume = Arc::new(AtomicU8::new(volume));
        let transport = CeilingTransport {
            volume: volume.clone(),
            ceiling,
            url,
            last_payload: Arc::new(Mutex::new(Vec::new())),
        };
        let mut client = test_client(Box::new(transport));
        client.transport_url = url.into();
        (client, volume)
    }

    #[tokio::test(start_paused = true)]
    async fn bridged_volume_clamp_is_accepted_without_the_full_timeout() {
        // -30 dB, asking for 0 dB through a bridge capped at -20 dB.
        let (client, volume) = ceiling_client("tcp://bridge:5333", 60, 40);
        let started = Instant::now();
        client.set_volume(0).await.unwrap();
        assert_eq!(volume.load(Ordering::SeqCst), 40);
        assert!(started.elapsed() < BRIDGED_CEILING_SETTLE);

        // Already at the ceiling: the write changes nothing, so it settles.
        let (client, volume) = ceiling_client("ws://bridge:5380/devices/0/ws", 40, 40);
        let started = Instant::now();
        client.set_volume(0).await.unwrap();
        assert_eq!(volume.load(Ordering::SeqCst), 40);
        assert!(started.elapsed() < MASTER_STATUS_VERIFY_TIMEOUT);
    }

    #[tokio::test]
    async fn direct_usb_volume_writes_still_verify_exactly() {
        let (client, volume) = ceiling_client("usb:test", 60, 0);
        client.set_volume(20).await.unwrap();
        assert_eq!(volume.load(Ordering::SeqCst), 20);
    }

    #[derive(Clone)]
    struct ScriptTransport {
        responses: Arc<Mutex<std::collections::VecDeque<Vec<u8>>>>,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl crate::transport::Transport for ScriptTransport {
        fn send_frame(
            &self,
            payload: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            let payload = payload.to_vec();
            Box::pin(async move {
                self.sent.lock().await.push(payload.clone());
                Ok(())
            })
        }
        fn recv_frame(
            &self,
            _: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            Box::pin(async move {
                self.responses
                    .lock()
                    .await
                    .pop_front()
                    .ok_or_else(|| TransportError::Io("script exhausted".into()))
            })
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn reconnect(
            &self,
            _: Option<u32>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Box<dyn crate::transport::Transport>, TransportError>>
                    + Send
                    + '_,
            >,
        > {
            let transport = self.clone();
            Box::pin(async move { Ok(Box::new(transport) as Box<dyn crate::transport::Transport>) })
        }
        fn url(&self) -> String {
            "script://client".into()
        }
    }

    struct BlockingRestoreTransport {
        opcode: AtomicU8,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
        writing: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl crate::transport::Transport for BlockingRestoreTransport {
        fn send_frame(
            &self,
            payload: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            self.opcode.store(payload[0], Ordering::SeqCst);
            let payload = payload.to_vec();
            Box::pin(async move {
                self.sent.lock().await.push(payload);
                Ok(())
            })
        }
        fn recv_frame(
            &self,
            _: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            Box::pin(async move {
                match self.opcode.load(Ordering::SeqCst) {
                    commands::CMD_WRITE_BIQUAD => {
                        self.writing.notify_one();
                        self.release.notified().await;
                        Ok(vec![commands::RESP_ERROR])
                    }
                    commands::CMD_WRITE_FLASH => Ok(vec![commands::RESP_OK]),
                    commands::CMD_READ_FLASH_FULL_ADDR => Ok(vec![commands::RESP_ERROR]),
                    commands::CMD_READ_FLASH => {
                        let asked = self.sent.lock().await.last().map_or(0, |sent| sent[3]);
                        let mut answer = vec![commands::CMD_READ_FLASH];
                        answer.resize(1 + usize::from(asked), 0);
                        Ok(answer)
                    }
                    opcode => Ok(vec![opcode, 0x20, 0]),
                }
            })
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn url(&self) -> String {
            "script://restore".into()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn same_slot_snapshot_restore_revokes_mute_token_even_when_payload_replay_fails() {
        let writing = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let client = Arc::new(test_client(Box::new(BlockingRestoreTransport {
            opcode: AtomicU8::new(0),
            sent: sent.clone(),
            writing: writing.clone(),
            release: release.clone(),
        })));
        *client.active_preset.lock().await = Some(0);
        let old_token = client.queue.snapshot_token().unwrap();
        let addr = client.profile.dsp_table.unwrap().inputs[0].peq[0].addr;
        let preset = crate::snapshot::PresetSnapshot {
            slot: 0,
            token: None,
            complete: false,
            provenance: Vec::new(),
            completeness: crate::snapshot::SnapshotCompleteness::default(),
            shadow: Some(PresetShadowState {
                peq: HashMap::from([(
                    addr,
                    CachedPeqShadow {
                        coeffs: [0.25; 5],
                        bypass: false,
                    },
                )]),
                ..PresetShadowState::default()
            }),
            fir_blocks: Vec::new(),
        };
        let worker = client.clone();
        let restore = tokio::spawn(async move { worker.restore_preset_snapshot(&preset).await });
        tokio::time::timeout(Duration::from_secs(10), writing.notified())
            .await
            .unwrap();
        assert!(client.state_transition_lock.try_lock().is_err());
        assert_ne!(
            client.queue.snapshot_token().as_deref(),
            Some(old_token.as_str())
        );
        assert!(
            !sent
                .lock()
                .await
                .iter()
                .any(|payload| payload[0] == commands::CMD_SET_CONFIG)
        );
        release.notify_one();
        assert!(restore.await.unwrap().is_err());
        assert!(client.state_transition_lock.try_lock().is_ok());
        let before = sent.lock().await.len();
        let error = client
            .restore_output_mutes_if_snapshot(&[(0, false)], &old_token)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ClientError::Transport(TransportError::PreconditionFailed)
        ));
        assert!(
            sent.lock().await[before..]
                .iter()
                .all(|payload| !commands::is_write_command(payload[0]))
        );
    }

    #[tokio::test]
    async fn token_refresh_invalidates_changed_trusted_presets() {
        let transport = ScriptTransport {
            responses: Arc::new(Mutex::new(std::collections::VecDeque::from([vec![
                commands::CMD_READ_FLASH,
                2,
                2,
                2,
                2,
                1,
                1,
                1,
                1,
                1,
                1,
                1,
                1,
                1,
                1,
                1,
                1,
            ]]))),
            sent: Arc::new(Mutex::new(Vec::new())),
        };
        let client = test_client(Box::new(transport));
        for preset in 0..4 {
            client.unfinished().note_tokens([(preset, [1; 4])]);
            client
                .store_preset_shadow_snapshot(preset, PresetShadowState::default())
                .await;
            client.mark_snapshot_trusted(preset).await;
        }
        client
            .scalar_shadow
            .lock()
            .await
            .insert(42, 9.5f32.to_bits());
        client.refresh_modification_tokens().await.unwrap();
        let state = client.export_shadow_state().await;
        assert!(!state.trusted_snapshot_presets.contains(&0));
        assert!(state.trusted_snapshot_presets.contains(&1));
        assert!(!state.scalar.contains_key(&42));
        client.update_active_preset(1, 0).await;
        assert!(!client.preset_shadows.lock().await.contains_key(&0));
    }

    #[tokio::test]
    async fn trusted_peq_edits_survive_switch_away_and_back() {
        let client = test_client(Box::new(ScriptTransport {
            responses: Arc::new(Mutex::new(std::collections::VecDeque::from([
                vec![commands::CMD_READ_DSP_VERSION, 0x20, 0],
                vec![commands::RESP_OK],
                vec![commands::RESP_OK],
            ]))),
            sent: Arc::new(Mutex::new(Vec::new())),
        }));
        let original = PresetShadowState {
            peq: HashMap::from([(
                8480,
                CachedPeqShadow {
                    coeffs: [1.0; 5],
                    bypass: false,
                },
            )]),
            ..PresetShadowState::default()
        };
        client.store_preset_shadow_snapshot(0, original).await;
        client.mark_snapshot_trusted(0).await;
        client.write_biquad(8480, &[0.25; 5]).await.unwrap();
        client.bypass_filter(8480, true).await.unwrap();
        client.update_active_preset(1, 0).await;
        client.update_active_preset(0, 0).await;
        let exported = client.export_shadow_state().await;
        assert_eq!(exported.peq[&8480].coeffs, [0.25; 5]);
        assert!(exported.peq[&8480].bypass);
    }

    #[tokio::test]
    async fn cached_shadow_state_roundtrips() {
        let client = test_client(Box::new(DummyTransport));

        let state = DeviceShadowState {
            presets: HashMap::from([(
                0,
                PresetShadowState {
                    peq: HashMap::from([(
                        8480,
                        CachedPeqShadow {
                            coeffs: [0.1, 0.2, 0.3, 0.4, 0.5],
                            bypass: true,
                        },
                    )]),
                    selector: HashMap::from([(8, 1), (4182, 6)]),
                    scalar: HashMap::from([(42, 9.9f32.to_bits())]),
                    fir_blocks: HashMap::new(),
                },
            )]),
            peq: HashMap::from([(
                8480,
                CachedPeqShadow {
                    coeffs: [0.1, 0.2, 0.3, 0.4, 0.5],
                    bypass: true,
                },
            )]),
            selector: HashMap::from([(8, 1), (4182, 6)]),
            scalar: HashMap::from([(42, 9.9f32.to_bits())]),
            preset_tokens: HashMap::from([(0, [0x80, 0x97, 0x81, 0xc9])]),
            ..DeviceShadowState::default()
        };

        client.apply_shadow_state(&state).await;
        let exported = client.export_shadow_state().await;

        assert_eq!(
            exported.peq.get(&8480).unwrap().coeffs,
            [0.1, 0.2, 0.3, 0.4, 0.5]
        );
        assert!(exported.peq.get(&8480).unwrap().bypass);
        assert_eq!(exported.selector.get(&8), Some(&1));
        assert_eq!(exported.selector.get(&4182), Some(&6));
        assert_eq!(exported.scalar.get(&42), Some(&9.9f32.to_bits()));
        assert_eq!(
            exported.preset_tokens.get(&0),
            Some(&[0x80, 0x97, 0x81, 0xc9])
        );
        assert_eq!(
            exported
                .presets
                .get(&0)
                .and_then(|preset| preset.scalar.get(&42)),
            Some(&9.9f32.to_bits())
        );
    }

    #[tokio::test]
    async fn preset_shadow_switching_keeps_non_authoritative_values_scoped() {
        let client = test_client(Box::new(DummyTransport));

        client
            .scalar_shadow
            .lock()
            .await
            .insert(42, 9.5f32.to_bits());
        client
            .scalar_shadow
            .lock()
            .await
            .insert(44, 99.0f32.to_bits());
        client
            .scalar_shadow
            .lock()
            .await
            .insert(45, 999.0f32.to_bits());
        client.selector_shadow.lock().await.insert(6, 1);

        client.update_active_preset(1, 0).await;

        assert_eq!(client.scalar_shadow.lock().await.get(&42), None);
        assert_eq!(client.scalar_shadow.lock().await.get(&44), None);
        assert_eq!(client.scalar_shadow.lock().await.get(&45), None);
        assert_eq!(client.selector_shadow.lock().await.get(&6), None);

        client
            .scalar_shadow
            .lock()
            .await
            .insert(42, 3.5f32.to_bits());
        client
            .scalar_shadow
            .lock()
            .await
            .insert(44, 12.0f32.to_bits());
        client
            .scalar_shadow
            .lock()
            .await
            .insert(45, 240.0f32.to_bits());
        client.selector_shadow.lock().await.insert(6, 2);

        client.update_active_preset(0, 0).await;

        let scalar_shadow = client.scalar_shadow.lock().await;
        assert_eq!(scalar_shadow.get(&42), Some(&9.5f32.to_bits()));
        assert_eq!(scalar_shadow.get(&44), Some(&99.0f32.to_bits()));
        assert_eq!(scalar_shadow.get(&45), Some(&999.0f32.to_bits()));
        drop(scalar_shadow);
        assert_eq!(client.selector_shadow.lock().await.get(&6), Some(&1));
    }

    #[tokio::test]
    async fn trusted_snapshot_preserves_exact_restore_on_next_switch_only() {
        let client = test_client(Box::new(DummyTransport));

        let exact_snapshot = PresetShadowState {
            selector: HashMap::from([(6, 1)]),
            scalar: HashMap::from([(42, 9.5f32.to_bits())]),
            ..PresetShadowState::default()
        };
        client
            .store_preset_shadow_snapshot(0, exact_snapshot.clone())
            .await;
        client.mark_snapshot_trusted(0).await;

        client
            .scalar_shadow
            .lock()
            .await
            .insert(42, 3.5f32.to_bits());
        client.selector_shadow.lock().await.insert(6, 2);

        client.update_active_preset(1, 0).await;
        assert_eq!(
            client.preset_shadows.lock().await.get(&0),
            Some(&exact_snapshot)
        );

        client.update_active_preset(0, 0).await;
        client
            .scalar_shadow
            .lock()
            .await
            .insert(42, 4.5f32.to_bits());
        client.selector_shadow.lock().await.insert(6, 3);

        client.update_active_preset(1, 0).await;
        let stored = client
            .preset_shadows
            .lock()
            .await
            .get(&0)
            .cloned()
            .expect("preset 0 snapshot should still exist");
        assert_eq!(stored.scalar.get(&42), Some(&4.5f32.to_bits()));
        assert_eq!(stored.selector.get(&6), Some(&3));
    }

    #[tokio::test]
    async fn concurrent_preset_switches_are_serialized() {
        let transport = DelayedPresetTransport::new(3);
        let current_preset = transport.current_preset.clone();
        let set_config_targets = transport.set_config_targets.clone();
        let client = test_client(Box::new(transport));

        let (first, second) = tokio::join!(async { client.set_config(2).await }, async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            client.set_config(3).await
        });

        first.expect("first preset switch should succeed");
        second.expect("second preset switch should succeed");

        assert_eq!(current_preset.load(Ordering::SeqCst), 3);
        assert_eq!(set_config_targets.lock().await.as_slice(), &[2, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn set_config_succeeds_when_transport_times_out_but_status_verifies() {
        let transport = TimeoutingPresetTransport::new(0);
        let current_preset = transport.current_preset.clone();
        let client = Arc::new(test_client(Box::new(transport)));

        let status = client
            .set_config(2)
            .await
            .expect("master-status verification should recover from timeout");
        assert_eq!(status.preset, 2);
        assert_eq!(current_preset.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_reset_recovery_rejects_single_status_blip() {
        let mut responses = std::collections::VecDeque::from([vec![commands::RESP_ERROR]]);
        responses.extend((0..16).map(|_| vec![commands::CMD_READ_FLASH, 0, 0, 0, 0]));
        let client = test_client(Box::new(ScriptTransport {
            responses: Arc::new(Mutex::new(responses)),
            sent: Arc::new(Mutex::new(Vec::new())),
        }));

        let err = client
            .wait_for_reset_recovery_until(
                Duration::from_millis(700),
                client.queue.reconnect_epoch(),
            )
            .await
            .expect_err("single transient read failure should not verify reset");
        assert!(matches!(err, ClientError::Protocol(_)));
    }

    #[tokio::test]
    async fn wait_for_reset_recovery_accepts_timeout_reconnect() {
        let client = test_client(Box::new(RecoveringResetTransport::new(1)));
        let initial_epoch = client.queue.disconnect_epoch();
        client
            .wait_for_reset_recovery_until(Duration::from_millis(700), initial_epoch)
            .await
            .expect(
                "timeout recovery must record an outage before the first successful status read",
            );
        assert!(client.queue.disconnect_epoch() > initial_epoch);
    }

    #[tokio::test]
    async fn reboot_and_reset_recover_after_hid_error_and_failed_reopen() {
        for reboot in [false, true] {
            let transport = RebootCommandDropTransport::new();
            transport
                .reopen_failures_remaining
                .store(1, Ordering::SeqCst);
            let client = test_client(Box::new(transport));
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                if reboot {
                    client.reboot_device().await
                } else {
                    client.reset_with_verification().await
                }
            })
            .await
            .expect("recovery should finish on the first successful status read");
            result.unwrap();
            assert!(client.queue.disconnect_epoch() > 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reset_succeeds_when_transport_times_out_but_status_recovers() {
        let client = test_client(Box::new(RecoveringResetTransport::new(2)));

        client
            .reset_with_verification()
            .await
            .expect("reset recovery verification should accept sustained outage");
    }

    #[tokio::test]
    async fn reboot_succeeds_when_command_stage_hid_drop_is_followed_by_reconnect() {
        let client = Arc::new(test_client(Box::new(RebootCommandDropTransport::new())));

        client.reboot_device().await.expect(
            "reboot recovery should accept a command-stage HID drop once the device recovers",
        );
    }

    #[test]
    fn sanitize_meter_values_clamps_invalid_and_tiny_values() {
        let values = sanitize_meter_values(&[f32::NAN, -200.0, 0.0, 1e-20, -87.5, 3.2]);
        assert_eq!(
            values,
            vec![
                SILENT_METER_DB,
                SILENT_METER_DB,
                SILENT_METER_DB,
                SILENT_METER_DB,
                -87.5,
                3.2,
            ]
        );
    }

    #[tokio::test]
    async fn readback_knowledge_is_invalidated_by_raw_same_slot_reload_and_failed_reset() {
        let client = test_client(Box::new(DummyTransport));
        for (request, response) in [
            (
                commands::set_config(0, commands::PRESET_CHANGE_RELOAD_SAME_SLOT),
                vec![commands::RESP_OK],
            ),
            (commands::reset(), vec![commands::RESP_ERROR]),
            (commands::enter_bootloader(), vec![commands::RESP_OK]),
        ] {
            client.trusted_snapshot_presets.lock().await.insert(0);
            client
                .peq_readback_known
                .lock()
                .await
                .insert(8480, (true, true));
            client.scalar_readback_known.lock().await.insert(40);
            client.selector_readback_known.lock().await.insert(2);
            client
                .mirror_raw_command_if_success(&request, &response)
                .await;
            // None of these change a stored preset, so its snapshot trust stays.
            assert!(client.trusted_snapshot_presets.lock().await.contains(&0));
            assert!(client.invalidated_snapshot_presets.lock().await.is_empty());
            assert!(client.peq_readback_known.lock().await.is_empty());
            assert!(client.scalar_readback_known.lock().await.is_empty());
            assert!(client.selector_readback_known.lock().await.is_empty());
        }
    }
    #[tokio::test]
    async fn copy_preset_revokes_trust_in_the_replaced_presets() {
        let client = test_client(Box::new(DummyTransport));
        client.trusted_snapshot_presets.lock().await.extend([0, 1]);
        client
            .invalidate_config_readback_for_write(&commands::copy_preset(true))
            .await;
        assert_eq!(
            *client.trusted_snapshot_presets.lock().await,
            HashSet::from([0])
        );
        assert!(
            client
                .invalidated_snapshot_presets
                .lock()
                .await
                .contains(&1)
        );
    }

    #[tokio::test]
    async fn changed_reconnect_epoch_revokes_acknowledged_fields_but_keeps_snapshot_trust() {
        let client = test_client(Box::new(DummyTransport));
        client
            .peq_readback_known
            .lock()
            .await
            .insert(100, (true, true));
        client.scalar_readback_known.lock().await.insert(200);
        client.selector_readback_known.lock().await.insert(300);
        client.trusted_snapshot_presets.lock().await.insert(0);
        // A differing remembered epoch exercises the same transition as queue reconnect.
        *client.readback_epoch.lock().await = u64::MAX;
        assert_eq!(
            client.synchronize_readback_epoch().await,
            client.queue.reconnect_epoch()
        );
        assert!(client.peq_readback_known.lock().await.is_empty());
        assert!(client.scalar_readback_known.lock().await.is_empty());
        assert!(client.selector_readback_known.lock().await.is_empty());
        // Stored presets survive a reconnect.
        assert!(client.trusted_snapshot_presets.lock().await.contains(&0));
        assert!(client.invalidated_snapshot_presets.lock().await.is_empty());
    }
}
