//! Device snapshots (backup and restore): the JSON both builds read and write,
//! its validation, and the ordered writes a restore makes.

use crate::default_preset::{DefaultPresetImage, default_preset_image_for_dsp};
use crate::device::DeviceProfile;
use crate::device::dsp::{FirFilter, InputChannel, OutputChannel};
use crate::dialect::ValueFormat;
use crate::source::Source;
use crate::status::DeviceConfig;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FORMAT_VERSION: u32 = 1;
/// The token a preset carries after a reset to the default image.
pub const RECOVERY_MODIFICATION_TOKEN: [u8; 4] = [0xFE, 0xEF, 0x8F, 0xCF];

const CROSSOVER_FILTERS: u16 = 4;
const BIQUAD_WORDS: u16 = 5;
const BASS_MANAGEMENT_NOTE: &str = "Bass management settings are not part of snapshots.";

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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFirBlock {
    pub data_start: u16,
    pub coefficients: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// Why a snapshot is refused. Both are the client's error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    Incomplete,
    Invalid(String),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => f.write_str("refusing to import an incomplete snapshot"),
            Self::Invalid(message) => f.write_str(message),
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
        profile: &DeviceProfile,
        tool: SnapshotTool,
        device: SnapshotDevice,
        transport: SnapshotTransport,
        master: SnapshotMasterState,
        presets: Vec<PresetSnapshot>,
        master_issues: Vec<String>,
        mut notes: Vec<String>,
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
        if profile
            .dsp_table
            .is_some_and(|table| table.bass_management.is_some())
        {
            notes.push(BASS_MANAGEMENT_NOTE.into());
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
    /// The members of `scalar` that hold a sample count, not a float.
    pub delays: BTreeSet<u16>,
    pub fir: Vec<FirFilter>,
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

fn crossover_bases(output: &OutputChannel) -> impl Iterator<Item = u16> {
    output
        .crossover
        .into_iter()
        .flat_map(|crossover| [crossover.lpf_addr, crossover.hpf_addr])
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
        addresses.peq.extend(input.peq.iter().map(|band| band.addr));
        addresses.fir.extend(input.fir);
    }
    for output in table.outputs {
        addresses.selector.insert(output.mute);
        addresses.scalar.insert(output.gain);
        addresses.delays.extend(output.delay);
        addresses.polarity.extend(output.polarity);
        addresses
            .peq
            .extend(output.peq.iter().map(|band| band.addr));
        addresses.fir.extend(output.fir);
        for base in crossover_bases(output) {
            addresses
                .peq
                .extend((0..CROSSOVER_FILTERS).map(|index| base + index * BIQUAD_WORDS));
        }
        if let Some(comp) = output.compressor {
            addresses.selector.insert(comp.bypass);
            addresses.scalar.extend([
                comp.threshold,
                comp.gain,
                comp.ratio,
                comp.knee,
                comp.attack,
                comp.release,
            ]);
        }
    }
    let routing = table.routing;
    for offset in 0..u16::from(routing.rows) * u16::from(routing.cols) {
        addresses.selector.insert(routing.status_base + offset);
        addresses.scalar.insert(routing.gain_base + offset);
        if let Some(base) = routing.polarity_base {
            addresses.polarity.insert(base + offset);
        }
    }
    addresses.selector.extend(&addresses.polarity);
    addresses.scalar.extend(&addresses.delays);
    for fir in &addresses.fir {
        addresses.selector.extend([fir.bypass, fir.taps_count]);
    }
    addresses
}

/// Selector words a `/config` read doesn't report, so a capture has to read
/// them itself: channel polarity and input FIR state.
pub fn selectors_missing_from_config(profile: &DeviceProfile) -> Vec<(String, u16)> {
    let mut words = Vec::new();
    let Some(table) = profile.dsp_table else {
        return words;
    };
    for (index, input) in table.inputs.iter().enumerate() {
        if let Some(addr) = input.polarity {
            words.push((format!("inputs.{index}.invert"), addr));
        }
        if let Some(fir) = input.fir {
            words.push((format!("inputs.{index}.fir.bypass"), fir.bypass));
            words.push((format!("inputs.{index}.fir.active_taps"), fir.taps_count));
        }
    }
    for (index, output) in table.outputs.iter().enumerate() {
        if let Some(addr) = output.polarity {
            words.push((format!("outputs.{index}.invert"), addr));
        }
    }
    words
}

/// What is wrong with a preset's values; empty means a restore accepts them.
fn payload_issues(
    addresses: &SnapshotAddresses,
    shadow: &PresetShadowState,
    fir_blocks: &[SnapshotFirBlock],
) -> Vec<String> {
    let mut issues = Vec::new();
    let mut coverage = |kind: &str, wanted: &BTreeSet<u16>, held: Vec<u16>| {
        let held: BTreeSet<u16> = held.into_iter().collect();
        let missing: Vec<u16> = wanted.difference(&held).copied().collect();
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

    if shadow
        .peq
        .values()
        .any(|entry| entry.coeffs.iter().any(|value| !value.is_finite()))
        || shadow.scalar.iter().any(|(addr, raw)| {
            !addresses.delays.contains(addr) && !f32::from_bits(*raw).is_finite()
        })
    {
        issues.push("non-finite DSP value".into());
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
        mut readback_issues: Vec<String>,
    ) -> Self {
        if profile.has_unreliable_selector_readback {
            readback_issues.push(
                "live readback is not authoritative on this device family without prior shadow truth"
                    .into(),
            );
        }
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
        issues.extend(payload_issues(&addresses, &shadow, &fir_blocks));
        Self {
            shadow: Some(shadow),
            fir_blocks,
            provenance: vec![provenance],
            issues,
        }
    }

    pub fn into_preset(self, slot: u8, token: Option<[u8; 4]>) -> PresetSnapshot {
        let mut issues = Vec::new();
        if token.is_none() {
            issues.push("missing modification token".to_string());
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

/// The values of a `/config` read as shadow state. Channel polarity and input
/// FIR state aren't in it: see [`selectors_missing_from_config`].
pub fn shadow_from_device_config(
    profile: &DeviceProfile,
    config: &DeviceConfig,
) -> PresetShadowState {
    let mut shadow = PresetShadowState::default();
    let Some(table) = profile.dsp_table else {
        return shadow;
    };
    let routing = table.routing;
    let float = profile.dialect.value_format == ValueFormat::Float32;

    for input_cfg in &config.inputs {
        let Some(input): Option<&InputChannel> = table.inputs.get(usize::from(input_cfg.index))
        else {
            continue;
        };
        if let (Some(addr), Some(gain)) = (input.gain, input_cfg.gain) {
            shadow.scalar.insert(addr, gain.to_bits());
        }
        if let (Some(addr), Some(mute)) = (input.mute, input_cfg.mute) {
            shadow.selector.insert(addr, if mute { 1 } else { 2 });
        }
        for band in &input_cfg.peq {
            if let Some(def) = input.peq.get(usize::from(band.index)) {
                shadow.peq.insert(
                    def.addr,
                    CachedPeqShadow {
                        coeffs: band.coeff.to_array(),
                        bypass: band.bypass,
                    },
                );
            }
        }
        for route in &input_cfg.routing {
            let cell =
                u16::from(input_cfg.index) * u16::from(routing.cols) + u16::from(route.output);
            let status = match (route.enabled, float) {
                (true, true) => 2,
                (true, false) | (false, true) => 1,
                (false, false) => 0,
            };
            shadow.selector.insert(routing.status_base + cell, status);
            shadow
                .scalar
                .insert(routing.gain_base + cell, route.gain_db.to_bits());
            if let (Some(base), Some(inverted)) = (routing.polarity_base, route.polarity_inverted) {
                shadow.selector.insert(base + cell, u16::from(inverted));
            }
        }
    }

    for output_cfg in &config.outputs {
        let Some(output) = table.outputs.get(usize::from(output_cfg.index)) else {
            continue;
        };
        shadow
            .selector
            .insert(output.mute, if output_cfg.mute { 1 } else { 2 });
        shadow.scalar.insert(output.gain, output_cfg.gain.to_bits());
        if let Some(addr) = output.delay {
            shadow
                .scalar
                .insert(addr, profile.delay_ms_to_samples(output_cfg.delay));
        }
        for band in &output_cfg.peq {
            if let Some(def) = output.peq.get(usize::from(band.index)) {
                shadow.peq.insert(
                    def.addr,
                    CachedPeqShadow {
                        coeffs: band.coeff.to_array(),
                        bypass: band.bypass,
                    },
                );
            }
        }
        for group in &output_cfg.crossover {
            let Some(crossover) = output.crossover else {
                continue;
            };
            let base = match group.index {
                0 => crossover.lpf_addr,
                1 => crossover.hpf_addr,
                _ => continue,
            };
            for filter in &group.filters {
                shadow.peq.insert(
                    base + u16::from(filter.index) * BIQUAD_WORDS,
                    CachedPeqShadow {
                        coeffs: filter.coeff.to_array(),
                        bypass: group.bypass,
                    },
                );
            }
        }
        if let (Some(fir), Some(state)) = (output.fir, &output_cfg.fir) {
            shadow
                .selector
                .insert(fir.bypass, if state.bypass { 3 } else { 2 });
            shadow.selector.insert(fir.taps_count, state.active_taps);
        }
        if let (Some(comp), Some(state)) = (output.compressor, &output_cfg.compressor) {
            shadow
                .selector
                .insert(comp.bypass, if state.bypass { 3 } else { 2 });
            for (addr, value) in [
                (comp.threshold, state.threshold),
                (comp.gain, state.gain),
                (comp.ratio, state.ratio),
                (comp.knee, state.knee),
                (comp.attack, state.attack),
                (comp.release, state.release),
            ] {
                shadow.scalar.insert(addr, value.to_bits());
            }
        }
    }
    shadow
}

fn default_param_word(image: &DefaultPresetImage, addr: u16) -> Option<u32> {
    let offset = usize::from(addr) * 4;
    let bytes: [u8; 4] = image.params.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// What the bundled default preset image holds, FIR blocks included.
pub fn default_preset_shadow(
    profile: &DeviceProfile,
    image: &DefaultPresetImage,
) -> PresetShadowState {
    let mut shadow = PresetShadowState::default();
    let addresses = snapshot_addresses(profile);
    let bypassed: HashMap<u16, bool> = image
        .bypass
        .as_chunks::<3>()
        .0
        .iter()
        .map(|chunk| {
            (
                u16::from_be_bytes([chunk[1], chunk[2]]),
                chunk[0] & 0x80 != 0,
            )
        })
        .collect();

    for &addr in &addresses.peq {
        let words: Option<Vec<u32>> = (0..BIQUAD_WORDS)
            .map(|index| default_param_word(image, addr + index))
            .collect();
        if let Some(words) = words {
            shadow.peq.insert(
                addr,
                CachedPeqShadow {
                    coeffs: core::array::from_fn(|index| f32::from_bits(words[index])),
                    bypass: bypassed.get(&addr).copied().unwrap_or(false),
                },
            );
        }
    }
    for &addr in &addresses.selector {
        if let Some(value) = default_param_word(image, addr) {
            shadow.selector.insert(addr, value as u16);
        }
    }
    for &addr in &addresses.scalar {
        if let Some(value) = default_param_word(image, addr) {
            shadow.scalar.insert(addr, value);
        }
    }
    for fir in &addresses.fir {
        let taps = shadow.selector.get(&fir.taps_count).copied().unwrap_or(0);
        let coefficients: Option<Vec<f32>> = (0..taps)
            .map(|offset| default_param_word(image, fir.data_start + offset).map(f32::from_bits))
            .collect();
        if let Some(coefficients) = coefficients.filter(|list| !list.is_empty()) {
            shadow.fir_blocks.insert(fir.data_start, coefficients);
        }
    }
    shadow
}

/// The unit a restore is about to write to.
#[derive(Debug, Clone, Copy)]
pub struct TargetDevice {
    pub serial: u32,
    pub hw_id: u8,
    pub dsp_version: u8,
}

/// The device's index for a snapshot's source name.
pub fn source_index(profile: &DeviceProfile, name: &str) -> Result<u8, SnapshotError> {
    let source = Source::from_str_pascal(name)
        .or_else(|| Source::from_str_lowercase(name))
        .ok_or_else(|| invalid(format!("unknown snapshot source '{name}'")))?;
    profile.sources.index_for_source(source).ok_or_else(|| {
        invalid(format!(
            "snapshot source '{name}' is not available on this device"
        ))
    })
}

/// Everything that must hold before a restore writes anything.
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
        if let Some(issue) = payload_issues(&addresses, shadow, &preset.fir_blocks).first() {
            return Err(invalid(format!("preset {slot}: {issue}")));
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
    /// Set a FIR's tap count to zero.
    FirClear {
        addr: u16,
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
        input: u8,
        output: u8,
        addr: u16,
        enabled: bool,
    },
    Mute {
        addr: u16,
        muted: bool,
    },
}

impl RestoreOp<'_> {
    /// The words a float32 device can be asked for to check this write, as
    /// (address, count). Filter bypass can't be read, and FIR coefficients are
    /// not compared, only the tap count.
    pub fn readback(&self) -> Option<(u16, u8)> {
        match *self {
            Self::Gain { addr, .. }
            | Self::Delay { addr, .. }
            | Self::Polarity { addr, .. }
            | Self::FirClear { addr }
            | Self::StatusBypass { addr, .. }
            | Self::Param { addr, .. }
            | Self::Route { addr, .. }
            | Self::Mute { addr, .. } => Some((addr, 1)),
            Self::Biquad { addr, .. } => Some((addr, BIQUAD_WORDS as u8)),
            Self::FirLoad { fir, .. } => Some((fir.taps_count, 1)),
            Self::FilterBypass { .. } => None,
        }
    }

    /// Whether the words named by [`Self::readback`] show this write.
    pub fn matches(&self, words: &[u32]) -> bool {
        let Some(&word) = words.first() else {
            return false;
        };
        match *self {
            Self::Gain { db, .. } => word == db.to_bits(),
            Self::Param { value, .. } => word == value.to_bits(),
            Self::Delay { samples, .. } => word == samples,
            Self::Polarity { inverted, .. } => word == u32::from(inverted),
            Self::Biquad { coeffs, .. } => {
                words.len() >= coeffs.len()
                    && coeffs
                        .iter()
                        .zip(words)
                        .all(|(value, &raw)| approx_equal(*value, f32::from_bits(raw), 1e-6))
            }
            Self::FirLoad { coeffs, .. } => word as usize == coeffs.len(),
            Self::FirClear { .. } => word == 0,
            Self::StatusBypass { bypass, .. } => {
                if bypass {
                    matches!(word, 1 | 3)
                } else {
                    word == 2
                }
            }
            // A route that is off can read 1 like one that is on.
            Self::Route { enabled, .. } => {
                if enabled {
                    word != 0
                } else {
                    word != 2
                }
            }
            Self::Mute { muted, .. } => word == if muted { 1 } else { 2 },
            Self::FilterBypass { .. } => true,
        }
    }
}

/// The writes that make the active preset equal `preset`, in order. Levels,
/// delays, polarity and filters come first, then routes, and channel mutes
/// last. `preset` must have passed [`validate`]; values it lacks are skipped.
pub fn restore_plan<'a>(profile: &DeviceProfile, preset: &'a PresetSnapshot) -> Vec<RestoreOp<'a>> {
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
    for base in outputs.iter().flat_map(crossover_bases) {
        ops.extend((0..CROSSOVER_FILTERS).filter_map(|index| biquad(base + index * BIQUAD_WORDS)));
        ops.extend(bypass(base));
    }
    for fir in inputs
        .iter()
        .filter_map(|input| input.fir)
        .chain(outputs.iter().filter_map(|output| output.fir))
    {
        match selector(fir.taps_count) {
            Some(0) => ops.push(RestoreOp::FirClear {
                addr: fir.taps_count,
            }),
            Some(_) => ops.extend(
                preset
                    .fir_blocks
                    .iter()
                    .find(|block| block.data_start == fir.data_start)
                    .map(|block| RestoreOp::FirLoad {
                        fir,
                        coeffs: &block.coefficients,
                    }),
            ),
            None => {}
        }
        ops.extend(status_bypass(fir.bypass));
    }
    for comp in outputs.iter().filter_map(|output| output.compressor) {
        for addr in [
            comp.threshold,
            comp.gain,
            comp.ratio,
            comp.knee,
            comp.attack,
            comp.release,
        ] {
            ops.extend(scalar(addr).map(|raw| RestoreOp::Param {
                addr,
                value: f32::from_bits(raw),
            }));
        }
        ops.extend(status_bypass(comp.bypass));
    }
    let routing = table.routing;
    for input in 0..routing.rows {
        for output in 0..routing.cols {
            let cell = u16::from(input) * u16::from(routing.cols) + u16::from(output);
            let addr = routing.status_base + cell;
            let route = selector(addr).map(|value| RestoreOp::Route {
                input,
                output,
                addr,
                enabled: value == 2,
            });
            let off = matches!(route, Some(RestoreOp::Route { enabled: false, .. }));
            if off {
                ops.extend(route.clone());
            }
            ops.extend(gain(routing.gain_base + cell));
            ops.extend(routing.polarity_base.and_then(|base| polarity(base + cell)));
            if !off {
                ops.extend(route);
            }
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
    ops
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
