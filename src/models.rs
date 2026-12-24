//! Model catalog, discovery of models already on disk, downloads and device-fit ratings.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::{self, Config};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogModel {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub filename: String,
    pub revision: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub recommended: bool,
    #[serde(default)]
    pub supports_streaming: bool,
    #[serde(default)]
    pub supports_translation: bool,
    #[serde(default)]
    pub benchmark: Option<Benchmark>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Benchmark {
    pub seconds_per30s: HashMap<String, Option<f64>>,
    pub accuracy: HashMap<String, Accuracy>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Accuracy {
    pub error_percent: Option<f64>,
    pub grade: Option<String>,
}

pub static CATALOG: LazyLock<Vec<CatalogModel>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../catalog.json")).expect("catalog.json is valid")
});

pub static SILERO_VAD: LazyLock<CatalogModel> = LazyLock::new(|| CatalogModel {
    id: "handy-computer/silero-vad-v6.2-gguf".into(),
    name: "Silero VAD".into(),
    description: String::new(),
    filename: "silero-vad-v6.2-F32.gguf".into(),
    revision: "97bbd75179f535e4708bccdf61e9278b8b60dfc7".into(),
    size: 1_241_056,
    sha256: "0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6".into(),
    languages: vec![],
    recommended: false,
    supports_streaming: false,
    supports_translation: false,
    benchmark: None,
});

pub fn catalog_model(id: &str) -> Option<&'static CatalogModel> {
    CATALOG.iter().find(|m| m.id == id)
}

#[derive(Debug, Clone)]
pub struct InstalledModel {
    pub path: PathBuf,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct CustomModel {
    pub path: PathBuf,
    pub name: String,
    pub source: String,
}

#[derive(Debug, Clone, Default)]
pub struct Scan {
    /// catalog id -> where it is
    pub installed: HashMap<String, InstalledModel>,
    pub custom: Vec<CustomModel>,
    pub vad_path: Option<PathBuf>,
}

const MAX_DEPTH: usize = 6;
const MAX_ENTRIES: usize = 20_000;

fn walk(root: &Path, visit: &mut dyn FnMut(&Path, u64, &str)) {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut seen = 0;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                return;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            // metadata() follows Hugging Face snapshot symlinks.
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if meta.is_dir() {
                if depth < MAX_DEPTH && name != "blobs" {
                    stack.push((path, depth + 1));
                }
            } else if meta.is_file() && name.to_lowercase().ends_with(".gguf") {
                visit(&path, meta.len(), &name);
            }
        }
    }
}

/// Finds catalog models (and custom GGUFs in your own folders) without copying anything.
pub fn scan(config: &Config) -> Scan {
    let by_file: HashMap<(String, u64), &CatalogModel> = CATALOG
        .iter()
        .chain(std::iter::once(&*SILERO_VAD))
        .map(|m| ((m.filename.clone(), m.size), m))
        .collect();
    let mut sources: Vec<(String, PathBuf, bool)> =
        vec![("speakerss".into(), config::models_dir(), true)];
    for (label, dir) in config::known_model_dirs() {
        sources.push((label.into(), dir, false));
    }
    for dir in &config.extra_model_dirs {
        sources.push(("Your folder".into(), PathBuf::from(dir), true));
    }
    let mut out = Scan::default();
    let mut custom_seen = std::collections::HashSet::new();
    for (label, dir, custom) in &sources {
        walk(dir, &mut |path, size, name| {
            match by_file.get(&(name.to_string(), size)) {
                Some(m) if m.id == SILERO_VAD.id => {
                    out.vad_path.get_or_insert_with(|| path.to_path_buf());
                }
                Some(m) => {
                    out.installed.entry(m.id.clone()).or_insert_with(|| InstalledModel {
                        path: path.to_path_buf(),
                        source: label.clone(),
                    });
                }
                None => {
                    let lower = name.to_lowercase();
                    if *custom && !lower.contains("silero") && !lower.contains("vad")
                        && custom_seen.insert(path.to_path_buf())
                    {
                        out.custom.push(CustomModel {
                            path: path.to_path_buf(),
                            name: name.trim_end_matches(".gguf").trim_end_matches(".GGUF").into(),
                            source: label.clone(),
                        });
                    }
                }
            }
        });
    }
    out
}

#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub id: String,
    pub path: PathBuf,
    pub name: String,
}

/// The model to use: the configured one if present, else the best installed one.
pub fn resolve(config: &Config, scan: &Scan) -> Option<ResolvedModel> {
    if let Some(id) = &config.model_id {
        if let Some(file) = id.strip_prefix("file:") {
            let path = PathBuf::from(file);
            if path.is_file() {
                let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                return Some(ResolvedModel { id: id.clone(), path, name });
            }
        } else if let Some(entry) = scan.installed.get(id) {
            let name = catalog_model(id).map(|m| m.name.clone()).unwrap_or_else(|| id.clone());
            return Some(ResolvedModel { id: id.clone(), path: entry.path.clone(), name });
        }
    }
    let pick = CATALOG
        .iter()
        .find(|m| m.recommended && scan.installed.contains_key(&m.id))
        .or_else(|| CATALOG.iter().find(|m| scan.installed.contains_key(&m.id)));
    if let Some(m) = pick {
        return Some(ResolvedModel {
            id: m.id.clone(),
            path: scan.installed[&m.id].path.clone(),
            name: m.name.clone(),
        });
    }
    scan.custom.first().map(|c| ResolvedModel {
        id: format!("file:{}", c.path.display()),
        path: c.path.clone(),
        name: c.name.clone(),
    })
}

// ---------- downloads ----------

#[derive(Debug, Default)]
pub struct Download {
    pub downloaded: AtomicU64,
    pub size: u64,
    pub cancel: AtomicBool,
    pub state: Mutex<DownloadState>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum DownloadState {
    #[default]
    Downloading,
    Verifying,
    Done(PathBuf),
    Failed(String),
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 4 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Resumable download from Hugging Face at the pinned revision, SHA-256 verified.
pub fn download(model: &CatalogModel, job: &Download) -> Result<PathBuf> {
    let dir = config::models_dir();
    std::fs::create_dir_all(&dir)?;
    let final_path = dir.join(&model.filename);
    let partial = dir.join(format!("{}.part", model.filename));
    let url = format!(
        "https://huggingface.co/{}/resolve/{}/{}",
        model.id, model.revision, model.filename
    );
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let mut last_error = None;
    for attempt in 1..=4 {
        let mut offset = std::fs::metadata(&partial).map(|m| m.len()).unwrap_or(0);
        if offset > model.size {
            let _ = std::fs::remove_file(&partial);
            offset = 0;
        }
        if offset == model.size {
            break;
        }
        let result = (|| -> Result<()> {
            let mut req = agent.get(&url).header("User-Agent", "speakerss");
            if offset > 0 {
                req = req.header("Range", format!("bytes={offset}-"));
            }
            let response = req.call()?;
            let status = response.status().as_u16();
            let resumed = offset > 0 && status == 206;
            if !resumed && status != 200 {
                bail!("HTTP {status}");
            }
            let start = if resumed { offset } else { 0 };
            job.downloaded.store(start, Ordering::Relaxed);
            let mut out = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(resumed)
                .truncate(!resumed)
                .open(&partial)?;
            let mut body = response.into_body().into_reader();
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                if job.cancel.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                let n = body.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
                job.downloaded.fetch_add(n as u64, Ordering::Relaxed);
            }
            Ok(())
        })();
        match result {
            Ok(()) => {}
            Err(e) if job.cancel.load(Ordering::Relaxed) => return Err(e.context("Download cancelled")),
            Err(e) => {
                last_error = Some(e);
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(1500 * attempt));
                }
            }
        }
    }
    let size = std::fs::metadata(&partial).map(|m| m.len()).unwrap_or(0);
    if size != model.size {
        return Err(last_error.unwrap_or_else(|| anyhow!("download incomplete")));
    }
    *job.state.lock().unwrap() = DownloadState::Verifying;
    if sha256_file(&partial)? != model.sha256 {
        let _ = std::fs::remove_file(&partial);
        bail!("Downloaded file failed SHA-256 verification.");
    }
    std::fs::rename(&partial, &final_path).context("moving the finished download")?;
    Ok(final_path)
}

/// Start a download on a background thread; `on_change` is called on progress milestones.
pub fn start_download(model: CatalogModel, on_done: impl Fn() + Send + 'static) -> Arc<Download> {
    let job = Arc::new(Download { size: model.size, ..Default::default() });
    let j = job.clone();
    std::thread::spawn(move || {
        let state = match download(&model, &j) {
            Ok(path) => DownloadState::Done(path),
            Err(e) => DownloadState::Failed(format!("{e:#}")),
        };
        *j.state.lock().unwrap() = state;
        on_done();
    });
    job
}

/// Make sure Silero VAD is present (1 MB; downloaded on first use).
pub fn ensure_vad(scan: &Scan) -> Option<PathBuf> {
    if let Some(p) = &scan.vad_path {
        return Some(p.clone());
    }
    let job = Download { size: SILERO_VAD.size, ..Default::default() };
    match download(&SILERO_VAD, &job) {
        Ok(p) => Some(p),
        Err(e) => {
            config::log(format!("Silero VAD download failed: {e:#}"));
            None
        }
    }
}

/// Only files in our own models folder may be deleted.
pub fn remove(path: &Path) -> Result<()> {
    let ours = config::models_dir();
    if !path.starts_with(&ours) {
        bail!("This model belongs to another app; remove it there.");
    }
    std::fs::remove_file(path)?;
    Ok(())
}

// ---------- device fit ----------

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub gpu: bool,
    pub discrete: bool,
    pub memory_total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Fast,
    Good,
    Slow,
    TooSlow,
    TooBig,
    Unknown,
}

impl Fit {
    pub fn label(self) -> &'static str {
        match self {
            Fit::Fast => "fast",
            Fit::Good => "good",
            Fit::Slow => "slow",
            Fit::TooSlow => "too slow",
            Fit::TooBig => "too big",
            Fit::Unknown => "untested",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Rating {
    pub fit: Fit,
    pub seconds: Option<f64>,
    pub error: Option<f64>,
    pub speaks: bool,
    pub on_gpu: bool,
}

#[cfg(windows)]
pub fn total_ram() -> u64 {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut status) }
        .map(|_| status.ullTotalPhys)
        .unwrap_or(8 << 30)
}

#[cfg(target_os = "linux")]
pub fn total_ram() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
                .map(|kb| kb * 1024)
        })
        .unwrap_or(8 << 30)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn total_ram() -> u64 {
    8 << 30
}

/// Rates every catalog model for this machine using Handy's published benchmarks
/// (seconds per 30 s of audio, word error rate per language). Returns ratings and
/// the top three picks.
pub fn rate(devices: &[DeviceInfo], language: &str) -> (HashMap<String, Rating>, Vec<String>) {
    let ram = total_ram() as f64;
    let mut gpus: Vec<&DeviceInfo> = devices.iter().filter(|d| d.gpu).collect();
    gpus.sort_by(|a, b| b.discrete.cmp(&a.discrete).then(b.memory_total.cmp(&a.memory_total)));
    let gpu = gpus.first();
    let lang = if language == "auto" || language.is_empty() { "en" } else { language };
    let mut ratings = HashMap::new();
    for m in CATALOG.iter() {
        let need = m.size as f64 * 1.25 + 300e6;
        let on_gpu = gpu.is_some_and(|g| g.memory_total == 0 || need <= g.memory_total as f64 * 0.85);
        let tier = if on_gpu { "accelerated" } else { "cpu" };
        let bench = m.benchmark.clone().unwrap_or_default();
        let seconds = bench.seconds_per30s.get(tier).copied().flatten();
        let fits_ram = need <= ram * 0.6;
        let acc = bench.accuracy.get(lang).cloned().unwrap_or_default();
        let speaks = m.languages.iter().any(|l| l == lang);
        let fit = if !on_gpu && !fits_ram {
            Fit::TooBig
        } else {
            match seconds {
                None => Fit::Unknown,
                Some(s) if s <= 2.5 => Fit::Fast,
                Some(s) if s <= 8.0 => Fit::Good,
                Some(s) if s <= 16.0 => Fit::Slow,
                Some(_) => Fit::TooSlow,
            }
        };
        ratings.insert(
            m.id.clone(),
            Rating { fit, seconds, error: acc.error_percent, speaks, on_gpu },
        );
    }
    let mut candidates: Vec<(f64, &str)> = CATALOG
        .iter()
        .filter_map(|m| {
            let r = &ratings[&m.id];
            let ok = r.speaks && matches!(r.fit, Fit::Fast | Fit::Good);
            let (Some(err), Some(sec)) = (r.error, r.seconds) else { return None };
            ok.then(|| (err + (sec - 1.5).max(0.0) * 0.35 + m.size as f64 / 4e9, m.id.as_str()))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
    let picks = candidates.into_iter().take(3).map(|(_, id)| id.to_string()).collect();
    (ratings, picks)
}
