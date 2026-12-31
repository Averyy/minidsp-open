//! Shared pure helpers, checked against both original clients before extraction.
//! The temporary host equivalence harness used the actual desktop helpers and
//! verbatim ESP32 function bodies, since the ESP32 crate is not host-testable.
//! No divergences were found, so only shared-helper contract tests remain.

use minidsp_protocol::commands::{self, HardwareId};
use minidsp_protocol::device::{DeviceProfile, dsp, probe};
use minidsp_protocol::dialect::{AddrLen, Dialect, ValueFormat};
use minidsp_protocol::shadow::*;
use minidsp_protocol::status::{self, DeviceVersion};
use std::collections::HashSet;

fn next(seed: &mut u32) -> u32 {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    *seed
}

#[test]
fn shadow_defaults_cover_every_profile_peq_and_crossover() {
    // Exhaust the identification inputs, including unknown and basic profiles.
    for hw in 0..=u8::MAX {
        for dsp in 0..=u8::MAX {
            let profile = probe::identify(hw, dsp);
            let shadow = build_peq_shadow(&profile);
            let mut expected = HashSet::new();
            if let Some(table) = profile.dsp_table {
                expected.extend(
                    table
                        .inputs
                        .iter()
                        .flat_map(|i| i.peq.iter().map(|b| b.addr)),
                );
                for output in table.outputs {
                    expected.extend(output.peq.iter().map(|b| b.addr));
                    for group in output.crossover {
                        let offsets = (0..u16::from(group.filters)).map(|index| index * 5);
                        expected.extend(offsets.map(|offset| group.addr + offset));
                    }
                }
            }
            assert_eq!(shadow.keys().copied().collect::<HashSet<_>>(), expected);
            for entry in shadow.values() {
                assert_eq!(
                    entry.coeffs.map(f32::to_bits),
                    [1.0f32.to_bits(), 0, 0, 0, 0]
                );
                assert!(!entry.bypass);
            }
        }
    }
}

fn write(control: &[u8], addresses: &[u16], words: &[f32]) -> Vec<u8> {
    let mut payload = control.to_vec();
    payload.extend(addresses.iter().flat_map(|addr| addr.to_be_bytes()));
    payload.extend(words.iter().flat_map(|word| word.to_le_bytes()));
    payload
}

fn word(addr: u16, value: f32, saved: bool) -> RawChange {
    let raw = value.to_bits();
    RawChange::Word { addr, raw, saved }
}

#[test]
fn a_raw_write_changes_every_address_it_names() {
    let hd = probe::identify(10, 100);
    let coeffs = [0.5, -1.5, 0.25, 1.5, -0.75];
    let filter = |addr| RawChange::Filter { addr, coeffs };
    let bypass = |addr, bypass| RawChange::FilterBypass { addr, bypass };
    for (payload, changes) in [
        (
            write(&[0x30, 0x80], &[8480, 0], &coeffs),
            vec![filter(8480)],
        ),
        (
            write(&[0x30, 0x80], &[8480, 8530], &coeffs),
            vec![filter(8480), filter(8530)],
        ),
        (
            write(&[0x30, 0x82], &[8480, 8530, 8380], &coeffs),
            vec![filter(8480), filter(8530), filter(8380)],
        ),
        (write(&[0x19, 0x80], &[8480], &[]), vec![bypass(8480, true)]),
        (
            write(&[0x19, 0x00], &[8480, 8530, 8485, 0], &[]),
            vec![
                bypass(8480, false),
                bypass(8530, false),
                bypass(8485, false),
            ],
        ),
        (
            write(&[0x30, 0x81], &[30, 28], &[-3.0, -5.0]),
            vec![
                word(30, -3.0, true),
                word(31, -5.0, true),
                word(28, -3.0, true),
                word(29, -5.0, true),
            ],
        ),
        (
            commands::write_dsp_linked_u32(2, 1, &[0]),
            [2, 0]
                .map(|addr| word(addr, f32::from_bits(1), true))
                .into(),
        ),
        (
            write(&[0x13, 0xA0], &[28], &[-3.0, -5.0]),
            vec![word(28, -3.0, false), word(29, -5.0, false)],
        ),
        (write(&[0x13, 0x80], &[8529], &coeffs), {
            let part = |index, value| RawChange::Coefficient {
                addr: 8530,
                index,
                value,
            };
            let last = RawChange::Coefficient {
                addr: 8525,
                index: 4,
                value: 0.5,
            };
            vec![
                last,
                part(0, -1.5),
                part(1, 0.25),
                part(2, 1.5),
                part(3, -0.75),
            ]
        }),
        (
            write(&[0x13, 0x80], &[85], &[1.0]),
            vec![RawChange::Unknown],
        ),
        (
            write(&[0x13, 0x81], &[28], &[1.0]),
            vec![RawChange::Unknown],
        ),
        (write(&[0x30, 0x83], &[2, 3], &[]), vec![RawChange::Unknown]),
        (vec![0x13], vec![RawChange::Unknown]),
        (write(&[0x14], &[28], &[]), vec![]),
        (vec![], vec![]),
    ] {
        assert_eq!(raw_changes(&hd, &payload), changes, "{payload:02x?}");
    }
}

#[test]
fn raw_writes_of_an_older_model_carry_their_flag_in_the_address() {
    let old = probe::identify(2, 22);
    let table = old.dsp_table.unwrap();
    let band = table.outputs[0].peq[0].addr;
    let coeffs = [0.5, -1.5, 0.25, 1.5, -0.75];
    assert_eq!(
        raw_changes(&old, &commands::write_biquad(band, &coeffs, &old.dialect)),
        [RawChange::Filter { addr: band, coeffs }]
    );
    for bypass in [true, false] {
        let payload = commands::bypass_filter(band, bypass, &old.dialect);
        let change = RawChange::FilterBypass { addr: band, bypass };
        assert_eq!(raw_changes(&old, &payload), [change]);
    }
}

#[test]
fn arbitrary_payloads_are_safe_in_all_dialects() {
    let mut seed = 0x4321_dcba;
    for len in 0..=264 {
        for opcode in [
            0xff,
            commands::CMD_WRITE_DSP,
            commands::CMD_WRITE_BIQUAD,
            commands::CMD_BYPASS_FILTER,
        ] {
            let mut payload: Vec<_> = (0..len).map(|_| next(&mut seed) as u8).collect();
            if let Some(first) = payload.first_mut() {
                *first = opcode;
            }
            for addr_len in [AddrLen::Two, AddrLen::Three] {
                for value_format in [ValueFormat::FixedPoint, ValueFormat::Float32] {
                    let dialect = Dialect {
                        addr_len,
                        value_format,
                    };
                    let profile = DeviceProfile {
                        dialect,
                        ..probe::identify(10, 100)
                    };
                    let _ = raw_changes(&profile, &payload);
                }
            }
        }
    }
}

#[test]
fn device_info_keeps_identity_product_name_and_transport_url() {
    let mut seed = 0x0123_4567;
    for hw_id in 0..=u8::MAX {
        for dsp_version in 0..=u8::MAX {
            let hw = HardwareId {
                hw_id,
                fw_major: next(&mut seed) as u8,
                fw_minor: next(&mut seed) as u8,
            };
            let serial = next(&mut seed);
            let url = format!("usb://0x2752:0x{:04x}", next(&mut seed) as u16);
            let info = status::device_info(url.clone(), &hw, dsp_version, serial);
            assert_eq!(info.url, url);
            assert_eq!(
                info.version,
                DeviceVersion {
                    hw_id,
                    fw_major: hw.fw_major,
                    fw_minor: hw.fw_minor,
                    dsp_version,
                    serial
                }
            );
            assert_eq!(info.product_name, probe::product_name(hw_id, dsp_version));
        }
    }
    let hw = HardwareId {
        hw_id: 10,
        fw_major: 1,
        fw_minor: 2,
    };
    for url in [
        "",
        "tcp://localhost:5333",
        "ws://host/path",
        "mock://unicode/é",
    ] {
        let info = status::device_info(url.into(), &hw, 100, u32::MAX);
        assert_eq!(info.url, url);
        assert_eq!(info.product_name, "2x4HD");
    }
}

#[test]
fn default_peq_frequencies_are_those_device_console_gives_each_band() {
    let settings =
        include_str!("../../minidsp/tests/fixtures/official-setting-2x4hd-factory-reset.xml");
    let bands = probe::identify(10, 100).dsp_table.unwrap().inputs[0].peq;
    for (band, frequency) in bands.iter().zip(dsp::DEFAULT_PEQ_FREQS_HZ) {
        let start = format!("addr=\"{}\">", band.addr);
        let (_, filter) = settings.split_once(&start).unwrap();
        let frequency = format!("<freq>{frequency}</freq>");
        assert!(filter.trim_start().starts_with(&frequency));
    }
}
