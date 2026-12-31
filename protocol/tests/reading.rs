//! What becomes of a device's answers. The words are the ones a 2x4 HD gave
//! (firmware 1.85, DSP 2.0).

use minidsp_protocol::biquad;
use minidsp_protocol::commands::READ_WORDS_MAX;
use minidsp_protocol::device::{DeviceProfile, dsp::BIQUAD_WORDS, probe};
use minidsp_protocol::reading::*;
use minidsp_protocol::shadow::{PeqShadow, build_peq_shadow};
use minidsp_protocol::snapshot::{PresetShadowState, snapshot_addresses};
use minidsp_protocol::status::ConfigReadbackSource::{self, Default, Device, Shadow, Unavailable};
use std::collections::{BTreeSet, HashMap};

const ROUTE_1_TO_1: u16 = 6;
const ROUTE_1_TO_2: u16 = 7;
const MUTE_OUT_1: u16 = 2;
const GAIN_OUT_1: u16 = 28;
const DELAY_OUT_1: u16 = 64;
const FIR_SWITCH: u16 = 14;
const FIR_LENGTH: u16 = 84;
const COMPRESSOR_SWITCH: u16 = 22;
const THRESHOLD: u16 = 40;
const RATIO: u16 = 42;
const FILTER: u16 = 8380;

fn hd() -> DeviceProfile {
    probe::identify(10, 100)
}

/// The same tables, but of a model that nobody has checked.
fn unchecked() -> DeviceProfile {
    DeviceProfile {
        hides_settings: false,
        ..hd()
    }
}

struct Read(
    PresetShadowState,
    Vec<(ConfigReadbackSource, bool)>,
    Vec<u16>,
);

/// Read `addresses` from a device that holds `words` and reports 0 elsewhere.
fn read(profile: &DeviceProfile, addresses: &[u16], words: &[(u16, u32)], memory: &Memory) -> Read {
    let mut settings = preset_settings(profile);
    settings
        .retain(|setting| addresses.contains(&setting.addr) && setting.kind != Kind::FilterBypass);
    settings.sort_by_key(|setting| addresses.iter().position(|addr| *addr == setting.addr));
    let words: HashMap<u16, u32> = words.iter().copied().collect();
    let mut answers = Answers::default();
    for (first, count) in reads(profile, &settings) {
        let run = first..first + u16::from(count);
        let answer = run.map(|addr| words.get(&addr).copied().unwrap_or(0));
        answers.add((first, count), Ok(answer.collect()));
    }
    let reading = Reading::new(profile, settings, &answers, memory);
    let fields = reading.fields.iter();
    let known = fields.map(|field| (field.source, field.error.is_some()));
    let outdated = reading.outdated.iter().map(|(addr, _)| *addr);
    Read(reading.contents, known.collect(), outdated.collect())
}

fn remembering(scalars: &[(u16, f32)], selectors: &[(u16, u16)]) -> Memory {
    Memory {
        scalars: scalars
            .iter()
            .map(|&(addr, value)| (addr, value.to_bits()))
            .collect(),
        selectors: selectors.iter().copied().collect(),
        ..Memory::default()
    }
}

#[test]
fn every_setting_of_a_preset_is_read() {
    for hw in 0..=40 {
        for dsp in 0..=u8::MAX {
            let profile = probe::identify(hw, dsp);
            let addresses = snapshot_addresses(&profile);
            let wanted = [&addresses.peq, &addresses.scalar, &addresses.selector];
            let wanted: BTreeSet<u16> = wanted.into_iter().flatten().copied().collect();
            let settings = preset_settings(&profile);
            let read: BTreeSet<u16> = settings.iter().map(|setting| setting.addr).collect();
            assert_eq!(read, wanted, "hw {hw} dsp {dsp}");

            let asked: Vec<(u16, u8)> = reads(&profile, &settings);
            assert!(asked.iter().all(|&(_, count)| count <= READ_WORDS_MAX));
            let words: usize = asked.iter().map(|&(_, count)| usize::from(count)).sum();
            let filters = addresses.peq.len() * usize::from(BIQUAD_WORDS);
            let all = filters + addresses.scalar.len() + addresses.selector.len();
            assert_eq!(words == all, !profile.hides_settings || all == 0);
        }
    }
}

#[test]
fn what_a_2x4_hd_reports_truthfully_comes_from_the_device() {
    let words = [
        (MUTE_OUT_1, 1),
        (GAIN_OUT_1, (-6.0206f32).to_bits()),
        (DELAY_OUT_1, 480),
        (FIR_SWITCH, 2),
        (COMPRESSOR_SWITCH, 1),
        (THRESHOLD, (-20.0f32).to_bits()),
    ];
    let addresses = words.map(|(addr, _)| addr);
    let old = remembering(
        &[(GAIN_OUT_1, -9.0), (THRESHOLD, -30.0)],
        &[(MUTE_OUT_1, 2), (FIR_SWITCH, 3), (COMPRESSOR_SWITCH, 2)],
    );
    for (memory, outdated) in [
        (Memory::default(), vec![]),
        (
            old,
            vec![
                MUTE_OUT_1,
                GAIN_OUT_1,
                FIR_SWITCH,
                COMPRESSOR_SWITCH,
                THRESHOLD,
            ],
        ),
    ] {
        let Read(contents, known, changed) = read(&hd(), &addresses, &words, &memory);
        assert_eq!(known, [(Device, false); 6]);
        assert_eq!(changed, outdated);
        let selectors = [(MUTE_OUT_1, 1), (FIR_SWITCH, 2), (COMPRESSOR_SWITCH, 3)];
        assert_eq!(contents.selector, HashMap::from(selectors));
        assert_eq!(f32::from_bits(contents.scalar[&GAIN_OUT_1]), -6.0);
        assert_eq!(f32::from_bits(contents.scalar[&THRESHOLD]), -20.0);
        assert_eq!(contents.scalar[&DELAY_OUT_1], 480);
    }
}

#[test]
fn what_a_2x4_hd_does_not_report_is_remembered_or_the_factory_setting() {
    let addresses = [ROUTE_1_TO_1, ROUTE_1_TO_2, FIR_LENGTH, RATIO, FILTER];
    let words = [(ROUTE_1_TO_1, 1), (ROUTE_1_TO_2, 1)];
    let coeffs = [1.1, -1.9, 0.9, 1.9, -0.95];
    let mut memory = remembering(
        &[(RATIO, 2.5)],
        &[(ROUTE_1_TO_1, 1), (ROUTE_1_TO_2, 2), (FIR_LENGTH, 49)],
    );
    memory.filters = build_peq_shadow(&hd());
    let filter = PeqShadow {
        coeffs,
        bypass: true,
    };
    memory.filters.insert(FILTER, filter);
    let mut written = Memory {
        filters: memory.filters.clone(),
        ..Memory::default()
    };
    written.scalars = memory.scalars.clone();
    written.selectors = memory.selectors.clone();
    written.fresh = addresses.into_iter().collect();
    let nothing = Memory {
        filters: build_peq_shadow(&hd()),
        ..Memory::default()
    };

    for profile in [hd(), unchecked()] {
        for (memory, source, routes, taps, ratio, coeffs) in [
            (&memory, Default, [1, 2], 49, 2.5, coeffs),
            (&written, Shadow, [1, 2], 49, 2.5, coeffs),
            (&nothing, Default, [2, 1], 6, 4.0, biquad::BYPASS),
        ] {
            let Read(contents, known, outdated) = read(&profile, &addresses, &words, memory);
            assert_eq!(known, [(source, false); 5]);
            assert_eq!(outdated, []);
            assert_eq!(
                [ROUTE_1_TO_1, ROUTE_1_TO_2].map(|a| contents.selector[&a]),
                routes
            );
            assert_eq!(contents.selector[&FIR_LENGTH], taps);
            assert_eq!(f32::from_bits(contents.scalar[&RATIO]), ratio);
            assert_eq!(contents.peq[&FILTER].coeffs, coeffs);
        }
    }
}

#[test]
fn what_another_model_does_report_counts() {
    let addresses = [ROUTE_1_TO_2, FIR_LENGTH, RATIO, FILTER];
    let mut words = vec![
        (ROUTE_1_TO_2, 2),
        (FIR_LENGTH, 100),
        (RATIO, 3.0f32.to_bits()),
    ];
    let coeffs = [0.5, 0.25, 0.125, -0.5, -0.25f32];
    words.extend((FILTER..).zip(coeffs.map(f32::to_bits)));
    let memory = Memory {
        filters: build_peq_shadow(&hd()),
        ..remembering(&[], &[(ROUTE_1_TO_2, 1)])
    };
    let Read(contents, known, outdated) = read(&unchecked(), &addresses, &words, &memory);
    assert_eq!(known, [(Device, false); 4]);
    assert_eq!(outdated, [ROUTE_1_TO_2]);
    assert_eq!(
        contents.selector,
        HashMap::from([(ROUTE_1_TO_2, 2), (FIR_LENGTH, 100)])
    );
    assert_eq!(f32::from_bits(contents.scalar[&RATIO]), 3.0);
    assert_eq!(contents.peq[&FILTER].coeffs, coeffs);
}

#[test]
fn a_rounded_report_is_not_a_change() {
    for (set, reported) in [
        (-3.7, -3.9134f32),
        (-6.02, -6.0206),
        (0.0, 0.0),
        (-101.0, 6.2872324),
        (-120.0, 6.2872324),
    ] {
        let words = [(GAIN_OUT_1, reported.to_bits())];
        let memory = remembering(&[(GAIN_OUT_1, set)], &[]);
        let Read(contents, known, outdated) = read(&hd(), &[GAIN_OUT_1], &words, &memory);
        assert_eq!(f32::from_bits(contents.scalar[&GAIN_OUT_1]), set);
        assert_eq!(
            (known, outdated),
            (vec![(Device, false)], vec![]),
            "{set} dB"
        );
    }
    let mut memory = Memory::default();
    memory.scalars.insert(DELAY_OUT_1, 7680);
    let Read(contents, _, outdated) = read(&hd(), &[DELAY_OUT_1], &[(DELAY_OUT_1, 7664)], &memory);
    assert_eq!((contents.scalar[&DELAY_OUT_1], outdated), (7664, vec![]));
}

#[test]
fn a_gain_nobody_remembers_is_shown_as_it_was_probably_set() {
    for (set, reported) in [
        (-72.0, -72.2472),
        (-65.5, -65.70002),
        (-40.0, -40.205997),
        (-20.0, -20.205997),
        (-12.0, -12.0412),
        (-10.0, -10.3229065),
        (-6.0, -6.0206),
        (-5.0, -5.2422385),
        (-2.5, -2.6816423),
        (-1.0, -1.1598389),
        (0.0, 0.0),
        (0.5, 0.26727933),
        (3.0, 2.7660542),
        (6.0, 5.7448344),
        (12.0, 11.765434),
    ] {
        assert_eq!(gain_from_report(reported), set);
        assert_eq!(gain_from_report(set), set);
    }
}

#[test]
fn a_failed_read_is_an_error_and_nothing_is_made_up() {
    let profile = hd();
    let mut settings = config_settings(&profile);
    settings.retain(|setting| [MUTE_OUT_1, GAIN_OUT_1, DELAY_OUT_1].contains(&setting.addr));
    let mut answers = Answers::default();
    answers.add((MUTE_OUT_1, 1), Err("no answer".into()));
    answers.add((GAIN_OUT_1, 1), Ok(vec![f32::NAN.to_bits()]));
    answers.add((DELAY_OUT_1, 1), Ok(vec![]));
    let memory = remembering(&[], &[(MUTE_OUT_1, 1)]);
    let reading = Reading::new(&profile, settings, &answers, &memory);
    let known: Vec<_> = reading
        .fields
        .iter()
        .map(|f| (f.path.as_str(), f.source))
        .collect();
    assert_eq!(
        known,
        [
            ("outputs.0.gain", Unavailable),
            ("outputs.0.mute", Default),
            ("outputs.0.delay", Unavailable),
        ]
    );
    assert!(reading.fields.iter().all(|field| field.error.is_some()));
    assert!(reading.contents.scalar.is_empty());
}

#[test]
fn an_older_model_reports_fixed_point_words() {
    let profile = probe::identify(1, 0);
    let table = profile.dsp_table.unwrap();
    let output = table.outputs[0];
    let route = table.routing.route(0, 0).unwrap().status;
    let other = table.routing.route(1, 0).unwrap().status;
    let filter = output.peq[0].addr;
    let words = [
        (output.gain, 0x0040_0000u32),
        (output.mute, 0),
        (output.delay.unwrap(), 480),
        (output.polarity.unwrap(), 0x0F80_0000),
        (route, 0x0080_0000),
        (filter, 0x0040_0000),
        (filter + 3, 0x0FC0_0000),
    ]
    .map(|(addr, word)| (addr, word.swap_bytes()));
    let mut addresses = words.map(|(addr, _)| addr).to_vec();
    addresses[6] = other;
    let Read(contents, known, _) = read(&profile, &addresses, &words, &Memory::default());
    assert_eq!(known, [(Device, false); 7]);
    let gain = f32::from_bits(contents.scalar[&output.gain]);
    assert!((gain + 6.0206).abs() < 0.001, "{gain}");
    assert_eq!(contents.scalar[&output.delay.unwrap()], 480);
    let selectors = [output.mute, output.polarity.unwrap(), route, other];
    assert_eq!(selectors.map(|addr| contents.selector[&addr]), [1, 1, 1, 0]);
    assert_eq!(contents.peq[&filter].coeffs, [0.5, 0.0, 0.0, -0.5, 0.0]);
}

#[test]
fn a_level_nobody_knows_keeps_its_place() {
    let profile = hd();
    let table = profile.dsp_table.unwrap();
    let mut contents = PresetShadowState::default();
    let (mute, _) = table.input_level(1).unwrap();
    contents.selector.insert(mute, 1);
    let gain = table.outputs[2].gain;
    contents.scalar.insert(gain, (-3.0f32).to_bits());
    let (inputs, outputs) = channel_levels(&profile, &contents);
    let unknown = (None, None);
    assert_eq!(inputs, [unknown, (None, Some(true))]);
    let known = (Some(-3.0), None);
    assert_eq!(outputs, [unknown, unknown, known, unknown]);
}
