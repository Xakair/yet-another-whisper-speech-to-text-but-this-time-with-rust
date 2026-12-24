// No console window for the tray app (Windows release builds); CLI subcommands attach to the parent console.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
mod audio;
mod config;
#[cfg(windows)]
mod icon;
mod models;
#[cfg(windows)]
mod output;
#[cfg(windows)]
mod overlay;
mod protocol;
mod remote;
mod segmenter;
mod server;
#[cfg(windows)]
mod settings;
mod text;
mod worker;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--worker") => worker::run_worker(),
        Some("serve") => {
            attach_console();
            if args.iter().any(|a| a == "--help" || a == "-h") {
                print_serve_help();
                return;
            }
            match server::ServeOptions::from_args_and_env(&args[1..]).and_then(server::run) {
                Ok(()) => {}
                Err(e) => {
                    eprintln!("error: {e:#}");
                    std::process::exit(1);
                }
            }
        }
        Some("healthcheck") => {
            attach_console();
            if let Err(e) = server::healthcheck() {
                eprintln!("unhealthy: {e:#}");
                std::process::exit(1);
            }
        }
        Some("discover") => {
            attach_console();
            let hosts = remote::discover(std::time::Duration::from_millis(1500));
            if hosts.is_empty() {
                println!("No speakerss servers found on the LAN.");
            } else {
                for h in hosts {
                    let streaming = if h.streaming { " · streams" } else { "" };
                    let compute = if h.device.is_empty() {
                        h.backend
                    } else {
                        format!("{} ({})", h.backend, h.device)
                    };
                    println!("{}  {}  [{} · {}{}]", h.address, h.name, h.model, compute, streaming);
                }
            }
        }
        Some("connect") => {
            attach_console();
            if args.iter().any(|a| a == "--help" || a == "-h") {
                print_connect_help();
                return;
            }
            if let Err(e) = cli_connect(&args[1..]) {
                eprintln!("error: {e:#}");
                std::process::exit(1);
            }
        }
        Some(arg) if arg.to_ascii_lowercase().starts_with("speakerss://") => {
            attach_console();
            if let Err(e) = cli_connect(&args) {
                eprintln!("error: {e:#}");
                std::process::exit(1);
            }
        }
        Some("models") => {
            attach_console();
            let cfg = config::Config::load();
            let scan = models::scan(&cfg);
            for m in models::CATALOG.iter() {
                let installed = if scan.installed.contains_key(&m.id) { "[installed]" } else { "           " };
                let streaming = if m.supports_streaming { " (streams)" } else { "" };
                let size_mb = m.size / 1_000_000;
                println!("{installed}  {:52} {:>5} MB  {}{streaming}", m.id, size_mb, m.name);
            }
        }
        Some("transcribe") => {
            attach_console();
            if let Err(e) = cli_transcribe(&args[1..]) {
                eprintln!("error: {e:#}");
                std::process::exit(1);
            }
        }
        Some("download") => {
            attach_console();
            let id = args.get(1).cloned().unwrap_or_default();
            let Some(model) = models::catalog_model(&id) else {
                eprintln!("unknown model id; known ids:");
                for m in models::CATALOG.iter() {
                    eprintln!("  {}", m.id);
                }
                std::process::exit(1);
            };
            let job = models::Download { size: model.size, ..Default::default() };
            match models::download(model, &job) {
                Ok(p) => println!("saved {}", p.display()),
                Err(e) => {
                    eprintln!("error: {e:#}");
                    std::process::exit(1);
                }
            }
        }
        #[cfg(windows)]
        Some("--settings") => {
            use windows::core::w;
            if !single_instance(w!("Local\\speakerss-settings")) {
                return;
            }
            if let Err(e) = settings::run() {
                config::log(format!("settings window failed: {e:#}"));
            }
        }
        #[cfg(windows)]
        Some("--demo-indicator") => {
            // Plays the indicator with a simulated voice: 4 s listening, 3 s transcribing.
            unsafe {
                use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            let mut o = overlay::Overlay::new().expect("indicator window");
            o.set_state(overlay::Indicator::Listening);
            let start = std::time::Instant::now();
            while start.elapsed().as_secs_f32() < 7.6 {
                let t = start.elapsed().as_secs_f32();
                if t < 4.0 {
                    // Syllable-like bursts.
                    let level = (0.35 + 0.35 * (t * 9.0).sin().abs()) * (0.6 + 0.4 * (t * 1.7).sin());
                    o.set_level(if (t % 1.6) < 1.2 { level } else { 0.05 });
                } else if t < 7.0 {
                    o.set_state(overlay::Indicator::Working);
                } else {
                    o.set_state(overlay::Indicator::Hidden);
                }
                o.frame();
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        Some("--help") | Some("-h") => {
            attach_console();
            print_help();
        }
        _ => {
            #[cfg(windows)]
            {
                use windows::core::w;
                if !single_instance(w!("Local\\speakerss-tray")) {
                    // Already running: show its settings instead.
                    app::open_settings();
                    return;
                }
                if let Err(e) = app::run() {
                    config::log(format!("tray app failed: {e:#}"));
                }
            }
            #[cfg(not(windows))]
            {
                print_help();
            }
        }
    }
}

fn print_help() {
    #[cfg(windows)]
    {
        println!("speakerss            run in the system tray");
        println!("speakerss --settings open the settings window");
    }
    println!("speakerss serve [options]                               run the remote transcription server");
    println!("speakerss connect <speakerss://host:port?token=...>     configure and test a remote server");
    println!("speakerss discover                                      scan LAN for speakerss servers");
    println!("speakerss models                                        list available speech models");
    println!("speakerss download <catalog model id>                   download a speech model");
    println!("speakerss transcribe <file.wav> [--live] [--cpu] [--server <host:port>] [--token <tok>]");
    println!("speakerss healthcheck                                   verify local server is healthy");
}

fn print_serve_help() {
    println!("speakerss serve [options]");
    println!("  --host <addr>           Bind address (default: 0.0.0.0, env: SPEAKERSS_HOST)");
    println!("  --port <port>           TCP port (default: 47810, env: SPEAKERSS_PORT)");
    println!("  --public-host <host>    Host/IP printed in the Connect link (env: SPEAKERSS_PUBLIC_HOST)");
    println!("  --model <id>            Catalog model id or file:<path> (env: SPEAKERSS_MODEL)");
    println!("  --token <token>         Pairing token, or 'none' to disable auth (env: SPEAKERSS_TOKEN)");
    println!("  --name <name>           Display name shown to clients (env: SPEAKERSS_SERVER_NAME)");
    println!("  --cpu                   Force CPU inference");
    println!("  --acceleration <val>    auto | cpu | gpu:<name> (env: SPEAKERSS_ACCELERATION)");
    println!("  --no-discovery          Disable UDP LAN discovery responder");
}

fn print_connect_help() {
    println!("speakerss connect <link | host:port> [token] [--no-test]");
    println!("  Examples:");
    println!("    speakerss connect speakerss://100.108.181.68:47810?token=0d5e6496988debfc17f120cb");
    println!("    speakerss connect 100.108.181.68:47810 0d5e6496988debfc17f120cb");
    println!("  Options:");
    println!("    --no-test             Save without verifying connectivity first");
}

fn cli_connect(args: &[String]) -> anyhow::Result<()> {
    let mut skip_test = false;
    let mut positional: Vec<&str> = Vec::new();
    for a in args {
        match a.as_str() {
            "--no-test" | "--skip-test" => skip_test = true,
            other if other.starts_with("--") => anyhow::bail!("unknown flag '{other}'. Run `speakerss connect --help`."),
            other => positional.push(other),
        }
    }
    let raw = match positional.as_slice() {
        [one] => one.to_string(),
        [addr, tok] => format!("{addr} {tok}"),
        _ => anyhow::bail!("usage: speakerss connect <speakerss://host:port?token=...> [--no-test]"),
    };
    let parsed = config::parse_connection_link(&raw)
        .ok_or_else(|| anyhow::anyhow!("could not parse server link '{raw}'"))?;

    let mut cfg = config::Config::load();
    let address_changed = cfg.remote.address != parsed.address;
    let token = match parsed.token {
        Some(t) => t,
        None if address_changed => String::new(),
        None => cfg.remote.token.clone(),
    };

    if !skip_test {
        let info = remote::probe(&parsed.address, &token, std::time::Duration::from_secs(5))?;
        let compute = if info.model_info.device.is_empty() {
            info.model_info.backend
        } else {
            format!("{} · {}", info.model_info.backend, info.model_info.device)
        };
        let streams = if info.model_info.supports_streaming { " · streams" } else { "" };
        println!("Connected to {} ({}) · {} ({compute}{streams})", info.name, parsed.address, info.model_name);
    }

    cfg.remote.mode = config::ProcessingMode::Remote;
    cfg.remote.address = parsed.address.clone();
    cfg.remote.token = token;
    cfg.save()?;
    println!("Saved remote server {}. Running tray app will switch automatically.", parsed.address);
    Ok(())
}

#[cfg(windows)]
fn single_instance(name: windows::core::PCWSTR) -> bool {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    unsafe {
        let handle = CreateMutexW(None, true, name);
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        // Keep the mutex for the life of the process.
        std::mem::forget(handle);
        !exists
    }
}

#[cfg(windows)]
fn attach_console() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_console() {}

fn flag_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].as_str())
}

/// Transcribe a WAV through the same worker (or remote server) pipeline the tray app uses.
fn cli_transcribe(args: &[String]) -> anyhow::Result<()> {
    use protocol::{Event, Request, SessionOptions};
    use std::sync::mpsc;

    let mut path: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--server" | "--token" => i += 2,
            a if a.starts_with("--") => i += 1,
            a => {
                path = Some(a);
                i += 1;
            }
        }
    }
    let path = path.ok_or_else(|| {
        anyhow::anyhow!("usage: speakerss transcribe <file.wav> [--live] [--cpu] [--server <host:port>] [--token <tok>]")
    })?;
    let live = args.iter().any(|a| a == "--live");
    let force_local = args.iter().any(|a| a == "--local");
    let cfg = config::Config::load();
    let pcm = audio::read_wav(std::path::Path::new(path))?;

    let server_addr = flag_value(args, "--server")
        .map(str::to_string)
        .or_else(|| {
            (!force_local && cfg.remote.mode == config::ProcessingMode::Remote && !cfg.remote.address.is_empty())
                .then(|| cfg.remote.address.clone())
        });

    if let Some(addr) = server_addr {
        let token = flag_value(args, "--token")
            .map(str::to_string)
            .unwrap_or_else(|| cfg.remote.token.clone());
        let (tx, rx) = mpsc::channel();
        let client = remote::RemoteClient::connect(
            addr,
            token,
            std::time::Duration::from_secs(5),
            move |m| {
                let _ = tx.send(m);
            },
        );
        let server_info = loop {
            match rx.recv()? {
                remote::RemoteMsg::Connected(info) => break info,
                remote::RemoteMsg::ConnectFailed(e) => anyhow::bail!(e),
                remote::RemoteMsg::Disconnected => anyhow::bail!("disconnected from server"),
                _ => {}
            }
        };
        let info = &server_info.model_info;
        eprintln!(
            "{} on {} ({} {}, streaming: {})",
            server_info.model_name, server_info.name, info.backend, info.device, info.supports_streaming
        );
        let language = if info.languages.len() == 1 {
            Some(info.languages[0].clone())
        } else {
            text::native_language(&info.languages, &cfg.language)
        };
        client.send(Request::Begin(SessionOptions {
            live,
            filter_silence: cfg.filter_silence,
            language,
            translate: cfg.translate_to_english,
            vocabulary: vec![],
        }));
        let started = std::time::Instant::now();
        let client = std::sync::Arc::new(client);
        let feeder = client.clone();
        std::thread::spawn(move || {
            for chunk in pcm.chunks(1600) {
                feeder.send_audio(chunk);
                if live {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            feeder.send(Request::End);
        });
        loop {
            match rx.recv()? {
                remote::RemoteMsg::Event(Event::Piece { text, .. }) => {
                    println!("[{:>6} ms] {text}", started.elapsed().as_millis())
                }
                remote::RemoteMsg::Event(Event::Done { input_seconds, kept_seconds, ms, mode }) => {
                    eprintln!("done: {input_seconds:.1}s audio, {kept_seconds:.1}s speech, {ms} ms on server, {mode}");
                    return Ok(());
                }
                remote::RemoteMsg::Event(Event::Error { message }) => eprintln!("error: {message}"),
                remote::RemoteMsg::Disconnected => anyhow::bail!("server disconnected"),
                _ => {}
            }
        }
    }

    let scan = models::scan(&cfg);
    let model = models::resolve(&cfg, &scan).ok_or_else(|| anyhow::anyhow!("no model installed"))?;
    let vad = models::ensure_vad(&scan);
    let (tx, rx) = mpsc::channel();
    let worker = worker::WorkerClient::spawn(move |m| {
        let _ = tx.send(m);
    })?;
    let acceleration = if args.iter().any(|a| a == "--cpu") { "cpu".to_string() } else { cfg.acceleration.clone() };
    let started = std::time::Instant::now();
    worker.send(Request::Load {
        path: model.path.display().to_string(),
        acceleration,
        vad_path: vad.map(|p| p.display().to_string()),
    });
    let info = loop {
        match rx.recv()? {
            worker::WorkerMsg::Event(Event::Loaded { info }) => break info,
            worker::WorkerMsg::Event(Event::Error { message }) => anyhow::bail!(message),
            worker::WorkerMsg::Exited => anyhow::bail!("worker exited"),
            _ => {}
        }
    };
    eprintln!(
        "{} on {} {} (streaming: {}, load {} ms)",
        model.name,
        info.backend,
        info.device,
        info.supports_streaming,
        started.elapsed().as_millis()
    );
    let language = if info.languages.len() == 1 {
        Some(info.languages[0].clone())
    } else {
        text::native_language(&info.languages, &cfg.language)
    };
    worker.send(Request::Begin(SessionOptions {
        live,
        filter_silence: cfg.filter_silence,
        language,
        translate: cfg.translate_to_english,
        vocabulary: vec![],
    }));
    // Feed in real time-sized chunks (100 ms) so live mode behaves like a microphone.
    let started = std::time::Instant::now();
    let worker = std::sync::Arc::new(worker);
    let feeder = worker.clone();
    std::thread::spawn(move || {
        for chunk in pcm.chunks(1600) {
            feeder.send_audio(chunk);
            if live {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        feeder.send(Request::End);
    });
    loop {
        match rx.recv()? {
            worker::WorkerMsg::Event(Event::Piece { text, .. }) => {
                println!("[{:>6} ms] {text}", started.elapsed().as_millis())
            }
            worker::WorkerMsg::Event(Event::Done { input_seconds, kept_seconds, ms, mode }) => {
                eprintln!("done: {input_seconds:.1}s audio, {kept_seconds:.1}s speech, {ms} ms in worker, {mode}");
                return Ok(());
            }
            worker::WorkerMsg::Event(Event::Error { message }) => eprintln!("error: {message}"),
            worker::WorkerMsg::Exited => anyhow::bail!("worker exited"),
            _ => {}
        }
    }
}
