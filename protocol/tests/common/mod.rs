use std::collections::HashMap;

use minidsp_protocol::device::dsp::{DspTable, FirFilter, PeqBand, Route, RoutingMatrix};

pub struct Names(pub HashMap<String, u16>);

impl Names {
    fn at(&self, name: &str) -> u16 {
        *self
            .0
            .get(name)
            .unwrap_or_else(|| panic!("no XML item named {name}"))
    }

    fn opt(&self, name: &Option<String>) -> Option<u16> {
        name.as_deref().map(|name| self.at(name))
    }
}

#[derive(Default)]
pub struct Channel {
    pub mute: Option<String>,
    pub gain: Option<String>,
    pub delay: Option<String>,
    pub polarity: Option<String>,
    pub peq: Vec<String>,
    pub crossover: Vec<String>,
    pub compressor: Option<[String; 7]>,
    pub fir: Option<(String, String)>,
}

pub struct Matrix {
    pub rows: u8,
    pub cols: u8,
    pub cell: fn(u8, u8) -> String,
}

#[derive(Default)]
pub struct Family {
    pub inputs: Vec<Channel>,
    pub outputs: Vec<Channel>,
    pub routing: Option<Matrix>,
    pub output_mixer: Option<Matrix>,
    pub routing_polarity: bool,
    pub routing_only_switches: bool,
    pub input_meters: Vec<String>,
    pub output_meters: Vec<String>,
}

pub fn some(name: String) -> Option<String> {
    Some(name)
}

pub fn compressor(channel: usize) -> Option<[String; 7]> {
    Some(
        [
            "status",
            "threshold",
            "gain",
            "ratio",
            "knee",
            "atime",
            "rtime",
        ]
        .map(|field| format!("COMP_{channel}_0_{field}")),
    )
}

pub fn numbered(prefix: &str, range: std::ops::RangeInclusive<usize>) -> Vec<String> {
    range.map(|i| format!("{prefix}{i}")).collect()
}

/// The names of a channel's PEQ bands in minidsp-rs's order: last one first.
pub fn bands(prefix: &str, count: usize) -> Vec<String> {
    numbered(prefix, 1..=count).into_iter().rev().collect()
}

fn check_peq(names: &Names, at: &str, peq: &[PeqBand], expected: &[String]) {
    let actual: Vec<u16> = peq.iter().map(|band| band.addr).collect();
    let expected: Vec<u16> = expected.iter().map(|name| names.at(name)).collect();
    assert_eq!(actual, expected, "{at} PEQ");
}

fn check_fir(names: &Names, at: &str, fir: Option<FirFilter>, expected: &Option<(String, String)>) {
    let expected = expected.as_ref().map(|(bypass, taps)| {
        let taps = names.at(taps);
        (names.at(bypass), taps, taps + 1)
    });
    assert_eq!(
        fir.map(|fir| (fir.bypass, fir.taps_count, fir.data_start)),
        expected,
        "{at} FIR"
    );
}

pub fn check(names: &Names, table: &DspTable, family: &Family) {
    assert_eq!(table.inputs.len(), family.inputs.len(), "input count");
    for (i, (input, want)) in table.inputs.iter().zip(&family.inputs).enumerate() {
        let at = format!("input {i}");
        assert_eq!(input.mute, names.opt(&want.mute), "{at} mute");
        assert_eq!(input.gain, names.opt(&want.gain), "{at} gain");
        assert_eq!(input.polarity, names.opt(&want.polarity), "{at} polarity");
        check_peq(names, &at, input.peq, &want.peq);
        check_fir(names, &at, input.fir, &want.fir);
    }

    assert_eq!(table.outputs.len(), family.outputs.len(), "output count");
    for (i, (output, want)) in table.outputs.iter().zip(&family.outputs).enumerate() {
        let at = format!("output {i}");
        assert_eq!(Some(output.mute), names.opt(&want.mute), "{at} mute");
        assert_eq!(Some(output.gain), names.opt(&want.gain), "{at} gain");
        assert_eq!(output.delay, names.opt(&want.delay), "{at} delay");
        assert_eq!(output.polarity, names.opt(&want.polarity), "{at} polarity");
        check_peq(names, &at, output.peq, &want.peq);
        check_fir(names, &at, output.fir, &want.fir);
        let crossover: Vec<u16> = want.crossover.iter().map(|name| names.at(name)).collect();
        let groups: Vec<u16> = output.crossover.iter().map(|group| group.addr).collect();
        assert_eq!(groups, crossover, "{at} crossover");
        assert_eq!(
            output.compressor.map(|c| [
                c.bypass,
                c.threshold,
                c.gain,
                c.ratio,
                c.knee,
                c.attack,
                c.release,
            ]),
            want.compressor
                .as_ref()
                .map(|fields| fields.each_ref().map(|name| names.at(name))),
            "{at} compressor"
        );
    }

    check_matrix(names, family, Some(table.routing), &family.routing);
    check_matrix(names, family, table.output_mixer, &family.output_mixer);
    check_meters(names, table, family);
}

fn check_matrix(
    names: &Names,
    family: &Family,
    actual: Option<RoutingMatrix>,
    want: &Option<Matrix>,
) {
    let size = want.as_ref().map_or((0, 0), |m| (m.rows, m.cols));
    let actual_size = actual.map_or((0, 0), |m| (m.inputs(), m.outputs()));
    assert_eq!(actual_size, size, "matrix size");
    let (Some(actual), Some(want)) = (actual, want) else {
        return;
    };
    for (input, output) in (0..size.0).flat_map(|i| (0..size.1).map(move |o| (i, o))) {
        let name = (want.cell)(input, output);
        let expected = if family.routing_only_switches {
            Route {
                status: names.at(&name),
                gain: None,
                polarity: None,
            }
        } else {
            let polarity = || names.at(&format!("{name}_pol"));
            Route {
                status: names.at(&format!("{name}_status")),
                gain: Some(names.at(&name)),
                polarity: family.routing_polarity.then(polarity),
            }
        };
        assert_eq!(actual.route(input, output), Some(expected), "{name}");
    }
}

fn check_meters(names: &Names, table: &DspTable, family: &Family) {
    for (what, actual, expected) in [
        ("input meters", table.meters.input, &family.input_meters),
        ("output meters", table.meters.output, &family.output_meters),
    ] {
        let expected: Vec<u16> = expected.iter().map(|name| names.at(name)).collect();
        assert_eq!(actual, expected, "{what}");
    }
}
