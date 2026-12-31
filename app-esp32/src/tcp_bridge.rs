use log::{info, warn};
use minidsp_protocol::packet::{self, TcpDecode};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::time::Duration;

pub const MAX_CLIENTS: usize = 4;
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const WAIT_MS: i32 = 250;
const PAUSE_AFTER_ERROR: Duration = Duration::from_millis(100);

struct Client<S> {
    stream: TcpStream,
    received: Vec<u8>,
    session: S,
}

impl<S: Default> Client<S> {
    fn new(stream: TcpStream) -> std::io::Result<Self> {
        stream.set_write_timeout(Some(SEND_TIMEOUT))?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            received: Vec::with_capacity(256),
            session: S::default(),
        })
    }

    fn next_request(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        if let Some(request) = self.take_request() {
            return Ok(Some(request));
        }
        let mut chunk = [0; 128];
        match self.stream.read(&mut chunk) {
            Ok(0) => return Err(std::io::Error::other("closed by the client")),
            Ok(count) => self.received.extend_from_slice(&chunk[..count]),
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            Err(err) => return Err(err),
        }
        Ok(self.take_request())
    }

    fn take_request(&mut self) -> Option<Vec<u8>> {
        loop {
            match packet::decode_tcp_frame(&self.received) {
                TcpDecode::Incomplete => return None,
                TcpDecode::Discard(count) => {
                    self.received.drain(..count);
                }
                TcpDecode::Frame(payload, consumed) => {
                    self.received.drain(..consumed);
                    return Some(payload);
                }
            }
        }
    }

    fn send(&mut self, answer: &[u8]) -> std::io::Result<()> {
        self.stream.set_nonblocking(false)?;
        self.stream.write_all(answer)?;
        self.stream.set_nonblocking(true)
    }
}

/// Answers every client's requests. `answer` also gets what it remembers about
/// that client for as long as it is connected, and `ended` gets it after that.
pub fn serve<S: Default>(
    listener: &TcpListener,
    stopped: impl Fn() -> bool,
    configure: impl Fn(&TcpStream),
    mut answer: impl FnMut(&mut S, &[u8]) -> Vec<u8>,
    mut ended: impl FnMut(&S),
) {
    let mut clients: Vec<Client<S>> = Vec::with_capacity(MAX_CLIENTS);
    let mut wait_ms = WAIT_MS;
    while !stopped() {
        let somebody_connects = wait_for_data(listener, &clients, wait_ms);
        wait_ms = WAIT_MS;
        clients.retain_mut(|client| {
            let done = client.next_request().and_then(|request| {
                let Some(request) = request.filter(|_| !stopped()) else {
                    return Ok(());
                };
                wait_ms = 0;
                let answer = answer(&mut client.session, &request);
                client.send(&answer)
            });
            if let Err(err) = &done {
                info!("TCP bridge: connection ended: {err}");
                ended(&client.session);
            }
            done.is_ok()
        });
        if somebody_connects {
            accept(listener, &mut clients, &configure);
        }
    }
    for client in &clients {
        ended(&client.session);
    }
}

fn accept<S: Default>(
    listener: &TcpListener,
    clients: &mut Vec<Client<S>>,
    configure: impl Fn(&TcpStream),
) {
    match listener.accept() {
        Ok((_, peer)) if clients.len() == MAX_CLIENTS => {
            warn!("TCP bridge: refused {peer}, already serving {MAX_CLIENTS} clients");
        }
        Ok((stream, peer)) => {
            configure(&stream);
            match Client::new(stream) {
                Ok(client) => {
                    clients.push(client);
                    info!("TCP bridge: client {peer} connected, {} now", clients.len());
                }
                Err(err) => warn!("TCP bridge: client {peer} refused: {err}"),
            }
        }
        Err(err) if err.kind() == ErrorKind::WouldBlock => {}
        Err(err) => {
            warn!("TCP bridge: accept failed: {err}");
            std::thread::sleep(PAUSE_AFTER_ERROR);
        }
    }
}

fn wait_for_data<S>(listener: &TcpListener, clients: &[Client<S>], timeout_ms: i32) -> bool {
    let mut sockets = [libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }; MAX_CLIENTS + 1];
    for (socket, client) in sockets[1..].iter_mut().zip(clients) {
        socket.fd = client.stream.as_raw_fd();
    }
    let used = &mut sockets[..=clients.len()];
    let ready = unsafe { libc::poll(used.as_mut_ptr(), used.len() as libc::nfds_t, timeout_ms) };
    if ready < 0 {
        std::thread::sleep(PAUSE_AFTER_ERROR);
    }
    ready < 0 || used[0].revents != 0
}
