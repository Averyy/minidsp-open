#[path = "support/fake_hd.rs"]
mod fake_hd;

use fake_hd::{FakeHd, Memory};
use minidsp::client::{ClientError, MiniDspClient};
use minidsp::snapshot::*;
use minidsp_protocol::{commands::*, device::DeviceProfile, device::probe::identify};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

const SERIAL: u32 = 912345;

/// A complete snapshot holding the default image in every preset, without FIR.
fn snapshot_for(profile: &DeviceProfile, serial: u32) -> DeviceSnapshot {
    let presets = (0..profile.presets)
        .map(|slot| {
            let mut preset = PresetSource::from_default_image(profile)
                .into_preset(slot, Some(RECOVERY_MODIFICATION_TOKEN));
            let shadow = preset.shadow.as_mut().unwrap();
            for fir in snapshot_addresses(profile).fir {
                shadow.selector.insert(fir.taps_count, 0);
            }
            preset.fir_blocks.clear();
            preset
        })
        .collect();
    let (_, source) = profile.sources.sources()[0];
    DeviceSnapshot::assemble(
        profile,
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
            dirac: None,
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
    set_taps(&mut snapshot, 2);
    assert!(check(&snapshot).is_err());
    snapshot.presets[0].fir_blocks.push(SnapshotFirBlock {
        data_start: fir.data_start,
        coefficients: vec![1.0],
    });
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
        let routing = table.routing;
        let mut snapshot = snapshot_for(&profile, SERIAL);
        let preset = &mut snapshot.presets[0];
        let selector = &mut preset.shadow.as_mut().unwrap().selector;
        selector.insert(routing.status_base, 2);
        selector.insert(routing.status_base + 1, 1);
        let ops = restore_plan(&profile, preset);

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
                | RestoreOp::FirClear { addr }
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
        let (status, gain) = (routing.status_base, routing.gain_base);
        assert!(position(gain) < position(status), "on: gain first");
        assert!(position(status + 1) < position(gain + 1), "off: off first");
    }
}

async fn connect() -> (MiniDspClient, Arc<Mutex<Memory>>) {
    let memory = Arc::new(Mutex::new(Memory::default()));
    memory.lock().unwrap().master = [40, 0];
    let client = MiniDspClient::connect(Box::new(FakeHd {
        memory: memory.clone(),
        acks: Arc::new(Semaphore::new(Semaphore::MAX_PERMITS)),
    }))
    .await
    .unwrap();
    (client, memory)
}

#[tokio::test(start_paused = true)]
async fn a_restored_preset_is_on_the_device_and_stays_exportable() {
    let (client, memory) = connect().await;
    let profile = identify(10, 100);
    let output = profile.dsp_table.unwrap().outputs[0];
    let mut snapshot = snapshot_for(&profile, client.serial());
    let shadow = snapshot.presets[0].shadow.as_mut().unwrap();
    shadow.selector.insert(output.polarity.unwrap(), 1);
    shadow.scalar.insert(output.delay.unwrap(), 480);
    shadow.scalar.insert(output.gain, (-12.0f32).to_bits());

    client.restore_device_snapshot(&snapshot).await.unwrap();
    {
        let memory = memory.lock().unwrap();
        let stored = &memory.stored[&0];
        assert_eq!(stored[&output.polarity.unwrap()], [1, 0, 0, 0]);
        assert_eq!(stored[&output.delay.unwrap()], 480u32.to_le_bytes());
        assert_eq!(stored[&output.gain], (-12.0f32).to_le_bytes());
        assert_eq!(memory.master, [40, 0]);
    }

    // Learning can't trust a 2x4 HD's reads, so it must leave these alone.
    let exported = client.learn_device_snapshot().await.unwrap();
    assert_eq!(exported.completeness.issues, Vec::<String>::new());
    snapshot.semantically_matches(&exported).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_restore_that_fails_partway_leaves_the_device_muted() {
    let (client, memory) = connect().await;
    let profile = identify(10, 100);
    memory.lock().unwrap().refuse = Some(profile.dsp_table.unwrap().outputs[2].gain);
    let error = client
        .restore_device_snapshot(&snapshot_for(&profile, client.serial()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("the device stays muted"));
    assert_eq!(memory.lock().unwrap().master[1], 1);
}

#[tokio::test(start_paused = true)]
async fn a_preset_switch_by_remote_stops_a_restore_before_it_fills_another_preset() {
    let (client, memory) = connect().await;
    let profile = identify(10, 100);
    let outputs = profile.dsp_table.unwrap().outputs;
    memory.lock().unwrap().remote_switch = Some((outputs[1].gain, 3));
    let snapshot = snapshot_for(&profile, client.serial());
    let error = client.restore_device_snapshot(&snapshot).await.unwrap_err();
    assert!(error.to_string().contains("left preset 0"), "{error}");
    {
        let memory = memory.lock().unwrap();
        assert_eq!(memory.master[1], 1);
        assert!(memory.stored.get(&3).is_none_or(|words| words.len() <= 1));
        assert_eq!(memory.tokens, [0; 16]);
    }
    let exported = client.capture_device_snapshot().await.unwrap();
    assert!(exported.presets.iter().all(|preset| !preset.complete));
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
