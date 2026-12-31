//! A 10x10 HD, one of the fixed-point models, that acknowledges writes and
//! leaves every parameter read unanswered.
use minidsp::{
    client::MiniDspClient,
    transport::{ReconnectFuture, Transport, TransportError},
};
use minidsp_protocol::{commands::*, device::probe::identify};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;

type Reply<'a, T> = Pin<Box<dyn Future<Output = Result<T, TransportError>> + Send + 'a>>;

#[derive(Default)]
struct Silent10x10 {
    preset: AtomicU8,
    reply: Mutex<Option<Vec<u8>>>,
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Transport for Silent10x10 {
    fn send_frame(&self, payload: &[u8]) -> Reply<'_, ()> {
        let reply = match (payload[0], payload.get(2)) {
            (CMD_READ_HARDWARE_ID, _) => Some(vec![CMD_READ_HARDWARE_ID, 1, 85, 1]),
            (CMD_READ_FLASH, Some(0xa1)) => Some(vec![CMD_READ_FLASH, 51]),
            (CMD_READ_FLASH, Some(0xd8)) => {
                let preset = self.preset.load(Ordering::Relaxed);
                Some(vec![CMD_READ_FLASH, preset, 0, 40, 0])
            }
            (CMD_READ_FLASH, _) => {
                let mut reply = vec![CMD_READ_FLASH];
                reply.resize(1 + usize::from(payload[3]), 1);
                Some(reply)
            }
            (CMD_READ_FLOATS, _) => None,
            (opcode, _) => {
                self.writes.lock().unwrap().push(payload.to_vec());
                if opcode == CMD_SET_CONFIG {
                    self.preset.store(payload[1], Ordering::Relaxed);
                    Some(vec![RESP_PRESET_COMPLETE])
                } else {
                    Some(vec![RESP_OK])
                }
            }
        };
        *self.reply.lock().unwrap() = reply;
        Box::pin(async { Ok(()) })
    }

    fn recv_frame(&self, timeout_ms: u64) -> Reply<'_, Vec<u8>> {
        let reply = self.reply.lock().unwrap().take();
        Box::pin(async move {
            if reply.is_none() {
                tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
            }
            reply.ok_or(TransportError::Timeout)
        })
    }

    fn is_connected(&self) -> bool {
        true
    }

    fn reconnect(&self, _: Option<u32>) -> ReconnectFuture<'_> {
        Box::pin(async { Ok(Box::new(Silent10x10::default()) as Box<dyn Transport>) })
    }

    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn url(&self) -> String {
        "test:10x10".into()
    }
}

#[tokio::test(start_paused = true)]
async fn settings_are_written_as_minidsp_rs_does_without_asking_for_them() {
    let transport = Silent10x10::default();
    let writes = transport.writes.clone();
    let client = MiniDspClient::connect(Box::new(transport)).await.unwrap();
    let table = client.profile().dsp_table.unwrap();
    let outputs = table.outputs;
    let started = Instant::now();

    client
        .set_channel_gain(outputs[0].gain, -3.5, true)
        .await
        .unwrap();
    client
        .set_channel_gain(table.inputs[0].gain.unwrap(), -2.0, false)
        .await
        .unwrap();
    client
        .set_channel_delay_samples(outputs[1].delay.unwrap(), 72, true)
        .await
        .unwrap();
    client
        .set_invert(outputs[2].polarity.unwrap(), true)
        .await
        .unwrap();
    client
        .set_channel_mute(outputs[3].mute, true)
        .await
        .unwrap();
    client.set_routing_enabled(1, 2, true, true).await.unwrap();
    client
        .write_biquad(table.inputs[0].peq[0].addr, &[0.9, -0.05, 0.5, 1.5, -0.7])
        .await
        .unwrap();
    assert_eq!(Instant::now(), started);
    for preset in [0, 1] {
        client.set_config(preset).await.unwrap();
    }

    let hex = |bytes: &Vec<u8>| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let sent: Vec<_> = writes.lock().unwrap().iter().map(hex).collect();
    assert_eq!(
        sent,
        [
            "1384c800558c4b",
            "13800b0065ac8c",
            "1384b300000048",
            "1384bdff800000",
            "1384c700000000",
            "13818a00800000",
            "30806a0000007333330ff999990040000000c000000fa66666",
            "250101",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_reset_to_defaults_nobody_has_changes_nothing() {
    let transport = Silent10x10::default();
    let writes = transport.writes.clone();
    let client = MiniDspClient::connect(Box::new(transport)).await.unwrap();
    assert!(client.reset_active_preset_to_defaults().await.is_err());
    assert!(client.reset_preset_to_defaults(1).await.is_err());
    let all = client.initialize_all_presets_to_defaults(true);
    assert!(all.await.is_err());
    assert_eq!(*writes.lock().unwrap(), [[0u8; 0]; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_configuration_nobody_answers_is_given_up_after_one_question() {
    let client = MiniDspClient::connect(Box::new(Silent10x10::default()))
        .await
        .unwrap();
    for _ in 0..2 {
        let started = Instant::now();
        let config = client.read_device_config().await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            config.outputs.len(),
            identify(1, 51).dsp_table.unwrap().outputs.len()
        );
        assert!(!config.readback.unwrap().complete);
    }
}

/// Nor does a preset that a program wrote.
#[tokio::test(start_paused = true)]
async fn a_copy_leaves_nothing_to_be_done_although_the_device_has_no_tokens() {
    let transport = Box::new(Silent10x10::default());
    let client = MiniDspClient::connect(transport).await.unwrap();
    client.copy_preset_verified().await.unwrap();
    assert!(client.find_broken_writes().await.unwrap().is_in_order());

    client.refresh_modification_tokens().await.unwrap();
    let copy = client.begin_copy(7).await.unwrap();
    client.end_copy(copy, true).await.unwrap();
    let begun = write_flash_block(BLOCK_PRESET_VALUES, &[0; 32], true);
    client.begin_block_for(7, &begun).await.unwrap();
    client.unfinished().note_gone(7);
    client.repair_broken_writes().await.unwrap();
    assert!(client.find_broken_writes().await.unwrap().is_in_order());
}
