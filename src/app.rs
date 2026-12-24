//! The tray app: tray icon, global hotkey, microphone, and the controller that
//! drives the inference worker and writes text into the focused app.

use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT, TranslateMessage,
};

use crate::config::{self, Config, HotkeyMode, OutputMethod, ProcessingMode, Status};
use crate::models::{self, Scan};
use crate::protocol::{Event, ModelInfo, Request, SessionOptions};
use crate::remote::{RemoteClient, RemoteMsg};
use crate::text::{self, TextCorrector};
use crate::worker::{WorkerClient, WorkerMsg};
use crate::overlay::{Indicator, Overlay};
use crate::{audio, output};

// ---------------------------------------------------------------------
// Icons (drawn in code, no asset files)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    Idle,
    Recording,
    Processing,
    Error,
}

fn icon_for(state: TrayState) -> Icon {
    use crate::icon::{Palette, render};
    let palette = match state {
        TrayState::Idle => Palette::Brand,
        TrayState::Recording => Palette::Recording,
        TrayState::Processing => Palette::Working,
        TrayState::Error => Palette::Error,
    };
    Icon::from_rgba(render(32, palette), 32, 32).expect("valid icon")
}

// ---------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------

enum Msg {
    Hotkey(HotKeyState),
    HotkeyRegistered(Result<(), String>),
    OpenSettings,
    Quit,
    Audio(Vec<f32>),
    Worker(u64, WorkerMsg),
    Remote(u64, RemoteMsg),
    VadReady,
}

enum UiCmd {
    State(TrayState, String),
    Indicator(Indicator),
    Level(f32),
    RegisterHotkey(String),
    Quit,
}

pub fn open_settings() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--settings").spawn();
    }
}

// ---------------------------------------------------------------------
// Main thread: tray + hotkey + Win32 message pump
// ---------------------------------------------------------------------

pub fn run() -> anyhow::Result<()> {
    unsafe {
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let config = Config::load();
    let mut overlay = Overlay::new().ok();
    let (tx, rx) = mpsc::channel::<Msg>();
    let (ui_tx, ui_rx) = mpsc::channel::<UiCmd>();

    let status_item = MenuItem::new("speakerss — starting", false, None);
    let settings_item = MenuItem::new("Settings…", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append_items(&[&status_item, &PredefinedMenuItem::separator(), &settings_item, &quit_item])?;
    let tray = TrayIconBuilder::new()
        .with_icon(icon_for(TrayState::Idle))
        .with_tooltip("speakerss")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;

    let (settings_id, quit_id) = (settings_item.id().clone(), quit_item.id().clone());
    {
        let tx = std::sync::Mutex::new(tx.clone());
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
            let tx = tx.lock().unwrap();
            if e.id == settings_id {
                let _ = tx.send(Msg::OpenSettings);
            } else if e.id == quit_id {
                let _ = tx.send(Msg::Quit);
            }
        })));
    }
    {
        let tx = std::sync::Mutex::new(tx.clone());
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                let _ = tx.lock().unwrap().send(Msg::OpenSettings);
            }
        }));
    }
    let hotkeys = GlobalHotKeyManager::new()?;
    let mut current: Option<HotKey> = None;
    {
        let tx = std::sync::Mutex::new(tx.clone());
        GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
            let _ = tx.lock().unwrap().send(Msg::Hotkey(e.state()));
        }));
    }
    let register = |spec: &str, current: &mut Option<HotKey>| -> Result<(), String> {
        if let Some(old) = current.take() {
            let _ = hotkeys.unregister(old);
        }
        let hotkey = HotKey::from_str(spec).map_err(|e| format!("Invalid hotkey '{spec}': {e}"))?;
        hotkeys
            .register(hotkey)
            .map_err(|e| format!("{spec} could not be registered (another app may be using it): {e}"))?;
        *current = Some(hotkey);
        Ok(())
    };
    let first = register(&config.hotkey, &mut current);

    let controller_tx = tx.clone();
    let controller = std::thread::spawn(move || {
        Controller::new(controller_tx, ui_tx).run(rx, first);
    });

    // Pump Win32 messages (tray + hotkey windows live on this thread) and apply UI commands.
    loop {
        unsafe {
            // ~60 fps while the indicator animates, otherwise just idle polling.
            let wait = if overlay.as_ref().is_some_and(|o| o.animating()) { 15 } else { 50 };
            MsgWaitForMultipleObjects(None, false, wait, QS_ALLINPUT);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        while let Ok(cmd) = ui_rx.try_recv() {
            match cmd {
                UiCmd::State(state, text) => {
                    let _ = tray.set_icon(Some(icon_for(state)));
                    let tip: String = text.chars().take(120).collect();
                    let _ = tray.set_tooltip(Some(&tip));
                    status_item.set_text(tip);
                }
                UiCmd::Indicator(state) => {
                    if let Some(o) = overlay.as_mut() {
                        o.set_state(state);
                    }
                }
                UiCmd::Level(level) => {
                    if let Some(o) = overlay.as_mut() {
                        o.set_level(level);
                    }
                }
                UiCmd::RegisterHotkey(spec) => {
                    let result = register(&spec, &mut current);
                    let _ = tx.send(Msg::HotkeyRegistered(result));
                }
                UiCmd::Quit => {
                    drop(overlay);
                    drop(tray);
                    let _ = controller.join();
                    return Ok(());
                }
            }
        }
        if let Some(o) = overlay.as_mut() {
            o.frame();
        }
    }
}

// ---------------------------------------------------------------------
// Controller thread
// ---------------------------------------------------------------------

struct Dictation {
    audio: Vec<f32>,
    sent: usize,
    begun: bool,
    ended: bool,
    end_sent: bool,
    retried: bool,
    pieces: usize,
    live: bool,
}

enum Client {
    Local(WorkerClient),
    Remote(RemoteClient),
}

impl Client {
    fn send(&self, request: Request) {
        match self {
            Client::Local(c) => c.send(request),
            Client::Remote(c) => c.send(request),
        }
    }

    fn send_audio(&self, pcm: &[f32]) {
        match self {
            Client::Local(c) => c.send_audio(pcm),
            Client::Remote(c) => c.send_audio(pcm),
        }
    }

    fn is_alive(&self) -> bool {
        match self {
            Client::Local(c) => c.is_alive(),
            Client::Remote(c) => c.is_alive(),
        }
    }

    fn is_remote(&self) -> bool {
        matches!(self, Client::Remote(_))
    }
}

struct Worker {
    client: Client,
    generation: u64,
    key: String,
    info: Option<ModelInfo>,
    model_name: String,
    server_name: Option<String>,
}

struct Controller {
    tx: Sender<Msg>,
    ui: Sender<UiCmd>,
    config: Config,
    config_mtime: Option<SystemTime>,
    scan: Option<(Instant, Scan)>,
    worker: Option<Worker>,
    generation: u64,
    capture: Option<audio::Capture>,
    queue: VecDeque<Dictation>,
    cpu_fallback: bool,
    remote_fallback: bool,
    remote_retry_after: Option<Instant>,
    unload_at: Option<Instant>,
    status: Status,
    output: Sender<(String, bool)>,
    vad_downloading: bool,
    error_until: Option<Instant>,
    last_status: String,
    last_ui: Option<(TrayState, String)>,
    last_indicator: Indicator,
    level_peak: f32,
    level_sent: Instant,
}

impl Controller {
    fn new(tx: Sender<Msg>, ui: Sender<UiCmd>) -> Self {
        // Writing text can wait for keys to be released; keep it off this thread.
        let (out_tx, out_rx) = mpsc::channel::<(String, bool)>();
        std::thread::spawn(move || {
            for (text, paste) in out_rx {
                if paste { output::paste_text(&text) } else { output::type_text(&text) }
            }
        });
        Controller {
            tx,
            ui,
            config: Config::load(),
            config_mtime: config::modified(&config::config_path()),
            scan: None,
            worker: None,
            generation: 0,
            capture: None,
            queue: VecDeque::new(),
            cpu_fallback: false,
            remote_fallback: false,
            remote_retry_after: None,
            unload_at: None,
            status: Status::default(),
            output: out_tx,
            vad_downloading: false,
            error_until: None,
            last_status: String::new(),
            last_ui: None,
            last_indicator: Indicator::Hidden,
            level_peak: 0.0,
            level_sent: Instant::now(),
        }
    }

    fn run(mut self, rx: Receiver<Msg>, first_hotkey: Result<(), String>) {
        self.on_hotkey_registered(first_hotkey);
        if self.scan().vad_path.is_none() {
            self.download_vad();
        }
        // Preload so the first dictation starts instantly.
        if self.want_remote() {
            let _ = self.ensure_worker();
        } else if self.config.unload_minutes != 0 {
            if self.ensure_worker().is_err() {
                open_settings();
            }
        } else if models::resolve(&self.config.clone(), &self.scan().clone()).is_none() {
            open_settings();
        }
        self.refresh();
        loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(Msg::Quit) => {
                    self.capture = None;
                    self.worker = None;
                    let _ = self.ui.send(UiCmd::Quit);
                    return;
                }
                Ok(msg) => self.handle(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick();
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Hotkey(state) => {
                let recording = self.capture.is_some();
                match (self.config.hotkey_mode, state) {
                    (HotkeyMode::Toggle, HotKeyState::Pressed) if recording => self.stop(),
                    (HotkeyMode::Toggle, HotKeyState::Pressed) => self.start(),
                    (HotkeyMode::Hold, HotKeyState::Pressed) if !recording => self.start(),
                    (HotkeyMode::Hold, HotKeyState::Released) if recording => self.stop(),
                    _ => {}
                }
            }
            Msg::HotkeyRegistered(result) => self.on_hotkey_registered(result),
            Msg::OpenSettings => open_settings(),
            Msg::Quit => {}
            Msg::Audio(pcm) => {
                if let Some(d) = self.queue.back_mut().filter(|d| !d.ended) {
                    d.audio.extend_from_slice(&pcm);
                    self.pump();
                }
                // Mic level for the indicator, ~20 updates per second.
                self.level_peak = self.level_peak.max(rms_level(&pcm));
                if self.level_sent.elapsed() >= Duration::from_millis(30) && self.capture.is_some() {
                    let _ = self.ui.send(UiCmd::Level(self.level_peak));
                    self.level_peak = 0.0;
                    self.level_sent = Instant::now();
                }
                return;
            }
            Msg::Worker(generation, msg) => {
                if self.worker.as_ref().is_some_and(|w| w.generation == generation) {
                    self.on_worker(msg);
                }
            }
            Msg::Remote(generation, msg) => {
                if self.worker.as_ref().is_some_and(|w| w.generation == generation) {
                    self.on_remote(msg);
                }
            }
            Msg::VadReady => {
                self.vad_downloading = false;
                self.scan = None;
                // Reload so the worker picks up the VAD model when idle.
                if self.queue.is_empty() && self.worker.as_ref().is_some_and(|w| !w.client.is_remote()) {
                    self.worker = None;
                    let _ = self.ensure_worker();
                }
            }
        }
        self.refresh();
    }

    fn on_hotkey_registered(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.status.hotkey_ok = true;
                self.status.hotkey_error.clear();
            }
            Err(e) => {
                config::log(&e);
                self.status.hotkey_ok = false;
                self.status.hotkey_error = e;
            }
        }
    }

    fn scan(&mut self) -> &Scan {
        if self.scan.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(15)) {
            self.scan = Some((Instant::now(), models::scan(&self.config)));
        }
        &self.scan.as_ref().unwrap().1
    }

    fn download_vad(&mut self) {
        if self.vad_downloading {
            return;
        }
        self.vad_downloading = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let empty = Scan::default();
            if models::ensure_vad(&empty).is_some() {
                let _ = tx.send(Msg::VadReady);
            }
        });
    }

    fn acceleration(&self) -> String {
        if self.cpu_fallback { "cpu".into() } else { self.config.acceleration.clone() }
    }

    fn want_remote(&self) -> bool {
        self.config.remote.mode == ProcessingMode::Remote && !self.config.remote.address.trim().is_empty()
    }

    fn use_remote_now(&self) -> bool {
        self.want_remote()
            && !self.remote_fallback
            && self.remote_retry_after.is_none_or(|t| Instant::now() >= t)
    }

    /// Make sure a worker (remote server or local process) is running (or loading).
    fn ensure_worker(&mut self) -> Result<(), String> {
        if self.use_remote_now() {
            let addr = config::normalize_server_address(&self.config.remote.address)
                .ok_or_else(|| "Remote server address is empty. Set it in Settings.".to_string())?;
            let token = self.config.remote.token.clone();
            let key = format!("remote|{addr}|{token}");
            if self.worker.as_ref().is_some_and(|w| w.key == key && w.client.is_alive()) {
                return Ok(());
            }
            self.worker = None;
            self.generation += 1;
            let generation = self.generation;
            let tx = self.tx.clone();
            let client = RemoteClient::connect(
                addr.clone(),
                token,
                Duration::from_millis(2500),
                move |m| {
                    let _ = tx.send(Msg::Remote(generation, m));
                },
            );
            config::log(format!("connecting to remote server {addr}"));
            self.worker = Some(Worker {
                client: Client::Remote(client),
                generation,
                key,
                info: None,
                model_name: addr.clone(),
                server_name: Some(addr),
            });
            for d in &mut self.queue {
                d.begun = false;
                d.sent = 0;
                d.end_sent = false;
            }
            return Ok(());
        }
        if self.config.remote.mode == ProcessingMode::Remote
            && self.config.remote.address.trim().is_empty()
            && !self.config.remote.fallback_to_local
        {
            return Err("Remote server address is not configured. Set it in Settings.".into());
        }

        let scan = self.scan().clone();
        let Some(model) = models::resolve(&self.config, &scan) else {
            return Err("No speech model installed. Pick one in Settings.".into());
        };
        let acceleration = self.acceleration();
        let key = format!("local|{}|{}", model.path.display(), acceleration);
        if self.worker.as_ref().is_some_and(|w| w.key == key && w.client.is_alive()) {
            return Ok(());
        }
        self.worker = None;
        self.generation += 1;
        let generation = self.generation;
        let tx = self.tx.clone();
        let client = WorkerClient::spawn(move |m| {
            let _ = tx.send(Msg::Worker(generation, m));
        })
        .map_err(|e| format!("{e:#}"))?;
        client.send(Request::Load {
            path: model.path.display().to_string(),
            acceleration: acceleration.clone(),
            vad_path: scan.vad_path.as_ref().map(|p| p.display().to_string()),
        });
        config::log(format!("loading {} ({acceleration})", model.name));
        self.worker = Some(Worker {
            client: Client::Local(client),
            generation,
            key,
            info: None,
            model_name: model.name,
            server_name: None,
        });
        for d in &mut self.queue {
            d.begun = false;
            d.sent = 0;
            d.end_sent = false;
        }
        Ok(())
    }

    fn start(&mut self) {
        // After cooldown expires, try the remote server again on the next dictation.
        if self.remote_fallback && self.remote_retry_after.is_some_and(|t| Instant::now() >= t) {
            self.remote_fallback = false;
            self.remote_retry_after = None;
        }
        if let Err(e) = self.ensure_worker() {
            self.fail(e);
            open_settings();
            return;
        }
        let tx = self.tx.clone();
        match audio::start(&self.config.microphone, move |pcm| {
            let _ = tx.send(Msg::Audio(pcm.to_vec()));
        }) {
            Ok(capture) => {
                self.capture = Some(capture);
                self.unload_at = None;
                self.queue.push_back(Dictation {
                    audio: Vec::new(),
                    sent: 0,
                    begun: false,
                    ended: false,
                    end_sent: false,
                    retried: false,
                    pieces: 0,
                    live: self.config.live,
                });
                self.pump();
            }
            Err(e) => self.fail(format!("Microphone: {e:#}")),
        }
    }

    fn stop(&mut self) {
        self.capture = None;
        if let Some(d) = self.queue.back_mut() {
            d.ended = true;
        }
        self.pump();
    }

    /// Forward queued dictations to the worker, in order.
    fn pump(&mut self) {
        let Some(worker) = self.worker.as_ref() else { return };
        let Some(info) = worker.info.clone() else { return };
        let options = self.session_options(&info);
        let worker = self.worker.as_ref().unwrap();
        for d in self.queue.iter_mut() {
            if !d.begun {
                let mut o = options.clone();
                o.live = d.live;
                worker.client.send(Request::Begin(o));
                d.begun = true;
            }
            if d.sent < d.audio.len() {
                worker.client.send_audio(&d.audio[d.sent..]);
                d.sent = d.audio.len();
            }
            if d.ended && !d.end_sent {
                worker.client.send(Request::End);
                d.end_sent = true;
            }
            if !d.end_sent {
                break;
            }
        }
    }

    fn session_options(&self, info: &ModelInfo) -> SessionOptions {
        let language = if info.languages.len() == 1 {
            Some(info.languages[0].clone())
        } else {
            text::native_language(&info.languages, &self.config.language)
        };
        let dictionary = text::normalize_custom_words(&self.config.custom_words);
        SessionOptions {
            live: self.config.live,
            filter_silence: self.config.filter_silence,
            language,
            translate: self.config.translate_to_english,
            vocabulary: dictionary.iter().map(|d| d.term.clone()).collect(),
        }
    }

    fn on_remote(&mut self, msg: RemoteMsg) {
        match msg {
            RemoteMsg::Connected(server) => {
                let info = server.model_info;
                config::log(format!(
                    "connected to remote server {} ({} on {} {})",
                    server.name, server.model_name, info.backend, info.device
                ));
                self.remote_fallback = false;
                self.remote_retry_after = None;
                self.status.last_error.clear();
                if let Some(w) = self.worker.as_mut() {
                    w.model_name = server.model_name.clone();
                    w.server_name = Some(server.name.clone());
                    self.status.model = server.model_name;
                    self.status.backend = if info.device.is_empty() {
                        format!("Server {} · {}", server.name, info.backend)
                    } else {
                        format!("Server {} · {} · {}", server.name, info.backend, info.device)
                    };
                    w.info = Some(info);
                }
                self.pump();
            }
            RemoteMsg::ConnectFailed(err) => {
                config::log(format!("remote server unreachable: {err}"));
                self.worker = None;
                if self.config.remote.fallback_to_local {
                    self.remote_fallback = true;
                    self.remote_retry_after = Some(Instant::now() + Duration::from_secs(30));
                    config::log("falling back to local model");
                    if let Err(local_err) = self.ensure_worker() {
                        if !self.queue.is_empty() || self.capture.is_some() {
                            self.capture = None;
                            self.queue.clear();
                            self.fail(format!("Server unreachable ({err}); {local_err}"));
                        } else {
                            self.status.last_error = format!("Server unreachable: {err}");
                        }
                    }
                } else {
                    if !self.queue.is_empty() || self.capture.is_some() {
                        self.capture = None;
                        self.queue.clear();
                        self.fail(format!("Server unreachable: {err}"));
                    } else {
                        self.status.last_error = format!("Server unreachable: {err}");
                    }
                }
            }
            RemoteMsg::Event(ev) => self.on_worker(WorkerMsg::Event(ev)),
            RemoteMsg::Disconnected => {
                config::log("disconnected from remote server");
                self.worker = None;
                if self.queue.is_empty() {
                    return;
                }
                let can_retry = self.queue.front().is_some_and(|d| d.pieces == 0 && !d.retried);
                if can_retry && self.config.remote.fallback_to_local {
                    config::log("retrying dictation locally after server disconnect");
                    self.remote_fallback = true;
                    self.remote_retry_after = Some(Instant::now() + Duration::from_secs(30));
                    if let Some(d) = self.queue.front_mut() {
                        d.retried = true;
                    }
                    if let Err(e) = self.ensure_worker() {
                        self.fail(format!("Server disconnected; {e}"));
                    }
                } else {
                    let still_recording = self.capture.is_some();
                    self.queue.retain(|d| !d.ended);
                    self.fail("Lost connection to remote server.".into());
                    if still_recording {
                        let _ = self.ensure_worker();
                    }
                }
            }
        }
    }

    fn on_worker(&mut self, msg: WorkerMsg) {
        match msg {
            WorkerMsg::Event(Event::Loaded { info }) => {
                config::log(format!("loaded on {} ({})", info.backend, info.device));
                if let Some(w) = self.worker.as_mut() {
                    self.status.model = w.model_name.clone();
                    self.status.backend = if info.device.is_empty() { info.backend.clone() } else { format!("{} · {}", info.backend, info.device) };
                    w.info = Some(info);
                }
                self.pump();
            }
            WorkerMsg::Event(Event::Piece { text, language }) => self.on_piece(text, language),
            WorkerMsg::Event(Event::Done { input_seconds, kept_seconds, ms, mode }) => {
                config::log(format!("dictation done: {input_seconds:.1}s audio, {kept_seconds:.1}s speech, {ms} ms, {mode}"));
                if let Some(d) = self.queue.front() {
                    if !d.end_sent {
                        return; // a Done for a session we have not finished cannot happen
                    }
                }
                if let Some(d) = self.queue.pop_front() {
                    if d.live && d.pieces > 0 && self.config.trailing_space {
                        let _ = self.output.send((" ".into(), false));
                    }
                }
                if self.queue.is_empty() {
                    self.schedule_unload();
                }
            }
            WorkerMsg::Event(Event::Error { message }) => {
                config::log(format!("worker error: {message}"));
                let is_remote = self.worker.as_ref().is_some_and(|w| w.client.is_remote());
                let loading = self.worker.as_ref().is_some_and(|w| w.info.is_none());
                if !is_remote && loading && self.acceleration() != "cpu" {
                    config::log("GPU load failed; retrying on the CPU.");
                    self.cpu_fallback = true;
                    let _ = self.ensure_worker();
                } else if loading {
                    self.worker = None;
                    self.queue.clear();
                    self.capture = None;
                    self.fail(message);
                } else {
                    self.fail(message);
                }
            }
            WorkerMsg::Event(Event::Devices { .. }) => {}
            WorkerMsg::Exited => {
                config::log("speech worker exited");
                let on_gpu = self.acceleration() != "cpu";
                self.worker = None;
                let retry = self.queue.front().is_some_and(|d| d.pieces == 0 && !d.retried) && on_gpu;
                if retry {
                    config::log("retrying the dictation on the CPU");
                    self.cpu_fallback = true;
                    if let Some(d) = self.queue.front_mut() {
                        d.retried = true;
                    }
                    if let Err(e) = self.ensure_worker() {
                        self.fail(e);
                    }
                } else if !self.queue.is_empty() {
                    let still_recording = self.capture.is_some();
                    self.queue.retain(|d| !d.ended);
                    self.fail("The speech engine crashed.".into());
                    if still_recording {
                        let _ = self.ensure_worker();
                    }
                }
            }
        }
    }

    fn on_piece(&mut self, raw: String, language: Option<String>) {
        let Some(d) = self.queue.front_mut() else { return };
        let info = self.worker.as_ref().and_then(|w| w.info.clone()).unwrap_or_default();
        let dictionary = text::normalize_custom_words(&self.config.custom_words);
        let terms: Vec<String> = if info.supports_vocabulary { Vec::new() } else { dictionary.iter().map(|d| d.term.clone()).collect() };
        let mut text = TextCorrector::new(&terms, &dictionary).apply(&raw);
        let spoken = if self.config.translate_to_english && info.supports_translation {
            Some("en".to_string())
        } else if self.config.language != "auto" {
            Some(self.config.language.clone())
        } else if info.languages.len() == 1 {
            text::normalize_detected(&info.languages[0])
        } else {
            language.as_deref().and_then(text::normalize_detected)
        };
        if self.config.remove_filler_words {
            text = text::remove_filler_words(&text, spoken.as_deref());
        }
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        self.status.last_text = text.chars().take(200).collect();
        if d.live {
            let out = if d.pieces > 0 && !text.starts_with([',', '.', '!', '?', ';', ':']) { format!(" {text}") } else { text.to_string() };
            d.pieces += 1;
            let _ = self.output.send((out, false));
        } else {
            d.pieces += 1;
            let out = if self.config.trailing_space { format!("{text} ") } else { text.to_string() };
            let paste = !matches!(self.config.output, OutputMethod::Type);
            let _ = self.output.send((out, paste));
        }
    }

    fn schedule_unload(&mut self) {
        if self.worker.as_ref().is_some_and(|w| w.client.is_remote()) {
            // Keep remote connection warm briefly, then close cleanly when idle; reconnect is ~2 ms.
            self.unload_at = Some(Instant::now() + Duration::from_secs(120));
            return;
        }
        match self.config.unload_minutes {
            m if m < 0 => self.unload_at = None,
            0 => {
                self.worker = None;
                self.unload_at = None;
            }
            m => self.unload_at = Some(Instant::now() + Duration::from_secs(m as u64 * 60)),
        }
    }

    fn fail(&mut self, message: String) {
        config::log(format!("error: {message}"));
        self.status.last_error = message;
        self.error_until = Some(Instant::now() + Duration::from_secs(4));
    }

    fn tick(&mut self) {
        if self.unload_at.is_some_and(|t| Instant::now() >= t) && self.queue.is_empty() && self.capture.is_none() {
            config::log("unloading the model after inactivity");
            self.worker = None;
            self.unload_at = None;
            self.refresh();
        }
        if self.error_until.is_some_and(|t| Instant::now() >= t) {
            self.error_until = None;
            self.refresh();
        }
        let mtime = config::modified(&config::config_path());
        if mtime != self.config_mtime {
            self.config_mtime = mtime;
            self.reload_config();
        }
    }

    fn reload_config(&mut self) {
        let old = std::mem::replace(&mut self.config, Config::load());
        self.scan = None;
        if old.hotkey != self.config.hotkey {
            let _ = self.ui.send(UiCmd::RegisterHotkey(self.config.hotkey.clone()));
        }
        if old.acceleration != self.config.acceleration {
            self.cpu_fallback = false;
        }
        let remote_changed = old.remote != self.config.remote;
        if remote_changed {
            self.remote_fallback = false;
            self.remote_retry_after = None;
        }
        let model_changed = remote_changed
            || old.model_id != self.config.model_id
            || old.acceleration != self.config.acceleration
            || old.extra_model_dirs != self.config.extra_model_dirs;
        if model_changed && self.queue.is_empty() && self.capture.is_none() {
            self.worker = None;
            if self.want_remote() || self.config.unload_minutes != 0 {
                if let Err(e) = self.ensure_worker() {
                    self.fail(e);
                }
            }
        }
        if self.config.unload_minutes != old.unload_minutes && self.queue.is_empty() {
            self.schedule_unload();
        }
        self.refresh();
    }

    fn refresh(&mut self) {
        let (state, text) = if self.capture.is_some() {
            (TrayState::Recording, "Listening…".to_string())
        } else if !self.queue.is_empty() {
            (TrayState::Processing, "Transcribing…".to_string())
        } else if self.error_until.is_some() {
            (TrayState::Error, self.status.last_error.clone())
        } else if !self.status.hotkey_ok {
            (TrayState::Error, self.status.hotkey_error.clone())
        } else if let Some(w) = &self.worker {
            if let Some(server) = &w.server_name {
                if w.info.is_some() {
                    (TrayState::Idle, format!("Ready · {server} · {}", w.model_name))
                } else {
                    (TrayState::Idle, format!("Connecting to {server}…"))
                }
            } else if w.info.is_some() {
                let suffix = if self.remote_fallback { " (local fallback)" } else { "" };
                (TrayState::Idle, format!("Ready · {}{suffix}", w.model_name))
            } else {
                (TrayState::Idle, format!("Loading {}…", w.model_name))
            }
        } else if self.want_remote() {
            (TrayState::Idle, format!("Ready · Server ({})", self.config.remote.address.trim()))
        } else {
            (TrayState::Idle, "Ready (model loads on first use)".to_string())
        };
        if self.worker.as_ref().is_none_or(|w| w.info.is_none()) {
            self.status.backend.clear();
        }
        let tip = format!("speakerss — {text}");
        self.status.state = text;
        let snapshot = serde_json::to_string(&self.status).unwrap_or_default();
        if snapshot != self.last_status {
            self.status.save();
            self.last_status = snapshot;
        }
        let indicator = if !self.config.show_indicator {
            Indicator::Hidden
        } else if self.capture.is_some() {
            Indicator::Listening
        } else if !self.queue.is_empty() {
            Indicator::Working
        } else if self.error_until.is_some() {
            Indicator::Error(self.status.last_error.clone())
        } else {
            Indicator::Hidden
        };
        if indicator != self.last_indicator {
            self.last_indicator = indicator.clone();
            let _ = self.ui.send(UiCmd::Indicator(indicator));
        }
        if self.last_ui.as_ref() != Some(&(state, tip.clone())) {
            self.last_ui = Some((state, tip.clone()));
            let _ = self.ui.send(UiCmd::State(state, tip));
        }
    }
}

/// Loudness of a chunk mapped to 0..1 (-50 dBFS .. -10 dBFS).
fn rms_level(pcm: &[f32]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let rms = (pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32).sqrt();
    ((20.0 * rms.max(1e-6).log10() + 50.0) / 40.0).clamp(0.0, 1.0)
}
