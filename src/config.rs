//! Persistent settings (`%APPDATA%\speakerss\config.json`) and well-known paths.
//!
//! The file format is compatible with the old Electron version: unknown keys are
//! kept as they are, so switching back and forth loses nothing.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_SERVER_PORT: u16 = 47810;
pub const DISCOVERY_PORT: u16 = 47809;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// Catalog id, or `file:<absolute path>` for a custom GGUF. `None` = best installed.
    pub model_id: Option<String>,
    /// "auto" | "cpu" | "gpu:<device name>"
    pub acceleration: String,
    /// "auto" or a language code such as "en".
    pub language: String,
    pub translate_to_english: bool,
    pub filter_silence: bool,
    pub remove_filler_words: bool,
    pub custom_words: Vec<CustomWord>,
    /// Minutes of inactivity before the model is unloaded. 0 = right after use, -1 = never.
    pub unload_minutes: i64,
    pub extra_model_dirs: Vec<String>,
    /// e.g. "CommandOrControl+Shift+Space".
    pub hotkey: String,
    pub hotkey_mode: HotkeyMode,
    /// Type text while you are still talking.
    pub live: bool,
    /// How finished (non-live) text gets into the focused app.
    pub output: OutputMethod,
    /// Add a space after each dictation so the next one doesn't stick to it.
    pub trailing_space: bool,
    /// Show the "Listening" pill at the bottom of the screen.
    pub show_indicator: bool,
    /// Input device name; empty = system default.
    pub microphone: String,
    /// Remote server processing settings (used by the desktop app / CLI).
    pub remote: RemoteConfig,
    /// Pairing token used when running `speakerss serve`.
    pub server_token: String,
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ProcessingMode {
    #[default]
    Local,
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RemoteConfig {
    pub mode: ProcessingMode,
    /// Server host or `host:port` (optional `http://` or `tcp://` prefix is accepted).
    pub address: String,
    /// Pairing token configured on the server.
    pub token: String,
    /// Fall back to local transcription if the server is unreachable.
    pub fallback_to_local: bool,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        RemoteConfig {
            mode: ProcessingMode::Local,
            address: String::new(),
            token: String::new(),
            fallback_to_local: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HotkeyMode {
    /// Press once to start, again to stop.
    Toggle,
    /// Record while the keys are held down.
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutputMethod {
    /// Clipboard + Ctrl+V, then the clipboard is restored.
    Paste,
    /// Simulated keystrokes.
    Type,
    /// Unknown values from the old app ("clipboard", "none") fall back to paste.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CustomWord {
    pub term: String,
    pub aliases: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            model_id: None,
            acceleration: "auto".into(),
            language: "auto".into(),
            translate_to_english: false,
            filter_silence: true,
            remove_filler_words: true,
            custom_words: Vec::new(),
            unload_minutes: 15,
            extra_model_dirs: Vec::new(),
            hotkey: "CommandOrControl+Shift+Space".into(),
            hotkey_mode: HotkeyMode::Toggle,
            live: true,
            output: OutputMethod::Paste,
            trailing_space: true,
            show_indicator: true,
            microphone: String::new(),
            remote: RemoteConfig::default(),
            server_token: String::new(),
            other: serde_json::Map::new(),
        }
    }
}

/// Normalize a user-entered server address into `host:port`.
/// Accepts `192.168.1.50`, `192.168.1.50:47810`, `http://server:47810/`, `[::1]:47810`, etc.
pub fn normalize_server_address(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    for prefix in ["http://", "https://", "tcp://", "speakerss://"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
            break;
        }
    }
    if let Some((before_slash, _)) = s.split_once('/') {
        s = before_slash;
    }
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // IPv6 literal like `[::1]` or `[::1]:47810`
    if s.starts_with('[') {
        if s.contains("]:") {
            return Some(s.to_string());
        }
        return Some(format!("{s}:{DEFAULT_SERVER_PORT}"));
    }
    // Plain host:port (single colon)
    if let Some((host, port)) = s.rsplit_once(':') {
        if !host.contains(':') && port.parse::<u16>().is_ok() {
            return Some(format!("{host}:{port}"));
        }
        // Bare IPv6 without brackets
        return Some(format!("[{s}]:{DEFAULT_SERVER_PORT}"));
    }
    Some(format!("{s}:{DEFAULT_SERVER_PORT}"))
}

/// Generate a URL-safe random pairing token (24 hex chars = 96 bits of entropy).
pub fn generate_token() -> String {
    let mut hasher = Sha256::new();
    #[cfg(unix)]
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let mut buf = [0u8; 32];
        if f.read_exact(&mut buf).is_ok() {
            hasher.update(buf);
        }
    }
    for i in 0..4u64 {
        let state = RandomState::new();
        let mut h = state.build_hasher();
        h.write_u64(i);
        hasher.update(h.finish().to_le_bytes());
    }
    if let Ok(d) = SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.update(d.as_nanos().to_le_bytes());
    }
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    digest[..12].iter().map(|b| format!("{b:02x}")).collect()
}

pub fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "speakerss-server".to_string())
}

pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SPEAKERSS_HOME") {
        return PathBuf::from(dir);
    }
    #[cfg(windows)]
    {
        let appdata = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join("AppData").join("Roaming"));
        appdata.join("speakerss")
    }
    #[cfg(target_os = "macos")]
    {
        home().join("Library").join("Application Support").join("speakerss")
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".local").join("share"));
        base.join("speakerss")
    }
}

pub fn models_dir() -> PathBuf {
    data_dir().join("models")
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

/// Written by the tray app so the settings window can show live status.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn status_path() -> PathBuf {
    data_dir().join("status.json")
}

pub fn log_path() -> PathBuf {
    data_dir().join("speakerss.log")
}

/// Folders where other apps keep transcribe.cpp GGUF models. Used in place, never copied.
pub fn known_model_dirs() -> Vec<(&'static str, PathBuf)> {
    let home = home();
    let hf = std::env::var_os("HF_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cache").join("huggingface"));
    let mut dirs = vec![
        ("T3 Code", home.join(".t3").join("userdata").join("speech").join("models")),
        ("Hugging Face cache", hf.join("hub")),
    ];
    #[cfg(windows)]
    dirs.push(("Handy", home.join("AppData").join("Roaming").join("com.pais.handy").join("models")));
    #[cfg(target_os = "macos")]
    dirs.push(("Handy", home.join("Library").join("Application Support").join("com.pais.handy").join("models")));
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        dirs.push(("Handy", home.join(".local").join("share").join("com.pais.handy").join("models")));
        dirs.push(("Handy", home.join(".config").join("com.pais.handy").join("models")));
    }
    dirs
}

impl Config {
    pub fn load() -> Config {
        std::fs::read_to_string(config_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        std::fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap())?;
        std::fs::rename(&tmp, &path)
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Shared status the tray process publishes for the settings window.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    pub hotkey_ok: bool,
    pub hotkey_error: String,
    pub model: String,
    pub backend: String,
    pub state: String,
    pub last_error: String,
    pub last_text: String,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Status {
    pub fn load() -> Option<Status> {
        std::fs::read_to_string(status_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    }
    pub fn save(&self) {
        let path = status_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

// ---------- start with Windows ----------
#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
pub fn autostart_enabled() -> bool {
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    hkcu.open_subkey(RUN_KEY)
        .and_then(|k| k.get_value::<String, _>("speakerss"))
        .is_ok()
}

#[cfg(windows)]
pub fn set_autostart(enabled: bool) -> std::io::Result<()> {
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    let (key, _) = hkcu.create_subkey(RUN_KEY)?;
    if enabled {
        let exe = std::env::current_exe()?;
        key.set_value("speakerss", &format!("\"{}\"", exe.display()))
    } else {
        match key.delete_value("speakerss") {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// Tiny append-only log so problems in a tray-only app are diagnosable.
pub fn log(message: impl AsRef<str>) {
    use std::io::Write;
    let line = format!(
        "[{}] {}\n",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        message.as_ref()
    );
    eprint!("{line}");
    let path = log_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    if std::fs::metadata(&path).map(|m| m.len() > 1 << 20).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_server_addresses() {
        assert_eq!(normalize_server_address("192.168.1.50").as_deref(), Some("192.168.1.50:47810"));
        assert_eq!(normalize_server_address("192.168.1.50:9999").as_deref(), Some("192.168.1.50:9999"));
        assert_eq!(normalize_server_address("http://my-server:47810/").as_deref(), Some("my-server:47810"));
        assert_eq!(normalize_server_address("tcp://server.local").as_deref(), Some("server.local:47810"));
        assert_eq!(normalize_server_address("[::1]").as_deref(), Some("[::1]:47810"));
        assert_eq!(normalize_server_address("[::1]:5000").as_deref(), Some("[::1]:5000"));
        assert_eq!(normalize_server_address("   "), None);
    }

    #[test]
    fn generates_distinct_tokens() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 24);
        assert_ne!(a, b);
    }
}
