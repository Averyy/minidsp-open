//! Status types for JSON serialization — compatible with minidsp-rs StatusSummary.

#[cfg(feature = "std")]
extern crate alloc;

/// Biquad coefficients for a single PEQ band.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct BiquadCoeffs {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a1: f32,
    pub a2: f32,
}

impl BiquadCoeffs {
    pub fn from_array(c: &[f32; 5]) -> Self {
        Self {
            b0: c[0],
            b1: c[1],
            b2: c[2],
            a1: c[3],
            a2: c[4],
        }
    }
}

/// PEQ band state: coefficients + bypass flag.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct PeqBandConfig {
    pub index: u8,
    pub coeff: BiquadCoeffs,
    pub bypass: bool,
}

/// Indexed biquad coefficients used for grouped crossover readback.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct IndexedBiquadConfig {
    pub index: u8,
    pub coeff: BiquadCoeffs,
}

/// Crossover group state: 4 biquads plus one group-level bypass flag.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct CrossoverGroupConfig {
    pub index: u8,
    #[cfg_attr(feature = "std", serde(skip_serializing_if = "Vec::is_empty", default))]
    pub filters: Vec<IndexedBiquadConfig>,
    pub bypass: bool,
}

/// Compressor settings for an output channel.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct CompressorConfig {
    pub bypass: bool,
    pub threshold: f32,
    pub gain: f32,
    pub ratio: f32,
    pub knee: f32,
    pub attack: f32,
    pub release: f32,
}

/// FIR state for a channel.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct FirConfig {
    pub bypass: bool,
    pub active_taps: u16,
}

/// Input channel config.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct InputChannelConfig {
    pub index: u8,
    pub gain: Option<f32>,
    pub mute: Option<bool>,
    pub peq: Vec<PeqBandConfig>,
    #[cfg_attr(feature = "std", serde(skip_serializing_if = "Vec::is_empty", default))]
    pub routing: Vec<RoutingConfig>,
}

/// Output channel config.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct OutputChannelConfig {
    pub index: u8,
    pub gain: f32,
    pub mute: bool,
    pub delay: f32,
    /// `None` for outputs without a polarity switch.
    #[cfg_attr(
        feature = "std",
        serde(skip_serializing_if = "Option::is_none", default)
    )]
    pub invert: Option<bool>,
    pub peq: Vec<PeqBandConfig>,
    #[cfg_attr(feature = "std", serde(skip_serializing_if = "Vec::is_empty", default))]
    pub crossover: Vec<CrossoverGroupConfig>,
    #[cfg_attr(feature = "std", serde(skip_serializing_if = "Option::is_none"))]
    pub fir: Option<FirConfig>,
    #[cfg_attr(feature = "std", serde(skip_serializing_if = "Option::is_none"))]
    pub compressor: Option<CompressorConfig>,
}

/// Routing matrix entry for one input -> output path.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct RoutingConfig {
    pub output: u8,
    pub enabled: bool,
    /// `None` for families whose routes have only a switch.
    #[cfg_attr(
        feature = "std",
        serde(skip_serializing_if = "Option::is_none", default)
    )]
    pub gain_db: Option<f32>,
    /// Per-cell polarity inversion. `None` for families whose routes have no
    /// polarity. `Some(true)` = inverted, `Some(false)` = normal.
    #[cfg_attr(
        feature = "std",
        serde(skip_serializing_if = "Option::is_none", default)
    )]
    pub polarity_inverted: Option<bool>,
}

/// What one input adds to the bass sum of a model with bass management.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct BmChannelConfig {
    pub index: u8,
    pub muted: bool,
    pub gain_db: f32,
}

/// One cell of a matrix of a model with bass management.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct BmMixerCellConfig {
    /// 0-based row index.
    pub row: u8,
    /// 0-based column index.
    pub col: u8,
    pub enabled: bool,
    pub gain_db: f32,
    /// Always false on the DDRC-88BM, whose matrices have no polarity.
    pub polarity_inverted: bool,
}

/// A model's bass management: what the inputs add to the bass sum, the matrix
/// in front of Dirac Live and the one behind it.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct BmStateConfig {
    pub channels: Vec<BmChannelConfig>,
    /// Row by row; the last row is the bass sum with the LFE channel. `/config`
    /// has the other rows as the `routing` of the inputs.
    pub mixer: Vec<BmMixerCellConfig>,
    /// Number of rows in `mixer`.
    pub rows: u8,
    /// Number of columns in `mixer`.
    pub cols: u8,
    /// The matrix to the outputs, row by row, with `cols` columns too.
    #[cfg_attr(feature = "std", serde(default))]
    pub output_mixer: Vec<BmMixerCellConfig>,
    /// How each value is known, as in `/config`.
    #[cfg_attr(
        feature = "std",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub readback: Option<ConfigReadback>,
}

/// Patch payload for [`BmChannelConfig`] writes — only the populated fields
/// are applied.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct BmChannelPatch {
    #[cfg_attr(
        feature = "std",
        serde(skip_serializing_if = "Option::is_none", default)
    )]
    pub muted: Option<bool>,
    #[cfg_attr(
        feature = "std",
        serde(skip_serializing_if = "Option::is_none", default)
    )]
    pub gain_db: Option<f32>,
}

/// Patch payload for [`BmMixerCellConfig`] writes — only the populated fields
/// are applied.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct BmMixerCellPatch {
    #[cfg_attr(
        feature = "std",
        serde(skip_serializing_if = "Option::is_none", default)
    )]
    pub enabled: Option<bool>,
    #[cfg_attr(
        feature = "std",
        serde(skip_serializing_if = "Option::is_none", default)
    )]
    pub gain_db: Option<f32>,
    #[cfg_attr(
        feature = "std",
        serde(skip_serializing_if = "Option::is_none", default)
    )]
    pub polarity_inverted: Option<bool>,
}

/// Provenance of one semantic config field. Shadow is controller knowledge,
/// never an independent physical readback guarantee.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "std", serde(rename_all = "lowercase"))]
pub enum ConfigReadbackSource {
    Device,
    Shadow,
    Default,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct ConfigReadbackField {
    /// Dotted semantic path; numeric components identify physical channels/slots.
    pub path: String,
    pub source: ConfigReadbackSource,
    #[cfg_attr(
        feature = "std",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct ConfigReadback {
    pub version: u8,
    /// Opaque device/preset continuity token for conditional mute restoration.
    #[cfg_attr(
        feature = "std",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub snapshot_token: Option<String>,
    /// Every reported supported field is known (device/shadow) without errors.
    /// Does not mean atomic, independently read, or acoustically verified.
    pub complete: bool,
    pub fields: Vec<ConfigReadbackField>,
}

impl Default for ConfigReadback {
    fn default() -> Self {
        Self {
            version: 1,
            snapshot_token: None,
            complete: true,
            fields: Vec::new(),
        }
    }
}

impl ConfigReadback {
    /// A connection change invalidates each positive field assertion, not just
    /// the aggregate flag: consumers intentionally assess only fields they use.
    pub fn invalidate(&mut self, reason: &str) {
        self.snapshot_token = None;
        self.complete = false;
        for field in &mut self.fields {
            field.source = ConfigReadbackSource::Unavailable;
            field.error = Some(match field.error.take() {
                Some(previous) => format!("{previous}; {reason}"),
                None => reason.to_string(),
            });
        }
        if self.fields.is_empty() {
            self.record(
                "config",
                ConfigReadbackSource::Unavailable,
                Some(reason.to_string()),
            );
        }
    }

    pub fn record(
        &mut self,
        path: impl Into<String>,
        source: ConfigReadbackSource,
        error: Option<String>,
    ) {
        if error.is_some()
            || matches!(
                source,
                ConfigReadbackSource::Default | ConfigReadbackSource::Unavailable
            )
        {
            self.complete = false;
        }
        self.fields.push(ConfigReadbackField {
            path: path.into(),
            source,
            error,
        });
    }

    /// Issues that prevent promoting fallback-filled data to a complete snapshot.
    pub fn issues(&self) -> Vec<String> {
        self.fields
            .iter()
            .filter(|field| {
                field.error.is_some()
                    || matches!(
                        field.source,
                        ConfigReadbackSource::Default | ConfigReadbackSource::Unavailable
                    )
            })
            .map(|field| {
                format!(
                    "config {}: {}",
                    field.path,
                    field.error.as_deref().unwrap_or("value is not known")
                )
            })
            .collect()
    }
}

/// Full device config — JSON-serializable representation of all device state.
///
/// Used for config readback (GET /devices/{id}/config), measurement mode
/// save/restore, and config export/import.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct DeviceConfig {
    #[cfg_attr(
        feature = "std",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub readback: Option<ConfigReadback>,
    pub master_status: MasterStatusView,
    pub inputs: Vec<InputChannelConfig>,
    pub outputs: Vec<OutputChannelConfig>,
}

/// Master status — the main device state.
///
/// When serialized for GET responses, null fields are omitted (`skip_serializing_if`).
/// When serialized for POST responses, null fields are included.
#[derive(Debug, Clone, PartialEq)]
pub struct MasterStatus {
    pub preset: Option<u8>,
    pub source: Option<String>,
    pub volume: Option<f32>,
    pub mute: Option<bool>,
    pub dirac: Option<bool>,
}

impl MasterStatus {
    pub fn new() -> Self {
        Self {
            preset: None,
            source: None,
            volume: None,
            mute: None,
            dirac: None,
        }
    }
}

impl Default for MasterStatus {
    fn default() -> Self {
        Self::new()
    }
}

/// Status summary — compatible with minidsp-rs StatusSummary JSON format.
///
/// Used by ezBEQ, Home Assistant, and other consumers.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct StatusSummary {
    pub master: MasterStatusView,
    #[cfg_attr(feature = "std", serde(default, skip_serializing_if = "Vec::is_empty"))]
    pub input_levels: Vec<f32>,
    #[cfg_attr(feature = "std", serde(default, skip_serializing_if = "Vec::is_empty"))]
    pub output_levels: Vec<f32>,
}

/// `GET /devices/{id}`: the minidsp-rs status plus facts about the DSP.
#[cfg(feature = "std")]
#[derive(Debug, serde::Serialize)]
pub struct DeviceStatus<'a> {
    #[serde(flatten)]
    pub status: &'a StatusSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dsp: Option<DspInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct DspInfo {
    /// Rate the filters run at, not the rate of the current source.
    pub sample_rate: u32,
    /// `None` when no output has a delay.
    pub max_output_delay_ms: Option<f32>,
}

/// View of master status for GET responses — omits null fields.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct MasterStatusView {
    pub preset: u8,
    pub source: String,
    pub volume: f32,
    pub mute: bool,
    #[cfg_attr(feature = "std", serde(skip_serializing_if = "Option::is_none"))]
    pub dirac: Option<bool>,
}

#[cfg(feature = "std")]
#[derive(Debug, Clone, Default)]
pub struct StatusUpdates {
    sent: Option<MasterStatusView>,
}

#[cfg(feature = "std")]
#[derive(Debug, serde::Serialize)]
pub struct StatusUpdate<'a> {
    master: MasterUpdate<'a>,
    #[serde(skip_serializing_if = "<[f32]>::is_empty")]
    input_levels: &'a [f32],
    #[serde(skip_serializing_if = "<[f32]>::is_empty")]
    output_levels: &'a [f32],
}

#[cfg(feature = "std")]
#[derive(Debug, serde::Serialize)]
struct MasterUpdate<'a> {
    #[serde(flatten)]
    changed: Option<&'a MasterStatusView>,
}

#[cfg(feature = "std")]
impl StatusUpdates {
    pub fn next<'a>(&mut self, status: &'a StatusSummary) -> StatusUpdate<'a> {
        let changed = (self.sent.as_ref() != Some(&status.master)).then_some(&status.master);
        if let Some(master) = changed {
            self.sent = Some(master.clone());
        }
        StatusUpdate {
            master: MasterUpdate { changed },
            input_levels: &status.input_levels,
            output_levels: &status.output_levels,
        }
    }
}

/// Device info for the /devices list endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    pub url: String,
    pub version: DeviceVersion,
    pub product_name: String,
}

/// Device version information.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceVersion {
    pub hw_id: u8,
    pub fw_major: u8,
    pub fw_minor: u8,
    pub dsp_version: u8,
    pub serial: u32,
}

/// Assemble device identity while leaving transport URL selection to the caller.
pub fn device_info(
    url: String,
    hw_id: &crate::commands::HardwareId,
    dsp_version: u8,
    serial: u32,
) -> DeviceInfo {
    DeviceInfo {
        url,
        version: DeviceVersion {
            hw_id: hw_id.hw_id,
            fw_major: hw_id.fw_major,
            fw_minor: hw_id.fw_minor,
            dsp_version,
            serial,
        },
        product_name: crate::device::probe::product_name(hw_id.hw_id, dsp_version).to_string(),
    }
}
