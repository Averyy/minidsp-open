//! DSP address tables for all device structures.
//!
//! All addresses from the DSP_default_parameters.xml files in MiniDSP Device Console 1.2.3 (macOS bundle).
//! Each address is a u16 index into DSP memory (4 bytes per index, float32 LE for new dialect).

/// PEQ band addresses (5 contiguous addresses per band: b0, b1, b2, a1, a2).
#[derive(Debug, Clone, Copy)]
pub struct PeqBand {
    /// Base address of the 5 biquad coefficients.
    pub addr: u16,
}

impl PeqBand {
    pub const fn new(addr: u16) -> Self {
        Self { addr }
    }
}

pub const BIQUAD_WORDS: u16 = 5;

/// A low pass or high pass of an output: biquads in a row with one bypass
/// switch, that of the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrossoverGroup {
    pub addr: u16,
    pub filters: u8,
}

impl CrossoverGroup {
    /// Where each of its biquads starts.
    pub fn biquads(self) -> impl Iterator<Item = u16> {
        (0..self.filters).map(move |index| self.addr + u16::from(index) * BIQUAD_WORDS)
    }
}

const fn group(addr: u16) -> CrossoverGroup {
    CrossoverGroup { addr, filters: 4 }
}

/// Compressor addresses.
#[derive(Debug, Clone, Copy)]
pub struct Compressor {
    pub bypass: u16,
    pub threshold: u16,
    pub gain: u16,
    pub ratio: u16,
    pub knee: u16,
    pub attack: u16,
    pub release: u16,
}

impl Compressor {
    /// The addresses of its float values, without the bypass switch.
    pub const fn values(&self) -> [u16; 6] {
        [
            self.threshold,
            self.gain,
            self.ratio,
            self.knee,
            self.attack,
            self.release,
        ]
    }
}

/// FIR filter addresses.
#[derive(Debug, Clone, Copy)]
pub struct FirFilter {
    pub index: u8,
    pub bypass: u16,
    pub taps_count: u16,
    pub data_start: u16,
    pub max_taps: u16,
}

/// Output channel definition with all DSP parameter addresses.
#[derive(Debug, Clone, Copy)]
pub struct OutputChannel {
    pub mute: u16,
    pub gain: u16,
    pub delay: Option<u16>,
    pub polarity: Option<u16>,
    pub peq: &'static [PeqBand],
    pub fir: Option<FirFilter>,
    /// Numbered as in minidsp-rs: 0 low pass, 1 high pass. With bass management
    /// 2 and 3 are the ones of that.
    pub crossover: &'static [CrossoverGroup],
    pub compressor: Option<Compressor>,
}

/// Input channel definition.
#[derive(Debug, Clone, Copy)]
pub struct InputChannel {
    pub mute: Option<u16>,
    pub gain: Option<u16>,
    pub polarity: Option<u16>,
    pub peq: &'static [PeqBand],
    pub fir: Option<FirFilter>,
}

/// An input with nothing of its own to set: only its routes.
const ROUTED_INPUT: InputChannel = InputChannel {
    mute: None,
    gain: None,
    polarity: None,
    peq: &[],
    fir: None,
};

/// The addresses of one input→output route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub status: u16,
    pub gain: Option<u16>,
    pub polarity: Option<u16>,
}

/// Input→output routes.
#[derive(Debug, Clone, Copy)]
pub enum RoutingMatrix {
    /// A block of status words, one of gains and maybe one of polarities, each
    /// input by input.
    Mixer {
        status_base: u16,
        gain_base: u16,
        polarity_base: Option<u16>,
        inputs: u8,
        outputs: u8,
    },
    /// A switch per route and no gain: for each output, one address per input.
    Switches(&'static [&'static [u16]]),
}

impl RoutingMatrix {
    pub fn inputs(&self) -> u8 {
        match self {
            Self::Mixer { inputs, .. } => *inputs,
            Self::Switches(outputs) => outputs.first().map_or(0, |inputs| inputs.len() as u8),
        }
    }

    pub fn outputs(&self) -> u8 {
        match self {
            Self::Mixer { outputs, .. } => *outputs,
            Self::Switches(outputs) => outputs.len() as u8,
        }
    }

    pub fn route(&self, input: u8, output: u8) -> Option<Route> {
        match *self {
            Self::Mixer {
                status_base,
                gain_base,
                polarity_base,
                inputs,
                outputs,
            } => (input < inputs && output < outputs).then(|| {
                let cell = u16::from(input) * u16::from(outputs) + u16::from(output);
                Route {
                    status: status_base + cell,
                    gain: Some(gain_base + cell),
                    polarity: polarity_base.map(|base| base + cell),
                }
            }),
            Self::Switches(outputs) => {
                let inputs = outputs.get(usize::from(output))?;
                inputs.get(usize::from(input)).map(|&status| Route {
                    status,
                    gain: None,
                    polarity: None,
                })
            }
        }
    }

    /// The routes of one input, with the output each leads to.
    pub fn from_input(self, input: u8) -> impl Iterator<Item = (u8, Route)> {
        (0..self.outputs()).filter_map(move |output| Some((output, self.route(input, output)?)))
    }

    /// Every route with its input and output, input by input.
    pub fn routes(self) -> impl Iterator<Item = (u8, u8, Route)> {
        (0..self.inputs()).flat_map(move |input| {
            self.from_input(input)
                .map(move |(output, route)| (input, output, route))
        })
    }
}

/// Meter addresses.
#[derive(Debug, Clone)]
pub struct Meters {
    pub input: &'static [u16],
    pub output: &'static [u16],
}

/// The two matrices of a model with bass management.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BmMixer {
    /// The one in front of Dirac Live, [`DspTable::routing`].
    Bass,
    /// The one behind it, [`DspTable::output_mixer`].
    Output,
}

/// Per-family delay range in milliseconds, from the `<range>` and `<step>` of
/// `protocol/assets/audio_firmware/{family}/DSP_default_parameters.xml`. Longer
/// delays are refused. See `docs/ref-address-tables.md`.
#[derive(Debug, Clone, Copy)]
pub struct DelayRange {
    /// Minimum delay in milliseconds (always 0 for shipped families).
    pub min_ms: f32,
    /// Maximum delay in milliseconds, inclusive.
    pub max_ms: f32,
    /// Quantization step in milliseconds (hardware snaps to integer multiples).
    pub step_ms: f32,
}

impl DelayRange {
    /// Conservative fallback used for tables without explicit XML-derived
    /// values. 30 ms / step 0.02 is the tightest of the seven modern families
    /// and matches the official 48 kHz Dirac family ranges.
    pub const fn fallback() -> Self {
        Self {
            min_ms: 0.0,
            max_ms: 30.0,
            step_ms: 0.02,
        }
    }

    /// Clamp `value_ms` into `[min_ms, max_ms]`.
    ///
    /// NaN is treated as the minimum (refuse to propagate garbage). `+∞` and
    /// `-∞` saturate to max and min respectively — this matches the C-level
    /// clamp semantics of `f32::clamp`, which would also saturate, but we
    /// handle it explicitly so NaN can't slip through as a payload.
    pub fn clamp(&self, value_ms: f32) -> f32 {
        if value_ms.is_nan() {
            return self.min_ms;
        }
        value_ms.clamp(self.min_ms, self.max_ms)
    }
}

/// Complete DSP address table for a device structure.
#[derive(Debug, Clone)]
pub struct DspTable {
    pub inputs: &'static [InputChannel],
    pub outputs: &'static [OutputChannel],
    /// Input to output. Flex HT, Flex HTx and DDRC-88BM have a second matrix;
    /// there this is the one of the bass management, as in minidsp-rs. It has
    /// one row more than there are inputs: the sum of the bass and the LFE
    /// channel. The inputs' gain and mute are what each adds to that sum.
    pub routing: RoutingMatrix,
    /// The matrix behind the bass management and Dirac Live, to the outputs.
    pub output_mixer: Option<RoutingMatrix>,
    pub meters: &'static Meters,
    pub delay_range: DelayRange,
}

impl DspTable {
    /// Every FIR filter, the inputs' first.
    pub fn firs(&self) -> impl Iterator<Item = FirFilter> {
        let inputs = self.inputs.iter().filter_map(|input| input.fir);
        inputs.chain(self.outputs.iter().filter_map(|output| output.fir))
    }

    /// Whether `addr` holds a coefficient of a FIR filter.
    pub fn is_fir_coefficient(&self, addr: u16) -> bool {
        self.firs().any(|fir| {
            let offset = addr.checked_sub(fir.data_start);
            offset.is_some_and(|offset| offset < fir.max_taps)
        })
    }

    /// The mute and gain of an input. With bass management they aren't its
    /// level but what it adds to the bass sum, so there it has none.
    pub fn input_level(&self, index: usize) -> Option<(u16, u16)> {
        let input = self.inputs.get(index)?;
        let level = input.mute.zip(input.gain);
        level.filter(|_| self.output_mixer.is_none())
    }

    /// Whether `addr` holds the gain of a channel or a route.
    pub fn is_gain(&self, addr: u16) -> bool {
        self.inputs.iter().any(|input| input.gain == Some(addr))
            || self.outputs.iter().any(|output| output.gain == addr)
            || self.routes().any(|route| route.gain == Some(addr))
    }

    pub fn bm_mixer(&self, mixer: BmMixer) -> Option<RoutingMatrix> {
        let output_mixer = self.output_mixer?;
        Some(match mixer {
            BmMixer::Bass => self.routing,
            BmMixer::Output => output_mixer,
        })
    }

    /// Where every biquad starts: PEQ bands and crossover filters.
    pub fn biquads(&self) -> impl Iterator<Item = u16> {
        let peq = self.inputs.iter().flat_map(|input| input.peq);
        let peq = peq.chain(self.outputs.iter().flat_map(|output| output.peq));
        let groups = self.outputs.iter().flat_map(|output| output.crossover);
        peq.map(|band| band.addr)
            .chain(groups.flat_map(|group| group.biquads()))
    }

    /// The routes of both matrices.
    pub fn routes(&self) -> impl Iterator<Item = Route> {
        let matrices = std::iter::once(self.routing).chain(self.output_mixer);
        matrices.flat_map(|matrix| matrix.routes().map(|(_, _, route)| route))
    }

    /// Whether `addr` holds a gain, a delay or a float value of a compressor,
    /// and not a switch.
    pub fn is_scalar(&self, addr: u16) -> bool {
        self.is_gain(addr)
            || self.outputs.iter().any(|output| output.delay == Some(addr))
            || self.compressor_at(addr).is_some()
    }

    /// The compressor that has one of its float values at `addr`.
    pub fn compressor_at(&self, addr: u16) -> Option<Compressor> {
        self.outputs
            .iter()
            .filter_map(|output| output.compressor)
            .find(|compressor| compressor.values().contains(&addr))
    }
}

// ========================================================================
// DSP 100 — 2x4 HD / Flex (2 in / 4 out, 96kHz, FIR on output)
// ========================================================================

static DSP100_INPUT_PEQ_0: [PeqBand; 10] = peq_bands(8280);
static DSP100_INPUT_PEQ_1: [PeqBand; 10] = peq_bands(8330);

static DSP100_INPUT_0: InputChannel = InputChannel {
    mute: Some(0),
    gain: Some(26),
    polarity: None,
    peq: &DSP100_INPUT_PEQ_0,
    fir: None,
};

static DSP100_INPUT_1: InputChannel = InputChannel {
    mute: Some(1),
    gain: Some(27),
    polarity: None,
    peq: &DSP100_INPUT_PEQ_1,
    fir: None,
};

static DSP100_INPUTS: [InputChannel; 2] = [DSP100_INPUT_0, DSP100_INPUT_1];

// DSP 100 is defined in Device Console XML / upstream minidsp-rs with the
// compact register map below, not the older 4xxx/6xxx/8xxx synthetic table.
static DSP100_OUT0_PEQ: [PeqBand; 10] = peq_bands(8380);
static DSP100_OUT1_PEQ: [PeqBand; 10] = peq_bands(8430);
static DSP100_OUT2_PEQ: [PeqBand; 10] = peq_bands(8480);
static DSP100_OUT3_PEQ: [PeqBand; 10] = peq_bands(8530);

static DSP100_OUTPUTS: [OutputChannel; 4] = [
    OutputChannel {
        mute: 2,
        gain: 28,
        delay: Some(64),
        polarity: Some(80),
        peq: &DSP100_OUT0_PEQ,
        fir: Some(FirFilter {
            index: 0,
            bypass: 14,
            taps_count: 84,
            data_start: 85,
            max_taps: 2048,
        }),
        crossover: &[group(8580), group(8600)],
        compressor: Some(Compressor {
            bypass: 22,
            threshold: 40,
            gain: 41,
            ratio: 42,
            knee: 43,
            attack: 44,
            release: 45,
        }),
    },
    OutputChannel {
        mute: 3,
        gain: 29,
        delay: Some(65),
        polarity: Some(81),
        peq: &DSP100_OUT1_PEQ,
        fir: Some(FirFilter {
            index: 1,
            bypass: 15,
            taps_count: 2133,
            data_start: 2134,
            max_taps: 2048,
        }),
        crossover: &[group(8620), group(8640)],
        compressor: Some(Compressor {
            bypass: 23,
            threshold: 46,
            gain: 47,
            ratio: 48,
            knee: 49,
            attack: 50,
            release: 51,
        }),
    },
    OutputChannel {
        mute: 4,
        gain: 30,
        delay: Some(66),
        polarity: Some(82),
        peq: &DSP100_OUT2_PEQ,
        fir: Some(FirFilter {
            index: 2,
            bypass: 16,
            taps_count: 4182,
            data_start: 4183,
            max_taps: 2048,
        }),
        crossover: &[group(8660), group(8680)],
        compressor: Some(Compressor {
            bypass: 24,
            threshold: 52,
            gain: 53,
            ratio: 54,
            knee: 55,
            attack: 56,
            release: 57,
        }),
    },
    OutputChannel {
        mute: 5,
        gain: 31,
        delay: Some(67),
        polarity: Some(83),
        peq: &DSP100_OUT3_PEQ,
        fir: Some(FirFilter {
            index: 3,
            bypass: 17,
            taps_count: 6231,
            data_start: 6232,
            max_taps: 2048,
        }),
        crossover: &[group(8700), group(8720)],
        compressor: Some(Compressor {
            bypass: 25,
            threshold: 58,
            gain: 59,
            ratio: 60,
            knee: 61,
            attack: 62,
            release: 63,
        }),
    },
];

static DSP100_METERS: Meters = Meters {
    input: &[68, 69],
    output: &[74, 75, 76, 77],
};

pub static DSP_100: DspTable = DspTable {
    inputs: &DSP100_INPUTS,
    outputs: &DSP100_OUTPUTS,
    routing: RoutingMatrix::Mixer {
        status_base: 6,
        gain_base: 32,
        polarity_base: None,
        inputs: 2,
        outputs: 4,
    },
    meters: &DSP100_METERS,
    output_mixer: None,
    // 2x4 HD / Flex @ 96 kHz: 0 .. 80 ms step 0.01 (official DSP_default_parameters.xml).
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 80.0,
        step_ms: 0.01,
    },
};

// ========================================================================
// DSP 99 — 2x4 HD / Flex converted to 48 kHz by Device Console
// Differs from DSP 100 only in the rate, and so in the longest delay.
// ========================================================================

pub static DSP_99: DspTable = DspTable {
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 160.0,
        step_ms: 0.01,
    },
    ..DSP_100
};

// ========================================================================
// DSP 101 — DDRC-24 / Flex DL (2 in / 4 out, 48kHz, Dirac)
// Shares output layout with DSP 100 but different base addresses.
// ========================================================================

static DSP101_OUT0_PEQ: [PeqBand; 10] = peq_bands(46);
static DSP101_OUT1_PEQ: [PeqBand; 10] = peq_bands(150);
static DSP101_OUT2_PEQ: [PeqBand; 10] = peq_bands(254);
static DSP101_OUT3_PEQ: [PeqBand; 10] = peq_bands(358);

static DSP101_OUTPUTS: [OutputChannel; 4] = [
    OutputChannel {
        mute: 32,
        gain: 34,
        delay: Some(41),
        polarity: Some(45),
        peq: &DSP101_OUT0_PEQ,
        fir: None,
        crossover: &[group(96), group(116)],
        compressor: Some(Compressor {
            bypass: 33,
            threshold: 35,
            gain: 36,
            ratio: 37,
            knee: 38,
            attack: 39,
            release: 40,
        }),
    },
    OutputChannel {
        mute: 136,
        gain: 138,
        delay: Some(145),
        polarity: Some(149),
        peq: &DSP101_OUT1_PEQ,
        fir: None,
        crossover: &[group(200), group(220)],
        compressor: Some(Compressor {
            bypass: 137,
            threshold: 139,
            gain: 140,
            ratio: 141,
            knee: 142,
            attack: 143,
            release: 144,
        }),
    },
    OutputChannel {
        mute: 240,
        gain: 242,
        delay: Some(249),
        polarity: Some(253),
        peq: &DSP101_OUT2_PEQ,
        fir: None,
        crossover: &[group(304), group(324)],
        compressor: Some(Compressor {
            bypass: 241,
            threshold: 243,
            gain: 244,
            ratio: 245,
            knee: 246,
            attack: 247,
            release: 248,
        }),
    },
    OutputChannel {
        mute: 344,
        gain: 346,
        delay: Some(353),
        polarity: Some(357),
        peq: &DSP101_OUT3_PEQ,
        fir: None,
        crossover: &[group(408), group(428)],
        compressor: Some(Compressor {
            bypass: 345,
            threshold: 347,
            gain: 348,
            ratio: 349,
            knee: 350,
            attack: 351,
            release: 352,
        }),
    },
];

static DSP101_METERS: Meters = Meters {
    input: &[16, 17],
    output: &[28, 29, 30, 31],
};

pub static DSP_101: DspTable = DspTable {
    inputs: &[ROUTED_INPUT; 2], // No input PEQ on DSP 101
    outputs: &DSP101_OUTPUTS,
    routing: RoutingMatrix::Mixer {
        status_base: 0,
        gain_base: 8,
        polarity_base: None,
        inputs: 2,
        outputs: 4,
    },
    meters: &DSP101_METERS,
    output_mixer: None,
    // DDRC-24 / Flex DL @ 48 kHz: 0 .. 30 ms step 0.02.
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 30.0,
        step_ms: 0.02,
    },
};

// ========================================================================
// DSP 105 — SHD / SHD Studio / SHD Power (2 in / 4 out, 96kHz, Dirac)
// Same output layout as DSP 101.
// ========================================================================

pub static DSP_105: DspTable = DspTable {
    inputs: &[ROUTED_INPUT; 2], // No input PEQ on SHD (Dirac handles input)
    outputs: &DSP101_OUTPUTS,   // Same output addresses as DSP 101
    routing: RoutingMatrix::Mixer {
        status_base: 0,
        gain_base: 8,
        polarity_base: None,
        inputs: 2,
        outputs: 4,
    },
    meters: &DSP101_METERS,
    output_mixer: None,
    // SHD / SHD Studio / SHD Power @ 96 kHz: 0 .. 30 ms step 0.01.
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 30.0,
        step_ms: 0.01,
    },
};

// ========================================================================
// DSP 110 — Flex Eight (2 in / 8 out, 96kHz, FIR on input)
// ========================================================================

static DSP110_INPUT_PEQ_0: [PeqBand; 10] = peq_bands(2120);
static DSP110_INPUT_PEQ_1: [PeqBand; 10] = peq_bands(4224);

static DSP110_INPUTS: [InputChannel; 2] = [
    InputChannel {
        mute: Some(66),
        gain: Some(68),
        polarity: Some(70),
        peq: &DSP110_INPUT_PEQ_0,
        fir: Some(FirFilter {
            index: 0,
            bypass: 67,
            taps_count: 71,
            data_start: 72,
            max_taps: 2048,
        }),
    },
    InputChannel {
        mute: Some(2170),
        gain: Some(2172),
        polarity: Some(2174),
        peq: &DSP110_INPUT_PEQ_1,
        fir: Some(FirFilter {
            index: 1,
            bypass: 2171,
            taps_count: 2175,
            data_start: 2176,
            max_taps: 2048,
        }),
    },
];

// Output channels stride 103, starting at 4274
macro_rules! dsp110_output {
    ($base:expr, $peq:expr) => {
        OutputChannel {
            mute: $base,
            gain: $base + 2,
            delay: Some($base + 9),
            polarity: Some($base + 12),
            peq: $peq,
            fir: None,
            crossover: &[group($base + 63), group($base + 83)],
            compressor: Some(Compressor {
                bypass: $base + 1,
                threshold: $base + 3,
                gain: $base + 4,
                ratio: $base + 5,
                knee: $base + 6,
                attack: $base + 7,
                release: $base + 8,
            }),
        }
    };
}

static DSP110_OUT_PEQ: [[PeqBand; 10]; 8] = [
    peq_bands(4287),
    peq_bands(4390),
    peq_bands(4493),
    peq_bands(4596),
    peq_bands(4699),
    peq_bands(4802),
    peq_bands(4905),
    peq_bands(5008),
];

static DSP110_OUTPUTS: [OutputChannel; 8] = [
    dsp110_output!(4274, &DSP110_OUT_PEQ[0]),
    dsp110_output!(4377, &DSP110_OUT_PEQ[1]),
    dsp110_output!(4480, &DSP110_OUT_PEQ[2]),
    dsp110_output!(4583, &DSP110_OUT_PEQ[3]),
    dsp110_output!(4686, &DSP110_OUT_PEQ[4]),
    dsp110_output!(4789, &DSP110_OUT_PEQ[5]),
    dsp110_output!(4892, &DSP110_OUT_PEQ[6]),
    dsp110_output!(4995, &DSP110_OUT_PEQ[7]),
];

static DSP110_METERS: Meters = Meters {
    input: &[48, 49],
    output: &[58, 59, 60, 61, 62, 63, 64, 65],
};

pub static DSP_110: DspTable = DspTable {
    inputs: &DSP110_INPUTS,
    outputs: &DSP110_OUTPUTS,
    routing: RoutingMatrix::Mixer {
        status_base: 0,
        gain_base: 16,
        polarity_base: Some(32),
        inputs: 2,
        outputs: 8,
    },
    meters: &DSP110_METERS,
    output_mixer: None,
    // Flex Eight @ 96 kHz: 0 .. 60 ms step 0.01.
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 60.0,
        step_ms: 0.01,
    },
};

// ========================================================================
// DSP 111 — Flex Eight DL (2 in / 8 out, 48kHz, Dirac)
// ========================================================================

// Output stride 104
macro_rules! dsp111_output {
    ($base:expr, $peq:expr) => {
        OutputChannel {
            mute: $base,
            gain: $base + 2,
            delay: Some($base + 9),
            polarity: Some($base + 13),
            peq: $peq,
            fir: None,
            crossover: &[group($base + 64), group($base + 84)],
            compressor: Some(Compressor {
                bypass: $base + 1,
                threshold: $base + 3,
                gain: $base + 4,
                ratio: $base + 5,
                knee: $base + 6,
                attack: $base + 7,
                release: $base + 8,
            }),
        }
    };
}

static DSP111_OUT_PEQ: [[PeqBand; 10]; 8] = [
    peq_bands(74),
    peq_bands(178),
    peq_bands(282),
    peq_bands(386),
    peq_bands(490),
    peq_bands(594),
    peq_bands(698),
    peq_bands(802),
];

static DSP111_OUTPUTS: [OutputChannel; 8] = [
    dsp111_output!(60, &DSP111_OUT_PEQ[0]),
    dsp111_output!(164, &DSP111_OUT_PEQ[1]),
    dsp111_output!(268, &DSP111_OUT_PEQ[2]),
    dsp111_output!(372, &DSP111_OUT_PEQ[3]),
    dsp111_output!(476, &DSP111_OUT_PEQ[4]),
    dsp111_output!(580, &DSP111_OUT_PEQ[5]),
    dsp111_output!(684, &DSP111_OUT_PEQ[6]),
    dsp111_output!(788, &DSP111_OUT_PEQ[7]),
];

static DSP111_METERS: Meters = Meters {
    input: &[32, 33],
    output: &[52, 53, 54, 55, 56, 57, 58, 59],
};

pub static DSP_111: DspTable = DspTable {
    inputs: &[ROUTED_INPUT; 2], // No input PEQ on DL variant
    outputs: &DSP111_OUTPUTS,
    routing: RoutingMatrix::Mixer {
        status_base: 0,
        gain_base: 16,
        polarity_base: None,
        inputs: 2,
        outputs: 8,
    },
    meters: &DSP111_METERS,
    output_mixer: None,
    // Flex Eight DL @ 48 kHz: 0 .. 30 ms step 0.02.
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 30.0,
        step_ms: 0.02,
    },
};

// ========================================================================
// DSP 113 — Flex HT/HTx old FW (8 in / 8 out, 48kHz, bass mgmt, Dirac capable)
// ========================================================================

// Output stride 104, starting at 824
macro_rules! dsp113_output {
    ($base:expr, $peq:expr, $bass:expr) => {
        OutputChannel {
            mute: $base,
            gain: $base + 2,
            delay: Some($base + 9),
            polarity: Some($base + 13),
            peq: $peq,
            fir: None,
            crossover: &[
                group($base + 64),
                group($base + 84),
                group($bass),
                group($bass + 20),
            ],
            compressor: Some(Compressor {
                bypass: $base + 1,
                threshold: $base + 3,
                gain: $base + 4,
                ratio: $base + 5,
                knee: $base + 6,
                attack: $base + 7,
                release: $base + 8,
            }),
        }
    };
}

static DSP113_OUT_PEQ: [[PeqBand; 10]; 8] = [
    peq_bands(838),
    peq_bands(942),
    peq_bands(1046),
    peq_bands(1150),
    peq_bands(1254),
    peq_bands(1358),
    peq_bands(1462),
    peq_bands(1566),
];

static DSP113_OUTPUTS: [OutputChannel; 8] = [
    dsp113_output!(824, &DSP113_OUT_PEQ[0], 272),
    dsp113_output!(928, &DSP113_OUT_PEQ[1], 312),
    dsp113_output!(1032, &DSP113_OUT_PEQ[2], 352),
    dsp113_output!(1136, &DSP113_OUT_PEQ[3], 392),
    dsp113_output!(1240, &DSP113_OUT_PEQ[4], 432),
    dsp113_output!(1344, &DSP113_OUT_PEQ[5], 472),
    dsp113_output!(1448, &DSP113_OUT_PEQ[6], 512),
    dsp113_output!(1552, &DSP113_OUT_PEQ[7], 552),
];

const DSP113_BASS_MATRIX: RoutingMatrix = RoutingMatrix::Mixer {
    status_base: 56,
    gain_base: 128,
    polarity_base: Some(200),
    inputs: 9,
    outputs: 8,
};

const DSP113_OUTPUT_MIXER: RoutingMatrix = RoutingMatrix::Mixer {
    status_base: 592,
    gain_base: 656,
    polarity_base: Some(720),
    inputs: 8,
    outputs: 8,
};

static DSP113_METERS: Meters = Meters {
    input: &[784, 785, 786, 787, 788, 789, 790, 791],
    output: &[816, 817, 818, 819, 820, 821, 822, 823],
};

const fn dsp113_input(index: u16, peq: &'static [PeqBand]) -> InputChannel {
    InputChannel {
        mute: Some(40 + index),
        gain: Some(48 + index),
        polarity: None,
        peq,
        fir: None,
    }
}

static DSP113_INPUTS: [InputChannel; 8] = [
    dsp113_input(0, &[]),
    dsp113_input(1, &[]),
    dsp113_input(2, &[]),
    dsp113_input(3, &[]),
    dsp113_input(4, &[]),
    dsp113_input(5, &[]),
    dsp113_input(6, &[]),
    dsp113_input(7, &[]),
];

pub static DSP_113: DspTable = DspTable {
    inputs: &DSP113_INPUTS, // No input PEQ on old firmware
    outputs: &DSP113_OUTPUTS,
    routing: DSP113_BASS_MATRIX,
    output_mixer: Some(DSP113_OUTPUT_MIXER),
    meters: &DSP113_METERS,
    // Flex HT / HTx old FW @ 48 kHz: 0 .. 30 ms step 0.02.
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 30.0,
        step_ms: 0.02,
    },
};

// ========================================================================
// DSP 115 — Flex HT/HTx new FW (8 in / 8 out, 48kHz, bass mgmt + input PEQ)
// Same output and bass management as DSP 113, plus input PEQ.
// ========================================================================

static DSP115_INPUT_PEQS: [[PeqBand; 10]; 8] = [
    peq_bands(1656),
    peq_bands(1706),
    peq_bands(1756),
    peq_bands(1806),
    peq_bands(1856),
    peq_bands(1906),
    peq_bands(1956),
    peq_bands(2006),
];

static DSP115_INPUTS: [InputChannel; 8] = [
    dsp113_input(0, &DSP115_INPUT_PEQS[0]),
    dsp113_input(1, &DSP115_INPUT_PEQS[1]),
    dsp113_input(2, &DSP115_INPUT_PEQS[2]),
    dsp113_input(3, &DSP115_INPUT_PEQS[3]),
    dsp113_input(4, &DSP115_INPUT_PEQS[4]),
    dsp113_input(5, &DSP115_INPUT_PEQS[5]),
    dsp113_input(6, &DSP115_INPUT_PEQS[6]),
    dsp113_input(7, &DSP115_INPUT_PEQS[7]),
];

pub static DSP_115: DspTable = DspTable {
    inputs: &DSP115_INPUTS,
    outputs: &DSP113_OUTPUTS, // Same output addresses as DSP 113
    routing: DSP113_BASS_MATRIX,
    output_mixer: Some(DSP113_OUTPUT_MIXER),
    meters: &DSP113_METERS,
    // Flex HT / HTx new FW @ 48 kHz: 0 .. 30 ms step 0.02.
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 30.0,
        step_ms: 0.02,
    },
};

// ========================================================================
// Legacy new-dialect families imported from cached SigmaStudio config.xml
// ========================================================================

static LEGACY_MSHARC_IN_PEQ: [[PeqBand; 10]; 4] = [
    peq_bands(16592),
    peq_bands(16642),
    peq_bands(16692),
    peq_bands(16742),
];

static LEGACY_MSHARC_INPUTS: [InputChannel; 4] = [
    InputChannel {
        mute: Some(0),
        gain: Some(68),
        polarity: Some(188),
        peq: &LEGACY_MSHARC_IN_PEQ[0],
        fir: None,
    },
    InputChannel {
        mute: Some(1),
        gain: Some(69),
        polarity: Some(189),
        peq: &LEGACY_MSHARC_IN_PEQ[1],
        fir: None,
    },
    InputChannel {
        mute: Some(2),
        gain: Some(70),
        polarity: Some(190),
        peq: &LEGACY_MSHARC_IN_PEQ[2],
        fir: None,
    },
    InputChannel {
        mute: Some(3),
        gain: Some(71),
        polarity: Some(191),
        peq: &LEGACY_MSHARC_IN_PEQ[3],
        fir: None,
    },
];

static LEGACY_MSHARC_OUT_PEQ: [[PeqBand; 10]; 8] = [
    peq_bands(16792),
    peq_bands(16842),
    peq_bands(16892),
    peq_bands(16942),
    peq_bands(16992),
    peq_bands(17042),
    peq_bands(17092),
    peq_bands(17142),
];

static LEGACY_MSHARC_OUTPUTS: [OutputChannel; 8] = [
    OutputChannel {
        mute: 4,
        gain: 72,
        delay: Some(160),
        polarity: Some(192),
        peq: &LEGACY_MSHARC_OUT_PEQ[0],
        fir: Some(FirFilter {
            index: 0,
            bypass: 44,
            taps_count: 200,
            data_start: 201,
            max_taps: 2048,
        }),
        crossover: &[group(17192), group(17212)],
        compressor: Some(Compressor {
            bypass: 60,
            threshold: 112,
            gain: 113,
            ratio: 114,
            knee: 115,
            attack: 116,
            release: 117,
        }),
    },
    OutputChannel {
        mute: 5,
        gain: 73,
        delay: Some(161),
        polarity: Some(193),
        peq: &LEGACY_MSHARC_OUT_PEQ[1],
        fir: Some(FirFilter {
            index: 1,
            bypass: 45,
            taps_count: 2249,
            data_start: 2250,
            max_taps: 2048,
        }),
        crossover: &[group(17232), group(17252)],
        compressor: Some(Compressor {
            bypass: 61,
            threshold: 118,
            gain: 119,
            ratio: 120,
            knee: 121,
            attack: 122,
            release: 123,
        }),
    },
    OutputChannel {
        mute: 6,
        gain: 74,
        delay: Some(162),
        polarity: Some(194),
        peq: &LEGACY_MSHARC_OUT_PEQ[2],
        fir: Some(FirFilter {
            index: 2,
            bypass: 46,
            taps_count: 4298,
            data_start: 4299,
            max_taps: 2048,
        }),
        crossover: &[group(17272), group(17292)],
        compressor: Some(Compressor {
            bypass: 62,
            threshold: 124,
            gain: 125,
            ratio: 126,
            knee: 127,
            attack: 128,
            release: 129,
        }),
    },
    OutputChannel {
        mute: 7,
        gain: 75,
        delay: Some(163),
        polarity: Some(195),
        peq: &LEGACY_MSHARC_OUT_PEQ[3],
        fir: Some(FirFilter {
            index: 3,
            bypass: 47,
            taps_count: 6347,
            data_start: 6348,
            max_taps: 2048,
        }),
        crossover: &[group(17312), group(17332)],
        compressor: Some(Compressor {
            bypass: 63,
            threshold: 130,
            gain: 131,
            ratio: 132,
            knee: 133,
            attack: 134,
            release: 135,
        }),
    },
    OutputChannel {
        mute: 8,
        gain: 76,
        delay: Some(164),
        polarity: Some(196),
        peq: &LEGACY_MSHARC_OUT_PEQ[4],
        fir: Some(FirFilter {
            index: 4,
            bypass: 48,
            taps_count: 8396,
            data_start: 8397,
            max_taps: 2048,
        }),
        crossover: &[group(17352), group(17372)],
        compressor: Some(Compressor {
            bypass: 64,
            threshold: 136,
            gain: 137,
            ratio: 138,
            knee: 139,
            attack: 140,
            release: 141,
        }),
    },
    OutputChannel {
        mute: 9,
        gain: 77,
        delay: Some(165),
        polarity: Some(197),
        peq: &LEGACY_MSHARC_OUT_PEQ[5],
        fir: Some(FirFilter {
            index: 5,
            bypass: 49,
            taps_count: 10445,
            data_start: 10446,
            max_taps: 2048,
        }),
        crossover: &[group(17392), group(17412)],
        compressor: Some(Compressor {
            bypass: 65,
            threshold: 142,
            gain: 143,
            ratio: 144,
            knee: 145,
            attack: 146,
            release: 147,
        }),
    },
    OutputChannel {
        mute: 10,
        gain: 78,
        delay: Some(166),
        polarity: Some(198),
        peq: &LEGACY_MSHARC_OUT_PEQ[6],
        fir: Some(FirFilter {
            index: 6,
            bypass: 50,
            taps_count: 12494,
            data_start: 12495,
            max_taps: 2048,
        }),
        crossover: &[group(17432), group(17452)],
        compressor: Some(Compressor {
            bypass: 66,
            threshold: 148,
            gain: 149,
            ratio: 150,
            knee: 151,
            attack: 152,
            release: 153,
        }),
    },
    OutputChannel {
        mute: 11,
        gain: 79,
        delay: Some(167),
        polarity: Some(199),
        peq: &LEGACY_MSHARC_OUT_PEQ[7],
        fir: Some(FirFilter {
            index: 7,
            bypass: 51,
            taps_count: 14543,
            data_start: 14544,
            max_taps: 2048,
        }),
        crossover: &[group(17472), group(17492)],
        compressor: Some(Compressor {
            bypass: 67,
            threshold: 154,
            gain: 155,
            ratio: 156,
            knee: 157,
            attack: 158,
            release: 159,
        }),
    },
];

static LEGACY_MSHARC_METERS: Meters = Meters {
    input: &[184, 185, 186, 187],
    output: &[176, 177, 178, 179, 180, 181, 182, 183],
};

pub static LEGACY_MSHARC_4X8: DspTable = DspTable {
    inputs: &LEGACY_MSHARC_INPUTS,
    outputs: &LEGACY_MSHARC_OUTPUTS,
    routing: RoutingMatrix::Mixer {
        status_base: 12,
        gain_base: 80,
        polarity_base: None,
        inputs: 4,
        outputs: 8,
    },
    meters: &LEGACY_MSHARC_METERS,
    output_mixer: None,
    delay_range: DelayRange::fallback(),
};

static LEGACY_DDRC88BM_INPUTS: [InputChannel; 8] = [
    InputChannel {
        mute: Some(0),
        gain: Some(8),
        polarity: None,
        peq: &[],
        fir: None,
    },
    InputChannel {
        mute: Some(1),
        gain: Some(9),
        polarity: None,
        peq: &[],
        fir: None,
    },
    InputChannel {
        mute: Some(2),
        gain: Some(10),
        polarity: None,
        peq: &[],
        fir: None,
    },
    InputChannel {
        mute: Some(3),
        gain: Some(11),
        polarity: None,
        peq: &[],
        fir: None,
    },
    InputChannel {
        mute: Some(4),
        gain: Some(12),
        polarity: None,
        peq: &[],
        fir: None,
    },
    InputChannel {
        mute: Some(5),
        gain: Some(13),
        polarity: None,
        peq: &[],
        fir: None,
    },
    InputChannel {
        mute: Some(6),
        gain: Some(14),
        polarity: None,
        peq: &[],
        fir: None,
    },
    InputChannel {
        mute: Some(7),
        gain: Some(15),
        polarity: None,
        peq: &[],
        fir: None,
    },
];

static LEGACY_DDRC88BM_OUT_PEQ: [[PeqBand; 10]; 8] = [
    peq_bands(486),
    peq_bands(590),
    peq_bands(694),
    peq_bands(798),
    peq_bands(902),
    peq_bands(1006),
    peq_bands(1110),
    peq_bands(1214),
];

/// The bass management of the DDRC-88BM has filters of 24 dB per octave.
const fn bass_group(addr: u16) -> CrossoverGroup {
    CrossoverGroup { addr, filters: 2 }
}

macro_rules! legacy_ddrc88bm_output {
    ($base:expr, $peq:expr, $lpf:expr, $hpf:expr, $bass:expr) => {
        OutputChannel {
            mute: $base,
            gain: $base + 2,
            delay: Some($base + 9),
            polarity: Some($base + 13),
            peq: $peq,
            fir: None,
            crossover: &[
                group($lpf),
                group($hpf),
                bass_group($bass),
                bass_group($bass + 10),
            ],
            compressor: Some(Compressor {
                bypass: $base + 1,
                threshold: $base + 3,
                gain: $base + 4,
                ratio: $base + 5,
                knee: $base + 6,
                attack: $base + 7,
                release: $base + 8,
            }),
        }
    };
}

static LEGACY_DDRC88BM_OUTPUTS: [OutputChannel; 8] = [
    legacy_ddrc88bm_output!(472, &LEGACY_DDRC88BM_OUT_PEQ[0], 536, 556, 160),
    legacy_ddrc88bm_output!(576, &LEGACY_DDRC88BM_OUT_PEQ[1], 640, 660, 180),
    legacy_ddrc88bm_output!(680, &LEGACY_DDRC88BM_OUT_PEQ[2], 744, 764, 200),
    legacy_ddrc88bm_output!(784, &LEGACY_DDRC88BM_OUT_PEQ[3], 848, 868, 220),
    legacy_ddrc88bm_output!(888, &LEGACY_DDRC88BM_OUT_PEQ[4], 952, 972, 240),
    legacy_ddrc88bm_output!(992, &LEGACY_DDRC88BM_OUT_PEQ[5], 1056, 1076, 260),
    legacy_ddrc88bm_output!(1096, &LEGACY_DDRC88BM_OUT_PEQ[6], 1160, 1180, 280),
    legacy_ddrc88bm_output!(1200, &LEGACY_DDRC88BM_OUT_PEQ[7], 1264, 1284, 300),
];

static LEGACY_DDRC88BM_METERS: Meters = Meters {
    input: &[448, 449, 450, 451, 452, 453, 454, 455],
    output: &[464, 465, 466, 467, 468, 469, 470, 471],
};

pub static LEGACY_DDRC_88BM: DspTable = DspTable {
    inputs: &LEGACY_DDRC88BM_INPUTS,
    outputs: &LEGACY_DDRC88BM_OUTPUTS,
    routing: RoutingMatrix::Mixer {
        status_base: 16,
        gain_base: 88,
        polarity_base: None,
        inputs: 9,
        outputs: 8,
    },
    output_mixer: Some(RoutingMatrix::Mixer {
        status_base: 320,
        gain_base: 384,
        polarity_base: None,
        inputs: 8,
        outputs: 8,
    }),
    meters: &LEGACY_DDRC88BM_METERS,
    delay_range: DelayRange::fallback(),
};

static LEGACY_CDSP_8X12_INPUT_PEQ: [[PeqBand; 10]; 8] = [
    peq_bands(324),
    peq_bands(378),
    peq_bands(432),
    peq_bands(486),
    peq_bands(540),
    peq_bands(594),
    peq_bands(648),
    peq_bands(702),
];

static LEGACY_CDSP_8X12_INPUTS: [InputChannel; 8] = [
    InputChannel {
        mute: Some(320),
        gain: Some(321),
        polarity: Some(323),
        peq: &LEGACY_CDSP_8X12_INPUT_PEQ[0],
        fir: None,
    },
    InputChannel {
        mute: Some(374),
        gain: Some(375),
        polarity: Some(377),
        peq: &LEGACY_CDSP_8X12_INPUT_PEQ[1],
        fir: None,
    },
    InputChannel {
        mute: Some(428),
        gain: Some(429),
        polarity: Some(431),
        peq: &LEGACY_CDSP_8X12_INPUT_PEQ[2],
        fir: None,
    },
    InputChannel {
        mute: Some(482),
        gain: Some(483),
        polarity: Some(485),
        peq: &LEGACY_CDSP_8X12_INPUT_PEQ[3],
        fir: None,
    },
    InputChannel {
        mute: Some(536),
        gain: Some(537),
        polarity: Some(539),
        peq: &LEGACY_CDSP_8X12_INPUT_PEQ[4],
        fir: None,
    },
    InputChannel {
        mute: Some(590),
        gain: Some(591),
        polarity: Some(593),
        peq: &LEGACY_CDSP_8X12_INPUT_PEQ[5],
        fir: None,
    },
    InputChannel {
        mute: Some(644),
        gain: Some(645),
        polarity: Some(647),
        peq: &LEGACY_CDSP_8X12_INPUT_PEQ[6],
        fir: None,
    },
    InputChannel {
        mute: Some(698),
        gain: Some(699),
        polarity: Some(701),
        peq: &LEGACY_CDSP_8X12_INPUT_PEQ[7],
        fir: None,
    },
];

static LEGACY_CDSP_8X12_OUT_PEQ: [[PeqBand; 10]; 12] = [
    peq_bands(765),
    peq_bands(868),
    peq_bands(971),
    peq_bands(1074),
    peq_bands(1177),
    peq_bands(1280),
    peq_bands(1383),
    peq_bands(1486),
    peq_bands(1589),
    peq_bands(1692),
    peq_bands(1795),
    peq_bands(1898),
];

macro_rules! legacy_cdsp_8x12_output {
    ($base:expr, $peq:expr, $lpf:expr, $hpf:expr) => {
        OutputChannel {
            mute: $base,
            gain: $base + 2,
            delay: Some($base + 9),
            polarity: Some($base + 12),
            peq: $peq,
            fir: None,
            crossover: &[group($lpf), group($hpf)],
            compressor: Some(Compressor {
                bypass: $base + 1,
                threshold: $base + 3,
                gain: $base + 4,
                ratio: $base + 5,
                knee: $base + 6,
                attack: $base + 7,
                release: $base + 8,
            }),
        }
    };
}

static LEGACY_CDSP_8X12_OUTPUTS: [OutputChannel; 12] = [
    legacy_cdsp_8x12_output!(752, &LEGACY_CDSP_8X12_OUT_PEQ[0], 815, 835),
    legacy_cdsp_8x12_output!(855, &LEGACY_CDSP_8X12_OUT_PEQ[1], 918, 938),
    legacy_cdsp_8x12_output!(958, &LEGACY_CDSP_8X12_OUT_PEQ[2], 1021, 1041),
    legacy_cdsp_8x12_output!(1061, &LEGACY_CDSP_8X12_OUT_PEQ[3], 1124, 1144),
    legacy_cdsp_8x12_output!(1164, &LEGACY_CDSP_8X12_OUT_PEQ[4], 1227, 1247),
    legacy_cdsp_8x12_output!(1267, &LEGACY_CDSP_8X12_OUT_PEQ[5], 1330, 1350),
    legacy_cdsp_8x12_output!(1370, &LEGACY_CDSP_8X12_OUT_PEQ[6], 1433, 1453),
    legacy_cdsp_8x12_output!(1473, &LEGACY_CDSP_8X12_OUT_PEQ[7], 1536, 1556),
    legacy_cdsp_8x12_output!(1576, &LEGACY_CDSP_8X12_OUT_PEQ[8], 1639, 1659),
    legacy_cdsp_8x12_output!(1679, &LEGACY_CDSP_8X12_OUT_PEQ[9], 1742, 1762),
    legacy_cdsp_8x12_output!(1782, &LEGACY_CDSP_8X12_OUT_PEQ[10], 1845, 1865),
    legacy_cdsp_8x12_output!(1885, &LEGACY_CDSP_8X12_OUT_PEQ[11], 1948, 1968),
];

static LEGACY_CDSP_8X12_METERS: Meters = Meters {
    input: &[288, 289, 290, 291, 292, 293, 294, 295],
    output: &[308, 309, 310, 311, 312, 313, 314, 315, 316, 317, 318, 319],
};

pub static LEGACY_CDSP_8X12_V2: DspTable = DspTable {
    inputs: &LEGACY_CDSP_8X12_INPUTS,
    outputs: &LEGACY_CDSP_8X12_OUTPUTS,
    routing: RoutingMatrix::Mixer {
        status_base: 0,
        gain_base: 96,
        polarity_base: Some(192),
        inputs: 8,
        outputs: 12,
    },
    meters: &LEGACY_CDSP_8X12_METERS,
    output_mixer: None,
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 25.0,
        step_ms: 0.01,
    },
};

// ========================================================================
// Legacy old-dialect families imported from cached SigmaStudio config.xml
// ========================================================================

static LEGACY_10X10HD_INPUT_PEQ: [[PeqBand; 6]; 10] = [
    peq_bands(81),
    peq_bands(111),
    peq_bands(141),
    peq_bands(171),
    peq_bands(201),
    peq_bands(231),
    peq_bands(261),
    peq_bands(291),
    peq_bands(321),
    peq_bands(351),
];

static LEGACY_10X10HD_INPUTS: [InputChannel; 10] = [
    InputChannel {
        mute: Some(59),
        gain: Some(11),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[0],
        fir: None,
    },
    InputChannel {
        mute: Some(60),
        gain: Some(12),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[1],
        fir: None,
    },
    InputChannel {
        mute: Some(61),
        gain: Some(13),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[2],
        fir: None,
    },
    InputChannel {
        mute: Some(62),
        gain: Some(14),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[3],
        fir: None,
    },
    InputChannel {
        mute: Some(63),
        gain: Some(15),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[4],
        fir: None,
    },
    InputChannel {
        mute: Some(64),
        gain: Some(16),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[5],
        fir: None,
    },
    InputChannel {
        mute: Some(65),
        gain: Some(17),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[6],
        fir: None,
    },
    InputChannel {
        mute: Some(66),
        gain: Some(18),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[7],
        fir: None,
    },
    InputChannel {
        mute: Some(67),
        gain: Some(54),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[8],
        fir: None,
    },
    InputChannel {
        mute: Some(68),
        gain: Some(55),
        polarity: None,
        peq: &LEGACY_10X10HD_INPUT_PEQ[9],
        fir: None,
    },
];

static LEGACY_10X10HD_OUT_PEQ: [[PeqBand; 6]; 10] = [
    peq_bands_10x10hd_output(1134),
    peq_bands_10x10hd_output(894),
    peq_bands_10x10hd_output(924),
    peq_bands_10x10hd_output(1164),
    peq_bands_10x10hd_output(954),
    peq_bands_10x10hd_output(984),
    peq_bands_10x10hd_output(1014),
    peq_bands_10x10hd_output(1044),
    peq_bands_10x10hd_output(1074),
    peq_bands_10x10hd_output(1104),
];

macro_rules! legacy_10x10hd_output {
    ($mute:expr, $gain:expr, $delay:expr, $polarity:expr, $peq:expr, $lpf:expr, $hpf:expr) => {
        OutputChannel {
            mute: $mute,
            gain: $gain,
            delay: Some($delay),
            polarity: Some($polarity),
            peq: $peq,
            fir: None,
            crossover: &[group($lpf), group($hpf)],
            compressor: None,
        }
    };
}

static LEGACY_10X10HD_OUTPUTS: [OutputChannel; 10] = [
    legacy_10x10hd_output!(1214, 1224, 1194, 1204, &LEGACY_10X10HD_OUT_PEQ[0], 494, 514),
    legacy_10x10hd_output!(1215, 1225, 1203, 1212, &LEGACY_10X10HD_OUT_PEQ[1], 534, 554),
    legacy_10x10hd_output!(1216, 1233, 1195, 1213, &LEGACY_10X10HD_OUT_PEQ[2], 574, 594),
    legacy_10x10hd_output!(1223, 1226, 1196, 1211, &LEGACY_10X10HD_OUT_PEQ[3], 614, 634),
    legacy_10x10hd_output!(1217, 1227, 1197, 1210, &LEGACY_10X10HD_OUT_PEQ[4], 654, 674),
    legacy_10x10hd_output!(1218, 1228, 1198, 1209, &LEGACY_10X10HD_OUT_PEQ[5], 694, 714),
    legacy_10x10hd_output!(1219, 1229, 1199, 1208, &LEGACY_10X10HD_OUT_PEQ[6], 734, 754),
    legacy_10x10hd_output!(1220, 1230, 1200, 1207, &LEGACY_10X10HD_OUT_PEQ[7], 774, 794),
    legacy_10x10hd_output!(1221, 1231, 1201, 1206, &LEGACY_10X10HD_OUT_PEQ[8], 814, 834),
    legacy_10x10hd_output!(1222, 1232, 1202, 1205, &LEGACY_10X10HD_OUT_PEQ[9], 854, 874),
];

static LEGACY_10X10HD_ROUTES: [&[u16]; 10] = [
    &[465, 399, 422, 439, 444, 434, 433, 421, 387, 410],
    &[412, 419, 426, 392, 404, 471, 388, 420, 443, 451],
    &[467, 394, 436, 456, 440, 393, 390, 435, 405, 450],
    &[477, 391, 483, 468, 424, 445, 402, 411, 407, 425],
    &[429, 455, 395, 474, 437, 397, 430, 389, 428, 469],
    &[448, 401, 432, 423, 415, 400, 431, 384, 427, 396],
    &[482, 459, 416, 408, 413, 462, 442, 457, 473, 463],
    &[470, 454, 414, 452, 403, 472, 475, 386, 398, 481],
    &[406, 417, 446, 461, 460, 458, 441, 418, 409, 385],
    &[438, 464, 449, 453, 480, 466, 476, 447, 478, 479],
];

static LEGACY_10X10HD_METERS: Meters = Meters {
    input: &[],
    output: &[],
};

pub static LEGACY_10X10HD: DspTable = DspTable {
    inputs: &LEGACY_10X10HD_INPUTS,
    outputs: &LEGACY_10X10HD_OUTPUTS,
    routing: RoutingMatrix::Switches(&LEGACY_10X10HD_ROUTES),
    meters: &LEGACY_10X10HD_METERS,
    output_mixer: None,
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 8.0,
        step_ms: 0.02,
    },
};

static LEGACY_4X10HD_INPUT_PEQ: [[PeqBand; 5]; 4] =
    [peq_bands(134), peq_bands(109), peq_bands(59), peq_bands(84)];

static LEGACY_4X10HD_INPUTS: [InputChannel; 4] = [
    InputChannel {
        mute: Some(53),
        gain: Some(11),
        polarity: None,
        peq: &LEGACY_4X10HD_INPUT_PEQ[0],
        fir: None,
    },
    InputChannel {
        mute: Some(54),
        gain: Some(12),
        polarity: None,
        peq: &LEGACY_4X10HD_INPUT_PEQ[1],
        fir: None,
    },
    InputChannel {
        mute: Some(55),
        gain: Some(13),
        polarity: None,
        peq: &LEGACY_4X10HD_INPUT_PEQ[2],
        fir: None,
    },
    InputChannel {
        mute: Some(56),
        gain: Some(14),
        polarity: None,
        peq: &LEGACY_4X10HD_INPUT_PEQ[3],
        fir: None,
    },
];

static LEGACY_4X10HD_METERS: Meters = Meters {
    input: &[],
    output: &[],
};

pub static LEGACY_4X10HD: DspTable = DspTable {
    inputs: &LEGACY_4X10HD_INPUTS,
    outputs: &LEGACY_NANODIGI_OUTPUTS,
    routing: RoutingMatrix::Switches(&LEGACY_NANODIGI_ROUTES),
    meters: &LEGACY_4X10HD_METERS,
    output_mixer: None,
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 9.0,
        step_ms: 0.01,
    },
};

static LEGACY_M2X4_INPUT_PEQ: [[PeqBand; 6]; 2] = [peq_bands(12), peq_bands(42)];

static LEGACY_M2X4_INPUTS: [InputChannel; 2] = [
    InputChannel {
        mute: Some(7),
        gain: Some(10),
        polarity: Some(8),
        peq: &LEGACY_M2X4_INPUT_PEQ[0],
        fir: None,
    },
    InputChannel {
        mute: Some(6),
        gain: Some(11),
        polarity: Some(9),
        peq: &LEGACY_M2X4_INPUT_PEQ[1],
        fir: None,
    },
];

static LEGACY_M2X4_OUT_PEQ: [[PeqBand; 6]; 4] = [
    peq_bands(322),
    peq_bands(232),
    peq_bands(292),
    peq_bands(262),
];

macro_rules! legacy_m2x4_output {
    ($mute:expr, $gain:expr, $delay:expr, $polarity:expr, $peq:expr, $lpf:expr, $hpf:expr) => {
        OutputChannel {
            mute: $mute,
            gain: $gain,
            delay: Some($delay),
            polarity: Some($polarity),
            peq: $peq,
            fir: None,
            crossover: &[group($lpf), group($hpf)],
            compressor: None,
        }
    };
}

static LEGACY_M2X4_OUTPUTS: [OutputChannel; 4] = [
    legacy_m2x4_output!(361, 357, 354, 366, &LEGACY_M2X4_OUT_PEQ[0], 112, 132),
    legacy_m2x4_output!(363, 359, 355, 364, &LEGACY_M2X4_OUT_PEQ[1], 152, 172),
    legacy_m2x4_output!(360, 358, 353, 365, &LEGACY_M2X4_OUT_PEQ[2], 192, 212),
    legacy_m2x4_output!(362, 356, 352, 367, &LEGACY_M2X4_OUT_PEQ[3], 72, 92),
];

static LEGACY_M2X4_METERS: Meters = Meters {
    input: &[],
    output: &[],
};

pub static LEGACY_M2X4: DspTable = DspTable {
    inputs: &LEGACY_M2X4_INPUTS,
    outputs: &LEGACY_M2X4_OUTPUTS,
    routing: RoutingMatrix::Switches(&[]),
    meters: &LEGACY_M2X4_METERS,
    output_mixer: None,
    delay_range: DelayRange::fallback(),
};

static LEGACY_NANODIGI_INPUT_PEQ: [[PeqBand; 5]; 4] =
    [peq_bands(134), peq_bands(109), peq_bands(59), peq_bands(84)];

static LEGACY_NANODIGI_INPUTS: [InputChannel; 4] = [
    InputChannel {
        mute: Some(53),
        gain: Some(46),
        polarity: None,
        peq: &LEGACY_NANODIGI_INPUT_PEQ[0],
        fir: None,
    },
    InputChannel {
        mute: Some(54),
        gain: Some(47),
        polarity: None,
        peq: &LEGACY_NANODIGI_INPUT_PEQ[1],
        fir: None,
    },
    InputChannel {
        mute: Some(55),
        gain: Some(48),
        polarity: None,
        peq: &LEGACY_NANODIGI_INPUT_PEQ[2],
        fir: None,
    },
    InputChannel {
        mute: Some(56),
        gain: Some(49),
        polarity: None,
        peq: &LEGACY_NANODIGI_INPUT_PEQ[3],
        fir: None,
    },
];

static LEGACY_NANODIGI_OUT_PEQ: [[PeqBand; 5]; 10] = [
    peq_bands(809),
    peq_bands(609),
    peq_bands(634),
    peq_bands(834),
    peq_bands(659),
    peq_bands(684),
    peq_bands(709),
    peq_bands(734),
    peq_bands(759),
    peq_bands(784),
];

macro_rules! legacy_nanodigi_output {
    ($mute:expr, $gain:expr, $delay:expr, $polarity:expr, $peq:expr, $lpf:expr, $hpf:expr) => {
        OutputChannel {
            mute: $mute,
            gain: $gain,
            delay: $delay,
            polarity: Some($polarity),
            peq: $peq,
            fir: None,
            crossover: &[group($lpf), group($hpf)],
            compressor: None,
        }
    };
}

static LEGACY_NANODIGI_OUTPUTS: [OutputChannel; 10] = [
    legacy_nanodigi_output!(
        879,
        896,
        Some(859),
        869,
        &LEGACY_NANODIGI_OUT_PEQ[0],
        569,
        589
    ),
    legacy_nanodigi_output!(
        880,
        895,
        Some(866),
        877,
        &LEGACY_NANODIGI_OUT_PEQ[1],
        529,
        549
    ),
    legacy_nanodigi_output!(
        881,
        894,
        Some(860),
        878,
        &LEGACY_NANODIGI_OUT_PEQ[2],
        209,
        229
    ),
    legacy_nanodigi_output!(
        888,
        889,
        Some(861),
        876,
        &LEGACY_NANODIGI_OUT_PEQ[3],
        489,
        509
    ),
    legacy_nanodigi_output!(
        882,
        890,
        Some(862),
        875,
        &LEGACY_NANODIGI_OUT_PEQ[4],
        249,
        269
    ),
    legacy_nanodigi_output!(
        883,
        891,
        Some(863),
        874,
        &LEGACY_NANODIGI_OUT_PEQ[5],
        289,
        309
    ),
    legacy_nanodigi_output!(
        884,
        892,
        Some(864),
        873,
        &LEGACY_NANODIGI_OUT_PEQ[6],
        329,
        349
    ),
    legacy_nanodigi_output!(
        885,
        893,
        Some(865),
        872,
        &LEGACY_NANODIGI_OUT_PEQ[7],
        369,
        389
    ),
    legacy_nanodigi_output!(870, 886, None, 867, &LEGACY_NANODIGI_OUT_PEQ[8], 409, 429),
    legacy_nanodigi_output!(871, 887, None, 868, &LEGACY_NANODIGI_OUT_PEQ[9], 449, 469),
];

static LEGACY_NANODIGI_ROUTES: [&[u16]; 10] = [
    &[159, 160, 161, 162],
    &[163, 164, 165, 166],
    &[167, 168, 169, 170],
    &[171, 172, 173, 174],
    &[175, 176, 177, 178],
    &[179, 180, 181, 182],
    &[183, 184, 185, 186],
    &[187, 188, 189, 190],
    &[191, 192, 193, 194],
    &[195, 196, 197, 198],
];

static LEGACY_NANODIGI_METERS: Meters = Meters {
    input: &[],
    output: &[],
};

pub static LEGACY_NANODIGI_2X8: DspTable = DspTable {
    inputs: &LEGACY_NANODIGI_INPUTS,
    outputs: &LEGACY_NANODIGI_OUTPUTS,
    routing: RoutingMatrix::Switches(&LEGACY_NANODIGI_ROUTES),
    meters: &LEGACY_NANODIGI_METERS,
    output_mixer: None,
    delay_range: DelayRange {
        min_ms: 0.0,
        max_ms: 9.0,
        step_ms: 0.02,
    },
};

// ========================================================================
// PEQ bands
// ========================================================================

/// The PEQ bands that start at `first`, numbered as in minidsp-rs. It counts
/// from the end, so its band 0 is the one Device Console shows last.
const fn peq_bands<const N: usize>(first: u16) -> [PeqBand; N] {
    let mut bands = [PeqBand::new(first); N];
    let mut index = 0;
    while index < N {
        bands[N - 1 - index] = PeqBand::new(first + 5 * index as u16);
        index += 1;
    }
    bands
}

/// The frequency Device Console shows for each of ten bands after a reset.
pub const DEFAULT_PEQ_FREQS_HZ: [u32; 10] = [10240, 5120, 2560, 1280, 640, 320, 160, 80, 40, 20];

/// minidsp-rs leaves out the sixth band of a 10x10 HD's outputs.
const fn peq_bands_10x10hd_output(first: u16) -> [PeqBand; 6] {
    let [fifth, fourth, third, second, first_band] = peq_bands(first);
    let sixth = PeqBand::new(first + 25);
    [fifth, fourth, third, second, first_band, sixth]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_range_clamp_handles_out_of_range_and_nan() {
        let range = DelayRange {
            min_ms: 0.0,
            max_ms: 80.0,
            step_ms: 0.01,
        };
        assert_eq!(range.clamp(-5.0), 0.0);
        assert_eq!(range.clamp(0.0), 0.0);
        assert_eq!(range.clamp(40.0), 40.0);
        assert_eq!(range.clamp(80.0), 80.0);
        assert_eq!(range.clamp(120.0), 80.0);
        assert_eq!(range.clamp(f32::NAN), 0.0);
        assert_eq!(range.clamp(f32::INFINITY), 80.0);
        assert_eq!(range.clamp(f32::NEG_INFINITY), 0.0);
    }

    #[test]
    fn modern_families_match_xml_derived_delay_ranges() {
        // DSP100 2x4 HD / Flex @ 96 kHz: 0..80 ms step 0.01 per
        // protocol/assets/audio_firmware/100/DSP_default_parameters.xml
        // `<range>` attrs.
        assert_eq!(DSP_100.delay_range.max_ms, 80.0);
        assert_eq!(DSP_100.delay_range.step_ms, 0.01);
        // DSP99, the same devices @ 48 kHz: 0..160 ms step 0.01.
        assert_eq!(DSP_99.delay_range.max_ms, 160.0);
        assert_eq!(DSP_99.delay_range.step_ms, 0.01);
        // DSP101 DDRC-24 / Flex DL @ 48 kHz: 0..30 ms step 0.02.
        assert_eq!(DSP_101.delay_range.max_ms, 30.0);
        assert_eq!(DSP_101.delay_range.step_ms, 0.02);
        // DSP105 SHD @ 96 kHz: 0..30 ms step 0.01.
        assert_eq!(DSP_105.delay_range.max_ms, 30.0);
        assert_eq!(DSP_105.delay_range.step_ms, 0.01);
        // DSP110 Flex Eight @ 96 kHz: 0..60 ms step 0.01.
        assert_eq!(DSP_110.delay_range.max_ms, 60.0);
        assert_eq!(DSP_110.delay_range.step_ms, 0.01);
        // DSP111 Flex Eight DL @ 48 kHz: 0..30 ms step 0.02.
        assert_eq!(DSP_111.delay_range.max_ms, 30.0);
        assert_eq!(DSP_111.delay_range.step_ms, 0.02);
        // DSP113/115 Flex HT/HTx @ 48 kHz: 0..30 ms step 0.02.
        assert_eq!(DSP_113.delay_range.max_ms, 30.0);
        assert_eq!(DSP_113.delay_range.step_ms, 0.02);
        assert_eq!(DSP_115.delay_range.max_ms, 30.0);
        assert_eq!(DSP_115.delay_range.step_ms, 0.02);

        // All modern families have a zero minimum.
        for table in [
            &DSP_99, &DSP_100, &DSP_101, &DSP_105, &DSP_110, &DSP_111, &DSP_113, &DSP_115,
        ] {
            assert_eq!(table.delay_range.min_ms, 0.0);
        }
    }
}
