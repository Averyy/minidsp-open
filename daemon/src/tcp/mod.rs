//! TCP bridge server (port 5333) — frame-level forwarding for Device Console
//! compatibility.
//!
//! Requests are reassembled independently of socket read boundaries. Validated
//! 64-byte padded requests enable Wi-DG response padding; ordinary coalesced
//! frames remain length-prefixed. Invalid complete frames are skipped, while
//! incomplete frames wait for more bytes.
//!
//! Socket hygiene: `SO_REUSEADDR` is set before binding so a restarted
//! daemon doesn't spend 2× MSL stuck on a `TIME_WAIT` port. Each accepted
//! stream gets `TCP_NODELAY` (so 64-byte command writes go out immediately)
//! and `SO_KEEPALIVE` with a 120 s idle probe (so idle Device Console tabs
//! still register as disconnected if the client vanishes without FIN).
//!
//! Multi-client support: up to 8 simultaneous TCP clients are served. A
//! shared async mutex (`bridge_mutex`) is acquired around every raw HID
//! command so two clients cannot interleave USB traffic at the bridge layer.
//! The deeper `DaemonState` also serializes per-device I/O — this outer
//! mutex is belt-and-braces so we never trust that layering alone.

use crate::state::DaemonState;
use minidsp::client::MiniDspClient;
use minidsp_protocol::commands::RESP_ERROR;
use minidsp_protocol::packet;
use minidsp_protocol::programs::BridgeProgram;
use socket2::{Domain, SockRef, Socket, TcpKeepalive, Type};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, MutexGuard};

/// Maximum simultaneous TCP clients before new accepts are refused.
///
/// Raised from 4 to 8 on 2026-04-11 after live testing showed the official
/// Device Console app briefly opens >4 parallel bridge sockets during its
/// initial probe burst (confirmed via daemon log: 8 connects in 20 ms). A
/// tighter cap caused spurious `refusing` warnings even though DC itself
/// recovered fine; 8 is comfortably above DC's observed peak and ezBEQ's
/// normal one-connection pattern, without letting a buggy client monopolise
/// the HID queue indefinitely.
const MAX_TCP_CLIENTS: usize = 8;

/// Keepalive idle before the OS sends the first probe.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(120);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(unix)]
const KEEPALIVE_PROBES: u32 = 6;

const ACCEPT_RETRY: Duration = Duration::from_secs(1);

pub fn bind(addr: &str) -> std::io::Result<TcpListener> {
    let listener = listen_reuseaddr(addr)?;
    tracing::info!("TCP bridge listening on {addr}");
    Ok(listener)
}

pub async fn serve_listener(
    listener: TcpListener,
    state: Arc<DaemonState>,
    index: Option<usize>,
    serial: Option<u32>,
) {
    let bridge_mutex = Arc::new(Mutex::new(()));
    let active_clients = Arc::new(tokio::sync::Semaphore::new(MAX_TCP_CLIENTS));

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                tracing::warn!("TCP bridge: accept failed: {err}");
                tokio::time::sleep(ACCEPT_RETRY).await;
                continue;
            }
        };

        // Apply per-connection sockopts before handing off to the worker.
        if let Err(e) = stream.set_nodelay(true) {
            tracing::warn!("TCP bridge: set_nodelay failed for {peer}: {e}");
        }
        if let Err(e) = enable_keepalive(&stream) {
            tracing::warn!("TCP bridge: keepalive setup failed for {peer}: {e}");
        }

        let permit = match active_clients.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                tracing::warn!(
                    "TCP bridge: refusing {peer} — already serving {MAX_TCP_CLIENTS} clients"
                );
                continue;
            }
        };

        tracing::info!("TCP bridge connection from {peer}");
        let state = state.clone();
        let bridge_mutex = bridge_mutex.clone();
        tokio::spawn(async move {
            let _permit = permit;
            serve_connection(stream, peer, state, bridge_mutex, index, serial).await;
        });
    }
}

/// Forward one byte stream through the same bridge used by accepted TCP sockets.
/// Kept transport-generic so host tests can exercise framing without network access.
pub async fn serve_connection<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: T,
    peer: std::net::SocketAddr,
    state: Arc<DaemonState>,
    bridge_mutex: Arc<Mutex<()>>,
    index: Option<usize>,
    serial: Option<u32>,
) {
    let mut program = BridgeProgram::default();
    let device = (index, serial);
    serve_frames(stream, peer, &state, &bridge_mutex, device, &mut program).await;
    if let Some(client) = state.bridge_device(index, serial).await {
        client.note_gone(program.id());
    }
}

async fn serve_frames<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    mut stream: T,
    peer: std::net::SocketAddr,
    state: &Arc<DaemonState>,
    bridge_mutex: &Mutex<()>,
    (index, serial): (Option<usize>, Option<u32>),
    program: &mut BridgeProgram,
) {
    let mut read_buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 512];
    let mut chunked_mode = false;

    loop {
        // Try to decode frames from buffered data first.
        loop {
            let padded_request = is_padded_tcp_chunk(&read_buf);
            chunked_mode |= padded_request;
            let decoded = decode_tcp_frame_skip_padding(&read_buf);
            match decoded {
                Some((payload, consumed)) => {
                    read_buf.drain(..if padded_request { 64 } else { consumed });

                    if payload.is_empty() {
                        continue;
                    }
                    let client = state.bridge_device(index, serial).await;
                    let result = match &client {
                        Some(client) => {
                            let _turn = turn_of(program, client, bridge_mutex).await;
                            crate::bridge::execute_raw_bridge_command(
                                state,
                                client,
                                program,
                                payload.clone(),
                            )
                            .await
                            .map(|raw_resp| {
                                packet::encode_device_console_tcp_response(
                                    &payload,
                                    &raw_resp,
                                    &client.profile().dialect,
                                )
                            })
                        }
                        None => Err("no device".into()),
                    };
                    let mut frame = result.unwrap_or_else(|err| {
                        tracing::warn!("TCP bridge command error ({peer}): {err}");
                        // With a length byte, `02 00` would mean "flash block
                        // 0 finished" to Device Console.
                        vec![RESP_ERROR]
                    });
                    if chunked_mode {
                        frame.resize(64.max(frame.len()), 0);
                    }
                    if let Err(e) = stream.write_all(&frame).await {
                        tracing::warn!("TCP bridge write error ({peer}): {e}");
                        return;
                    }
                }
                None => break,
            }
        }

        let n = match stream.read(&mut tmp).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                tracing::warn!("TCP bridge read error ({peer}): {e}");
                break;
            }
        };

        if read_buf.len() + n > 1024 {
            tracing::warn!("TCP bridge ({peer}): request buffer limit exceeded");
            return;
        }

        read_buf.extend_from_slice(&tmp[..n]);
    }
    tracing::info!("TCP bridge connection closed from {peer}");
}

/// The programs on one listener take turns. One that has to wait for another one's next
/// packet must not keep that one from sending it.
async fn turn_of<'a>(
    program: &BridgeProgram,
    client: &MiniDspClient,
    bridge_mutex: &'a Mutex<()>,
) -> MutexGuard<'a, ()> {
    loop {
        client.queue().wait_for_turn_of(program.id()).await;
        let turn = bridge_mutex.lock().await;
        if client.queue().waits_until(program.id()).is_none() {
            return turn;
        }
    }
}

/// Bind a TCP listener with `SO_REUSEADDR` so a daemon restart doesn't stall
/// on `TIME_WAIT` sockets. Parses the address as an IPv4 `host:port`.
fn listen_reuseaddr(addr: &str) -> std::io::Result<TcpListener> {
    let parsed: std::net::SocketAddr = addr
        .parse()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

    let domain = match parsed {
        std::net::SocketAddr::V4(_) => Domain::IPV4,
        std::net::SocketAddr::V6(_) => Domain::IPV6,
    };
    let socket = Socket::new(domain, Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&parsed.into())?;
    socket.listen(128)?;

    let std_listener: std::net::TcpListener = socket.into();
    TcpListener::from_std(std_listener)
}

fn enable_keepalive(stream: &tokio::net::TcpStream) -> std::io::Result<()> {
    let sock = SockRef::from(stream);
    let keepalive = TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL);
    #[cfg(unix)]
    let keepalive = keepalive.with_retries(KEEPALIVE_PROBES);
    sock.set_tcp_keepalive(&keepalive)
}

/// Recognize padding by frame shape, never by the size of a socket read.
fn is_padded_tcp_chunk(data: &[u8]) -> bool {
    if data.len() < 64 {
        return false;
    }
    decode_tcp_frame_skip_padding(&data[..64]).is_some_and(|(payload, consumed)| {
        !payload.is_empty()
            && consumed < 64
            && data[consumed..64]
                .iter()
                .all(|&byte| byte == 0 || byte == 0xff)
    })
}

fn decode_tcp_frame_skip_padding(data: &[u8]) -> Option<(Vec<u8>, usize)> {
    match packet::decode_tcp_frame(data) {
        packet::TcpDecode::Incomplete => None,
        packet::TcpDecode::Discard(count) => Some((vec![], count)),
        packet::TcpDecode::Frame(payload, consumed) => Some((payload, consumed)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesced_frames_are_not_mistaken_for_padded_chunks() {
        let mut data = packet::encode_frame(&[0x31]).repeat(22);
        assert_eq!(data.len(), 66);
        assert!(!is_padded_tcp_chunk(&data));
        for _ in 0..22 {
            let (payload, consumed) = decode_tcp_frame_skip_padding(&data).unwrap();
            assert_eq!(payload, vec![0x31]);
            data.drain(..consumed);
        }
        assert!(data.is_empty());
    }

    #[test]
    fn padded_chunks_and_unknown_commands_preserve_frame_boundaries() {
        let mut data = packet::encode_frame(&[0x31]);
        data.resize(64, 0);
        data.extend_from_slice(&packet::encode_frame(&[0xe9, 4, 3, 2]));
        assert!(is_padded_tcp_chunk(&data));
        let (payload, consumed) = decode_tcp_frame_skip_padding(&data).unwrap();
        assert_eq!(payload, vec![0x31]);
        data.drain(..consumed);
        assert_eq!(
            decode_tcp_frame_skip_padding(&data),
            Some((vec![0xe9, 4, 3, 2], data.len()))
        );
    }

    #[test]
    fn padded_chunk_can_have_a_leading_zero_report_id() {
        let mut data = vec![0];
        data.extend_from_slice(&packet::encode_frame(&[0x31]));
        data.resize(64, 0xff);
        assert!(is_padded_tcp_chunk(&data));
        assert_eq!(decode_tcp_frame_skip_padding(&data), Some((vec![0x31], 4)));
    }

    #[test]
    fn padding_stream_is_consumed_without_growing_buffer() {
        for padding in [0, 0xff] {
            let mut data = Vec::new();
            for _ in 0..100 {
                data.extend_from_slice(&[padding; 512]);
                let (payload, consumed) = decode_tcp_frame_skip_padding(&data).unwrap();
                assert!(payload.is_empty());
                data.drain(..consumed);
                assert!(data.is_empty());
            }
        }
    }

    #[test]
    fn fragmented_frame_waits_at_every_boundary() {
        let data = packet::encode_frame(&[0xe9, 4, 3, 2, 0x31, 0x33]);
        for split in 1..data.len() {
            assert_eq!(decode_tcp_frame_skip_padding(&data[..split]), None);
        }
        assert_eq!(
            decode_tcp_frame_skip_padding(&data).unwrap().0,
            data[1..data.len() - 1]
        );
    }

    #[test]
    fn maximum_length_hid_frame_waits_for_all_bytes() {
        let payload = vec![0xe9; 62];
        let data = packet::encode_frame(&payload);
        assert_eq!(data.len(), 64);
        for split in 1..data.len() {
            assert_eq!(decode_tcp_frame_skip_padding(&data[..split]), None);
        }
        assert_eq!(decode_tcp_frame_skip_padding(&data), Some((payload, 64)));
    }

    #[test]
    fn short_ff_padding_ahead_of_a_frame_does_not_stall() {
        let mut data = vec![0xff; 20];
        data.extend_from_slice(&packet::encode_frame(&[0x31]));
        assert_eq!(
            decode_tcp_frame_skip_padding(&data),
            Some((vec![0x31], data.len()))
        );
        // A lone run of 0xFF padding is consumed rather than awaited.
        data.truncate(20);
        assert_eq!(decode_tcp_frame_skip_padding(&data), Some((vec![], 20)));
    }

    #[test]
    fn incomplete_frame_does_not_execute_embedded_frame() {
        let data = [0x07, 0x04, 0xff, 0xc8, 0x02, 0x31, 0x33, 0x38];
        assert_eq!(decode_tcp_frame_skip_padding(&data[..7]), None);
        assert_eq!(
            decode_tcp_frame_skip_padding(&data),
            Some((vec![0x04, 0xff, 0xc8, 0x02, 0x31, 0x33], 8))
        );
    }
}
