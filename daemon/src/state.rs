//! Shared daemon state — device registry, broadcast channels.

use minidsp::client::{DeviceShadowState, MiniDspClient};
use minidsp_protocol::playback::{
    PlayResponse, PlaybackGenerator, PlaybackRunStatus, PlaybackStatus,
};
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
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock};

const CACHE_WRITE_DELAY: Duration = Duration::from_secs(1);
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
const REACHABLE_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(4500);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedShadowCache {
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
    shutting_down: AtomicBool,
    playback: StdMutex<PlaybackState>,
    rattle: StdMutex<RattleState>,
    busy_devices: StdMutex<HashMap<usize, DeviceWork>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceWork {
    Exclusive,
    /// Refuses other work, but not reads and master controls.
    Shared,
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
            shutting_down: AtomicBool::new(false),
            playback: StdMutex::new(PlaybackState::default()),
            rattle: StdMutex::new(RattleState::default()),
            busy_devices: StdMutex::new(HashMap::new()),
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
        match client {
            Some(client) => tokio::time::timeout(REACHABLE_TIMEOUT, client.get_master_status())
                .await
                .is_ok_and(|status| status.is_ok()),
            None => false,
        }
    }

    pub async fn attach(&self, client: Arc<MiniDspClient>) -> Option<usize> {
        let _attaching = self.attaching.lock().await;
        let serial = client.serial();
        let known = self
            .devices
            .read()
            .await
            .iter()
            .find(|(_, old)| old.serial() == serial)
            .map(|(id, old)| (*id, old.clone()));
        let id = match known {
            Some((id, old)) => {
                if self.is_reachable(serial).await {
                    return None;
                }
                self.shadow_cache
                    .store(serial, old.export_shadow_state().await);
                id
            }
            None => {
                let devices = self.devices.read().await;
                (0..)
                    .find(|id| !devices.contains_key(id))
                    .unwrap_or_default()
            }
        };
        self.add_device(id, client).await;
        Some(id)
    }

    pub async fn add_device(&self, id: usize, client: Arc<MiniDspClient>) {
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
        watch_device(
            id,
            Arc::downgrade(&client),
            self.settings.clone(),
            master,
            enforced,
        );

        let cached_shadow = self.shadow_cache.get(client.serial());
        if let Some(shadow) = self.prepare_restore_shadow(&client, cached_shadow).await {
            client.apply_shadow_state(&shadow).await;
            self.shadow_cache.store(client.serial(), shadow);
        }
        self.devices.write().await.insert(id, client);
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
        self.shutting_down.store(true, Ordering::SeqCst);
        if let Some((_, signal)) = self.playback().signal.as_ref() {
            lock(signal).request_stop();
        }
        if let Some(active) = lock(&self.rattle).active.as_ref() {
            lock(&active.generator).request_stop();
        }
        while (self.playback().busy || !lock(&self.busy_devices).is_empty())
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let export = async {
            let clients: Vec<_> = self.devices.read().await.values().cloned().collect();
            for client in clients {
                self.shadow_cache
                    .store(client.serial(), client.export_shadow_state().await);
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
            .store(client.serial(), client.export_shadow_state().await);
    }

    pub async fn persist_device_shadow_after_preset_mutation(&self, client: &MiniDspClient) {
        if let Err(err) = client.save_active_preset_token().await {
            tracing::warn!(
                "failed to save active preset token before persisting shadow cache: {err}"
            );
        }
        self.persist_device_shadow(client).await;
    }

    pub fn try_begin_playback(&self) -> bool {
        !self.shutting_down.load(Ordering::SeqCst)
            && !std::mem::replace(&mut self.playback().busy, true)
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
        if self.shutting_down.load(Ordering::SeqCst) {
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
        if self.shutting_down.load(Ordering::SeqCst) {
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

    fn try_begin_work(&self, id: usize, work: DeviceWork) -> bool {
        let mut busy = self.busy_devices.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutting_down.load(Ordering::SeqCst) || busy.contains_key(&id) {
            return false;
        }
        busy.insert(id, work);
        true
    }

    pub fn try_begin_device_operation(&self, id: usize) -> bool {
        self.try_begin_work(id, DeviceWork::Exclusive)
    }

    pub fn finish_device_operation(&self, id: usize) {
        lock(&self.busy_devices).remove(&id);
    }

    pub fn device_operation_active(&self, id: usize) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
            || lock(&self.busy_devices).get(&id) == Some(&DeviceWork::Exclusive)
    }

    pub(crate) async fn operation_active_for(&self, client: &Arc<MiniDspClient>) -> bool {
        let id = self
            .devices
            .read()
            .await
            .iter()
            .find_map(|(id, listed)| Arc::ptr_eq(listed, client).then_some(*id));
        match id {
            Some(id) => self.device_operation_active(id),
            None => self.shutting_down.load(Ordering::SeqCst),
        }
    }

    pub fn try_begin_shared_operation(&self, id: usize) -> bool {
        self.try_begin_work(id, DeviceWork::Shared)
    }

    async fn prepare_restore_shadow(
        &self,
        client: &MiniDspClient,
        cached_shadow: Option<DeviceShadowState>,
    ) -> Option<DeviceShadowState> {
        let mut shadow = cached_shadow.unwrap_or_default();

        let current_tokens = match client.refresh_modification_tokens().await {
            Ok(()) => client.export_shadow_state().await.preset_tokens,
            Err(err) => {
                tracing::warn!("failed to refresh preset tokens before shadow restore: {err}");
                shadow.preset_tokens.clone()
            }
        };

        if !current_tokens.is_empty() {
            shadow = filter_shadow_state_by_tokens(&shadow, &current_tokens);
        }

        let missing = shadow
            .preset_tokens
            .iter()
            .filter(|(slot, _)| !shadow.presets.contains_key(slot))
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
        for (slot, preset) in imported {
            shadow.presets.insert(slot, preset);
            shadow.trusted_snapshot_presets.insert(slot);
        }

        has_shadow_data(&shadow).then_some(shadow)
    }
}

fn watch_device(
    id: usize,
    client: std::sync::Weak<MiniDspClient>,
    settings: Arc<RwLock<minidsp_protocol::settings::Settings>>,
    master: Arc<Mutex<()>>,
    mut enforced: Option<(u64, minidsp_protocol::settings::Settings)>,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(WATCH_INTERVAL).await;
            let Some(client) = client.upgrade() else {
                return;
            };
            if let Err(err) = client.poll_active_preset().await {
                tracing::debug!("device {id}: status poll failed: {err}");
            }
            let epoch = client.reconnect_epoch();
            let current = *settings.read().await;
            if enforced == Some((epoch, current)) {
                continue;
            }
            let _master = master.lock().await;
            match client.enforce_volume_settings(current).await {
                Ok(()) => {
                    if enforced.is_none() {
                        tracing::info!("maximum volume applied to device {id}");
                    }
                    enforced = Some((epoch, current));
                }
                Err(err) => tracing::debug!("device {id}: maximum volume not applied yet: {err}"),
            }
        }
    });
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
    serde_json::from_slice(&bytes).unwrap_or_else(|err| {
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
    })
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
        devices,
    })?)?;
    file.sync_all()?;
    fs::rename(temporary, path)?;
    Ok(())
}

fn has_shadow_data(state: &DeviceShadowState) -> bool {
    state.measurement.is_some()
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
    filtered
        .trusted_snapshot_presets
        .retain(|slot| state.preset_tokens.get(slot) == current_tokens.get(slot));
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
