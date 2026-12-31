use minidsp::client::MiniDspClient;
use minidsp_daemon::state::{DaemonState, default_cache_path};
use minidsp_protocol::device::STARTUP_TIME;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const USB_SCAN_INTERVAL: Duration = Duration::from_secs(3);
const NETWORK_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const STARTUP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const UNIX_SOCKET: &str = "/tmp/minidsp.sock";

/// TOML config file structure (minidsp-rs compatible).
#[derive(Debug, serde::Deserialize, Default)]
#[serde(default)]
struct DaemonConfig {
    max_volume_db: Option<f64>,
    http_server: Option<HttpServerConfig>,
    #[serde(default, deserialize_with = "one_or_many")]
    tcp_server: Vec<TcpServerConfig>,
    static_device: Vec<StaticDeviceConfig>,
    ignore_advertisements: bool,
    // Retain the original minidsp-open spelling as an extension.
    advertise: Option<AdvertiseConfig>,
}

fn one_or_many<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Entries<T> {
        Many(Vec<T>),
        One(T),
    }
    Ok(
        match <Entries<T> as serde::Deserialize>::deserialize(deserializer)? {
            Entries::Many(entries) => entries,
            Entries::One(entry) => vec![entry],
        },
    )
}

#[derive(Debug, serde::Deserialize, Default)]
#[serde(default)]
struct HttpServerConfig {
    bind_address: Option<String>,
    #[serde(alias = "cors_origin")]
    allowed_origins: Option<String>,
}

#[derive(Debug, serde::Deserialize, Default)]
#[serde(default)]
struct TcpServerConfig {
    bind_address: Option<String>,
    device_index: Option<usize>,
    device_serial: Option<u32>,
    advertise: Option<AdvertiseConfig>,
}

#[derive(Debug, serde::Deserialize)]
struct StaticDeviceConfig {
    url: String,
}

#[derive(Debug, serde::Deserialize, Default)]
#[serde(default)]
struct AdvertiseConfig {
    #[serde(alias = "name")]
    hostname: Option<String>,
    ip: Option<String>,
    bind_address: Option<String>,
}

struct Signals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    async fn next(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
        #[cfg(not(unix))]
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Start the daemon server.
pub async fn server(
    bind: Option<&str>,
    config_path: Option<&str>,
    cli_advertise: Option<&str>,
    cli_ip: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    use minidsp_daemon::http::routes;

    // Load optional TOML config
    let mut config = if let Some(path) = config_path {
        let contents = std::fs::read_to_string(path)?;
        toml::from_str::<DaemonConfig>(&contents)?
    } else {
        DaemonConfig::default()
    };
    let http_bind = http_bind(bind, &config).to_owned();
    if config.tcp_server.is_empty() {
        config.tcp_server.push(TcpServerConfig::default());
    }

    let mut signals = Signals::new()?;
    let state = Arc::new(DaemonState::with_cache_path(default_cache_path()));
    state.load_settings(config.max_volume_db).await?;

    let listener = tokio::net::TcpListener::bind(&http_bind).await?;
    let app = routes::router_with_origins(
        state.clone(),
        config
            .http_server
            .as_ref()
            .and_then(|http| http.allowed_origins.as_deref()),
    )?;
    let mut listeners = Vec::new();

    for tcp in &config.tcp_server {
        let tcp_addr = tcp
            .bind_address
            .clone()
            .unwrap_or_else(|| "0.0.0.0:5333".into());
        let index = tcp.device_index;
        let serial = tcp.device_serial;
        match minidsp_daemon::tcp::bind(&tcp_addr) {
            Ok(tcp_listener) => listeners.push(tokio::spawn(minidsp_daemon::tcp::serve_listener(
                tcp_listener,
                state.clone(),
                index,
                serial,
            ))),
            Err(e) => tracing::error!("TCP bridge error on {tcp_addr}: {e}"),
        }

        let advertise = tcp.advertise.as_ref().or(config.advertise.as_ref());
        let name = cli_advertise
            .or_else(|| advertise.and_then(|a| a.hostname.as_deref()))
            .map(str::to_owned);
        let ip = cli_ip
            .or_else(|| advertise.and_then(|a| a.ip.as_deref()))
            .map(str::parse::<std::net::Ipv4Addr>)
            .transpose()?;
        let bind_address = advertise.and_then(|a| a.bind_address.clone());
        let disc_state = state.clone();
        listeners.push(tokio::spawn(async move {
            if let Err(e) = minidsp_daemon::discovery::broadcast_loop_for_device(
                disc_state,
                ip,
                name,
                bind_address.as_deref(),
                index,
                serial,
            )
            .await
            {
                tracing::error!("UDP discovery error: {e}");
            }
        }));
    }

    let mut usb = UsbScan::default();
    usb.scan(&state, true).await;
    if state.device_count().await == 0 {
        tracing::warn!("No MiniDSP devices found — starting server anyway");
    }
    tokio::spawn({
        let state = state.clone();
        async move {
            loop {
                tokio::time::sleep(USB_SCAN_INTERVAL).await;
                usb.scan(&state, false).await;
                renew_converted_devices(&state).await;
            }
        }
    });
    let urls = config.static_device.iter().map(|d| d.url.clone()).collect();
    connect_static_devices(&state, urls).await;
    if !config.ignore_advertisements {
        tokio::spawn(discover_devices(state.clone()));
    }

    #[cfg(unix)]
    let unix_socket = bind_unix_socket().await;
    #[cfg(unix)]
    let owns_socket = unix_socket.is_some();
    #[cfg(unix)]
    if let Some(unix_listener) = unix_socket {
        let unix_app = app.clone();
        listeners.push(tokio::spawn(async move {
            if let Err(e) = axum::serve(unix_listener, unix_app.into_make_service()).await {
                tracing::error!("Unix socket server error: {e}");
            }
        }));
    }

    // Start mDNS advertisement unconditionally — `minidsp.local` should
    // resolve whether or not a DSP is attached so `http://minidsp.local/`
    // hits the daemon immediately after boot.
    let (mdns_bind, mdns_port) = match http_bind.parse::<std::net::SocketAddr>() {
        Ok(addr) => (addr.ip(), addr.port()),
        Err(_) => (
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            http_bind
                .rsplit(':')
                .next()
                .and_then(|p| p.parse().ok())
                .unwrap_or(5380),
        ),
    };
    let mdns_suffix = state
        .get_device(0)
        .await
        .map(|client| client.serial().to_string());
    let _mdns_handle = match minidsp_daemon::mdns::advertise(mdns_port, mdns_suffix, mdns_bind) {
        Ok(mdns) => mdns,
        Err(e) => {
            tracing::warn!("mDNS advertisement failed: {e}");
            None
        }
    };

    println!("minidsp-open daemon listening on {http_bind}");
    println!("  HTTP API: http://{http_bind}/devices");
    for tcp in &config.tcp_server {
        println!(
            "  TCP bridge: {}",
            tcp.bind_address.as_deref().unwrap_or("0.0.0.0:5333")
        );
    }
    if _mdns_handle.is_some() {
        println!("  mDNS: _http._tcp and _minidsp._tcp (minidsp.local:{mdns_port})");
    } else {
        println!("  mDNS: off (HTTP is bound to {mdns_bind})");
    }
    #[cfg(unix)]
    if owns_socket {
        println!("  Unix socket: {UNIX_SOCKET}");
    }

    listeners.push(tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("HTTP server error: {e}");
        }
    }));

    signals.next().await;
    tracing::info!("shutting down");
    for listener in &listeners {
        listener.abort();
    }
    let code = tokio::select! {
        () = state.shutdown() => 0,
        () = signals.next() => 1,
    };
    #[cfg(unix)]
    if owns_socket {
        let _ = std::fs::remove_file(UNIX_SOCKET);
    }
    std::process::exit(code);
}

fn http_bind<'a>(cli: Option<&'a str>, config: &'a DaemonConfig) -> &'a str {
    cli.or_else(|| {
        config
            .http_server
            .as_ref()
            .and_then(|http| http.bind_address.as_deref())
    })
    .unwrap_or("0.0.0.0:5380")
}

#[cfg(unix)]
async fn bind_unix_socket() -> Option<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    if tokio::net::UnixStream::connect(UNIX_SOCKET).await.is_ok() {
        tracing::warn!("another daemon is serving {UNIX_SOCKET}; leaving it alone");
        return None;
    }
    // Remove stale socket file
    let _ = std::fs::remove_file(UNIX_SOCKET);
    match tokio::net::UnixListener::bind(UNIX_SOCKET) {
        Ok(listener) => {
            let _ = std::fs::set_permissions(UNIX_SOCKET, std::fs::Permissions::from_mode(0o766));
            Some(listener)
        }
        Err(e) => {
            tracing::warn!("Failed to bind Unix socket at {UNIX_SOCKET}: {e}");
            None
        }
    }
}

#[derive(Default)]
struct UsbScan {
    opened: HashSet<String>,
    failed: HashSet<String>,
    first_seen: HashMap<String, Option<Instant>>,
}

impl UsbScan {
    fn ready(&mut self, present: &HashSet<String>, startup: bool, now: Instant) -> Vec<String> {
        self.first_seen.retain(|path, _| present.contains(path));
        for path in present {
            self.first_seen
                .entry(path.clone())
                .or_insert((!startup).then_some(now));
        }
        self.first_seen
            .iter()
            .filter(|(path, _)| !self.opened.contains(*path))
            .filter(|(_, seen)| seen.is_none_or(|seen| now - seen >= STARTUP_TIME))
            .map(|(path, _)| path.clone())
            .collect()
    }

    async fn scan(&mut self, state: &DaemonState, startup: bool) {
        let Ok(Ok(devices)) = tokio::task::spawn_blocking(minidsp::transport::hid::enumerate).await
        else {
            return;
        };
        let present: HashSet<String> = devices.into_iter().map(|d| d.path).collect();
        self.opened.retain(|path| present.contains(path));
        self.failed.retain(|path| present.contains(path));
        let mut found = Vec::new();
        for path in self.ready(&present, startup, Instant::now()) {
            match crate::open_usb(&path).await {
                Ok(client) => {
                    self.opened.insert(path.clone());
                    found.push((path, client));
                }
                Err(error) if self.failed.insert(path.clone()) => {
                    tracing::warn!("Device {path}: {error}");
                }
                Err(error) => tracing::debug!("Device {path}: {error}"),
            }
        }
        found.sort_by_key(|(_, client)| client.serial());
        for (index, (path, client)) in found.into_iter().enumerate() {
            let client = Arc::new(client);
            let (name, serial) = (client.profile().name, client.serial());
            let listed = if startup {
                let added = state.add_device(index, client).await;
                added.map(|()| Some(index))
            } else {
                state.attach(client).await
            };
            match listed {
                Ok(Some(id)) => tracing::info!("Device {id}: {name} (serial {serial})"),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!("{name} (serial {serial}) doesn't answer: {error}; retrying");
                    self.opened.remove(&path);
                }
            }
        }
    }
}

async fn connect_network(url: &str, limit: Duration) -> Result<Arc<MiniDspClient>, String> {
    match tokio::time::timeout(limit, crate::connect_transport_url(url, 0)).await {
        Ok(client) => client.map(Arc::new).map_err(|error| error.to_string()),
        Err(_) => Err("timed out connecting".into()),
    }
}

/// A device that someone has converted to another model has other settings, so it is listed
/// anew.
async fn renew_converted_devices(state: &DaemonState) {
    for old in state.converted_devices().await {
        let url = old.transport_url();
        let renewed = match connect_network(url, CONNECT_TIMEOUT).await {
            Ok(client) => {
                let name = client.profile().name;
                let attached = state.attach(client).await;
                attached.map(|_| name).map_err(|error| error.to_string())
            }
            Err(error) => Err(error),
        };
        match renewed {
            Ok(name) => tracing::info!("Device {url} is a {name} now"),
            Err(error) => tracing::debug!("Converted device {url}: {error}"),
        }
    }
}

/// Clients expect the first `GET /devices` to list these.
async fn connect_static_devices(state: &Arc<DaemonState>, urls: Vec<String>) {
    let attempts: Vec<_> = urls
        .into_iter()
        .map(|url| {
            tokio::spawn(async move {
                let client = connect_network(&url, STARTUP_CONNECT_TIMEOUT).await;
                (url, client)
            })
        })
        .collect();
    for attempt in attempts {
        let Ok((url, client)) = attempt.await else {
            continue;
        };
        let serial = match client {
            Ok(client) => {
                let serial = client.serial();
                if let Ok(Some(_)) = state.attach(client).await {
                    continue;
                }
                Some(serial)
            }
            Err(error) => {
                tracing::warn!("Static device {url}: {error}; retrying");
                None
            }
        };
        tokio::spawn(retry_static_device(state.clone(), url, serial));
    }
}

async fn retry_static_device(state: Arc<DaemonState>, url: String, mut serial: Option<u32>) {
    loop {
        tokio::time::sleep(NETWORK_RETRY_INTERVAL).await;
        if let Some(serial) = serial
            && state.is_reachable(serial).await
        {
            continue;
        }
        match connect_network(&url, CONNECT_TIMEOUT).await {
            Ok(client) => {
                serial = Some(client.serial());
                if let Ok(Some(_)) = state.attach(client).await {
                    return;
                }
            }
            Err(error) => tracing::debug!("Static device {url}: {error}"),
        }
    }
}

// Upstream discovers advertised devices unless explicitly disabled.
async fn discover_devices(state: Arc<DaemonState>) {
    loop {
        let devices = tokio::task::spawn_blocking(|| {
            crate::discover_network_devices(Duration::from_secs(8))
                .map_err(|error| error.to_string())
        })
        .await;
        if let Ok(Ok(devices)) = devices {
            for device in devices {
                if device.hw_id == 0xff
                    || device
                        .ip
                        .parse()
                        .is_ok_and(minidsp_daemon::discovery::is_local_address)
                {
                    continue;
                }
                let url = format!("tcp://{}:5333", device.ip);
                let listed_here = state.devices.read().await.values().any(|client| {
                    client.serial() == device.serial && client.transport_url() == url
                });
                if listed_here || state.is_reachable(device.serial).await {
                    continue;
                }
                match connect_network(&url, CONNECT_TIMEOUT).await {
                    Ok(client) => {
                        if let Err(error) = state.attach(client).await {
                            tracing::debug!("Network device {url}: {error}");
                        }
                    }
                    Err(error) => tracing::debug!("Network device {url}: {error}"),
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unit_switched_on_later_gets_time_to_start() {
        let mut scan = UsbScan::default();
        let present = |path: &str| HashSet::from([path.to_owned()]);
        let start = Instant::now();
        assert_eq!(scan.ready(&present("a"), true, start), ["a"]);

        let seen = start + USB_SCAN_INTERVAL;
        assert!(scan.ready(&present("b"), false, seen).is_empty());
        let early = seen + STARTUP_TIME - Duration::from_secs(1);
        assert!(scan.ready(&present("b"), false, early).is_empty());
        assert_eq!(scan.ready(&present("b"), false, seen + STARTUP_TIME), ["b"]);
    }

    // minidsp-rs 8e987f9, daemon/src/config.rs:5-22, 49-84.
    #[test]
    fn upstream_config_arrays_selectors_and_unknown_keys() {
        let config: DaemonConfig = toml::from_str(
            r#"
ignore_advertisements = true
future_option = 1
[http_server]
bind_address = "127.0.0.1:5381"
allowed_origins = "https://example.com"
[[tcp_server]]
bind_address = "127.0.0.1:5334"
device_index = 1
advertise = { ip = "192.0.2.1", name = "First", bind_address = "0.0.0.0:0" }
[[tcp_server]]
device_serial = 912345
[[static_device]]
url = "tcp://192.0.2.2:5333"
"#,
        )
        .unwrap();
        assert!(config.ignore_advertisements);
        assert_eq!(config.tcp_server.len(), 2);
        assert_eq!(config.tcp_server[0].device_index, Some(1));
        assert_eq!(config.tcp_server[1].device_serial, Some(912345));
        assert_eq!(
            config.tcp_server[0]
                .advertise
                .as_ref()
                .unwrap()
                .hostname
                .as_deref(),
            Some("First")
        );
        assert_eq!(
            config.http_server.unwrap().allowed_origins.as_deref(),
            Some("https://example.com")
        );
        assert_eq!(config.static_device[0].url, "tcp://192.0.2.2:5333");
        assert!(
            toml::from_str::<DaemonConfig>("[tcp_server]\nbind_address = \"127.0.0.1:5333\"")
                .is_ok()
        );
        let config: DaemonConfig =
            toml::from_str("[http_server]\ncors_origin = \"https://ui.example\"").unwrap();
        assert_eq!(
            config.http_server.unwrap().allowed_origins.as_deref(),
            Some("https://ui.example")
        );
    }

    #[test]
    fn advertise_config_accepts_upstream_name_and_legacy_hostname() {
        for key in ["name", "hostname"] {
            let config: DaemonConfig = toml::from_str(&format!(
                "[advertise]\n{key} = \"Living room\"\nip = \"192.168.1.2\""
            ))
            .unwrap();
            assert_eq!(
                config.advertise.unwrap().hostname.as_deref(),
                Some("Living room")
            );
        }
    }

    #[test]
    fn an_explicit_bind_beats_the_config_file() {
        let config: DaemonConfig =
            toml::from_str("[http_server]\nbind_address = \"127.0.0.1:5381\"").unwrap();
        assert_eq!(http_bind(Some("127.0.0.1:1"), &config), "127.0.0.1:1");
        assert_eq!(http_bind(None, &config), "127.0.0.1:5381");
    }
}
