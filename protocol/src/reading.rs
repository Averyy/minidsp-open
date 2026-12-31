//! What a device answers about its active preset, put together with what the
//! controller remembers of it. Both builds use this for `/config`, for bass
//! management and backups, and to check what they wrote.
//!
//! Measured on a 2x4 HD: mutes, the bypass switches of FIR filters and
//! compressors, polarity, delays and compressor thresholds are reported as they
//! are, gains rounded down ([`gain_from_report`]). The switch of a route always
//! reads 1, and FIR lengths, the other compressor values and all filters read 0.
//! No other float32 model has been checked. Those are asked for everything, but
//! that 1 or 0 doesn't count as an answer there either.

use crate::biquad;
use crate::commands::READ_WORDS_MAX;
use crate::default_preset::default_preset_image_for_dsp;
use crate::device::DeviceProfile;
use crate::device::dsp::{BIQUAD_WORDS, BmMixer, DspTable, FirFilter, PeqBand, RoutingMatrix};
use crate::dialect::{self, ValueFormat};
use crate::shadow::PeqShadow;
use crate::snapshot::{CachedPeqShadow, PresetShadowState, in_order};
use crate::status::{
    BiquadCoeffs, BmChannelConfig, BmMixerCellConfig, BmStateConfig, CompressorConfig,
    ConfigReadback, ConfigReadbackField, ConfigReadbackSource, CrossoverGroupConfig, FirConfig,
    IndexedBiquadConfig, InputChannelConfig, OutputChannelConfig, PeqBandConfig, RoutingConfig,
};
use std::collections::{HashMap, HashSet};

const GAIN_STEPS_PER_OCTAVE: i32 = 32;
const GAIN_STEP_DB: f64 = 20.0 * std::f64::consts::LOG10_2 / GAIN_STEPS_PER_OCTAVE as f64;
const LARGEST_GAIN_ROUNDING_DB: f32 = 0.42;
const HIGHEST_GAIN_DB: f32 = 12.0;
/// A channel whose gain is lower than this is silent and reports
/// [`SILENT_GAIN_REPORT_DB`].
const LOWEST_GAIN_DB: f32 = -100.0;
const SILENT_GAIN_REPORT_DB: f32 = 6.2872;
const DELAY_BLOCK_SAMPLES: u32 = 64;
const LARGEST_SENSIBLE_VALUE: f32 = 10_000.0;

/// Whether a device reports `reported_db` for a gain set to `wanted_db`.
pub fn gain_matches(wanted_db: f32, reported_db: f32) -> bool {
    (wanted_db - reported_db).abs() <= LARGEST_GAIN_ROUNDING_DB
        || (wanted_db < LOWEST_GAIN_DB && (reported_db - SILENT_GAIN_REPORT_DB).abs() < 0.001)
}

fn rounded_gain(step: i32) -> f64 {
    let steps = f64::from(GAIN_STEPS_PER_OCTAVE);
    let mantissa = (f64::from(step.rem_euclid(GAIN_STEPS_PER_OCTAVE)) / steps).exp2();
    let octave = f64::from(step.div_euclid(GAIN_STEPS_PER_OCTAVE));
    20.0 * ((mantissa * steps + 1e-9).floor() / steps * octave.exp2()).log10()
}

/// The gain that was probably set, from the rounded one a device reports.
pub fn gain_from_report(reported_db: f32) -> f32 {
    if reported_db > HIGHEST_GAIN_DB {
        return reported_db;
    }
    let reported = f64::from(reported_db);
    let nearest = (reported / GAIN_STEP_DB).floor() as i32;
    let mut steps = (nearest.saturating_sub(1)..=nearest.saturating_add(3))
        .filter(|&step| (rounded_gain(step) - reported).abs() < 2e-5);
    let Some(first) = steps.next() else {
        return reported_db;
    };
    let last = steps.next_back().unwrap_or(first);
    let tenths = [first, last + 1].map(|step| f64::from(step) * GAIN_STEP_DB * 10.0);
    let [from, to] = tenths.map(|edge| (edge - 1e-6).ceil() as i32);
    let middle = (tenths[0] + tenths[1]) / 2.0;
    (from..to)
        .min_by_key(|&tenth| {
            let distance = (f64::from(tenth) - middle).abs() * 1000.0;
            (tenth % 10 != 0, tenth % 5 != 0, distance as u32)
        })
        .map_or(reported_db, |tenth| tenth as f32 / 10.0)
}

/// Whether a device reports `reported` for a delay set to `wanted` samples: it
/// cuts one near its longest to a whole block.
fn delay_matches(profile: &DeviceProfile, wanted: u32, reported: u32) -> bool {
    let longest = profile.delay_ms_to_samples(f32::INFINITY);
    wanted == reported || (longest.saturating_sub(DELAY_BLOCK_SAMPLES)..wanted).contains(&reported)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Gain,
    Delay,
    Threshold,
    /// The other values of a compressor.
    CompressorValue,
    Mute,
    /// Of a FIR filter or compressor.
    Bypass,
    Route,
    Polarity,
    FirLength {
        longest: u16,
    },
    /// The coefficients; `switch` is the filter whose bypass applies to it, the
    /// first of the group in a crossover.
    Filter {
        switch: u16,
    },
    FilterBypass,
}

impl Kind {
    fn is_scalar(self) -> bool {
        matches!(
            self,
            Self::Gain | Self::Delay | Self::Threshold | Self::CompressorValue
        )
    }

    /// Whether a 2x4 HD answers the same whatever is set.
    fn is_hidden(self) -> bool {
        matches!(
            self,
            Self::CompressorValue | Self::Route | Self::FirLength { .. } | Self::Filter { .. }
        )
    }
}

/// One setting of a preset, and its path in the JSON it is shown in.
#[derive(Debug, Clone)]
pub struct Setting {
    pub path: String,
    pub addr: u16,
    pub kind: Kind,
}

#[derive(Default)]
struct Settings(Vec<Setting>);

impl Settings {
    fn add(&mut self, kind: Kind, addr: impl Into<Option<u16>>, path: String) {
        if let Some(addr) = addr.into() {
            self.0.push(Setting { path, addr, kind });
        }
    }

    fn peq(&mut self, channel: &str, bands: &[PeqBand]) {
        for (index, band) in bands.iter().enumerate() {
            let path = format!("{channel}.peq.{index}");
            let filter = Kind::Filter { switch: band.addr };
            self.add(filter, band.addr, format!("{path}.coeff"));
            self.add(Kind::FilterBypass, band.addr, format!("{path}.bypass"));
        }
    }

    fn fir(&mut self, channel: &str, fir: Option<FirFilter>) {
        if let Some(fir) = fir {
            let path = format!("{channel}.fir");
            let longest = fir.max_taps;
            self.add(Kind::Bypass, fir.bypass, format!("{path}.bypass"));
            self.add(
                Kind::FirLength { longest },
                fir.taps_count,
                format!("{path}.active_taps"),
            );
        }
    }

    fn row(&mut self, path: &str, matrix: RoutingMatrix, input: u8) {
        for (output, route) in matrix.from_input(input) {
            let path = format!("{path}.{output}");
            self.add(Kind::Route, route.status, format!("{path}.enabled"));
            self.add(Kind::Gain, route.gain, format!("{path}.gain_db"));
            self.add(
                Kind::Polarity,
                route.polarity,
                format!("{path}.polarity_inverted"),
            );
        }
    }
}

/// The settings `/config` shows.
pub fn config_settings(profile: &DeviceProfile) -> Vec<Setting> {
    let mut settings = Settings::default();
    let Some(table) = profile.dsp_table else {
        return settings.0;
    };
    for (index, input) in table.inputs.iter().enumerate() {
        let path = format!("inputs.{index}");
        settings.add(Kind::Gain, input.gain, format!("{path}.gain"));
        settings.add(Kind::Mute, input.mute, format!("{path}.mute"));
        settings.peq(&path, input.peq);
        settings.row(&format!("{path}.routing"), table.routing, index as u8);
    }
    for (index, output) in table.outputs.iter().enumerate() {
        let path = format!("outputs.{index}");
        settings.add(Kind::Gain, output.gain, format!("{path}.gain"));
        settings.add(Kind::Mute, output.mute, format!("{path}.mute"));
        settings.add(Kind::Delay, output.delay, format!("{path}.delay"));
        settings.add(Kind::Polarity, output.polarity, format!("{path}.invert"));
        settings.peq(&path, output.peq);
        for (number, group) in output.crossover.iter().enumerate() {
            let path = format!("{path}.crossover.{number}");
            for (index, addr) in group.biquads().enumerate() {
                let filter = Kind::Filter { switch: group.addr };
                settings.add(filter, addr, format!("{path}.filters.{index}.coeff"));
            }
            settings.add(Kind::FilterBypass, group.addr, format!("{path}.bypass"));
        }
        settings.fir(&path, output.fir);
        if let Some(compressor) = output.compressor {
            let path = format!("{path}.compressor");
            for (kind, addr, name) in [
                (Kind::Bypass, compressor.bypass, "bypass"),
                (Kind::Threshold, compressor.threshold, "threshold"),
                (Kind::CompressorValue, compressor.gain, "gain"),
                (Kind::CompressorValue, compressor.ratio, "ratio"),
                (Kind::CompressorValue, compressor.knee, "knee"),
                (Kind::CompressorValue, compressor.attack, "attack"),
                (Kind::CompressorValue, compressor.release, "release"),
            ] {
                settings.add(kind, addr, format!("{path}.{name}"));
            }
        }
    }
    settings.0
}

/// Every setting of a preset: what `/config` shows, polarity and FIR filters of
/// inputs, the bass sum and the matrix to the outputs.
pub fn preset_settings(profile: &DeviceProfile) -> Vec<Setting> {
    let mut settings = Settings(config_settings(profile));
    let Some(table) = profile.dsp_table else {
        return settings.0;
    };
    for (index, input) in table.inputs.iter().enumerate() {
        let path = format!("inputs.{index}");
        settings.add(Kind::Polarity, input.polarity, format!("{path}.invert"));
        settings.fir(&path, input.fir);
    }
    for row in table.inputs.len() as u8..table.routing.inputs() {
        settings.row(&format!("bm.mixer.{row}"), table.routing, row);
    }
    if let Some(mixer) = table.output_mixer {
        for row in 0..mixer.inputs() {
            settings.row(&format!("bm.output_mixer.{row}"), mixer, row);
        }
    }
    settings.0
}

/// What the input `index` of a model with bass management adds to the bass sum.
pub fn bm_channel_settings(profile: &DeviceProfile, index: u8) -> Vec<Setting> {
    let mut settings = Settings::default();
    let inputs = profile.dsp_table.map_or(&[][..], |table| table.inputs);
    if let Some(input) = inputs.get(usize::from(index)) {
        let path = format!("channels.{index}");
        settings.add(Kind::Mute, input.mute, format!("{path}.muted"));
        settings.add(Kind::Gain, input.gain, format!("{path}.gain_db"));
    }
    settings.0
}

/// One row of a matrix of a model with bass management.
pub fn bm_row_settings(profile: &DeviceProfile, mixer: BmMixer, row: u8) -> Vec<Setting> {
    let mut settings = Settings::default();
    let name = match mixer {
        BmMixer::Bass => "mixer",
        BmMixer::Output => "output_mixer",
    };
    if let Some(matrix) = profile.dsp_table.and_then(|table| table.bm_mixer(mixer)) {
        settings.row(&format!("{name}.{row}"), matrix, row);
    }
    settings.0
}

/// The whole bass management of a model that has one.
pub fn bass_management_settings(profile: &DeviceProfile) -> Vec<Setting> {
    let inputs = profile.dsp_table.map_or(0, |table| table.inputs.len()) as u8;
    let mut settings: Vec<Setting> = (0..inputs)
        .flat_map(|index| bm_channel_settings(profile, index))
        .collect();
    for mixer in [BmMixer::Bass, BmMixer::Output] {
        let matrix = profile.dsp_table.and_then(|table| table.bm_mixer(mixer));
        for row in 0..matrix.map_or(0, |matrix| matrix.inputs()) {
            settings.extend(bm_row_settings(profile, mixer, row));
        }
    }
    settings
}

/// The words to ask the device for, as (address, count). What it is known not
/// to report is left out.
pub fn reads(profile: &DeviceProfile, settings: &[Setting]) -> Vec<(u16, u8)> {
    let asked = settings.iter().filter(|setting| {
        setting.kind != Kind::FilterBypass && !(profile.hides_settings && setting.kind.is_hidden())
    });
    let words = in_order(asked.flat_map(|setting| {
        let count = match setting.kind {
            Kind::Filter { .. } => BIQUAD_WORDS,
            _ => 1,
        };
        setting.addr..setting.addr + count
    }));
    let mut reads: Vec<(u16, u8)> = Vec::new();
    for addr in words {
        match reads.last_mut() {
            Some((first, count))
                if *first + u16::from(*count) == addr && *count < READ_WORDS_MAX =>
            {
                *count += 1;
            }
            _ => reads.push((addr, 1)),
        }
    }
    reads
}

/// What the device answered to [`reads`], word by word.
#[derive(Debug, Default)]
pub struct Answers(HashMap<u16, Result<u32, String>>);

impl Answers {
    /// Add the answer to one read, its words as little-endian numbers.
    pub fn add(&mut self, (first, count): (u16, u8), answer: Result<Vec<u32>, String>) {
        for index in 0..u16::from(count) {
            let word = match &answer {
                Ok(words) => match words.get(usize::from(index)) {
                    Some(&word) => Ok(word),
                    None => Err("the device's answer is too short".to_string()),
                },
                Err(error) => Err(error.clone()),
            };
            self.0.insert(first + index, word);
        }
    }

    /// `None` if the device wasn't asked.
    fn word(&self, addr: u16) -> Result<Option<u32>, String> {
        self.0.get(&addr).cloned().transpose()
    }
}

/// What a controller remembers of the settings it wants to know.
#[derive(Debug, Default)]
pub struct Memory {
    /// It was read from the preset the device has stored.
    pub from_device: bool,
    pub filters: HashMap<u16, PeqShadow>,
    pub scalars: HashMap<u16, u32>,
    pub selectors: HashMap<u16, u16>,
    /// Written and acknowledged since the device last loaded its preset.
    pub fresh: HashSet<u16>,
    /// The same for the bypass switches of filters.
    pub fresh_bypasses: HashSet<u16>,
}

/// The entries of `map` for `settings`.
pub fn entries<T: Clone>(map: &HashMap<u16, T>, settings: &[Setting]) -> HashMap<u16, T> {
    let addresses = settings.iter().map(|setting| setting.addr);
    addresses
        .filter_map(|addr| Some((addr, map.get(&addr)?.clone())))
        .collect()
}

/// A setting as far as it is known.
struct Known<T> {
    value: Option<T>,
    source: ConfigReadbackSource,
    error: Option<String>,
    outdated: bool,
}

/// `reported` is `Ok(None)` if the device doesn't say. `same` tells whether a
/// remembered value (first) can be what it reports (second).
fn settle<T: Copy>(
    reported: Result<Option<T>, String>,
    remembered: Option<(T, ConfigReadbackSource)>,
    factory: Option<T>,
    same: impl Fn(T, T) -> bool,
) -> Known<T> {
    let (value, source, error, outdated) = match (reported, remembered) {
        (Ok(Some(reported)), Some((value, _))) if same(value, reported) => {
            (Some(value), ConfigReadbackSource::Device, None, false)
        }
        (Ok(Some(reported)), other) => (
            Some(reported),
            ConfigReadbackSource::Device,
            None,
            other.is_some(),
        ),
        (Ok(None), Some((value, source))) => (Some(value), source, None, false),
        (Ok(None), None) => (factory, ConfigReadbackSource::Default, None, false),
        (Err(error), Some((value, source))) => (Some(value), source, Some(error), false),
        (Err(error), None) => (None, ConfigReadbackSource::Unavailable, Some(error), false),
    };
    Known {
        value,
        source,
        error,
        outdated,
    }
}

/// The paths of the settings in `wanted` of which `found` holds something else.
pub fn differences(
    profile: &DeviceProfile,
    wanted: &PresetShadowState,
    found: &PresetShadowState,
) -> Vec<String> {
    fn differ<T: PartialEq>(
        wanted: &PresetShadowState,
        found: &PresetShadowState,
        value: impl Fn(&PresetShadowState) -> Option<T>,
    ) -> bool {
        value(wanted).is_some_and(|wanted| value(found) != Some(wanted))
    }
    let differs = |Setting { addr, kind, .. }: &Setting| match kind {
        Kind::Filter { .. } => differ(wanted, found, |preset| Some(preset.peq.get(addr)?.coeffs)),
        Kind::FilterBypass => differ(wanted, found, |preset| Some(preset.peq.get(addr)?.bypass)),
        Kind::Bypass => differ(wanted, found, |preset| {
            Some(*preset.selector.get(addr)? == 2)
        }),
        _ if kind.is_scalar() => differ(wanted, found, |preset| preset.scalar.get(addr).copied()),
        _ => differ(wanted, found, |preset| preset.selector.get(addr).copied()),
    };
    let settings = preset_settings(profile).into_iter();
    let settings = settings.filter(differs).map(|setting| setting.path);
    let starts = profile.dsp_table.into_iter().flat_map(DspTable::firs);
    let firs = starts.filter_map(|fir| {
        let start = fir.data_start;
        let coefficients = wanted.fir_blocks.get(&start)?;
        let differs = found.fir_blocks.get(&start) != Some(coefficients);
        differs.then(|| format!("FIR coefficients at {start}"))
    });
    settings.chain(firs).collect()
}

/// The settings asked for, as far as they are known.
#[derive(Debug, Default)]
pub struct Reading {
    pub contents: PresetShadowState,
    /// How each is known, in the order asked for.
    pub fields: Vec<ConfigReadbackField>,
    /// Address and path of remembered settings of which the device reports
    /// something else.
    pub outdated: Vec<(u16, String)>,
}

impl Reading {
    pub fn new(
        profile: &DeviceProfile,
        settings: Vec<Setting>,
        answers: &Answers,
        memory: &Memory,
    ) -> Self {
        let image = default_preset_image_for_dsp(profile.dsp_version);
        let factory = |addr| image.and_then(|image| image.word(addr));
        let source = |fresh: bool| match (fresh, memory.from_device) {
            (true, _) => ConfigReadbackSource::Shadow,
            (false, true) => ConfigReadbackSource::Device,
            (false, false) => ConfigReadbackSource::Default,
        };
        let mut reading = Self::default();
        for Setting { path, addr, kind } in settings {
            let fresh = memory.fresh.contains(&addr);
            let switch = |addr: u16| memory.filters.get(&addr).is_some_and(|known| known.bypass);
            if kind == Kind::FilterBypass {
                let source = source(memory.fresh_bypasses.contains(&addr));
                reading.field(path, source, None);
            } else if let Kind::Filter { switch: group } = kind {
                let remembered = memory.filters.get(&addr).map(|known| known.coeffs);
                let remembered = remembered
                    .filter(|coeffs| fresh || memory.from_device || *coeffs != biquad::BYPASS);
                let known = settle(
                    reported_filter(profile, answers, addr),
                    remembered.map(|coeffs| (coeffs, source(fresh))),
                    Some(biquad::BYPASS),
                    same_coefficients,
                );
                let filter = CachedPeqShadow {
                    coeffs: known.value.unwrap_or(biquad::BYPASS),
                    bypass: switch(group),
                };
                reading.contents.peq.insert(addr, filter);
                reading.note(path, addr, known);
            } else if kind.is_scalar() {
                let remembered = memory.scalars.get(&addr).map(|&raw| (raw, source(fresh)));
                let reported = reported_scalar(profile, kind, answers.word(addr));
                let new = |known: &Known<u32>| remembered.is_none() || known.outdated;
                let mut known = settle(
                    reported.clone(),
                    remembered,
                    factory(addr),
                    |known, now| match kind {
                        Kind::Gain => gain_matches(f32::from_bits(known), f32::from_bits(now)),
                        Kind::Delay => delay_matches(profile, known, now),
                        _ => known == now,
                    },
                );
                match (kind, reported) {
                    (Kind::Delay, Ok(Some(samples))) => known.value = Some(samples),
                    (Kind::Gain, Ok(Some(raw))) if new(&known) && !is_fixed_point(profile) => {
                        known.value = Some(gain_from_report(f32::from_bits(raw)).to_bits());
                    }
                    _ => {}
                }
                reading
                    .contents
                    .scalar
                    .extend(known.value.map(|raw| (addr, raw)));
                reading.note(path, addr, known);
            } else {
                let tidy = |word: u16| {
                    if kind == Kind::Bypass && word == 1 {
                        3
                    } else {
                        word
                    }
                };
                let remembered = memory.selectors.get(&addr);
                let remembered = remembered.map(|&word| (tidy(word), source(fresh)));
                let known = settle(
                    reported_selector(profile, kind, answers.word(addr)),
                    remembered,
                    factory(addr).map(|word| tidy(word as u16)),
                    |known, now| known == now,
                );
                reading
                    .contents
                    .selector
                    .extend(known.value.map(|word| (addr, word)));
                reading.note(path, addr, known);
            }
        }
        reading
    }

    fn field(&mut self, path: String, source: ConfigReadbackSource, error: Option<String>) {
        self.fields.push(ConfigReadbackField {
            path,
            source,
            error,
        });
    }

    fn note<T>(&mut self, path: String, addr: u16, known: Known<T>) {
        if known.outdated {
            self.outdated.push((addr, path.clone()));
        }
        self.field(path, known.source, known.error);
    }

    /// What the device reports differently or couldn't be read.
    pub fn differences(&self) -> Vec<String> {
        let failed = self.fields.iter().filter_map(|field| {
            let error = field.error.as_ref()?;
            Some(format!("{}: {error}", field.path))
        });
        let outdated = self.outdated.iter().map(|(_, path)| path.clone());
        outdated.chain(failed).collect()
    }

    /// Add how each setting is known to `report`.
    pub fn report_to(&mut self, report: &mut ConfigReadback) {
        for field in self.fields.drain(..) {
            report.record(field.path, field.source, field.error);
        }
    }
}

fn number(profile: &DeviceProfile, word: u32) -> f32 {
    dialect::decode_value(&word.to_le_bytes(), &profile.dialect)
}

fn is_fixed_point(profile: &DeviceProfile) -> bool {
    profile.dialect.value_format == ValueFormat::FixedPoint
}

fn same_coefficients(known: [f32; 5], reported: [f32; 5]) -> bool {
    let mut pairs = known.iter().zip(reported);
    pairs.all(|(known, reported)| (known - reported).abs() <= 1e-6)
}

fn reported_filter(
    profile: &DeviceProfile,
    answers: &Answers,
    addr: u16,
) -> Result<Option<[f32; 5]>, String> {
    let mut coeffs = [0.0; BIQUAD_WORDS as usize];
    for (addr, value) in (addr..).zip(&mut coeffs) {
        let Some(word) = answers.word(addr)? else {
            return Ok(None);
        };
        *value = number(profile, word);
    }
    if coeffs.iter().any(|value| !value.is_finite()) {
        return Err("the device reports coefficients that are not numbers".into());
    }
    Ok((coeffs != [0.0; 5]).then_some(coeffs))
}

/// Gains in dB and delays in samples, whatever the device's format.
fn reported_scalar(
    profile: &DeviceProfile,
    kind: Kind,
    word: Result<Option<u32>, String>,
) -> Result<Option<u32>, String> {
    let Some(word) = word? else {
        return Ok(None);
    };
    if is_fixed_point(profile) {
        return Ok(Some(match kind {
            Kind::Delay => word.swap_bytes(),
            _ => (20.0 * number(profile, word).max(1e-10).log10()).to_bits(),
        }));
    }
    let value = f32::from_bits(word);
    match kind {
        Kind::Delay => Ok(Some(word)),
        Kind::CompressorValue if value == 0.0 => Ok(None),
        _ if value.abs() <= LARGEST_SENSIBLE_VALUE => Ok(Some(word)),
        _ => Err(format!("the device reports 0x{word:08x}")),
    }
}

/// The word a float32 model holds for the switch, whatever the device's format,
/// except that a route of a fixed-point model is 1 or 0.
fn reported_selector(
    profile: &DeviceProfile,
    kind: Kind,
    word: Result<Option<u32>, String>,
) -> Result<Option<u16>, String> {
    let Some(word) = word? else {
        return Ok(None);
    };
    if is_fixed_point(profile) {
        return Ok(Some(match kind {
            Kind::Mute => 1 + u16::from(word != 0),
            Kind::Bypass => 2 + u16::from(word != 0),
            Kind::Polarity => u16::from(number(profile, word) < 0.0),
            Kind::FirLength { .. } => word.swap_bytes() as u16,
            _ => u16::from(word != 0),
        }));
    }
    match kind {
        Kind::Mute if matches!(word, 1 | 2) => Ok(Some(word as u16)),
        Kind::Bypass if matches!(word, 1..=3) => Ok(Some(if word == 2 { 2 } else { 3 })),
        Kind::Route if word == 2 => Ok(Some(2)),
        Kind::Polarity if word <= 1 => Ok(Some(word as u16)),
        Kind::FirLength { longest } if (1..=u32::from(longest)).contains(&word) => {
            Ok(Some(word as u16))
        }
        Kind::Polarity | Kind::FirLength { .. } if word != 0 => {
            Err(format!("the device reports {word}"))
        }
        _ => Ok(None),
    }
}

fn row(
    contents: &PresetShadowState,
    on: u16,
    matrix: RoutingMatrix,
    input: u8,
) -> impl Iterator<Item = RoutingConfig> {
    matrix
        .from_input(input)
        .map(move |(output, route)| RoutingConfig {
            output,
            enabled: contents.selector.get(&route.status) == Some(&on),
            gain_db: route.gain.map(|addr| level(contents, addr).unwrap_or(0.0)),
            polarity_inverted: route
                .polarity
                .and_then(|addr| Some(*contents.selector.get(&addr)? != 0)),
        })
}

fn level(contents: &PresetShadowState, addr: u16) -> Option<f32> {
    contents.scalar.get(&addr).copied().map(f32::from_bits)
}

/// The word of a route that is on.
fn route_on(profile: &DeviceProfile) -> u16 {
    if is_fixed_point(profile) { 1 } else { 2 }
}

/// Gain in dB and mute of a channel, as far as they are known.
pub type Level = (Option<f32>, Option<bool>);

/// The levels of the inputs that have one, and of the outputs.
pub fn channel_levels(
    profile: &DeviceProfile,
    contents: &PresetShadowState,
) -> (Vec<Level>, Vec<Level>) {
    let Some(table) = profile.dsp_table else {
        return Default::default();
    };
    let known = |(mute, gain): (u16, u16)| {
        let mute = contents.selector.get(&mute).map(|&word| word == 1);
        (level(contents, gain), mute)
    };
    let inputs = (0..table.inputs.len()).filter_map(|index| table.input_level(index));
    let outputs = table
        .outputs
        .iter()
        .map(|output| (output.mute, output.gain));
    (inputs.map(known).collect(), outputs.map(known).collect())
}

/// `contents` as the inputs and outputs of `/config`. Values it lacks are left
/// out where the JSON allows that, and otherwise 0, off and not bypassed.
pub fn config_channels(
    profile: &DeviceProfile,
    contents: &PresetShadowState,
) -> (Vec<InputChannelConfig>, Vec<OutputChannelConfig>) {
    let Some(table) = profile.dsp_table else {
        return Default::default();
    };
    let on = route_on(profile);
    let switch = |addr: u16| contents.selector.get(&addr).copied();
    let value = |addr: u16| level(contents, addr).unwrap_or(0.0);
    let filter = |addr: u16| match contents.peq.get(&addr) {
        Some(filter) => (BiquadCoeffs::from_array(&filter.coeffs), filter.bypass),
        None => (BiquadCoeffs::from_array(&biquad::BYPASS), false),
    };
    let peq = |bands: &[PeqBand]| -> Vec<PeqBandConfig> {
        let bands = bands.iter().enumerate();
        bands
            .map(|(index, band)| {
                let (coeff, bypass) = filter(band.addr);
                PeqBandConfig {
                    index: index as u8,
                    coeff,
                    bypass,
                }
            })
            .collect()
    };
    let inputs = table.inputs.iter().enumerate();
    let inputs = inputs.map(|(index, input)| InputChannelConfig {
        index: index as u8,
        gain: input.gain.and_then(|addr| level(contents, addr)),
        mute: input.mute.and_then(switch).map(|word| word == 1),
        peq: peq(input.peq),
        routing: row(contents, on, table.routing, index as u8).collect(),
    });
    let outputs = table.outputs.iter().enumerate();
    let outputs = outputs.map(|(index, output)| OutputChannelConfig {
        index: index as u8,
        gain: value(output.gain),
        mute: switch(output.mute) == Some(1),
        delay: output.delay.map_or(0.0, |addr| {
            let samples = contents.scalar.get(&addr).copied().unwrap_or(0);
            samples as f32 * 1000.0 / profile.sample_rate as f32
        }),
        invert: output.polarity.and_then(switch).map(|word| word != 0),
        peq: peq(output.peq),
        crossover: (0u8..)
            .zip(output.crossover)
            .map(|(index, group)| CrossoverGroupConfig {
                index,
                filters: (0u8..)
                    .zip(group.biquads())
                    .map(|(index, addr)| IndexedBiquadConfig {
                        index,
                        coeff: filter(addr).0,
                    })
                    .collect(),
                bypass: filter(group.addr).1,
            })
            .collect(),
        fir: output.fir.map(|fir| FirConfig {
            bypass: switch(fir.bypass) == Some(3),
            active_taps: switch(fir.taps_count).unwrap_or(0),
        }),
        compressor: output.compressor.map(|compressor| CompressorConfig {
            bypass: switch(compressor.bypass) == Some(3),
            threshold: value(compressor.threshold),
            gain: value(compressor.gain),
            ratio: value(compressor.ratio),
            knee: value(compressor.knee),
            attack: value(compressor.attack),
            release: value(compressor.release),
        }),
    });
    (inputs.collect(), outputs.collect())
}

/// What the input `index` adds to the bass sum, from `contents`.
pub fn bm_channel(
    profile: &DeviceProfile,
    contents: &PresetShadowState,
    index: u8,
) -> Option<BmChannelConfig> {
    let input = profile.dsp_table?.inputs.get(usize::from(index))?;
    Some(BmChannelConfig {
        index,
        muted: contents.selector.get(&input.mute?) == Some(&1),
        gain_db: level(contents, input.gain?).unwrap_or(0.0),
    })
}

/// One row of a bass management matrix, from `contents`.
pub fn bm_row(
    profile: &DeviceProfile,
    contents: &PresetShadowState,
    mixer: BmMixer,
    index: u8,
) -> Vec<BmMixerCellConfig> {
    let Some(matrix) = profile.dsp_table.and_then(|table| table.bm_mixer(mixer)) else {
        return Vec::new();
    };
    row(contents, route_on(profile), matrix, index)
        .map(|route| BmMixerCellConfig {
            row: index,
            col: route.output,
            enabled: route.enabled,
            gain_db: route.gain_db.unwrap_or(0.0),
            polarity_inverted: route.polarity_inverted.unwrap_or(false),
        })
        .collect()
}

/// The bass management in `contents`, or `None` if the model has none.
pub fn bass_management(
    profile: &DeviceProfile,
    contents: &PresetShadowState,
) -> Option<BmStateConfig> {
    let table = profile.dsp_table?;
    let output_mixer = table.output_mixer?;
    let rows = |mixer, count| {
        (0..count)
            .flat_map(|index| bm_row(profile, contents, mixer, index))
            .collect()
    };
    Some(BmStateConfig {
        channels: (0..table.inputs.len() as u8)
            .filter_map(|index| bm_channel(profile, contents, index))
            .collect(),
        mixer: rows(BmMixer::Bass, table.routing.inputs()),
        rows: table.routing.inputs(),
        cols: table.routing.outputs(),
        output_mixer: rows(BmMixer::Output, output_mixer.inputs()),
        readback: None,
    })
}
