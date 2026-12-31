use clap::{Parser, Subcommand};
use minidsp::client::{ClientError, MiniDspClient};
use minidsp::transport::hid::HidTransport;
use minidsp::transport::tcp::TcpTransport;
use minidsp::transport::ws::WsTransport;
use minidsp_daemon::http::json::DeviceJson;
use minidsp_protocol::source::Source;
use serde::Deserialize;
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing_subscriber::Layer;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

mod cli;
mod filters;
mod output;
mod server;

#[derive(Parser)]
#[command(name = "minidsp", version, about = "MiniDSP controller")]
struct Cli {
    /// Output format
    #[arg(short = 'o', long, value_name = "FORMAT", value_parser = ["text", "json", "jsonline"])]
    output: Option<String>,

    /// Execute commands from a file
    #[arg(short = 'f', long, value_name = "FILE")]
    file: Option<String>,

    /// Force device kind (compatibility with minidsp-rs --force-kind)
    #[arg(long = "force-kind", value_name = "KIND")]
    force_kind: Option<String>,

    /// Select device by index when multiple are connected
    #[arg(long = "device-index", short = 'd', value_name = "INDEX")]
    device_index: Option<usize>,

    /// Connect to any transport URL (tcp://host:port, usb://path, or usb:path)
    #[arg(long, value_name = "URL")]
    url: Option<String>,

    /// Connect via TCP instead of USB
    #[arg(long, value_name = "ADDR")]
    tcp: Option<String>,

    /// Connect to daemon Unix socket
    #[arg(long = "daemon-sock", value_name = "PATH")]
    daemon_sock: Option<String>,

    /// Connect to daemon via WebSocket (ws://host:5380/devices/{id}/ws)
    #[arg(long = "daemon-url", value_name = "URL")]
    daemon_url: Option<String>,

    /// Password file for a protected board (overrides MINIDSP_PASSWORD); one trailing newline is removed
    #[arg(long, value_name = "PATH")]
    password_file: Option<PathBuf>,

    #[arg(skip)]
    authorization: Option<String>,

    /// Connect to a specific USB path or vid[:pid] selector
    #[arg(long, value_name = "PATH")]
    usb: Option<String>,

    /// Verbose logging (repeat for more: -v, -vv, -vvv)
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,

    /// Log commands and responses to a file
    #[arg(long = "log", value_name = "FILE")]
    log_path: Option<PathBuf>,

    /// Use all locally-connected devices (daemon mode)
    #[arg(long = "all-local-devices", hide = true)]
    _all_local_devices: bool,

    /// Deprecated: use --force-kind instead (accepted for backward compat)
    #[arg(long = "force-device", value_name = "SERIAL", hide = true)]
    _force_device: Option<String>,

    /// Deprecated: use --force-kind instead (accepted for backward compat)
    #[arg(long = "force-dsp", value_name = "DSP", hide = true)]
    _force_dsp: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

fn resolve_authorization(
    file: Option<&std::path::Path>,
    env: Option<String>,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let password = if let Some(path) = file {
        let mut text =
            std::fs::read_to_string(path).map_err(|_| "could not read password file as UTF-8")?;
        if text.ends_with('\n') {
            text.pop();
            if text.ends_with('\r') {
                text.pop();
            }
        }
        Some(text)
    } else {
        env.filter(|password| !password.is_empty())
    };
    password
        .map(|password| {
            if password.is_empty() || password.len() > minidsp_protocol::auth::MAX_PASSWORD_BYTES {
                return Err("password must be 1–128 UTF-8 bytes".into());
            }
            Ok(minidsp_protocol::auth::basic_header(&password))
        })
        .transpose()
}

/// Map a --force-kind string to (hw_id, dsp_version).
fn resolve_force_kind(kind: &str) -> Option<(u8, u8)> {
    match kind.to_lowercase().as_str() {
        "2x4hd" | "2x4-hd" | "m2x4hd" => Some((10, 100)),
        "ddrc24" | "ddrc-24" | "mddrc24" => Some((10, 101)),
        "flex" | "mflex" => Some((27, 100)),
        "flex-dl" | "flexdl" => Some((27, 101)),
        "shd" => Some((14, 105)),
        "shd-studio" | "shdstudio" => Some((17, 105)),
        "shd-power" | "shdpower" => Some((21, 105)),
        "flex-eight" | "flexeight" | "flex8" => Some((30, 110)),
        "flex-eight-dl" | "flexeightdl" | "flex8dl" => Some((30, 111)),
        "flex-ht" | "flexht" => Some((31, 115)),
        "flex-htx" | "flexhtx" => Some((32, 115)),
        "4x10hd" | "4x10-hd" | "m4x10hd" => Some((1, 0)),
        "10x10hd" | "10x10-hd" | "m10x10hd" => Some((1, 51)),
        "nanodigi-2x8" | "nanodigi2x8" => Some((2, 54)),
        "2x4" | "m2x4" => Some((2, 22)),
        "msharc-4x8" | "minisharc" | "msharc4x8" => Some((4, 0)),
        "ddrc-88bm" | "ddrc88bm" => Some((6, 95)),
        "cdsp-8x12v2" | "cdsp8x12v2" | "c8x12v2" => Some((11, 97)),
        "generic" => Some((0, 0)),
        _ => None,
    }
}

#[derive(Subcommand, Clone)]
enum Command {
    /// Print device status (default if no command given)
    Status,
    /// Find room rattles with steady tones through a daemon or ESP32 HTTP API
    Rattle(cli::RattleArgs),
    /// Enumerate connected devices
    Probe {
        /// Listen for advertisement broadcasts from WI-DG / network daemons
        #[arg(long, short)]
        net: bool,
    },
    /// Start the HTTP API daemon
    Server {
        /// Bind address [default: the config file's, else 0.0.0.0:5380]
        #[arg(long)]
        bind: Option<String>,
        /// TOML config file (minidsp-rs compatible)
        #[arg(long = "config", value_name = "FILE")]
        config: Option<String>,
        /// Name in the UDP discovery beacons
        #[arg(long)]
        advertise: Option<String>,
        /// IP address in the UDP discovery beacons
        #[arg(long)]
        ip: Option<String>,
    },
    /// Set master volume in dB
    Gain {
        /// Volume in dB, from -127 to 0
        #[arg(allow_hyphen_values = true)]
        db: f32,
        /// Relative adjustment (add to current volume instead of absolute)
        #[arg(long, short = 'r')]
        relative: bool,
    },
    /// Set mute state (on/off/toggle)
    Mute {
        /// on, off, or toggle
        state: String,
    },
    /// Set input source
    Source { name: String },
    /// Switch preset (0-3)
    Config { preset: u8 },
    /// Set Dirac Live bypass (on/off/toggle)
    Dirac {
        /// on, off, or toggle
        state: String,
    },
    /// Input channel commands
    Input {
        /// Channel index (0-based)
        channel: u8,
        #[command(subcommand)]
        cmd: ChannelCommand,
    },
    /// Output channel commands
    Output {
        /// Channel index (0-based)
        channel: u8,
        #[command(subcommand)]
        cmd: ChannelCommand,
    },
    /// Bass management (Flex HT, Flex HTx and DDRC-88BM only)
    Bm {
        #[command(subcommand)]
        cmd: BmCommand,
    },
    /// Send raw hex commands to the device (for debugging)
    Debug {
        #[command(subcommand)]
        cmd: DebugCommand,
    },
    /// Export controller-side device snapshots
    Snapshot {
        #[command(subcommand)]
        cmd: SnapshotCommand,
    },
}

#[derive(Subcommand, Clone)]
pub enum BmCommand {
    /// Print the channels and both matrices
    Status,
    /// Show or set what an input adds to the bass sum
    Channel {
        /// 0-based input index
        channel: u8,
        /// Set the gain in dB
        #[arg(long, allow_hyphen_values = true)]
        gain: Option<f32>,
        /// Mute the input in the bass sum, not elsewhere
        #[arg(long, value_parser = parse_on_off)]
        mute: Option<bool>,
    },
    /// Show or set one cell of the matrix in front of Dirac Live
    Mixer {
        /// 0-based input index; the one after the last input is the bass sum
        /// with the LFE channel
        row: u8,
        /// 0-based output index
        col: u8,
        #[command(flatten)]
        cell: BmCellArgs,
    },
    /// Show or set one cell of the matrix to the outputs
    OutputMixer {
        /// 0-based channel index
        row: u8,
        /// 0-based output index
        col: u8,
        #[command(flatten)]
        cell: BmCellArgs,
    },
}

#[derive(clap::Args, Clone, Copy)]
pub struct BmCellArgs {
    /// Switch this cell on or off
    #[arg(long, value_parser = parse_on_off)]
    pub enable: Option<bool>,
    /// Set the cell's gain in dB
    #[arg(long, allow_hyphen_values = true)]
    pub gain: Option<f32>,
    /// Invert the cell's polarity (not on the DDRC-88BM)
    #[arg(long, value_parser = parse_on_off)]
    pub invert: Option<bool>,
}

#[derive(Subcommand, Clone)]
enum DebugCommand {
    /// Send raw hex payload and print hex response
    Send {
        /// Hex bytes (e.g. "31" for ReadHardwareId)
        hex: String,
    },
    /// Read hardware ID
    Id,
    /// Dump float values from a DSP address
    DumpFloat {
        /// DSP address (decimal)
        addr: u16,
        /// Number of floats to read (max 14)
        #[arg(default_value = "1")]
        count: u8,
    },
    /// Dump typed 32-bit words from a DSP/config address
    DumpWord {
        /// DSP address (decimal)
        addr: u16,
        /// Number of words to read (max 14)
        #[arg(default_value = "1")]
        count: u8,
    },
    /// Dump raw bytes from the full flash-address space
    DumpFlash {
        /// Flash address (decimal or 0x-prefixed hex)
        #[arg(value_parser = parse_u32_auto)]
        addr: u32,
        /// Number of bytes to read (max 58)
        #[arg(default_value = "1")]
        count: u8,
    },
}

#[derive(Subcommand, Clone)]
enum SnapshotCommand {
    /// Export a controller-side snapshot to JSON
    Export {
        /// Output path for the snapshot JSON file
        file: String,
        /// Allow writing an explicitly incomplete snapshot
        #[arg(long)]
        allow_partial: bool,
    },
    /// Import a controller-side snapshot from JSON and restore it to hardware
    Import {
        /// Path to the snapshot JSON file
        file: String,
    },
}

#[derive(Subcommand, Clone)]
enum ChannelCommand {
    /// Set channel gain in dB
    Gain {
        #[arg(allow_hyphen_values = true)]
        db: f32,
    },
    /// Set channel mute
    Mute {
        #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off)]
        state: bool,
    },
    /// Set channel delay in milliseconds
    Delay { ms: f32 },
    /// Invert channel polarity
    Invert {
        #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off)]
        state: bool,
    },
    /// PEQ filter commands
    Peq {
        /// PEQ band index (0-based, or "all" for all bands)
        index: String,
        #[command(subcommand)]
        cmd: PeqCommand,
    },
    /// Crossover filter (output channels only)
    Crossover {
        #[command(subcommand)]
        cmd: CrossoverCommand,
    },
    /// Compressor settings (output channels only)
    Compressor {
        #[arg(short = 'b', long, value_parser = parse_on_off)]
        bypass: Option<bool>,
        #[arg(short = 't', long, allow_hyphen_values = true)]
        threshold: Option<f32>,
        #[arg(short = 'k', long)]
        ratio: Option<f32>,
        #[arg(short = 'a', long)]
        attack: Option<f32>,
        #[arg(short = 'r', long)]
        release: Option<f32>,
        #[command(subcommand)]
        cmd: Option<CompressorCommand>,
    },
    /// FIR filter
    Fir {
        #[command(subcommand)]
        cmd: FirCommand,
    },
    /// Routing matrix (input channels only)
    Routing {
        /// Output channel to route to
        output: u8,
        /// Gain in dB for this routing path
        #[arg(allow_hyphen_values = true)]
        gain_db: String,
        /// Value for upstream routing gain/enable commands
        #[arg(allow_negative_numbers = true)]
        value: Option<String>,
        /// Disable this route instead of enabling it
        #[arg(long)]
        off: bool,
        /// Invert per-cell polarity (Flex Eight, Flex HT/HTx and C-DSP 8x12 v2 only)
        #[arg(long, value_parser = parse_on_off)]
        invert: Option<bool>,
    },
}

#[derive(Subcommand, Clone)]
enum CrossoverCommand {
    /// Upstream syntax: crossover <group> <index> <set|bypass|clear|import>
    #[command(external_subcommand)]
    Compatibility(Vec<String>),
    /// Set the biquads of a crossover filter, [b0 b1 b2 a1 a2] for each
    Set {
        /// 0 for the low-pass, 1 for the high-pass; with bass management 2 and
        /// 3 for those of it
        group: u8,
        /// 4 biquads x 5 coefficients; the bass management of a DDRC-88BM has
        /// 2 biquads
        #[arg(allow_hyphen_values = true, num_args = 10..=20)]
        coefficients: Vec<f32>,
    },
    /// Bypass the low-pass and the high-pass
    Bypass {
        #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off)]
        state: bool,
    },
}

#[derive(Subcommand, Clone)]
enum CompressorCommand {
    /// Set compressor bypass
    Bypass {
        #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off)]
        state: bool,
    },
    /// Set compressor parameters (threshold, ratio, attack, release)
    Set {
        /// Threshold in dB
        #[arg(allow_hyphen_values = true)]
        threshold: f32,
        /// Ratio (e.g. 4.0 for 4:1)
        ratio: f32,
        /// Attack time in ms
        attack: f32,
        /// Release time in ms
        release: f32,
    },
}

#[derive(Subcommand, Clone)]
enum FirCommand {
    /// Set FIR bypass
    Bypass {
        #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off)]
        state: bool,
    },
    /// Set the coefficients
    Set {
        #[arg(allow_hyphen_values = true)]
        taps: Vec<f32>,
    },
    /// Load a filter that passes the signal unchanged
    Clear,
    /// Load the coefficients from a file: text with one on each line, or a mono WAV file
    Load {
        /// Path to FIR coefficient file
        file: String,
    },
    /// Same as load
    Import {
        /// Path to FIR coefficient file
        file: String,
        #[arg(hide = true)]
        format: Option<String>,
    },
}

#[derive(Subcommand, Clone)]
enum PeqCommand {
    /// Set biquad coefficients
    Set {
        /// b0 coefficient
        #[arg(allow_hyphen_values = true)]
        b0: f32,
        /// b1 coefficient
        #[arg(allow_hyphen_values = true)]
        b1: f32,
        /// b2 coefficient
        #[arg(allow_hyphen_values = true)]
        b2: f32,
        /// a1 coefficient
        #[arg(allow_hyphen_values = true)]
        a1: f32,
        /// a2 coefficient
        #[arg(allow_hyphen_values = true)]
        a2: f32,
    },
    /// Set PEQ bypass
    Bypass {
        #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off)]
        state: bool,
    },
    /// Clear PEQ band (set to identity biquad and enable it)
    Clear,
    /// Import filters from a file in REW's miniDSP format, and enable them
    Import {
        /// Path to the exported filters
        file: String,
        #[arg(hide = true)]
        format: Option<String>,
    },
}

fn parse_on_off(s: &str) -> Result<bool, String> {
    match s.to_lowercase().as_str() {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => Err(format!("expected on/off, got '{s}'")),
    }
}

fn parse_u32_auto(s: &str) -> Result<u32, String> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).map_err(|_| format!("invalid hex u32 '{s}'"))
    } else {
        s.parse::<u32>()
            .map_err(|_| format!("invalid decimal u32 '{s}'"))
    }
}

#[derive(Clone)]
struct SharedLogWriter(Arc<StdMutex<File>>);

impl io::Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("log file lock poisoned"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("log file lock poisoned"))?
            .flush()
    }
}

fn make_log_writer(path: &PathBuf) -> Result<BoxMakeWriter, Box<dyn std::error::Error>> {
    let file = Arc::new(StdMutex::new(File::create(path)?));
    let writer = file.clone();
    Ok(BoxMakeWriter::new(move || SharedLogWriter(writer.clone())))
}

#[tokio::main]
async fn main() {
    let mut cli = Cli::parse();
    cli.authorization = match resolve_authorization(
        cli.password_file.as_deref(),
        std::env::var("MINIDSP_PASSWORD").ok(),
    ) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    };
    let log_path = cli
        .log_path
        .clone()
        .or_else(|| std::env::var("MINIDSP_LOG").ok().map(PathBuf::from));

    // Match minidsp-rs logging semantics:
    // - -v/-vv/-vvv controls console verbosity
    // - --log / MINIDSP_LOG writes transport logs to a file
    let default_filter = match cli.verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let console_filter = if std::env::var_os("RUST_LOG").is_some() {
        EnvFilter::from_default_env()
    } else {
        EnvFilter::new(default_filter)
    };
    let console_layer = fmt::layer().with_filter(console_filter);

    if let Some(path) = &log_path {
        match make_log_writer(path) {
            Ok(writer) => {
                let file_layer = fmt::layer()
                    .with_ansi(false)
                    .with_writer(writer)
                    .with_filter(EnvFilter::new(
                        "minidsp=trace,minidsp_protocol=trace,minidsp_daemon=trace",
                    ));
                tracing_subscriber::registry()
                    .with(console_layer)
                    .with(file_layer)
                    .init();
            }
            Err(e) => {
                eprintln!("Error: failed to open log file {}: {e}", path.display());
                std::process::exit(1);
            }
        }
    } else {
        tracing_subscriber::registry().with(console_layer).init();
    }

    if let Err(e) = run(cli).await {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(Command::Rattle(args)) = &cli.command {
        return cli::rattle(&cli, args).await;
    }
    // Handle file execution mode
    if let Some(file_path) = &cli.file {
        return cli::execute_file(file_path, &cli).await;
    }

    // Handle probe (doesn't need a connection)
    if matches!(cli.command, Some(Command::Probe { .. })) {
        return cli::probe(&cli).await;
    }

    // Handle server mode
    if let Some(Command::Server {
        ref bind,
        ref config,
        ref advertise,
        ref ip,
    }) = cli.command
    {
        return server::server(
            bind.as_deref(),
            config.as_deref(),
            advertise.as_deref(),
            ip.as_deref(),
        )
        .await;
    }

    if cli._all_local_devices {
        let mut clients = connect_all_local(&cli).await?;
        if clients.is_empty() {
            return Err("no MiniDSP devices found".into());
        }
        for client in &mut clients {
            let result = async {
                prepare_client(client, &cli).await?;
                execute_command(client, &cli).await
            }
            .await;
            let close_result = client.close().await;
            result?;
            close_result?;
        }
        return Ok(());
    }

    // Connect to device
    let mut client = connect(&cli).await?;
    let result = async {
        prepare_client(&mut client, &cli).await?;
        execute_command(&client, &cli).await
    }
    .await;
    let close_result = client.close().await;
    result?;
    close_result?;
    Ok(())
}

pub(crate) async fn prepare_client(
    client: &mut MiniDspClient,
    cli: &Cli,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(ref kind) = cli.force_kind {
        if let Some((hw_id, dsp_version)) = resolve_force_kind(kind) {
            let profile = minidsp_protocol::device::probe::identify(hw_id, dsp_version);
            tracing::info!(
                "forcing device kind to {} (hw_id={}, dsp={})",
                profile.name,
                hw_id,
                dsp_version
            );
            client.override_profile(profile).await;
        } else {
            return Err(format!("unknown device kind '{kind}'").into());
        }
    }
    use minidsp_daemon::state::{default_cache_path, stored_tokens};
    client
        .note_stored_tokens(stored_tokens(&default_cache_path(), client.serial()))
        .await;
    Ok(())
}

/// Nobody else finishes what broke off on a MiniDSP that is connected by USB.
async fn execute_command(
    client: &MiniDspClient,
    cli: &Cli,
) -> Result<(), Box<dyn std::error::Error>> {
    let result = try_command(client, cli).await;
    let refusal = result.as_ref().err().and_then(|err| err.downcast_ref());
    let is_refused = matches!(refusal, Some(ClientError::Conflict(_)));
    let is_local = client.transport_url().starts_with("usb:");
    if !is_refused || !is_local || !client.can_be_put_in_order() {
        return result;
    }
    eprintln!("The MiniDSP has to be put in order first. That can take a minute.");
    client.repair_broken_writes().await?;
    try_command(client, cli).await
}

async fn try_command(client: &MiniDspClient, cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    match &cli.command {
        None | Some(Command::Status) => {
            cli::status(client, cli.output.as_deref()).await?;
        }
        Some(Command::Gain { db, relative }) => {
            if *relative {
                if !db.is_finite() {
                    return Err(format!("gain must be a number, not {db}").into());
                }
                let current = client.get_master_status().await?;
                let new_vol = (current.volume_db() + *db).clamp(-127.5, 0.0);
                client.set_volume_db(new_vol).await?;
            } else {
                client.set_volume_db(*db).await?;
            }
        }
        Some(Command::Mute { state }) => {
            let mute = match state.to_lowercase().as_str() {
                "toggle" => {
                    let current = client.get_master_status().await?;
                    !current.is_muted()
                }
                s => parse_on_off(s).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?,
            };
            client.set_mute(mute).await?;
        }
        Some(Command::Source { name }) => {
            let src = Source::from_str_lowercase(name)
                .ok_or_else(|| format!("unknown source '{name}'"))?;
            let idx = client
                .profile()
                .sources
                .index_for_source(src)
                .ok_or_else(|| format!("source '{name}' not available on this device"))?;
            client.set_source(idx).await?;
        }
        Some(Command::Config { preset }) => {
            client.set_config(*preset).await?;
        }
        Some(Command::Dirac { state }) => {
            let dirac_on = match state.to_lowercase().as_str() {
                "toggle" => {
                    let status = client.get_status_summary().await?;
                    !status.master.dirac.unwrap_or(false)
                }
                s => parse_on_off(s).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?,
            };
            client.set_dirac_bypass(!dirac_on).await?;
        }
        Some(Command::Input { channel, cmd }) => {
            cli::channel_command(client, true, *channel, cmd.clone()).await?;
        }
        Some(Command::Output { channel, cmd }) => {
            cli::channel_command(client, false, *channel, cmd.clone()).await?;
        }
        Some(Command::Bm { cmd }) => {
            cli::bm_command(client, cmd.clone()).await?;
        }
        Some(Command::Debug { cmd }) => match cmd.clone() {
            DebugCommand::Send { hex } => {
                if hex.len() % 2 != 0 {
                    return Err("hex string must have even length".into());
                }
                let bytes: Vec<u8> = hex
                    .as_bytes()
                    .chunks(2)
                    .map(|c| {
                        let s = std::str::from_utf8(c).map_err(|_| "invalid UTF-8 in hex")?;
                        u8::from_str_radix(s, 16).map_err(|_| format!("invalid hex byte '{s}'"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let resp = client
                    .queue()
                    .execute_raw(bytes, minidsp::queue::Priority::Normal)
                    .await?;
                let hex_str: String = resp.iter().map(|b| format!("{b:02x}")).collect();
                println!("{hex_str}");
            }
            DebugCommand::Id => {
                let hw = client.hw_id();
                println!(
                    "hw_id={}, fw={}.{}, dsp={}, serial={}",
                    hw.hw_id,
                    hw.fw_major,
                    hw.fw_minor,
                    client.dsp_version(),
                    client.serial()
                );
            }
            DebugCommand::DumpFloat { addr, count } => {
                let count = count.min(14);
                let values = client.read_floats(addr, count).await?;
                for (i, v) in values.iter().enumerate() {
                    println!("  [{:04X}+{}] = {v}", addr, i);
                }
            }
            DebugCommand::DumpWord { addr, count } => {
                let count = count.min(14);
                let values = client.read_param_words(addr, count).await?;
                for (i, v) in values.iter().enumerate() {
                    println!("  [{:04X}+{}] = {} (0x{:08X})", addr, i, v, v);
                }
            }
            DebugCommand::DumpFlash { addr, count } => {
                let count = count.min(minidsp_protocol::commands::FLASH_FULL_ADDR_CHUNK_MAX);
                let data = client.read_flash_full_addr(addr, count).await?;
                for (i, chunk) in data.chunks(16).enumerate() {
                    let line_addr = addr + (i as u32 * 16);
                    let bytes = chunk
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!("{line_addr:06x}: {bytes}");
                }
            }
        },
        Some(Command::Snapshot { cmd }) => match cmd {
            SnapshotCommand::Export {
                file,
                allow_partial,
            } => {
                let snapshot = client.capture_device_snapshot().await?;
                if !snapshot.is_strict_complete() && !allow_partial {
                    let detail = snapshot
                        .completeness
                        .issues
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ");
                    let suffix = if snapshot.completeness.issues.len() > 3 {
                        format!(
                            " (plus {} more issue{})",
                            snapshot.completeness.issues.len() - 3,
                            if snapshot.completeness.issues.len() == 4 {
                                ""
                            } else {
                                "s"
                            }
                        )
                    } else {
                        String::new()
                    };
                    return Err(format!(
                        "strict snapshot export refused: {detail}{suffix}. Re-run with `snapshot export --allow-partial` to write the artifact anyway."
                    )
                    .into());
                }

                let path = PathBuf::from(file);
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, serde_json::to_vec_pretty(&snapshot)?)?;

                if snapshot.is_strict_complete() {
                    println!("wrote strict snapshot to {}", path.display());
                } else {
                    println!(
                        "wrote partial snapshot to {} ({} issue{})",
                        path.display(),
                        snapshot.completeness.issues.len(),
                        if snapshot.completeness.issues.len() == 1 {
                            ""
                        } else {
                            "s"
                        }
                    );
                }
            }
            SnapshotCommand::Import { file } => {
                let payload = std::fs::read_to_string(file)?;
                let snapshot: minidsp::snapshot::DeviceSnapshot = serde_json::from_str(&payload)?;
                client.restore_device_snapshot(&snapshot).await?;
                println!(
                    "restored snapshot for serial {} from {}",
                    snapshot.device.serial, file
                );
            }
        },
        Some(Command::Probe { .. }) | Some(Command::Server { .. }) | Some(Command::Rattle(_)) => {
            unreachable!()
        }
    }
    Ok(())
}

pub(crate) async fn connect_all_local(
    cli: &Cli,
) -> Result<Vec<MiniDspClient>, Box<dyn std::error::Error>> {
    if has_non_local_transport(cli) {
        return Err(
            "--all-local-devices only supports local USB discovery in this implementation".into(),
        );
    }

    discover_local_clients().await
}

pub(crate) async fn discover_local_clients()
-> Result<Vec<MiniDspClient>, Box<dyn std::error::Error>> {
    let mut clients = Vec::new();
    for device in minidsp::transport::hid::enumerate()? {
        match open_usb(&device.path).await {
            Ok(client) => clients.push(client),
            Err(error) => tracing::warn!("Device {}: {error}", device.path),
        }
    }
    clients.sort_by_key(MiniDspClient::serial);
    Ok(clients)
}

pub(crate) async fn open_usb(path: &str) -> Result<MiniDspClient, String> {
    let owned = path.to_owned();
    let transport = tokio::task::spawn_blocking(move || HidTransport::open(&owned))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    MiniDspClient::connect(Box::new(transport))
        .await
        .map_err(|error| error.to_string())
}

pub(crate) fn device_index(cli: &Cli) -> Result<usize, String> {
    parse_device_index(cli.device_index, std::env::var("MINIDSP_INDEX").ok())
}

fn parse_device_index(flag: Option<usize>, env: Option<String>) -> Result<usize, String> {
    match (flag, env) {
        (Some(index), _) => Ok(index),
        (None, Some(text)) if !text.is_empty() => text
            .parse()
            .map_err(|_| format!("MINIDSP_INDEX must be a device number, not '{text}'")),
        _ => Ok(0),
    }
}

#[cfg(unix)]
pub(crate) const DEFAULT_SOCKET: &str = "/tmp/minidsp.sock";

#[cfg(unix)]
pub(crate) async fn daemon_is_listening() -> bool {
    tokio::net::UnixStream::connect(DEFAULT_SOCKET)
        .await
        .is_ok()
}

#[cfg(unix)]
async fn connect_daemon_socket(
    path: &str,
    device_idx: usize,
) -> Result<MiniDspClient, Box<dyn std::error::Error>> {
    let devices = discover_daemon_unix(path).await?;
    if device_idx >= devices.len() {
        return Err(format!(
            "device index {device_idx} out of range (found {} device{})",
            devices.len(),
            if devices.len() == 1 { "" } else { "s" }
        )
        .into());
    }
    let transport = WsTransport::connect_unix(path, device_idx).await?;
    Ok(MiniDspClient::connect(Box::new(transport)).await?)
}

pub(crate) async fn connect(cli: &Cli) -> Result<MiniDspClient, Box<dyn std::error::Error>> {
    // Environment variable overrides (minidsp-rs compatible)
    let env_url = std::env::var("MINIDSP_URL").ok();
    let env_daemon_url = std::env::var("MINIDSPD_URL").ok();
    let env_sock = std::env::var("MINIDSP_SOCK").ok();
    let env_tcp = std::env::var("MINIDSP_TCP").ok();
    let env_usb = std::env::var("MINIDSP_USB").ok();

    // Connection order per ref-compatibility.md:
    // 1. --daemon-sock  2. --tcp  3. --url  4. --daemon-url  5. --usb

    // Resolve device index from CLI flag or env var (used by WS and USB paths)
    let device_idx = device_index(cli)?;

    // 1. Explicit daemon socket (or MINIDSP_DAEMON_SOCK env var) — WebSocket over Unix
    if let Some(path) = cli.daemon_sock.as_deref().or(env_sock.as_deref()) {
        #[cfg(unix)]
        return connect_daemon_socket(path, device_idx).await;
        #[cfg(not(unix))]
        return Err("--daemon-sock (Unix socket) is not supported on this platform".into());
    }

    // 2. Explicit TCP (or MINIDSP_TCP env var)
    if let Some(addr) = cli.tcp.as_deref().or(env_tcp.as_deref()) {
        let transport = TcpTransport::connect(&tcp_address(addr)).await?;
        return Ok(MiniDspClient::connect(Box::new(transport)).await?);
    }

    // 3. --url flag or MINIDSP_URL env var (tcp://host:port, usb://path, usb:path)
    let url_source = cli.url.as_deref().or(env_url.as_deref());
    if let Some(url) = url_source {
        return connect_transport_url(url, device_idx).await;
    }

    // 4. Daemon URL (or MINIDSPD_URL env var) — connects via WebSocket to /devices/{id}/ws
    if let Some(url) = cli.daemon_url.as_deref().or(env_daemon_url.as_deref()) {
        let devices = discover_daemon_tcp_authenticated(url, cli.authorization.as_deref()).await?;
        if device_idx >= devices.len() {
            return Err(format!(
                "device index {device_idx} out of range (found {} device{})",
                devices.len(),
                if devices.len() == 1 { "" } else { "s" }
            )
            .into());
        }
        let transport =
            WsTransport::connect_authenticated(url, device_idx, cli.authorization.as_deref())
                .await?;
        return Ok(MiniDspClient::connect(Box::new(transport)).await?);
    }

    // 5. Explicit USB (or MINIDSP_USB env var)
    if let Some(path) = cli.usb.as_deref().or(env_usb.as_deref()) {
        let transport = open_usb_selector(path, device_idx)?;
        return Ok(MiniDspClient::connect(Box::new(transport)).await?);
    }

    #[cfg(unix)]
    if daemon_is_listening().await {
        return connect_daemon_socket(DEFAULT_SOCKET, device_idx).await;
    }

    let mut clients = discover_local_clients().await?;
    if device_idx >= clients.len() {
        return Err(format!(
            "device index {device_idx} out of range (found {} devices)",
            clients.len()
        )
        .into());
    }
    Ok(clients.remove(device_idx))
}

pub(crate) async fn connect_transport_url(
    url: &str,
    device_idx: usize,
) -> Result<MiniDspClient, Box<dyn std::error::Error>> {
    use minidsp::transport::Transport;
    let transport: Box<dyn Transport> = if let Some(addr) = url.strip_prefix("tcp://") {
        Box::new(TcpTransport::connect(&tcp_address(addr)).await?)
    } else if url.starts_with("ws://") || url.starts_with("http://") {
        if !is_direct_ws_endpoint(url) {
            let devices = discover_daemon_tcp(url).await?;
            if device_idx >= devices.len() {
                return Err(format!(
                    "device index {device_idx} out of range (found {} devices)",
                    devices.len()
                )
                .into());
            }
        }
        Box::new(WsTransport::connect(url, device_idx).await?)
    } else if let Some(path) = url
        .strip_prefix("usb://")
        .or_else(|| url.strip_prefix("usb:"))
    {
        let decoded = parse_usb_url_path(path)?;
        if decoded.is_empty() {
            let query = path
                .split_once('?')
                .map(|(_, query)| query)
                .unwrap_or_default();
            let field = |key: &str| {
                query
                    .split('&')
                    .filter_map(|pair| pair.split_once('='))
                    .find_map(|(name, value)| (name == key).then_some(value))
            };
            let vid = field("vid").ok_or("USB URL requires a path or vid/pid query")?;
            let selector = field("pid")
                .map(|pid| format!("{vid}:{pid}"))
                .unwrap_or_else(|| vid.to_owned());
            Box::new(open_usb_selector(&selector, device_idx)?)
        } else {
            Box::new(HidTransport::open(&decoded)?)
        }
    } else {
        return Err(unsupported_url(url).into());
    };
    Ok(MiniDspClient::connect(transport).await?)
}

fn unsupported_url(url: &str) -> String {
    format!("unsupported URL scheme in '{url}' (expected tcp://, ws://, http://, usb://, or usb:)")
}

fn tcp_address(addr: &str) -> String {
    if addr.contains(':') {
        addr.to_owned()
    } else {
        format!("{addr}:5333")
    }
}

fn parse_usb_url_path(url: &str) -> Result<String, Box<dyn std::error::Error>> {
    let path = url.split('?').next().unwrap_or(url);
    Ok(urlencoding::decode(path)?.into_owned())
}

fn parse_usb_vid_pid(selector: &str) -> Option<(u16, Option<u16>)> {
    let parts: Vec<_> = selector.split(':').collect();
    if parts.is_empty() || parts.len() > 2 {
        return None;
    }
    let vid = u16::from_str_radix(parts[0], 16).ok()?;
    let pid = if parts.len() == 2 {
        Some(u16::from_str_radix(parts[1], 16).ok()?)
    } else {
        None
    };
    Some((vid, pid))
}

fn open_usb_selector(
    selector: &str,
    device_idx: usize,
) -> Result<HidTransport, Box<dyn std::error::Error>> {
    if let Some((vid, pid)) = parse_usb_vid_pid(selector) {
        let matching: Vec<_> = minidsp::transport::hid::enumerate()?
            .into_iter()
            .filter(|dev| dev.vendor_id == vid && pid.is_none_or(|p| dev.product_id == p))
            .collect();
        let dev = matching.get(device_idx).ok_or_else(|| {
            format!(
                "device index {device_idx} out of range for usb selector {selector} (found {} device{})",
                matching.len(),
                if matching.len() == 1 { "" } else { "s" }
            )
        })?;
        return Ok(HidTransport::open(&dev.path)?);
    }

    Ok(HidTransport::open(
        selector.strip_prefix("path=").unwrap_or(selector),
    )?)
}

fn is_direct_ws_endpoint(url: &str) -> bool {
    (url.starts_with("ws://") || url.starts_with("http://"))
        && url.contains("/devices/")
        && url.ends_with("/ws")
}

fn has_non_local_transport(cli: &Cli) -> bool {
    cli.daemon_sock.is_some()
        || cli.daemon_url.is_some()
        || cli.tcp.is_some()
        || cli
            .url
            .as_deref()
            .is_some_and(|u| !u.starts_with("usb://") && !u.starts_with("usb:"))
}

fn normalize_http_addr(base: &str) -> String {
    let stripped = base
        .trim_start_matches("http://")
        .trim_start_matches("ws://");
    let host_port = stripped.split('/').next().unwrap_or(stripped);
    if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:5380")
    }
}

pub(crate) async fn discover_daemon_tcp(
    base: &str,
) -> Result<Vec<DeviceJson>, Box<dyn std::error::Error>> {
    discover_daemon_tcp_authenticated(base, None).await
}

pub(crate) async fn discover_daemon_tcp_authenticated(
    base: &str,
    authorization: Option<&str>,
) -> Result<Vec<DeviceJson>, Box<dyn std::error::Error>> {
    let addr = normalize_http_addr(base);
    let auth = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let request =
        format!("GET /devices HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n");
    let connect = tokio::net::TcpStream::connect(&addr);
    discover_daemon(connect, &request)
        .await
        .map_err(|error| format!("{addr}: {error}").into())
}

#[cfg(unix)]
pub(crate) async fn discover_daemon_unix(
    path: &str,
) -> Result<Vec<DeviceJson>, Box<dyn std::error::Error>> {
    let request = "GET /devices HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    discover_daemon(tokio::net::UnixStream::connect(path), request)
        .await
        .map_err(|error| format!("{path}: {error}").into())
}

const DEVICE_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn discover_daemon<S: AsyncRead + AsyncWrite + Unpin>(
    connect: impl Future<Output = io::Result<S>>,
    request: &str,
) -> Result<Vec<DeviceJson>, Box<dyn std::error::Error>> {
    let answer = tokio::time::timeout(DEVICE_LIST_TIMEOUT, async {
        let mut stream = connect.await?;
        stream.write_all(request.as_bytes()).await?;
        read_http_response(&mut stream).await
    })
    .await
    .map_err(|_| "no answer to the request for its devices")??;
    parse_device_list_response(&answer)
}

fn parse_device_list_response(data: &[u8]) -> Result<Vec<DeviceJson>, Box<dyn std::error::Error>> {
    let headers_end = find_subslice(data, b"\r\n\r\n").ok_or("invalid HTTP response")?;
    let head = std::str::from_utf8(&data[..headers_end])?;
    let raw_body = &data[headers_end + 4..];
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(format!(
            "unexpected HTTP response: {}",
            head.lines().next().unwrap_or(head)
        )
        .into());
    }

    let body = if header_contains_token(head, "Transfer-Encoding", "chunked") {
        decode_chunked_body(raw_body)?
    } else if let Some(content_len) =
        header_value(head, "Content-Length").and_then(|value| value.trim().parse::<usize>().ok())
    {
        raw_body[..raw_body.len().min(content_len)].to_vec()
    } else {
        raw_body.to_vec()
    };

    let devices: Vec<DeviceJson> = serde_json::from_slice(&body)?;
    Ok(devices)
}

async fn read_http_response<R>(stream: &mut R) -> io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    let mut scratch = [0u8; 4096];

    loop {
        if let Some(expected_len) = expected_http_response_len(&buf)?
            && buf.len() >= expected_len
        {
            buf.truncate(expected_len);
            return Ok(buf);
        }

        let read = stream.read(&mut scratch).await?;
        if read == 0 {
            return Ok(buf);
        }
        buf.extend_from_slice(&scratch[..read]);
    }
}

fn expected_http_response_len(data: &[u8]) -> io::Result<Option<usize>> {
    let Some(headers_end) = find_subslice(data, b"\r\n\r\n") else {
        return Ok(None);
    };

    let head = std::str::from_utf8(&data[..headers_end])
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let body = &data[headers_end + 4..];

    if header_contains_token(head, "Transfer-Encoding", "chunked") {
        return Ok(chunked_body_total_len(body).map(|body_len| headers_end + 4 + body_len));
    }

    if let Some(content_len) =
        header_value(head, "Content-Length").and_then(|value| value.trim().parse::<usize>().ok())
        && body.len() >= content_len
    {
        return Ok(Some(headers_end + 4 + content_len));
    }

    Ok(None)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

fn header_contains_token(head: &str, name: &str, token: &str) -> bool {
    header_value(head, name).is_some_and(|value| {
        value
            .split(',')
            .any(|entry| entry.trim().eq_ignore_ascii_case(token))
    })
}

fn chunked_body_total_len(body: &[u8]) -> Option<usize> {
    let mut offset = 0usize;

    loop {
        let line_end = find_subslice(&body[offset..], b"\r\n")?;
        let size_line = std::str::from_utf8(&body[offset..offset + line_end]).ok()?;
        let size = usize::from_str_radix(size_line.split(';').next()?.trim(), 16).ok()?;
        offset += line_end + 2;

        if body.len() < offset + size + 2 {
            return None;
        }

        offset += size;
        if &body[offset..offset + 2] != b"\r\n" {
            return None;
        }
        offset += 2;

        if size == 0 {
            return Some(offset);
        }
    }
}

fn decode_chunked_body(body: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    let mut offset = 0usize;

    loop {
        let line_end = find_subslice(&body[offset..], b"\r\n").ok_or("invalid chunk header")?;
        let size_line = std::str::from_utf8(&body[offset..offset + line_end])?;
        let size = usize::from_str_radix(
            size_line
                .split(';')
                .next()
                .ok_or("invalid chunk size line")?
                .trim(),
            16,
        )?;
        offset += line_end + 2;

        if body.len() < offset + size + 2 {
            return Err("truncated chunk body".into());
        }

        out.extend_from_slice(&body[offset..offset + size]);
        offset += size;

        if &body[offset..offset + 2] != b"\r\n" {
            return Err("invalid chunk terminator".into());
        }
        offset += 2;

        if size == 0 {
            break;
        }
    }

    Ok(out)
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct NetworkProbeDevice {
    hostname: String,
    ip: String,
    hw_id: u8,
    dsp_version: u8,
    serial: u32,
}

pub(crate) fn discover_network_devices(
    timeout: std::time::Duration,
) -> Result<Vec<NetworkProbeDevice>, Box<dyn std::error::Error>> {
    use std::collections::BTreeMap;
    use std::net::{Ipv4Addr, UdpSocket};

    let debug = std::env::var_os("MINIDSP_DEBUG_DISCOVERY").is_some();
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&"0.0.0.0:3999".parse::<std::net::SocketAddr>()?.into())?;
    let socket: UdpSocket = socket.into();
    socket.join_multicast_v4(&Ipv4Addr::new(224, 0, 0, 250), &Ipv4Addr::UNSPECIFIED)?;
    socket.set_read_timeout(Some(std::time::Duration::from_millis(500)))?;

    let deadline = std::time::Instant::now() + timeout;
    let mut seen = BTreeMap::<(String, u8, u8, u32), NetworkProbeDevice>::new();
    let mut buf = [0u8; 512];

    while std::time::Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((n, addr)) => {
                if debug {
                    eprintln!("discovery recv: {addr} {n} bytes");
                }
                if let Some(pkt) = minidsp_protocol::discovery::DiscoveryPacket::decode(&buf[..n]) {
                    let ip = format!("{}.{}.{}.{}", pkt.ip[0], pkt.ip[1], pkt.ip[2], pkt.ip[3]);
                    let serial = 900000 + pkt.serial as u32;
                    if debug {
                        eprintln!(
                            "discovery decode: host={} ip={} hw_id={} dsp={} serial={}",
                            pkt.hostname, ip, pkt.hw_id, pkt.dsp_no, serial
                        );
                    }
                    let dev = NetworkProbeDevice {
                        hostname: pkt.hostname.clone(),
                        ip: ip.clone(),
                        hw_id: pkt.hw_id,
                        dsp_version: pkt.dsp_no,
                        serial,
                    };
                    seen.insert((ip, pkt.hw_id, pkt.dsp_no, serial), dev);
                } else if debug {
                    eprintln!("discovery decode: dropped invalid packet");
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e.into()),
        }
    }

    Ok(seen.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_server_that_never_answers_is_not_waited_for_without_end() {
        let (stream, _silent) = tokio::io::duplex(1024);
        let devices = discover_daemon(async { Ok(stream) }, "GET /devices HTTP/1.1\r\n\r\n").await;
        assert!(devices.is_err());
    }

    // minidsp-rs 8e987f9, protocol/src/device/probe.rs:19-49 and
    // minidsp/src/transport/hid/discover.rs:26-37, main.rs:127-133.
    #[test]
    fn password_file_flag_and_environment_resolution() {
        let cli = Cli::try_parse_from([
            "minidsp",
            "--daemon-url",
            "http://board:5380",
            "--password-file",
            "/tmp/secret",
        ])
        .unwrap();
        assert_eq!(
            cli.password_file.as_deref(),
            Some(std::path::Path::new("/tmp/secret"))
        );
        assert!(Cli::try_parse_from(["minidsp", "--password", "exposed"]).is_err());
        assert!(resolve_authorization(None, None).unwrap().is_none());
        assert_eq!(
            resolve_authorization(None, Some("env secret".into())).unwrap(),
            Some(minidsp_protocol::auth::basic_header("env secret"))
        );
        let path =
            std::env::temp_dir().join(format!("minidsp-password-test-{}", std::process::id()));
        std::fs::write(&path, "file secret\r\n").unwrap();
        let result = resolve_authorization(Some(&path), Some("env secret".into())).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            result,
            Some(minidsp_protocol::auth::basic_header("file secret"))
        );
        assert!(
            resolve_authorization(None, Some(String::new()))
                .unwrap()
                .is_none()
        );
        assert!(resolve_authorization(Some(&path), Some("fallback".into())).is_err());
    }

    #[test]
    fn upstream_force_kinds_usb_urls_and_tcp_default_port() {
        for kind in [
            "generic",
            "m4x10hd",
            "m10x10hd",
            "msharc4x8",
            "m2x4hd",
            "shd",
            "ddrc24",
            "ddrc88bm",
            "nanodigi2x8",
            "c8x12v2",
            "m2x4",
            "flex",
            "flexhtx",
        ] {
            assert!(resolve_force_kind(kind).is_some(), "{kind}");
            assert!(Cli::try_parse_from(["minidsp", "--force-kind", kind]).is_ok());
        }
        for flag in ["--force-device", "--force-dsp"] {
            assert!(Cli::try_parse_from(["minidsp", flag, "100"]).is_ok());
        }
        assert_eq!(
            parse_usb_url_path("%2Fdev%2Fhidraw3?vid=2752&pid=0011").unwrap(),
            "/dev/hidraw3"
        );
        assert_eq!(
            parse_usb_url_path("DevSrvsID%3A123?vid=2752&pid=0011").unwrap(),
            "DevSrvsID:123"
        );
        assert_eq!(tcp_address("192.0.2.1"), "192.0.2.1:5333");
        assert_eq!(tcp_address("192.0.2.1:5334"), "192.0.2.1:5334");
        assert!(Cli::try_parse_from(["minidsp", "-o", "bad"]).is_err());
    }

    #[test]
    fn direct_ws_endpoint_detection() {
        assert!(is_direct_ws_endpoint("ws://localhost:5380/devices/0/ws"));
        assert!(is_direct_ws_endpoint("http://localhost:5380/devices/1/ws"));
        assert!(!is_direct_ws_endpoint("http://localhost:5380"));
    }

    #[test]
    fn http_addr_normalization() {
        assert_eq!(
            normalize_http_addr("http://localhost:5380"),
            "localhost:5380"
        );
        assert_eq!(normalize_http_addr("ws://example.com"), "example.com:5380");
        assert_eq!(normalize_http_addr("example.com:1234"), "example.com:1234");
    }

    #[test]
    fn parse_devices_http_response() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n[{\"url\":\"usb:%2Fdev%2Fhidraw3?vid=2752&pid=0011\",\"version\":{\"hw_id\":10,\"fw_major\":1,\"fw_minor\":13,\"dsp_version\":100,\"serial\":912345},\"product_name\":\"2x4HD\"}]";
        let devices = parse_device_list_response(resp).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].product_name, "2x4HD");
        assert_eq!(devices[0].version.hw_id, 10);
    }

    #[test]
    fn parse_chunked_devices_http_response() {
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n99\r\n[{\"product_name\":\"2x4HD\",\"url\":\"ws://192.0.2.251:5380/devices/0/ws\",\"version\":{\"dsp_version\":100,\"fw_major\":1,\"fw_minor\":85,\"hw_id\":10,\"serial\":912345}}]\r\n0\r\n\r\n";
        let devices = parse_device_list_response(resp).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].product_name, "2x4HD");
        assert_eq!(devices[0].version.serial, 912345);
    }

    #[test]
    fn parse_usb_vid_pid_selectors() {
        assert_eq!(parse_usb_vid_pid("2752"), Some((0x2752, None)));
        assert_eq!(parse_usb_vid_pid("2752:0011"), Some((0x2752, Some(0x0011))));
        assert_eq!(parse_usb_vid_pid("DevSrvsID%3A1234567890"), None);
        assert_eq!(parse_usb_vid_pid("/dev/hidraw3"), None);
    }

    #[test]
    fn a_mistyped_device_index_does_not_mean_the_first_device() {
        assert!(parse_device_index(None, Some("one".into())).is_err());
        assert_eq!(parse_device_index(None, None), Ok(0));
        assert_eq!(parse_device_index(Some(2), Some("one".into())), Ok(2));
    }

    #[test]
    fn parse_u32_auto_supports_decimal_and_hex() {
        assert_eq!(parse_u32_auto("1234"), Ok(1234));
        assert_eq!(parse_u32_auto("0xffc8"), Ok(0xffc8));
        assert!(parse_u32_auto("0xzz").is_err());
    }
}
