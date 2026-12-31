#[path = "support/fake_hd.rs"]
mod fake_hd;

use fake_hd::{FakeHd, Memory};
use minidsp::client::{ClientError, MiniDspClient};
use minidsp::snapshot::*;
use minidsp_protocol::commands::*;
use minidsp_protocol::device::{DeviceProfile, dsp::Route, probe::identify};
use minidsp_protocol::dialect::Dialect;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

const SERIAL: u32 = 912345;

/// A complete snapshot holding the default image in every preset.
fn snapshot_for(profile: &DeviceProfile, serial: u32) -> DeviceSnapshot {
    let presets = (0..profile.presets)
        .map(|slot| {
            PresetSource::from_default_image(profile).into_preset(slot, Some([slot, 1, 1, 1]))
        })
        .collect();
    let (_, source) = profile.sources.sources()[0];
    DeviceSnapshot::assemble(
        SnapshotTool {
            name: "minidsp-open".into(),
            version: "0.0.0".into(),
            git_commit: None,
        },
        SnapshotDevice {
            serial,
            hw_id: profile.hw_id,
            dsp_version: profile.dsp_version,
            fw_major: 1,
            fw_minor: 13,
            product_name: profile.name.into(),
            preset_count: profile.presets,
        },
        SnapshotTransport {
            kind: "usb".into(),
            target: "test".into(),
        },
        SnapshotMasterState {
            active_preset: 0,
            source: source.pascal_case().into(),
            volume: -20.0,
            mute: false,
            dirac: profile.has_dirac.then_some(false),
        },
        presets,
        Vec::new(),
        Vec::new(),
    )
}

fn check(snapshot: &DeviceSnapshot) -> Result<(), SnapshotError> {
    let target = TargetDevice {
        serial: SERIAL,
        hw_id: 10,
        dsp_version: 100,
    };
    validate(&identify(10, 100), &target, snapshot)
}

#[test]
fn a_snapshot_is_refused_for_another_unit_or_a_bad_master_state() {
    let valid = snapshot_for(&identify(10, 100), SERIAL);
    check(&valid).unwrap();
    let wire = serde_json::to_value(&valid).unwrap();
    assert_eq!(wire["formatVersion"], 1);
    assert_eq!(wire["presets"][0]["provenance"][0], "default-preset-image");
    let breakages: [fn(&mut DeviceSnapshot); 7] = [
        |s| s.device.serial += 1,
        |s| s.device.hw_id = 27,
        |s| s.device.dsp_version = 101,
        |s| s.format_version = 2,
        |s| s.master.active_preset = 4,
        |s| s.master.source = "unknown".into(),
        |s| s.master.volume = f32::NAN,
    ];
    for breakage in breakages {
        let mut snapshot = valid.clone();
        breakage(&mut snapshot);
        assert!(matches!(check(&snapshot), Err(SnapshotError::Invalid(_))));
    }
}

type Breakage = Box<dyn Fn(&mut DeviceSnapshot)>;

#[test]
fn a_snapshot_is_refused_for_bad_presets() {
    let valid = snapshot_for(&identify(10, 100), SERIAL);
    let mut breakages: Vec<Breakage> = vec![
        Box::new(|s| {
            s.presets.pop();
        }),
        Box::new(|s| s.presets[3].slot = 0),
        Box::new(|s| s.presets[0].shadow = Some(PresetShadowState::default())),
        Box::new(|s| s.presets[0].complete = false),
        Box::new(|s| {
            let shadow = s.presets[3].shadow.as_mut().unwrap();
            let addr = *shadow.scalar.keys().next().unwrap();
            shadow.scalar.remove(&addr);
        }),
        Box::new(|s| {
            let shadow = s.presets[3].shadow.as_mut().unwrap();
            let addr = *shadow.selector.keys().next().unwrap();
            shadow.selector.remove(&addr);
        }),
        Box::new(|s| {
            let shadow = s.presets[3].shadow.as_mut().unwrap();
            let addr = *shadow.peq.keys().next().unwrap();
            shadow.peq.remove(&addr);
        }),
        Box::new(|s| {
            let shadow = s.presets[3].shadow.as_mut().unwrap();
            shadow.selector.insert(65000, 1);
        }),
        Box::new(|s| {
            let shadow = s.presets[3].shadow.as_mut().unwrap();
            let filter = shadow.peq.values_mut().next().unwrap();
            filter.coeffs = [1.0, 0.0, 0.0, -1.9, 0.95];
        }),
        Box::new(|s| {
            let output = identify(10, 100).dsp_table.unwrap().outputs[2];
            let shadow = s.presets[3].shadow.as_mut().unwrap();
            let ratio = output.compressor.unwrap().ratio;
            shadow.scalar.insert(ratio, 0.5f32.to_bits());
        }),
    ];
    for token in [None, Some("0000000€"), Some("0000000g")] {
        breakages.push(Box::new(move |s| {
            s.presets[3].token = token.map(str::to_string)
        }));
    }
    for breakage in breakages {
        let mut snapshot = valid.clone();
        breakage(&mut snapshot);
        assert!(check(&snapshot).is_err());
    }
}

#[test]
fn fir_blocks_must_match_the_tap_count() {
    let profile = identify(10, 100);
    let fir = profile.dsp_table.unwrap().outputs[0].fir.unwrap();
    let mut snapshot = snapshot_for(&profile, SERIAL);
    let set_taps = |snapshot: &mut DeviceSnapshot, taps| {
        let shadow = snapshot.presets[0].shadow.as_mut().unwrap();
        shadow.selector.insert(fir.taps_count, taps);
    };
    set_taps(&mut snapshot, 7);
    assert!(check(&snapshot).is_err());
    snapshot.presets[0].fir_blocks[0].coefficients.push(0.0);
    check(&snapshot).unwrap();
    let block = snapshot.presets[0].fir_blocks[0].clone();
    snapshot.presets[0].fir_blocks.push(block);
    assert!(check(&snapshot).is_err());
    snapshot.presets[0].fir_blocks.pop();
    set_taps(&mut snapshot, fir.max_taps + 1);
    assert!(check(&snapshot).is_err());
}

#[test]
fn the_plan_writes_every_value_once_and_unmutes_last() {
    // 2x4 HD, Flex Eight (input FIR) and Flex HTx (route polarity).
    for (hw_id, dsp_version) in [(10, 100), (30, 110), (32, 115)] {
        let profile = identify(hw_id, dsp_version);
        let table = profile.dsp_table.unwrap();
        let addresses = snapshot_addresses(&profile);
        let [first, second] = [0, 1].map(|output| table.routing.route(0, output).unwrap());
        let mut snapshot = snapshot_for(&profile, SERIAL);
        let preset = &mut snapshot.presets[0];
        let selector = &mut preset.shadow.as_mut().unwrap().selector;
        selector.insert(first.status, 2);
        selector.insert(second.status, 1);
        let ops = restore_plan(&profile, preset, None);

        let mut filters = Vec::new();
        let mut scalars = Vec::new();
        let mut selectors = Vec::new();
        let mut bypasses = BTreeSet::new();
        for op in &ops {
            match *op {
                RestoreOp::Biquad { addr, .. } => filters.push(addr),
                RestoreOp::Gain { addr, .. }
                | RestoreOp::Delay { addr, .. }
                | RestoreOp::Param { addr, .. } => scalars.push(addr),
                RestoreOp::Polarity { addr, .. }
                | RestoreOp::StatusBypass { addr, .. }
                | RestoreOp::Route { addr, .. }
                | RestoreOp::Mute { addr, .. } => selectors.push(addr),
                RestoreOp::FirLoad { fir, .. } => selectors.push(fir.taps_count),
                RestoreOp::FilterBypass { addr, .. } => {
                    bypasses.insert(addr);
                }
            }
        }
        for (mut written, wanted) in [
            (filters, &addresses.peq),
            (scalars, &addresses.scalar),
            (selectors, &addresses.selector),
        ] {
            written.sort_unstable();
            assert_eq!(written, wanted.iter().copied().collect::<Vec<_>>());
        }
        for input in table.inputs {
            assert!(input.peq.iter().all(|band| bypasses.contains(&band.addr)));
        }

        let is_mute = |op: &RestoreOp| matches!(op, RestoreOp::Mute { .. });
        let first_mute = ops.iter().position(is_mute).unwrap();
        assert!(ops[first_mute..].iter().all(is_mute));
        let position = |wanted: u16| {
            ops.iter()
                .position(|op| {
                    matches!(op, RestoreOp::Route { addr, .. } | RestoreOp::Gain { addr, .. } if *addr == wanted)
                })
                .unwrap()
        };
        let gain = |route: Route| position(route.gain.unwrap());
        assert!(gain(first) < position(first.status), "on: gain first");
        assert!(position(second.status) < gain(second), "off: off first");

        let stored = restored_shadow(&profile, preset).unwrap();
        assert!(restore_plan(&profile, preset, Some(&stored)).is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_restore_writes_only_what_the_device_has_stored_differently() {
    let (client, memory) = connect().await;
    let output = identify(10, 100).dsp_table.unwrap().outputs[0];
    let mut snapshot = snapshot_for(client.profile(), client.serial());
    client.restore_device_snapshot(&snapshot).await.unwrap();
    let unsaved = client.set_channel_gain(output.gain, -12.0, false);
    unsaved.await.unwrap();

    let db = -3.0f32;
    let shadow = snapshot.presets[2].shadow.as_mut().unwrap();
    shadow.scalar.insert(output.gain, db.to_bits());
    memory.lock().unwrap().sent.clear();
    client.restore_device_snapshot(&snapshot).await.unwrap();
    let memory = memory.lock().unwrap();
    let is_setting = |sent: &&Vec<u8>| {
        let filters = [CMD_WRITE_BIQUAD, CMD_BYPASS_FILTER, CMD_FIR_LOAD_START];
        sent[0] == CMD_WRITE_DSP || filters.contains(&sent[0])
    };
    let settings: Vec<_> = memory.sent.iter().filter(is_setting).collect();
    assert_eq!(settings, [&write_dsp(output.gain, db, true, &Dialect::NEW)]);
    assert_eq!(memory.stored[&2][&output.gain], db.to_le_bytes());
    assert_eq!(memory.ram.get(&output.gain), None);
}

async fn connect() -> (MiniDspClient, Arc<Mutex<Memory>>) {
    connect_to(None).await
}

async fn connect_to(model: Option<(u8, u8)>) -> (MiniDspClient, Arc<Mutex<Memory>>) {
    let memory = Arc::new(Mutex::new(Memory::default()));
    memory.lock().unwrap().master = [40, 0];
    memory.lock().unwrap().model = model;
    let acks = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
    let client = MiniDspClient::connect(FakeHd::connect(&memory, &acks)).await;
    (client.unwrap(), memory)
}

#[tokio::test(start_paused = true)]
async fn a_restored_preset_is_on_the_device_and_stays_exportable() {
    let (client, memory) = connect().await;
    let profile = identify(10, 100);
    let output = profile.dsp_table.unwrap().outputs[0];
    let longest_delay = profile.dsp_table.unwrap().outputs[1].delay.unwrap();
    let mut snapshot = snapshot_for(&profile, client.serial());
    let shadow = snapshot.presets[0].shadow.as_mut().unwrap();
    shadow.selector.insert(output.polarity.unwrap(), 1);
    shadow.scalar.insert(output.delay.unwrap(), 480);
    shadow.scalar.insert(longest_delay, 7680);
    shadow.scalar.insert(output.gain, (-12.0f32).to_bits());
    shadow.scalar.insert(output.gain + 1, (-65.3f32).to_bits());

    client.restore_device_snapshot(&snapshot).await.unwrap();
    {
        let memory = memory.lock().unwrap();
        let stored = &memory.stored[&0];
        assert_eq!(stored[&output.polarity.unwrap()], [1, 0, 0, 0]);
        assert_eq!(stored[&output.delay.unwrap()], 480u32.to_le_bytes());
        assert_eq!(stored[&output.gain], (-12.0f32).to_le_bytes());
        assert_eq!(memory.ram[&output.gain], (-12.0f32).to_le_bytes());
        assert_eq!(memory.master, [40, 0]);
    }

    // Learning can't trust a 2x4 HD's reads, so it must leave these alone.
    let exported = client.learn_device_snapshot().await.unwrap();
    assert_eq!(exported.completeness.issues, Vec::<String>::new());
    snapshot.semantically_matches(&exported).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_backup_of_a_flex_htx_includes_its_bass_management() {
    let (client, memory) = connect_to(Some((32, 115))).await;
    memory.lock().unwrap().truthful = true;
    let profile = identify(32, 115);
    let table = profile.dsp_table.unwrap();
    let bass_sum = table.routing.route(8, 7).unwrap();
    let last_output = table.output_mixer.unwrap().route(7, 7).unwrap();
    let low_pass = table.outputs[7].crossover[2].addr;
    let filter = [1.0003468, -1.9990215, 0.9986773, 1.9990215, -0.9990241];
    let mut snapshot = snapshot_for(&profile, client.serial());
    let shadow = snapshot.presets[0].shadow.as_mut().unwrap();
    shadow.selector.insert(table.inputs[7].mute.unwrap(), 2);
    shadow.selector.insert(bass_sum.status, 2);
    shadow.selector.insert(last_output.polarity.unwrap(), 1);
    shadow
        .scalar
        .insert(bass_sum.gain.unwrap(), (-3.0f32).to_bits());
    shadow
        .scalar
        .insert(last_output.gain.unwrap(), (-4.0f32).to_bits());
    shadow.peq.get_mut(&low_pass).unwrap().coeffs = filter;

    client.restore_device_snapshot(&snapshot).await.unwrap();
    {
        let stored = &memory.lock().unwrap().stored[&0];
        assert_eq!(stored[&bass_sum.status], [2, 0, 0, 0]);
        assert_eq!(stored[&last_output.gain.unwrap()], (-4.0f32).to_le_bytes());
        assert_eq!(stored[&low_pass], filter[0].to_le_bytes());
    }
    let exported = client.learn_device_snapshot().await.unwrap();
    assert_eq!(exported.completeness.issues, Vec::<String>::new());
    snapshot.semantically_matches(&exported).unwrap();
}

/// Nobody has checked what a Flex Eight reports.
#[tokio::test(start_paused = true)]
async fn a_model_that_reports_no_more_than_a_2x4_hd_can_be_restored() {
    let (client, _memory) = connect_to(Some((30, 110))).await;
    let profile = identify(30, 110);
    let snapshot = snapshot_for(&profile, client.serial());
    client.restore_device_snapshot(&snapshot).await.unwrap();
    let exported = client.capture_device_snapshot().await.unwrap();
    snapshot.semantically_matches(&exported).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_backup_from_before_bass_management_was_included_can_still_be_restored() {
    let profile = identify(32, 115);
    let target = TargetDevice {
        serial: SERIAL,
        hw_id: 32,
        dsp_version: 115,
    };
    let output_mixer = 592..784;
    let mut left_out = snapshot_addresses(&profile).bass_management;
    left_out.retain(|addr| !output_mixer.contains(addr));
    let mut snapshot = snapshot_for(&profile, SERIAL);
    for preset in &mut snapshot.presets {
        let shadow = preset.shadow.as_mut().unwrap();
        shadow.selector.retain(|addr, _| !left_out.contains(addr));
        shadow.scalar.retain(|addr, _| !left_out.contains(addr));
        shadow.peq.retain(|addr, _| !left_out.contains(addr));
    }
    validate(&profile, &target, &snapshot).unwrap();
    for hides_presets in [true, false] {
        let (client, memory) = connect_to(Some((32, 115))).await;
        memory.lock().unwrap().hides_presets = hides_presets;
        snapshot.device.serial = client.serial();
        client.restore_device_snapshot(&snapshot).await.unwrap();
        assert_eq!(memory.lock().unwrap().master, [40, 0]);
    }
    snapshot.device.serial = SERIAL;
    let mute = profile.dsp_table.unwrap().outputs[0].mute;
    let shadow = snapshot.presets[0].shadow.as_mut().unwrap();
    shadow.selector.remove(&mute);
    assert!(validate(&profile, &target, &snapshot).is_err());
}

#[tokio::test(start_paused = true)]
async fn a_fir_filter_too_short_for_the_device_is_restored_as_a_longer_one() {
    let (client, memory) = connect().await;
    let profile = identify(10, 100);
    let mut snapshot = snapshot_for(&profile, client.serial());
    let firs: Vec<_> = profile.dsp_table.unwrap().firs().collect();
    let preset = &mut snapshot.presets[0];
    let selector = &mut preset.shadow.as_mut().unwrap().selector;
    selector.insert(firs[0].taps_count, 3);
    selector.insert(firs[1].taps_count, 0);
    preset.fir_blocks[0].coefficients = vec![0.9, 0.05, -0.02];
    preset.fir_blocks.remove(1);
    let another = client.load_fir_coefficients(firs[1], &[0.5; 8]);
    another.await.unwrap();

    client.restore_device_snapshot(&snapshot).await.unwrap();
    for fir in &firs[..2] {
        let stored = &memory.lock().unwrap().stored[&0];
        assert_eq!(stored[&fir.taps_count], 6u32.to_le_bytes());
    }
    let exported = client.capture_device_snapshot().await.unwrap();
    assert_eq!(exported.completeness.issues, Vec::<String>::new());
    let loaded = &exported.presets[0].fir_blocks;
    assert_eq!(loaded[0].coefficients, [0.9, 0.05, -0.02, 0.0, 0.0, 0.0]);
    assert_eq!(loaded[1].coefficients, [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
}

#[tokio::test(start_paused = true)]
async fn a_changed_preset_is_not_exported_as_the_default_after_a_restart() {
    let (client, memory) = connect().await;
    memory.lock().unwrap().hides_presets = true;
    let reset_here = [RECOVERY_MODIFICATION_TOKEN; 2].concat();
    let reset_by_device_console = [0xFE, 0xED, 0xBE, 0xAF].repeat(2);
    let tokens = [reset_here, reset_by_device_console].concat();
    memory.lock().unwrap().tokens = tokens.try_into().unwrap();
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    client.set_channel_gain(gain, -12.0, true).await.unwrap();

    let acks = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
    let restarted = MiniDspClient::connect(FakeHd::connect(&memory, &acks)).await;
    let restarted = restarted.unwrap();
    let exported = restarted.capture_device_snapshot().await.unwrap();
    assert!(!exported.presets[0].complete);
    assert!(exported.presets[1..].iter().all(|preset| preset.complete));
}

#[tokio::test(start_paused = true)]
async fn a_restore_is_checked_against_everything_the_device_has_stored() {
    let profile = identify(10, 100);
    let table = profile.dsp_table.unwrap();
    let filter = table.inputs[0].peq[2].addr;
    let fir = table.outputs[1].fir.unwrap().data_start;
    let (client, memory) = connect().await;
    let snapshot = snapshot_for(&profile, client.serial());
    for (preset, addr) in [(2, filter), (3, fir)] {
        memory.lock().unwrap().loses = None;
        client.restore_device_snapshot(&snapshot).await.unwrap();
        {
            let mut memory = memory.lock().unwrap();
            let stored = memory.stored.entry(preset).or_default();
            stored.insert(addr, 0.5f32.to_le_bytes());
            memory.loses = Some((preset, addr));
        }
        let error = client.restore_device_snapshot(&snapshot).await.unwrap_err();
        let place = format!("verification failed: preset {preset} ");
        assert!(error.to_string().contains(&place), "{error}");
    }
}

#[test]
fn only_an_unchanged_default_preset_keeps_the_token_of_the_default() {
    let profile = identify(10, 100);
    let gain = profile.dsp_table.unwrap().outputs[0].gain;
    let preset = |token| PresetSource::from_default_image(&profile).into_preset(0, Some(token));
    let changed = |token| {
        let mut preset = preset(token);
        let scalar = &mut preset.shadow.as_mut().unwrap().scalar;
        scalar.insert(gain, (-12.0f32).to_bits());
        preset
    };
    let recovery = RECOVERY_MODIFICATION_TOKEN;
    for (preset, wanted) in [
        (preset(recovery), Some(recovery)),
        (changed(recovery), None),
        (changed([1, 2, 3, 4]), Some([1, 2, 3, 4])),
    ] {
        assert_eq!(restored_token(&profile, &preset).unwrap(), wanted);
    }
}

#[tokio::test(start_paused = true)]
async fn a_copied_preset_is_known_in_every_slot() {
    let (client, memory) = connect().await;
    memory.lock().unwrap().hides_presets = true;
    let profile = identify(10, 100);
    let snapshot = snapshot_for(&profile, client.serial());
    client.restore_device_snapshot(&snapshot).await.unwrap();
    let gain = profile.dsp_table.unwrap().outputs[0].gain;
    client.set_channel_gain(gain, -12.0, true).await.unwrap();
    client.copy_preset_verified().await.unwrap();

    let exported = client.capture_device_snapshot().await.unwrap();
    assert!(exported.presets.iter().all(|preset| preset.complete));
    for preset in &exported.presets {
        let scalar = &preset.shadow.as_ref().unwrap().scalar;
        assert_eq!(scalar[&gain], (-12.0f32).to_bits());
    }
    let tokens = memory.lock().unwrap().tokens;
    for slot in 0..4 {
        assert_ne!(tokens[slot * 4..][..4], [slot as u8, 1, 1, 1]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_preset_changed_by_a_program_that_keeps_its_token_is_no_longer_known() {
    let profile = identify(10, 100);
    let output = profile.dsp_table.unwrap().outputs[0];
    for (addr, word) in [(output.gain, (-12.0f32).to_bits()), (output.mute, 1)] {
        let (client, memory) = connect().await;
        memory.lock().unwrap().hides_presets = true;
        let snapshot = snapshot_for(&profile, client.serial());
        client.restore_device_snapshot(&snapshot).await.unwrap();
        let word = (addr, word.to_le_bytes());
        memory.lock().unwrap().ram.extend([word]);

        let exported = client.capture_device_snapshot().await.unwrap();
        assert!(!exported.presets[0].complete);
    }
}

#[tokio::test(start_paused = true)]
async fn learning_reads_every_preset_and_not_the_one_before_it() {
    let (client, memory) = connect().await;
    memory.lock().unwrap().hides_presets = true;
    let gain = identify(10, 100).dsp_table.unwrap().outputs[2].gain;
    let gains = [-5f32, -10.0, -20.0, -30.0];
    for (slot, db) in (0..).zip(gains) {
        let word = (gain, db.to_le_bytes());
        memory.lock().unwrap().stored.insert(slot, [word].into());
    }
    client.learn_device_snapshot().await.unwrap();
    let learned = client.export_shadow_state().await.presets;
    assert_eq!(
        [0, 1, 2, 3].map(|slot| learned[&slot].scalar.get(&gain).copied()),
        gains.map(|db| Some(db.to_bits()))
    );
}

#[tokio::test(start_paused = true)]
async fn a_restore_that_fails_partway_leaves_the_device_muted() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[2].gain;
    for refuses_to_mute in [false, true] {
        let (client, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            memory.refuse = Some(gain);
            memory.event = refuses_to_mute.then_some((
                |sent| sent[0] == CMD_WRITE_DSP,
                |memory| {
                    memory.master[1] = 0;
                    memory.refuse_command = Some(CMD_SET_MUTE);
                },
            ));
        }
        let mut snapshot = snapshot_for(client.profile(), client.serial());
        let shadow = snapshot.presets[1].shadow.as_mut().unwrap();
        shadow.scalar.insert(gain, (-6.0f32).to_bits());
        let error = client.restore_device_snapshot(&snapshot).await.unwrap_err();
        let stays_muted = error.to_string().contains("the device stays muted");
        assert_eq!(memory.lock().unwrap().master[1], u8::from(stays_muted));
        assert_ne!(stays_muted, refuses_to_mute);
    }
}

/// While a preset is being written as a whole, the device acknowledges that another one
/// is selected but doesn't load it.
#[tokio::test(start_paused = true)]
async fn a_restore_ends_with_its_preset_playing_or_does_not_begin() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let begun = write_flash_block(BLOCK_PRESET_BYPASS, &[5, 0, 207], true);
    let (client, memory) = connect().await;
    let mut snapshot = snapshot_for(client.profile(), client.serial());
    let shadow = snapshot.presets[1].shadow.as_mut().unwrap();
    shadow.scalar.insert(gain, (-3.0f32).to_bits());
    snapshot.master.active_preset = 1;
    client.restore_device_snapshot(&snapshot).await.unwrap();
    assert!(memory.lock().unwrap().ram.contains_key(&gain));

    memory.lock().unwrap().answer(&begun);
    snapshot.master.active_preset = 0;
    client.restore_device_snapshot(&snapshot).await.unwrap();
    assert!(!memory.lock().unwrap().ram.contains_key(&gain));

    client.begin_block_for(7, &begun).await.unwrap();
    snapshot.master.active_preset = 1;
    let refused = client.restore_device_snapshot(&snapshot).await;
    assert!(matches!(refused, Err(ClientError::Conflict(_))));
    let memory = memory.lock().unwrap();
    assert_eq!((memory.preset, memory.master), (0, [40, 0]));
}

/// The filter where the write stopped could be deafening.
#[tokio::test(start_paused = true)]
async fn a_restore_that_breaks_off_hides_no_preset_that_is_only_partly_written() {
    let output = identify(10, 100).dsp_table.unwrap().outputs[0];
    let filter = output.peq[0].addr;
    let torn = [1.0002413f32, -1.9987304, 0.9984908, 1.9987304, -0.9999999];
    for hides_presets in [true, false] {
        let (client, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            memory.hides_presets = hides_presets;
            memory.tokens[4..8].copy_from_slice(&UNFINISHED_RESET_TOKEN);
            let words = (filter..).zip(torn.map(f32::to_le_bytes)).collect();
            memory.stored.insert(1, words);
            memory.event = Some((
                |sent| sent[0] == CMD_WRITE_DSP,
                |memory| memory.unplugged = true,
            ));
        }
        let mut snapshot = snapshot_for(client.profile(), client.serial());
        let shadow = snapshot.presets[1].shadow.as_mut().unwrap();
        shadow.scalar.insert(output.gain, (-3.0f32).to_bits());
        snapshot.master.active_preset = 1;
        let restored = client.restore_device_snapshot(&snapshot).await;
        restored.unwrap_err();
        memory.lock().unwrap().unplugged = false;
        tokio::time::sleep(Duration::from_secs(20)).await;
        client.repair_broken_writes().await.unwrap();
        client.set_config(0).await.unwrap();
        client.set_config(1).await.unwrap();
        let memory = memory.lock().unwrap();
        assert_ne!(memory.ram.get(&filter), Some(&torn[0].to_le_bytes()));
    }
}

#[tokio::test(start_paused = true)]
async fn a_preset_switch_by_remote_stops_a_restore_before_it_fills_another_preset() {
    for active_before in [2, 0] {
        let (client, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            memory.hides_presets = true;
            memory.load_preset(active_before);
            memory.tokens = [RECOVERY_MODIFICATION_TOKEN; 4]
                .concat()
                .try_into()
                .unwrap();
            memory.event = Some((
                |sent| sent[0] == CMD_WRITE_DSP,
                |memory| {
                    memory.load_preset(3);
                    memory.unsolicited.push(vec![RESP_PRESET_COMPLETE, 3]);
                },
            ));
        }
        let snapshot = snapshot_for(&identify(10, 100), client.serial());
        let error = client.restore_device_snapshot(&snapshot).await.unwrap_err();
        assert!(
            error.to_string().contains("switched to preset 3"),
            "{error}"
        );
        {
            let memory = memory.lock().unwrap();
            assert_eq!(memory.master[1], 1);
            assert!(memory.stored.get(&3).is_none_or(|words| words.len() <= 1));
        }
        let exported = client.capture_device_snapshot().await.unwrap();
        let known = exported.presets.iter().map(|preset| preset.complete);
        assert_eq!(known.collect::<Vec<_>>(), [false, true, true, false]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_snapshot_with_a_bad_source_writes_nothing() {
    let (client, memory) = connect().await;
    let mut snapshot = snapshot_for(&identify(10, 100), client.serial());
    snapshot.master.source = "nonsense".into();
    memory.lock().unwrap().sent.clear();
    assert!(matches!(
        client.restore_device_snapshot(&snapshot).await,
        Err(ClientError::Snapshot(SnapshotError::Invalid(_)))
    ));
    assert!(
        memory
            .lock()
            .unwrap()
            .sent
            .iter()
            .all(|payload| !is_write_command(payload[0]))
    );
}
