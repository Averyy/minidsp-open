mod common;

use common::{Channel, Family, Matrix, Names, bands, check, compressor, numbered, some};
use minidsp_protocol::device::{dsp::DspTable, probe};
use serde_json::Value;

fn load(hw_id: u8, dsp_version: u8) -> (Names, &'static DspTable) {
    let matrix: Value = serde_json::from_str(include_str!(
        "../../docs/generated/device-support-matrix.json"
    ))
    .expect("device matrix JSON");
    let defaults = &matrix["modern_devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["dsp_version"].as_u64() == Some(dsp_version.into()))
        .expect("modern device row")["dsp_defaults"];
    let addr = |value: &Value| u16::try_from(value["idx"].as_u64().unwrap()).unwrap();
    let items = defaults["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["name"].as_str().unwrap().to_string(), addr(item)));
    let filters = defaults["filters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|filter| {
            let name = format!(
                "{}_{}_{}",
                filter["type"].as_str().unwrap(),
                filter["channel"].as_u64().unwrap_or(0),
                filter["band"].as_u64().unwrap_or(0),
            );
            (name, addr(filter))
        });
    (
        Names(items.chain(filters).collect()),
        probe::identify(hw_id, dsp_version).dsp_table.unwrap(),
    )
}

fn peq(channel: usize) -> Vec<String> {
    bands(&format!("PEQ_{channel}_"), 10)
}

fn input(n: usize) -> Channel {
    Channel {
        mute: some(format!("DGain_{n}_0_status")),
        gain: some(format!("DGain_{n}_0")),
        peq: peq(n),
        ..Default::default()
    }
}

fn output(c: usize) -> Channel {
    Channel {
        delay: some(format!("Delay_{c}_0")),
        polarity: some(format!("polarity_out_{c}_0")),
        crossover: vec![format!("BPF_{c}_1"), format!("BPF_{c}_5")],
        compressor: compressor(c),
        ..input(c)
    }
}

fn fir(c: usize) -> Option<(String, String)> {
    Some((format!("FIR_{c}_0_status"), format!("FIR_{c}_0_Taps")))
}

fn mixer(rows: u8, cols: u8) -> Option<Matrix> {
    Some(Matrix {
        rows,
        cols,
        cell: |r, c| format!("Mixer_{r}_{c}"),
    })
}

#[test]
fn dsp_99_and_100_match_their_xml() {
    for dsp_version in [99, 100] {
        let (names, table) = load(10, dsp_version);
        let family = Family {
            inputs: (1..=2).map(input).collect(),
            outputs: (3..=6)
                .map(|c| Channel {
                    fir: fir(c),
                    ..output(c)
                })
                .collect(),
            routing: Some(Matrix {
                rows: 2,
                cols: 4,
                cell: |r, c| format!("MixerNxMSmoothed1_{r}_{c}"),
            }),
            input_meters: numbered("Meter02_C1_", 1..=2),
            output_meters: numbered("Meter10_C1_", 3..=6),
            ..Default::default()
        };
        check(&names, table, &family);
        for (index, out) in table.outputs.iter().enumerate() {
            let fir = out.fir.unwrap();
            assert_eq!((usize::from(fir.index), fir.max_taps), (index, 2048));
        }
    }
}

fn check_dirac_stereo(hw_id: u8, dsp_version: u8, outputs: usize) {
    let (names, table) = load(hw_id, dsp_version);
    let family = Family {
        inputs: vec![Channel::default(), Channel::default()],
        outputs: (1..=outputs).map(output).collect(),
        routing: mixer(2, outputs as u8),
        input_meters: numbered("Meter_D_In_", 1..=2),
        output_meters: numbered("Meter_Out_", 1..=outputs),
        ..Default::default()
    };
    check(&names, table, &family);
}

#[test]
fn dsp_101_matches_its_xml() {
    check_dirac_stereo(10, 101, 4);
}

#[test]
fn dsp_105_matches_its_xml() {
    check_dirac_stereo(14, 105, 4);
}

#[test]
fn dsp_111_matches_its_xml() {
    check_dirac_stereo(30, 111, 8);
}

#[test]
fn dsp_110_matches_its_xml() {
    let (names, table) = load(30, 110);
    let family = Family {
        inputs: (1..=2)
            .map(|n| Channel {
                polarity: some(format!("polarity_out_{n}_0")),
                fir: fir(n),
                ..input(n)
            })
            .collect(),
        outputs: (3..=10).map(output).collect(),
        routing: mixer(2, 8),
        routing_polarity: true,
        input_meters: numbered("Meter_In_", 1..=2),
        output_meters: numbered("Meter_Out_", 3..=10),
        ..Default::default()
    };
    check(&names, table, &family);
}

fn check_ht(dsp_version: u8, input_peqs: usize, first_output: usize) {
    let (names, table) = load(31, dsp_version);
    let family = Family {
        inputs: (1..=8)
            .map(|n| Channel {
                mute: some(format!("BM_DGain_{n}_status")),
                gain: some(format!("BM_DGain_{n}")),
                peq: if n <= input_peqs { peq(n) } else { Vec::new() },
                ..Default::default()
            })
            .collect(),
        outputs: (1..=8)
            .map(|n| {
                let mut output = output(first_output + n - 1);
                let bass = [1, 5].map(|filter| format!("BM_BPF_{n}_{filter}"));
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
        routing_polarity: true,
        input_meters: numbered("Meter_In_", 1..=8),
        output_meters: numbered("Meter_Out_", first_output..=first_output + 7),
        ..Default::default()
    };
    check(&names, table, &family);
}

#[test]
fn dsp_113_matches_its_xml() {
    check_ht(113, 0, 1);
}

#[test]
fn dsp_115_matches_its_xml() {
    check_ht(115, 8, 9);
}
