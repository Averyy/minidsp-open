//! Device snapshots (backup and restore): the JSON both builds read and write,
//! its validation, and the ordered writes a restore makes.

use crate::biquad;
use crate::default_preset::{DefaultPresetImage, default_preset_image_for_dsp};
use crate::device::DeviceProfile;
use crate::device::dsp::{BIQUAD_WORDS, DspTable, FirFilter};
use crate::dialect::ValueFormat;
use crate::harmful::{self, MIN_FIR_TAPS, loadable_fir};
use crate::source::{NOT_INSTALLED, Source};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FORMAT_VERSION: u32 = 1;
/// The token a preset carries after a reset to the default image.
pub const RECOVERY_MODIFICATION_TOKEN: [u8; 4] = [0xFE, 0xEF, 0x8F, 0xCF];
/// The same after Device Console's "Initialize All Presets to Default".
const DEVICE_CONSOLE_RESET_TOKEN: [u8; 4] = [0xFE, 0xED, 0xBE, 0xAF];
/// The token of a preset while the default image is being written to it. Found
/// later, it means that the reset broke off.
pub const UNFINISHED_RESET_TOKEN: [u8; 4] = [0xFE, 0xEF, 0x8F, 0xC0];
/// The same while the first preset is being copied to it.
pub const UNFINISHED_COPY_TOKEN: [u8; 4] = [0xFE, 0xEF, 0x8F, 0xC1];
/// The same while a program writes it as a whole. Only that program knows what it
/// was to hold.
pub const UNFINISHED_SAVE_TOKEN: [u8; 4] = [0xFE, 0xEF, 0x8F, 0xC2];
/// The token of a preset that stays written only in part until someone saves, restores
/// or resets it.
pub const PARTLY_WRITTEN_TOKEN: [u8; 4] = [0xFE, 0xEF, 0x8F, 0xC3];

/// Whether a preset with this token may be written only in part.
pub fn is_unfinished(token: [u8; 4]) -> bool {
    needs_mending(token) || token == PARTLY_WRITTEN_TOKEN
}

/// Whether something can still be done about a preset with this token.
pub fn needs_mending(token: [u8; 4]) -> bool {
    [
        UNFINISHED_RESET_TOKEN,
        UNFINISHED_COPY_TOKEN,
        UNFINISHED_SAVE_TOKEN,
    ]
    .contains(&token)
}

/// Whether a preset with this token was reset to the default image.
pub fn is_reset_token(token: [u8; 4]) -> bool {
    [RECOVERY_MODIFICATION_TOKEN, DEVICE_CONSOLE_RESET_TOKEN].contains(&token)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedPeqShadow {
    pub coeffs: [f32; 5],
    pub bypass: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetShadowState {
    pub peq: HashMap<u16, CachedPeqShadow>,
    pub selector: HashMap<u16, u16>,
    pub scalar: HashMap<u16, u32>,
    #[serde(default)]
    pub fir_blocks: HashMap<u16, Vec<f32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSnapshot {
    pub format_version: u32,
    pub captured_at: String,
    pub tool: SnapshotTool,
    pub device: SnapshotDevice,
    pub transport: SnapshotTransport,
    pub master: SnapshotMasterState,
    pub presets: Vec<PresetSnapshot>,
    pub completeness: SnapshotCompleteness,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotTool {
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotDevice {
    pub serial: u32,
    pub hw_id: u8,
    pub dsp_version: u8,
    pub fw_major: u8,
    pub fw_minor: u8,
    pub product_name: String,
    pub preset_count: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotTransport {
    pub kind: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotMasterState {
    pub active_preset: u8,
    pub source: String,
    pub volume: f32,
    pub mute: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dirac: Option<bool>,
}

/// What a device is set to once its presets are written. The rest is left as it is.
#[derive(Debug, Clone, PartialEq)]
pub struct MasterSettings {
    pub preset: u8,
    pub mute: bool,
    pub source: Option<u8>,
    pub volume: Option<f32>,
    pub dirac: Option<bool>,
}

impl MasterSettings {
    pub fn of(
        profile: &DeviceProfile,
        master: &SnapshotMasterState,
    ) -> Result<Self, SnapshotError> {
        Ok(Self {
            preset: master.active_preset,
            mute: master.mute,
            source: source_index(profile, &master.source)?,
            volume: Some(master.volume),
            dirac: master.dirac,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetSnapshot {
    pub slot: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub complete: bool,
    pub provenance: Vec<SnapshotProvenance>,
    pub completeness: SnapshotCompleteness,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadow: Option<PresetShadowState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fir_blocks: Vec<SnapshotFirBlock>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFirBlock {
    pub data_start: u16,
    pub coefficients: Vec<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotProvenance {
    ControllerShadow,
    LiveDeviceConfig,
    TokenMatchedOfficialXml,
    DefaultPresetImage,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotCompleteness {
    pub strict: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
}

/// Why a snapshot or a copy is refused, before anything is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    Incomplete,
    Invalid(String),
    /// Not all settings of the preset to copy are known.
    UnknownPreset(u8),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => f.write_str("refusing to import an incomplete snapshot"),
            Self::Invalid(message) => f.write_str(message),
            Self::UnknownPreset(preset) => write!(
                f,
                "preset {preset} can't be copied, because not all of its settings are known"
            ),
        }
    }
}

impl std::error::Error for SnapshotError {}

fn invalid(message: impl Into<String>) -> SnapshotError {
    SnapshotError::Invalid(message.into())
}

impl DeviceSnapshot {
    /// `master_issues` are what is uncertain about `master`; each preset's own
    /// issues are added to them.
    #[allow(clippy::too_many_arguments)]
    pub fn assemble(
        tool: SnapshotTool,
        device: SnapshotDevice,
        transport: SnapshotTransport,
        master: SnapshotMasterState,
        presets: Vec<PresetSnapshot>,
        master_issues: Vec<String>,
        notes: Vec<String>,
    ) -> Self {
        let mut issues = master_issues;
        for preset in &presets {
            issues.extend(
                preset
                    .completeness
                    .issues
                    .iter()
                    .map(|issue| format!("preset {}: {issue}", preset.slot)),
            );
        }
        Self {
            format_version: FORMAT_VERSION,
            captured_at: timestamp(),
            tool,
            device,
            transport,
            master,
            presets,
            completeness: SnapshotCompleteness {
                strict: issues.is_empty(),
                issues,
            },
            notes,
        }
    }

    pub fn is_strict_complete(&self) -> bool {
        self.completeness.strict
    }

    pub fn preset_by_slot(&self, slot: u8) -> Option<&PresetSnapshot> {
        self.presets.iter().find(|preset| preset.slot == slot)
    }

    /// What to write so that every other preset becomes the same as the active one.
    pub fn copies_of_active_preset(
        self,
    ) -> Result<(Vec<PresetSnapshot>, MasterSettings), SnapshotError> {
        let active = self.master.active_preset;
        let mut presets = self.presets.into_iter();
        let copied = presets
            .find(|preset| preset.slot == active && preset.complete)
            .ok_or(SnapshotError::UnknownPreset(active))?;
        drop(presets);
        let others = (0..self.device.preset_count).filter(|&slot| slot != active);
        let copies = others.map(|slot| PresetSnapshot {
            slot,
            token: None,
            ..copied.clone()
        });
        let settings = MasterSettings {
            preset: active,
            mute: self.master.mute,
            source: None,
            volume: None,
            dirac: None,
        };
        Ok((copies.collect(), settings))
    }

    pub fn semantically_matches(&self, other: &Self) -> Result<(), Vec<String>> {
        let mut mismatches = Vec::new();
        let mut differs = |what: &str, same: bool| {
            if !same {
                mismatches.push(format!("{what} mismatch"));
            }
        };
        differs("serial", self.device.serial == other.device.serial);
        differs("hw_id", self.device.hw_id == other.device.hw_id);
        differs(
            "dsp_version",
            self.device.dsp_version == other.device.dsp_version,
        );
        differs(
            "active preset",
            self.master.active_preset == other.master.active_preset,
        );
        differs("source", self.master.source == other.master.source);
        differs(
            "volume",
            approx_equal(self.master.volume, other.master.volume, 0.001),
        );
        differs("mute", self.master.mute == other.master.mute);
        differs("dirac", self.master.dirac == other.master.dirac);

        for expected in &self.presets {
            let slot = expected.slot;
            let Some(actual) = other.preset_by_slot(slot) else {
                mismatches.push(format!("missing preset {slot}"));
                continue;
            };
            if expected.token != actual.token {
                mismatches.push(format!("preset {slot} token mismatch"));
            }
            if expected.shadow != actual.shadow {
                mismatches.push(format!("preset {slot} shadow mismatch"));
            }
            let same_fir = expected.fir_blocks.len() == actual.fir_blocks.len()
                && expected.fir_blocks.iter().all(|block| {
                    actual.fir_blocks.iter().any(|other| {
                        other.data_start == block.data_start
                            && other.coefficients.len() == block.coefficients.len()
                            && block
                                .coefficients
                                .iter()
                                .zip(&other.coefficients)
                                .all(|(left, right)| approx_equal(*left, *right, 1e-6))
                    })
                });
            if !same_fir {
                mismatches.push(format!("preset {slot} FIR mismatch"));
            }
        }

        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(mismatches)
        }
    }
}

fn approx_equal(left: f32, right: f32, tolerance: f32) -> bool {
    (left - right).abs() <= tolerance
}

pub fn hex_token(token: [u8; 4]) -> String {
    format!("{:08x}", u32::from_be_bytes(token))
}

pub fn parse_hex_token(token: &str) -> Result<[u8; 4], SnapshotError> {
    if token.len() != 8 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(format!(
            "invalid modification token '{token}': expected 8 hex chars"
        )));
    }
    u32::from_str_radix(token, 16)
        .map(u32::to_be_bytes)
        .map_err(|_| invalid(format!("invalid modification token '{token}'")))
}

/// Now, as RFC 3339 in UTC.
pub fn timestamp() -> String {
    rfc3339(SystemTime::now())
}

/// Times before 1970 are written as 1970.
pub fn rfc3339(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since.as_secs();
    // Howard Hinnant's civil_from_days, with years starting in March.
    let days = seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    let fraction = match since.subsec_nanos() {
        0 => String::new(),
        nanos => format!(".{}", format!("{nanos:09}").trim_end_matches('0')),
    };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{fraction}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// The DSP addresses a preset of this device consists of. A snapshot holds
/// exactly these.
#[derive(Debug, Default)]
pub struct SnapshotAddresses {
    pub peq: BTreeSet<u16>,
    pub scalar: BTreeSet<u16>,
    pub selector: BTreeSet<u16>,
    /// The members of `selector` that hold 0 or 1.
    pub polarity: BTreeSet<u16>,
    pub fir: Vec<FirFilter>,
    /// The members of the sets above that belong to bass management.
    pub bass_management: BTreeSet<u16>,
}

impl SnapshotAddresses {
    fn retain(&self, shadow: &mut PresetShadowState) {
        shadow.peq.retain(|addr, _| self.peq.contains(addr));
        shadow.scalar.retain(|addr, _| self.scalar.contains(addr));
        shadow
            .selector
            .retain(|addr, _| self.selector.contains(addr));
    }
}

/// These addresses in order. `collect` would sort them in a 4 KB buffer on the
/// stack, too much for the main task of an ESP32.
pub(crate) fn in_order(addresses: impl IntoIterator<Item = u16>) -> BTreeSet<u16> {
    let mut ordered = BTreeSet::new();
    ordered.extend(addresses);
    ordered
}

fn bass_management_addresses(table: &DspTable) -> BTreeSet<u16> {
    if table.output_mixer.is_none() {
        return BTreeSet::new();
    }
    let levels = table
        .inputs
        .iter()
        .flat_map(|input| [input.mute, input.gain]);
    let routes = table
        .routes()
        .flat_map(|route| [Some(route.status), route.gain, route.polarity]);
    let groups = table
        .outputs
        .iter()
        .flat_map(|output| output.crossover.iter().skip(2));
    in_order(
        levels
            .chain(routes)
            .flatten()
            .chain(groups.flat_map(|group| group.biquads())),
    )
}

pub fn snapshot_addresses(profile: &DeviceProfile) -> SnapshotAddresses {
    let mut addresses = SnapshotAddresses::default();
    let Some(table) = profile.dsp_table else {
        return addresses;
    };
    for input in table.inputs {
        addresses.selector.extend(input.mute);
        addresses.scalar.extend(input.gain);
        addresses.polarity.extend(input.polarity);
        addresses.fir.extend(input.fir);
    }
    for output in table.outputs {
        addresses.selector.insert(output.mute);
        addresses.scalar.insert(output.gain);
        addresses.scalar.extend(output.delay);
        addresses.polarity.extend(output.polarity);
        addresses.fir.extend(output.fir);
        if let Some(comp) = output.compressor {
            addresses.selector.insert(comp.bypass);
            addresses.scalar.extend(comp.values());
        }
    }
    for route in table.routes() {
        addresses.selector.insert(route.status);
        addresses.scalar.extend(route.gain);
        addresses.polarity.extend(route.polarity);
    }
    addresses.peq.extend(table.biquads());
    addresses.bass_management = bass_management_addresses(table);
    addresses.selector.extend(&addresses.polarity);
    for fir in &addresses.fir {
        addresses.selector.extend([fir.bypass, fir.taps_count]);
    }
    addresses
}

/// What is wrong with a preset's values; empty means a restore accepts them.
/// Values at `may_lack` can be missing.
fn payload_issues(
    profile: &DeviceProfile,
    addresses: &SnapshotAddresses,
    may_lack: &BTreeSet<u16>,
    shadow: &PresetShadowState,
    fir_blocks: &[SnapshotFirBlock],
) -> Vec<String> {
    let mut issues = Vec::new();
    let mut coverage = |kind: &str, wanted: &BTreeSet<u16>, held: Vec<u16>| {
        let held = in_order(held);
        let missing = wanted.difference(&held).copied();
        let missing: Vec<u16> = missing.filter(|addr| !may_lack.contains(addr)).collect();
        let unknown: Vec<u16> = held.difference(wanted).copied().collect();
        if !missing.is_empty() {
            issues.push(format!("missing {kind} values at {missing:?}"));
        }
        if !unknown.is_empty() {
            issues.push(format!("unsupported {kind} addresses {unknown:?}"));
        }
    };
    coverage(
        "filter",
        &addresses.peq,
        shadow.peq.keys().copied().collect(),
    );
    coverage(
        "scalar",
        &addresses.scalar,
        shadow.scalar.keys().copied().collect(),
    );
    coverage(
        "selector",
        &addresses.selector,
        shadow.selector.keys().copied().collect(),
    );

    let filters = shadow
        .peq
        .iter()
        .filter_map(|(addr, entry)| Some((biquad::refusal(&entry.coeffs)?, *addr)));
    let values = shadow.scalar.iter().filter_map(|(addr, &raw)| {
        let reason = harmful::refused_value(profile, *addr, f32::from_bits(raw))?;
        Some((reason, *addr))
    });
    let mut refused: BTreeMap<&str, BTreeSet<u16>> = BTreeMap::new();
    for (reason, addr) in filters.chain(values) {
        refused.entry(reason).or_default().insert(addr);
    }
    for (reason, held) in refused {
        issues.push(format!("{reason}, at {held:?}"));
    }
    for addr in &addresses.selector {
        let Some(&value) = shadow.selector.get(addr) else {
            continue;
        };
        let valid = if addresses.polarity.contains(addr) {
            value <= 1
        } else if let Some(fir) = addresses.fir.iter().find(|fir| fir.taps_count == *addr) {
            value <= fir.max_taps
        } else {
            (1..=3).contains(&value)
        };
        if !valid {
            issues.push(format!("invalid selector value {value} at {addr}"));
        }
    }

    let mut seen = BTreeSet::new();
    for block in fir_blocks {
        let taps = addresses
            .fir
            .iter()
            .find(|fir| fir.data_start == block.data_start)
            .and_then(|fir| shadow.selector.get(&fir.taps_count))
            .map(|&taps| usize::from(taps));
        if !seen.insert(block.data_start)
            || taps.is_none_or(|taps| taps == 0 || block.coefficients.len() != taps)
            || block.coefficients.iter().any(|value| !value.is_finite())
        {
            issues.push(format!(
                "invalid FIR coefficient block at {}",
                block.data_start
            ));
        }
    }
    for fir in &addresses.fir {
        let taps = shadow.selector.get(&fir.taps_count).copied().unwrap_or(0);
        if taps > 0 && !seen.contains(&fir.data_start) {
            issues.push(format!(
                "missing FIR coefficient block for data_start {} with {taps} active taps",
                fir.data_start
            ));
        }
    }
    issues
}

/// Where one preset's values came from, and what is uncertain about them.
#[derive(Debug, Clone, Default)]
pub struct PresetSource {
    pub shadow: Option<PresetShadowState>,
    pub fir_blocks: Vec<SnapshotFirBlock>,
    pub provenance: Vec<SnapshotProvenance>,
    pub issues: Vec<String>,
}

impl PresetSource {
    pub fn unavailable(issue: impl Into<String>) -> Self {
        Self {
            issues: vec![issue.into()],
            ..Self::default()
        }
    }

    pub fn from_shadow(profile: &DeviceProfile, shadow: &PresetShadowState) -> Self {
        Self::build(
            profile,
            shadow.clone(),
            SnapshotProvenance::ControllerShadow,
            Vec::new(),
        )
    }

    pub fn from_official_xml(profile: &DeviceProfile, shadow: PresetShadowState) -> Self {
        Self::build(
            profile,
            shadow,
            SnapshotProvenance::TokenMatchedOfficialXml,
            Vec::new(),
        )
    }

    /// `shadow` holds the active preset as read from the device, with its FIR
    /// blocks; `readback_issues` is what couldn't be read.
    pub fn from_live(
        profile: &DeviceProfile,
        shadow: PresetShadowState,
        readback_issues: Vec<String>,
    ) -> Self {
        Self::build(
            profile,
            shadow,
            SnapshotProvenance::LiveDeviceConfig,
            readback_issues,
        )
    }

    pub fn from_default_image(profile: &DeviceProfile) -> Self {
        match default_preset_image_for_dsp(profile.dsp_version) {
            Some(image) => Self::build(
                profile,
                default_preset_shadow(profile, image),
                SnapshotProvenance::DefaultPresetImage,
                Vec::new(),
            ),
            None => Self::unavailable("no bundled default preset image for this DSP family"),
        }
    }

    fn build(
        profile: &DeviceProfile,
        mut shadow: PresetShadowState,
        provenance: SnapshotProvenance,
        mut issues: Vec<String>,
    ) -> Self {
        let addresses = snapshot_addresses(profile);
        addresses.retain(&mut shadow);
        let mut held = core::mem::take(&mut shadow.fir_blocks);
        let mut fir_blocks = Vec::new();
        for fir in &addresses.fir {
            let taps = usize::from(shadow.selector.get(&fir.taps_count).copied().unwrap_or(0));
            if taps == 0 {
                continue;
            }
            if let Some(mut coefficients) = held.remove(&fir.data_start)
                && coefficients.len() >= taps
            {
                coefficients.truncate(taps);
                fir_blocks.push(SnapshotFirBlock {
                    data_start: fir.data_start,
                    coefficients,
                });
            }
        }
        let none = BTreeSet::new();
        issues.extend(payload_issues(
            profile,
            &addresses,
            &none,
            &shadow,
            &fir_blocks,
        ));
        Self {
            shadow: Some(shadow),
            fir_blocks,
            provenance: vec![provenance],
            issues,
        }
    }

    pub fn into_preset(self, slot: u8, token: Option<[u8; 4]>) -> PresetSnapshot {
        let mut issues = Vec::new();
        match token {
            None => issues.push("missing modification token".to_string()),
            Some(token) if is_unfinished(token) => {
                issues.push("it is only partly written".to_string());
            }
            Some(_) => {}
        }
        issues.extend(self.issues);
        PresetSnapshot {
            slot,
            token: token.map(hex_token),
            complete: issues.is_empty(),
            provenance: self.provenance,
            completeness: SnapshotCompleteness {
                strict: issues.is_empty(),
                issues,
            },
            shadow: self.shadow,
            fir_blocks: self.fir_blocks,
        }
    }
}

/// What the bundled default preset image holds, FIR blocks included.
pub fn default_preset_shadow(
    profile: &DeviceProfile,
    image: &DefaultPresetImage,
) -> PresetShadowState {
    let switches = bypass_switches(image.bypass);
    contents_of(
        profile,
        |addr| image.word(addr),
        |addr| switches.get(&addr).copied(),
    )
}

/// The bypass switches of filters, from the records a preset has them in.
pub(crate) fn bypass_switches(records: &[u8]) -> HashMap<u16, bool> {
    let records = records.as_chunks().0.iter();
    records
        .map(|&[kind, hi, lo]| (u16::from_be_bytes([hi, lo]), kind & 0x80 != 0))
        .collect()
}

/// The settings in a preset as a device stores it, FIR blocks included: `word`
/// gives its words as little-endian numbers, `bypassed` its bypass switches.
pub(crate) fn contents_of(
    profile: &DeviceProfile,
    word: impl Fn(u16) -> Option<u32>,
    bypassed: impl Fn(u16) -> Option<bool>,
) -> PresetShadowState {
    let mut shadow = PresetShadowState::default();
    let addresses = snapshot_addresses(profile);
    let floats = |first: u16, count: u16| -> Option<Vec<f32>> {
        let words = (first..first + count).map(&word);
        words.map(|word| word.map(f32::from_bits)).collect()
    };
    for &addr in &addresses.peq {
        let coeffs = floats(addr, BIQUAD_WORDS).and_then(|words| words.try_into().ok());
        if let Some(coeffs) = coeffs {
            let bypass = bypassed(addr).unwrap_or(false);
            shadow.peq.insert(addr, CachedPeqShadow { coeffs, bypass });
        }
    }
    for &addr in &addresses.selector {
        if let Some(value) = word(addr) {
            shadow.selector.insert(addr, value as u16);
        }
    }
    for &addr in &addresses.scalar {
        if let Some(value) = word(addr) {
            shadow.scalar.insert(addr, value);
        }
    }
    for fir in &addresses.fir {
        let taps = shadow.selector.get(&fir.taps_count).copied().unwrap_or(0);
        if let Some(coefficients) = floats(fir.data_start, taps).filter(|list| !list.is_empty()) {
            shadow.fir_blocks.insert(fir.data_start, coefficients);
        }
    }
    shadow
}

pub fn default_presets(
    profile: &DeviceProfile,
    tokens: &HashMap<u8, [u8; 4]>,
) -> HashMap<u8, PresetShadowState> {
    let reset: Vec<u8> = tokens
        .iter()
        .filter(|&(&slot, &token)| slot < profile.presets && is_reset_token(token))
        .map(|(&slot, _)| slot)
        .collect();
    let image = default_preset_image_for_dsp(profile.dsp_version).filter(|_| !reset.is_empty());
    let Some(image) = image else {
        return HashMap::new();
    };
    let contents = default_preset_shadow(profile, image);
    reset
        .into_iter()
        .map(|slot| (slot, contents.clone()))
        .collect()
}

pub fn restored_token(
    profile: &DeviceProfile,
    preset: &PresetSnapshot,
) -> Result<Option<[u8; 4]>, SnapshotError> {
    let Some(token) = preset.token.as_deref().map(parse_hex_token).transpose()? else {
        return Ok(None);
    };
    if is_unfinished(token) {
        return Ok(None);
    }
    if !is_reset_token(token) {
        return Ok(Some(token));
    }
    let default = PresetSource::from_default_image(profile);
    let unchanged = preset.shadow == default.shadow && preset.fir_blocks == default.fir_blocks;
    Ok(unchanged.then_some(token))
}

/// The unit a restore is about to write to.
#[derive(Debug, Clone, Copy)]
pub struct TargetDevice {
    pub serial: u32,
    pub hw_id: u8,
    pub dsp_version: u8,
}

/// The device's index for a snapshot's source name, `None` on a model without
/// sources to choose from.
pub fn source_index(profile: &DeviceProfile, name: &str) -> Result<Option<u8>, SnapshotError> {
    if name == NOT_INSTALLED || profile.sources.count() == 0 {
        return Ok(None);
    }
    let source = Source::from_str_pascal(name)
        .or_else(|| Source::from_str_lowercase(name))
        .ok_or_else(|| invalid(format!("unknown snapshot source '{name}'")))?;
    let index = profile.sources.index_for_source(source).ok_or_else(|| {
        invalid(format!(
            "snapshot source '{name}' is not available on this device"
        ))
    })?;
    Ok(Some(index))
}

/// Everything that must hold before a restore writes anything. Bass management
/// can be missing: version 0.2 left it out and called its backups complete.
pub fn validate(
    profile: &DeviceProfile,
    target: &TargetDevice,
    snapshot: &DeviceSnapshot,
) -> Result<(), SnapshotError> {
    for (what, held, actual) in [
        ("serial", snapshot.device.serial, target.serial),
        (
            "hw_id",
            u32::from(snapshot.device.hw_id),
            u32::from(target.hw_id),
        ),
        (
            "dsp_version",
            u32::from(snapshot.device.dsp_version),
            u32::from(target.dsp_version),
        ),
    ] {
        if held != actual {
            return Err(invalid(format!(
                "snapshot {what} {held} does not match device {what} {actual}"
            )));
        }
    }
    if snapshot.format_version != FORMAT_VERSION {
        return Err(invalid("unsupported snapshot format version"));
    }
    if !snapshot.completeness.strict || !snapshot.completeness.issues.is_empty() {
        return Err(SnapshotError::Incomplete);
    }
    if profile.dialect.value_format != ValueFormat::Float32 || profile.dsp_table.is_none() {
        return Err(invalid("snapshot restore is not supported on this device"));
    }
    let master = &snapshot.master;
    if snapshot.device.preset_count != profile.presets
        || snapshot.presets.len() != usize::from(profile.presets)
        || master.active_preset >= profile.presets
        || !(-127.5..=0.0).contains(&master.volume)
        || (master.dirac.is_some() && !profile.has_dirac)
    {
        return Err(invalid("invalid snapshot preset coverage or master state"));
    }
    source_index(profile, &master.source)?;

    let addresses = snapshot_addresses(profile);
    let mut slots = BTreeSet::new();
    for preset in &snapshot.presets {
        let slot = preset.slot;
        if slot >= profile.presets || !slots.insert(slot) {
            return Err(invalid("duplicate or out-of-range snapshot preset"));
        }
        if !preset.complete || !preset.completeness.strict || !preset.completeness.issues.is_empty()
        {
            return Err(SnapshotError::Incomplete);
        }
        let token = preset
            .token
            .as_deref()
            .ok_or_else(|| invalid("missing modification token"))?;
        parse_hex_token(token)?;
        let shadow = preset
            .shadow
            .as_ref()
            .ok_or_else(|| invalid("missing snapshot shadow"))?;
        let may_lack = &addresses.bass_management;
        let issues = payload_issues(profile, &addresses, may_lack, shadow, &preset.fir_blocks);
        if let Some(issue) = issues.first() {
            let from_xml = SnapshotProvenance::TokenMatchedOfficialXml;
            let hint = if preset.provenance.contains(&from_xml) {
                ". Version 0.2 left out crossover filters it read from Device Console's files, so make a new backup"
            } else {
                ""
            };
            return Err(invalid(format!("preset {slot}: {issue}{hint}")));
        }
    }
    Ok(())
}

/// One persisted device write of a preset restore.
#[derive(Debug, Clone)]
pub enum RestoreOp<'a> {
    Gain {
        addr: u16,
        db: f32,
    },
    Delay {
        addr: u16,
        samples: u32,
    },
    Polarity {
        addr: u16,
        inverted: bool,
    },
    Biquad {
        addr: u16,
        coeffs: [f32; 5],
    },
    FilterBypass {
        addr: u16,
        bypass: bool,
    },
    FirLoad {
        fir: FirFilter,
        coeffs: &'a [f32],
    },
    /// FIR or compressor bypass.
    StatusBypass {
        addr: u16,
        bypass: bool,
    },
    /// A compressor parameter.
    Param {
        addr: u16,
        value: f32,
    },
    Route {
        addr: u16,
        enabled: bool,
    },
    Mute {
        addr: u16,
        muted: bool,
    },
}

impl RestoreOp<'_> {
    /// Whether `preset` already holds what this writes.
    fn is_done_in(&self, preset: &PresetShadowState) -> bool {
        let scalar = |addr: &u16| preset.scalar.get(addr).copied();
        let selector = |addr: &u16| preset.selector.get(addr).copied();
        let filter = |addr: &u16| preset.peq.get(addr);
        match self {
            Self::Gain { addr, db } => scalar(addr) == Some(db.to_bits()),
            Self::Param { addr, value } => scalar(addr) == Some(value.to_bits()),
            Self::Delay { addr, samples } => scalar(addr) == Some(*samples),
            Self::Biquad { addr, coeffs } => filter(addr).is_some_and(|is| is.coeffs == *coeffs),
            Self::FilterBypass { addr, bypass } => {
                filter(addr).is_some_and(|is| is.bypass == *bypass)
            }
            Self::FirLoad { fir, coeffs } => {
                let coeffs = loadable_fir(coeffs);
                let block = preset.fir_blocks.get(&fir.data_start);
                selector(&fir.taps_count) == Some(coeffs.len() as u16)
                    && block.is_some_and(|block| block[..] == coeffs[..])
            }
            Self::StatusBypass { addr, bypass } => {
                selector(addr).is_some_and(|word| (word != 2) == *bypass)
            }
            Self::Polarity { addr, inverted } => selector(addr) == Some(u16::from(*inverted)),
            Self::Route { addr, enabled } => selector(addr) == Some(1 + u16::from(*enabled)),
            Self::Mute { addr, muted } => selector(addr) == Some(2 - u16::from(*muted)),
        }
    }
}

/// The writes that make the active preset equal `preset`, in order. Levels,
/// delays, polarity and filters come first, then routes, and channel mutes
/// last. `preset` must have passed [`validate`]; values it lacks are skipped,
/// and so is what the device has already `stored`. The preset must be loaded
/// afterwards: what plays can differ from what is stored.
pub fn restore_plan<'a>(
    profile: &DeviceProfile,
    preset: &'a PresetSnapshot,
    stored: Option<&PresetShadowState>,
) -> Vec<RestoreOp<'a>> {
    let mut ops = Vec::new();
    let (Some(table), Some(shadow)) = (profile.dsp_table, preset.shadow.as_ref()) else {
        return ops;
    };
    let inputs = table.inputs;
    let outputs = table.outputs;
    let selector = |addr: u16| shadow.selector.get(&addr).copied();
    let scalar = |addr: u16| shadow.scalar.get(&addr).copied();
    let gain = |addr: u16| {
        scalar(addr).map(|raw| RestoreOp::Gain {
            addr,
            db: f32::from_bits(raw),
        })
    };
    let polarity = |addr: u16| {
        selector(addr).map(|value| RestoreOp::Polarity {
            addr,
            inverted: value != 0,
        })
    };
    let status_bypass = |addr: u16| {
        selector(addr).map(|value| RestoreOp::StatusBypass {
            addr,
            bypass: matches!(value, 1 | 3),
        })
    };
    let bypass = |addr: u16| {
        shadow.peq.get(&addr).map(|entry| RestoreOp::FilterBypass {
            addr,
            bypass: entry.bypass,
        })
    };
    let biquad = |addr: u16| {
        shadow.peq.get(&addr).map(|entry| RestoreOp::Biquad {
            addr,
            coeffs: entry.coeffs,
        })
    };

    ops.extend(
        inputs
            .iter()
            .filter_map(|input| input.gain)
            .chain(outputs.iter().map(|output| output.gain))
            .filter_map(gain),
    );
    for addr in outputs.iter().filter_map(|output| output.delay) {
        ops.extend(scalar(addr).map(|samples| RestoreOp::Delay { addr, samples }));
    }
    ops.extend(
        inputs
            .iter()
            .filter_map(|input| input.polarity)
            .chain(outputs.iter().filter_map(|output| output.polarity))
            .filter_map(polarity),
    );
    for band in inputs
        .iter()
        .flat_map(|input| input.peq)
        .chain(outputs.iter().flat_map(|output| output.peq))
    {
        ops.extend(biquad(band.addr));
        ops.extend(bypass(band.addr));
    }
    for group in outputs.iter().flat_map(|output| output.crossover) {
        ops.extend(group.biquads().filter_map(biquad));
        ops.extend(bypass(group.addr));
    }
    for fir in table.firs() {
        let block = preset
            .fir_blocks
            .iter()
            .find(|block| block.data_start == fir.data_start);
        let coeffs = match (selector(fir.taps_count), block) {
            (Some(0), _) => Some(&[][..]),
            (Some(_), Some(block)) => Some(&block.coefficients[..]),
            _ => None,
        };
        ops.extend(coeffs.map(|coeffs| RestoreOp::FirLoad { fir, coeffs }));
        ops.extend(status_bypass(fir.bypass));
    }
    for comp in outputs.iter().filter_map(|output| output.compressor) {
        for addr in comp.values() {
            ops.extend(scalar(addr).map(|raw| RestoreOp::Param {
                addr,
                value: f32::from_bits(raw),
            }));
        }
        ops.extend(status_bypass(comp.bypass));
    }
    for route in table.routes() {
        let addr = route.status;
        let switch = selector(addr).map(|value| RestoreOp::Route {
            addr,
            enabled: value == 2,
        });
        let off = matches!(switch, Some(RestoreOp::Route { enabled: false, .. }));
        if off {
            ops.extend(switch.clone());
        }
        ops.extend(route.gain.and_then(gain));
        ops.extend(route.polarity.and_then(polarity));
        if !off {
            ops.extend(switch);
        }
    }
    for addr in inputs
        .iter()
        .filter_map(|input| input.mute)
        .chain(outputs.iter().map(|output| output.mute))
    {
        ops.extend(selector(addr).map(|value| RestoreOp::Mute {
            addr,
            muted: value == 1,
        }));
    }
    if let Some(stored) = stored {
        ops.retain(|op| !op.is_done_in(stored));
    }
    ops
}

/// What the active preset holds once [`restore_plan`] has been carried out.
pub fn restored_shadow(
    profile: &DeviceProfile,
    preset: &PresetSnapshot,
) -> Option<PresetShadowState> {
    let mut shadow = preset.shadow.clone()?;
    shadow.fir_blocks = preset
        .fir_blocks
        .iter()
        .map(|block| (block.data_start, block.coefficients.clone()))
        .collect();
    for fir in profile.dsp_table.iter().flat_map(|table| table.firs()) {
        if let Some(taps) = shadow.selector.get_mut(&fir.taps_count)
            && usize::from(*taps) < MIN_FIR_TAPS
        {
            let block = shadow.fir_blocks.entry(fir.data_start).or_default();
            *block = loadable_fir(block).into_owned();
            *taps = block.len() as u16;
        }
    }
    Some(shadow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::probe::identify;
    use std::time::Duration;

    #[test]
    fn timestamps_are_rfc3339() {
        let at = |seconds, nanos| rfc3339(UNIX_EPOCH + Duration::new(seconds, nanos));
        assert_eq!(at(0, 0), "1970-01-01T00:00:00Z");
        assert_eq!(at(951_868_799, 0), "2000-02-29T23:59:59Z");
        assert_eq!(at(1_798_761_600, 500_000_000), "2027-01-01T00:00:00.5Z");
    }

    #[test]
    fn a_preset_reset_to_defaults_exports_completely() {
        for (hw_id, dsp_version) in [
            (10, 99),
            (10, 100),
            (10, 101),
            (14, 105),
            (30, 110),
            (30, 111),
            (31, 113),
            (32, 115),
        ] {
            let profile = identify(hw_id, dsp_version);
            let source = PresetSource::from_default_image(&profile);
            assert_eq!(
                source.issues,
                Vec::<String>::new(),
                "hw {hw_id} dsp {dsp_version}"
            );
        }
    }
}
