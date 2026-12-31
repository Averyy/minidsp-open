//! Persistent controller settings, independent of the connected MiniDSP.

use crate::auth::StoredPassword;
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use minidsp_protocol::auth::PasswordRecord;
use minidsp_protocol::settings::Settings;
use std::collections::BTreeMap;
use std::sync::Mutex;

pub static SETTINGS: Mutex<Settings> = Mutex::new(Settings::OFF);

/// The outputs that get BEQ filters, one bit each, for the serial number of the
/// MiniDSP they were chosen for.
static BEQ_OUTPUTS: Mutex<BTreeMap<u32, u32>> = Mutex::new(BTreeMap::new());
const BEQ_OUTPUTS_KEY: &str = "beq_outputs";

pub fn beq_outputs(serial: u32) -> Vec<usize> {
    let all = BEQ_OUTPUTS.lock().unwrap_or_else(|err| err.into_inner());
    let chosen = all.get(&serial).copied().unwrap_or(0);
    (0..32).filter(|output| chosen >> output & 1 == 1).collect()
}

pub fn save_beq_outputs(
    partition: &EspDefaultNvsPartition,
    serial: u32,
    outputs: &[usize],
) -> Result<(), esp_idf_svc::sys::EspError> {
    let mut all = BEQ_OUTPUTS.lock().unwrap_or_else(|err| err.into_inner());
    let mut changed = all.clone();
    changed.insert(
        serial,
        outputs.iter().fold(0, |bits, output| bits | 1 << output),
    );
    let json = serde_json::to_vec(&changed).unwrap_or_default();
    EspNvs::<NvsDefault>::new(partition.clone(), "settings", true)?
        .set_blob(BEQ_OUTPUTS_KEY, &json)?;
    *all = changed;
    Ok(())
}

fn stored_beq_outputs(
    nvs: &EspNvs<NvsDefault>,
) -> Result<BTreeMap<u32, u32>, Box<dyn std::error::Error>> {
    let mut json = vec![0; nvs.blob_len(BEQ_OUTPUTS_KEY)?.unwrap_or(0)];
    Ok(match nvs.get_blob(BEQ_OUTPUTS_KEY, &mut json)? {
        Some(json) => serde_json::from_slice(json)?,
        None => BTreeMap::new(),
    })
}

/// Never fails boot. An unreadable ceiling is logged and left off; an
/// unreadable password record keeps the board locked until BOOT recovery,
/// so corruption or a newer record format after a rollback can't open it.
pub fn load(partition: &EspDefaultNvsPartition) {
    let nvs = match EspNvs::<NvsDefault>::new(partition.clone(), "settings", true) {
        Ok(nvs) => nvs,
        Err(e) => {
            log::error!("settings: NVS namespace unavailable ({e}); password locked, no ceiling");
            crate::auth::load(partition, StoredPassword::Unreadable);
            return;
        }
    };
    let settings = match nvs.get_u16("max_vol") {
        Ok(Some(value)) if value <= 254 => {
            Settings::new(Some(-0.5 * f64::from(value))).unwrap_or(Settings::OFF)
        }
        Ok(Some(255) | None) => Settings::OFF,
        Ok(Some(value)) => {
            log::error!("settings: ignoring invalid stored maximum volume {value}");
            Settings::OFF
        }
        Err(e) => {
            log::error!("settings: could not read maximum volume: {e}");
            Settings::OFF
        }
    };
    match stored_beq_outputs(&nvs) {
        Ok(outputs) => *BEQ_OUTPUTS.lock().unwrap_or_else(|err| err.into_inner()) = outputs,
        Err(e) => log::error!("settings: could not read the outputs for BEQ filters: {e}"),
    }
    let mut bytes = [0; minidsp_protocol::auth::RECORD_BYTES];
    let password = match nvs.get_blob("password", &mut bytes) {
        Ok(None) => StoredPassword::None,
        Ok(Some(bytes)) => {
            match PasswordRecord::decode(bytes) {
                Some(record) => StoredPassword::Valid(record),
                None => {
                    log::error!("settings: stored password record is unreadable; locked until BOOT recovery");
                    StoredPassword::Unreadable
                }
            }
        }
        Err(e) => {
            log::error!(
                "settings: could not read password record ({e}); locked until BOOT recovery"
            );
            StoredPassword::Unreadable
        }
    };
    crate::auth::load(partition, password);
    *SETTINGS.lock().unwrap_or_else(|err| err.into_inner()) = settings;
}

/// A sentinel clears the ceiling; new flags can join this NVS namespace.
pub fn save(
    partition: &EspDefaultNvsPartition,
    settings: Settings,
) -> Result<(), esp_idf_svc::sys::EspError> {
    let nvs = EspNvs::<NvsDefault>::new(partition.clone(), "settings", true)?;
    let raw = settings
        .max_volume_db()
        .map_or(255, |db| (-2.0 * db) as u16);
    nvs.set_u16("max_vol", raw)?;
    Ok(())
}

/// Save before publishing the new auth state, so a failed write retains protection.
pub fn save_password(
    partition: &EspDefaultNvsPartition,
    record: Option<&PasswordRecord>,
) -> Result<(), esp_idf_svc::sys::EspError> {
    let nvs = EspNvs::<NvsDefault>::new(partition.clone(), "settings", true)?;
    if let Some(record) = record {
        nvs.set_blob("password", &record.encode())?;
    } else {
        nvs.remove("password")?;
    }
    Ok(())
}
