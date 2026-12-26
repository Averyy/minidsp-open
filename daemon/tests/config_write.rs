//! `POST /devices/{id}/config` against a 2x4 HD that keeps working memory and
//! stored presets apart and, like the real one, reads every route word as 1.
#[path = "../../minidsp/tests/support/fake_hd.rs"]
mod fake_hd;

use fake_hd::{FakeHd, Memory};
use minidsp::client::MiniDspClient;
use minidsp_daemon::{bridge::execute_raw_bridge_command, http::routes, state::DaemonState};
use minidsp_protocol::{
    commands::{
        CMD_SET_CONFIG, CMD_SET_MUTE, CMD_SET_SOURCE, CMD_SET_VOLUME, RESP_OK, copy_preset,
    },
    device::probe::identify,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::Semaphore,
};

struct MemoryListener(tokio::sync::mpsc::UnboundedReceiver<DuplexStream>);
impl axum::serve::Listener for MemoryListener {
    type Io = DuplexStream;
    type Addr = ();
    async fn accept(&mut self) -> (Self::Io, ()) {
        match self.0.recv().await {
            Some(stream) => (stream, ()),
            None => std::future::pending().await,
        }
    }
    fn local_addr(&self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Bench {
    state: Arc<DaemonState>,
    sender: tokio::sync::mpsc::UnboundedSender<DuplexStream>,
    memory: Arc<Mutex<Memory>>,
    acks: Arc<Semaphore>,
    server: tokio::task::JoinHandle<()>,
    folder: std::path::PathBuf,
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

impl Bench {
    async fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("minidsp-{name}-{}", std::process::id()));
        let state = Arc::new(DaemonState::with_cache_path(
            folder.join("shadow-cache.json"),
        ));
        let memory = Arc::new(Mutex::new(Memory::default()));
        memory.lock().unwrap().master = [40, 0];
        let acks = Arc::new(Semaphore::new(1000));
        let client = MiniDspClient::connect(Box::new(FakeHd {
            memory: memory.clone(),
            acks: acks.clone(),
        }))
        .await
        .unwrap();
        state.devices.write().await.insert(0, Arc::new(client));
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let app = routes::router(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(MemoryListener(receiver), app).await.unwrap();
        });
        Self {
            state,
            sender,
            memory,
            acks,
            server,
            folder,
        }
    }

    async fn send(&self, method: &str, path: &str, body: &str) -> DuplexStream {
        let (mut client, connection) = tokio::io::duplex(1 << 18);
        self.sender.send(connection).unwrap();
        client
            .write_all(
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        client
    }

    async fn request(&self, method: &str, path: &str, body: &str) -> (u16, serde_json::Value) {
        let mut stream = self.send(method, path, body).await;
        let mut data = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut data))
            .await
            .unwrap()
            .unwrap();
        let text = String::from_utf8(data).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        (
            head.split_whitespace().nth(1).unwrap().parse().unwrap(),
            serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        )
    }

    async fn write(&self, body: &str) -> (u16, serde_json::Value) {
        self.request("POST", "/devices/0/config", body).await
    }

    fn ram(&self, addr: u16) -> u32 {
        let memory = self.memory.lock().unwrap();
        u32::from_le_bytes(memory.ram.get(&addr).copied().unwrap_or_default())
    }

    async fn until(&self, what: &str, condition: impl Fn(&Self) -> bool) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !condition(self) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }
}

#[tokio::test]
async fn routes_switch_on_and_off_although_the_device_reads_back_1() {
    let bench = Bench::new("routes").await;
    let word = identify(10, 100).dsp_table.unwrap().routing.status_base + 2;
    for (enabled, expected) in [(true, 2), (false, 1), (true, 2)] {
        let body = format!(
            r#"{{"inputs":[{{"index":0,"routing":[{{"output":2,"enabled":{enabled},"gain_db":0}}]}}]}}"#
        );
        assert_eq!(bench.write(&body).await.0, 200);
        assert_eq!(bench.ram(word), expected);
        let (_, config) = bench.request("GET", "/devices/0/config", "").await;
        assert_eq!(config["inputs"][0]["routing"][2]["enabled"], enabled);
        assert!(
            config["readback"]["fields"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field["path"] == "inputs.0.routing.2.enabled"
                    && field["source"] == "shadow")
        );
    }
}

#[tokio::test]
async fn persisted_settings_survive_a_preset_change_and_back() {
    let bench = Bench::new("persist").await;
    let table = identify(10, 100).dsp_table.unwrap();
    let addresses = [
        table.inputs[0].gain.unwrap(),
        table.routing.gain_base + 1,
        table.outputs[1].gain,
        table.outputs[1].delay.unwrap(),
        table.outputs[1].polarity.unwrap(),
        table.outputs[1].mute,
    ];
    let settings = r#""inputs":[{"index":0,"gain":-4,"routing":[{"output":1,"enabled":true,"gain_db":-6}]}],
        "outputs":[{"index":1,"gain":-3.5,"delay":{"secs":0,"nanos":10000000},"invert":true,"mute":true}]"#;
    let read = |bench: &Bench| addresses.map(|addr| bench.ram(addr));

    let (_, config) = bench.request("GET", "/devices/0/config", "").await;
    assert_eq!(config["write_options"], serde_json::json!(["persist"]));

    assert_eq!(
        bench
            .write(&format!(r#"{{"persist":true,{settings}}}"#))
            .await
            .0,
        200
    );
    let written = read(&bench);
    assert_eq!(
        written,
        [
            (-4f32).to_bits(),
            (-6f32).to_bits(),
            (-3.5f32).to_bits(),
            960,
            1,
            1
        ]
    );
    for preset in [1, 0] {
        let path = format!("/devices/0/preset/{preset}");
        assert_eq!(bench.request("POST", &path, "").await.0, 200);
    }
    assert_eq!(read(&bench), written);

    assert_eq!(
        bench
            .write(r#"{"outputs":[{"index":1,"gain":-9}]}"#)
            .await
            .0,
        200
    );
    for preset in [1, 0] {
        let path = format!("/devices/0/preset/{preset}");
        assert_eq!(bench.request("POST", &path, "").await.0, 200);
    }
    assert_eq!(read(&bench), written);
}

#[tokio::test]
async fn device_console_cannot_copy_a_preset_that_is_being_measured() {
    let bench = Bench::new("measured").await;
    let client = bench.state.get_device(0).await.unwrap();
    client.reset_all_peq_to_defaults().await.unwrap();
    client.enter_measurement_mode().await.unwrap();
    let copy = || execute_raw_bridge_command(&bench.state, &client, copy_preset(true));
    assert!(copy().await.is_err());
    client.restore_measurement_mode().await.unwrap();
    assert_eq!(copy().await.unwrap(), [RESP_OK]);
}

/// Clients look for "transport error" to tell that the MiniDSP is gone.
#[tokio::test(start_paused = true)]
async fn a_failed_request_says_whether_the_device_is_gone() {
    let bench = Bench::new("reasons").await;
    let restore = r#"{"if_snapshot_token":"old","outputs":[{"index":0,"mute":true}]}"#;
    let path = "/devices/0/config/restore-mutes";
    let (status, body) = bench.request("POST", path, restore).await;
    let reason = body["error"].as_str().unwrap();
    assert_eq!(status, 409);
    assert!(reason.contains("snapshot token") && !reason.contains("transport error"));

    bench.memory.lock().unwrap().unplugged = true;
    for path in ["/devices/0", "/devices/0/config"] {
        let (status, body) = bench.request("GET", path, "").await;
        assert_eq!(status, 500, "{path}");
        assert!(body["error"].as_str().unwrap().contains("transport error"));
    }
}

#[tokio::test]
async fn a_preset_that_does_not_exist_is_a_bad_request() {
    let bench = Bench::new("presets").await;
    for path in ["/devices/0/preset/7", "/devices/0/preset/7/reset"] {
        assert_eq!(bench.request("POST", path, "").await.0, 400, "{path}");
    }
}

#[tokio::test]
async fn a_write_finishes_without_its_client_and_refuses_a_second_one() {
    let bench = Bench::new("disconnect").await;
    let outputs = identify(10, 100).dsp_table.unwrap().outputs;
    bench.acks.forget_permits(1000);
    let stream = bench
        .send(
            "POST",
            "/devices/0/config",
            r#"{"outputs":[{"index":0,"gain":-1},{"index":1,"gain":-2},{"index":2,"gain":-3}]}"#,
        )
        .await;
    bench
        .until("the first gain is sent", |bench| {
            bench.ram(outputs[0].gain) != 0
        })
        .await;

    let (status, body) = bench.write(r#"{"outputs":[{"index":3,"gain":-4}]}"#).await;
    assert_eq!((status, &body["error"]), (409, &"device busy".into()));

    drop(stream);
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    bench.acks.add_permits(1000);
    bench
        .until("every gain is written", |bench| {
            (0..3).all(|index| bench.ram(outputs[index].gain) == (-1.0 - index as f32).to_bits())
        })
        .await;
    assert_eq!(bench.ram(outputs[3].gain), 0);
}

#[tokio::test]
async fn a_failed_write_names_its_field_and_a_bad_request_writes_nothing() {
    let bench = Bench::new("errors").await;
    let outputs = identify(10, 100).dsp_table.unwrap().outputs;
    bench.memory.lock().unwrap().refuse = Some(outputs[2].gain);
    let (status, body) = bench
        .write(r#"{"outputs":[{"index":2,"mute":true,"gain":-3}]}"#)
        .await;
    assert_eq!(status, 500);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("outputs.2.gain: ")
    );

    let (status, body) = bench
        .write(r#"{"outputs":[{"index":0,"gain":-3},{"index":1,"gain":1e39}]}"#)
        .await;
    assert_eq!(status, 400);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("outputs.1.gain: ")
    );
    assert_eq!(bench.ram(outputs[0].gain), 0);
}

#[tokio::test]
async fn device_status_reports_the_dsp_rate_and_longest_delay() {
    let bench = Bench::new("dsp-info").await;
    let (_, status) = bench.request("GET", "/devices/0", "").await;
    assert_eq!(
        status["dsp"],
        serde_json::json!({"sample_rate": 96000, "max_output_delay_ms": 80.0})
    );
    assert_eq!(status["master"]["volume"], -20.0);
}

#[tokio::test]
async fn a_master_change_never_plays_louder_than_asked_on_the_way() {
    let bench = Bench::new("master-order").await;
    let order = |body: &'static str| {
        let bench = &bench;
        async move {
            bench.memory.lock().unwrap().sent.clear();
            assert_eq!(bench.write(body).await.0, 200);
            let memory = bench.memory.lock().unwrap();
            memory
                .sent
                .iter()
                .map(|payload| payload[0])
                .filter(|op| {
                    [CMD_SET_CONFIG, CMD_SET_MUTE, CMD_SET_SOURCE, CMD_SET_VOLUME].contains(op)
                })
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        order(r#"{"master_status":{"volume":0,"mute":true}}"#).await,
        [CMD_SET_MUTE, CMD_SET_VOLUME]
    );
    assert_eq!(
        order(r#"{"master_status":{"volume":-30,"mute":false,"source":"Usb"}}"#).await,
        [CMD_SET_VOLUME, CMD_SET_SOURCE, CMD_SET_MUTE]
    );
    assert_eq!(
        order(r#"{"master_status":{"volume":-40,"preset":1}}"#).await,
        [CMD_SET_VOLUME, CMD_SET_CONFIG]
    );
    assert_eq!(
        order(r#"{"master_status":{"volume":-20,"preset":0,"source":"Toslink"}}"#).await,
        [CMD_SET_CONFIG, CMD_SET_SOURCE, CMD_SET_VOLUME]
    );
}

#[tokio::test]
async fn muting_does_not_wait_for_a_preset_switch_to_finish() {
    let bench = Bench::new("mute-meanwhile").await;
    bench.memory.lock().unwrap().slow_switch = usize::MAX;
    let mut switch = bench.send("POST", "/devices/0/preset/1", "").await;
    let sent = |bench: &Bench, command: u8| {
        let memory = bench.memory.lock().unwrap();
        memory.sent.iter().any(|payload| payload[0] == command)
    };
    bench
        .until("the switch is sent", |bench| sent(bench, CMD_SET_CONFIG))
        .await;
    let (status, _) = bench
        .request("POST", "/devices/0", r#"{"mute":true}"#)
        .await;
    assert_eq!(status, 200);
    bench.memory.lock().unwrap().slow_switch = 0;
    let mut answer = String::new();
    switch.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

#[tokio::test]
async fn a_master_change_finishes_without_its_client() {
    let bench = Bench::new("master-disconnect").await;
    bench.memory.lock().unwrap().slow_switch = usize::MAX;
    let stream = bench
        .send(
            "POST",
            "/devices/0",
            r#"{"preset":1,"mute":false,"source":"Usb"}"#,
        )
        .await;
    bench
        .until("the switch is sent", |bench| {
            let memory = bench.memory.lock().unwrap();
            memory
                .sent
                .iter()
                .any(|payload| payload[0] == CMD_SET_CONFIG)
        })
        .await;
    drop(stream);
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    bench.memory.lock().unwrap().slow_switch = 0;
    bench
        .until("the source follows the preset", |bench| {
            bench.memory.lock().unwrap().source != 0
        })
        .await;
}
