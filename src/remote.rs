//! Client for talking to a remote `speakerss serve` instance over TCP, plus
//! UDP LAN discovery and connection testing.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::config::{self, DISCOVERY_PORT};
use crate::protocol::{
    DISCOVERY_PROBE, DiscoveryReply, Event, NetEvent, NetRequest, PROTOCOL_VERSION, Request,
    ServerInfo, pcm_to_bytes, read_frame, write_frame,
};

#[derive(Debug, Clone)]
pub struct DiscoveredHost {
    pub name: String,
    pub address: String,
    pub model: String,
    pub backend: String,
    pub device: String,
    pub streaming: bool,
}

/// Broadcast a UDP probe on the LAN and collect responding `speakerss serve` instances.
pub fn discover(timeout: Duration) -> Vec<DiscoveredHost> {
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
        return Vec::new();
    };
    let _ = socket.set_broadcast(true);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(120)));
    let _ = socket.send_to(DISCOVERY_PROBE, ("255.255.255.255", DISCOVERY_PORT));

    let mut found: BTreeMap<String, DiscoveredHost> = BTreeMap::new();
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                if let Ok(reply) = serde_json::from_slice::<DiscoveryReply>(&buf[..n]) {
                    if reply.app != "speakerss" {
                        continue;
                    }
                    let addr = format!("{}:{}", src.ip(), reply.port);
                    found.entry(addr.clone()).or_insert(DiscoveredHost {
                        name: reply.name,
                        address: addr,
                        model: reply.model,
                        backend: reply.backend,
                        device: reply.device,
                        streaming: reply.streaming,
                    });
                }
            }
            Err(_) => {}
        }
    }
    found.into_values().collect()
}

fn connect_stream(address: &str, timeout: Duration) -> Result<TcpStream> {
    let normalized = config::normalize_server_address(address)
        .ok_or_else(|| anyhow!("Server address is empty."))?;
    let addrs: Vec<SocketAddr> = normalized
        .to_socket_addrs()
        .with_context(|| format!("resolving server '{normalized}'"))?
        .collect();
    if addrs.is_empty() {
        bail!("Could not resolve server '{normalized}'.");
    }
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .map(|e| anyhow!("Could not reach {normalized}: {e}"))
        .unwrap_or_else(|| anyhow!("Could not reach {normalized}.")))
}

fn handshake(stream: &mut TcpStream, token: &str, timeout: Duration) -> Result<ServerInfo> {
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    write_frame(
        stream,
        &NetRequest::Hello { token: token.to_string(), protocol: PROTOCOL_VERSION },
        &[],
    )
    .context("sending handshake to server")?;
    let (event, _) = read_frame::<NetEvent>(stream).context("reading server greeting")?;
    match event {
        NetEvent::Welcome { info } => Ok(info),
        NetEvent::Error { message } => bail!("{message}"),
        other => bail!("Unexpected server greeting: {other:?}"),
    }
}

/// Verify connectivity and token, returning the server's capabilities and model info.
pub fn probe(address: &str, token: &str, timeout: Duration) -> Result<ServerInfo> {
    let mut stream = connect_stream(address, timeout)?;
    let info = handshake(&mut stream, token, timeout)?;
    write_frame(&mut stream, &NetRequest::Ping, &[]).context("pinging server")?;
    match read_frame::<NetEvent>(&mut stream).context("waiting for server pong")? {
        (NetEvent::Pong, _) => Ok(info),
        (NetEvent::Error { message }, _) => bail!("{message}"),
        _ => Ok(info),
    }
}

pub enum RemoteMsg {
    Connected(ServerInfo),
    ConnectFailed(String),
    Event(Event),
    Disconnected,
}

/// Async-connecting streaming client to a remote `speakerss serve` instance.
pub struct RemoteClient {
    tx: Sender<(NetRequest, Vec<u8>)>,
    stream: Arc<Mutex<Option<TcpStream>>>,
    alive: Arc<AtomicBool>,
}

impl RemoteClient {
    pub fn connect(
        address: String,
        token: String,
        timeout: Duration,
        on_message: impl Fn(RemoteMsg) + Send + 'static,
    ) -> RemoteClient {
        let (tx, rx) = mpsc::channel::<(NetRequest, Vec<u8>)>();
        let stream_slot: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
        let alive = Arc::new(AtomicBool::new(true));

        let slot = stream_slot.clone();
        let a = alive.clone();
        std::thread::spawn(move || {
            let mut stream = match connect_stream(&address, timeout) {
                Ok(s) => s,
                Err(e) => {
                    a.store(false, Ordering::Relaxed);
                    on_message(RemoteMsg::ConnectFailed(format!("{e:#}")));
                    return;
                }
            };
            let info = match handshake(&mut stream, &token, timeout) {
                Ok(info) => info,
                Err(e) => {
                    a.store(false, Ordering::Relaxed);
                    on_message(RemoteMsg::ConnectFailed(format!("{e:#}")));
                    return;
                }
            };
            // Connected: allow long-running dictation sessions without artificial read timeouts.
            let _ = stream.set_read_timeout(None);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

            let Ok(mut reader) = stream.try_clone() else {
                a.store(false, Ordering::Relaxed);
                on_message(RemoteMsg::ConnectFailed("Failed to clone TCP stream.".into()));
                return;
            };
            let Ok(mut writer) = stream.try_clone() else {
                a.store(false, Ordering::Relaxed);
                on_message(RemoteMsg::ConnectFailed("Failed to clone TCP stream.".into()));
                return;
            };
            *slot.lock().unwrap() = Some(stream);
            on_message(RemoteMsg::Connected(info));

            // Writer thread: drains queued requests/audio frames to the server.
            let writer_alive = a.clone();
            std::thread::spawn(move || {
                for (req, payload) in rx {
                    if write_frame(&mut writer, &req, &payload).is_err() {
                        break;
                    }
                }
                let _ = writer.flush();
                let _ = writer.shutdown(Shutdown::Write);
                writer_alive.store(false, Ordering::Relaxed);
            });

            // Reader loop on this thread.
            while let Ok((ev, _)) = read_frame::<NetEvent>(&mut reader) {
                match ev {
                    NetEvent::Piece { text, language } => {
                        on_message(RemoteMsg::Event(Event::Piece { text, language }));
                    }
                    NetEvent::Done { input_seconds, kept_seconds, ms, mode } => {
                        on_message(RemoteMsg::Event(Event::Done {
                            input_seconds,
                            kept_seconds,
                            ms,
                            mode,
                        }));
                    }
                    NetEvent::Error { message } => {
                        on_message(RemoteMsg::Event(Event::Error { message }));
                    }
                    NetEvent::Welcome { .. } | NetEvent::Pong => {}
                }
            }
            a.store(false, Ordering::Relaxed);
            on_message(RemoteMsg::Disconnected);
        });

        RemoteClient { tx, stream: stream_slot, alive }
    }

    pub fn send(&self, request: Request) {
        let net = match request {
            Request::Begin(o) => NetRequest::Begin(o),
            Request::Audio => NetRequest::Audio,
            Request::End => NetRequest::End,
            Request::Cancel => NetRequest::Cancel,
            Request::Devices | Request::Load { .. } => return,
        };
        let _ = self.tx.send((net, Vec::new()));
    }

    pub fn send_audio(&self, pcm: &[f32]) {
        let _ = self.tx.send((NetRequest::Audio, pcm_to_bytes(pcm)));
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

impl Drop for RemoteClient {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(stream) = self.stream.lock().unwrap().take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;
    use crate::protocol::{ModelInfo, token_matches};

    #[test]
    fn probe_verifies_token_and_returns_info() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let (req, _) = read_frame::<NetRequest>(&mut stream).unwrap();
                match req {
                    NetRequest::Hello { token, protocol } => {
                        assert_eq!(protocol, PROTOCOL_VERSION);
                        if !token_matches(&token, "secret-token") {
                            write_frame(&mut stream, &NetEvent::Error { message: "bad token".into() }, &[]).unwrap();
                            continue;
                        }
                        write_frame(
                            &mut stream,
                            &NetEvent::Welcome {
                                info: ServerInfo {
                                    name: "test-box".into(),
                                    version: "0.2.0".into(),
                                    model_id: "test/model".into(),
                                    model_name: "Test Model".into(),
                                    model_info: ModelInfo {
                                        backend: "cpu".into(),
                                        supports_streaming: true,
                                        ..Default::default()
                                    },
                                },
                            },
                            &[],
                        )
                        .unwrap();
                        let (ping, _) = read_frame::<NetRequest>(&mut stream).unwrap();
                        assert!(matches!(ping, NetRequest::Ping));
                        write_frame(&mut stream, &NetEvent::Pong, &[]).unwrap();
                    }
                    _ => panic!("expected Hello"),
                }
            }
        });

        let err = probe(&addr, "wrong", Duration::from_secs(2)).unwrap_err();
        assert!(err.to_string().contains("bad token"));

        let info = probe(&addr, "secret-token", Duration::from_secs(2)).unwrap();
        assert_eq!(info.name, "test-box");
        assert_eq!(info.model_name, "Test Model");
        assert!(info.model_info.supports_streaming);
        server.join().unwrap();
    }
}
