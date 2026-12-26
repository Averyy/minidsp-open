//! A 2x4 HD that keeps working memory and stored presets apart and, like the
//! real one, reads every route word as 1 and can't report its PEQ bypasses.
use minidsp::transport::{ReconnectFuture, Transport, TransportError};
use minidsp_protocol::{commands::*, device::probe::identify};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Semaphore, time::Instant};

pub type Words = HashMap<u16, [u8; 4]>;
pub type Matches = fn(&[u8]) -> bool;

#[derive(Default)]
pub struct Memory {
    pub preset: u8,
    /// Attenuation in half dB steps, and mute.
    pub master: [u8; 2],
    pub source: u8,
    pub ram: Words,
    pub stored: HashMap<u8, Words>,
    /// The modification tokens of the four presets.
    pub tokens: [u8; 16],
    /// Bypass switches per preset, which this device saves at once.
    pub bypassed: HashMap<(u8, u16), bool>,
    /// Answer writes to this address, or this command, with an error.
    pub refuse: Option<u16>,
    pub refuse_command: Option<u8>,
    /// How long the answers to these commands take.
    pub slow: Option<(Matches, Duration)>,
    /// The answer to this command arrives cut short.
    pub garbled: Option<u8>,
    /// A write to the address makes someone switch to the preset by remote.
    pub remote_switch: Option<(u16, u8)>,
    /// Status reads that still report the previous preset after a switch.
    pub slow_switch: usize,
    pub unplugged: bool,
    pub unsolicited: Vec<Vec<u8>>,
    pub sent: Vec<Vec<u8>>,
    pending_preset: Option<u8>,
    reply: Option<Vec<u8>>,
    reply_at: Option<Instant>,
    dsp_write: bool,
}

impl Memory {
    pub fn load_preset(&mut self, preset: u8) {
        self.preset = preset;
        self.ram = self.stored.get(&preset).cloned().unwrap_or_default();
    }

    fn answer(&mut self, payload: &[u8]) -> Vec<u8> {
        if self.refuse_command == Some(payload[0]) {
            return vec![RESP_ERROR];
        }
        match payload[0] {
            CMD_READ_HARDWARE_ID => vec![CMD_READ_HARDWARE_ID, 1, 13, 10],
            CMD_READ_FLASH => match payload[2] {
                0xa1 => vec![CMD_READ_FLASH, 100],
                0xfe => vec![CMD_READ_FLASH, 0x30, 0x39],
                0xd8 => {
                    if self.slow_switch > 0 {
                        self.slow_switch -= 1;
                    } else if let Some(preset) = self.pending_preset.take() {
                        self.load_preset(preset);
                    }
                    vec![
                        CMD_READ_FLASH,
                        self.preset,
                        self.source,
                        self.master[0],
                        self.master[1],
                    ]
                }
                0xc8 => {
                    let mut reply = vec![CMD_READ_FLASH];
                    reply.extend_from_slice(&self.tokens[..payload[3] as usize]);
                    reply
                }
                _ => {
                    let mut reply = vec![CMD_READ_FLASH];
                    reply.resize(1 + payload[3] as usize, 0);
                    reply
                }
            },
            CMD_READ_FLOATS => {
                let base = u16::from_be_bytes([payload[1], payload[2]]);
                let mut reply = payload[..3].to_vec();
                for addr in base..base + u16::from(payload[3]) {
                    if is_route_word(addr) {
                        reply.extend_from_slice(&[1, 0, 0, 0]);
                    } else {
                        reply.extend(self.ram.get(&addr).copied().unwrap_or_default());
                    }
                }
                reply
            }
            CMD_SET_CONFIG => {
                self.pending_preset = Some(payload[1]);
                payload.to_vec()
            }
            CMD_SET_VOLUME => {
                self.master[0] = payload[1];
                vec![RESP_OK]
            }
            CMD_SET_MUTE => {
                self.master[1] = payload[1];
                vec![RESP_OK]
            }
            CMD_WRITE_FLASH if payload[1] == 0xff && (0xc8..0xd8).contains(&payload[2]) => {
                let start = usize::from(payload[2] - 0xc8);
                self.tokens[start..start + payload.len() - 3].copy_from_slice(&payload[3..]);
                vec![RESP_OK]
            }
            CMD_SET_SOURCE => {
                self.source = payload[1];
                vec![RESP_OK]
            }
            CMD_BYPASS_FILTER => {
                let addr = u16::from_be_bytes([payload[2], payload[3]]);
                self.bypassed
                    .insert((self.preset, addr), payload[1] == 0x80);
                vec![RESP_OK]
            }
            CMD_WRITE_DSP => {
                let addr = u16::from_be_bytes([payload[2], payload[3]]);
                self.dsp_write = true;
                if self.refuse == Some(addr) {
                    return vec![RESP_ERROR];
                }
                let word = payload[4..8].try_into().unwrap();
                self.ram.insert(addr, word);
                if payload[1] == 0x80 {
                    self.stored
                        .entry(self.preset)
                        .or_default()
                        .insert(addr, word);
                }
                if let Some((_, preset)) = self.remote_switch.take_if(|(at, _)| *at == addr) {
                    self.load_preset(preset);
                    self.unsolicited.push(vec![RESP_PRESET_COMPLETE, preset]);
                }
                vec![RESP_OK]
            }
            _ => vec![RESP_OK],
        }
    }
}

pub struct FakeHd {
    pub memory: Arc<Mutex<Memory>>,
    /// Every DSP write waits for a permit before it is acknowledged.
    pub acks: Arc<Semaphore>,
}

fn is_route_word(addr: u16) -> bool {
    let routing = identify(10, 100).dsp_table.unwrap().routing;
    (routing.status_base..routing.status_base + 8).contains(&addr)
}

impl Transport for FakeHd {
    fn send_frame(
        &self,
        payload: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
        let memory = &mut *self.memory.lock().unwrap();
        if memory.unplugged {
            return Box::pin(async { Err(TransportError::Disconnected) });
        }
        memory.dsp_write = false;
        memory.sent.push(payload.to_vec());
        let mut reply = memory.answer(payload);
        if memory.garbled == Some(payload[0]) {
            reply.truncate(4);
        }
        memory.reply = Some(reply);
        memory.reply_at = memory
            .slow
            .filter(|(slow, _)| slow(payload))
            .map(|(_, delay)| Instant::now() + delay);
        Box::pin(async { Ok(()) })
    }
    fn recv_frame(
        &self,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
        Box::pin(async move {
            let give_up = Instant::now() + Duration::from_millis(timeout_ms);
            let (reply_at, dsp_write) = {
                let memory = self.memory.lock().unwrap();
                let reply_at = match memory.reply {
                    Some(_) => memory.reply_at,
                    None => Some(give_up),
                };
                (reply_at, memory.dsp_write)
            };
            if let Some(at) = reply_at {
                tokio::time::sleep_until(at.min(give_up)).await;
                if at >= give_up {
                    return Err(TransportError::Timeout);
                }
            }
            if dsp_write {
                self.acks.acquire().await.unwrap().forget();
            }
            Ok(self.memory.lock().unwrap().reply.take().unwrap())
        })
    }
    fn take_pending(&self) -> Pin<Box<dyn Future<Output = Vec<Vec<u8>>> + Send + '_>> {
        let pending = std::mem::take(&mut self.memory.lock().unwrap().unsolicited);
        Box::pin(async { pending })
    }
    fn is_connected(&self) -> bool {
        true
    }
    fn reconnect(&self, _: Option<u32>) -> ReconnectFuture<'_> {
        Box::pin(async {
            if self.memory.lock().unwrap().unplugged {
                return Err(TransportError::NotFound);
            }
            Ok(Box::new(FakeHd {
                memory: self.memory.clone(),
                acks: self.acks.clone(),
            }) as Box<dyn Transport>)
        })
    }
    fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn url(&self) -> String {
        "usb:fake-hd".into()
    }
}
