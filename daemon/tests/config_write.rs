//! `POST /devices/{id}/config` against a 2x4 HD that keeps working memory and
//! stored presets apart and, like the real one, reads every route word as 1.
#[path = "../../minidsp/tests/support/fake_hd.rs"]
mod fake_hd;

use fake_hd::{FakeHd, Memory};
use futures_util::{SinkExt, StreamExt};
use minidsp::client::{ClientError, MiniDspClient};
use minidsp_daemon::{
    bridge::execute_raw_bridge_command, http::routes, state::DaemonState, tcp::serve_connection,
};
use minidsp_protocol::packet::{decode_frame, encode_device_console_tcp_response, encode_frame};
use minidsp_protocol::{
    biquad::BYPASS,
    commands::*,
    default_preset::default_preset_image_for_dsp,
    device::{dsp::OutputChannel, probe::identify},
    dialect::Dialect,
    programs::BridgeProgram,
    snapshot::{
        PARTLY_WRITTEN_TOKEN, RECOVERY_MODIFICATION_TOKEN, UNFINISHED_RESET_TOKEN,
        UNFINISHED_SAVE_TOKEN, is_unfinished,
    },
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::Semaphore,
};
use tokio_tungstenite::tungstenite;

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
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let app = routes::router(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(MemoryListener(receiver), app).await.unwrap();
        });
        let bench = Self {
            state,
            sender,
            memory,
            acks,
            server,
            folder,
        };
        let client = bench.connect().await;
        bench.state.devices.write().await.insert(0, client);
        bench
    }

    /// With a device whose stored presets can't be read.
    async fn hidden(name: &str) -> Self {
        let bench = Self::new(name).await;
        bench.memory.lock().unwrap().hides_presets = true;
        bench
    }

    async fn restart(&self) {
        self.attach().await.unwrap();
    }

    async fn attach(&self) -> Result<(), ClientError> {
        self.state.add_device(0, self.connect().await).await
    }

    /// The same server gets the device back after it was away.
    async fn reattach(&self) -> Result<(), ClientError> {
        self.state.attach(self.connect().await).await.map(drop)
    }

    async fn connect(&self) -> Arc<MiniDspClient> {
        let client = MiniDspClient::connect(FakeHd::connect(&self.memory, &self.acks)).await;
        Arc::new(client.unwrap())
    }

    /// Which presets a backup would hold completely.
    async fn known(&self) -> [bool; 4] {
        let (_, backup) = self.request("GET", "/devices/0/snapshot", "").await;
        [0, 1, 2, 3].map(|slot| backup["presets"][slot]["complete"] == true)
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

    /// A program of its own for each command. Returns the answer as it is sent over TCP.
    async fn bridge(&self, payload: Vec<u8>) -> Result<Vec<u8>, String> {
        let client = self.state.get_device(0).await.unwrap();
        let mut program = BridgeProgram::default();
        let request = payload.clone();
        let answer = execute_raw_bridge_command(&self.state, &client, &mut program, payload).await;
        client.unfinished().note_gone(program.id());
        answer.map(|raw| encode_device_console_tcp_response(&request, &raw, &Dialect::NEW))
    }

    fn token(&self, preset: usize) -> [u8; 4] {
        let tokens = self.memory.lock().unwrap().tokens;
        tokens[preset * 4..][..4].try_into().unwrap()
    }

    fn mark(&self, preset: usize, token: [u8; 4]) {
        let mut memory = self.memory.lock().unwrap();
        memory.tokens[preset * 4..][..4].copy_from_slice(&token);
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
    let bench = Bench::hidden("routes").await;
    let table = identify(10, 100).dsp_table.unwrap();
    let word = table.routing.route(0, 2).unwrap().status;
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
async fn a_reset_preset_shows_its_real_routes_and_keeps_them_after_a_change_and_a_restart() {
    let bench = Bench::hidden("defaults").await;
    bench.memory.lock().unwrap().tokens = [RECOVERY_MODIFICATION_TOKEN; 4]
        .concat()
        .try_into()
        .unwrap();
    let routes_on = async || {
        let (_, config) = bench.request("GET", "/devices/0/config", "").await;
        let routing = config["inputs"][0]["routing"].as_array().unwrap().clone();
        let on = |route: &serde_json::Value| route["enabled"].as_bool().unwrap();
        routing.iter().map(on).collect::<Vec<_>>()
    };
    bench.restart().await;
    assert_eq!(routes_on().await, [true, false, false, false]);

    let (status, _) = bench
        .write(r#"{"inputs":[{"index":0,"routing":[{"index":2,"mute":false}]}]}"#)
        .await;
    assert_eq!(status, 200);
    bench.restart().await;
    assert_eq!(routes_on().await, [true, false, true, false]);
}

#[tokio::test]
async fn a_preset_reset_by_a_program_on_the_bridge_is_known_again_and_the_others_stay_known() {
    let bench = Bench::hidden("bridge-reset").await;
    bench.memory.lock().unwrap().tokens[4..]
        .copy_from_slice(&[RECOVERY_MODIFICATION_TOKEN; 3].concat());
    bench.restart().await;
    let known = async || {
        let (_, backup) = bench.request("GET", "/devices/0/snapshot", "").await;
        [0, 1, 2, 3].map(|slot| backup["presets"][slot]["complete"] == true)
    };
    assert_eq!(known().await, [false, true, true, true]);
    let client = bench.state.get_device(0).await.unwrap();
    let mut program = BridgeProgram::default();
    for payload in [
        write_flash_block(BLOCK_PRESET_VALUES, &[0], true),
        finish_flash_block(BLOCK_PRESET_VALUES),
        write_flash_block(BLOCK_PRESET_BYPASS, &[0], true),
        finish_flash_block(BLOCK_PRESET_BYPASS),
        write_flash(0xFF, 0xC8, &RECOVERY_MODIFICATION_TOKEN),
    ] {
        let sent = execute_raw_bridge_command(&bench.state, &client, &mut program, payload);
        sent.await.unwrap();
    }
    client.unfinished().note_gone(program.id());
    assert_eq!(known().await, [true; 4]);
}

#[tokio::test]
async fn settings_survive_a_preset_change_unless_they_are_only_meant_for_now() {
    let bench = Bench::new("persist").await;
    let table = identify(10, 100).dsp_table.unwrap();
    let addresses = [
        table.inputs[0].gain.unwrap(),
        table.routing.route(0, 1).unwrap().gain.unwrap(),
        table.outputs[1].gain,
        table.outputs[1].delay.unwrap(),
        table.outputs[1].polarity.unwrap(),
        table.outputs[1].mute,
    ];
    let route = table.routing.route(0, 1).unwrap().status;
    let settings = r#""inputs":[{"index":0,"gain":-4,"routing":[{"output":1,"enabled":true,"gain_db":-6}]}],
        "outputs":[{"index":1,"gain":-3.5,"delay":{"secs":0,"nanos":10000000},"invert":true,"mute":true}]"#;
    let read = |bench: &Bench| addresses.map(|addr| bench.ram(addr));

    let (_, config) = bench.request("GET", "/devices/0/config", "").await;
    assert_eq!(config["write_options"], serde_json::json!(["persist"]));

    assert_eq!(bench.write(&format!("{{{settings}}}")).await.0, 200);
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

    let for_now = r#"{"persist":false,"outputs":[{"index":1,"gain":-9,"delay":0.02}],
        "inputs":[{"index":0,"routing":[{"output":1,"enabled":false}]}]}"#;
    assert_eq!(bench.write(for_now).await.0, 200);
    let route_is_on = async || {
        let (_, config) = bench.request("GET", "/devices/0/config", "").await;
        config["inputs"][0]["routing"][1]["enabled"] == true
    };
    assert_eq!((bench.ram(route), route_is_on().await), (1, false));
    for preset in [1, 0] {
        let path = format!("/devices/0/preset/{preset}");
        assert_eq!(bench.request("POST", &path, "").await.0, 200);
    }
    assert_eq!(read(&bench), written);
    assert_eq!((bench.ram(route), route_is_on().await), (2, true));
}

/// A FIR filter is loaded together with all saved values.
#[tokio::test]
async fn values_meant_for_now_count_until_a_fir_filter_is_loaded() {
    let bench = Bench::new("fir-for-now").await;
    let gain = identify(10, 100).dsp_table.unwrap().outputs[1].gain;
    let shown = async || {
        let (_, config) = bench.request("GET", "/devices/0/config", "").await;
        config["outputs"][1]["gain"].as_f64().unwrap()
    };
    let fir = r#""fir":{"bypass":true,"coefficients":[1,0,0,0,0,0]}"#;
    let both = format!(r#"{{"persist":false,"outputs":[{{"index":1,"gain":-9,{fir}}}]}}"#);
    assert_eq!(bench.write(&both).await.0, 200);
    assert_eq!(
        (f32::from_bits(bench.ram(gain)), shown().await),
        (-9.0, -9.0)
    );

    let fir = format!(r#"{{"outputs":[{{"index":0,{fir}}}]}}"#);
    assert_eq!(bench.write(&fir).await.0, 200);
    let sent = &bench.memory.lock().unwrap().sent.clone();
    assert!(sent.iter().any(|sent| sent[0] == CMD_FIR_LOAD_DATA));
    assert_eq!(shown().await, 0.0);
}

/// The device writes the rest of a FIR filter from its start after any other command, and
/// perhaps that of a firmware. A preset only counts when all of it has arrived.
#[tokio::test(start_paused = true)]
async fn a_program_on_the_bridge_writes_a_fir_filter_firmware_or_preset_undisturbed() {
    let begins_firmware =
        |sent: &[u8]| matches!(sent, [CMD_LOAD_DSP_PROGRAM, 1] | [CMD_COM_FW_UPGRADE, 0, _]);
    let fir = identify(10, 100).dsp_table.unwrap().outputs[0].fir.unwrap();
    let load = [1.0, 2.0].map(|value| fir_load_data(fir.index, &[value; 14]));
    let dsp_update = [
        write_flash(0xFF, 0xA3, &[3, 0x20, 3, 0x2C, 1, 3, 0, 100, 0]),
        vec![CMD_RELOAD_E2PROM_HEADER],
        vec![CMD_LOAD_DSP_PROGRAM, 1],
        vec![CMD_LOAD_DSP_PROGRAM, 2],
        finish_flash_block(0),
        write_flash(0xFF, 0xA1, &[100]),
    ];
    let usb_update = [[CMD_COM_FW_UPGRADE, 0, 1], [CMD_COM_FW_UPGRADE, 1, 2]].map(Vec::from);
    let mut save = Vec::new();
    for (id, block) in default_preset_image_for_dsp(100).unwrap().blocks() {
        let packets = block.chunks(32).enumerate();
        save.extend(packets.map(|(at, bytes)| write_flash_block(id, bytes, at == 0)));
        save.push(finish_flash_block(id));
    }
    for (method, path, wanted) in [
        ("GET", "/devices/0", 200),
        ("GET", "/devices/0/snapshot", 409),
        ("POST", "/devices/0/play", 409),
    ] {
        for (packets, at) in [
            (&load[..], 50),
            (&dsp_update, 250),
            (&usb_update, 50),
            (&save, 50_000),
        ] {
            let bench = Bench::new("undisturbed").await;
            let tokens = {
                let mut memory = bench.memory.lock().unwrap();
                memory.slow = Some((begins_firmware, Duration::from_secs(11)));
                memory.tokens
            };
            let client = bench.state.get_device(0).await.unwrap();
            let write = async {
                let mut program = BridgeProgram::default();
                for packet in packets {
                    let sent = execute_raw_bridge_command(
                        &bench.state,
                        &client,
                        &mut program,
                        packet.clone(),
                    );
                    let answer = sent.await.unwrap();
                    let answer = encode_device_console_tcp_response(packet, &answer, &Dialect::NEW);
                    let wanted = match packet[..] {
                        [CMD_FINISH_FLASH_BLOCK, block] => vec![RESP_EVENT, block],
                        _ => vec![RESP_OK],
                    };
                    assert_eq!(answer, wanted, "{packet:02x?}");
                    let pause = if begins_firmware(packet) { 5000 } else { 100 };
                    tokio::time::sleep(Duration::from_millis(pause)).await;
                }
                client.note_gone(program.id());
            };
            let read = async {
                tokio::time::sleep(Duration::from_millis(at)).await;
                let (answer, is_reachable) = tokio::join!(
                    bench.request(method, path, ""),
                    bench.state.is_reachable(client.serial())
                );
                assert!(is_reachable);
                answer.0
            };
            assert_eq!(tokio::join!(write, read).1, wanted, "{path}");
            match packets[0][0] {
                CMD_FIR_LOAD_DATA => {
                    let loaded = [0, 14].map(|at| f32::from_bits(bench.ram(fir.data_start + at)));
                    assert_eq!(loaded, [1.0, 2.0]);
                }
                CMD_WRITE_FLASH | CMD_COM_FW_UPGRADE => {
                    let memory = bench.memory.lock().unwrap();
                    assert_eq!((&memory.firmware[..], memory.tokens), (&[1, 2][..], tokens));
                }
                _ => {}
            }
        }
    }
}

/// It has a program's firmware for USB then, or is another model.
#[tokio::test(start_paused = true)]
async fn a_device_is_still_there_with_its_new_firmware() {
    for is_converted in [false, true] {
        let bench = Bench::new("new-firmware").await;
        bench.restart().await;
        let client = bench.state.get_device(0).await.unwrap();
        bench.memory.lock().unwrap().event = Some((
            |sent| sent[0] == CMD_ENTER_BOOTLOADER,
            if is_converted {
                |memory| memory.model = Some((10, 99))
            } else {
                |memory| memory.usb_version = 86
            },
        ));
        let mut program = BridgeProgram::default();
        for (packet, wanted) in [
            (vec![CMD_COM_FW_UPGRADE, 0, 1], RESP_OK),
            (enter_bootloader(), RESP_RESET_COMPLETE),
        ] {
            let sent = execute_raw_bridge_command(&bench.state, &client, &mut program, packet);
            assert_eq!(sent.await, Ok(vec![wanted]), "{is_converted}");
        }
        let converted = bench.state.converted_devices().await;
        assert_eq!(converted.len(), usize::from(is_converted));
        if is_converted {
            bench.reattach().await.unwrap();
        }
        let (_, devices) = bench.request("GET", "/devices", "").await;
        let version = &devices[0]["version"];
        let found = (&version["fw_minor"], &version["dsp_version"]);
        let wanted = if is_converted { (0, 99) } else { (86, 100) };
        assert_eq!(found, (&wanted.0.into(), &wanted.1.into()));
        assert_eq!(bench.request("GET", "/devices/0", "").await.0, 200);
    }
}

/// It may not start any more then.
#[tokio::test(start_paused = true)]
async fn nobody_restarts_a_device_that_has_only_a_part_of_its_firmware() {
    let bench = Bench::new("part-of-firmware").await;
    bench.restart().await;
    let client = bench.state.get_device(0).await.unwrap();
    let mut program = BridgeProgram::default();
    let mut send = async |packet: Vec<u8>| {
        let sent = execute_raw_bridge_command(&bench.state, &client, &mut program, packet);
        sent.await.unwrap()
    };
    let begin = [
        vec![CMD_RELOAD_E2PROM_HEADER],
        vec![CMD_LOAD_DSP_PROGRAM, 1],
    ];
    for packet in begin.clone() {
        send(packet).await;
    }
    bench.memory.lock().unwrap().is_dead = true;
    let is_restarted = || {
        let sent = &bench.memory.lock().unwrap().sent;
        sent.iter().any(|sent| sent[0] == CMD_ENTER_BOOTLOADER)
    };
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(bench.request("GET", "/devices/0", "").await.0, 200);
        for path in ["/devices/0/reboot", "/devices/0/preset/1"] {
            assert_eq!(bench.request("POST", path, "").await.0, 409, "{path}");
        }
        assert!(!is_restarted());
    }
    let rest = [vec![CMD_LOAD_DSP_PROGRAM, 2], finish_flash_block(0)];
    for packet in begin.into_iter().chain(rest) {
        send(packet).await;
    }
    assert_eq!(bench.memory.lock().unwrap().firmware, [1, 2]);
    assert_eq!(send(enter_bootloader()).await, [RESP_RESET_COMPLETE]);
    assert!(is_restarted());
    let selected = bench.request("POST", "/devices/0/preset/1", "").await;
    assert_eq!(selected.0, 200, "{selected:?}");
}

/// Device Console sends one of the commands of its firmware update after it has changed them.
#[tokio::test(start_paused = true)]
async fn a_change_of_the_selectable_sources_is_no_firmware() {
    let bench = Bench::new("selectable-sources").await;
    let sent = bench.bridge(vec![CMD_RELOAD_E2PROM_HEADER]).await;
    assert_eq!(sent, Ok(vec![RESP_OK]));
    let selected = bench.request("POST", "/devices/0/preset/1", "").await;
    assert_eq!(selected.0, 200, "{selected:?}");
}

/// Programs on one listener take turns.
#[tokio::test(start_paused = true)]
async fn a_second_program_on_the_bridge_waits_until_a_fir_filter_is_complete() {
    let bench = Bench::new("turns").await;
    let turns = Arc::new(tokio::sync::Mutex::new(()));
    let connect = || {
        let (program, connection) = tokio::io::duplex(1 << 10);
        let (peer, state) = (([127, 0, 0, 1], 1).into(), bench.state.clone());
        let turns = turns.clone();
        tokio::spawn(serve_connection(connection, peer, state, turns, None, None));
        program
    };
    let (mut first, mut second) = (connect(), connect());
    let fir = identify(10, 100).dsp_table.unwrap().outputs[0].fir.unwrap();
    for value in [1.0, 2.0] {
        let packet = encode_frame(&fir_load_data(fir.index, &[value; 14]));
        first.write_all(&packet).await.unwrap();
        assert_eq!(first.read_u8().await.unwrap(), RESP_OK);
        let mute = encode_frame(&set_mute(true));
        second.write_all(&mute).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let loaded = [0, 14].map(|at| f32::from_bits(bench.ram(fir.data_start + at)));
    assert_eq!(loaded, [1.0, 2.0]);
    assert_eq!(second.read_u8().await.unwrap(), RESP_OK);
}

/// The device would write the rest of it to its start.
#[tokio::test(start_paused = true)]
async fn a_program_that_was_interrupted_has_to_begin_its_fir_filter_again() {
    let bench = Bench::new("interrupted").await;
    let client = bench.state.get_device(0).await.unwrap();
    let fir = identify(10, 100).dsp_table.unwrap().outputs[0].fir.unwrap();
    let [first, second] = [1.0, 2.0].map(|value| fir_load_data(fir.index, &[value; 14]));
    let mut program = BridgeProgram::default();
    let mut send = async |packet: &Vec<u8>| {
        execute_raw_bridge_command(&bench.state, &client, &mut program, packet.clone()).await
    };
    send(&first).await.unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(bench.request("GET", "/devices/0", "").await.0, 200);
    assert!(send(&second).await.is_err());
    for packet in [&fir_load_start(fir.index), &first, &second] {
        send(packet).await.unwrap();
    }
    let loaded = [0, 14].map(|at| f32::from_bits(bench.ram(fir.data_start + at)));
    assert_eq!(loaded, [1.0, 2.0]);
}

/// MiniDSP's own app sends one write for linked channels.
#[tokio::test]
async fn a_write_to_linked_channels_is_seen_on_each_of_them() {
    let bench = Bench::new("linked").await;
    let known = RECOVERY_MODIFICATION_TOKEN.repeat(4).try_into().unwrap();
    bench.memory.lock().unwrap().tokens = known;
    bench.restart().await;
    let outputs = identify(10, 100).dsp_table.unwrap().outputs;
    let both = |addr: fn(&OutputChannel) -> u16| {
        let addresses = [&outputs[0], &outputs[1]].map(addr);
        addresses.map(u16::to_be_bytes).concat()
    };
    let coefficients = [0.5f32, 0.25, 0.0, 0.0, 0.0].map(f32::to_le_bytes).concat();
    for payload in [
        [
            vec![CMD_WRITE_BIQUAD, 0x80],
            both(|output| output.peq[0].addr),
            coefficients,
        ],
        [
            vec![CMD_BYPASS_FILTER, 0x80],
            both(|output| output.peq[1].addr),
            vec![],
        ],
        [
            vec![CMD_WRITE_BIQUAD, 0x81],
            both(|output| output.mute),
            vec![1, 0, 0, 0],
        ],
    ] {
        bench.bridge(payload.concat()).await.unwrap();
    }
    for preset in [0, 1, 0] {
        let path = format!("/devices/0/preset/{preset}");
        assert_eq!(bench.request("POST", &path, "").await.0, 200);
        let (_, config) = bench.request("GET", "/devices/0/config", "").await;
        for output in &config["outputs"].as_array().unwrap()[..2] {
            let written = preset == 0;
            assert_eq!(output["peq"][0]["coeff"]["b0"] == 0.5, written);
            assert_eq!(output["peq"][1]["bypass"], written);
            assert_eq!(output["mute"], written);
        }
    }
    assert_eq!(bench.request("GET", "/devices/0/snapshot", "").await.0, 200);
}

/// It could be louder than anyone expects with only half of the settings.
#[tokio::test]
async fn a_request_stops_when_someone_selects_another_preset_meanwhile() {
    let bench = Bench::new("remote").await;
    for announced in [true, false] {
        {
            let mut memory = bench.memory.lock().unwrap();
            memory.load_preset(0);
            memory.stored.clear();
            memory.master = [40, 1];
            memory.event = Some((
                |sent| sent[0] == CMD_WRITE_DSP,
                if announced {
                    |memory| {
                        memory.load_preset(3);
                        memory.unsolicited.push(vec![RESP_PRESET_COMPLETE, 3]);
                    }
                } else {
                    |memory| memory.load_preset(3)
                },
            ));
        }
        let (status, body) = bench
            .write(
                r#"{"master_status":{"volume":-5,"mute":false},
                    "outputs":[{"index":0,"gain":-20},{"index":1,"gain":-20},{"index":2,"gain":-20}]}"#,
            )
            .await;
        let error = body["error"].as_str().unwrap();
        assert_eq!(status, 500);
        assert!(error.contains("switched to preset 3"), "{error}");
        let memory = bench.memory.lock().unwrap();
        assert_eq!(memory.master, [40, 1]);
        let in_the_wrong_preset = memory.stored.get(&3).map_or(0, |words| words.len());
        assert!(in_the_wrong_preset <= if announced { 1 } else { 2 });
    }
}

#[tokio::test]
async fn device_console_cannot_copy_a_preset_that_is_being_measured() {
    let bench = Bench::new("measured").await;
    let client = bench.state.get_device(0).await.unwrap();
    client.reset_all_peq_to_defaults().await.unwrap();
    client.enter_measurement_mode().await.unwrap();
    assert!(bench.bridge(copy_preset(true)).await.is_err());
    client.restore_measurement_mode().await.unwrap();
    assert_eq!(bench.bridge(copy_preset(true)).await.unwrap(), [RESP_OK]);
}

#[tokio::test]
async fn a_program_that_looks_after_the_tokens_itself_keeps_them() {
    let bench = Bench::new("bridge-tokens").await;
    let client = bench.state.get_device(0).await.unwrap();
    let raw = async |program: &mut BridgeProgram, payload| {
        execute_raw_bridge_command(&bench.state, &client, program, payload)
            .await
            .unwrap();
        bench.memory.lock().unwrap().tokens
    };
    let program = &mut BridgeProgram::default();
    let gain = || write_dsp(28, -6.0, true, &Dialect::NEW);
    let before = RECOVERY_MODIFICATION_TOKEN.repeat(4).try_into().unwrap();
    bench.memory.lock().unwrap().tokens = before;

    let renewed = raw(program, gain()).await;
    assert_ne!(renewed, before);

    assert_eq!(raw(program, read_flash(0xFF, 0xC8, 16)).await, renewed);
    assert_eq!(raw(program, gain()).await, renewed);
    let own = raw(
        program,
        write_flash(0xFF, 0xC8, &RECOVERY_MODIFICATION_TOKEN),
    )
    .await;
    assert_eq!(raw(program, gain()).await, own);

    let after_it_left = raw(&mut BridgeProgram::default(), gain()).await;
    assert_ne!(after_it_left, own);
}

#[tokio::test(start_paused = true)]
async fn a_setting_the_device_refuses_is_an_error() {
    let bench = Bench::new("refused").await;
    bench.memory.lock().unwrap().model = Some((30, 110));
    bench.restart().await;
    for (path, body, command) in [
        ("display", r#"{"brightness":3}"#, CMD_SET_DISPLAY_BRIGHTNESS),
        ("dre", r#"{"enabled":true}"#, CMD_SET_DRE),
    ] {
        for (refused, expected) in [(None, 200), (Some(command), 500)] {
            bench.memory.lock().unwrap().refuse_command = refused;
            let path = format!("/devices/0/{path}");
            assert_eq!(bench.request("POST", &path, body).await.0, expected);
        }
    }
}

/// The 2x4 HD doesn't change a preset's token itself, and minidsp-rs doesn't
/// either.
#[tokio::test(start_paused = true)]
async fn a_preset_changed_by_another_program_stays_unknown_after_a_restart() {
    let bench = Bench::hidden("changed-elsewhere").await;
    let known = RECOVERY_MODIFICATION_TOKEN.repeat(4).try_into().unwrap();
    bench.memory.lock().unwrap().tokens = known;
    bench.restart().await;
    let complete = async || {
        let (_, backup) = bench.request("GET", "/devices/0/snapshot", "").await;
        [0, 1].map(|slot| backup["presets"][slot]["complete"] == true)
    };
    assert_eq!(complete().await, [true, true]);
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let word = (-6f32).to_le_bytes();
    {
        let mut memory = bench.memory.lock().unwrap();
        memory.ram.insert(gain, word);
        memory.stored.entry(0).or_default().insert(gain, word);
    }
    assert_eq!(complete().await, [false, true]);
    tokio::time::sleep(Duration::from_secs(3)).await;
    bench.restart().await;
    {
        let mut memory = bench.memory.lock().unwrap();
        memory.ram.remove(&gain);
        memory.stored.clear();
    }
    assert_eq!(complete().await, [false, true]);
}

#[tokio::test(start_paused = true)]
async fn a_device_that_does_not_answer_yet_costs_no_knowledge() {
    let bench = Bench::hidden("no-tokens").await;
    let known = RECOVERY_MODIFICATION_TOKEN.repeat(4).try_into().unwrap();
    bench.memory.lock().unwrap().tokens = known;
    bench.restart().await;
    let stored = bench.write(r#"{"outputs":[{"index":0,"gain":-6}]}"#).await;
    assert_eq!(stored.0, 200);
    assert_eq!(bench.known().await, [true; 4]);
    bench.memory.lock().unwrap().slow = Some((
        |command| command[..] == read_flash(0xFF, 0xC8, 16),
        Duration::from_secs(3600),
    ));
    bench.attach().await.unwrap_err();
    bench.memory.lock().unwrap().slow = None;
    bench.restart().await;
    assert_eq!(bench.known().await, [true; 4]);
}

/// 0.2.1 stored gains as a preset's that it hadn't saved on the device.
#[tokio::test(start_paused = true)]
async fn what_0_2_1_stored_vouches_for_no_preset() {
    let (tokens, mut stored) = {
        let bench = Bench::hidden("written-by-0-2-1").await;
        let known = RECOVERY_MODIFICATION_TOKEN.repeat(4).try_into().unwrap();
        bench.memory.lock().unwrap().tokens = known;
        bench.restart().await;
        let gain = bench.write(r#"{"outputs":[{"index":0,"gain":-6}]}"#).await;
        assert_eq!(gain.0, 200);
        let preset = bench.request("POST", "/devices/0", r#"{"preset":1}"#).await;
        assert_eq!(preset.0, 200);
        assert_eq!(bench.known().await, [true; 4]);
        bench.state.flush_shadow_cache();
        let file = std::fs::read(bench.folder.join("shadow-cache.json")).unwrap();
        let tokens = bench.memory.lock().unwrap().tokens;
        (
            tokens,
            serde_json::from_slice::<serde_json::Value>(&file).unwrap(),
        )
    };
    stored.as_object_mut().unwrap().remove("version");
    let folder = format!("minidsp-after-0-2-1-{}", std::process::id());
    let folder = std::env::temp_dir().join(folder);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("shadow-cache.json"), stored.to_string()).unwrap();

    let bench = Bench::hidden("after-0-2-1").await;
    {
        let mut memory = bench.memory.lock().unwrap();
        memory.tokens = tokens;
        memory.preset = 1;
    }
    bench.restart().await;
    assert_eq!(bench.known().await, [false, true, true, true]);
}

/// Neither its own writes nor a preset that is still loading look like changes
/// by another program.
#[tokio::test(start_paused = true)]
async fn a_config_read_at_any_moment_costs_no_knowledge() {
    let outputs = identify(10, 100).dsp_table.unwrap().outputs;
    for start in [0, 8, 100, 300] {
        let bench = Bench::hidden(&format!("read-at-{start}")).await;
        let known = RECOVERY_MODIFICATION_TOKEN.repeat(4).try_into().unwrap();
        bench.memory.lock().unwrap().tokens = known;
        bench.restart().await;
        bench.memory.lock().unwrap().slow = Some((|_| true, Duration::from_millis(2)));
        let writes = async {
            for (db, output) in (3u8..).zip([outputs, outputs].concat()) {
                let gain = write_dsp(output.gain, -f32::from(db), true, &Dialect::NEW);
                bench.bridge(gain).await.unwrap();
            }
            let switch = set_config(1, PRESET_CHANGE_RELOAD_SAME_SLOT);
            bench.bridge(switch).await.unwrap();
        };
        let read = async {
            tokio::time::sleep(Duration::from_millis(start)).await;
            bench.request("GET", "/devices/0/config", "").await
        };
        let ((), (status, _)) = tokio::join!(writes, read);
        assert_eq!(status, 200);
        assert_eq!(bench.known().await, [true; 4], "after {start} ms");
        let (_, config) = bench.request("GET", "/devices/0/config", "").await;
        assert_eq!(config["outputs"][0]["gain"], 0.0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_reset_that_broke_off_is_finished_when_the_device_is_back() {
    let bench = Bench::new("broken-reset").await;
    bench.restart().await;
    bench.memory.lock().unwrap().event = Some((
        |sent| sent.starts_with(&[CMD_WRITE_FLASH_BLOCK, 0x81]),
        |memory| memory.unplugged = true,
    ));
    let (status, _) = bench.request("POST", "/devices/0/preset/2/reset", "").await;
    assert_eq!(status, 503);
    {
        let mut memory = bench.memory.lock().unwrap();
        memory.unplugged = false;
        memory.restart();
        assert!(memory.is_dead);
    }
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(bench.memory.lock().unwrap().runs_quietly());
    assert!(bench.known().await[2]);
}

/// They would be gone once the reset is finished, however many tries that takes.
#[tokio::test(start_paused = true)]
async fn settings_are_refused_until_a_broken_reset_is_finished() {
    let bench = Bench::new("refused-settings").await;
    bench.restart().await;
    bench.memory.lock().unwrap().event = Some((
        |sent| sent.starts_with(&[CMD_WRITE_FLASH_BLOCK, 0x81]),
        |memory| memory.refuse_command = Some(CMD_WRITE_FLASH_BLOCK),
    ));
    let (status, _) = bench.request("POST", "/devices/0/preset/0/reset", "").await;
    assert_eq!(status, 500);
    tokio::time::sleep(Duration::from_secs(600)).await;
    let body = r#"{"outputs":[{"index":0,"gain":-6}]}"#;
    let (status, answer) = bench.write(body).await;
    assert_eq!(status, 409, "{answer}");
    let reason = answer["error"].as_str().unwrap();
    assert!(reason.contains("only partly written"), "{reason}");

    bench.memory.lock().unwrap().refuse_command = None;
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(bench.write(body).await.0, 200);
    tokio::time::sleep(Duration::from_secs(600)).await;
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let memory = bench.memory.lock().unwrap();
    assert_eq!(memory.stored[&0][&gain], (-6.0f32).to_le_bytes());
}

/// The device may have been switched off in between, however long the last pause was.
#[tokio::test(start_paused = true)]
async fn a_repair_begins_at_once_on_a_new_connection() {
    let bench = Bench::new("new-connection").await;
    bench.mark(1, UNFINISHED_RESET_TOKEN);
    bench.memory.lock().unwrap().refuse_command = Some(CMD_WRITE_FLASH_BLOCK);
    bench.restart().await;
    tokio::time::sleep(Duration::from_secs(1500)).await;
    {
        let mut memory = bench.memory.lock().unwrap();
        memory.unplugged = true;
        memory.refuse_command = None;
    }
    tokio::time::sleep(Duration::from_secs(10)).await;
    bench.memory.lock().unwrap().unplugged = false;
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(!is_unfinished(bench.token(1)));
}

/// The mute is the repair's own, also when the next connection fails at first.
#[tokio::test(start_paused = true)]
async fn a_repair_that_lost_the_device_unmutes_it_in_the_end() {
    for fails_first in [false, true] {
        let bench = Bench::new("own-mute").await;
        bench.mark(0, UNFINISHED_RESET_TOKEN);
        bench.memory.lock().unwrap().event = Some((
            |sent| sent.starts_with(&[CMD_WRITE_FLASH_BLOCK, 0x81]),
            |memory| memory.unplugged = true,
        ));
        bench.restart().await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        {
            let mut memory = bench.memory.lock().unwrap();
            assert_eq!((memory.unplugged, memory.master), (true, [40, 1]));
            memory.unplugged = false;
            memory.slow = fails_first.then_some((
                |sent| sent.starts_with(&[CMD_READ_FLASH, 0xFF, 0xC8]),
                Duration::from_secs(3600),
            ));
        }
        assert_eq!(bench.reattach().await.is_err(), fails_first);
        if fails_first {
            bench.memory.lock().unwrap().slow = None;
            bench.reattach().await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(bench.memory.lock().unwrap().master, [40, 0]);
        assert!(!is_unfinished(bench.token(0)));
    }
}

/// If a preset could be loaded before the others are checked, nothing would tell any
/// more that one of them is only partly written.
#[tokio::test(start_paused = true)]
async fn nobody_can_hide_what_a_silent_start_has_left_behind() {
    let filter = identify(10, 100).dsp_table.unwrap().outputs[0].peq[0].addr;
    let torn = [1.0002413f32, -1.9987304, 0.9984908, 1.9987304, -0.9999999];
    let bench = Bench::new("silent-start").await;
    {
        let mut memory = bench.memory.lock().unwrap();
        let words = (filter..).zip(torn.map(f32::to_le_bytes));
        memory.stored.insert(0, words.collect());
        memory.answer(&write_flash_block(BLOCK_PRESET_BYPASS, &[5, 0, 207], true));
        memory.restart();
        assert!(memory.is_dead);
    }
    bench.restart().await;
    let select = || bench.request("POST", "/devices/0/preset/1", "");
    assert_eq!(select().await.0, 409);
    let selected = bench.bridge(set_config(1, PRESET_CHANGE_NORMAL)).await;
    assert!(selected.is_err());
    tokio::time::sleep(Duration::from_secs(60)).await;
    {
        let memory = bench.memory.lock().unwrap();
        assert!(memory.runs_quietly());
        assert_eq!((memory.preset, memory.master), (0, [40, 1]));
        assert_eq!(memory.stored[&0][&filter], 1.0f32.to_le_bytes());
    }
    assert_eq!(bench.token(0), PARTLY_WRITTEN_TOKEN);
    assert_eq!(select().await.0, 200);
    tokio::time::sleep(Duration::from_secs(20)).await;
    let memory = bench.memory.lock().unwrap();
    assert_eq!((memory.preset, memory.master), (1, [40, 0]));
}

/// Someone has picked two presets on the remote control while a program was saving one.
#[tokio::test(start_paused = true)]
async fn a_stopped_signal_processor_is_not_started_by_loading_a_preset() {
    let bench = Bench::new("stopped").await;
    bench.restart().await;
    let client = bench.state.get_device(0).await.unwrap();
    let mut program = BridgeProgram::default();
    let mut send = async |payload| {
        execute_raw_bridge_command(&bench.state, &client, &mut program, payload).await
    };
    for id in [BLOCK_PRESET_VALUES, BLOCK_PRESET_BYPASS] {
        send(write_flash_block(id, &[0], true)).await.unwrap();
        for preset in [3, 2] {
            bench.memory.lock().unwrap().load_preset(preset);
        }
        send(finish_flash_block(id)).await.unwrap();
    }
    assert!(bench.memory.lock().unwrap().is_dead);
    assert!(send(set_config(0, PRESET_CHANGE_NORMAL)).await.is_err());
    client.unfinished().note_gone(program.id());
    let (status, _) = bench.request("POST", "/devices/0/preset/1", "").await;
    assert_eq!(status, 409);
    tokio::time::sleep(Duration::from_secs(60)).await;
    let memory = bench.memory.lock().unwrap();
    assert!(memory.runs_quietly());
    assert_eq!((memory.preset, memory.master), (2, [40, 0]));
}

/// As long as that preset is selected nothing helps, so the server tries less and less often.
#[tokio::test(start_paused = true)]
async fn a_device_plays_soon_after_someone_has_left_a_preset_that_stops_it() {
    let table = identify(10, 100).dsp_table.unwrap();
    let (gain, fir) = (table.outputs[0].gain, table.outputs[0].fir.unwrap());
    let bench = Bench::hidden("stopped").await;
    bench.restart().await;
    {
        let mut memory = bench.memory.lock().unwrap();
        let too_short = [(fir.taps_count, [0; 4]), (fir.bypass, [2, 0, 0, 0])];
        memory.stored.insert(0, too_short.into());
        memory.restart();
    }
    tokio::time::sleep(Duration::from_secs(25 * 60)).await;
    let (status, _) = bench.write(r#"{"outputs":[{"index":0,"gain":-6}]}"#).await;
    assert_eq!(status, 409);
    assert!(bench.memory.lock().unwrap().is_dead);
    bench.memory.lock().unwrap().load_preset(1);
    tokio::time::sleep(Duration::from_secs(30)).await;
    let (status, _) = bench.write(r#"{"outputs":[{"index":0,"gain":-6}]}"#).await;
    assert_eq!(status, 200);
    let memory = bench.memory.lock().unwrap();
    assert_eq!((memory.preset, memory.master), (1, [40, 0]));
    assert_eq!(memory.ram[&gain], (-6.0f32).to_le_bytes());
}

/// The device itself refuses gains then, and drops filters although it acknowledges them.
#[tokio::test(start_paused = true)]
async fn a_preset_that_stops_the_signal_processor_is_shown_but_not_changed() {
    let table = identify(10, 100).dsp_table.unwrap();
    let (gain, fir) = (table.outputs[0].gain, table.outputs[0].fir.unwrap());
    let bench = Bench::new("stands-still").await;
    {
        let mut memory = bench.memory.lock().unwrap();
        let too_short = [(fir.taps_count, [0; 4]), (fir.bypass, [2, 0, 0, 0])];
        let contents = [(gain, (-6.0f32).to_le_bytes())]
            .into_iter()
            .chain(too_short);
        memory.stored.insert(0, contents.collect());
        memory.load_preset(0);
        assert!(memory.is_dead);
    }
    let (status, config) = bench.request("GET", "/devices/0/config", "").await;
    assert_eq!(status, 200);
    assert_eq!(config["outputs"][0]["gain"], -6.0);
    assert_eq!(config["outputs"][0]["delay"]["nanos"], 0);
    let filter = r#""peq":[{"index":0,"coeff":{"b0":0.5,"b1":0,"b2":0,"a1":0,"a2":0}}]"#;
    for setting in [filter, r#""gain":-3"#] {
        for persist in [true, false] {
            let body = format!(r#"{{"persist":{persist},"outputs":[{{"index":0,{setting}}}]}}"#);
            assert_eq!(bench.write(&body).await.0, 409);
        }
    }
}

/// Nobody asks the server for anything meanwhile.
#[tokio::test(start_paused = true)]
async fn a_preset_picked_on_the_device_that_stops_it_is_mended() {
    let fir = identify(10, 100).dsp_table.unwrap().outputs[0].fir.unwrap();
    let bench = Bench::new("picked").await;
    bench.restart().await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    {
        let mut memory = bench.memory.lock().unwrap();
        let too_short = [(fir.taps_count, [0; 4]), (fir.bypass, [2, 0, 0, 0])];
        memory.stored.insert(2, too_short.into());
        memory.load_preset(2);
        assert!(memory.is_dead);
    }
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(bench.token(2), PARTLY_WRITTEN_TOKEN);
    let memory = bench.memory.lock().unwrap();
    assert!(memory.runs_quietly());
    assert_eq!((memory.preset, memory.master), (2, [40, 1]));
}

/// Where the write stops, one filter has some coefficients of the old one and some
/// of the new one.
#[tokio::test(start_paused = true)]
async fn a_filter_that_a_program_left_half_written_never_plays() {
    const FILTER: u16 = 8290;
    const PACKETS: usize = 1037;
    let old = [1.0002413, -1.9987304, 0.9984908, 1.9987304, -0.9987321];
    let new = [1.0001131f32, -1.9994485, 0.999336, 1.9994491, -0.99944943];
    let [(id, mut block), _] = default_preset_image_for_dsp(100).unwrap().blocks();
    let at = 7 + usize::from(FILTER) * 4;
    let words: Vec<u8> = new.iter().flat_map(|word| word.to_le_bytes()).collect();
    block[at..at + words.len()].copy_from_slice(&words);

    for (hides_presets, power_fails) in [(false, false), (false, true), (true, true)] {
        let bench = Bench::new("torn-filter").await;
        bench.memory.lock().unwrap().hides_presets = hides_presets;
        bench.restart().await;
        let client = bench.state.get_device(0).await.unwrap();
        client.write_biquad(FILTER, &old).await.unwrap();
        let mut program = BridgeProgram::default();
        let packets = block.chunks(32).take(PACKETS).enumerate();
        let packets = packets.map(|(at, bytes)| write_flash_block(id, bytes, at == 0));
        for payload in [read_flash(0xFF, 0xC8, 16)].into_iter().chain(packets) {
            let raw = execute_raw_bridge_command(&bench.state, &client, &mut program, payload);
            raw.await.unwrap();
        }
        let stored = |bench: &Bench| {
            let memory = bench.memory.lock().unwrap();
            [0, 1, 2, 3, 4].map(|word| f32::from_le_bytes(memory.stored[&0][&(FILTER + word)]))
        };
        assert_eq!(stored(&bench)[3..], [new[3], old[4]]);
        let playing = bench.memory.lock().unwrap().ram.clone();
        if power_fails {
            bench.memory.lock().unwrap().unplugged = true;
            tokio::time::sleep(Duration::from_secs(5)).await;
            let mut memory = bench.memory.lock().unwrap();
            memory.unplugged = false;
            memory.restart();
            assert!(memory.is_dead);
        } else {
            client.unfinished().note_gone(program.id());
        }
        tokio::time::sleep(Duration::from_secs(90)).await;
        let filter = stored(&bench);
        assert_eq!(bench.token(0), PARTLY_WRITTEN_TOKEN);
        assert_eq!(filter == BYPASS, !hides_presets);
        let memory = bench.memory.lock().unwrap();
        assert_eq!(memory.preset, 0);
        assert!(memory.runs_quietly());
        if power_fails {
            assert_eq!(memory.master, [40, 1]);
        } else {
            assert_eq!(memory.master, [40, 0]);
            assert!(memory.ram == playing);
        }
    }
}

/// The program that began it may be gone, and the marks are all that is left.
#[tokio::test(start_paused = true)]
async fn a_copy_that_a_program_began_is_finished_after_a_power_failure() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let bench = Bench::new("bridge-copy").await;
    bench.restart().await;
    let changed = bench.write(r#"{"outputs":[{"index":0,"gain":-6}]}"#).await;
    assert_eq!(changed.0, 200);

    bench.mark(2, UNFINISHED_SAVE_TOKEN);
    bench.memory.lock().unwrap().refuse_command = Some(CMD_COPY_PRESET);
    let refused = bench.bridge(copy_preset(true)).await;
    assert_eq!(refused.unwrap(), [RESP_ERROR]);
    assert_eq!(bench.token(2), UNFINISHED_SAVE_TOKEN);

    {
        let mut memory = bench.memory.lock().unwrap();
        memory.refuse_command = None;
        memory.event = Some((
            |sent| sent[0] == CMD_COPY_PRESET,
            |memory| {
                memory.stored.remove(&3);
                memory.unplugged = true;
                memory.lose_answer = true;
            },
        ));
    }
    bench.bridge(copy_preset(true)).await.unwrap_err();
    {
        let mut memory = bench.memory.lock().unwrap();
        memory.unplugged = false;
        memory.restart();
    }
    bench.restart().await;
    tokio::time::sleep(Duration::from_secs(120)).await;
    for preset in 1..4 {
        assert!(!is_unfinished(bench.token(preset)));
        let copied = bench.memory.lock().unwrap().stored[&(preset as u8)][&gain];
        assert_eq!(copied, (-6.0f32).to_le_bytes());
    }
}

/// A program may know nothing about tokens.
#[tokio::test(start_paused = true)]
async fn a_preset_that_was_saved_completely_is_whole_without_a_token() {
    for model in [(1, 51), (30, 110)] {
        let bench = Bench::hidden("no-token").await;
        bench.memory.lock().unwrap().model = Some(model);
        bench.restart().await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        let client = bench.state.get_device(0).await.unwrap();
        let mut program = BridgeProgram::default();
        let mut send = async |payload| {
            execute_raw_bridge_command(&bench.state, &client, &mut program, payload)
                .await
                .unwrap()
        };
        for (id, len) in [(BLOCK_PRESET_VALUES, 320), (BLOCK_PRESET_BYPASS, 207)] {
            for (index, bytes) in vec![0; len].chunks(32).enumerate() {
                send(write_flash_block(id, bytes, index == 0)).await;
            }
            send(finish_flash_block(id)).await;
        }
        send(set_config(0, PRESET_CHANGE_NORMAL)).await;
        client.unfinished().note_gone(program.id());
        tokio::time::sleep(Duration::from_secs(1800)).await;
        assert_eq!(bench.memory.lock().unwrap().master, [40, 0], "{model:?}");
        assert!(!is_unfinished(bench.token(0)), "{model:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn new_contents_are_loaded_although_a_program_selected_back_and_forth() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let mut values = vec![0; 7 + 4 * usize::from(gain) + 4];
    let at = values.len() - 4;
    values[at..].copy_from_slice(&(-6.0f32).to_le_bytes());
    let bench = Bench::new("back-and-forth").await;
    bench.restart().await;
    let client = bench.state.get_device(0).await.unwrap();
    let mut program = BridgeProgram::default();
    let packets = values.chunks(32).enumerate();
    let packets = packets.map(|(at, bytes)| write_flash_block(BLOCK_PRESET_VALUES, bytes, at == 0));
    let rest = [
        finish_flash_block(BLOCK_PRESET_VALUES),
        write_flash(0xFF, 0xC8, &[1, 2, 3, 4]),
        set_config(1, PRESET_CHANGE_WITHOUT_RESET),
        set_config(0, PRESET_CHANGE_WITHOUT_RESET),
    ];
    for payload in packets.chain(rest) {
        let raw = execute_raw_bridge_command(&bench.state, &client, &mut program, payload);
        raw.await.unwrap();
    }
    assert_eq!(bench.ram(gain), 0);
    client.unfinished().note_gone(program.id());
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(bench.ram(gain), (-6.0f32).to_bits());
}

#[tokio::test(start_paused = true)]
async fn a_program_on_the_websocket_goes_on_with_a_device_that_was_away() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let bench = Bench::new("websocket").await;
    let contents = [(gain, (-6.0f32).to_le_bytes())].into();
    bench.memory.lock().unwrap().stored.insert(1, contents);
    bench.restart().await;
    let (stream, connection) = tokio::io::duplex(1 << 18);
    bench.sender.send(connection).unwrap();
    let connected = tokio_tungstenite::client_async("ws://localhost/devices/0/ws", stream).await;
    let (mut socket, _) = connected.unwrap();
    let mut ask = async |payload: Vec<u8>| {
        let frame = tungstenite::Message::Binary(encode_frame(&payload));
        socket.send(frame).await.unwrap();
        let answer = socket.next().await.unwrap().unwrap();
        decode_frame(&answer.into_data()).unwrap()
    };
    let select = set_config(1, PRESET_CHANGE_WITHOUT_RESET);
    assert_eq!(ask(select).await, [RESP_OK]);
    bench.reattach().await.unwrap();
    let status = ask(read_flash(0xFF, 0xD8, 9)).await;
    assert_eq!(status[..2], [CMD_READ_FLASH, 1]);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(bench.ram(gain), 0);
    drop(socket);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(bench.ram(gain), (-6.0f32).to_bits());
}

/// Nobody here knows about it: the program was connected before, or went another way.
#[tokio::test(start_paused = true)]
async fn a_preset_can_be_loaded_although_a_program_was_cut_off_before_the_start() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let bench = Bench::new("cut-off-before").await;
    {
        let mut memory = bench.memory.lock().unwrap();
        let contents = [(gain, (-6.0f32).to_le_bytes())].into();
        memory.stored.insert(1, contents);
        memory.answer(&write_flash_block(BLOCK_PRESET_BYPASS, &[5, 0, 207], true));
    }
    bench.restart().await;
    let (status, _) = bench.request("POST", "/devices/0/preset/1", "").await;
    assert_eq!((status, bench.ram(gain)), (200, (-6.0f32).to_bits()));
}

#[tokio::test(start_paused = true)]
async fn a_program_that_stops_in_the_middle_of_a_preset_blocks_none() {
    let gain = identify(10, 100).dsp_table.unwrap().outputs[0].gain;
    let begin = write_flash_block(BLOCK_PRESET_VALUES, &[4, 0, 100], true);
    let end = finish_flash_block(BLOCK_PRESET_VALUES);
    for (sent, is_away) in [
        (vec![begin.clone()], false),
        (vec![begin.clone()], true),
        (vec![read_flash(0xFF, 0xC8, 16), begin.clone(), end], false),
        (vec![begin, set_config(1, PRESET_CHANGE_NORMAL)], false),
    ] {
        let bench = Bench::hidden("stopped").await;
        let known = RECOVERY_MODIFICATION_TOKEN.repeat(4).try_into().unwrap();
        bench.memory.lock().unwrap().tokens = known;
        bench.restart().await;
        bench
            .write(r#"{"master_status":{"preset":1},"outputs":[{"index":0,"gain":-6}]}"#)
            .await;
        bench.write(r#"{"master_status":{"preset":0}}"#).await;
        let client = bench.state.get_device(0).await.unwrap();
        let mut program = BridgeProgram::default();
        for payload in sent {
            let raw = execute_raw_bridge_command(&bench.state, &client, &mut program, payload);
            raw.await.unwrap();
        }
        bench.memory.lock().unwrap().unplugged = is_away;
        client.unfinished().note_gone(program.id());
        tokio::time::sleep(Duration::from_secs(5)).await;
        bench.memory.lock().unwrap().unplugged = false;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(bench.known().await, [false, true, true, true]);
        let (status, _) = bench.request("POST", "/devices/0/preset/1", "").await;
        assert_eq!(status, 200);
        assert_eq!(bench.ram(gain), (-6.0f32).to_bits());
    }
}

#[tokio::test]
async fn a_program_on_the_bridge_cannot_hang_the_device() {
    let bench = Bench::new("harmful").await;
    let output = identify(10, 100).dsp_table.unwrap().outputs[2];
    let ratio = output.compressor.unwrap().ratio;
    let taps = output.fir.unwrap().taps_count;
    bench.memory.lock().unwrap().sent.clear();
    for payload in [
        write_dsp(ratio, 0.0, false, &Dialect::NEW),
        write_dsp_int(taps, 3),
    ] {
        let answer = bench.bridge(payload).await;
        assert!(answer.is_err());
    }
    assert!(bench.memory.lock().unwrap().sent.is_empty());
    let payload = write_dsp(ratio, 4.0, false, &Dialect::NEW);
    let answer = bench.bridge(payload).await;
    assert_eq!(answer.unwrap(), [RESP_OK]);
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

    bench.memory.lock().unwrap().slow = Some((
        |command| command[0] == CMD_SET_MUTE,
        Duration::from_secs(60),
    ));
    let (status, body) = bench
        .request("POST", "/devices/0/volume/toggle_mute", "")
        .await;
    assert_eq!(status, 504);
    assert!(body["error"].as_str().unwrap().contains("timeout"));

    bench.memory.lock().unwrap().unplugged = true;
    for path in ["/devices/0", "/devices/0/config"] {
        let (status, body) = bench.request("GET", path, "").await;
        assert_eq!(status, 503, "{path}");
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
