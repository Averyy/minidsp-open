//! `/devices/{id}/config` JSON and the write plan both builds execute.
//!
//! [`plan`] checks a whole request against the device and resolves it to
//! ordered steps, so nothing is written when any part of it can't be. Field
//! paths match the `readback` paths of `GET /config`.

use crate::device::DeviceProfile;
use crate::device::dsp::{FirFilter, InputChannel, OutputChannel, PeqBand};
use crate::source::Source;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;
use serde::{Deserialize, Deserializer, Serialize};
use std::time::Duration;

/// Request options, advertised by `GET /config`: older versions ignore
/// unknown request keys, so a client can't detect one by sending it.
pub const WRITE_OPTIONS: &[&str] = &["persist"];

/// Channel, route and compressor gains beyond this are refused as typos.
pub const MAX_ABS_GAIN_DB: f32 = 120.0;

const CROSSOVER_FILTERS: u8 = 4;
const BIQUAD_WORDS: u16 = 5;

/// Master status for POST request body.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct MasterStatusPostJson {
    pub preset: Option<u8>,
    pub source: Option<String>,
    pub volume: Option<f32>,
    pub mute: Option<bool>,
    pub dirac: Option<bool>,
}

/// Config write request body for POST /devices/{id}/config.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ConfigWriteJson {
    /// Only valid on `/config/restore-mutes`; refused here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_snapshot_token: Option<String>,
    /// Save gains and delays with the preset. Everything else always is.
    #[serde(default)]
    pub persist: bool,
    pub master_status: Option<MasterStatusPostJson>,
    pub inputs: Option<Vec<InputConfigJson>>,
    pub outputs: Option<Vec<OutputConfigJson>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InputConfigJson {
    pub index: u8,
    pub peq: Option<Vec<PeqConfigJson>>,
    pub gain: Option<f32>,
    pub mute: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing: Option<Vec<RoutingConfigJson>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OutputConfigJson {
    pub index: u8,
    pub peq: Option<Vec<PeqConfigJson>>,
    pub gain: Option<f32>,
    pub mute: Option<bool>,
    /// `{"secs": N, "nanos": N}` as in minidsp-rs, or a number of seconds.
    #[serde(default, deserialize_with = "deserialize_delay")]
    pub delay: Option<Duration>,
    /// Polarity inversion: true = inverted, false = normal.
    pub invert: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crossover: Option<Vec<CrossoverConfigJson>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fir: Option<FirConfigJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compressor: Option<CompressorConfigJson>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PeqConfigJson {
    pub index: u8,
    pub coeff: Option<BiquadCoeffJson>,
    pub bypass: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BiquadCoeffJson {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a1: f32,
    pub a2: f32,
}

impl Default for BiquadCoeffJson {
    fn default() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }
}

impl BiquadCoeffJson {
    fn words(&self) -> [f32; 5] {
        [self.b0, self.b1, self.b2, self.a1, self.a2]
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RoutingConfigJson {
    #[serde(alias = "index")]
    pub output: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    #[serde(alias = "gain", skip_serializing_if = "Option::is_none")]
    pub gain_db: Option<f32>,
    /// Only families whose `RoutingMatrix.polarity_base` is populated.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub polarity_inverted: Option<bool>,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompressorConfigJson {
    pub bypass: Option<bool>,
    pub threshold: Option<f32>,
    pub gain: Option<f32>,
    pub ratio: Option<f32>,
    pub knee: Option<f32>,
    pub attack: Option<f32>,
    pub release: Option<f32>,
}

#[derive(Debug, Serialize)]
pub struct IndexedBiquadJson {
    pub index: u8,
    pub coeff: Option<BiquadCoeffJson>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CrossoverConfigJson {
    pub index: u8,
    #[serde(alias = "coeff", skip_serializing_if = "Option::is_none")]
    pub filters: Option<Vec<IndexedBiquadJson>>,
    pub bypass: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FirConfigJson {
    pub bypass: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coefficients: Option<Vec<f32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_taps: Option<u16>,
}

/// Accepts `{"index", "coeff": {..}}` and minidsp-rs's flat
/// `{"index", "b0", ..}`, whose omitted numbers mean an identity filter.
impl<'de> Deserialize<'de> for IndexedBiquadJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        fn present<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<Option<BiquadCoeffJson>>, D::Error> {
            Option::deserialize(deserializer).map(Some)
        }

        #[derive(Deserialize)]
        struct Raw {
            index: u8,
            #[serde(default, deserialize_with = "present")]
            coeff: Option<Option<BiquadCoeffJson>>,
            b0: Option<f32>,
            b1: Option<f32>,
            b2: Option<f32>,
            a1: Option<f32>,
            a2: Option<f32>,
        }

        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            index: raw.index,
            coeff: raw.coeff.unwrap_or(Some(BiquadCoeffJson {
                b0: raw.b0.unwrap_or(1.0),
                b1: raw.b1.unwrap_or(0.0),
                b2: raw.b2.unwrap_or(0.0),
                a1: raw.a1.unwrap_or(0.0),
                a2: raw.a2.unwrap_or(0.0),
            })),
        })
    }
}

fn deserialize_delay<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Duration>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Delay {
        Parts {
            secs: f64,
            #[serde(default)]
            nanos: f64,
        },
        Seconds(f64),
    }

    let seconds = match Option::<Delay>::deserialize(deserializer)? {
        None => return Ok(None),
        Some(Delay::Parts { secs, nanos }) => secs + nanos / 1e9,
        Some(Delay::Seconds(seconds)) => seconds,
    };
    Duration::try_from_secs_f64(seconds)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Master,
    Input(u8),
    Output(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Channel,
    Field(&'static str),
    Peq(u8, &'static str),
    Route(u8, &'static str),
    CrossoverFilter(u8, u8),
    Crossover(u8, &'static str),
    Fir(&'static str),
    Compressor(&'static str),
}

/// Names one request field; displays as its dotted path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldPath {
    scope: Scope,
    item: Item,
}

impl fmt::Display for FieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.scope {
            Scope::Master => f.write_str("master_status")?,
            Scope::Input(index) => write!(f, "inputs.{index}")?,
            Scope::Output(index) => write!(f, "outputs.{index}")?,
        }
        match self.item {
            Item::Channel => Ok(()),
            Item::Field(name) => write!(f, ".{name}"),
            Item::Peq(band, name) => write!(f, ".peq.{band}.{name}"),
            Item::Route(output, name) => write!(f, ".routing.{output}.{name}"),
            Item::CrossoverFilter(group, filter) => {
                write!(f, ".crossover.{group}.filters.{filter}.coeff")
            }
            Item::Crossover(group, name) => write!(f, ".crossover.{group}.{name}"),
            Item::Fir(name) => write!(f, ".fir.{name}"),
            Item::Compressor(name) => write!(f, ".compressor.{name}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanErrorKind {
    /// The value is wrong, or the channel, band or preset doesn't exist.
    Invalid,
    /// The device has no such control.
    Unsupported,
}

/// Why a request was refused. Nothing has been written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanError {
    pub kind: PlanErrorKind,
    pub path: String,
    pub reason: String,
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.reason)
    }
}

impl PlanError {
    fn new(kind: PlanErrorKind, path: impl fmt::Display, reason: impl fmt::Display) -> Self {
        Self {
            kind,
            path: path.to_string(),
            reason: reason.to_string(),
        }
    }

    fn missing(path: FieldPath) -> Self {
        Self::new(PlanErrorKind::Invalid, path, "not available on this device")
    }

    fn invalid(path: FieldPath, reason: impl fmt::Display) -> Self {
        Self::new(PlanErrorKind::Invalid, path, reason)
    }
}

/// One device write. `persist` false means RAM only on float32 families.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConfigOp<'a> {
    Preset(u8),
    Volume(f32),
    /// Set the volume only if that makes it quieter.
    LowerVolume(f32),
    Mute(bool),
    Source(Source),
    Dirac(bool),
    Biquad {
        addr: u16,
        coeffs: [f32; 5],
    },
    FilterBypass {
        addr: u16,
        bypass: bool,
    },
    Gain {
        addr: u16,
        db: f32,
        persist: bool,
    },
    ChannelMute {
        addr: u16,
        muted: bool,
    },
    RouteGain {
        input: u8,
        output: u8,
        db: f32,
        persist: bool,
    },
    RouteEnabled {
        input: u8,
        output: u8,
        enabled: bool,
    },
    Delay {
        addr: u16,
        samples: u32,
        persist: bool,
    },
    Invert {
        addr: u16,
        inverted: bool,
    },
    StatusBypass {
        addr: u16,
        bypass: bool,
    },
    Parameter {
        addr: u16,
        value: f32,
    },
    Fir {
        filter: FirTarget,
        coefficients: &'a [f32],
    },
}

/// [`FirFilter`] with equality, so a step can be compared.
#[derive(Debug, Clone, Copy)]
pub struct FirTarget(pub FirFilter);

impl PartialEq for FirTarget {
    fn eq(&self, other: &Self) -> bool {
        self.0.index == other.0.index && self.0.data_start == other.0.data_start
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConfigStep<'a> {
    pub path: FieldPath,
    pub op: ConfigOp<'a>,
}

struct Planner<'a> {
    profile: &'a DeviceProfile,
    persist: bool,
    steps: Vec<ConfigStep<'a>>,
}

/// Check `body` against `profile` and return its writes in order.
pub fn plan<'a>(
    body: &'a ConfigWriteJson,
    profile: &'a DeviceProfile,
) -> Result<Vec<ConfigStep<'a>>, PlanError> {
    if body.if_snapshot_token.is_some() {
        return Err(PlanError::new(
            PlanErrorKind::Invalid,
            "if_snapshot_token",
            "only accepted by /config/restore-mutes",
        ));
    }
    let mut planner = Planner {
        profile,
        persist: body.persist,
        steps: Vec::new(),
    };
    if let Some(master) = &body.master_status {
        planner.master(master)?;
    }
    if body.inputs.is_none() && body.outputs.is_none() {
        return Ok(planner.steps);
    }
    let table = profile.dsp_table.ok_or_else(|| {
        PlanError::new(
            PlanErrorKind::Unsupported,
            "config",
            "this device has no known channel layout",
        )
    })?;
    for input in body.inputs.iter().flatten() {
        let channel = table.inputs.get(input.index as usize).ok_or_else(|| {
            PlanError::missing(FieldPath {
                scope: Scope::Input(input.index),
                item: Item::Channel,
            })
        })?;
        planner.input(input, channel)?;
    }
    for output in body.outputs.iter().flatten() {
        let channel = table.outputs.get(output.index as usize).ok_or_else(|| {
            PlanError::missing(FieldPath {
                scope: Scope::Output(output.index),
                item: Item::Channel,
            })
        })?;
        planner.output(output, channel)?;
    }
    Ok(planner.steps)
}

impl<'a> Planner<'a> {
    fn push(&mut self, scope: Scope, item: Item, op: ConfigOp<'a>) {
        self.steps.push(ConfigStep {
            path: FieldPath { scope, item },
            op,
        });
    }

    /// Ordered so that the device never plays louder than before or after:
    /// a preset or source switch must not happen at the old, louder volume.
    fn master(&mut self, master: &'a MasterStatusPostJson) -> Result<(), PlanError> {
        let scope = Scope::Master;
        let path = |field| FieldPath {
            scope,
            item: Item::Field(field),
        };
        if let Some(preset) = master.preset
            && preset >= self.profile.presets
        {
            return Err(PlanError::invalid(
                path("preset"),
                format!("{preset} is not below {}", self.profile.presets),
            ));
        }
        let source = match &master.source {
            None => None,
            Some(name) => Some(
                Source::from_str_pascal(name)
                    .or_else(|| Source::from_str_lowercase(name))
                    .filter(|source| self.profile.sources.index_for_source(*source).is_some())
                    .ok_or_else(|| {
                        PlanError::invalid(
                            path("source"),
                            format!("{name:?} is not a source of this device"),
                        )
                    })?,
            ),
        };
        if let Some(volume) = master.volume {
            finite(volume, path("volume"))?;
        }

        if master.mute == Some(true) {
            self.push(scope, Item::Field("mute"), ConfigOp::Mute(true));
        } else if let Some(volume) = master.volume
            && (master.preset.is_some() || source.is_some())
        {
            self.push(scope, Item::Field("volume"), ConfigOp::LowerVolume(volume));
        }
        if let Some(preset) = master.preset {
            self.push(scope, Item::Field("preset"), ConfigOp::Preset(preset));
        }
        if let Some(source) = source {
            self.push(scope, Item::Field("source"), ConfigOp::Source(source));
        }
        if let Some(dirac) = master.dirac
            && self.profile.has_dirac
        {
            self.push(scope, Item::Field("dirac"), ConfigOp::Dirac(dirac));
        }
        if let Some(volume) = master.volume {
            self.push(scope, Item::Field("volume"), ConfigOp::Volume(volume));
        }
        if master.mute == Some(false) {
            self.push(scope, Item::Field("mute"), ConfigOp::Mute(false));
        }
        Ok(())
    }

    fn peqs(
        &mut self,
        scope: Scope,
        peqs: &'a Option<Vec<PeqConfigJson>>,
        bands: &[PeqBand],
    ) -> Result<(), PlanError> {
        for peq in peqs.iter().flatten() {
            let item = Item::Peq(peq.index, "coeff");
            let band = bands
                .get(peq.index as usize)
                .ok_or_else(|| PlanError::missing(FieldPath { scope, item }))?;
            if let Some(coeff) = &peq.coeff {
                self.biquad(scope, item, band.addr, coeff)?;
            }
            if let Some(bypass) = peq.bypass {
                self.push(
                    scope,
                    Item::Peq(peq.index, "bypass"),
                    ConfigOp::FilterBypass {
                        addr: band.addr,
                        bypass,
                    },
                );
            }
        }
        Ok(())
    }

    fn biquad(
        &mut self,
        scope: Scope,
        item: Item,
        addr: u16,
        coeff: &BiquadCoeffJson,
    ) -> Result<(), PlanError> {
        let coeffs = coeff.words();
        for value in coeffs {
            finite(value, FieldPath { scope, item })?;
        }
        self.push(scope, item, ConfigOp::Biquad { addr, coeffs });
        Ok(())
    }

    fn input(
        &mut self,
        input: &'a InputConfigJson,
        channel: &InputChannel,
    ) -> Result<(), PlanError> {
        let scope = Scope::Input(input.index);
        let persist = self.persist;
        self.peqs(scope, &input.peq, channel.peq)?;
        if let Some(db) = input.gain {
            let item = Item::Field("gain");
            gain_in_range(db, FieldPath { scope, item })?;
            let addr = supported(channel.gain, FieldPath { scope, item })?;
            self.push(scope, item, ConfigOp::Gain { addr, db, persist });
        }
        if let Some(muted) = input.mute {
            let item = Item::Field("mute");
            let addr = supported(channel.mute, FieldPath { scope, item })?;
            self.push(scope, item, ConfigOp::ChannelMute { addr, muted });
        }
        for route in input.routing.iter().flatten() {
            self.route(input.index, route)?;
        }
        Ok(())
    }

    fn route(&mut self, input: u8, route: &RoutingConfigJson) -> Result<(), PlanError> {
        let scope = Scope::Input(input);
        let output = route.output;
        let persist = self.persist;
        let routing = self
            .profile
            .dsp_table
            .map(|table| table.routing)
            .filter(|routing| input < routing.rows && output < routing.cols)
            .ok_or_else(|| {
                PlanError::missing(FieldPath {
                    scope,
                    item: Item::Route(output, "enabled"),
                })
            })?;
        if let Some(db) = route.gain_db {
            let item = Item::Route(output, "gain_db");
            gain_in_range(db, FieldPath { scope, item })?;
            self.push(
                scope,
                item,
                ConfigOp::RouteGain {
                    input,
                    output,
                    db,
                    persist,
                },
            );
        }
        if let Some(enabled) = route.enabled.or(route.mute.map(|muted| !muted)) {
            self.push(
                scope,
                Item::Route(output, "enabled"),
                ConfigOp::RouteEnabled {
                    input,
                    output,
                    enabled,
                },
            );
        }
        if let Some(inverted) = route.polarity_inverted {
            let item = Item::Route(output, "polarity_inverted");
            let base = routing.polarity_base.ok_or_else(|| {
                PlanError::new(
                    PlanErrorKind::Unsupported,
                    FieldPath { scope, item },
                    "routes have no polarity on this device",
                )
            })?;
            let addr = base + u16::from(input) * u16::from(routing.cols) + u16::from(output);
            self.push(scope, item, ConfigOp::Invert { addr, inverted });
        }
        Ok(())
    }

    fn output(
        &mut self,
        output: &'a OutputConfigJson,
        channel: &OutputChannel,
    ) -> Result<(), PlanError> {
        let scope = Scope::Output(output.index);
        let persist = self.persist;
        self.peqs(scope, &output.peq, channel.peq)?;
        if let Some(db) = output.gain {
            let item = Item::Field("gain");
            gain_in_range(db, FieldPath { scope, item })?;
            let addr = channel.gain;
            self.push(scope, item, ConfigOp::Gain { addr, db, persist });
        }
        if let Some(muted) = output.mute {
            let addr = channel.mute;
            self.push(
                scope,
                Item::Field("mute"),
                ConfigOp::ChannelMute { addr, muted },
            );
        }
        if let Some(delay) = output.delay {
            let item = Item::Field("delay");
            let path = FieldPath { scope, item };
            let addr = supported(channel.delay, path)?;
            let samples = (delay.as_secs_f64() * f64::from(self.profile.sample_rate)).round();
            let longest = self.profile.delay_ms_to_samples(f32::INFINITY);
            if samples > f64::from(longest) {
                return Err(PlanError::invalid(
                    path,
                    format!(
                        "longer than the {} ms this device can delay",
                        self.profile.delay_range().max_ms
                    ),
                ));
            }
            let samples = samples as u32;
            self.push(
                scope,
                item,
                ConfigOp::Delay {
                    addr,
                    samples,
                    persist,
                },
            );
        }
        if let Some(inverted) = output.invert {
            let item = Item::Field("invert");
            let addr = supported(channel.polarity, FieldPath { scope, item })?;
            self.push(scope, item, ConfigOp::Invert { addr, inverted });
        }
        self.crossover(scope, output, channel)?;
        self.fir(scope, output, channel)?;
        self.compressor(scope, output, channel)
    }

    fn crossover(
        &mut self,
        scope: Scope,
        output: &'a OutputConfigJson,
        channel: &OutputChannel,
    ) -> Result<(), PlanError> {
        for group in output.crossover.iter().flatten() {
            if group.bypass.is_none() && group.filters.iter().flatten().next().is_none() {
                continue;
            }
            let bypass_item = Item::Crossover(group.index, "bypass");
            let crossover = supported(
                channel.crossover,
                FieldPath {
                    scope,
                    item: bypass_item,
                },
            )?;
            let base = match group.index {
                0 => crossover.lpf_addr,
                1 => crossover.hpf_addr,
                _ => {
                    return Err(PlanError::invalid(
                        FieldPath {
                            scope,
                            item: bypass_item,
                        },
                        "crossover group must be 0 or 1",
                    ));
                }
            };
            for filter in group.filters.iter().flatten() {
                let item = Item::CrossoverFilter(group.index, filter.index);
                if filter.index >= CROSSOVER_FILTERS {
                    return Err(PlanError::invalid(
                        FieldPath { scope, item },
                        format!("filter index must be below {CROSSOVER_FILTERS}"),
                    ));
                }
                if let Some(coeff) = &filter.coeff {
                    let addr = base + u16::from(filter.index) * BIQUAD_WORDS;
                    self.biquad(scope, item, addr, coeff)?;
                }
            }
            if let Some(bypass) = group.bypass {
                self.push(
                    scope,
                    bypass_item,
                    ConfigOp::FilterBypass { addr: base, bypass },
                );
            }
        }
        Ok(())
    }

    fn fir(
        &mut self,
        scope: Scope,
        output: &'a OutputConfigJson,
        channel: &OutputChannel,
    ) -> Result<(), PlanError> {
        let Some(fir) = &output.fir else {
            return Ok(());
        };
        if let Some(bypass) = fir.bypass {
            let item = Item::Fir("bypass");
            let addr = supported(channel.fir, FieldPath { scope, item })?.bypass;
            self.push(scope, item, ConfigOp::StatusBypass { addr, bypass });
        }
        if let Some(coefficients) = &fir.coefficients {
            let item = Item::Fir("coefficients");
            let path = FieldPath { scope, item };
            let filter = supported(channel.fir, path)?;
            if coefficients.len() > filter.max_taps as usize {
                return Err(PlanError::invalid(
                    path,
                    format!(
                        "{} taps, but the device holds {}",
                        coefficients.len(),
                        filter.max_taps
                    ),
                ));
            }
            for value in coefficients {
                finite(*value, path)?;
            }
            self.push(
                scope,
                item,
                ConfigOp::Fir {
                    filter: FirTarget(filter),
                    coefficients,
                },
            );
        }
        Ok(())
    }

    fn compressor(
        &mut self,
        scope: Scope,
        output: &'a OutputConfigJson,
        channel: &OutputChannel,
    ) -> Result<(), PlanError> {
        let Some(compressor) = &output.compressor else {
            return Ok(());
        };
        if *compressor == CompressorConfigJson::default() {
            return Ok(());
        }
        let addresses = supported(
            channel.compressor,
            FieldPath {
                scope,
                item: Item::Compressor("bypass"),
            },
        )?;
        if let Some(bypass) = compressor.bypass {
            let addr = addresses.bypass;
            self.push(
                scope,
                Item::Compressor("bypass"),
                ConfigOp::StatusBypass { addr, bypass },
            );
        }
        for (name, addr, value) in [
            ("ratio", addresses.ratio, compressor.ratio),
            ("knee", addresses.knee, compressor.knee),
            ("attack", addresses.attack, compressor.attack),
            ("release", addresses.release, compressor.release),
            ("threshold", addresses.threshold, compressor.threshold),
            ("gain", addresses.gain, compressor.gain),
        ] {
            if let Some(value) = value {
                let item = Item::Compressor(name);
                finite(value, FieldPath { scope, item })?;
                self.push(scope, item, ConfigOp::Parameter { addr, value });
            }
        }
        Ok(())
    }
}

fn supported<T>(control: Option<T>, path: FieldPath) -> Result<T, PlanError> {
    control.ok_or_else(|| {
        PlanError::new(
            PlanErrorKind::Unsupported,
            path,
            "this device has no such control",
        )
    })
}

fn finite(value: f32, path: FieldPath) -> Result<(), PlanError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(PlanError::invalid(path, "not a finite number"))
    }
}

fn gain_in_range(db: f32, path: FieldPath) -> Result<(), PlanError> {
    if db.is_finite() && db.abs() <= MAX_ABS_GAIN_DB {
        Ok(())
    } else {
        Err(PlanError::invalid(
            path,
            format!("gain must be within {MAX_ABS_GAIN_DB} dB of zero"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::probe::identify;

    fn request(json: &str) -> ConfigWriteJson {
        serde_json::from_str(json).unwrap()
    }

    fn refused(json: &str) -> PlanError {
        plan(&request(json), &identify(10, 100)).unwrap_err()
    }

    // minidsp-rs 8e987f9, minidsp/src/model.rs:208-250, 316-350: routing uses
    // index/mute/gain, and crossover coeff entries are flat biquads.
    #[test]
    fn minidsp_rs_and_own_shapes_plan_the_same_writes() {
        let upstream = request(
            r#"{"inputs":[{"index":0,"routing":[{"index":2,"mute":false,"gain":-3.5}]}],
                "outputs":[{"index":0,"delay":{"secs":0,"nanos":10000000},
                  "crossover":[{"index":1,"coeff":[{"index":2,"b0":0.5}]}]}]}"#,
        );
        let own = request(
            r#"{"inputs":[{"index":0,"routing":[{"output":2,"enabled":true,"gain_db":-3.5}]}],
                "outputs":[{"index":0,"delay":0.01,
                  "crossover":[{"index":1,"filters":[{"index":2,"coeff":{"b0":0.5}}]}]}]}"#,
        );
        let profile = identify(10, 100);
        let steps = plan(&upstream, &profile).unwrap();
        assert_eq!(steps, plan(&own, &profile).unwrap());
        assert!(steps.iter().any(|step| matches!(
            step.op,
            ConfigOp::Delay {
                samples: 960,
                persist: false,
                ..
            }
        )));
        assert!(steps.iter().any(|step| matches!(
            step.op,
            ConfigOp::Biquad {
                coeffs: [0.5, 0.0, 0.0, 0.0, 0.0],
                ..
            }
        )));
    }

    #[test]
    fn omitted_route_fields_are_left_alone() {
        let body = request(r#"{"inputs":[{"index":0,"routing":[{"index":2,"mute":true}]}]}"#);
        let profile = identify(10, 100);
        let steps = plan(&body, &profile).unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].path.to_string(), "inputs.0.routing.2.enabled");
        assert_eq!(
            steps[0].op,
            ConfigOp::RouteEnabled {
                input: 0,
                output: 2,
                enabled: false
            }
        );
    }

    #[test]
    fn persist_reaches_every_gain_and_delay() {
        let body = request(
            r#"{"persist":true,
                "inputs":[{"index":1,"gain":-1,"routing":[{"output":0,"gain_db":-2}]}],
                "outputs":[{"index":3,"gain":-3,"delay":{"secs":0,"nanos":1000000}}]}"#,
        );
        let profile = identify(10, 100);
        let steps = plan(&body, &profile).unwrap();
        assert_eq!(steps.len(), 4);
        assert!(steps.iter().all(|step| matches!(
            step.op,
            ConfigOp::Gain { persist: true, .. }
                | ConfigOp::RouteGain { persist: true, .. }
                | ConfigOp::Delay { persist: true, .. }
        )));
    }

    #[test]
    fn a_late_bad_field_refuses_the_whole_request_by_path() {
        for (json, kind, path) in [
            (
                r#"{"outputs":[{"index":0,"gain":-3},{"index":1,"gain":1e39}]}"#,
                PlanErrorKind::Invalid,
                "outputs.1.gain",
            ),
            (
                r#"{"outputs":[{"index":2,"peq":[{"index":4,"coeff":{"b0":1e39}}]}]}"#,
                PlanErrorKind::Invalid,
                "outputs.2.peq.4.coeff",
            ),
            (
                r#"{"master_status":{"volume":-20},"inputs":[{"index":0,"gain":-10},{"index":1,"peq":[{"index":10,"bypass":true}]}]}"#,
                PlanErrorKind::Invalid,
                "inputs.1.peq.10.coeff",
            ),
            (
                r#"{"outputs":[{"index":4}]}"#,
                PlanErrorKind::Invalid,
                "outputs.4",
            ),
            (
                r#"{"inputs":[{"index":0,"routing":[{"output":4,"enabled":true}]}]}"#,
                PlanErrorKind::Invalid,
                "inputs.0.routing.4.enabled",
            ),
            (
                r#"{"inputs":[{"index":0,"routing":[{"output":0,"polarity_inverted":true}]}]}"#,
                PlanErrorKind::Unsupported,
                "inputs.0.routing.0.polarity_inverted",
            ),
            (
                r#"{"master_status":{"preset":4}}"#,
                PlanErrorKind::Invalid,
                "master_status.preset",
            ),
            (
                r#"{"outputs":[{"index":0,"delay":0.2}]}"#,
                PlanErrorKind::Invalid,
                "outputs.0.delay",
            ),
            (
                r#"{"if_snapshot_token":"t","outputs":[{"index":0,"mute":false}]}"#,
                PlanErrorKind::Invalid,
                "if_snapshot_token",
            ),
        ] {
            let error = refused(json);
            assert_eq!((error.kind, error.path.as_str()), (kind, path));
        }
    }

    #[test]
    fn malformed_values_do_not_become_defaults() {
        for json in [
            r#"{"outputs":[{"index":0,"crossover":[{"index":0,"coeff":[{"index":0,"b0":"bad"}]}]}]}"#,
            r#"{"outputs":[{"index":0,"delay":-0.01}]}"#,
            r#"{"outputs":[{"index":0,"gain":"-3"}]}"#,
        ] {
            assert!(serde_json::from_str::<ConfigWriteJson>(json).is_err());
        }
    }
}
