//! Shared daemon state — device registry, broadcast channels.

use minidsp::client::{ClientError, DeviceShadowState, MiniDspClient};
use minidsp_protocol::playback::{
    PlayResponse, PlaybackGenerator, PlaybackRunStatus, PlaybackStatus,
};
use minidsp_protocol::preset_care::PresetCare;
use minidsp_protocol::programs::UnfinishedWork;
use minidsp_protocol::rattle::{
    RattleGenerator, RattleResponse, RattleRunStatus, RattleStatus, elapsed_samples,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock};
use tokio::time::Instant;

const CACHE_WRITE_DELAY: Duration = Duration::from_secs(1);
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
const REACHABLE_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(4500);
const TOKEN_READS: usize = 3;

/// Files without a version are from 0.2.1 or older, which stored gains, delays and
/// routes as a preset's that the device hadn't saved.
const CACHE_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedShadowCache {
    #[serde(default)]
    version: u32,
    devices: HashMap<u32, DeviceShadowState>,
}

/// Shared daemon state accessible by all HTTP/WS/TCP handlers.
pub struct DaemonState {
    pub settings: Arc<RwLock<minidsp_protocol::settings::Settings>>,
    pub devices: RwLock<HashMap<usize, Arc<MiniDspClient>>>,
    shadow_cache: Arc<ShadowCache>,
    attaching: Mutex<()>,
    master_locks: StdMutex<HashMap<u32, Arc<Mutex<()>>>>,
    fir_transfers: StdMutex<HashSet<u32>>,
    playback: StdMutex<PlaybackState>,
    rattle: StdMutex<RattleState>,
    work: Arc<WorkList>,
    /// What broke off on devices that are gone, by serial number.
    left_work: StdMutex<HashMap<u32, UnfinishedWork>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceWork {
    Exclusive,
    /// Refuses other work, but not reads and master controls.
    Shared,
}

#[derive(Default)]
struct WorkList {
    devices: StdMutex<HashMap<usize, DeviceWork>>,
    shutting_down: AtomicBool,
}

impl WorkList {
    fn try_begin(&self, id: usize, work: DeviceWork) -> bool {
        let mut busy = lock(&self.devices);
        if self.is_shutting_down() || busy.contains_key(&id) {
            return false;
        }
        busy.insert(id, work);
        true
    }

    fn finish(&self, id: usize) {
        lock(&self.devices).remove(&id);
    }

    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct PlaybackState {
    busy: bool,
    signal: Option<(usize, Arc<StdMutex<PlaybackGenerator>>)>,
    last: Option<PlaybackRunStatus>,
}

#[derive(Default)]
struct RattleState {
    active: Option<ActiveRattle>,
    last: Option<RattleRunStatus>,
}

struct ActiveRattle {
    device_id: usize,
    generator: Arc<StdMutex<RattleGenerator>>,
    output_latency_us: Arc<AtomicI64>,
    started: bool,
    audio_finished: bool,
}

struct ShadowCache {
    path: PathBuf,
    devices: StdMutex<HashMap<u32, DeviceShadowState>>,
    write_pending: AtomicBool,
    writing: StdMutex<()>,
}

impl ShadowCache {
    fn get(&self, serial: u32) -> Option<DeviceShadowState> {
        lock(&self.devices).get(&serial).cloned()
    }

    fn store(self: &Arc<Self>, serial: u32, shadow: DeviceShadowState) {
        {
            let mut devices = lock(&self.devices);
            if devices.get(&serial) == Some(&shadow) {
                return;
            }
            devices.insert(serial, shadow);
        }
        if !self.write_pending.swap(true, Ordering::SeqCst) {
            let cache = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(CACHE_WRITE_DELAY).await;
                cache.flush();
            });
        }
    }

    fn flush(&self) {
        let _writing = lock(&self.writing);
        if !self.write_pending.swap(false, Ordering::SeqCst) {
            return;
        }
        let devices = lock(&self.devices).clone();
        if let Err(err) = write_shadow_cache(&self.path, devices) {
            tracing::warn!("failed to persist device shadow cache: {err}");
        }
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl DaemonState {
    pub fn with_cache_path(shadow_cache_path: PathBuf) -> Self {
        let devices = load_shadow_cache(&shadow_cache_path).devices;
        Self {
            settings: Default::default(),
            devices: RwLock::new(HashMap::new()),
            shadow_cache: Arc::new(ShadowCache {
                path: shadow_cache_path,
                devices: StdMutex::new(devices),
                write_pending: AtomicBool::new(false),
                writing: StdMutex::new(()),
            }),
            attaching: Mutex::new(()),
            master_locks: Default::default(),
            fir_transfers: Default::default(),
            playback: StdMutex::new(PlaybackState::default()),
            rattle: StdMutex::new(RattleState::default()),
            work: Default::default(),
            left_work: Default::default(),
        }
    }

    pub fn flush_shadow_cache(&self) {
        self.shadow_cache.flush();
    }

    pub async fn is_reachable(&self, serial: u32) -> bool {
        let client = self
            .devices
            .read()
            .await
            .values()
            .find(|client| client.serial() == serial)
            .cloned();
        let Some(client) = client else {
            return false;
        };
        let is_answering = async {
            let status = client.get_master_status();
            let status = tokio::time::timeout(REACHABLE_TIMEOUT, status).await;
            status.is_ok_and(|status| status.is_ok())
        };
        let is_sending = || client.queue().is_sending_packets();
        is_sending() || is_answering.await || is_sending()
    }

    /// Someone has converted these to other models since they were listed. They have to be
    /// connected and attached again.
    pub async fn converted_devices(&self) -> Vec<Arc<MiniDspClient>> {
        let devices = self.devices.read().await;
        let converted = devices.values().filter(|it| it.queue().is_outdated());
        converted.cloned().collect()
    }

    /// List a device; `None` if it already is. Fails like `add_device`.
    pub async fn attach(&self, client: Arc<MiniDspClient>) -> Result<Option<usize>, ClientError> {
        let _attaching = self.attaching.lock().await;
        let serial = client.serial();
        let known = self
            .devices
            .read()
            .await
            .iter()
            .find(|(_, old)| old.serial() == serial)
            .map(|(id, old)| (*id, old.clone()));
        let Some((id, old)) = known else {
            let id = {
                let devices = self.devices.read().await;
                let mut free = (0..).filter(|id| !devices.contains_key(id));
                free.next().unwrap_or_default()
            };
            self.add_device(id, client).await?;
            return Ok(Some(id));
        };
        if self.is_reachable(serial).await {
            return Ok(None);
        }
        self.shadow_cache.store(serial, old.state_to_keep().await);
        client.go_on_with(old.leave_work());
        let listed = self.list_device(id, client.clone()).await;
        if listed.is_err() {
            old.go_on_with(client.leave_work());
        }
        listed.map(|()| Some(id))
    }

    /// Fails for a device that doesn't answer yet when asked whether its presets
    /// are still the ones remembered. Listed all the same, it would lose what is
    /// remembered, so try again later.
    ///
    /// If its presets aren't in order, nobody can change one before that is settled:
    /// whatever is loaded next could hide what broke off.
    pub async fn add_device(
        &self,
        id: usize,
        client: Arc<MiniDspClient>,
    ) -> Result<(), ClientError> {
        let serial = client.serial();
        let left = lock(&self.left_work).remove(&serial);
        if let Some(left) = left {
            client.go_on_with(left);
        }
        let listed = self.list_device(id, client.clone()).await;
        if listed.is_err() {
            lock(&self.left_work).insert(serial, client.leave_work());
        }
        listed
    }

    async fn list_device(&self, id: usize, client: Arc<MiniDspClient>) -> Result<(), ClientError> {
        if is_only_here(&client)
            && let Err(err) = client.end_open_blocks().await
        {
            tracing::warn!("device {id}: can't end what a program may have left open: {err}");
        }
        let cached_shadow = self.shadow_cache.get(client.serial());
        let shadow = self.prepare_restore_shadow(&client, cached_shadow).await?;
        client.bind_volume_settings(self.settings.clone());
        let epoch = client.reconnect_epoch();
        let current = *self.settings.read().await;
        let master = self.master_lock(client.serial());
        let enforced = {
            let _master = master.clone().lock_owned().await;
            match client.enforce_volume_settings(current).await {
                Ok(()) => Some((epoch, current)),
                Err(err) => {
                    // Writes are still clamped; only lowering the current volume is pending.
                    tracing::warn!(
                        "cannot apply maximum volume to device {id} yet: {err}; retrying"
                    );
                    None
                }
            }
        };
        if let Some(shadow) = shadow {
            client.apply_shadow_state(&shadow).await;
            self.shadow_cache.store(client.serial(), shadow);
        }
        let is_in_order = !is_only_here(&client) || self.is_in_order(id, &client).await?;
        let reserved = (!is_in_order).then(|| Reservation::new(&self.work, id));
        let watch = DeviceWatch {
            id,
            cache: self.shadow_cache.clone(),
            settings: self.settings.clone(),
            master,
            work: self.work.clone(),
            enforced,
            care: PresetCare::default(),
            reserved: reserved.flatten(),
        };
        tokio::spawn(watch.run(Arc::downgrade(&client)));
        self.devices.write().await.insert(id, client);
        Ok(())
    }

    /// False if nobody can tell. Fails if the device doesn't answer at all.
    async fn is_in_order(&self, id: usize, client: &MiniDspClient) -> Result<bool, ClientError> {
        match client.find_broken_writes().await {
            Ok(broken) => Ok(broken.is_in_order()),
            Err(err) => {
                client.get_master_status().await?;
                tracing::warn!("device {id}: its presets can't be checked yet: {err}");
                Ok(false)
            }
        }
    }

    fn master_lock(&self, serial: u32) -> Arc<Mutex<()>> {
        lock(&self.master_locks).entry(serial).or_default().clone()
    }

    pub async fn lock_master(&self, client: &MiniDspClient) -> OwnedMutexGuard<()> {
        self.master_lock(client.serial()).lock_owned().await
    }

    pub(crate) fn fir_transfer(&self, serial: u32, change: Option<bool>) -> bool {
        let mut transfers = lock(&self.fir_transfers);
        match change {
            Some(true) => transfers.insert(serial),
            Some(false) => transfers.remove(&serial),
            None => transfers.contains(&serial),
        }
    }

    pub async fn shutdown(&self) {
        let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
        self.work.shutting_down.store(true, Ordering::SeqCst);
        if let Some((_, signal)) = self.playback().signal.as_ref() {
            lock(signal).request_stop();
        }
        if let Some(active) = lock(&self.rattle).active.as_ref() {
            lock(&active.generator).request_stop();
        }
        while (self.playback().busy || !lock(&self.work.devices).is_empty())
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let export = async {
            let clients: Vec<_> = self.devices.read().await.values().cloned().collect();
            for client in clients {
                self.shadow_cache
                    .store(client.serial(), client.state_to_keep().await);
            }
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if tokio::time::timeout(remaining.max(Duration::from_millis(100)), export)
            .await
            .is_err()
        {
            tracing::warn!("shutting down with a device still busy; its newest state is not saved");
        }
        self.flush_shadow_cache();
    }

    /// Config overrides persisted runtime settings when explicitly supplied.
    pub async fn load_settings(
        &self,
        configured: Option<f64>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let settings = if configured.is_some() {
            minidsp_protocol::settings::Settings::new(configured)?
        } else {
            match fs::read(self.settings_path()) {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Default::default(),
                Err(err) => return Err(err.into()),
            }
        };
        *self.settings.write().await = settings;
        Ok(())
    }

    pub fn persist_settings(
        &self,
        settings: minidsp_protocol::settings::Settings,
    ) -> std::io::Result<()> {
        let path = self.settings_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, serde_json::to_vec_pretty(&settings)?)?;
        fs::rename(temporary, path)
    }

    fn settings_path(&self) -> PathBuf {
        self.shadow_cache.path.with_file_name("settings.json")
    }

    pub async fn remove_device(&self, id: usize) {
        self.devices.write().await.remove(&id);
    }

    pub async fn get_device(&self, id: usize) -> Option<Arc<MiniDspClient>> {
        self.devices.read().await.get(&id).cloned()
    }

    /// Match the upstream TCP binding precedence: serial, index, then first local device.
    pub async fn bridge_device(
        &self,
        index: Option<usize>,
        serial: Option<u32>,
    ) -> Option<Arc<MiniDspClient>> {
        let devices = self.devices.read().await;
        if let Some(serial) = serial {
            devices
                .values()
                .find(|client| client.serial() == serial)
                .cloned()
        } else if let Some(index) = index {
            devices.get(&index).cloned()
        } else {
            devices
                .iter()
                .min_by_key(|(id, client)| (!client.transport_url().starts_with("usb:"), **id))
                .map(|(_, client)| client.clone())
        }
    }

    pub async fn device_count(&self) -> usize {
        self.devices.read().await.len()
    }

    pub async fn persist_device_shadow(&self, client: &MiniDspClient) {
        if let Err(err) = client.refresh_modification_tokens().await {
            tracing::warn!(
                "failed to refresh modification tokens before persisting shadow cache: {err}"
            );
        }
        self.shadow_cache
            .store(client.serial(), client.state_to_keep().await);
    }

    pub fn try_begin_playback(&self) -> bool {
        !self.work.is_shutting_down() && !std::mem::replace(&mut self.playback().busy, true)
    }

    pub fn finish_playback(&self) {
        let mut playback = self.playback();
        playback.busy = false;
        playback.signal = None;
    }

    pub fn playback_status(&self) -> PlaybackStatus {
        let playback = self.playback();
        PlaybackStatus {
            playing: playback.busy,
            last: playback.last.clone(),
        }
    }

    pub fn prepare_playback(&self, id: usize, signal: Arc<StdMutex<PlaybackGenerator>>) {
        if self.work.is_shutting_down() {
            lock(&signal).request_stop();
        }
        self.playback().signal = Some((id, signal));
    }

    pub fn request_playback_stop(&self, id: usize) -> bool {
        let playback = self.playback();
        let Some((_, signal)) = playback.signal.as_ref().filter(|(device, _)| *device == id) else {
            return false;
        };
        signal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .request_stop();
        true
    }

    pub fn record_playback_run_started(&self, response: &PlayResponse) {
        self.playback().last = Some(PlaybackRunStatus::started(response));
    }

    /// Settle the run recorded by `record_playback_run_started()`.
    pub fn finish_last_playback_run(&self, error: Option<String>) {
        let mut playback = self.playback();
        let stopped = playback.signal.take().is_some_and(|(_, signal)| {
            signal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .was_stopped()
        });
        if let Some(run) = playback.last.as_mut() {
            run.finish(error, stopped);
        }
    }

    pub fn set_last_playback_run_source_restore_error(&self, error: String) {
        if let Some(run) = self.playback().last.as_mut() {
            run.source_restore_error = Some(error);
        }
    }

    fn playback(&self) -> std::sync::MutexGuard<'_, PlaybackState> {
        self.playback.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn prepare_rattle(
        &self,
        device_id: usize,
        generator: Arc<StdMutex<RattleGenerator>>,
        output_latency_us: Arc<AtomicI64>,
    ) {
        if self.work.is_shutting_down() {
            lock(&generator).request_stop();
        }
        self.rattle.lock().unwrap_or_else(|e| e.into_inner()).active = Some(ActiveRattle {
            device_id,
            generator,
            output_latency_us,
            started: false,
            audio_finished: false,
        });
    }

    pub fn record_rattle_run_started(&self, response: &RattleResponse) {
        let mut rattle = self.rattle.lock().unwrap_or_else(|e| e.into_inner());
        rattle.last = Some(RattleRunStatus::started(response));
        if let Some(active) = &mut rattle.active {
            active.started = true;
        }
    }

    pub fn rattle_status(&self, id: usize) -> RattleStatus {
        let rattle = self.rattle.lock().unwrap_or_else(|e| e.into_inner());
        let active = rattle.active.as_ref().filter(|run| run.device_id == id);
        let current = active
            .filter(|run| run.started && !run.audio_finished)
            .and_then(|active| {
                let run = rattle.last.as_ref()?;
                let sample = elapsed_samples(
                    run.started_at_us,
                    crate::playback::server_time_us(),
                    run.schedule.sample_rate,
                    active.output_latency_us.load(Ordering::SeqCst),
                );
                // A stopped generator can end well before the planned schedule.
                let generator = active.generator.lock().unwrap_or_else(|e| e.into_inner());
                if generator.is_finished() && sample >= generator.cursor() {
                    return None;
                }
                run.schedule.current_at(sample)
            });
        RattleStatus {
            playing: active.is_some(),
            current,
            last: rattle.last.clone(),
        }
    }

    pub fn request_rattle_stop(&self, id: usize) -> bool {
        let rattle = self.rattle.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = rattle.active.as_ref().filter(|run| run.device_id == id) else {
            return false;
        };
        active
            .generator
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .request_stop();
        true
    }

    pub fn finish_rattle_audio(&self, error: Option<String>) {
        let mut rattle = self.rattle.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = &mut rattle.active else {
            return;
        };
        active.audio_finished = true;
        let started = active.started;
        let stopped = active
            .generator
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .was_stopped();
        if started && let Some(run) = &mut rattle.last {
            if error.is_none() && stopped {
                run.stopped();
            } else {
                run.finish(error);
            }
        }
    }

    pub fn finish_rattle(&self, volume_error: Option<String>, source_error: Option<String>) {
        let mut rattle = self.rattle.lock().unwrap_or_else(|e| e.into_inner());
        if rattle.active.as_ref().is_some_and(|active| active.started)
            && let Some(run) = &mut rattle.last
        {
            run.set_restore_errors(volume_error, source_error);
        }
        rattle.active = None;
        drop(rattle);
        self.finish_playback();
    }

    pub fn try_begin_device_operation(&self, id: usize) -> bool {
        self.work.try_begin(id, DeviceWork::Exclusive)
    }

    pub fn finish_device_operation(&self, id: usize) {
        self.work.finish(id);
    }

    pub fn device_operation_active(&self, id: usize) -> bool {
        self.work.is_shutting_down()
            || lock(&self.work.devices).get(&id) == Some(&DeviceWork::Exclusive)
    }

    pub(crate) async fn operation_active_for(&self, client: &Arc<MiniDspClient>) -> bool {
        match self.id_of(client).await {
            Some(id) => self.device_operation_active(id),
            None => self.work.is_shutting_down(),
        }
    }

    async fn id_of(&self, client: &Arc<MiniDspClient>) -> Option<usize> {
        let devices = self.devices.read().await;
        let mut listed = devices.iter();
        listed.find_map(|(id, listed)| Arc::ptr_eq(listed, client).then_some(*id))
    }

    /// Take note of what `program` is about to send, so that no exclusive work begins
    /// between two of its packets. False if some has begun.
    pub(crate) async fn note_sent(
        &self,
        client: &Arc<MiniDspClient>,
        program: u32,
        payload: &[u8],
    ) -> bool {
        let id = self.id_of(client).await;
        let work = lock(&self.work.devices);
        let has_others = id.is_some_and(|id| work.get(&id) == Some(&DeviceWork::Exclusive));
        if has_others || self.work.is_shutting_down() {
            return false;
        }
        client.note_sent(program, payload);
        true
    }

    pub fn try_begin_shared_operation(&self, id: usize) -> bool {
        self.work.try_begin(id, DeviceWork::Shared)
    }

    async fn prepare_restore_shadow(
        &self,
        client: &MiniDspClient,
        cached_shadow: Option<DeviceShadowState>,
    ) -> Result<Option<DeviceShadowState>, ClientError> {
        let mut shadow = cached_shadow.unwrap_or_default();

        let mut read = client.refresh_modification_tokens().await;
        for _ in 1..TOKEN_READS {
            if read.is_err() {
                read = client.refresh_modification_tokens().await;
            }
        }
        match read {
            Ok(()) => {
                let current_tokens = client.export_shadow_state().await.preset_tokens;
                if client.reads_stored_presets().await? {
                    shadow = DeviceShadowState {
                        preset_tokens: current_tokens,
                        measurement: shadow.measurement,
                        ..Default::default()
                    };
                    return Ok(has_shadow_data(&shadow).then_some(shadow));
                }
                if !current_tokens.is_empty() {
                    shadow = filter_shadow_state_by_tokens(&shadow, &current_tokens);
                }
            }
            Err(err @ (ClientError::Transport(_) | ClientError::Timeout))
                if client.supports_default_preset_reset() =>
            {
                return Err(err);
            }
            Err(err) => {
                tracing::warn!(
                    "cannot read the modification tokens, so what is stored about the presets can't be checked: {err}"
                );
                shadow.trusted_snapshot_presets.clear();
                return Ok(has_shadow_data(&shadow).then_some(shadow));
            }
        }

        let missing = shadow
            .preset_tokens
            .iter()
            .filter(|(slot, _)| {
                !shadow.presets.contains_key(slot)
                    && !shadow.invalidated_snapshot_presets.contains(slot)
            })
            .map(|(slot, token)| (*slot, *token))
            .collect();
        let imported = minidsp::snapshot::load_official_presets(
            client.profile(),
            &client.device_info().product_name,
            client.serial(),
            &missing,
        );
        if !imported.is_empty() {
            tracing::info!(
                "imported {} preset(s) from the Device Console files for serial {}",
                imported.len(),
                client.serial()
            );
        }
        let defaults = minidsp::snapshot::default_presets(client.profile(), &missing);
        for (slot, preset) in imported.into_iter().chain(defaults) {
            shadow.presets.insert(slot, preset);
            shadow.trusted_snapshot_presets.insert(slot);
        }

        Ok(has_shadow_data(&shadow).then_some(shadow))
    }
}

/// Nobody else may work on the device while this lives.
struct Reservation {
    work: Arc<WorkList>,
    id: usize,
}

impl Reservation {
    /// `None` while someone else is at work on it.
    fn new(work: &Arc<WorkList>, id: usize) -> Option<Self> {
        let is_free = work.try_begin(id, DeviceWork::Exclusive);
        is_free.then(|| Self {
            work: work.clone(),
            id,
        })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.work.finish(self.id);
    }
}

/// Looks after a device for as long as it is listed.
struct DeviceWatch {
    id: usize,
    cache: Arc<ShadowCache>,
    settings: Arc<RwLock<minidsp_protocol::settings::Settings>>,
    master: Arc<Mutex<()>>,
    work: Arc<WorkList>,
    /// The connection and the maximum volume that was applied on it.
    enforced: Option<(u64, minidsp_protocol::settings::Settings)>,
    care: PresetCare,
    /// Presets weren't in order when the device was connected.
    reserved: Option<Reservation>,
}

impl DeviceWatch {
    async fn run(mut self, client: Weak<MiniDspClient>) {
        let id = self.id;
        loop {
            if self.reserved.is_none() {
                tokio::time::sleep(WATCH_INTERVAL).await;
            }
            let Some(client) = client.upgrade() else {
                return;
            };
            if let Err(err) = client.poll_active_preset().await {
                tracing::debug!("device {id}: status poll failed: {err}");
            }
            self.enforce_maximum_volume(&client).await;
            if let Err(err) = self.look_after_presets(&client).await {
                tracing::debug!("device {id}: presets not checked yet: {err}");
            }
            if client.take_unsaved_revocation() {
                self.remember(&client).await;
            }
        }
    }

    async fn remember(&self, client: &MiniDspClient) {
        self.cache
            .store(client.serial(), client.state_to_keep().await);
    }

    async fn enforce_maximum_volume(&mut self, client: &MiniDspClient) {
        let id = self.id;
        let epoch = client.reconnect_epoch();
        let current = *self.settings.read().await;
        if self.enforced == Some((epoch, current)) {
            return;
        }
        let _master = self.master.lock().await;
        match client.enforce_volume_settings(current).await {
            Ok(()) => {
                if self.enforced.is_none() {
                    tracing::info!("maximum volume applied to device {id}");
                }
                self.enforced = Some((epoch, current));
            }
            Err(err) => tracing::debug!("device {id}: maximum volume not applied yet: {err}"),
        }
    }

    /// Put presets in order when work on them broke off. Unless that was our own or
    /// the device is silent, a program or another controller may still be at it.
    async fn look_after_presets(&mut self, client: &MiniDspClient) -> Result<(), ClientError> {
        let id = self.id;
        let is_shared = !is_only_here(client);
        let now = || Instant::now().into_std();
        let reserved = self.reserved.take();
        let connection = client.reconnect_epoch();
        let has_to_mute = (self.care).has_to_mute(connection, &client.unfinished(), now());
        if has_to_mute && let Some(_reserved) = Reservation::new(&self.work, id) {
            return client.mute_mixture().await;
        }
        let is_busy = reserved.is_none() && lock(&self.work.devices).contains_key(&id);
        let is_due = (self.care).is_due(connection, &client.unfinished(), is_shared, now());
        if is_busy || !is_due {
            return Ok(());
        }
        let Some(broken) = client.look_after(&mut self.care, is_shared).await? else {
            return Ok(());
        };
        let Some(_reserved) = reserved.or_else(|| Reservation::new(&self.work, id)) else {
            return Ok(());
        };
        if client.is_program_sending() {
            return Ok(());
        }
        tracing::warn!("device {id}: putting its presets in order: {broken:?}");
        let repaired = client.repair(&broken).await;
        self.remember(client).await;
        match repaired {
            Ok(()) => tracing::info!("device {id}: the work on its presets is done"),
            Err(err) => {
                let pause = self.care.note_failure(&client.unfinished(), now());
                tracing::warn!(
                    "device {id}: its presets aren't in order yet, next try in {pause:?}: {err}"
                );
            }
        }
        Ok(())
    }
}

/// Whether no other controller can be at work on the device.
fn is_only_here(client: &MiniDspClient) -> bool {
    client.transport_url().starts_with("usb:")
}

pub fn default_cache_path() -> PathBuf {
    let var = |name| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let folder = var("HOME")
        .map(|home| home.join(".config"))
        .or_else(|| var("APPDATA"))
        .or_else(|| var("USERPROFILE").map(|home| home.join(".config")))
        .unwrap_or_else(|| {
            tracing::warn!("no home folder; settings are kept in the temporary folder");
            std::env::temp_dir()
        });
    folder.join("minidsp-open").join("shadow-cache.json")
}

pub fn stored_tokens(cache: &Path, serial: u32) -> HashMap<u8, [u8; 4]> {
    let Some(mut stored) = load_shadow_cache(cache).devices.remove(&serial) else {
        return HashMap::new();
    };
    stored
        .preset_tokens
        .retain(|slot, _| stored.trusted_snapshot_presets.contains(slot));
    stored.preset_tokens
}

fn load_shadow_cache(path: &Path) -> PersistedShadowCache {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("cannot read {}: {err}", path.display());
            }
            return Default::default();
        }
    };
    let mut cache: PersistedShadowCache = serde_json::from_slice(&bytes).unwrap_or_else(|err| {
        let aside = path.with_file_name("shadow-cache.corrupt.json");
        tracing::warn!(
            "{} is damaged ({err}); moving it to {}",
            path.display(),
            aside.display()
        );
        if let Err(err) = fs::rename(path, &aside) {
            tracing::warn!("could not move the damaged cache: {err}");
        }
        Default::default()
    });
    if cache.version < CACHE_VERSION && !cache.devices.is_empty() {
        tracing::info!(
            "{} is from an older version; presets changed with it count as unknown",
            path.display()
        );
        cache.devices.clear();
    }
    cache
}

fn write_shadow_cache(
    path: &Path,
    devices: HashMap<u32, DeviceShadowState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    let mut file = fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(&PersistedShadowCache {
        version: CACHE_VERSION,
        devices,
    })?)?;
    file.sync_all()?;
    fs::rename(temporary, path)?;
    Ok(())
}

fn has_shadow_data(state: &DeviceShadowState) -> bool {
    state.measurement.is_some()
        || !state.invalidated_snapshot_presets.is_empty()
        || !state.presets.is_empty()
        || !state.peq.is_empty()
        || !state.selector.is_empty()
        || !state.scalar.is_empty()
}

fn filter_shadow_state_by_tokens(
    state: &DeviceShadowState,
    current_tokens: &HashMap<u8, [u8; 4]>,
) -> DeviceShadowState {
    if state.preset_tokens.is_empty() {
        let mut unchanged = state.clone();
        unchanged.preset_tokens = current_tokens.clone();
        return unchanged;
    }

    let mut filtered = state.clone();
    filtered
        .presets
        .retain(|slot, _| state.preset_tokens.get(slot) == current_tokens.get(slot));
    for known in [
        &mut filtered.trusted_snapshot_presets,
        &mut filtered.invalidated_snapshot_presets,
    ] {
        known.retain(|slot| state.preset_tokens.get(slot) == current_tokens.get(slot));
    }
    if state.preset_tokens != *current_tokens {
        // Legacy copies have no preset identity and cannot be trusted after
        // any token changes; matching per-preset entries remain available.
        filtered.peq.clear();
        filtered.selector.clear();
        filtered.scalar.clear();
    }
    filtered.preset_tokens = current_tokens.clone();
    filtered
}

#[cfg(test)]
mod tests {
    use super::*;
    use minidsp::client::PresetShadowState;

    #[test]
    fn filter_shadow_state_keeps_only_matching_presets() {
        let state = DeviceShadowState {
            presets: HashMap::from([
                (0, PresetShadowState::default()),
                (1, PresetShadowState::default()),
            ]),
            peq: HashMap::from([(
                1,
                minidsp::client::CachedPeqShadow {
                    coeffs: [1.0, 0.0, 0.0, 0.0, 0.0],
                    bypass: false,
                },
            )]),
            selector: HashMap::from([(2, 3)]),
            scalar: HashMap::from([(4, 5)]),
            preset_tokens: HashMap::from([
                (0, [0x11, 0x22, 0x33, 0x44]),
                (1, [0xaa, 0xbb, 0xcc, 0xdd]),
            ]),
            ..DeviceShadowState::default()
        };
        let filtered = filter_shadow_state_by_tokens(
            &state,
            &HashMap::from([(0, [0x11, 0x22, 0x33, 0x44]), (1, [1, 2, 3, 4])]),
        );
        assert!(filtered.peq.is_empty());
        assert!(filtered.selector.is_empty());
        assert!(filtered.scalar.is_empty());
        assert!(filtered.presets.contains_key(&0));
        assert!(!filtered.presets.contains_key(&1));
        assert_eq!(filtered.preset_tokens.get(&1), Some(&[1, 2, 3, 4]));
    }

    #[test]
    fn filter_shadow_state_preserves_legacy_values_when_tokens_match() {
        let state = DeviceShadowState {
            selector: HashMap::from([(2, 3)]),
            scalar: HashMap::from([(4, 5)]),
            preset_tokens: HashMap::from([(0, [1, 2, 3, 4])]),
            ..DeviceShadowState::default()
        };
        assert_eq!(
            filter_shadow_state_by_tokens(&state, &state.preset_tokens),
            state
        );
    }
}
