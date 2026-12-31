//! CLI command implementations.

#[cfg(unix)]
use crate::discover_daemon_unix;
use crate::filters;
use crate::output;
use crate::{
    BmCellArgs, BmCommand, ChannelCommand, Cli, CompressorCommand, connect, connect_all_local,
    discover_daemon_tcp, discover_network_devices, prepare_client,
};
use minidsp::client::MiniDspClient;
use minidsp::transport::tcp::TcpTransport;
use minidsp::transport::ws::WsTransport;
use minidsp_daemon::http::json::{DeviceJson, VersionJson};
use minidsp_protocol::device::dsp::{BmMixer, PeqBand};
use minidsp_protocol::harmful::refused_value;
use minidsp_protocol::rattle::{
    RattleCurrentPhase, RattlePlan, RattleRequest, RattleResponse, RattleRunState, RattleStatus,
};
use minidsp_protocol::status::{
    BmChannelConfig, BmChannelPatch, BmMixerCellConfig, BmMixerCellPatch, DeviceInfo,
};
use tokio::io::AsyncWriteExt;

#[derive(clap::Args, Clone, Debug, Default)]
pub(crate) struct RattleArgs {
    /// Comma-separated tone frequencies in Hz
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["start_hz", "end_hz", "count"])]
    tones: Option<Vec<f32>>,
    /// First logarithmically spaced frequency in Hz
    #[arg(long, requires_all = ["end_hz", "count"])]
    start_hz: Option<f32>,
    /// Last logarithmically spaced frequency in Hz
    #[arg(long, requires_all = ["start_hz", "count"])]
    end_hz: Option<f32>,
    /// Number of logarithmically spaced tones
    #[arg(long, requires_all = ["start_hz", "end_hz"])]
    count: Option<u32>,
    /// Seconds per tone
    #[arg(long)]
    hold: Option<f32>,
    /// Seconds of silence between tones
    #[arg(long)]
    gap: Option<f32>,
    /// Number of cycles through all volumes and tones
    #[arg(long)]
    cycles: Option<u32>,
    /// Comma-separated master volumes in dB, quietest first
    #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
    volume: Option<Vec<f32>>,
}

impl RattleArgs {
    fn request(&self) -> RattleRequest {
        let defaults = RattleRequest::default();
        RattleRequest {
            frequencies_hz: self.tones.clone(),
            start_hz: self.start_hz,
            end_hz: self.end_hz,
            count: self.count,
            tone_sec: self.hold.unwrap_or(defaults.tone_sec),
            gap_sec: self.gap.unwrap_or(defaults.gap_sec),
            cycles: self.cycles.unwrap_or(defaults.cycles),
            volumes_db: self.volume.clone().unwrap_or(defaults.volumes_db),
            ..defaults
        }
    }
}

/// Use HTTP rather than opening a control transport: the server owns the audio.
pub(crate) async fn rattle(cli: &Cli, args: &RattleArgs) -> Result<(), Box<dyn std::error::Error>> {
    let env_url = std::env::var("MINIDSPD_URL").ok();
    let base = cli.daemon_url.as_deref().or(env_url.as_deref());
    if base.is_none() && cli.daemon_sock.is_none() {
        return Err("rattle requires --daemon-url (or MINIDSPD_URL) pointing to a desktop daemon or ESP32 HTTP API; direct USB/TCP control transports cannot play audio".into());
    }
    let authorization = cli.authorization.as_deref();
    let request = args.request();
    RattlePlan::build(request.clone())?;
    let id = crate::device_index(cli)?;
    let path = format!("/devices/{id}/rattle");
    let body = serde_json::to_vec(&request)?;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let response = start_rattle_safely(
        rattle_http(
            cli.daemon_sock.as_deref(),
            base,
            authorization,
            "POST",
            &path,
            &body,
        ),
        &mut interrupt,
        || stop_rattle_and_confirm(cli.daemon_sock.as_deref(), base, authorization, &path),
    )
    .await?;
    let Some(response) = response else {
        return Ok(());
    };
    let machine = matches!(cli.output.as_deref(), Some("json" | "jsonline"));
    let mut previous = None;
    loop {
        let bytes = tokio::select! {
            signal = &mut interrupt => {
                signal?;
                stop_rattle_and_confirm(cli.daemon_sock.as_deref(), base, authorization, &path).await?;
                return Ok(());
            },
            bytes = rattle_http(cli.daemon_sock.as_deref(), base, authorization, "GET", &path, b"") => bytes,
        };
        let status: RattleStatus =
            match bytes.and_then(|bytes| serde_json::from_slice(&bytes).map_err(Into::into)) {
                Ok(status) => status,
                Err(error) => {
                    stop_rattle_and_confirm(cli.daemon_sock.as_deref(), base, authorization, &path)
                        .await?;
                    return Err(error);
                }
            };
        if machine {
            println!("{}", serde_json::to_string(&status)?);
        } else if let Some(current) = &status.current {
            let key = (current.step, current.phase);
            if previous != Some(key) {
                let marker = match current.phase {
                    RattleCurrentPhase::Tone => "▶",
                    RattleCurrentPhase::Gap => "gap:",
                    RattleCurrentPhase::LeadIn => "starting:",
                };
                println!(
                    "{marker} {}  (step {}/{}, cycle {}/{})",
                    current.label,
                    current.step + 1,
                    current.steps,
                    current.cycle + 1,
                    current.cycles
                );
                previous = Some(key);
            }
        }
        let last = status
            .last
            .as_ref()
            .filter(|run| run.started_at_us == response.started_at_us)
            .ok_or("rattle session was replaced or its status is unavailable")?;
        if !status.playing {
            if !machine {
                println!(
                    "{}",
                    serde_json::to_value(last.state)?
                        .as_str()
                        .unwrap_or("unknown")
                );
                for error in [
                    &last.error,
                    &last.volume_restore_error,
                    &last.source_restore_error,
                ]
                .into_iter()
                .flatten()
                {
                    eprintln!("{error}");
                }
            }
            return if last.state == RattleRunState::Failed {
                Err(last
                    .error
                    .clone()
                    .unwrap_or_else(|| "rattle session failed".into())
                    .into())
            } else {
                Ok(())
            };
        }
        tokio::select! {
            signal = &mut interrupt => {
                signal?;
                stop_rattle_and_confirm(cli.daemon_sock.as_deref(), base, authorization, &path).await?;
                return Ok(());
            },
            _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {},
        }
    }
}

async fn start_rattle_safely<S, I, C, F>(
    start: S,
    interrupt: I,
    mut cleanup: C,
) -> Result<Option<RattleResponse>, Box<dyn std::error::Error>>
where
    S: std::future::Future<Output = Result<Vec<u8>, Box<dyn std::error::Error>>>,
    I: std::future::Future<Output = std::io::Result<()>>,
    C: FnMut() -> F,
    F: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
{
    tokio::pin!(start);
    tokio::pin!(interrupt);
    let result = tokio::select! {
        biased;
        signal = &mut interrupt => {
            signal?;
            // Request stop immediately while the POST is still pending. Wait
            // for it to settle, then stop/confirm again to cover a delayed start.
            let (_, stopped) = tokio::join!(&mut start, cleanup());
            stopped?;
            cleanup().await?;
            return Ok(None);
        },
        result = &mut start => result,
    };
    match result {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(response) => Ok(Some(response)),
            Err(error) => {
                cleanup().await?;
                Err(error.into())
            }
        },
        Err(error) => {
            // A complete HTTP rejection is definitive. Transport failures
            // (including timeouts/truncated replies) can hide a running worker.
            if !error.to_string().starts_with("HTTP/1.1 ") {
                cleanup().await?;
            }
            Err(error)
        }
    }
}

async fn stop_rattle_and_confirm(
    socket: Option<&str>,
    base: Option<&str>,
    authorization: Option<&str>,
    path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    stop_rattle_and_confirm_with(path, |method, path| async move {
        rattle_http(socket, base, authorization, method, &path, b"").await
    })
    .await
}

async fn stop_rattle_and_confirm_with<F, Fut>(
    path: &str,
    mut http: F,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: FnMut(&'static str, String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, Box<dyn std::error::Error>>>,
{
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    let confirm = async {
        loop {
            let stopped = http("POST", format!("{path}/stop")).await;
            let accepted = stopped
                .as_ref()
                .map(|_| true)
                .unwrap_or_else(|error| error.to_string().starts_with("HTTP/1.1 409 "));
            if accepted {
                let status = http("GET", path.to_string()).await;
                // ESP32 rattle status has no active run during startup; /play's
                // shared busy flag also covers setup and restoration.
                let play_path = path.trim_end_matches("/rattle").to_string() + "/play";
                let play = http("GET", play_path).await;
                if let (Ok(status), Ok(play)) = (status, play) {
                    let status: RattleStatus = serde_json::from_slice(&status)?;
                    let play: minidsp_protocol::playback::PlaybackStatus =
                        serde_json::from_slice(&play)?;
                    if !status.playing && !play.playing {
                        if let Some(run) = status.last {
                            for error in [
                                run.error,
                                run.volume_restore_error,
                                run.source_restore_error,
                            ]
                            .into_iter()
                            .flatten()
                            {
                                eprintln!("{error}");
                            }
                        }
                        return Ok(());
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    };
    tokio::time::timeout_at(deadline, confirm).await
        .map_err(|_| "could not confirm rattle stopped after 120 s; check the device before leaving it unattended")?
}

async fn rattle_http(
    socket: Option<&str>,
    base: Option<&str>,
    authorization: Option<&str>,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let addr = base
        .map(crate::normalize_http_addr)
        .unwrap_or_else(|| "localhost".into());
    let auth = authorization
        .filter(|_| socket.is_none())
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut request = request.into_bytes();
    request.extend_from_slice(body);
    let exchange = async {
        #[cfg(unix)]
        if let Some(socket) = socket {
            let mut stream = tokio::net::UnixStream::connect(socket).await?;
            stream.write_all(&request).await?;
            return crate::read_http_response(&mut stream).await;
        }
        #[cfg(not(unix))]
        if socket.is_some() {
            return Err(std::io::Error::other(
                "Unix sockets are unsupported on this platform",
            ));
        }
        let mut stream = tokio::net::TcpStream::connect(&addr).await?;
        stream.write_all(&request).await?;
        crate::read_http_response(&mut stream).await
    };
    let data = tokio::time::timeout(std::time::Duration::from_secs(30), exchange).await??;
    parse_rattle_http_response(&data)
}

fn parse_rattle_http_response(data: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let end = crate::find_subslice(data, b"\r\n\r\n").ok_or("invalid HTTP response")?;
    let head = std::str::from_utf8(&data[..end])?;
    let raw = &data[end + 4..];
    let body = if crate::header_contains_token(head, "Transfer-Encoding", "chunked") {
        crate::decode_chunked_body(raw)?
    } else {
        raw.to_vec()
    };
    if head
        .lines()
        .next()
        .and_then(|s| s.split_whitespace().nth(1))
        != Some("200")
    {
        return Err(format!(
            "{}: {}",
            head.lines().next().unwrap_or(head),
            String::from_utf8_lossy(&body)
        )
        .into());
    }
    Ok(body)
}

fn print_probe_device(
    index: usize,
    product_name: &str,
    serial: impl std::fmt::Display,
    url: &str,
    hw_id: impl std::fmt::Display,
    dsp_version: impl std::fmt::Display,
) {
    println!(
        "{index}: Found {product_name} with serial {serial} at {url} [hw_id: {hw_id}, dsp_version: {dsp_version}]"
    );
}

trait ProbeDeviceView {
    fn product_name(&self) -> &str;
    fn serial(&self) -> u32;
    fn url(&self) -> &str;
    fn hw_id(&self) -> u8;
    fn dsp_version(&self) -> u8;
}

impl ProbeDeviceView for DeviceInfo {
    fn product_name(&self) -> &str {
        &self.product_name
    }

    fn serial(&self) -> u32 {
        self.version.serial
    }

    fn url(&self) -> &str {
        &self.url
    }

    fn hw_id(&self) -> u8 {
        self.version.hw_id
    }

    fn dsp_version(&self) -> u8 {
        self.version.dsp_version
    }
}

impl ProbeDeviceView for DeviceJson {
    fn product_name(&self) -> &str {
        &self.product_name
    }

    fn serial(&self) -> u32 {
        self.version.serial
    }

    fn url(&self) -> &str {
        &self.url
    }

    fn hw_id(&self) -> u8 {
        self.version.hw_id
    }

    fn dsp_version(&self) -> u8 {
        self.version.dsp_version
    }
}

fn print_discovered_devices<T: ProbeDeviceView>(devices: &[T]) -> bool {
    for (i, dev) in devices.iter().enumerate() {
        print_probe_device(
            i,
            dev.product_name(),
            dev.serial(),
            dev.url(),
            dev.hw_id(),
            dev.dsp_version(),
        );
    }
    !devices.is_empty()
}

fn device_json_from_info(info: &DeviceInfo) -> DeviceJson {
    DeviceJson {
        url: info.url.clone(),
        version: VersionJson {
            hw_id: info.version.hw_id,
            fw_major: info.version.fw_major,
            fw_minor: info.version.fw_minor,
            dsp_version: info.version.dsp_version,
            serial: info.version.serial,
        },
        product_name: info.product_name.clone(),
    }
}

fn render_probe_devices(
    devices: &[DeviceJson],
    format: Option<&str>,
) -> Result<bool, Box<dyn std::error::Error>> {
    match format {
        Some("jsonline") => {
            for device in devices {
                println!("{}", serde_json::to_string(device)?);
            }
        }
        Some("json") => println!("{}", serde_json::to_string_pretty(devices)?),
        _ => {
            return Ok(print_discovered_devices(devices));
        }
    }

    Ok(true)
}

/// Print device status.
pub async fn status(
    client: &MiniDspClient,
    format: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let summary = client.get_status_summary().await?;

    match format {
        Some("jsonline") => output::print_status_json(&summary, false)?,
        Some("json") => output::print_status_json(&summary, true)?,
        _ => output::print_status_text(&summary, client.profile()),
    }
    Ok(())
}

/// Enumerate connected devices.
pub async fn probe(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let mut devices_out = Vec::new();
    let env_sock = std::env::var("MINIDSP_SOCK").ok();
    let env_tcp = std::env::var("MINIDSP_TCP").ok();
    let env_url = std::env::var("MINIDSP_URL").ok();
    let env_daemon_url = std::env::var("MINIDSPD_URL").ok();
    let env_usb = std::env::var("MINIDSP_USB").ok();

    if let Some(path) = cli.daemon_sock.as_deref().or(env_sock.as_deref()) {
        #[cfg(unix)]
        {
            devices_out.extend(discover_daemon_unix(path).await?);
        }
    } else if let Some(addr) = cli.tcp.as_deref().or(env_tcp.as_deref()) {
        let client = MiniDspClient::connect(Box::new(
            TcpTransport::connect(&crate::tcp_address(addr)).await?,
        ))
        .await?;
        devices_out.push(device_json_from_info(&client.device_info()));
    } else if let Some(url) = cli.url.as_deref().or(env_url.as_deref()) {
        if let Some(addr) = url.strip_prefix("tcp://") {
            let client = MiniDspClient::connect(Box::new(
                TcpTransport::connect(&crate::tcp_address(addr)).await?,
            ))
            .await?;
            devices_out.push(device_json_from_info(&client.device_info()));
        } else if (url.starts_with("http://") || url.starts_with("ws://")) && !url.ends_with("/ws")
        {
            devices_out.extend(discover_daemon_tcp(url).await?);
        } else if url.starts_with("http://") || url.starts_with("ws://") {
            let client =
                MiniDspClient::connect(Box::new(WsTransport::connect(url, 0).await?)).await?;
            devices_out.push(device_json_from_info(&client.device_info()));
        } else if url.starts_with("usb://") || url.starts_with("usb:") {
            let client = crate::connect_transport_url(url, 0).await?;
            devices_out.push(device_json_from_info(&client.device_info()));
        } else {
            return Err(crate::unsupported_url(url).into());
        }
    } else if let Some(url) = cli.daemon_url.as_deref().or(env_daemon_url.as_deref()) {
        devices_out.extend(
            crate::discover_daemon_tcp_authenticated(url, cli.authorization.as_deref()).await?,
        );
    } else if let Some(path) = cli.usb.as_deref().or(env_usb.as_deref()) {
        let transport = crate::open_usb_selector(path, 0)?;
        let client = MiniDspClient::connect(Box::new(transport)).await?;
        devices_out.push(device_json_from_info(&client.device_info()));
    } else {
        #[cfg(unix)]
        let daemon = crate::daemon_is_listening().await;
        #[cfg(not(unix))]
        let daemon = false;
        if daemon {
            #[cfg(unix)]
            devices_out.extend(discover_daemon_unix(crate::DEFAULT_SOCKET).await?);
        } else {
            for client in crate::discover_local_clients().await? {
                devices_out.push(device_json_from_info(&client.device_info()));
            }
        }
    }

    let printed = render_probe_devices(&devices_out, cli.output.as_deref())?;
    if !printed {
        println!("No MiniDSP devices found");
    }

    if matches!(&cli.command, Some(crate::Command::Probe { net: true })) {
        println!("Probing for network devices...");
        let devices = discover_network_devices(std::time::Duration::from_secs(8))?;
        if devices.is_empty() {
            println!("No network devices detected");
        } else {
            for device in devices {
                println!(
                    "Found: {} ({}) [hw_id: {}, dsp_version: {}, serial: {}]",
                    device.hostname, device.ip, device.hw_id, device.dsp_version, device.serial
                );
            }
        }
    }

    Ok(())
}

/// Execute commands from a file (minidsp -f <file>).
pub async fn execute_file(path: &str, cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let contents = if path == "-" {
        use std::io::Read;
        let mut contents = String::new();
        std::io::stdin().read_to_string(&mut contents)?;
        contents
    } else {
        std::fs::read_to_string(path)?
    };
    if cli._all_local_devices {
        let mut clients = connect_all_local(cli).await?;
        for client in &mut clients {
            prepare_client(client, cli).await?;
        }
        for (line_num, line) in contents.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            for client in &clients {
                if let Err(e) = execute_line(client, line, cli.output.as_deref()).await {
                    eprintln!("Error on line {}: {e}", line_num + 1);
                    return Err(e);
                }
            }
        }
        return Ok(());
    }

    let mut client = connect(cli).await?;
    prepare_client(&mut client, cli).await?;

    for (line_num, line) in contents.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Err(e) = execute_line(&client, line, cli.output.as_deref()).await {
            eprintln!("Error on line {}: {e}", line_num + 1);
            return Err(e);
        }
    }
    Ok(())
}

/// Execute a single command line (from -f file or interactive).
pub(crate) async fn execute_line(
    client: &MiniDspClient,
    line: &str,
    output: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    use clap::Parser;
    let words = shlex::split(line).ok_or("invalid quoting in command file")?;
    if words.is_empty() {
        return Ok(());
    }
    let mut parsed = Cli::try_parse_from(std::iter::once("minidsp".to_string()).chain(words))?;
    parsed.output = output.map(str::to_owned);
    if matches!(
        parsed.command,
        Some(
            crate::Command::Probe { .. }
                | crate::Command::Server { .. }
                | crate::Command::Rattle(_)
        )
    ) {
        return Err("command is not supported in a command file".into());
    }
    crate::execute_command(client, &parsed).await
}

/// The PEQ bands of a channel.
fn peq_bands(
    client: &MiniDspClient,
    is_input: bool,
    channel: u8,
) -> Result<&'static [PeqBand], Box<dyn std::error::Error>> {
    let table = client
        .profile()
        .dsp_table
        .ok_or("device does not support PEQ")?;
    let channel = usize::from(channel);
    if is_input {
        table.inputs.get(channel).map(|input| input.peq)
    } else {
        table.outputs.get(channel).map(|output| output.peq)
    }
    .ok_or_else(|| {
        let kind = if is_input { "input" } else { "output" };
        format!("{kind} channel {channel} out of range").into()
    })
}

fn get_channel_gain_addr(
    client: &MiniDspClient,
    is_input: bool,
    ch: u8,
) -> Result<u16, Box<dyn std::error::Error>> {
    let table = client
        .profile()
        .dsp_table
        .ok_or("device does not support channel gain")?;
    if is_input {
        let ch_def = table
            .inputs
            .get(ch as usize)
            .ok_or_else(|| format!("input channel {ch} out of range"))?;
        ch_def
            .gain
            .ok_or_else(|| format!("input channel {ch} does not have gain control").into())
    } else {
        let ch_def = table
            .outputs
            .get(ch as usize)
            .ok_or_else(|| format!("output channel {ch} out of range"))?;
        Ok(ch_def.gain)
    }
}

fn get_channel_mute_addr(
    client: &MiniDspClient,
    is_input: bool,
    ch: u8,
) -> Result<u16, Box<dyn std::error::Error>> {
    let table = client
        .profile()
        .dsp_table
        .ok_or("device does not support channel mute")?;
    if is_input {
        let ch_def = table
            .inputs
            .get(ch as usize)
            .ok_or_else(|| format!("input channel {ch} out of range"))?;
        ch_def
            .mute
            .ok_or_else(|| format!("input channel {ch} does not have mute control").into())
    } else {
        let ch_def = table
            .outputs
            .get(ch as usize)
            .ok_or_else(|| format!("output channel {ch} out of range"))?;
        Ok(ch_def.mute)
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn bm_channel_line(channel: &BmChannelConfig) -> String {
    format!(
        "input {}: gain={:+.2} dB  mute={}",
        channel.index,
        channel.gain_db,
        on_off(channel.muted)
    )
}

fn bm_cell_line(cell: &BmMixerCellConfig) -> String {
    format!(
        "{} -> {}: enable={}  gain={:+.2} dB  invert={}",
        cell.row,
        cell.col,
        on_off(cell.enabled),
        cell.gain_db,
        on_off(cell.polarity_inverted)
    )
}

async fn bm_cell(
    client: &MiniDspClient,
    mixer: BmMixer,
    row: u8,
    col: u8,
    cell: BmCellArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let patch = BmMixerCellPatch {
        enabled: cell.enable,
        gain_db: cell.gain,
        polarity_inverted: cell.invert,
    };
    if patch == BmMixerCellPatch::default() {
        let cell = client.read_bm_mixer_cell(mixer, row, col).await?;
        println!("{}", bm_cell_line(&cell));
    } else {
        client.set_bm_mixer_cell(mixer, row, col, patch).await?;
    }
    Ok(())
}

/// Handle `minidsp bm` subcommands.
pub async fn bm_command(
    client: &MiniDspClient,
    cmd: BmCommand,
) -> Result<(), Box<dyn std::error::Error>> {
    if !client.supports_bass_management() {
        return Err("this device has no bass management".into());
    }
    match cmd {
        BmCommand::Status => {
            let state = client.read_bass_management_state().await?;
            println!("What the inputs add to the bass sum:");
            for channel in &state.channels {
                println!("  {}", bm_channel_line(channel));
            }
            println!(
                "Mixer in front of Dirac Live (row {} is the bass sum with the LFE channel):",
                state.rows - 1
            );
            for cell in &state.mixer {
                println!("  {}", bm_cell_line(cell));
            }
            println!("Mixer to the outputs:");
            for cell in &state.output_mixer {
                println!("  {}", bm_cell_line(cell));
            }
        }
        BmCommand::Channel {
            channel,
            gain,
            mute,
        } => {
            let patch = BmChannelPatch {
                muted: mute,
                gain_db: gain,
            };
            if patch == BmChannelPatch::default() {
                let channel = client.read_bm_channel(channel).await?;
                println!("{}", bm_channel_line(&channel));
            } else {
                client.set_bm_channel(channel, patch).await?;
            }
        }
        BmCommand::Mixer { row, col, cell } => {
            bm_cell(client, BmMixer::Bass, row, col, cell).await?;
        }
        BmCommand::OutputMixer { row, col, cell } => {
            bm_cell(client, BmMixer::Output, row, col, cell).await?;
        }
    }
    Ok(())
}

/// Handle input/output channel subcommands from clap.
pub async fn channel_command(
    client: &MiniDspClient,
    is_input: bool,
    channel: u8,
    cmd: ChannelCommand,
) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        ChannelCommand::Gain { db } => {
            let addr = get_channel_gain_addr(client, is_input, channel)?;
            client.set_channel_gain(addr, db, true).await?;
        }
        ChannelCommand::Mute { state } => {
            let addr = get_channel_mute_addr(client, is_input, channel)?;
            client.set_channel_mute(addr, state).await?;
        }
        ChannelCommand::Delay { ms } => {
            let table = client
                .profile()
                .dsp_table
                .ok_or("device does not support channel delay")?;
            let ch_def = if is_input {
                return Err("input delay not supported".into());
            } else {
                table
                    .outputs
                    .get(channel as usize)
                    .ok_or_else(|| format!("output channel {channel} out of range"))?
            };
            let delay_addr = ch_def
                .delay
                .ok_or("output channel does not have delay control")?;
            let delay = std::time::Duration::try_from_secs_f32(ms / 1000.0)
                .map_err(|_| "a delay must be 0 ms or longer")?;
            let samples = client.profile().delay_samples(delay)?;
            client
                .set_channel_delay_samples(delay_addr, samples, true)
                .await?;
        }
        ChannelCommand::Invert { state } => {
            let table = client
                .profile()
                .dsp_table
                .ok_or("device does not support polarity inversion")?;
            let ch_def = if is_input {
                return Err("input polarity inversion not supported".into());
            } else {
                table
                    .outputs
                    .get(channel as usize)
                    .ok_or_else(|| format!("output channel {channel} out of range"))?
            };
            let polarity = ch_def
                .polarity
                .ok_or("output channel does not have polarity inversion")?;
            client.set_invert(polarity, state).await?;
        }
        ChannelCommand::Peq { ref index, ref cmd } => {
            let bands = peq_bands(client, is_input, channel)?;
            filters::peq(client, bands, index, cmd).await?;
        }
        ChannelCommand::Crossover { ref cmd } => {
            if is_input {
                return Err("crossover not available on input channels".into());
            }
            let table = client
                .profile()
                .dsp_table
                .ok_or("device does not support crossover")?;
            let ch_def = table
                .outputs
                .get(channel as usize)
                .ok_or_else(|| format!("output channel {channel} out of range"))?;
            if ch_def.crossover.is_empty() {
                return Err("output channel does not have crossover".into());
            }
            filters::crossover(client, ch_def.crossover, cmd).await?;
        }
        ChannelCommand::Compressor {
            ref cmd,
            bypass,
            threshold,
            ratio,
            attack,
            release,
        } => {
            if is_input {
                return Err("compressor not available on input channels".into());
            }
            let table = client
                .profile()
                .dsp_table
                .ok_or("device does not support compressor")?;
            let ch_def = table
                .outputs
                .get(channel as usize)
                .ok_or_else(|| format!("output channel {channel} out of range"))?;
            let comp = ch_def
                .compressor
                .ok_or("output channel does not have compressor")?;
            let values = [
                (threshold, comp.threshold),
                (ratio, comp.ratio),
                (attack, comp.attack),
                (release, comp.release),
            ];
            let values = || {
                let given = values.into_iter();
                given.filter_map(|(value, addr)| Some((addr, value?)))
            };
            let mut refused =
                values().filter_map(|(addr, value)| refused_value(client.profile(), addr, value));
            if let Some(reason) = refused.next() {
                return Err(reason.into());
            }
            if let Some(bypass) = bypass {
                client.set_status_bypass(comp.bypass, bypass).await?;
            }
            for (addr, value) in values() {
                client.set_compressor_value(addr, value).await?;
            }
            match cmd {
                None => {}
                Some(CompressorCommand::Bypass { state }) => {
                    client.set_status_bypass(comp.bypass, *state).await?;
                }
                Some(CompressorCommand::Set {
                    threshold,
                    ratio,
                    attack,
                    release,
                }) => {
                    if *attack <= 0.0 || *release <= 0.0 {
                        return Err("attack and release must be > 0 ms".into());
                    }
                    if *ratio < 1.0 {
                        return Err("ratio must be >= 1.0".into());
                    }
                    for (addr, value) in [
                        (comp.ratio, *ratio),
                        (comp.attack, *attack),
                        (comp.release, *release),
                        (comp.threshold, *threshold),
                    ] {
                        client.set_compressor_value(addr, value).await?;
                    }
                }
            }
        }
        ChannelCommand::Fir { ref cmd } => {
            let table = client
                .profile()
                .dsp_table
                .ok_or("device does not support FIR")?;
            let fir = if is_input {
                table
                    .inputs
                    .get(channel as usize)
                    .ok_or_else(|| format!("input channel {channel} out of range"))?
                    .fir
                    .ok_or("input channel does not have FIR filter")?
            } else {
                table
                    .outputs
                    .get(channel as usize)
                    .ok_or_else(|| format!("output channel {channel} out of range"))?
                    .fir
                    .ok_or("output channel does not have FIR filter")?
            };
            filters::fir(client, fir, cmd).await?;
        }
        ChannelCommand::Routing {
            output,
            gain_db,
            value,
            off,
            invert,
        } => {
            if !is_input {
                return Err("routing only available on input channels".into());
            }
            let mut enable = false;
            match gain_db.as_str() {
                "gain" => {
                    client
                        .set_routing_gain(
                            channel,
                            output,
                            value.ok_or("missing routing gain")?.parse()?,
                            true,
                        )
                        .await?
                }
                "enable" => {
                    enable = crate::parse_on_off(&value.ok_or("missing routing state")?)?;
                    if !enable {
                        client
                            .set_routing_enabled(channel, output, false, true)
                            .await?;
                    }
                }
                _ => {
                    let gain = gain_db.parse()?;
                    enable = !off;
                    if off {
                        client
                            .set_routing_enabled(channel, output, false, true)
                            .await?;
                    }
                    client.set_routing_gain(channel, output, gain, true).await?;
                }
            }
            if let Some(inverted) = invert {
                client
                    .set_routing_polarity(channel, output, inverted)
                    .await?;
            }
            if enable {
                client
                    .set_routing_enabled(channel, output, true, true)
                    .await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn upstream_compressor_and_routing_arguments() {
        let cli = Cli::try_parse_from([
            "minidsp",
            "output",
            "0",
            "compressor",
            "-b",
            "off",
            "-t",
            "-15",
            "-k",
            "4",
            "-a",
            "10",
            "-r",
            "100",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(crate::Command::Output {
                cmd: ChannelCommand::Compressor {
                    bypass: Some(false),
                    threshold: Some(-15.0),
                    ratio: Some(4.0),
                    attack: Some(10.0),
                    release: Some(100.0),
                    cmd: None
                },
                ..
            })
        ));
        let parsed =
            Cli::try_parse_from(["minidsp", "input", "0", "routing", "1", "-3.5", "--off"])
                .unwrap();
        assert!(matches!(
            parsed.command,
            Some(crate::Command::Input {
                cmd: ChannelCommand::Routing {
                    off: true,
                    value: None,
                    ..
                },
                ..
            })
        ));
        for command in [
            "input 0 routing 1 gain -- -3.5",
            "input 0 routing 1 enable off",
            "input 0 routing 1 -3.5 --off",
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("minidsp").chain(command.split_whitespace()))
                    .is_ok()
            );
        }
    }

    #[test]
    fn rattle_arguments_preserve_defaults_and_parse_negative_volume_lists() {
        let cli = Cli::try_parse_from(["minidsp", "rattle"]).unwrap();
        let Some(crate::Command::Rattle(args)) = cli.command else {
            panic!("expected rattle")
        };
        assert_eq!(args.request(), RattleRequest::default());
        let cli = Cli::try_parse_from([
            "minidsp",
            "--daemon-url",
            "http://board:5380",
            "-d",
            "2",
            "-o",
            "jsonline",
            "rattle",
            "--tones",
            "20,25,31.5",
            "--hold",
            "4",
            "--gap",
            "1",
            "--cycles",
            "2",
            "--volume",
            "-40,-30",
        ])
        .unwrap();
        assert_eq!(cli.device_index, Some(2));
        let Some(crate::Command::Rattle(args)) = cli.command else {
            panic!("expected rattle")
        };
        let request = args.request();
        assert_eq!(request.frequencies_hz, Some(vec![20.0, 25.0, 31.5]));
        assert_eq!(request.volumes_db, vec![-40.0, -30.0]);
        assert_eq!(request.cycles, 2);
        assert!(RattlePlan::build(request).is_ok());
    }

    #[test]
    fn rattle_log_spacing_requires_complete_exclusive_arguments() {
        for flags in [
            vec!["--start-hz", "20"],
            vec!["--end-hz", "80"],
            vec!["--count", "3"],
            vec![
                "--tones",
                "40",
                "--start-hz",
                "20",
                "--end-hz",
                "80",
                "--count",
                "3",
            ],
        ] {
            assert!(Cli::try_parse_from(["minidsp", "rattle"].into_iter().chain(flags)).is_err());
        }
        let cli = Cli::try_parse_from([
            "minidsp",
            "rattle",
            "--start-hz",
            "20",
            "--end-hz",
            "80",
            "--count",
            "3",
        ])
        .unwrap();
        let Some(crate::Command::Rattle(args)) = cli.command else {
            panic!("expected rattle")
        };
        let plan = RattlePlan::build(args.request()).unwrap();
        assert_eq!(plan.schedule().frequencies_hz, vec![20.0, 40.0, 80.0]);
    }

    #[tokio::test]
    async fn rattle_stop_retries_startup_conflict_until_shared_busy_flag_is_clear() {
        use std::cell::RefCell;
        let requests = RefCell::new(Vec::new());
        stop_rattle_and_confirm_with("/devices/1/rattle", |method, path| {
            let mut requests = requests.borrow_mut();
            requests.push((method, path.clone()));
            let result = match requests.len() {
                1 => Err("HTTP/1.1 409 Conflict: not started yet".into()),
                2 | 5 => Ok(br#"{"playing":false}"#.to_vec()),
                3 => Ok(br#"{"playing":true}"#.to_vec()),
                4 | 6 => Ok(br#"{"playing":false}"#.to_vec()),
                _ => panic!("confirmation should have finished"),
            };
            async { result }
        })
        .await
        .unwrap();
        assert_eq!(
            &*requests.borrow(),
            &[
                ("POST", "/devices/1/rattle/stop".to_string()),
                ("GET", "/devices/1/rattle".to_string()),
                ("GET", "/devices/1/play".to_string()),
                ("POST", "/devices/1/rattle/stop".to_string()),
                ("GET", "/devices/1/rattle".to_string()),
                ("GET", "/devices/1/play".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn rattle_start_timeout_and_connection_drop_always_stop_and_confirm() {
        use std::cell::Cell;
        for message in [
            "deadline has elapsed",
            "connection reset",
            "invalid HTTP response",
        ] {
            let calls = Cell::new(0);
            let result = start_rattle_safely(
                async { Err(message.into()) },
                std::future::pending(),
                || {
                    calls.set(calls.get() + 1);
                    async { Ok(()) }
                },
            )
            .await;
            assert!(result.is_err());
            assert_eq!(calls.get(), 1);
        }
    }

    #[tokio::test]
    async fn rattle_start_interrupt_stops_before_post_settles_and_again_afterwards() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let start = async {
            tokio::task::yield_now().await;
            assert!(calls.get() >= 1, "stop must be sent while POST is pending");
            Err("deadline has elapsed".into())
        };
        let result = start_rattle_safely(start, async { Ok(()) }, || {
            calls.set(calls.get() + 1);
            async { Ok(()) }
        })
        .await
        .unwrap();
        assert!(result.is_none());
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn rattle_http_decodes_chunked_status_and_reports_errors() {
        assert_eq!(parse_rattle_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n11\r\n{\"playing\":false}\r\n0\r\n\r\n").unwrap(), b"{\"playing\":false}");
        let error =
            parse_rattle_http_response(b"HTTP/1.1 409 Conflict\r\n\r\n{\"error\":\"busy\"}")
                .unwrap_err()
                .to_string();
        assert!(error.contains("409"));
        assert!(error.contains("busy"));
    }

    #[test]
    fn version_clears_ezbeq_htx_input_gate() {
        // ezBEQ enables Flex HTx input PEQs only when the last token of
        // `minidsp -V` is semver > 0.1.12 (see docs/ref-compatibility.md).
        let parse = |version: &str| -> Vec<u64> {
            version
                .split(['+', '-'])
                .next()
                .unwrap()
                .split('.')
                .map(|part| part.parse().unwrap())
                .collect()
        };
        assert!(parse(env!("CARGO_PKG_VERSION")) > parse("0.1.12"));
    }
}
