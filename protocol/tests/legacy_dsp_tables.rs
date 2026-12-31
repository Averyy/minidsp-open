mod common;

use common::{Channel, Family, Matrix, Names, bands, check, compressor, numbered, some};
use minidsp_protocol::device::{dsp::DspTable, probe};
use serde_json::Value;

fn load(hw_id: u8, dsp_version: u8) -> (Names, &'static DspTable) {
    let matrix: Value = serde_json::from_str(include_str!(
        "../../docs/generated/device-support-matrix.json"
    ))
    .expect("device matrix JSON");
    let row = matrix["legacy_configs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["hw_id"].as_u64() == Some(hw_id.into())
                && row["dsp_version"].as_u64().unwrap_or(0) == u64::from(dsp_version)
        })
        .expect("legacy config row");
    let names = ["items", "filters"]
        .into_iter()
        .flat_map(|key| row[key].as_array().unwrap())
        .filter_map(|item| {
            let addr = u16::try_from(item["addr"].as_u64()?).unwrap();
            Some((item["name"].as_str()?.to_string(), addr))
        })
        .collect();
    (
        Names(names),
        probe::identify(hw_id, dsp_version).dsp_table.unwrap(),
    )
}

fn peq(channel: usize, count: usize) -> Vec<String> {
    bands(&format!("PEQ_{channel}_"), count)
}

fn crossover(channel: usize) -> Vec<String> {
    vec![format!("BPF_{channel}_1"), format!("BPF_{channel}_5")]
}

fn sigma_input(n: usize, mute: String, gain: usize, bands: usize) -> Channel {
    Channel {
        mute: some(mute),
        gain: some(format!("Gain1940AlgNS{gain}")),
        peq: peq(10 + n, bands),
        ..Default::default()
    }
}

fn sigma_output(n: usize, delayed: bool, bands: usize) -> Channel {
    Channel {
        mute: some(format!("MuteNoSlewAlg{n}mute")),
        gain: some(format!("Gain1940AlgNS{n}")),
        delay: delayed.then(|| format!("MultCtrlDelGrowAlg{n}")),
        polarity: some(format!("EQ1940Invert{n}gain")),
        peq: peq(n, bands),
        crossover: crossover(n),
        ..Default::default()
    }
}

fn check_2x8_outputs(hw_id: u8, dsp_version: u8) {
    let (names, table) = load(hw_id, dsp_version);
    let family = Family {
        inputs: (1..=4)
            .map(|n| sigma_input(n, format!("MuteNoSlewAlg7{n}mute"), 10 + n, 5))
            .collect(),
        outputs: (1..=10).map(|n| sigma_output(n, n <= 8, 5)).collect(),
        routing: Some(Matrix {
            rows: 4,
            cols: 10,
            cell: |input, output| format!("MuteNoSlewAlg{}mute", 11 + output * 6 + input),
        }),
        routing_only_switches: true,
        ..Default::default()
    };
    check(&names, table, &family);
}

#[test]
fn hd_4x10_matches_its_xml() {
    check_2x8_outputs(1, 0);
}

#[test]
fn nanodigi_matches_its_xml() {
    check_2x8_outputs(2, 54);
}

#[test]
fn hd_10x10_matches_its_xml() {
    let (names, table) = load(1, 51);
    let family = Family {
        inputs: (1..=10)
            .map(|n| {
                let mute = if n == 10 { 80 } else { 70 + n };
                sigma_input(n, format!("MuteNoSlewAlg{mute}mute"), 10 + n, 6)
            })
            .collect(),
        outputs: (1..=10)
            .map(|n| {
                let mut output = sigma_output(n, true, 5);
                output.peq.push(format!("PEQ_{n}_6"));
                output
            })
            .collect(),
        routing: Some(Matrix {
            rows: 10,
            cols: 10,
            cell: |input, output| {
                let first = if output < 6 { 11 } else { 21 };
                format!("MuteNoSlewAlg{}mute", first + output * 10 + input)
            },
        }),
        routing_only_switches: true,
        ..Default::default()
    };
    check(&names, table, &family);
}

#[test]
fn m2x4_matches_its_xml() {
    let (names, table) = load(2, 22);
    let bands = |block: &str| {
        (1..=6)
            .rev()
            .map(|b| format!("EQ_{block}_{b}_B0"))
            .collect::<Vec<_>>()
    };
    let family = Family {
        inputs: (1..=2)
            .map(|n| Channel {
                mute: some(format!("MuteNoSlewAlg{n}mute")),
                gain: some(format!("Gain1940AlgNS{n}")),
                polarity: some(format!("EQ1940Invert{n}gain")),
                peq: bands(&format!("ch{n}_1")),
                ..Default::default()
            })
            .collect(),
        outputs: [("ch1", 2, 4), ("ch1", 3, 5), ("ch2", 2, 4), ("ch2", 3, 5)]
            .into_iter()
            .zip(1..)
            .map(|((side, eq, xover), n)| Channel {
                mute: some(format!("MuteNoSlewAlg{}mute", n + 2)),
                gain: some(format!("Gain1940AlgNS{}", n + 2)),
                delay: some(format!("MultCtrlDelGrowAlg{n}")),
                polarity: some(format!("EQ1940Invert{}gain", n + 2)),
                peq: bands(&format!("{side}_{eq}")),
                crossover: vec![
                    format!("EQ_{side}_{xover}_1_B0"),
                    format!("EQ_{side}_{xover}_5_B0"),
                ],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    check(&names, table, &family);
}

fn sharc_channel(c: usize, bands: usize) -> Channel {
    Channel {
        mute: some(format!("DGain_{c}_0_status")),
        gain: some(format!("DGain_{c}_0")),
        peq: peq(c, bands),
        ..Default::default()
    }
}

fn sharc_output(c: usize, polarity: String) -> Channel {
    Channel {
        delay: some(format!("Delay_{c}_0")),
        polarity: some(polarity),
        crossover: crossover(c),
        compressor: compressor(c),
        ..sharc_channel(c, 10)
    }
}

#[test]
fn minisharc_matches_its_xml() {
    let (names, table) = load(4, 0);
    let family = Family {
        inputs: (1..=4)
            .map(|n| Channel {
                polarity: some(format!("polarity_in_1_{}", n - 1)),
                ..sharc_channel(n, 10)
            })
            .collect(),
        outputs: (5..=12)
            .map(|c| Channel {
                fir: Some((format!("FIR_{c}_0_status"), format!("FIR_{c}_0_Taps"))),
                ..sharc_output(c, format!("polarity_out_1_{}", c - 1))
            })
            .collect(),
        routing: Some(Matrix {
            rows: 4,
            cols: 8,
            cell: |r, c| format!("MixerNxMSmoothed1_{r}_{c}"),
        }),
        input_meters: numbered("Meter04_C1_", 0..=3),
        output_meters: numbered("Meter10_C2_", 0..=7),
        ..Default::default()
    };
    check(&names, table, &family);
}

#[test]
fn ddrc_88bm_matches_its_xml() {
    let (names, table) = load(6, 95);
    let family = Family {
        inputs: (1..=8)
            .map(|n| Channel {
                mute: some(format!("BM_DGain_{n}_status")),
                gain: some(format!("BM_DGain_{n}")),
                ..Default::default()
            })
            .collect(),
        outputs: (1..=8)
            .map(|n| {
                let mut output = sharc_output(n, format!("polarity_out_{n}_0"));
                let bass = [format!("BPF_{}_1", n + 8), format!("BPF_{}_5", n + 16)];
                output.crossover.extend(bass);
                output
            })
            .collect(),
        routing: Some(Matrix {
            rows: 9,
            cols: 8,
            cell: |r, c| format!("BM_Mixer_{}_{}", r + 1, c + 1),
        }),
        output_mixer: Some(Matrix {
            rows: 8,
            cols: 8,
            cell: |r, c| format!("Out_Mixer_{r}_{c}"),
        }),
        input_meters: numbered("Meter_In_", 1..=8),
        output_meters: numbered("Meter_Out_", 1..=8),
        ..Default::default()
    };
    check(&names, table, &family);
}

#[test]
fn cdsp_8x12_matches_its_xml() {
    let (names, table) = load(11, 97);
    let family = Family {
        inputs: (1..=8)
            .map(|n| Channel {
                polarity: some(format!("polarity_out_{n}_0")),
                ..sharc_channel(n, 10)
            })
            .collect(),
        outputs: (9..=20)
            .map(|c| sharc_output(c, format!("polarity_out_{c}_0")))
            .collect(),
        routing: Some(Matrix {
            rows: 8,
            cols: 12,
            cell: |r, c| format!("Mixer_{r}_{c}"),
        }),
        routing_polarity: true,
        input_meters: numbered("Meter_In_", 1..=8),
        output_meters: numbered("Meter_Out_", 1..=12),
        ..Default::default()
    };
    check(&names, table, &family);
}

#[test]
fn legacy_delays_use_the_dsp_rate_and_stay_within_delay_memory() {
    for (hw_id, dsp_version, five_ms, longest) in [
        (1, 0, 480, 864),
        (2, 54, 480, 864),
        (1, 51, 240, 384),
        (4, 66, 240, 1440),
        (4, 67, 480, 2880),
        (11, 97, 960, 4800),
    ] {
        let profile = probe::identify(hw_id, dsp_version);
        assert_eq!(
            profile.delay_ms_to_samples(5.0),
            five_ms,
            "{}",
            profile.name
        );
        assert_eq!(
            profile.delay_ms_to_samples(100.0),
            longest,
            "{}",
            profile.name
        );
    }
}
