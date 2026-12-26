//! JSON serialization types — compatible with minidsp-rs wire format.

pub use minidsp_protocol::config_api::*;
use serde::{Deserialize, Serialize};

/// Device info for GET /devices response.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceJson {
    pub url: String,
    pub version: VersionJson,
    pub product_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VersionJson {
    pub hw_id: u8,
    pub fw_major: u8,
    pub fw_minor: u8,
    pub dsp_version: u8,
    pub serial: u32,
}

/// Master status for POST response — null fields INCLUDED.
#[derive(Debug, Serialize, Deserialize)]
pub struct MasterStatusResponseJson {
    pub preset: Option<u8>,
    pub source: Option<String>,
    pub volume: Option<f32>,
    pub mute: Option<bool>,
    pub dirac: Option<bool>,
}

/// Dedicated fail-closed endpoint: legacy /config must never be a fallback.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MuteRestoreJson {
    pub if_snapshot_token: String,
    pub outputs: Vec<MuteRestoreOutputJson>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MuteRestoreOutputJson {
    pub index: u8,
    pub mute: bool,
}

#[cfg(test)]
mod mute_restore_contract_tests {
    use super::MuteRestoreJson;

    #[test]
    fn conditional_restore_requires_token_and_rejects_other_writes() {
        assert!(
            serde_json::from_str::<MuteRestoreJson>(
                r#"{"if_snapshot_token":"opaque","outputs":[{"index":0,"mute":true}]}"#
            )
            .is_ok()
        );
        for body in [
            r#"{"outputs":[{"index":0,"mute":true}]}"#,
            r#"{"if_snapshot_token":"opaque","outputs":[{"index":0,"mute":true,"gain":0}]}"#,
            r#"{"if_snapshot_token":"opaque","outputs":[{"index":0,"mute":true}],"master_status":{"preset":1}}"#,
            r#"{"if_snapshot_token":"opaque","outputs":[{"index":0}]}"#,
        ] {
            assert!(serde_json::from_str::<MuteRestoreJson>(body).is_err());
        }
    }
}
