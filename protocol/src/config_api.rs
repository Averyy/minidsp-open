//! `/devices/{id}/config` JSON and the write plan both builds execute.
//!
//! [`plan`] checks a whole request against the device and resolves it to
//! ordered steps, so nothing is written when any part of it can't be. Field
//! paths match the `readback` paths of `GET /config`.

use crate::device::DeviceProfile;
use crate::device::dsp::{FirFilter, InputChannel, OutputChannel, PeqBand};
use crate::source::{NOT_INSTALLED, Source};
use crate::{biquad, harmful};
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
    /// `false` keeps gains, delays and route switches out of the preset: a float32
    /// device drops them with the next preset change. Everything else is always
    /// saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist: Option<bool>,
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
    /// Only families whose routes have a polarity.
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

/// One device write. Without `save`, float32 devices drop it with the next
/// preset change.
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
        save: bool,
    },
    ChannelMute {
        addr: u16,
        muted: bool,
    },
    RouteGain {
        input: u8,
        output: u8,
        db: f32,
        save: bool,
    },
    RouteEnabled {
        input: u8,
        output: u8,
        enabled: bool,
        save: bool,
    },
    Delay {
        addr: u16,
        samples: u32,
        save: bool,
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

impl ConfigStep<'_> {
    /// Whether it changes the active preset's contents.
    pub fn changes_preset(&self) -> bool {
        self.path.scope != Scope::Master
    }

    /// Whether the device drops it when it loads its preset again.
    pub fn is_for_now(&self) -> bool {
        matches!(
            self.op,
            ConfigOp::Gain { save: false, .. }
                | ConfigOp::RouteGain { save: false, .. }
                | ConfigOp::RouteEnabled { save: false, .. }
                | ConfigOp::Delay { save: false, .. }
        )
    }
}

/// The order of the writes, against loud moments on the way: what makes it
/// quieter comes first and what makes it louder last. The values in between
/// change one after the other.
/// FIR filters come before everything that may be meant for now only: loading
/// one makes the device load its preset again.
#[derive(Debug, Clone, Copy)]
enum Phase {
    Master,
    Mutes,
    FirFilters,
    RoutesOff,
    Values,
    RoutesOn,
    Unmutes,
    MasterLevel,
}

const PHASES: usize = Phase::MasterLevel as usize + 1;

struct Planner<'a> {
    profile: &'a DeviceProfile,
    save: bool,
    steps: [Vec<ConfigStep<'a>>; PHASES],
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
        save: body.persist.unwrap_or(true),
        steps: Default::default(),
    };
    let inputs = body.inputs.as_deref().unwrap_or_default();
    let outputs = body.outputs.as_deref().unwrap_or_default();
    let has_channels = !inputs.is_empty() || !outputs.is_empty();
    if let Some(master) = &body.master_status {
        planner.master(master, has_channels)?;
    }
    if has_channels {
        let table = profile.dsp_table.ok_or_else(|| {
            PlanError::new(
                PlanErrorKind::Unsupported,
                "config",
                "this device has no known channel layout",
            )
        })?;
        for input in inputs {
            let channel = table.inputs.get(input.index as usize).ok_or_else(|| {
                PlanError::missing(FieldPath {
                    scope: Scope::Input(input.index),
                    item: Item::Channel,
                })
            })?;
            planner.input(input, channel)?;
        }
        for output in outputs {
            let channel = table.outputs.get(output.index as usize).ok_or_else(|| {
                PlanError::missing(FieldPath {
                    scope: Scope::Output(output.index),
                    item: Item::Channel,
                })
            })?;
            planner.output(output, channel)?;
        }
    }
    Ok(planner.steps.into_iter().flatten().collect())
}

impl<'a> Planner<'a> {
    fn push(&mut self, scope: Scope, item: Item, op: ConfigOp<'a>) {
        let phase = match op {
            ConfigOp::Preset(_)
            | ConfigOp::Source(_)
            | ConfigOp::Dirac(_)
            | ConfigOp::LowerVolume(_)
            | ConfigOp::Mute(true) => Phase::Master,
            ConfigOp::Volume(_) | ConfigOp::Mute(false) => Phase::MasterLevel,
            ConfigOp::ChannelMute { muted: true, .. } => Phase::Mutes,
            ConfigOp::ChannelMute { muted: false, .. } => Phase::Unmutes,
            ConfigOp::RouteEnabled { enabled: false, .. } => Phase::RoutesOff,
            ConfigOp::RouteEnabled { enabled: true, .. } => Phase::RoutesOn,
            _ if matches!(item, Item::Fir(_)) => Phase::FirFilters,
            _ => Phase::Values,
        };
        self.steps[phase as usize].push(ConfigStep {
            path: FieldPath { scope, item },
            op,
        });
    }

    fn master(
        &mut self,
        master: &'a MasterStatusPostJson,
        has_channels: bool,
    ) -> Result<(), PlanError> {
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
        let source = match master.source.as_deref() {
            None | Some(NOT_INSTALLED) => None,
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
            && (master.preset.is_some() || source.is_some() || has_channels)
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
        if let Some(reason) = biquad::refusal(&coeffs) {
            return Err(PlanError::invalid(FieldPath { scope, item }, reason));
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
        let save = self.save;
        self.peqs(scope, &input.peq, channel.peq)?;
        if let Some(db) = input.gain {
            let item = Item::Field("gain");
            gain_in_range(db, FieldPath { scope, item })?;
            let addr = supported(channel.gain, FieldPath { scope, item })?;
            self.push(scope, item, ConfigOp::Gain { addr, db, save });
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
        let save = self.save;
        let addrs = self
            .profile
            .dsp_table
            .and_then(|table| table.routing.route(input, output))
            .ok_or_else(|| {
                PlanError::missing(FieldPath {
                    scope,
                    item: Item::Route(output, "enabled"),
                })
            })?;
        let unsupported = |item, what: &str| {
            PlanError::new(
                PlanErrorKind::Unsupported,
                FieldPath { scope, item },
                format!("routes have no {what} on this device"),
            )
        };
        if let Some(db) = route.gain_db {
            let item = Item::Route(output, "gain_db");
            gain_in_range(db, FieldPath { scope, item })?;
            addrs.gain.ok_or_else(|| unsupported(item, "gain"))?;
            self.push(
                scope,
                item,
                ConfigOp::RouteGain {
                    input,
                    output,
                    db,
                    save,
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
                    save,
                },
            );
        }
        if let Some(inverted) = route.polarity_inverted {
            let item = Item::Route(output, "polarity_inverted");
            let addr = addrs
                .polarity
                .ok_or_else(|| unsupported(item, "polarity"))?;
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
        let save = self.save;
        self.peqs(scope, &output.peq, channel.peq)?;
        if let Some(db) = output.gain {
            let item = Item::Field("gain");
            gain_in_range(db, FieldPath { scope, item })?;
            let addr = channel.gain;
            self.push(scope, item, ConfigOp::Gain { addr, db, save });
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
            let samples = self
                .profile
                .delay_samples(delay)
                .map_err(|reason| PlanError::invalid(path, reason))?;
            self.push(
                scope,
                item,
                ConfigOp::Delay {
                    addr,
                    samples,
                    save,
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
            let path = FieldPath {
                scope,
                item: bypass_item,
            };
            let groups = channel.crossover;
            supported(groups.first(), path)?;
            let Some(filters) = groups.get(usize::from(group.index)) else {
                return Err(PlanError::invalid(
                    path,
                    format!("crossover group must be below {}", groups.len()),
                ));
            };
            for filter in group.filters.iter().flatten() {
                let item = Item::CrossoverFilter(group.index, filter.index);
                let Some(addr) = filters.biquads().nth(filter.index.into()) else {
                    return Err(PlanError::invalid(
                        FieldPath { scope, item },
                        format!("filter index must be below {}", filters.filters),
                    ));
                };
                if let Some(coeff) = &filter.coeff {
                    self.biquad(scope, item, addr, coeff)?;
                }
            }
            if let Some(bypass) = group.bypass {
                self.push(
                    scope,
                    bypass_item,
                    ConfigOp::FilterBypass {
                        addr: filters.addr,
                        bypass,
                    },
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
        let switch = |planner: &mut Self, bypass| {
            if fir.bypass == Some(bypass) {
                let item = Item::Fir("bypass");
                let addr = supported(channel.fir, FieldPath { scope, item })?.bypass;
                planner.push(scope, item, ConfigOp::StatusBypass { addr, bypass });
            }
            Ok(())
        };
        switch(self, true)?;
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
        switch(self, false)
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
        let switch = |planner: &mut Self, bypass| {
            if compressor.bypass == Some(bypass) {
                let addr = addresses.bypass;
                let op = ConfigOp::StatusBypass { addr, bypass };
                planner.push(scope, Item::Compressor("bypass"), op);
            }
        };
        switch(self, true);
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
                let path = FieldPath { scope, item };
                if let Some(reason) = harmful::refused_value(self.profile, addr, value) {
                    return Err(PlanError::invalid(path, reason));
                }
                if name == "gain" {
                    gain_in_range(value, path)?;
                }
                self.push(scope, item, ConfigOp::Parameter { addr, value });
            }
        }
        switch(self, false);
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
                save: true,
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
    fn a_status_can_be_sent_back_on_a_model_without_sources() {
        let profile = identify(6, 95);
        let source = profile.sources.name_for_index(1);
        let body = request(&format!(r#"{{"master_status":{{"source":"{source}"}}}}"#));
        assert!(plan(&body, &profile).unwrap().is_empty());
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
                enabled: false,
                save: true
            }
        );
    }

    #[test]
    fn gains_delays_and_routes_are_saved_unless_the_request_says_otherwise() {
        let profile = identify(10, 100);
        for (option, saved) in [
            ("", true),
            (r#""persist":true,"#, true),
            (r#""persist":false,"#, false),
        ] {
            let body = request(&format!(
                r#"{{{option}
                    "inputs":[{{"index":1,"gain":-1,
                        "routing":[{{"output":0,"gain_db":-2,"enabled":true}},{{"output":1,"enabled":false}}]}}],
                    "outputs":[{{"index":3,"gain":-3,"delay":{{"secs":0,"nanos":1000000}}}}]}}"#
            ));
            let steps = plan(&body, &profile).unwrap();
            assert_eq!(steps.len(), 6);
            assert!(steps.iter().all(|step| match step.op {
                ConfigOp::Gain { save, .. }
                | ConfigOp::RouteGain { save, .. }
                | ConfigOp::RouteEnabled { save, .. }
                | ConfigOp::Delay { save, .. } => save == saved,
                _ => false,
            }));
        }
    }

    #[test]
    fn nothing_plays_louder_on_the_way() {
        let body = request(
            r#"{"master_status":{"preset":1,"volume":-10,"mute":false},
                "inputs":[{"index":0,"gain":6,"mute":false,
                    "routing":[{"output":0,"gain_db":3,"enabled":true},{"output":1,"enabled":false}]}],
                "outputs":[{"index":0,"gain":-6,"mute":true},
                    {"index":1,"gain":-6,"mute":false,"fir":{"bypass":false,"coefficients":[1]},
                     "compressor":{"bypass":false,"threshold":-20},
                     "crossover":[{"index":1,"bypass":false}]}]}"#,
        );
        let profile = identify(10, 100);
        let steps = plan(&body, &profile).unwrap();
        let paths: Vec<String> = steps.iter().map(|step| step.path.to_string()).collect();
        assert_eq!(
            paths,
            [
                "master_status.volume",
                "master_status.preset",
                "outputs.0.mute",
                "outputs.1.fir.coefficients",
                "outputs.1.fir.bypass",
                "inputs.0.routing.1.enabled",
                "inputs.0.gain",
                "inputs.0.routing.0.gain_db",
                "outputs.0.gain",
                "outputs.1.gain",
                "outputs.1.crossover.1.bypass",
                "outputs.1.compressor.threshold",
                "outputs.1.compressor.bypass",
                "inputs.0.routing.0.enabled",
                "inputs.0.mute",
                "outputs.1.mute",
                "master_status.volume",
                "master_status.mute",
            ]
        );
        assert_eq!(steps[0].op, ConfigOp::LowerVolume(-10.0));
    }

    #[test]
    fn an_empty_list_of_channels_is_no_request_for_any() {
        let body = request(r#"{"master_status":{"volume":-20},"inputs":[],"outputs":[]}"#);
        let profile = identify(200, 0);
        assert!(profile.dsp_table.is_none());
        assert_eq!(plan(&body, &profile).unwrap().len(), 1);
    }

    #[test]
    fn a_new_fir_filter_is_loaded_before_it_is_switched_on() {
        let profile = identify(10, 100);
        for (bypass, load_first) in [(false, true), (true, false)] {
            let body = request(&format!(
                r#"{{"outputs":[{{"index":2,"fir":{{"bypass":{bypass},"coefficients":[1]}}}}]}}"#
            ));
            let steps = plan(&body, &profile).unwrap();
            assert_eq!(steps.len(), 2);
            assert_eq!(matches!(steps[0].op, ConfigOp::Fir { .. }), load_first);
        }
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
                r#"{"outputs":[{"index":2,"crossover":[{"index":1,"coeff":[{"index":3,"a1":-1.9,"a2":0.95}]}]}]}"#,
                PlanErrorKind::Invalid,
                "outputs.2.crossover.1.filters.3.coeff",
            ),
            (
                r#"{"outputs":[{"index":2,"compressor":{"bypass":false,"ratio":0.5}}]}"#,
                PlanErrorKind::Invalid,
                "outputs.2.compressor.ratio",
            ),
            (
                r#"{"outputs":[{"index":2,"compressor":{"gain":200}}]}"#,
                PlanErrorKind::Invalid,
                "outputs.2.compressor.gain",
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
