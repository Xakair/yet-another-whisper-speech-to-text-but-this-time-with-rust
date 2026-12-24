//! The settings window (`speakerss --settings`): hotkey, model, and options.
//! Every change is saved right away; the tray app picks it up automatically.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};

use crate::config::{self, Config, CustomWord, HotkeyMode, OutputMethod, ProcessingMode, Status};
use crate::models::{self, CATALOG, Download, DownloadState, Fit, Rating, Scan};
use crate::protocol::ServerInfo;
use crate::remote::{self, DiscoveredHost};

pub fn run() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("speakerss settings")
            .with_inner_size([560.0, 720.0])
            .with_min_inner_size([420.0, 400.0])
            .with_icon(egui::IconData { rgba: crate::icon::render(64, crate::icon::Palette::Brand), width: 64, height: 64 }),
        ..Default::default()
    };
    eframe::run_native("speakerss settings", options, Box::new(|cc| Ok(Box::new(Settings::new(&cc.egui_ctx)))))
        .map_err(|e| anyhow::anyhow!("{e}"))
}

enum TestState {
    Idle,
    Testing,
    Ok(ServerInfo),
    Err(String),
}

struct Settings {
    config: Config,
    saved: Config,
    scan: Scan,
    status: Option<Status>,
    status_checked: Instant,
    devices: Arc<Mutex<Option<Vec<models::DeviceInfo>>>>,
    ratings: Option<(HashMap<String, Rating>, Vec<String>)>,
    rated_language: String,
    downloads: HashMap<String, Arc<Download>>,
    mics: Vec<String>,
    capturing_hotkey: bool,
    words_text: String,
    show_all_models: bool,
    autostart: bool,
    message: String,
    show_token: bool,
    lan_scanning: Arc<Mutex<bool>>,
    lan_hosts: Arc<Mutex<Option<Vec<DiscoveredHost>>>>,
    remote_test: Arc<Mutex<TestState>>,
}

fn words_to_text(words: &[CustomWord]) -> String {
    words
        .iter()
        .map(|w| if w.aliases.is_empty() { w.term.clone() } else { format!("{}: {}", w.term, w.aliases.join(", ")) })
        .collect::<Vec<_>>()
        .join("\n")
}

fn text_to_words(text: &str) -> Vec<CustomWord> {
    text.lines()
        .filter_map(|line| {
            let (term, aliases) = match line.split_once(':') {
                Some((t, a)) => (t, a.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()),
                None => (line, Vec::new()),
            };
            let term = term.trim();
            (!term.is_empty()).then(|| CustomWord { term: term.to_string(), aliases })
        })
        .collect()
}

fn gb(bytes: u64) -> String {
    if bytes >= 1_000_000_000 { format!("{:.1} GB", bytes as f64 / 1e9) } else { format!("{} MB", bytes / 1_000_000) }
}

fn read_clipboard_text() -> Result<String, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| format!("Could not access clipboard: {e}"))?;
    clipboard.get_text().map_err(|_| "Clipboard does not contain text.".to_string())
}

fn write_clipboard_text(text: &str) -> Result<(), String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| format!("Could not access clipboard: {e}"))?;
    clipboard.set_text(text.to_string()).map_err(|e| format!("Could not copy to clipboard: {e}"))
}

fn looks_like_connection_link(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.contains("://") || lower.contains("?token=") || lower.contains(char::is_whitespace)
}

fn should_auto_split_on_edit(s: &str) -> bool {
    looks_like_connection_link(s)
        && config::parse_connection_link(s).is_some_and(|p| p.token.is_some())
}

/// "CommandOrControl+Shift+Space" -> "Ctrl + Shift + Space"
pub fn pretty_hotkey(spec: &str) -> String {
    spec.split('+')
        .map(|t| match t.trim().to_lowercase().as_str() {
            "commandorcontrol" | "cmdorctrl" | "control" | "ctrl" => "Ctrl".to_string(),
            "super" | "meta" | "command" | "cmd" => "Win".to_string(),
            "alt" | "option" => "Alt".to_string(),
            "shift" => "Shift".to_string(),
            _ => t.trim().to_string(),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

fn key_name(key: egui::Key) -> Option<String> {
    use egui::Key::*;
    let name = match key {
        Space => "Space",
        Enter => "Enter",
        Tab => "Tab",
        Backspace => "Backspace",
        Insert => "Insert",
        Delete => "Delete",
        Home => "Home",
        End => "End",
        PageUp => "PageUp",
        PageDown => "PageDown",
        ArrowUp => "ArrowUp",
        ArrowDown => "ArrowDown",
        ArrowLeft => "ArrowLeft",
        ArrowRight => "ArrowRight",
        Minus => "-",
        Equals => "=",
        Comma => ",",
        Period => ".",
        Semicolon => ";",
        Slash => "/",
        Backslash => "\\",
        Backtick => "`",
        OpenBracket => "[",
        CloseBracket => "]",
        Quote => "'",
        Escape => return None,
        other => {
            let n = other.name();
            // Letters, digits ("0".."9") and F-keys pass through as-is.
            if n.len() == 1 || (n.starts_with('F') && n[1..].parse::<u8>().is_ok()) {
                return Some(n.to_string());
            }
            return None;
        }
    };
    Some(name.to_string())
}

impl Settings {
    fn new(ctx: &egui::Context) -> Self {
        let config = Config::load();
        let scan = models::scan(&config);
        let devices = Arc::new(Mutex::new(None));
        {
            let devices = devices.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let list = crate::worker::discover_devices(Duration::from_secs(25));
                *devices.lock().unwrap() = Some(list);
                ctx.request_repaint();
            });
        }
        let words_text = words_to_text(&config.custom_words);
        Settings {
            saved: config.clone(),
            config,
            scan,
            status: Status::load(),
            status_checked: Instant::now(),
            devices,
            ratings: None,
            rated_language: String::new(),
            downloads: HashMap::new(),
            mics: crate::audio::input_device_names(),
            capturing_hotkey: false,
            words_text,
            show_all_models: false,
            autostart: config::autostart_enabled(),
            message: String::new(),
            show_token: false,
            lan_scanning: Arc::new(Mutex::new(false)),
            lan_hosts: Arc::new(Mutex::new(None)),
            remote_test: Arc::new(Mutex::new(TestState::Idle)),
        }
    }

    fn save_if_changed(&mut self) {
        if self.config != self.saved {
            match self.config.save() {
                Ok(()) => self.saved = self.config.clone(),
                Err(e) => self.message = format!("Could not save settings: {e}"),
            }
        }
    }

    fn refresh_ratings(&mut self) {
        let lang = self.config.language.clone();
        if self.ratings.is_some() && self.rated_language == lang {
            return;
        }
        if let Some(devices) = self.devices.lock().unwrap().as_ref() {
            self.ratings = Some(models::rate(devices, &lang));
            self.rated_language = lang;
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        if self.status_checked.elapsed() > Duration::from_secs(1) {
            self.status = Status::load();
            self.status_checked = Instant::now();
        }
        ui.horizontal(|ui| {
            ui.heading("speakerss");
            if let Some(s) = &self.status {
                ui.label(RichText::new(&s.state).weak());
            } else {
                ui.label(RichText::new("tray app not running").weak());
            }
        });
        if let Some(s) = &self.status {
            if !s.backend.is_empty() {
                ui.label(RichText::new(format!("{} on {}", s.model, s.backend)).small().weak());
            }
            if !s.hotkey_ok && !s.hotkey_error.is_empty() {
                ui.colored_label(Color32::from_rgb(220, 90, 80), &s.hotkey_error);
            }
            if !s.last_error.is_empty() {
                ui.label(RichText::new(format!("Last error: {}", s.last_error)).small().color(Color32::from_rgb(200, 120, 100)));
            }
        }
        if !self.message.is_empty() {
            ui.colored_label(Color32::from_rgb(220, 160, 80), &self.message);
        }
    }

    fn hotkey_section(&mut self, ui: &mut egui::Ui) {
        ui.strong("Hotkey");
        ui.horizontal(|ui| {
            let label = if self.capturing_hotkey {
                "Press a key combination… (Esc cancels)".to_string()
            } else {
                pretty_hotkey(&self.config.hotkey)
            };
            let button = ui.button(RichText::new(label).monospace());
            if button.clicked() {
                self.capturing_hotkey = !self.capturing_hotkey;
                // Otherwise Space/Enter would "click" the button instead of being captured.
                button.surrender_focus();
            }
            if !self.capturing_hotkey {
                ui.label(RichText::new("click to change").weak());
            }
        });
        if self.capturing_hotkey {
            let events = ui.input(|i| i.events.clone());
            for event in events {
                if let egui::Event::Key { key, pressed: true, modifiers, .. } = event {
                    if key == egui::Key::Escape {
                        self.capturing_hotkey = false;
                        break;
                    }
                    let Some(name) = key_name(key) else { continue };
                    let mut parts = Vec::new();
                    if modifiers.ctrl {
                        parts.push("Control");
                    }
                    if modifiers.alt {
                        parts.push("Alt");
                    }
                    if modifiers.shift {
                        parts.push("Shift");
                    }
                    let is_f_key = name.starts_with('F') && name.len() > 1;
                    if parts.is_empty() && !is_f_key {
                        self.message = "Use at least one of Ctrl, Alt or Shift (or an F-key) so normal typing isn't captured.".into();
                        continue;
                    }
                    parts.push(&name);
                    self.config.hotkey = parts.join("+");
                    self.capturing_hotkey = false;
                    self.message.clear();
                    break;
                }
            }
        }
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.config.hotkey_mode, HotkeyMode::Toggle, "Press to start, press again to stop");
            ui.radio_value(&mut self.config.hotkey_mode, HotkeyMode::Hold, "Hold to talk");
        });
    }

    fn writing_section(&mut self, ui: &mut egui::Ui) {
        ui.strong("Writing");
        ui.checkbox(&mut self.config.live, "Write while I speak");
        let streaming = if self.config.remote.mode == ProcessingMode::Remote {
            match &*self.remote_test.lock().unwrap() {
                TestState::Ok(info) => info.model_info.supports_streaming,
                _ => self.selected_catalog().is_some_and(|m| m.supports_streaming),
            }
        } else {
            self.selected_catalog().is_some_and(|m| m.supports_streaming)
        };
        let hint = if !self.config.live {
            "Text appears once you stop."
        } else if streaming {
            "This model streams: words appear as you say them."
        } else {
            "Text appears after each short pause. Models marked \"streams\" type word by word."
        };
        ui.label(RichText::new(hint).small().weak());
        if !self.config.live {
            ui.horizontal(|ui| {
                ui.label("Insert text by");
                let paste = !matches!(self.config.output, OutputMethod::Type);
                if ui.radio(paste, "pasting (fast, clipboard is restored)").clicked() {
                    self.config.output = OutputMethod::Paste;
                }
                if ui.radio(!paste, "typing").clicked() {
                    self.config.output = OutputMethod::Type;
                }
            });
        }
        ui.checkbox(&mut self.config.trailing_space, "Add a space after each dictation");
        ui.checkbox(&mut self.config.show_indicator, "Show a \"Listening\" indicator at the bottom of the screen");
    }

    fn start_remote_test(&mut self, ctx: &egui::Context) {
        let addr = self.config.remote.address.trim().to_string();
        if addr.is_empty() {
            return;
        }
        *self.remote_test.lock().unwrap() = TestState::Testing;
        let token = self.config.remote.token.clone();
        let slot = self.remote_test.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = match remote::probe(&addr, &token, Duration::from_secs(4)) {
                Ok(info) => TestState::Ok(info),
                Err(e) => TestState::Err(format!("{e:#}")),
            };
            *slot.lock().unwrap() = result;
            ctx.request_repaint();
        });
    }

    fn apply_connection_link(&mut self, raw: &str, ctx: &egui::Context) -> bool {
        let Some(parsed) = config::parse_connection_link(raw) else {
            return false;
        };
        let address_changed = self.config.remote.address != parsed.address;
        self.config.remote.mode = ProcessingMode::Remote;
        self.config.remote.address = parsed.address;
        if let Some(tok) = parsed.token {
            self.config.remote.token = tok;
        } else if address_changed {
            self.config.remote.token.clear();
        }
        self.message.clear();
        self.start_remote_test(ctx);
        true
    }

    fn processing_section(&mut self, ui: &mut egui::Ui) {
        ui.strong("Processing");
        let mut paste_link_clicked = false;
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.config.remote.mode, ProcessingMode::Local, "This device (local)");
            ui.radio_value(&mut self.config.remote.mode, ProcessingMode::Remote, "Remote server");
            if ui
                .small_button("Paste server link")
                .on_hover_text("Paste a speakerss://host:port?token=... link from your clipboard to connect in one step")
                .clicked()
            {
                paste_link_clicked = true;
            }
        });
        if paste_link_clicked {
            match read_clipboard_text() {
                Ok(text) => {
                    if !self.apply_connection_link(&text, ui.ctx()) {
                        self.message =
                            "Clipboard didn't contain a valid server link (expected speakerss://host:port?token=... or host:port).".into();
                    }
                }
                Err(e) => self.message = e,
            }
        }

        if self.config.remote.mode != ProcessingMode::Remote {
            return;
        }

        ui.add_space(4.0);
        let mut pending_link: Option<String> = None;
        let mut clipboard_err: Option<String> = None;
        egui::Grid::new("remote_server_grid").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
            ui.label("Server address");
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.config.remote.address)
                        .hint_text("192.168.1.50:47810 or speakerss://host:port?token=…")
                        .desired_width(300.0),
                );
                if resp.changed() && should_auto_split_on_edit(&self.config.remote.address) {
                    pending_link = Some(self.config.remote.address.clone());
                }
                if ui.small_button("Paste").clicked() {
                    match read_clipboard_text() {
                        Ok(text) => {
                            if looks_like_connection_link(&text) {
                                pending_link = Some(text);
                            } else {
                                self.config.remote.address = text.trim().to_string();
                            }
                        }
                        Err(e) => clipboard_err = Some(e),
                    }
                }
            });
            ui.end_row();

            ui.label("Pairing token");
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.config.remote.token)
                        .password(!self.show_token)
                        .hint_text("Paste token or full speakerss:// link")
                        .desired_width(240.0),
                );
                if resp.changed() && should_auto_split_on_edit(&self.config.remote.token) {
                    pending_link = Some(self.config.remote.token.clone());
                }
                if ui.small_button("Paste").clicked() {
                    match read_clipboard_text() {
                        Ok(text) => {
                            if looks_like_connection_link(&text) {
                                pending_link = Some(text);
                            } else {
                                self.config.remote.token = text.trim().to_string();
                            }
                        }
                        Err(e) => clipboard_err = Some(e),
                    }
                }
                let toggle = if self.show_token { "Hide" } else { "Show" };
                if ui.small_button(toggle).clicked() {
                    self.show_token = !self.show_token;
                }
            });
            ui.end_row();
        });
        if let Some(err) = clipboard_err {
            self.message = err;
        }
        if let Some(raw) = pending_link {
            let _ = self.apply_connection_link(&raw, ui.ctx());
        }

        ui.horizontal(|ui| {
            let scanning = *self.lan_scanning.lock().unwrap();
            if ui.add_enabled(!scanning, egui::Button::new("Scan LAN")).clicked() {
                *self.lan_scanning.lock().unwrap() = true;
                let scanning_flag = self.lan_scanning.clone();
                let hosts_slot = self.lan_hosts.clone();
                let ctx = ui.ctx().clone();
                std::thread::spawn(move || {
                    let found = remote::discover(Duration::from_millis(1500));
                    *hosts_slot.lock().unwrap() = Some(found);
                    *scanning_flag.lock().unwrap() = false;
                    ctx.request_repaint();
                });
            }
            if scanning {
                ui.spinner();
                ui.label(RichText::new("Scanning…").small().weak());
            }

            let testing = matches!(&*self.remote_test.lock().unwrap(), TestState::Testing);
            let has_addr = !self.config.remote.address.trim().is_empty();
            if ui.add_enabled(!testing && has_addr, egui::Button::new("Test connection")).clicked() {
                self.start_remote_test(ui.ctx());
            }
            if testing {
                ui.spinner();
            }

            if ui
                .add_enabled(has_addr, egui::Button::new("Copy link"))
                .on_hover_text("Copy a shareable speakerss:// link for another device")
                .clicked()
            {
                if let Some(link) =
                    config::format_connection_link(&self.config.remote.address, Some(&self.config.remote.token))
                {
                    match write_clipboard_text(&link) {
                        Ok(()) => self.message = "Copied server link to clipboard.".into(),
                        Err(e) => self.message = e,
                    }
                }
            }
        });

        match &*self.remote_test.lock().unwrap() {
            TestState::Ok(info) => {
                let compute = if info.model_info.device.is_empty() {
                    info.model_info.backend.clone()
                } else {
                    format!("{} · {}", info.model_info.backend, info.model_info.device)
                };
                let streams = if info.model_info.supports_streaming { " · streams" } else { "" };
                ui.colored_label(
                    Color32::from_rgb(110, 190, 110),
                    format!("Connected to {} · {} ({compute}{streams})", info.name, info.model_name),
                );
            }
            TestState::Err(err) => {
                ui.colored_label(Color32::from_rgb(220, 90, 80), err);
            }
            TestState::Idle | TestState::Testing => {}
        }

        let mut picked_addr: Option<String> = None;
        if let Some(hosts) = self.lan_hosts.lock().unwrap().as_ref() {
            if hosts.is_empty() {
                ui.label(
                    RichText::new("No servers answered on the LAN. Make sure the server is running and ports 47810/TCP + 47809/UDP are open.")
                        .small()
                        .weak(),
                );
            } else {
                for h in hosts {
                    ui.horizontal(|ui| {
                        let compute = if h.device.is_empty() {
                            h.backend.clone()
                        } else {
                            format!("{} · {}", h.backend, h.device)
                        };
                        ui.label(RichText::new(format!("{} ({}) · {} · {compute}", h.name, h.address, h.model)).small());
                        if ui.small_button("Use").clicked() {
                            picked_addr = Some(h.address.clone());
                        }
                    });
                }
            }
        }
        if let Some(addr) = picked_addr {
            self.config.remote.address = addr;
        }

        ui.add_space(4.0);
        ui.checkbox(
            &mut self.config.remote.fallback_to_local,
            "Fall back to local model if server is unreachable",
        );
        let fallback_hint = if self.config.remote.fallback_to_local {
            "When away from your server, dictation automatically uses your local model below."
        } else {
            "Always require the remote server; show an error if it can't be reached."
        };
        ui.label(RichText::new(fallback_hint).small().weak());

        // Language & translation options still apply to remote sessions.
        let remote_langs: Vec<String> = match &*self.remote_test.lock().unwrap() {
            TestState::Ok(info) => info.model_info.languages.clone(),
            _ => {
                let mut langs: Vec<String> = CATALOG.iter().flat_map(|m| m.languages.iter().cloned()).collect();
                langs.sort();
                langs.dedup();
                langs
            }
        };
        let remote_can_translate = match &*self.remote_test.lock().unwrap() {
            TestState::Ok(info) => info.model_info.supports_translation,
            _ => true,
        };
        ui.horizontal(|ui| {
            ui.label("Language");
            let label = if self.config.language == "auto" {
                "Detect automatically".to_string()
            } else {
                self.config.language.clone()
            };
            egui::ComboBox::from_id_salt("remote_lang").selected_text(label).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.config.language, "auto".to_string(), "Detect automatically");
                for l in &remote_langs {
                    ui.selectable_value(&mut self.config.language, l.clone(), l);
                }
            });
            if remote_can_translate {
                ui.checkbox(&mut self.config.translate_to_english, "Translate to English");
            }
        });
        ui.label(
            RichText::new("Tip: copy the `speakerss://…` link from your server logs and click \"Paste server link\" or paste it into either box above.")
                .small()
                .weak(),
        );
    }

    fn selected_catalog(&self) -> Option<&'static models::CatalogModel> {
        models::resolve(&self.config, &self.scan).and_then(|r| models::catalog_model(&r.id))
    }

    fn model_section(&mut self, ui: &mut egui::Ui) {
        let remote = self.config.remote.mode == ProcessingMode::Remote;
        if remote && !self.config.remote.fallback_to_local {
            egui::CollapsingHeader::new("Local models (unused while fallback is off)").default_open(false).show(ui, |ui| {
                self.local_model_controls(ui, true);
            });
            return;
        }
        ui.strong(if remote { "Local fallback model" } else { "Model" });
        self.local_model_controls(ui, remote);
    }

    fn local_model_controls(&mut self, ui: &mut egui::Ui, hide_language: bool) {
        let resolved = models::resolve(&self.config, &self.scan);
        let current = resolved.as_ref().map(|r| r.name.clone()).unwrap_or_else(|| "No model installed".into());
        let mut choices: Vec<(String, String)> = CATALOG
            .iter()
            .filter(|m| self.scan.installed.contains_key(&m.id))
            .map(|m| {
                let badge = if m.supports_streaming { "  · streams" } else { "" };
                (m.id.clone(), format!("{}{badge}  ({})", m.name, self.scan.installed[&m.id].source))
            })
            .collect();
        for c in &self.scan.custom {
            choices.push((format!("file:{}", c.path.display()), format!("{}  ({})", c.name, c.source)));
        }
        egui::ComboBox::from_id_salt("model").width(360.0).selected_text(current).show_ui(ui, |ui| {
            for (id, label) in &choices {
                let selected = resolved.as_ref().is_some_and(|r| &r.id == id);
                if ui.selectable_label(selected, label).clicked() {
                    self.config.model_id = Some(id.clone());
                }
            }
        });

        // Acceleration
        let devices = self.devices.lock().unwrap().clone();
        ui.horizontal(|ui| {
            ui.label("Run on");
            let label = match self.config.acceleration.as_str() {
                "auto" => "Automatic (GPU if possible)".to_string(),
                "cpu" => "CPU".to_string(),
                other => {
                    let name = other.trim_start_matches("gpu:");
                    devices
                        .as_ref()
                        .and_then(|d| d.iter().find(|d| d.name == name).map(|d| d.description.clone()))
                        .unwrap_or_else(|| name.to_string())
                }
            };
            egui::ComboBox::from_id_salt("accel").width(280.0).selected_text(label).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.config.acceleration, "auto".to_string(), "Automatic (GPU if possible)");
                ui.selectable_value(&mut self.config.acceleration, "cpu".to_string(), "CPU");
                for d in devices.iter().flatten().filter(|d| d.gpu) {
                    let text = format!("{} ({}, {})", d.description, d.kind, gb(d.memory_total));
                    ui.selectable_value(&mut self.config.acceleration, format!("gpu:{}", d.name), text);
                }
            });
            if devices.is_none() {
                ui.spinner();
            }
        });

        // Language (shown in Processing section when in Remote mode)
        if !hide_language {
            let languages: Vec<String> = self.selected_catalog().map(|m| m.languages.clone()).unwrap_or_default();
            ui.horizontal(|ui| {
                ui.label("Language");
                let label = if self.config.language == "auto" { "Detect automatically".to_string() } else { self.config.language.clone() };
                egui::ComboBox::from_id_salt("lang").selected_text(label).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.config.language, "auto".to_string(), "Detect automatically");
                    for l in &languages {
                        ui.selectable_value(&mut self.config.language, l.clone(), l);
                    }
                });
                if self.selected_catalog().is_some_and(|m| m.supports_translation) {
                    ui.checkbox(&mut self.config.translate_to_english, "Translate to English");
                }
            });
        }

        ui.add_space(4.0);
        egui::CollapsingHeader::new("Get more models").default_open(resolved.is_none() || std::env::var_os("SPEAKERSS_OPEN_MODELS").is_some()).show(ui, |ui| {
            self.catalog_list(ui);
        });
    }

    fn catalog_list(&mut self, ui: &mut egui::Ui) {
        self.refresh_ratings();
        let Some((ratings, picks)) = self.ratings.clone() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Checking this device's GPU and memory…");
            });
            return;
        };
        let lang = if self.config.language == "auto" { "en".to_string() } else { self.config.language.clone() };
        ui.label(RichText::new(format!("Rated for this device, for language \"{lang}\". Speed is per 30 s of audio; error is word error rate.")).small().weak());
        let mut order: Vec<&models::CatalogModel> = Vec::new();
        for id in &picks {
            if let Some(m) = models::catalog_model(id) {
                order.push(m);
            }
        }
        let mut rest: Vec<&models::CatalogModel> = CATALOG.iter().filter(|m| !picks.contains(&m.id)).collect();
        rest.sort_by(|a, b| {
            let (ra, rb) = (&ratings[&a.id], &ratings[&b.id]);
            let usable = |r: &Rating| r.speaks && matches!(r.fit, Fit::Fast | Fit::Good);
            usable(rb).cmp(&usable(ra)).then(ra.error.unwrap_or(99.0).total_cmp(&rb.error.unwrap_or(99.0)))
        });
        if !self.show_all_models {
            rest.retain(|m| {
                let r = &ratings[&m.id];
                (r.speaks && matches!(r.fit, Fit::Fast | Fit::Good)) || self.scan.installed.contains_key(&m.id)
            });
        }
        order.extend(rest);
        let mut use_model = None;
        let mut start = None;
        for (i, m) in order.iter().enumerate() {
            let r = &ratings[&m.id];
            ui.separator();
            ui.horizontal(|ui| {
                if i < picks.len() {
                    ui.label(RichText::new("Best for this device").small().color(Color32::from_rgb(230, 180, 70)));
                }
                ui.strong(&m.name);
                if m.supports_streaming {
                    ui.label(RichText::new("streams word by word").small().color(Color32::from_rgb(120, 180, 240)));
                }
            });
            let speed = r.seconds.map(|s| format!("{s:.1} s")).unwrap_or_else(|| "?".into());
            let error = r.error.map(|e| format!("{e:.1}% errors")).unwrap_or_else(|| "accuracy untested".into());
            let langs = if m.languages.len() > 3 { format!("{} languages", m.languages.len()) } else { m.languages.join(", ") };
            ui.label(
                RichText::new(format!(
                    "{} · {} · {} on {} ({}) · {} · {}",
                    gb(m.size),
                    m.description,
                    speed,
                    if r.on_gpu { "GPU" } else { "CPU" },
                    r.fit.label(),
                    error,
                    langs
                ))
                .small(),
            );
            ui.horizontal(|ui| {
                if self.scan.installed.contains_key(&m.id) {
                    let active = models::resolve(&self.config, &self.scan).is_some_and(|x| x.id == m.id);
                    if active {
                        ui.label(RichText::new("In use").color(Color32::from_rgb(110, 190, 110)));
                    } else if ui.button("Use").clicked() {
                        use_model = Some(m.id.clone());
                    }
                    let path = self.scan.installed[&m.id].path.clone();
                    if path.starts_with(config::models_dir()) && !active && ui.small_button("Delete").clicked() {
                        match models::remove(&path) {
                            Ok(()) => self.scan = models::scan(&self.config),
                            Err(e) => self.message = format!("{e:#}"),
                        }
                    }
                } else if let Some(job) = self.downloads.get(&m.id).cloned() {
                    let state = job.state.lock().unwrap().clone();
                    match state {
                        DownloadState::Downloading => {
                            let done = job.downloaded.load(Ordering::Relaxed) as f32 / job.size.max(1) as f32;
                            ui.add(egui::ProgressBar::new(done).desired_width(220.0).show_percentage());
                            if ui.small_button("Cancel").clicked() {
                                job.cancel.store(true, Ordering::Relaxed);
                            }
                            ui.ctx().request_repaint_after(Duration::from_millis(250));
                        }
                        DownloadState::Verifying => {
                            ui.spinner();
                            ui.label("Verifying…");
                        }
                        DownloadState::Done(_) => {
                            self.downloads.remove(&m.id);
                            self.scan = models::scan(&self.config);
                            if self.config.model_id.is_none() || !self.scan.installed.contains_key(self.config.model_id.as_deref().unwrap_or("")) {
                                use_model = Some(m.id.clone());
                            }
                        }
                        DownloadState::Failed(e) => {
                            ui.colored_label(Color32::from_rgb(220, 90, 80), e);
                            if ui.small_button("Retry").clicked() {
                                start = Some((*m).clone());
                            }
                        }
                    }
                } else if ui.button(format!("Download ({})", gb(m.size))).clicked() {
                    start = Some((*m).clone());
                }
            });
        }
        ui.separator();
        ui.checkbox(&mut self.show_all_models, "Show all models (including ones that won't run well here)");
        if let Some(id) = use_model {
            self.config.model_id = Some(id);
        }
        if let Some(m) = start {
            let ctx = ui.ctx().clone();
            let id = m.id.clone();
            let job = models::start_download(m, move || ctx.request_repaint());
            self.downloads.insert(id, job);
        }
    }

    fn input_section(&mut self, ui: &mut egui::Ui) {
        ui.strong("Microphone");
        let label = if self.config.microphone.is_empty() { "System default".to_string() } else { self.config.microphone.clone() };
        egui::ComboBox::from_id_salt("mic").width(360.0).selected_text(label).show_ui(ui, |ui| {
            ui.selectable_value(&mut self.config.microphone, String::new(), "System default");
            for m in &self.mics {
                ui.selectable_value(&mut self.config.microphone, m.clone(), m);
            }
        });
        ui.checkbox(&mut self.config.filter_silence, "Cut silence before transcribing (Silero VAD)");
    }

    fn text_section(&mut self, ui: &mut egui::Ui) {
        ui.strong("Text");
        ui.checkbox(&mut self.config.remove_filler_words, "Remove filler words (um, uh, …)");
        ui.label("Custom words, one per line. Optional spellings to replace after a colon:");
        ui.label(RichText::new("Kubernetes\nspeakerss: speakers s, speaker ss").small().monospace().weak());
        if ui
            .add(egui::TextEdit::multiline(&mut self.words_text).desired_rows(4).desired_width(f32::INFINITY))
            .changed()
        {
            self.config.custom_words = text_to_words(&self.words_text);
        }
    }

    fn general_section(&mut self, ui: &mut egui::Ui) {
        ui.strong("General");
        if ui.checkbox(&mut self.autostart, "Start with Windows").changed() {
            if let Err(e) = config::set_autostart(self.autostart) {
                self.message = format!("Could not change autostart: {e}");
                self.autostart = config::autostart_enabled();
            }
        }
        ui.horizontal(|ui| {
            ui.label("Free the model's memory after");
            let label = match self.config.unload_minutes {
                m if m < 0 => "never".to_string(),
                0 => "each dictation".to_string(),
                m => format!("{m} min idle"),
            };
            egui::ComboBox::from_id_salt("unload").selected_text(label).show_ui(ui, |ui| {
                for (v, l) in [(0, "each dictation"), (5, "5 min idle"), (15, "15 min idle"), (60, "60 min idle"), (-1, "never")] {
                    ui.selectable_value(&mut self.config.unload_minutes, v, l);
                }
            });
        });
        ui.horizontal(|ui| {
            if ui.button("Rescan models").clicked() {
                self.scan = models::scan(&self.config);
            }
            if ui.button("Open data folder").clicked() {
                let _ = std::process::Command::new("explorer").arg(config::data_dir()).spawn();
            }
        });
    }
}

impl eframe::App for Settings {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            self.header(ui);
            ui.separator();
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                self.hotkey_section(ui);
                ui.add_space(8.0);
                self.writing_section(ui);
                ui.add_space(8.0);
                self.processing_section(ui);
                ui.add_space(8.0);
                self.model_section(ui);
                ui.add_space(8.0);
                self.input_section(ui);
                ui.add_space(8.0);
                self.text_section(ui);
                ui.add_space(8.0);
                self.general_section(ui);
            });
        });
        self.save_if_changed();
        // Keep the status line fresh.
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }
}
