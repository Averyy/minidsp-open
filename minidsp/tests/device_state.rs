//! What the client believes about a 2x4 HD, which can't be asked for most of
//! its settings, against what the device really holds.
#[path = "support/fake_hd.rs"]
mod fake_hd;

use fake_hd::{FakeHd, Memory};
use minidsp::client::{ClientError, MiniDspClient};
use minidsp_protocol::{commands::*, device::probe::identify, status::ConfigReadbackSource};
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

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

async fn output_gain(client: &MiniDspClient, output: usize) -> (f32, ConfigReadbackSource) {
    let config = client.read_device_config().await.unwrap();
    let path = format!("outputs.{output}.gain");
    let source = config
        .readback
        .unwrap()
        .fields
        .into_iter()
        .find(|field| field.path == path)
        .unwrap()
        .source;
    (config.outputs[output].gain, source)
}

#[tokio::test(start_paused = true)]
async fn only_saved_gains_survive_a_preset_switch() {
    let (client, _memory) = connect().await;
    let outputs = identify(10, 100).dsp_table.unwrap().outputs;
    client
        .set_channel_gain_persisted(outputs[0].gain, -6.0)
        .await
        .unwrap();
    client
        .set_channel_gain(outputs[0].gain, -20.0)
        .await
        .unwrap();
    assert_eq!(
        output_gain(&client, 0).await,
        (-20.0, ConfigReadbackSource::Shadow)
    );

    client.set_config(1).await.unwrap();
    client.set_config(0).await.unwrap();
    assert_eq!(
        output_gain(&client, 0).await,
        (-6.0, ConfigReadbackSource::Default)
    );
}

#[tokio::test(start_paused = true)]
async fn a_preset_changed_on_the_device_and_back_is_noticed() {
    let (client, memory) = connect().await;
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    for announced in [false, true] {
        client.set_channel_gain(gain, -20.0).await.unwrap();
        assert_eq!(
            output_gain(&client, 0).await.1,
            ConfigReadbackSource::Shadow
        );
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
        assert_eq!(
            output_gain(&client, 0).await.1,
            ConfigReadbackSource::Default
        );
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

#[tokio::test(start_paused = true)]
async fn measurement_mode_only_borrows_the_bypass_switches() {
    let (client, memory) = connect().await;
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
                .set_channel_gain(table.outputs[0].gain, bad)
                .await
                .is_err()
        );
        assert!(
            client
                .set_channel_gain_persisted(table.outputs[0].gain, bad)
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
    memory.lock().unwrap().refuse_command = Some(CMD_COPY_PRESET);
    assert!(client.copy_preset_verified().await.is_err());

    memory.lock().unwrap().refuse_command = Some(CMD_READ_FLASH);
    let second = MiniDspClient::connect(Box::new(FakeHd {
        memory,
        acks: Arc::new(Semaphore::new(1)),
    }))
    .await;
    assert!(second.is_err());
}
