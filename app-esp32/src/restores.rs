use minidsp_protocol::eeprom::MasterStatusRaw;
use minidsp_protocol::settings::volume_to_raw;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "espidf")]
pub use board::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Restore {
    pub volume: Option<VolumeRestore>,
    pub source: Option<u8>,
    pub mute: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct VolumeRestore {
    pub session_db: f32,
    pub previous_db: f32,
}

impl Restore {
    pub fn unless_changed_since(self, now: &MasterStatusRaw, usb: Option<u8>) -> Self {
        Self {
            volume: self
                .volume
                .filter(|volume| volume_to_raw(volume.session_db) == Some(now.volume)),
            source: self.source.filter(|_| Some(now.source) == usb),
            mute: self.mute,
        }
    }
}

#[cfg(target_os = "espidf")]
mod board {
    use super::Restore;
    use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
    use log::warn;
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;
    use std::sync::{Condvar, Mutex, MutexGuard, Once};
    use std::time::Duration;

    type Restores = BTreeMap<u32, Restore>;

    static PENDING: Mutex<Restores> = Mutex::new(BTreeMap::new());
    static RUN: Mutex<Restores> = Mutex::new(BTreeMap::new());
    static SAVED: Mutex<Restores> = Mutex::new(BTreeMap::new());
    static CHANGED: Condvar = Condvar::new();
    const NVS_NAMESPACE: &str = "restores";
    const NVS_KEY: &str = "by_serial";
    const SAVE_TIMEOUT: Duration = Duration::from_secs(1);

    fn locked(restores: &'static Mutex<Restores>) -> MutexGuard<'static, Restores> {
        restores.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(restores: &mut Restores, serial: u32, restore: Restore) {
        let entry = restores.entry(serial).or_default();
        entry.volume = restore.volume.or(entry.volume);
        entry.source = restore.source.or(entry.source);
        entry.mute = restore.mute.or(entry.mute);
    }

    pub fn on_reattach(serial: u32, restore: Restore) {
        add(&mut locked(&PENDING), serial, restore);
    }

    pub fn take(serial: u32) -> Option<Restore> {
        locked(&PENDING).remove(&serial)
    }

    pub fn after_run(serial: u32, restore: Restore) {
        add(&mut locked(&RUN), serial, restore);
        crate::wake_main_loop();
        let (_saved, waited) = CHANGED
            .wait_timeout_while(locked(&SAVED), SAVE_TIMEOUT, |saved| *saved != to_save())
            .unwrap_or_else(|e| e.into_inner());
        if waited.timed_out() {
            warn!("starting before {restore:?} is saved for a power cut");
        }
    }

    pub fn end_run() {
        locked(&RUN).clear();
        crate::wake_main_loop();
    }

    fn to_save() -> Restores {
        let mut restores = locked(&PENDING).clone();
        for (&serial, &restore) in locked(&RUN).iter() {
            add(&mut restores, serial, restore);
        }
        restores
    }

    /// False if it has to be tried again.
    pub fn save(nvs: &EspDefaultNvsPartition) -> bool {
        let mut saved = locked(&SAVED);
        let restores = to_save();
        if *saved == restores || crate::usb_audio::STREAM_RUNNING.load(Ordering::SeqCst) {
            return true;
        }
        let written = EspNvs::<NvsDefault>::new(nvs.clone(), NVS_NAMESPACE, true).and_then(|ns| {
            if restores.is_empty() {
                ns.remove(NVS_KEY).map(|_| ())
            } else {
                let json = serde_json::to_vec(&restores).unwrap_or_default();
                ns.set_blob(NVS_KEY, &json)
            }
        });
        match &written {
            Ok(()) => {
                *saved = restores;
                CHANGED.notify_all();
            }
            Err(err) => warn!("cannot save what to put back after a power cut: {err}"),
        }
        written.is_ok()
    }

    pub fn wait_for_running_save() {
        drop(locked(&SAVED));
    }

    pub fn load_once(nvs: &EspDefaultNvsPartition) {
        static LOADED: Once = Once::new();
        LOADED.call_once(|| {
            let Some(restores) = read(nvs) else {
                return;
            };
            *locked(&SAVED) = restores.clone();
            for (serial, restore) in restores {
                on_reattach(serial, restore);
            }
        });
    }

    fn read(nvs: &EspDefaultNvsPartition) -> Option<Restores> {
        let ns = EspNvs::<NvsDefault>::new(nvs.clone(), NVS_NAMESPACE, false).ok()?;
        let mut json = vec![0; ns.blob_len(NVS_KEY).ok()??];
        serde_json::from_slice(ns.get_blob(NVS_KEY, &mut json).ok()??).ok()
    }
}
