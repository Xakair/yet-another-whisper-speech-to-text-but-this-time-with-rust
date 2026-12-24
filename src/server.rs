//! Headless transcription server (`speakerss serve`): accepts streaming TCP
//! sessions from remote laptops/clients, runs inference in a supervised worker
//! child process, and optionally answers UDP LAN discovery probes.

use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::config::{self, Config, DEFAULT_SERVER_PORT, DISCOVERY_PORT};
use crate::models::{self, CATALOG, Download};
use crate::protocol::{
    DISCOVERY_PROBE, DiscoveryReply, Event, ModelInfo, NetEvent, NetRequest, PROTOCOL_VERSION,
    Request, ServerInfo, bytes_to_pcm, read_frame, token_matches, write_frame,
};
use crate::worker::{WorkerClient, WorkerMsg};

const DEFAULT_SERVER_MODEL: &str = "handy-computer/parakeet-unified-en-0.6b-gguf";

#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub host: String,
    pub port: u16,
    pub public_host: Option<String>,
    pub model: Option<String>,
    pub acceleration: String,
    pub token: Option<String>,
    pub name: String,
    pub discovery: bool,
}

impl ServeOptions {
    pub fn from_args_and_env(args: &[String]) -> Result<Self> {
        let cfg = Config::load();
        let mut host = std::env::var("SPEAKERSS_HOST").unwrap_or_else(|_| "0.0.0.0".into());
        let mut port: u16 = std::env::var("SPEAKERSS_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_SERVER_PORT);
        let mut public_host = std::env::var("SPEAKERSS_PUBLIC_HOST")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut model = std::env::var("SPEAKERSS_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| cfg.model_id.clone());
        let mut acceleration = std::env::var("SPEAKERSS_ACCELERATION")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| cfg.acceleration.clone());
        let mut token = std::env::var("SPEAKERSS_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let mut name = std::env::var("SPEAKERSS_SERVER_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(config::hostname);
        let mut discovery = !matches!(
            std::env::var("SPEAKERSS_DISCOVERY").ok().as_deref(),
            Some("0" | "false" | "FALSE" | "no" | "off")
        );

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--host" => {
                    i += 1;
                    host = args.get(i).ok_or_else(|| anyhow!("--host requires a value"))?.clone();
                }
                "--port" => {
                    i += 1;
                    let raw = args.get(i).ok_or_else(|| anyhow!("--port requires a value"))?;
                    port = raw.parse().with_context(|| format!("invalid --port '{raw}'"))?;
                }
                "--public-host" => {
                    i += 1;
                    public_host = Some(args.get(i).ok_or_else(|| anyhow!("--public-host requires a value"))?.clone());
                }
                "--model" => {
                    i += 1;
                    model = Some(args.get(i).ok_or_else(|| anyhow!("--model requires a value"))?.clone());
                }
                "--token" => {
                    i += 1;
                    token = Some(args.get(i).ok_or_else(|| anyhow!("--token requires a value"))?.clone());
                }
                "--name" => {
                    i += 1;
                    name = args.get(i).ok_or_else(|| anyhow!("--name requires a value"))?.clone();
                }
                "--cpu" => {
                    acceleration = "cpu".into();
                }
                "--acceleration" => {
                    i += 1;
                    acceleration = args.get(i).ok_or_else(|| anyhow!("--acceleration requires a value"))?.clone();
                }
                "--no-discovery" => {
                    discovery = false;
                }
                other => bail!("unknown flag '{other}'. Run `speakerss serve --help` for usage."),
            }
            i += 1;
        }

        Ok(ServeOptions { host, port, public_host, model, acceleration, token, name, discovery })
    }
}

struct LoadedWorker {
    client: WorkerClient,
    rx: Receiver<WorkerMsg>,
    info: ModelInfo,
}

struct Engine {
    model_name: String,
    model_path: PathBuf,
    vad_path: Option<PathBuf>,
    acceleration: String,
    cpu_fallback: bool,
    worker: Option<LoadedWorker>,
}

impl Engine {
    fn ensure_loaded(&mut self) -> Result<ModelInfo> {
        if let Some(w) = &self.worker {
            if w.client.is_alive() {
                return Ok(w.info.clone());
            }
        }
        self.worker = None;
        let accel = if self.cpu_fallback { "cpu".to_string() } else { self.acceleration.clone() };
        match self.spawn_and_load(&accel) {
            Ok(loaded) => {
                let info = loaded.info.clone();
                self.worker = Some(loaded);
                Ok(info)
            }
            Err(e) if accel != "cpu" => {
                eprintln!("[server] GPU load failed ({e:#}); retrying on CPU...");
                self.cpu_fallback = true;
                let loaded = self.spawn_and_load("cpu")?;
                let info = loaded.info.clone();
                self.worker = Some(loaded);
                Ok(info)
            }
            Err(e) => Err(e),
        }
    }

    fn spawn_and_load(&self, acceleration: &str) -> Result<LoadedWorker> {
        let (tx, rx) = mpsc::channel();
        let client = WorkerClient::spawn(move |m| {
            let _ = tx.send(m);
        })?;
        let started = Instant::now();
        client.send(Request::Load {
            path: self.model_path.display().to_string(),
            acceleration: acceleration.to_string(),
            vad_path: self.vad_path.as_ref().map(|p| p.display().to_string()),
        });
        loop {
            match rx.recv().context("waiting for worker to load model")? {
                WorkerMsg::Event(Event::Loaded { info }) => {
                    eprintln!(
                        "[server] loaded {} on {} {} ({} ms, streaming: {})",
                        self.model_name,
                        info.backend,
                        info.device,
                        started.elapsed().as_millis(),
                        info.supports_streaming
                    );
                    return Ok(LoadedWorker { client, rx, info });
                }
                WorkerMsg::Event(Event::Error { message }) => bail!("{message}"),
                WorkerMsg::Exited => bail!("speech worker exited while loading model"),
                _ => {}
            }
        }
    }
}

/// Resolve or auto-download the model to serve.
fn ensure_model(cfg: &Config, requested: Option<&str>) -> Result<(String, String, PathBuf, Option<PathBuf>)> {
    let mut cfg = cfg.clone();
    if let Some(id) = requested {
        cfg.model_id = Some(id.to_string());
    }
    let mut scan = models::scan(&cfg);

    // If a specific catalog model was requested and isn't installed yet, download it.
    if let Some(id) = requested {
        if !id.starts_with("file:") && !scan.installed.contains_key(id) {
            let Some(catalog_entry) = models::catalog_model(id) else {
                bail!("Unknown model id '{id}'. Run `speakerss models` to list available models.");
            };
            download_with_progress(catalog_entry)?;
            scan = models::scan(&cfg);
        }
    }

    let resolved = match models::resolve(&cfg, &scan) {
        Some(m) => m,
        None => {
            let default_model = models::catalog_model(DEFAULT_SERVER_MODEL)
                .or_else(|| CATALOG.iter().find(|m| m.recommended))
                .or_else(|| CATALOG.first())
                .ok_or_else(|| anyhow!("Model catalog is empty."))?;
            eprintln!("[server] no model installed yet; downloading default model '{}'...", default_model.id);
            download_with_progress(default_model)?;
            scan = models::scan(&cfg);
            models::resolve(&cfg, &scan).ok_or_else(|| anyhow!("Failed to resolve downloaded model."))?
        }
    };

    let vad_path = if scan.vad_path.is_some() {
        scan.vad_path
    } else {
        eprintln!("[server] downloading Silero VAD...");
        models::ensure_vad(&scan)
    };

    Ok((resolved.id, resolved.name, resolved.path, vad_path))
}

fn download_with_progress(model: &models::CatalogModel) -> Result<PathBuf> {
    use std::sync::atomic::Ordering;
    eprintln!(
        "[server] downloading {} ({:.1} MB)...",
        model.name,
        model.size as f64 / 1e6
    );
    let job = Arc::new(Download { size: model.size, ..Default::default() });
    let reporter = job.clone();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_flag = done.clone();
    let monitor = std::thread::spawn(move || {
        let mut last_pct = 0u64;
        while !done_flag.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(2));
            let cur = reporter.downloaded.load(Ordering::Relaxed);
            let pct = (cur * 100) / reporter.size.max(1);
            if pct >= last_pct + 10 {
                last_pct = pct;
                eprintln!("[server]   {}% ({:.1} / {:.1} MB)", pct, cur as f64 / 1e6, reporter.size as f64 / 1e6);
            }
        }
    });
    let res = models::download(model, &job);
    done.store(true, Ordering::Relaxed);
    let _ = monitor.join();
    let path = res?;
    eprintln!("[server] saved {}", path.display());
    Ok(path)
}

/// Resolve the server pairing token: CLI/env wins, else persisted `config.server_token`,
/// else generate and persist a fresh token. Returns `None` only if explicitly `"none"`/`"off"`.
pub fn resolve_server_token(explicit: Option<&str>) -> Option<String> {
    if let Some(tok) = explicit {
        let trimmed = tok.trim();
        if matches!(trimmed.to_lowercase().as_str(), "none" | "off" | "disabled") {
            return None;
        }
        return Some(trimmed.to_string());
    }
    let mut cfg = Config::load();
    if cfg.server_token.trim().is_empty() {
        cfg.server_token = config::generate_token();
        if let Err(e) = cfg.save() {
            eprintln!("[server] warning: could not persist generated token: {e}");
        }
    }
    Some(cfg.server_token)
}

struct ServerContext {
    engine: Mutex<Engine>,
    snapshot: RwLock<ServerInfo>,
    token: Option<String>,
    name: String,
    port: u16,
}

fn detect_local_ip() -> Option<std::net::IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

pub fn run(options: ServeOptions) -> Result<()> {
    let cfg = Config::load();
    let token = resolve_server_token(options.token.as_deref());
    let (model_id, model_name, model_path, vad_path) = ensure_model(&cfg, options.model.as_deref())?;

    let mut engine = Engine {
        model_name: model_name.clone(),
        model_path,
        vad_path,
        acceleration: options.acceleration.clone(),
        cpu_fallback: false,
        worker: None,
    };
    let model_info = engine.ensure_loaded()?;

    let snapshot = ServerInfo {
        name: options.name.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        model_id,
        model_name,
        model_info: model_info.clone(),
    };

    let bind_addr = format!("{}:{}", options.host, options.port);
    let listener = TcpListener::bind(&bind_addr)
        .with_context(|| format!("binding TCP server on {bind_addr}"))?;

    let ctx = Arc::new(ServerContext {
        engine: Mutex::new(engine),
        snapshot: RwLock::new(snapshot),
        token,
        name: options.name.clone(),
        port: options.port,
    });

    if options.discovery {
        spawn_discovery(ctx.clone());
    }

    let connect_host = options
        .public_host
        .clone()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| (!matches!(options.host.as_str(), "0.0.0.0" | "::" | "[::]")).then(|| options.host.clone()))
        .or_else(|| detect_local_ip().map(|ip| ip.to_string()))
        .unwrap_or_else(|| "<server-ip>".to_string());
    let connect_addr = if connect_host.contains(':') && !connect_host.starts_with('[') {
        format!("[{connect_host}]:{}", ctx.port)
    } else {
        format!("{connect_host}:{}", ctx.port)
    };
    let connect_link = match &ctx.token {
        Some(t) => format!("speakerss://{connect_addr}?token={t}"),
        None => format!("speakerss://{connect_addr}"),
    };

    eprintln!("========================================================");
    eprintln!(" speakerss server ready");
    eprintln!("   Name:      {}", ctx.name);
    eprintln!("   Listen:    {bind_addr}");
    eprintln!("   Model:     {}", ctx.snapshot.read().unwrap().model_name);
    eprintln!(
        "   Compute:   {}{}",
        model_info.backend,
        if model_info.device.is_empty() { String::new() } else { format!(" ({})", model_info.device) }
    );
    eprintln!("   Streaming: {}", if model_info.supports_streaming { "yes (word by word)" } else { "pause-based" });
    match &ctx.token {
        Some(t) => eprintln!("   Token:     {t}"),
        None => eprintln!("   Token:     DISABLED (open access — use only on trusted networks)"),
    }
    eprintln!("   Connect:   {connect_link}");
    eprintln!("   Discovery: {}", if options.discovery { format!("UDP port {DISCOVERY_PORT}") } else { "off".into() });
    eprintln!("========================================================");

    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle_client(ctx, stream) {
                        eprintln!("[server] client session ended: {e:#}");
                    }
                });
            }
            Err(e) => eprintln!("[server] accept error: {e}"),
        }
    }
    Ok(())
}

fn spawn_discovery(ctx: Arc<ServerContext>) {
    std::thread::spawn(move || {
        let Ok(socket) = UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT)) else {
            eprintln!("[server] UDP discovery disabled (could not bind port {DISCOVERY_PORT})");
            return;
        };
        let mut buf = [0u8; 512];
        loop {
            let Ok((n, src)) = socket.recv_from(&mut buf) else { continue };
            if &buf[..n] != DISCOVERY_PROBE {
                continue;
            }
            let snap = ctx.snapshot.read().unwrap().clone();
            let reply = DiscoveryReply {
                app: "speakerss".into(),
                version: snap.version,
                name: snap.name,
                port: ctx.port,
                model: snap.model_name,
                backend: snap.model_info.backend,
                device: snap.model_info.device,
                streaming: snap.model_info.supports_streaming,
            };
            if let Ok(bytes) = serde_json::to_vec(&reply) {
                let _ = socket.send_to(&bytes, src);
            }
        }
    });
}

fn handle_client(ctx: Arc<ServerContext>, mut stream: TcpStream) -> Result<()> {
    let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| "unknown".into());
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let (first, _) = read_frame::<NetRequest>(&mut stream).context("reading Hello")?;
    let (given_token, protocol) = match first {
        NetRequest::Hello { token, protocol } => (token, protocol),
        _ => {
            let _ = write_frame(&mut stream, &NetEvent::Error { message: "Expected Hello frame.".into() }, &[]);
            return Ok(());
        }
    };
    if protocol != PROTOCOL_VERSION {
        let _ = write_frame(
            &mut stream,
            &NetEvent::Error {
                message: format!("Protocol version mismatch (client v{protocol}, server v{PROTOCOL_VERSION})."),
            },
            &[],
        );
        return Ok(());
    }
    if let Some(expected) = &ctx.token {
        if !token_matches(given_token.trim(), expected) {
            let _ = write_frame(
                &mut stream,
                &NetEvent::Error { message: "Invalid or missing pairing token.".into() },
                &[],
            );
            eprintln!("[server] rejected unauthorized connection from {peer}");
            return Ok(());
        }
    }

    let info = ctx.snapshot.read().unwrap().clone();
    write_frame(&mut stream, &NetEvent::Welcome { info }, &[])?;
    let _ = stream.set_read_timeout(None);

    let mut reader = stream.try_clone()?;
    let mut writer = stream;

    loop {
        let Ok((req, _)) = read_frame::<NetRequest>(&mut reader) else {
            return Ok(());
        };
        match req {
            NetRequest::Ping => {
                write_frame(&mut writer, &NetEvent::Pong, &[])?;
            }
            NetRequest::Begin(options) => {
                let mut engine = ctx.engine.lock().unwrap();
                match engine.ensure_loaded() {
                    Ok(info) => {
                        ctx.snapshot.write().unwrap().model_info = info;
                    }
                    Err(e) => {
                        let _ = write_frame(&mut writer, &NetEvent::Error { message: format!("{e:#}") }, &[]);
                        // Drain remaining frames of this session from the client.
                        while let Ok((r, _)) = read_frame::<NetRequest>(&mut reader) {
                            if matches!(r, NetRequest::End | NetRequest::Cancel) {
                                break;
                            }
                        }
                        let _ = write_frame(
                            &mut writer,
                            &NetEvent::Done { input_seconds: 0.0, kept_seconds: 0.0, ms: 0, mode: "failed".into() },
                            &[],
                        );
                        continue;
                    }
                }

                let worker = engine.worker.as_ref().unwrap();
                worker.client.send(Request::Begin(options));

                let mut worker_dead = false;
                let mut client_broken = false;
                let worker_client = &worker.client;
                let worker_rx = &worker.rx;
                let stream_for_shutdown = writer.try_clone().ok();

                std::thread::scope(|s| {
                    let feeder = s.spawn(|| {
                        loop {
                            match read_frame::<NetRequest>(&mut reader) {
                                Ok((NetRequest::Audio, payload)) => {
                                    worker_client.send_audio(&bytes_to_pcm(&payload));
                                }
                                Ok((NetRequest::End, _)) => {
                                    worker_client.send(Request::End);
                                    return true;
                                }
                                Ok((NetRequest::Cancel, _)) => {
                                    worker_client.send(Request::Cancel);
                                    return true;
                                }
                                Ok((NetRequest::Ping, _)) => {}
                                Ok(_) => {}
                                Err(_) => {
                                    // Client disconnected mid-dictation: cancel so the worker stays healthy.
                                    worker_client.send(Request::Cancel);
                                    return false;
                                }
                            }
                        }
                    });

                    loop {
                        match worker_rx.recv() {
                            Ok(WorkerMsg::Event(Event::Piece { text, language })) => {
                                if write_frame(&mut writer, &NetEvent::Piece { text, language }, &[]).is_err() {
                                    client_broken = true;
                                    if let Some(st) = &stream_for_shutdown {
                                        let _ = st.shutdown(Shutdown::Both);
                                    }
                                }
                            }
                            Ok(WorkerMsg::Event(Event::Done { input_seconds, kept_seconds, ms, mode })) => {
                                eprintln!(
                                    "[server] {peer}: {input_seconds:.1}s audio, {kept_seconds:.1}s speech, {ms} ms, {mode}"
                                );
                                if !client_broken
                                    && write_frame(
                                        &mut writer,
                                        &NetEvent::Done { input_seconds, kept_seconds, ms, mode },
                                        &[],
                                    )
                                    .is_err()
                                {
                                    client_broken = true;
                                    if let Some(st) = &stream_for_shutdown {
                                        let _ = st.shutdown(Shutdown::Both);
                                    }
                                }
                                break;
                            }
                            Ok(WorkerMsg::Event(Event::Error { message })) => {
                                let _ = write_frame(&mut writer, &NetEvent::Error { message }, &[]);
                            }
                            Ok(WorkerMsg::Event(_)) => {}
                            Ok(WorkerMsg::Exited) | Err(_) => {
                                worker_dead = true;
                                let _ = write_frame(
                                    &mut writer,
                                    &NetEvent::Error { message: "Speech engine crashed on server.".into() },
                                    &[],
                                );
                                if let Some(st) = &stream_for_shutdown {
                                    let _ = st.shutdown(Shutdown::Both);
                                }
                                break;
                            }
                        }
                    }

                    let feeder_ok = feeder.join().unwrap_or(false);
                    if !feeder_ok {
                        client_broken = true;
                    }
                });

                if worker_dead {
                    engine.worker = None;
                    return Ok(());
                }
                if client_broken {
                    return Ok(());
                }
            }
            NetRequest::Hello { .. } | NetRequest::Audio | NetRequest::End | NetRequest::Cancel => {}
        }
    }
}

/// Built-in healthcheck for Podman/Docker containers (`speakerss healthcheck`).
pub fn healthcheck() -> Result<()> {
    let port: u16 = std::env::var("SPEAKERSS_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SERVER_PORT);
    let token = std::env::var("SPEAKERSS_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let cfg = Config::load();
            (!cfg.server_token.is_empty()).then_some(cfg.server_token)
        })
        .unwrap_or_default();
    let addr = format!("127.0.0.1:{port}");
    crate::remote::probe(&addr, &token, Duration::from_secs(3))?;
    Ok(())
}
