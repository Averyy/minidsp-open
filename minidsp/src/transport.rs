//! Transport trait and implementations for USB HID and TCP.

use minidsp_protocol::commands::{self, HardwareId, Response};
use minidsp_protocol::dialect::Dialect;
use minidsp_protocol::eeprom;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

const IDENTITY_TIMEOUT: Duration = Duration::from_secs(1);

/// Error type for transport operations.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("snapshot context precondition failed")]
    PreconditionFailed,
    #[error("I/O error: {0}")]
    Io(String),
    #[error("USB HID error: {0}")]
    Hid(String),
    #[error("device disconnected")]
    Disconnected,
    #[error("timeout")]
    Timeout,
    #[error("device not found")]
    NotFound,
    #[error("device busy (queue full)")]
    Busy,
}

/// What a MiniDSP says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub hw_id: HardwareId,
    pub dsp_version: u8,
    pub serial: u32,
}

impl Identity {
    /// What the same device behind `transport` says now. It may have got another firmware
    /// meanwhile.
    pub(crate) async fn ask_again(&self, transport: &dyn Transport) -> Self {
        let hw_id = ask(
            transport,
            commands::read_hardware_id(),
            |answer| match answer {
                Response::HardwareId(id) => Some(id),
                _ => None,
            },
        )
        .await;
        let dsp_version = ask_flash(
            transport,
            eeprom::DSP_VERSION_ADDR,
            1,
            eeprom::parse_dsp_version,
        )
        .await;
        Self {
            hw_id: hw_id.unwrap_or(self.hw_id),
            dsp_version: dsp_version.unwrap_or(self.dsp_version),
            serial: self.serial,
        }
    }

    /// Whether the device has the same settings, at the same addresses.
    pub(crate) fn is_same_model(&self, other: &Self) -> bool {
        self.hw_id.hw_id == other.hw_id.hw_id && self.dsp_version == other.dsp_version
    }
}

/// Ask the device behind a `transport` that was just opened.
async fn ask<T>(
    transport: &dyn Transport,
    request: Vec<u8>,
    parse: impl Fn(Response) -> Option<T>,
) -> Result<T, TransportError> {
    transport.send_frame(&request).await?;
    let answer = async {
        loop {
            let raw = transport
                .recv_frame(IDENTITY_TIMEOUT.as_millis() as u64)
                .await?;
            let answer = commands::parse_response_for_request(&request, &raw, &Dialect::NEW);
            if let Some(found) = parse(answer) {
                return Ok(found);
            }
        }
    };
    tokio::time::timeout(IDENTITY_TIMEOUT, answer)
        .await
        .unwrap_or(Err(TransportError::Timeout))
}

pub(crate) async fn ask_flash<T>(
    transport: &dyn Transport,
    (page, addr): (u8, u8),
    len: u8,
    parse: impl Fn(&[u8]) -> Option<T>,
) -> Result<T, TransportError> {
    let request = commands::read_flash(page, addr, len);
    ask(transport, request, |answer| match answer {
        Response::FlashData(data) => parse(&data),
        _ => None,
    })
    .await
}

pub type ReconnectFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Box<dyn Transport>, TransportError>> + Send + 'a>>;

/// Async transport trait — abstracts USB HID and TCP connections.
///
/// The `send_frame` and `recv_frame` methods operate on raw command payloads
/// (not wrapped in HID reports or TCP framing). Each transport implementation
/// handles its own wire encoding.
pub trait Transport: Send + Sync + 'static {
    /// Send a command payload to the device. The transport handles wire encoding
    /// (HID wrapping for USB, frame encoding for TCP).
    fn send_frame(
        &self,
        payload: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>>;

    /// Receive a response payload from the device. The transport handles wire
    /// decoding (HID unwrapping for USB, frame decoding for TCP).
    /// Returns the decoded payload bytes.
    fn recv_frame(
        &self,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>>;

    /// Check if the transport is still connected.
    fn is_connected(&self) -> bool;

    /// Close the transport.
    fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>>;

    /// Take the messages that arrived without a request.
    fn take_pending(&self) -> Pin<Box<dyn Future<Output = Vec<Vec<u8>>> + Send + '_>> {
        Box::pin(async { Vec::new() })
    }

    /// Reopen this connection after an ambiguous exchange or disconnect. A
    /// transport that could reach another unit instead checks the MiniDSP
    /// serial of what it opened.
    fn reconnect(&self, _expected_serial: Option<u32>) -> ReconnectFuture<'_> {
        Box::pin(async move {
            let _ = self.close().await;
            crate::queue::open_transport(&self.url()).await
        })
    }

    /// Transport description (for probe output).
    fn url(&self) -> String;
}

pub mod hid;
pub mod tcp;
pub mod ws;
