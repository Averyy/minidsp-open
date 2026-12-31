//! What the client believes about a 2x4 HD, which can't be asked for most of
//! its settings, against what the device really holds.
#[path = "support/fake_hd.rs"]
mod fake_hd;

use fake_hd::{Event, FakeHd, Matches, Memory};
use minidsp::client::{BrokenWrites, ClientError, MiniDspClient};
use minidsp_protocol::{
    biquad::BYPASS,
    commands::*,
    default_preset::default_preset_image_for_dsp,
    device::{dsp::FirFilter, probe::identify},
    dialect::Dialect,
    snapshot::{
        PARTLY_WRITTEN_TOKEN, UNFINISHED_COPY_TOKEN, UNFINISHED_RESET_TOKEN, UNFINISHED_SAVE_TOKEN,
        is_unfinished,
    },
    status::{BiquadCoeffs, ConfigReadbackSource},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Semaphore;

async fn connect_to(memory: &Arc<Mutex<Memory>>) -> MiniDspClient {
    let acks = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS));
    let client = MiniDspClient::connect(FakeHd::connect(memory, &acks)).await;
    client.unwrap()
}

/// The hardware ids and DSP version of a 2x4 HD, and of a Flex, which has the same settings.
const HD: (u8, u8) = (10, 100);
const FLEX: (u8, u8) = (27, 100);

async fn connect() -> (MiniDspClient, Arc<Mutex<Memory>>) {
    connect_model(HD).await
}

async fn connect_model(model: (u8, u8)) -> (MiniDspClient, Arc<Mutex<Memory>>) {
    let memory = Arc::new(Mutex::new(Memory::default()));
    {
        let mut memory = memory.lock().unwrap();
        memory.model = Some(model);
        memory.master = [40, 0];
        memory.nuisance = Some(plays_torn);
    }
    (connect_to(&memory).await, memory)
}

/// The compressor ratio of the first output, which the device doesn't report,
/// and how it is known.
async fn ratio(client: &MiniDspClient) -> (f32, ConfigReadbackSource) {
    let config = client.read_device_config().await.unwrap();
    let fields = config.readback.unwrap().fields;
    let mut fields = fields.into_iter();
    let field = fields.find(|field| field.path == "outputs.0.compressor.ratio");
    let compressor = config.outputs[0].compressor.as_ref().unwrap();
    (compressor.ratio, field.unwrap().source)
}

/// Whether the device's stored presets can't be read, and what is known then about
/// a setting that nobody has changed since they were loaded.
const HIDDEN_OR_READ: [(bool, ConfigReadbackSource); 2] = [
    (true, ConfigReadbackSource::Default),
    (false, ConfigReadbackSource::Device),
];

#[tokio::test(start_paused = true)]
async fn only_saved_values_survive_a_preset_switch() {
    for (hidden, unchanged) in HIDDEN_OR_READ {
        let (client, memory) = connect().await;
        memory.lock().unwrap().hides_presets = hidden;
        let output = identify(10, 100).dsp_table.unwrap().outputs[0];
        let addr = output.compressor.unwrap().ratio;
        client.write_dsp(addr, 2.0, true).await.unwrap();
        client.write_dsp(addr, 8.0, false).await.unwrap();
        assert_eq!(ratio(&client).await, (8.0, ConfigReadbackSource::Shadow));

        client.set_config(1).await.unwrap();
        client.set_config(0).await.unwrap();
        assert_eq!(ratio(&client).await, (2.0, unchanged));
    }
}

#[tokio::test(start_paused = true)]
async fn everything_another_program_saved_is_shown() {
    let (client, memory) = connect().await;
    let table = identify(10, 100).dsp_table.unwrap();
    let (input, output) = (table.inputs[0], table.outputs[1]);
    let filter = input.peq[9].addr;
    let compressor = output.compressor.unwrap();
    let route = table.routing.route(0, 1).unwrap();
    let coefficients = [0.5f32, 0.25, 0.0, 0.0, 0.0];
    for (bypassed, taps) in [(true, 8u32), (false, 6)] {
        {
            let mut memory = memory.lock().unwrap();
            let words = coefficients.map(f32::to_bits);
            let words = (filter..).zip(words).chain([
                (route.status, 2 - u32::from(bypassed)),
                (route.gain.unwrap(), (-3.3f32).to_bits()),
                (compressor.ratio, 7.5f32.to_bits()),
                (output.fir.unwrap().taps_count, taps),
            ]);
            let stored = memory.stored.entry(0).or_default();
            stored.extend(words.map(|(addr, word)| (addr, word.to_le_bytes())));
            memory.bypassed.insert((0, filter), bypassed);
            memory.load_preset(0);
        }
        let config = client.read_device_config().await.unwrap();
        assert!(config.readback.unwrap().complete);
        let shown = &config.inputs[0].peq[9];
        assert_eq!(shown.coeff, BiquadCoeffs::from_array(&coefficients));
        assert_eq!(shown.bypass, bypassed);
        let shown = &config.inputs[0].routing[1];
        assert_eq!((shown.enabled, shown.gain_db), (!bypassed, Some(-3.3)));
        assert_eq!(config.outputs[1].compressor.as_ref().unwrap().ratio, 7.5);

        let backup = client.capture_device_snapshot().await.unwrap();
        assert!(backup.presets.iter().all(|preset| preset.complete));
        let selector = &backup.presets[0].shadow.as_ref().unwrap().selector;
        let shown = selector[&output.fir.unwrap().taps_count];
        assert_eq!(u32::from(shown), taps);
    }
}

#[tokio::test(start_paused = true)]
async fn what_another_program_set_is_shown() {
    let (client, memory) = connect().await;
    let output = identify(10, 100).dsp_table.unwrap().outputs[0];
    let (fir, compressor) = (output.fir.unwrap(), output.compressor.unwrap());
    client.set_channel_mute(output.mute, false).await.unwrap();
    client.set_status_bypass(fir.bypass, true).await.unwrap();
    for (switch, db) in [(1u32, -6.0f32), (2, 0.0)] {
        for (addr, word) in [
            (output.mute, switch),
            (fir.bypass, 4 - switch),
            (compressor.bypass, 4 - switch),
            (output.gain, db.to_bits()),
        ] {
            let mut memory = memory.lock().unwrap();
            memory.ram.insert(addr, word.to_le_bytes());
        }
        let shown = &client.read_device_config().await.unwrap().outputs[0];
        assert_eq!((shown.mute, shown.gain), (switch == 1, db));
        assert_eq!(shown.fir.as_ref().unwrap().bypass, switch == 1);
        assert_eq!(shown.compressor.as_ref().unwrap().bypass, switch == 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_answer_does_not_cost_what_is_known_about_the_device() {
    let (client, memory) = connect().await;
    let output = identify(10, 100).dsp_table.unwrap().outputs[0];
    let addr = output.compressor.unwrap().ratio;
    client.write_dsp(addr, 8.0, false).await.unwrap();
    let token = client.queue().snapshot_token();
    assert!(token.is_some());

    for slow in [
        (|command| command[0] == CMD_READ_FLASH) as fn(&[u8]) -> bool,
        |command| command[0] == CMD_READ_FLOATS,
    ] {
        memory.lock().unwrap().slow = Some((slow, Duration::from_millis(3300)));
        client.poll_active_preset().await.unwrap();
        client.get_status_summary().await.unwrap();
        memory.lock().unwrap().slow = None;
        assert_eq!(client.queue().snapshot_token(), token);
        assert_eq!(ratio(&client).await, (8.0, ConfigReadbackSource::Shadow));
    }
}

#[tokio::test(start_paused = true)]
async fn unreadable_levels_hold_up_neither_the_status_nor_a_mute() {
    let meters = identify(10, 100).dsp_table.unwrap().meters;
    for spoil in [
        (|memory, _| memory.garbled = Some(CMD_READ_FLOATS)) as fn(&mut Memory, &[u16]),
        |memory, meters| {
            for &addr in meters {
                memory.ram.insert(addr, f32::NAN.to_le_bytes());
            }
        },
        |memory, _| {
            memory.slow = Some((|sent| sent[0] == CMD_READ_FLOATS, Duration::from_secs(3600)));
        },
        |memory, _| {
            memory.slow = Some((
                |sent| sent[0] == CMD_READ_FLOATS && sent[3] > 1,
                Duration::from_secs(3600),
            ));
        },
    ] {
        let (client, memory) = connect().await;
        spoil(
            &mut memory.lock().unwrap(),
            &[meters.input, meters.output].concat(),
        );
        client.get_status_summary().await.unwrap();

        let started = tokio::time::Instant::now();
        let status = client.get_status_summary().await.unwrap();
        assert!(status.input_levels.iter().all(|&level| level == -140.0));
        assert!(started.elapsed() < Duration::from_secs(10));

        let polling = async {
            loop {
                client.get_status_summary_polled().await.unwrap();
            }
        };
        let started = tokio::time::Instant::now();
        tokio::select! {
            result = client.set_mute(true) => result.unwrap(),
            () = polling => unreachable!(),
        }
        assert_eq!(memory.lock().unwrap().master[1], 1);
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}

#[tokio::test(start_paused = true)]
async fn a_preset_changed_on_the_device_and_back_is_noticed() {
    let output = identify(10, 100).dsp_table.unwrap().outputs[0];
    let addr = output.compressor.unwrap().ratio;
    for ((hidden, unchanged), announced) in HIDDEN_OR_READ.into_iter().zip([false, true]) {
        let (client, memory) = connect().await;
        memory.lock().unwrap().hides_presets = hidden;
        client.write_dsp(addr, 8.0, false).await.unwrap();
        assert_eq!(ratio(&client).await, (8.0, ConfigReadbackSource::Shadow));
        let token = client.queue().snapshot_token();
        if announced {
            let mut memory = memory.lock().unwrap();
            memory.load_preset(0);
            memory.unsolicited.push(vec![RESP_PRESET_COMPLETE]);
        } else {
            memory.lock().unwrap().load_preset(1);
            client.poll_active_preset().await.unwrap();
            memory.lock().unwrap().load_preset(0);
        }
        client.poll_active_preset().await.unwrap();
        assert_ne!(client.queue().snapshot_token(), token);
        assert_eq!(ratio(&client).await, (4.0, unchanged));
    }
}

#[tokio::test(start_paused = true)]
async fn a_write_during_a_preset_switch_lands_in_the_new_preset() {
    let (client, memory) = connect().await;
    let client = Arc::new(client);
    let mute = identify(10, 100).dsp_table.unwrap().outputs[0].mute;
    memory.lock().unwrap().slow_switch = 5;
    let switching = {
        let client = client.clone();
        tokio::spawn(async move { client.set_config(1).await })
    };
    while !memory
        .lock()
        .unwrap()
        .sent
        .iter()
        .any(|payload| payload[0] == CMD_SET_CONFIG)
    {
        tokio::task::yield_now().await;
    }
    client.set_channel_mute(mute, true).await.unwrap();
    switching.await.unwrap().unwrap();
    let memory = memory.lock().unwrap();
    assert!(!memory.stored.contains_key(&0));
    assert_eq!(memory.stored[&1][&mute], [1, 0, 0, 0]);
}

#[tokio::test(start_paused = true)]
async fn filters_set_during_a_measurement_are_not_switched_back() {
    let (client, memory) = connect().await;
    let peq = identify(10, 100).dsp_table.unwrap().inputs[0].peq;
    client.reset_all_peq_to_defaults().await.unwrap();
    client.bypass_filter(peq[0].addr, true).await.unwrap();
    client.enter_measurement_mode().await.unwrap();
    client.bypass_filter(peq[0].addr, false).await.unwrap();
    client.restore_measurement_mode().await.unwrap();
    assert!(memory.lock().unwrap().bypassed.values().all(|&on| !on));

    client.enter_measurement_mode().await.unwrap();
    client.reset_active_preset_to_defaults().await.unwrap();
    client.enter_measurement_mode().await.unwrap();
}

/// Some of them can be much louder than all of them together.
#[tokio::test(start_paused = true)]
async fn a_filter_reset_never_plays_only_some_of_the_old_filters() {
    let (client, memory) = connect().await;
    let peq = identify(10, 100).dsp_table.unwrap().inputs[0].peq;
    let old = [2.0, 0.0, 0.0, 0.0, 0.0];
    for band in peq {
        client.write_biquad(band.addr, &old).await.unwrap();
    }
    let mut replay = Memory::default();
    {
        let mut memory = memory.lock().unwrap();
        replay.ram.clone_from(&memory.ram);
        memory.sent.clear();
    }
    client.reset_all_peq_to_defaults().await.unwrap();
    let sent = std::mem::take(&mut memory.lock().unwrap().sent);
    let playing = sent.iter().map(|payload| {
        replay.answer(payload);
        let is_old = |addr| replay.ram[&addr] == old[0].to_le_bytes();
        let is_on = |addr| replay.bypassed.get(&(0, addr)) != Some(&true);
        peq.iter()
            .filter(|band| is_old(band.addr) && is_on(band.addr))
            .count()
    });
    let mut playing: Vec<_> = playing.collect();
    playing.dedup();
    assert_eq!(playing, [peq.len(), 0]);
}

#[tokio::test(start_paused = true)]
async fn a_measurement_is_neither_copied_nor_exported() {
    let (client, memory) = connect().await;
    client.reset_all_peq_to_defaults().await.unwrap();
    client.enter_measurement_mode().await.unwrap();
    memory.lock().unwrap().sent.clear();
    assert!(matches!(
        client.copy_preset_verified().await,
        Err(ClientError::Conflict(_))
    ));
    assert!(matches!(
        client.capture_device_snapshot().await,
        Err(ClientError::Conflict(_))
    ));
    assert!(matches!(
        client.learn_device_snapshot().await,
        Err(ClientError::Conflict(_))
    ));
    assert!(
        memory
            .lock()
            .unwrap()
            .sent
            .iter()
            .all(|payload| !is_write_command(payload[0]))
    );
    client.restore_measurement_mode().await.unwrap();
    client.copy_preset_verified().await.unwrap();
    client.capture_device_snapshot().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn filter_writes_and_measurements_at_once_do_not_block_each_other() {
    let (client, _memory) = connect().await;
    let client = Arc::new(client);
    client.reset_all_peq_to_defaults().await.unwrap();
    let writer = {
        let client = client.clone();
        let addr = identify(10, 100).dsp_table.unwrap().inputs[0].peq[0].addr;
        tokio::spawn(async move {
            for _ in 0..2000 {
                client.bypass_filter(addr, false).await.unwrap();
            }
        })
    };
    let measuring = tokio::spawn(async move {
        for _ in 0..200 {
            client.enter_measurement_mode().await.ok();
            client.restore_measurement_mode().await.ok();
        }
    });
    tokio::time::timeout(Duration::from_secs(60), async {
        writer.await.unwrap();
        measuring.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn measurement_mode_only_borrows_the_bypass_switches() {
    let (client, memory) = connect().await;
    memory.lock().unwrap().hides_presets = true;
    let peq = identify(10, 100).dsp_table.unwrap().inputs[0].peq;
    assert!(matches!(
        client.enter_measurement_mode().await,
        Err(ClientError::Conflict(_))
    ));
    assert!(memory.lock().unwrap().bypassed.is_empty());

    client.reset_all_peq_to_defaults().await.unwrap();
    client.bypass_filter(peq[3].addr, true).await.unwrap();
    let before = memory.lock().unwrap().bypassed.clone();
    memory.lock().unwrap().sent.clear();

    client.enter_measurement_mode().await.unwrap();
    assert!(memory.lock().unwrap().bypassed.values().all(|&on| on));
    assert!(matches!(
        client.enter_measurement_mode().await,
        Err(ClientError::Conflict(_))
    ));

    client.set_config(1).await.unwrap();
    assert!(matches!(
        client.restore_measurement_mode().await,
        Err(ClientError::Conflict(_))
    ));
    client.set_config(0).await.unwrap();
    memory.lock().unwrap().refuse_command = Some(CMD_BYPASS_FILTER);
    assert!(client.restore_measurement_mode().await.is_err());
    memory.lock().unwrap().refuse_command = None;
    client.restore_measurement_mode().await.unwrap();

    let memory = memory.lock().unwrap();
    assert_eq!(memory.bypassed, before);
    assert!(
        memory
            .sent
            .iter()
            .all(|payload| payload[0] != CMD_WRITE_BIQUAD)
    );
}

#[tokio::test(start_paused = true)]
async fn values_that_are_not_numbers_are_refused_before_any_write() {
    let (client, memory) = connect().await;
    let table = identify(10, 100).dsp_table.unwrap();
    memory.lock().unwrap().sent.clear();
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(client.set_volume_db(bad).await.is_err());
        assert!(
            client
                .set_channel_gain(table.outputs[0].gain, bad, true)
                .await
                .is_err()
        );
        assert!(
            client
                .write_biquad(table.inputs[0].peq[0].addr, &[1.0, 0.0, bad, 0.0, 0.0])
                .await
                .is_err()
        );
    }
    assert!(memory.lock().unwrap().sent.iter().all(|payload| {
        ![CMD_WRITE_DSP, CMD_WRITE_BIQUAD, CMD_SET_VOLUME].contains(&payload[0])
    }));
    client.set_volume_db(30.0).await.unwrap();
    assert_eq!(memory.lock().unwrap().master[0], 60);
}

#[tokio::test(start_paused = true)]
async fn an_inverted_output_is_part_of_the_saved_preset() {
    let (client, _memory) = connect().await;
    let polarity = identify(10, 100).dsp_table.unwrap().outputs[0]
        .polarity
        .unwrap();
    client.set_invert(polarity, true).await.unwrap();
    client.set_config(1).await.unwrap();
    let presets = client.export_shadow_state().await.presets;
    assert_eq!(presets[&0].selector.get(&polarity), Some(&1));
}

#[tokio::test(start_paused = true)]
async fn an_error_reply_is_neither_an_identity_nor_a_finished_copy() {
    let (client, memory) = connect().await;
    {
        let mut memory = memory.lock().unwrap();
        memory.hides_presets = true;
        memory.refuse_command = Some(CMD_COPY_PRESET);
    }
    assert!(client.copy_preset_verified().await.is_err());

    memory.lock().unwrap().refuse_command = Some(CMD_READ_FLASH);
    let acks = Arc::new(Semaphore::new(1));
    let second = MiniDspClient::connect(FakeHd::connect(&memory, &acks)).await;
    assert!(second.is_err());
}

fn first_fir() -> FirFilter {
    identify(10, 100).dsp_table.unwrap().outputs[0].fir.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_fir_filter_is_complete_although_an_answer_got_lost() {
    let (client, memory) = connect().await;
    let taps: Vec<f32> = (0..40u8).map(|tap| f32::from(tap) / 40.0).collect();
    memory.lock().unwrap().event = Some((
        |sent| sent[0] == CMD_FIR_LOAD_DATA,
        |memory| memory.lose_answer = true,
    ));
    client
        .load_fir_coefficients(first_fir(), &taps)
        .await
        .unwrap();
    let stored = &memory.lock().unwrap().stored[&0];
    let loaded = (first_fir().data_start..).map(|addr| f32::from_le_bytes(stored[&addr]));
    assert!(loaded.take(40).eq(taps));
}

#[tokio::test(start_paused = true)]
async fn a_fir_filter_is_complete_although_someone_reads_the_levels() {
    let (client, memory) = connect().await;
    let taps: Vec<f32> = (0..40u8).map(|tap| f32::from(tap) / 40.0).collect();
    let read_levels = async {
        loop {
            client.get_master_status().await.unwrap();
        }
    };
    tokio::select! {
        loaded = client.load_fir_coefficients(first_fir(), &taps) => loaded.unwrap(),
        () = read_levels => {}
    }
    let stored = &memory.lock().unwrap().stored[&0];
    let loaded = (first_fir().data_start..).map(|addr| f32::from_le_bytes(stored[&addr]));
    assert!(loaded.take(40).eq(taps));
}

#[tokio::test(start_paused = true)]
async fn a_fir_load_leaves_the_mute_as_people_want_it() {
    for (mutes_itself, muted_before, pressed_on_the_remote, muted_after) in [
        (true, false, false, false),
        (true, true, false, true),
        (false, false, true, true),
    ] {
        let (client, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            memory.mutes_for_fir = mutes_itself;
            memory.master[1] = muted_before.into();
            memory.event = pressed_on_the_remote.then_some((
                |sent| sent[0] == CMD_RELOAD_DSP_PARAM,
                |memory| memory.master[1] = 1,
            ));
        }
        client
            .load_fir_coefficients(first_fir(), &[0.5; 40])
            .await
            .unwrap();
        assert_eq!(memory.lock().unwrap().master[1], muted_after.into());
    }
}

#[tokio::test(start_paused = true)]
async fn a_mute_asked_for_during_a_fir_load_stays() {
    let (client, memory) = connect().await;
    memory.lock().unwrap().mutes_for_fir = true;
    let mute = async {
        let loading = |sent: &Vec<u8>| sent[0] == CMD_FIR_LOAD_DATA;
        while !memory.lock().unwrap().sent.iter().any(loading) {
            tokio::task::yield_now().await;
        }
        client.set_mute(true).await
    };
    let load = client.load_fir_coefficients(first_fir(), &[0.5; 40]);
    let (load, mute) = tokio::join!(load, mute);
    load.and(mute).unwrap();
    assert_eq!(memory.lock().unwrap().master[1], 1);
}

#[tokio::test(start_paused = true)]
async fn a_fir_filter_that_is_only_partly_there_is_not_heard() {
    for (refused, muted) in [
        (CMD_FIR_LOAD_START, false),
        (CMD_FIR_LOAD_DATA, true),
        (CMD_RELOAD_DSP_PARAM, true),
    ] {
        let (client, memory) = connect().await;
        memory.lock().unwrap().hides_presets = true;
        client.reset_active_preset_to_defaults().await.unwrap();
        memory.lock().unwrap().refuse_command = Some(refused);
        let load = client.load_fir_coefficients(first_fir(), &[0.5; 40]);
        let error = load.await.unwrap_err().to_string();
        assert_eq!(error.contains("was muted"), muted, "{error}");
        assert_eq!(memory.lock().unwrap().master[1], muted.into());
        let backup = client.capture_device_snapshot().await.unwrap();
        assert_eq!(backup.presets[0].complete, !muted);
    }
}

#[tokio::test(start_paused = true)]
async fn the_device_is_muted_before_it_plays_a_broken_fir_filter() {
    let (client, memory) = connect().await;
    memory.lock().unwrap().event = Some((
        |sent| sent[0] == CMD_FIR_LOAD_DATA,
        |memory| memory.refuse_command = Some(CMD_FIR_LOAD_DATA),
    ));
    let load = client.load_fir_coefficients(first_fir(), &[0.5; 40]);
    load.await.unwrap_err();
    let sent = &memory.lock().unwrap().sent;
    let first = |command| sent.iter().position(|sent| sent[0] == command);
    assert!(first(CMD_SET_MUTE).unwrap() < first(CMD_RELOAD_DSP_PARAM).unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_job_of_several_writes_stops_when_someone_selects_another_preset() {
    let jobs: [(&str, Matches); 4] = [
        ("load a FIR filter", |sent| sent[0] == CMD_FIR_LOAD_DATA),
        ("reset the filters", |sent| sent[0] == CMD_WRITE_BIQUAD),
        ("measure", |sent| sent[0] == CMD_BYPASS_FILTER),
        ("learn", |sent| sent[0] == CMD_READ_FLOATS),
    ];
    let announced: Event = |memory| {
        memory.load_preset(3);
        memory.unsolicited.push(vec![RESP_PRESET_COMPLETE, 3]);
    };
    let unannounced: Event = |memory| memory.load_preset(3);
    for (job, begun) in jobs {
        for (selected, writes_behind_it) in [(announced, 1), (unannounced, usize::MAX)] {
            let (client, memory) = connect().await;
            client.reset_all_peq_to_defaults().await.unwrap();
            {
                let mut memory = memory.lock().unwrap();
                memory.hides_presets = job == "learn";
                memory.sent.clear();
                memory.event = Some((begun, selected));
            }
            let done = match job {
                "load a FIR filter" => client.load_fir_coefficients(first_fir(), &[0.5; 99]).await,
                "reset the filters" => client.reset_all_peq_to_defaults().await.map(drop),
                "learn" => client.learn_device_snapshot().await.map(drop),
                _ => client.enter_measurement_mode().await,
            };
            let error = done.unwrap_err().to_string();
            assert!(error.contains("switched to preset 3"), "{job}: {error}");
            let sent = &memory.lock().unwrap().sent;
            let begun_at = sent.iter().position(|sent| begun(sent)).unwrap();
            let writes = [CMD_FIR_LOAD_DATA, CMD_WRITE_BIQUAD, CMD_BYPASS_FILTER];
            let behind = sent[begun_at + 1..]
                .iter()
                .filter(|sent| writes.contains(&sent[0]));
            assert!(behind.count() <= writes_behind_it, "{job}");
        }
    }
}

const IN_THE_VALUES: Matches = |sent| sent.starts_with(&[CMD_WRITE_FLASH_BLOCK, 0x81]);
const IN_THE_SWITCHES: Matches = |sent| sent.starts_with(&[CMD_WRITE_FLASH_BLOCK, 0x82]);
/// The last packet is shorter than the others.
const AT_THE_END: Matches =
    |sent| sent.starts_with(&[CMD_WRITE_FLASH_BLOCK, 0x82]) && sent.len() < 34;

fn holds_defaults(memory: &Memory, preset: u8) -> bool {
    let image = default_preset_image_for_dsp(100).unwrap();
    let stored = &memory.stored[&preset];
    (0..image.words)
        .all(|addr| stored.get(&addr).copied() == image.word(addr).map(u32::to_le_bytes))
}

/// A filter made of two, where the write of a preset stopped. It could be deafening.
const TORN: [f32; 5] = [1.0002413, -1.9987304, 0.9984908, 1.9987304, -0.9999999];

fn first_filter() -> u16 {
    identify(10, 100).dsp_table.unwrap().outputs[0].peq[0].addr
}

fn store_filter(memory: &mut Memory, preset: u8, coefficients: [f32; 5]) {
    let words = coefficients.map(f32::to_le_bytes);
    let stored = memory.stored.entry(preset).or_default();
    stored.extend((first_filter()..).zip(words));
}

fn mark(memory: &mut Memory, presets: &[usize], token: [u8; 4]) {
    for preset in presets {
        memory.tokens[preset * 4..][..4].copy_from_slice(&token);
    }
}

fn token_of(memory: &Memory, preset: u8) -> [u8; 4] {
    let at = usize::from(preset) * 4;
    memory.tokens[at..at + 4].try_into().unwrap()
}

fn plays_torn(memory: &Memory) -> bool {
    memory.ram.get(&first_filter()) == Some(&TORN[0].to_le_bytes())
}

/// Whether the filter that is in two parts plays, or is stored in any preset.
fn is_torn(memory: &Memory) -> bool {
    let contents = memory.stored.values().chain([&memory.ram]);
    let mut first_words = contents.filter_map(|words| words.get(&first_filter()));
    first_words.any(|word| *word == TORN[0].to_le_bytes())
}

/// As it is when a program is switched off while it saves preset 0.
fn cut_off_a_save(memory: &mut Memory) {
    store_filter(memory, 0, TORN);
    memory.answer(&write_flash_block(BLOCK_PRESET_BYPASS, &[5, 0, 207], true));
    memory.restart();
    assert!(memory.is_dead);
}

#[tokio::test(start_paused = true)]
async fn a_preset_that_is_only_partly_written_is_neither_played_nor_copied() {
    for hides_presets in [false, true] {
        let (client, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            memory.hides_presets = hides_presets;
            store_filter(&mut memory, 0, TORN);
            store_filter(&mut memory, 1, TORN);
            mark(&mut memory, &[0, 1], UNFINISHED_RESET_TOKEN);
        }
        for answer in [
            client.set_config(1).await.map(drop),
            client.load_fir_coefficients(first_fir(), &[0.5; 40]).await,
            client.copy_preset_verified().await,
        ] {
            assert!(matches!(answer, Err(ClientError::Conflict(_))));
        }
        let memory = memory.lock().unwrap();
        assert!(memory.ram.is_empty());
        assert!(memory.stored.keys().all(|preset| *preset < 2));
    }
}

#[tokio::test(start_paused = true)]
async fn a_repair_can_break_off_at_any_moment() {
    let moments: [Matches; 5] = [
        |sent| sent[0] == CMD_WRITE_FLASH,
        IN_THE_VALUES,
        IN_THE_SWITCHES,
        |sent| *sent == [CMD_SET_MUTE, 1],
        |sent| sent[0] == CMD_ENTER_BOOTLOADER,
    ];
    for (index, moment) in moments.into_iter().enumerate() {
        for restarts in [false, true] {
            let (mut client, memory) = connect().await;
            {
                let mut memory = memory.lock().unwrap();
                cut_off_a_save(&mut memory);
                store_filter(&mut memory, 2, TORN);
                memory.event = Some((moment, |memory| memory.unplugged = true));
            }
            client.repair_broken_writes().await.unwrap_err();
            {
                let mut memory = memory.lock().unwrap();
                assert!(memory.event.is_none());
                memory.unplugged = false;
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
            if restarts {
                client = connect_to(&memory).await;
            }
            client.repair_broken_writes().await.unwrap();
            let left = client.find_broken_writes().await.unwrap();
            assert!(left.is_in_order());
            assert_eq!(left.given_up, [0, 2]);
            {
                let memory = memory.lock().unwrap();
                assert!(
                    memory.runs_quietly() && !is_torn(&memory),
                    "{index} {restarts}"
                );
                assert!(!memory.was_heard, "{index} {restarts}");
                assert_eq!(memory.master, [40, 1], "{index} {restarts}");
            }
            client.reset_preset_to_defaults(0).await.unwrap();
            if !restarts {
                assert_eq!(memory.lock().unwrap().master, [40, 0], "{index}");
            }
        }
    }
}

/// The connection comes back by itself, and harmless commands are repeated then.
#[tokio::test(start_paused = true)]
async fn a_restart_of_the_device_during_a_repair_is_noticed() {
    let (client, memory) = connect().await;
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    client.set_channel_gain(gain, -6.0, true).await.unwrap();
    {
        let mut memory = memory.lock().unwrap();
        store_filter(&mut memory, 2, TORN);
        mark(&mut memory, &[2], UNFINISHED_RESET_TOKEN);
        memory.event = Some((
            |sent| sent.starts_with(&[CMD_READ_FLASH, 0xFF, 0xA3]),
            |memory| memory.unplugged = true,
        ));
    }
    let restart = async {
        while !memory.lock().unwrap().unplugged {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut memory = memory.lock().unwrap();
        memory.restart();
        memory.unplugged = false;
    };
    let (repaired, ()) = tokio::join!(client.repair_broken_writes(), restart);
    repaired.unwrap();
    let memory = memory.lock().unwrap();
    assert_eq!(
        (memory.preset, memory.ram[&gain]),
        (0, (-6.0f32).to_le_bytes())
    );
}

/// The device begins a block in the preset that is active at that moment, whoever has
/// selected it.
#[tokio::test(start_paused = true)]
async fn a_repair_writes_into_no_preset_that_is_selected_meanwhile() {
    let repair = async |skips| {
        let (client, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            store_filter(&mut memory, 1, TORN);
            store_filter(&mut memory, 3, [0.7, 0.1, 0.0, 0.0, 0.0]);
            let mutes = (0..6).map(|addr| (addr, 1u32.to_le_bytes()));
            memory.stored.get_mut(&3).unwrap().extend(mutes);
            mark(&mut memory, &[1], UNFINISHED_SAVE_TOKEN);
            memory.sent.clear();
            memory.skips = skips;
            memory.event = Some((|_| true, |memory| memory.load_preset(3)));
        }
        let before = memory.lock().unwrap().stored[&3].clone();
        client.repair_broken_writes().await.unwrap();
        let memory = memory.lock().unwrap();
        assert!(!is_torn(&memory));
        assert_eq!(token_of(&memory, 1), PARTLY_WRITTEN_TOKEN);
        assert!(memory.stored[&3] == before, "after {skips} commands");
        if memory.event.is_none() {
            assert_eq!((memory.preset, memory.master), (3, [40, 0]));
            assert!(memory.ram == before, "after {skips} commands");
        }
        let selection = [CMD_SET_CONFIG, 1, PRESET_CHANGE_WITHOUT_RESET];
        let mut sent = memory.sent.iter();
        sent.position(|sent| *sent == selection).unwrap()
    };
    let selection = repair(usize::MAX).await;
    for later in 0..12 {
        repair(selection + later).await;
    }

    let (client, memory) = connect().await;
    {
        let mut memory = memory.lock().unwrap();
        mark(&mut memory, &[1, 2, 3], UNFINISHED_COPY_TOKEN);
        memory.event = Some((
            |sent| sent[0] == CMD_COPY_PRESET,
            |memory| memory.load_preset(2),
        ));
    }
    client.repair_broken_writes().await.unwrap();
    assert_eq!(memory.lock().unwrap().preset, 2);
}

/// After a conversion to 48 kHz, nothing that is known about the device counts any more.
#[tokio::test(start_paused = true)]
async fn a_device_that_comes_back_with_another_firmware_is_not_the_same() {
    let (client, memory) = connect().await;
    memory.lock().unwrap().restart();
    client.get_master_status().await.unwrap();
    {
        let mut memory = memory.lock().unwrap();
        memory.model = Some((10, 99));
        memory.restart();
    }
    client.get_master_status().await.unwrap_err();
    client.get_master_status().await.unwrap_err();
}

/// Another controller began a preset, and the remote control selected a different one
/// while that block was open: before anyone here has looked, or right after the first look.
#[tokio::test(start_paused = true)]
async fn the_selected_preset_plays_after_a_repair() {
    for is_selected_later in [false, true] {
        let (_, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            memory.hides_presets = is_selected_later;
            store_filter(&mut memory, 3, [0.7, 0.1, 0.0, 0.0, 0.0]);
            mark(&mut memory, &[0], UNFINISHED_SAVE_TOKEN);
            memory.answer(&write_flash_block(BLOCK_PRESET_BYPASS, &[5, 0, 207], true));
        }
        let client = connect_to(&memory).await;
        if is_selected_later {
            memory.lock().unwrap().event = Some((
                |sent| sent.starts_with(&[CMD_READ_FLASH, 0xFF, 0xD8]),
                |memory| memory.load_preset(3),
            ));
        } else {
            memory.lock().unwrap().load_preset(3);
            client.end_open_blocks().await.unwrap();
        }
        assert!(memory.lock().unwrap().ram.is_empty());
        client.repair_broken_writes().await.unwrap();
        let memory = memory.lock().unwrap();
        assert_eq!((memory.preset, memory.master), (3, [40, 0]));
        assert!(memory.ram == memory.stored[&3], "{is_selected_later}");
    }
}

/// Whatever the device refuses, a preset that is only partly written keeps a mark and
/// isn't heard.
#[tokio::test(start_paused = true)]
async fn a_refusal_during_a_repair_removes_no_mark() {
    type Case<'a> = (u8, &'a [usize], [u8; 4], Matches, Event);
    let copies = &[1, 2, 3][..];
    let cases: [Case; 5] = [
        (
            3,
            copies,
            UNFINISHED_COPY_TOKEN,
            |_| true,
            |memory| memory.refuse_command = Some(CMD_COPY_PRESET),
        ),
        (
            0,
            &[0],
            UNFINISHED_SAVE_TOKEN,
            |_| true,
            |memory| memory.refuse_command = Some(CMD_WRITE_FLASH_BLOCK),
        ),
        (
            0,
            &[0],
            UNFINISHED_SAVE_TOKEN,
            |_| true,
            |memory| memory.refuse_command = Some(CMD_READ_FLASH_FULL_ADDR),
        ),
        (0, &[0], UNFINISHED_SAVE_TOKEN, IN_THE_VALUES, |memory| {
            memory.refuse_command = Some(CMD_WRITE_FLASH_BLOCK)
        }),
        (0, &[0], UNFINISHED_RESET_TOKEN, IN_THE_VALUES, |memory| {
            memory.refuse_command = Some(CMD_WRITE_FLASH_BLOCK)
        }),
    ];
    for (index, (torn, presets, token, moment, refuse)) in cases.into_iter().enumerate() {
        let (client, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            store_filter(&mut memory, torn, TORN);
            mark(&mut memory, presets, token);
            memory.event = Some((moment, refuse));
        }
        let repaired = client.repair_broken_writes().await;
        assert!(repaired.is_err(), "{index}");
        let selected = client.set_config(torn).await;
        assert!(matches!(selected, Err(ClientError::Conflict(_))), "{index}");
        let _ = client.reset_preset_to_defaults(2).await;
        {
            let mut memory = memory.lock().unwrap();
            assert!(is_unfinished(token_of(&memory, torn)), "{index}");
            assert!(!memory.was_heard, "{index}");
            memory.refuse_command = None;
        }
        client.repair_broken_writes().await.unwrap();
        let memory = memory.lock().unwrap();
        assert!(!is_torn(&memory) && !memory.was_heard, "{index}");
    }
}

/// A device can be too busy to answer.
#[tokio::test(start_paused = true)]
async fn a_question_refused_once_settles_nothing() {
    let questions: [Matches; 2] = [
        |sent| sent[0] == CMD_READ_FLASH_FULL_ADDR,
        |sent| sent[0] == CMD_READ_DSP_VERSION,
    ];
    let commands = [CMD_READ_FLASH_FULL_ADDR, CMD_READ_DSP_VERSION];
    for (question, command) in questions.into_iter().zip(commands) {
        let (client, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            cut_off_a_save(&mut memory);
            memory.refuse_command = Some(command);
            memory.event = Some((question, |memory| memory.refuse_command = None));
        }
        client.repair_broken_writes().await.unwrap();
        let memory = memory.lock().unwrap();
        assert!(memory.runs_quietly() && !is_torn(&memory), "{command:02x}");
        assert_eq!(token_of(&memory, 0), PARTLY_WRITTEN_TOKEN);
    }
}

/// The reset of a preset was cut off, and the first attempt to make it again fails at its
/// very end.
#[tokio::test(start_paused = true)]
async fn a_reset_made_again_in_two_attempts_leaves_nothing_behind() {
    let (client, memory) = connect().await;
    {
        let mut memory = memory.lock().unwrap();
        cut_off_a_save(&mut memory);
        mark(&mut memory, &[0], UNFINISHED_RESET_TOKEN);
        memory.event = Some((
            |sent| sent.starts_with(&[CMD_READ_FLASH, 0xFF, 0xA3]),
            |memory| {
                memory.refuse_command = Some(CMD_READ_FLASH);
                memory.event = Some((
                    |sent| sent[0] == CMD_READ_FLASH,
                    |memory| memory.refuse_command = None,
                ));
            },
        ));
    }
    client.repair_broken_writes().await.unwrap_err();
    client.repair_broken_writes().await.unwrap();
    let memory = memory.lock().unwrap();
    assert!(memory.runs_quietly() && holds_defaults(&memory, 0));
    assert!(!is_unfinished(token_of(&memory, 0)));
    assert_eq!(memory.master, [40, 0]);
}

/// With a block open, not even a restart gets the signal processor to run.
#[tokio::test(start_paused = true)]
async fn a_block_that_the_device_is_too_busy_to_end_is_ended_a_moment_later() {
    const BECOMES_BUSY: Event = |memory| {
        memory.refuse_command = Some(CMD_FINISH_FLASH_BLOCK);
        memory.skips = 1;
        memory.event = Some((
            |sent| sent[0] == CMD_FINISH_FLASH_BLOCK,
            |memory| memory.refuse_command = None,
        ));
    };
    for (hides_presets, refusals) in [(false, 2), (true, 2), (true, 6)] {
        let (client, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            memory.hides_presets = hides_presets;
            cut_off_a_save(&mut memory);
            if hides_presets {
                BECOMES_BUSY(&mut memory);
                memory.skips = refusals - 1;
            } else {
                memory.event = Some((IN_THE_VALUES, BECOMES_BUSY));
            }
        }
        let _ = client.repair_broken_writes().await;
        client.repair_broken_writes().await.unwrap();
        let memory = memory.lock().unwrap();
        assert!(memory.runs_quietly(), "{hides_presets} {refusals}");
        assert_eq!(is_torn(&memory), hides_presets);
        assert_eq!(token_of(&memory, 0), PARTLY_WRITTEN_TOKEN);
    }
}

/// Once a block is ended, a restart or the remote control can get the device to play what
/// was written so far, whether its signal processor stood still until then or not.
#[tokio::test(start_paused = true)]
async fn a_preset_is_not_heard_before_it_is_mended() {
    let events: [Event; 4] = [
        |memory| memory.restart(),
        |memory| memory.load_preset(0),
        |memory| memory.load_preset(1),
        |memory| memory.load_preset(3),
    ];
    for (index, event) in events.into_iter().enumerate() {
        for stood_still in [true, false] {
            let (mut client, memory) = connect().await;
            let written = if stood_still {
                let mut memory = memory.lock().unwrap();
                memory.hides_presets = true;
                cut_off_a_save(&mut memory);
                0
            } else {
                let begun = write_flash_block(BLOCK_PRESET_VALUES, &[0; 32], true);
                client.set_config_with_mode(1, 0).await.unwrap();
                client.begin_block_for(7, &begun).await.unwrap();
                client.unfinished().note_gone(7);
                store_filter(&mut memory.lock().unwrap(), 1, TORN);
                1
            };
            memory.lock().unwrap().event = Some((|sent| sent[0] == CMD_FINISH_FLASH_BLOCK, event));
            if stood_still {
                client = connect_to(&memory).await;
                client.end_open_blocks().await.unwrap();
            }
            if client.repair_broken_writes().await.is_err() {
                client.repair_broken_writes().await.unwrap();
            }
            let memory = memory.lock().unwrap();
            let case = format!("{index} {stood_still}");
            assert!(memory.event.is_none() && !memory.was_heard, "{case}");
            assert_eq!(token_of(&memory, written), PARTLY_WRITTEN_TOKEN, "{case}");
            let is_whole = memory.preset != written;
            assert_eq!(memory.master, [40, u8::from(!is_whole)], "{case}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_old_copy_is_not_finished_over_newer_settings() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let (client, memory) = connect().await;
    {
        let mut memory = memory.lock().unwrap();
        memory.hides_presets = true;
        memory.event = Some((
            |sent| sent[0] == CMD_COPY_PRESET,
            |memory| memory.unplugged = true,
        ));
    }
    client.copy_preset_verified().await.unwrap_err();
    memory.lock().unwrap().unplugged = false;

    let later = connect_to(&memory).await;
    later.reset_preset_to_defaults(1).await.unwrap();
    later.set_channel_gain(gain, -12.0, true).await.unwrap();

    let restarted = connect_to(&memory).await;
    let broken = restarted.find_broken_writes().await.unwrap();
    assert_eq!(broken.copies, [2, 3]);
    restarted.repair_broken_writes().await.unwrap();
    let left = restarted.find_broken_writes().await.unwrap();
    assert!(left.is_in_order());
    assert_eq!(left.given_up, [2, 3]);
    let kept = memory.lock().unwrap().stored[&1][&gain];
    assert_eq!(kept, (-12.0f32).to_le_bytes());
}

#[tokio::test(start_paused = true)]
async fn after_a_silent_start_every_preset_is_checked() {
    for marked in [&[][..], &[3]] {
        let (_, memory) = connect().await;
        {
            let mut memory = memory.lock().unwrap();
            cut_off_a_save(&mut memory);
            mark(&mut memory, marked, UNFINISHED_RESET_TOKEN);
            memory.load_preset(2);
            memory.restart();
        }
        let client = connect_to(&memory).await;
        client.repair_broken_writes().await.unwrap();
        let selected = client.set_config(0).await;
        assert!(matches!(selected, Err(ClientError::Conflict(_))));
        let memory = memory.lock().unwrap();
        assert_eq!((memory.preset, memory.master), (2, [40, 0]));
        assert_eq!(token_of(&memory, 0), PARTLY_WRITTEN_TOKEN);
        assert!(memory.runs_quietly() && !is_torn(&memory), "{marked:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_start_counts_although_an_earlier_one_could_not_be_mended() {
    let (client, memory) = connect_model(FLEX).await;
    {
        let mut memory = memory.lock().unwrap();
        memory.never_says_it_runs = true;
        cut_off_a_save(&mut memory);
    }
    client.repair_broken_writes().await.unwrap();
    memory.lock().unwrap().never_says_it_runs = false;
    client.reset_preset_to_defaults(0).await.unwrap();
    cut_off_a_save(&mut memory.lock().unwrap());
    client.repair_broken_writes().await.unwrap();
    let memory = memory.lock().unwrap();
    assert!(memory.runs_quietly() && !is_torn(&memory) && !memory.was_heard);
}

#[tokio::test(start_paused = true)]
async fn an_unmute_someone_asked_for_survives_the_repair_of_another_preset() {
    let (client, memory) = connect().await;
    mark(&mut memory.lock().unwrap(), &[0], UNFINISHED_SAVE_TOKEN);
    client.repair_broken_writes().await.unwrap();
    assert_eq!(memory.lock().unwrap().master, [40, 1]);
    client.set_mute(false).await.unwrap();
    mark(&mut memory.lock().unwrap(), &[2], UNFINISHED_RESET_TOKEN);
    client.repair_broken_writes().await.unwrap();
    let memory = memory.lock().unwrap();
    assert!(holds_defaults(&memory, 2));
    assert_eq!((memory.preset, memory.master), (0, [40, 0]));
}

#[tokio::test(start_paused = true)]
async fn a_restart_that_the_device_refuses_is_asked_for_again() {
    let (client, memory) = connect().await;
    {
        let mut memory = memory.lock().unwrap();
        cut_off_a_save(&mut memory);
        memory.refuse_command = Some(CMD_ENTER_BOOTLOADER);
    }
    for _ in 0..3 {
        client.repair_broken_writes().await.unwrap_err();
    }
    memory.lock().unwrap().refuse_command = None;
    client.repair_broken_writes().await.unwrap();
    let memory = memory.lock().unwrap();
    assert!(memory.runs_quietly() && !is_torn(&memory));
}

/// A FIR filter that is on without a single tap.
fn stop_with_a_fir_filter(memory: &mut Memory, preset: u8) {
    let fir = first_fir();
    let too_short = [(fir.taps_count, [0; 4]), (fir.bypass, [2, 0, 0, 0])];
    memory.stored.insert(preset, too_short.into());
}

/// It would stop it again after every restart.
#[tokio::test(start_paused = true)]
async fn a_fir_filter_that_stops_the_signal_processor_is_switched_off() {
    for has_run in [false, true] {
        let (client, memory) = connect().await;
        client.repair_broken_writes().await.unwrap();
        {
            let mut memory = memory.lock().unwrap();
            stop_with_a_fir_filter(&mut memory, 0);
            if has_run {
                memory.load_preset(0);
            } else {
                memory.restart();
            }
            assert!(memory.is_dead);
            memory.sent.clear();
        }
        client.repair_broken_writes().await.unwrap();
        {
            let memory = memory.lock().unwrap();
            let restarts = memory
                .sent
                .iter()
                .filter(|sent| sent[0] == CMD_ENTER_BOOTLOADER);
            assert_eq!(restarts.count(), 1);
            assert_eq!(memory.stored[&0][&first_fir().bypass], [3, 0, 0, 0]);
            assert_eq!(token_of(&memory, 0), PARTLY_WRITTEN_TOKEN);
            assert_eq!(memory.master, [40, 1]);
        }
        client.set_config(1).await.unwrap();
        client.repair_broken_writes().await.unwrap();
        let memory = memory.lock().unwrap();
        assert!(memory.runs_quietly());
        assert_eq!((memory.preset, memory.master), (1, [40, 0]));
    }
}

/// With another preset, or once that one is written anew, the device plays again. Nobody can
/// say of every model whether it runs.
#[tokio::test(start_paused = true)]
async fn a_preset_that_stops_the_signal_processor_is_left_by_a_restart() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    for (model, leaves) in [(HD, true), (HD, false), (FLEX, true), (FLEX, false)] {
        let (_, memory) = connect_model(model).await;
        {
            let mut memory = memory.lock().unwrap();
            memory.hides_presets = true;
            stop_with_a_fir_filter(&mut memory, 0);
            memory.restart();
            assert!(memory.is_dead);
        }
        let client = connect_to(&memory).await;
        let repaired = client.repair_broken_writes().await;
        assert_eq!(repaired.is_err(), model == HD);
        let loaded = client.set_config(0).await;
        assert!(matches!(loaded, Err(ClientError::Conflict(_))));
        if model == HD {
            let changed = client.set_channel_gain(gain, -6.0, true).await;
            assert!(matches!(changed, Err(ClientError::Conflict(_))));
        }
        if leaves {
            client.set_config(1).await.unwrap();
        } else {
            client.reset_preset_to_defaults(0).await.unwrap();
        }
        let memory = memory.lock().unwrap();
        assert!(memory.runs_quietly());
        assert_eq!((memory.preset, memory.master), (u8::from(leaves), [40, 0]));
    }
}

/// A device that refuses a reset halfway is left with a preset that is part old
/// and part new.
#[tokio::test(start_paused = true)]
async fn a_failed_reset_of_another_preset_leaves_the_device_usable() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let filter = first_filter();
    let boost = [1.0002413, -1.9987304, 0.9984908, 1.9987304, -0.9987321];
    let refuse: Event = |memory| memory.refuse_command = Some(CMD_WRITE_FLASH_BLOCK);
    for event in [None, Some((IN_THE_VALUES, refuse))] {
        let (client, memory) = connect().await;
        client.set_config(2).await.unwrap();
        client.write_biquad(filter, &boost).await.unwrap();
        client.set_config(1).await.unwrap();
        client.set_channel_gain(gain, -9.0, true).await.unwrap();
        client.set_config(0).await.unwrap();
        client.set_channel_gain(gain, -6.0, true).await.unwrap();
        {
            let mut memory = memory.lock().unwrap();
            if event.is_none() {
                refuse(&mut memory);
            }
            memory.event = event;
        }
        let token = token_of(&memory.lock().unwrap(), 2);
        client.reset_preset_to_defaults(2).await.unwrap_err();
        {
            let memory = memory.lock().unwrap();
            assert_eq!((memory.preset, memory.master), (0, [40, 0]));
            assert_eq!(memory.ram[&gain], (-6.0f32).to_le_bytes());
            assert_eq!(memory.stored[&2][&filter], boost[0].to_le_bytes());
            let is_untouched = token_of(&memory, 2) == token;
            assert_eq!(is_untouched, event.is_none());
        }
        let broken = client.find_broken_writes().await.unwrap();
        assert_eq!(broken.is_in_order(), event.is_none());
        client.set_config(1).await.unwrap();
        assert_eq!(memory.lock().unwrap().ram[&gain], (-9.0f32).to_le_bytes());
        memory.lock().unwrap().refuse_command = None;
        client.repair_broken_writes().await.unwrap();
        client.set_config(2).await.unwrap();
        let playing = if event.is_none() { boost } else { BYPASS };
        assert_eq!(
            memory.lock().unwrap().ram[&filter],
            playing[0].to_le_bytes()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_preset_that_was_only_selected_is_loaded_when_it_is_asked_for() {
    let (client, memory) = connect().await;
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    client.set_channel_gain(gain, -6.0, true).await.unwrap();
    client.set_config(1).await.unwrap();
    let only_select = PRESET_CHANGE_WITHOUT_RESET;
    client.set_config_with_mode(0, only_select).await.unwrap();
    assert!(!memory.lock().unwrap().ram.contains_key(&gain));
    client.set_config(0).await.unwrap();
    assert_eq!(memory.lock().unwrap().ram[&gain], (-6.0f32).to_le_bytes());
}

#[tokio::test(start_paused = true)]
async fn the_active_preset_is_copied_to_all_others() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    for (active, hides_presets) in [(0, false), (0, true), (2, false)] {
        let (client, memory) = connect().await;
        memory.lock().unwrap().hides_presets = hides_presets;
        for preset in [1, 3, 0, 2, active] {
            client.set_config(preset).await.unwrap();
            let db = -1.0 - f32::from(preset);
            client.set_channel_gain(gain, db, true).await.unwrap();
        }
        memory.lock().unwrap().event = Some((
            |sent| matches!(sent[0], CMD_COPY_PRESET | CMD_SET_CONFIG),
            |memory| memory.master[0] = 60,
        ));
        client.copy_preset_verified().await.unwrap();
        let memory = memory.lock().unwrap();
        let copied_itself = memory.sent.iter().any(|sent| sent[0] == CMD_COPY_PRESET);
        assert_eq!(copied_itself, hides_presets);
        assert_eq!((memory.preset, memory.master), (active, [60, 0]));
        let wanted = (-1.0 - f32::from(active)).to_le_bytes();
        for preset in 0..4 {
            assert_eq!(
                memory.stored[&preset][&gain], wanted,
                "{active} to {preset}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_copy_cut_off_by_a_power_failure_is_finished_later() {
    let (client, memory) = connect().await;
    memory.lock().unwrap().hides_presets = true;
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    client.set_channel_gain(gain, -6.0, true).await.unwrap();
    memory.lock().unwrap().event = Some((
        |sent| sent[0] == CMD_COPY_PRESET,
        |memory| {
            memory.stored.remove(&3);
            memory.unplugged = true;
        },
    ));
    client.copy_preset_verified().await.unwrap_err();
    {
        let mut memory = memory.lock().unwrap();
        memory.unplugged = false;
        memory.load_preset(3);
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let broken = client.find_broken_writes().await.unwrap();
    assert_eq!(broken.copies, [1, 2, 3]);
    client.repair_broken_writes().await.unwrap();
    let left = client.find_broken_writes().await.unwrap();
    assert_eq!(left, BrokenWrites::default());
    let memory = memory.lock().unwrap();
    let copied = (-6.0f32).to_le_bytes();
    assert_eq!(memory.stored[&3][&gain], copied);
    assert_eq!((memory.preset, memory.ram[&gain]), (3, copied));
}

#[tokio::test(start_paused = true)]
async fn a_preset_selected_during_a_reset_is_loaded_when_the_reset_is_done() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let in_the_load: Matches = |sent| *sent == [CMD_SET_CONFIG, 1, PRESET_CHANGE_NORMAL];
    let once: Event = |memory| memory.load_preset(3);
    let twice: Event = |memory| {
        memory.load_preset(2);
        memory.load_preset(3);
    };
    for (moment, picked, reset) in [
        (IN_THE_VALUES, once, 1),
        (IN_THE_VALUES, twice, 1),
        (IN_THE_SWITCHES, once, 1),
        (AT_THE_END, once, 0),
        (AT_THE_END, twice, 0),
        (in_the_load, once, 1),
    ] {
        let (client, memory) = connect().await;
        client.set_config(3).await.unwrap();
        client.set_channel_gain(gain, -6.0, true).await.unwrap();
        client.set_config(0).await.unwrap();
        memory.lock().unwrap().event = Some((moment, picked));
        client.reset_preset_to_defaults(reset).await.unwrap();
        let memory = memory.lock().unwrap();
        assert!(memory.runs_quietly());
        assert_eq!(memory.preset, 3);
        assert_eq!(memory.ram[&gain], (-6.0f32).to_le_bytes());
        assert!(holds_defaults(&memory, reset));
        assert!(memory.bypassed.keys().all(|&(preset, _)| preset == reset));
    }

    let (client, memory) = connect().await;
    client.set_config(3).await.unwrap();
    client.set_channel_gain(gain, -6.0, true).await.unwrap();
    client.set_config(0).await.unwrap();
    memory.lock().unwrap().event = Some((IN_THE_VALUES, |memory| memory.load_preset(3)));
    let reset = client.initialize_all_presets_to_defaults(false);
    reset.await.unwrap();
    let memory = memory.lock().unwrap();
    assert_eq!((memory.preset, memory.ram[&gain]), (3, [0; 4]));
    assert!((0..4).all(|preset| holds_defaults(&memory, preset)));
}

#[tokio::test(start_paused = true)]
async fn a_preset_selected_just_before_a_copy_plays_what_was_copied_to_it() {
    let (client, memory) = connect().await;
    memory.lock().unwrap().hides_presets = true;
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    client.set_channel_gain(gain, -6.0, true).await.unwrap();
    memory.lock().unwrap().event = Some((
        |sent| sent[0] == CMD_WRITE_FLASH,
        |memory| memory.load_preset(3),
    ));
    client.copy_preset_verified().await.unwrap();
    let memory = memory.lock().unwrap();
    assert_eq!(memory.preset, 3);
    assert_eq!(memory.ram[&gain], (-6.0f32).to_le_bytes());
}

#[tokio::test(start_paused = true)]
async fn a_reset_cut_off_by_a_power_failure_is_finished_later() {
    for moment in [IN_THE_VALUES, IN_THE_SWITCHES] {
        let (client, memory) = connect().await;
        memory.lock().unwrap().event = Some((moment, |memory| memory.unplugged = true));
        client.reset_preset_to_defaults(2).await.unwrap_err();
        {
            let mut memory = memory.lock().unwrap();
            memory.unplugged = false;
            memory.restart();
            assert!(memory.is_dead);
        }
        let broken = client.find_broken_writes().await.unwrap();
        assert_eq!((&broken.resets[..], broken.is_silent), (&[2][..], true));
        client.repair_broken_writes().await.unwrap();
        let left = client.find_broken_writes().await.unwrap();
        assert_eq!(left, BrokenWrites::default());
        let memory = memory.lock().unwrap();
        assert_eq!(memory.preset, 2);
        assert!(memory.runs_quietly() && holds_defaults(&memory, 2));
    }
}

#[tokio::test(start_paused = true)]
async fn a_backup_says_which_presets_are_written_only_in_part() {
    let (client, memory) = connect().await;
    mark(&mut memory.lock().unwrap(), &[2], UNFINISHED_RESET_TOKEN);
    mark(&mut memory.lock().unwrap(), &[3], PARTLY_WRITTEN_TOKEN);
    let begun = write_flash_block(BLOCK_PRESET_VALUES, &[0; 32], true);
    client.set_config(1).await.unwrap();
    client.begin_block_for(7, &begun).await.unwrap();
    let backup = client.capture_device_snapshot().await.unwrap();
    let presets = backup.presets.iter();
    let complete: Vec<_> = presets.map(|preset| preset.complete).collect();
    assert_eq!(complete, [true, false, false, false]);
}

/// Nobody knows what that program was doing, so the preset may be only partly written.
#[tokio::test(start_paused = true)]
async fn a_device_left_silent_by_another_program_runs_again_but_muted() {
    for hides_presets in [false, true] {
        let (client, memory) = connect().await;
        let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
        client.set_channel_gain(gain, -6.0, true).await.unwrap();
        {
            let mut memory = memory.lock().unwrap();
            memory.hides_presets = hides_presets;
            memory.answer(&write_flash_block(BLOCK_PRESET_BYPASS, &[5, 0, 207], true));
            memory.restart();
            assert!(memory.is_dead);
        }
        client.repair_broken_writes().await.unwrap();
        {
            let memory = memory.lock().unwrap();
            assert!(memory.runs_quietly());
            assert_eq!(memory.ram[&gain], (-6.0f32).to_le_bytes());
            assert_eq!(memory.master, [40, 1]);
            assert_eq!(token_of(&memory, 0), PARTLY_WRITTEN_TOKEN);
        }
        client.set_mute(false).await.unwrap();
        assert!(client.find_broken_writes().await.unwrap().is_in_order());
        client.repair_broken_writes().await.unwrap();
        assert_eq!(memory.lock().unwrap().master, [40, 0]);
    }
}

/// Also if the connection breaks while it is being found out.
#[tokio::test(start_paused = true)]
async fn a_model_that_never_says_that_it_plays_is_left_as_it_was() {
    for breaks_off in [false, true] {
        let (client, memory) = connect_model(FLEX).await;
        let (master, tokens) = {
            let mut memory = memory.lock().unwrap();
            memory.never_says_it_runs = true;
            memory.hides_presets = true;
            memory.event = breaks_off.then_some((
                |sent| sent[0] == CMD_RELOAD_DSP_PARAM,
                |memory| {
                    memory.unplugged = true;
                    memory.lose_answer = true;
                },
            ));
            (memory.master, memory.tokens)
        };
        let mut looked = client.repair_broken_writes().await;
        if breaks_off {
            looked.unwrap_err();
            memory.lock().unwrap().unplugged = false;
            tokio::time::sleep(Duration::from_secs(5)).await;
            looked = client.repair_broken_writes().await;
        }
        looked.unwrap();
        {
            let memory = memory.lock().unwrap();
            assert_eq!((memory.master, memory.tokens), (master, tokens));
        }
        let left = client.find_broken_writes().await.unwrap();
        assert_eq!(left, BrokenWrites::default());
    }
}

#[tokio::test(start_paused = true)]
async fn a_model_that_ignores_superfluous_commands_can_be_reset() {
    let (client, memory) = connect().await;
    let gain = client.profile().dsp_table.unwrap().outputs[0].gain;
    {
        let mut memory = memory.lock().unwrap();
        memory.ignores_superfluous_ends = true;
        let changed = [(gain, (-6.0f32).to_le_bytes())].into();
        memory.stored.insert(1, changed);
    }
    client.reset_preset_to_defaults(1).await.unwrap();
    let memory = memory.lock().unwrap();
    assert_eq!((memory.preset, memory.ram[&gain]), (1, [0; 4]));
}

/// The device may have applied it all the same.
#[tokio::test(start_paused = true)]
async fn a_refused_write_leaves_the_settings_it_names_unknown_and_no_others() {
    let outputs = identify(10, 100).dsp_table.unwrap().outputs;
    let ratio = |output: usize| outputs[output].compressor.unwrap().ratio;
    let linked = |command, addresses: [u16; 2], word: f32| {
        let mut payload = vec![command, 0x81];
        payload.extend(addresses.iter().flat_map(|addr| addr.to_be_bytes()));
        payload.extend(word.to_le_bytes());
        payload
    };
    let filter = outputs[0].peq[0].addr;
    let coefficient = write_dsp(filter + 1, 0.5, true, &Dialect::NEW);
    for (payload, unknown) in [
        (
            write_dsp(ratio(0), 8.0, true, &Dialect::NEW),
            &["outputs.0.compressor.ratio"][..],
        ),
        (
            linked(CMD_WRITE_BIQUAD, [ratio(0), ratio(1)], 8.0),
            &["outputs.0.compressor.ratio", "outputs.1.compressor.ratio"],
        ),
        (coefficient, &["outputs.0.peq.0.coeff"]),
    ] {
        let (client, memory) = connect().await;
        memory.lock().unwrap().hides_presets = true;
        client.write_biquad(filter, &BYPASS).await.unwrap();
        for output in 0..3 {
            client.write_dsp(ratio(output), 2.0, true).await.unwrap();
        }
        client
            .mirror_raw_command_if_success(&payload, &[RESP_ERROR])
            .await;
        let config = client.read_device_config().await.unwrap();
        let fields = config.readback.unwrap().fields.into_iter();
        let written = fields.filter(|field| {
            let path = field.path.as_str();
            path.ends_with("compressor.ratio") && path < "outputs.3"
                || path.starts_with("outputs.0.peq.0.coeff")
        });
        let forgotten: Vec<_> = written
            .filter(|field| field.source != ConfigReadbackSource::Shadow)
            .map(|field| field.path)
            .collect();
        assert_eq!(forgotten, unknown);
    }
}
