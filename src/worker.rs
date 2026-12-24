//! The inference worker: a child process (`speakerss --worker`) that owns the
//! native transcribe.cpp state, so a crash or hang in native code cannot take
//! the tray app down. Also contains the client side used by the app.

use std::io::{self, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use transcribe_cpp::{
    Backend, BackendMask, Error as TError, Feature, Model, ModelOptions, Role, RunOptions, Session,
    StreamOptions, Task, TimestampKind, VadSession,
};

use crate::models::DeviceInfo;
use crate::protocol::*;
use crate::segmenter::{FRAME, RATE, Segmenter};

/// Pause that ends a live phrase when the model can't stream natively.
const LIVE_PAUSE_MS: usize = 550;

// =====================================================================
// Worker process
// =====================================================================

type Incoming = (Request, Vec<u8>);

struct Out(Mutex<io::Stdout>);

impl Out {
    fn send(&self, event: &Event) {
        let mut out = self.0.lock().unwrap();
        if write_frame(&mut *out, event, &[]).is_err() {
            // The app is gone.
            std::process::exit(0);
        }
    }
    fn error(&self, message: impl Into<String>) {
        self.send(&Event::Error { message: message.into() });
    }
}

struct Loaded {
    /// Owns the native model for as long as the session lives.
    #[allow(dead_code)]
    model: Model,
    session: Session,
    vad: Option<VadSession>,
    info: ModelInfo,
}

struct State {
    backends_ready: bool,
    loaded: Option<Loaded>,
}

pub fn run_worker() -> ! {
    let (tx, rx) = mpsc::channel::<Incoming>();
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        while let Ok(frame) = read_frame::<Request>(&mut stdin) {
            if tx.send(frame).is_err() {
                break;
            }
        }
    });
    let out = Out(Mutex::new(io::stdout()));
    let mut state = State { backends_ready: false, loaded: None };
    loop {
        // stdin closed: the app is gone. Native teardown during inference can
        // crash, so just leave without running destructors.
        let Ok((request, _payload)) = rx.recv() else { std::process::exit(0) };
        match request {
            Request::Devices => {
                init_backends(&mut state, false);
                out.send(&Event::Devices { devices: list_devices() });
            }
            Request::Load { path, acceleration, vad_path } => {
                match load(&mut state, &path, &acceleration, vad_path.as_deref()) {
                    Ok(info) => out.send(&Event::Loaded { info }),
                    Err(e) => out.error(format!("{e:#}")),
                }
            }
            Request::Begin(options) => {
                let started = Instant::now();
                match state.loaded.as_mut() {
                    None => {
                        out.error("No model is loaded.");
                        drain_session(&rx);
                        out.send(&Event::Done { input_seconds: 0.0, kept_seconds: 0.0, ms: 0, mode: "none".into() });
                    }
                    Some(loaded) => {
                        let (input, kept, mode) = match run_session(loaded, &options, &rx, &out) {
                            Ok(stats) => stats,
                            Err(e) => {
                                out.error(format!("{e:#}"));
                                (0.0, 0.0, "failed")
                            }
                        };
                        out.send(&Event::Done {
                            input_seconds: input,
                            kept_seconds: kept,
                            ms: started.elapsed().as_millis() as u64,
                            mode: mode.into(),
                        });
                    }
                }
            }
            Request::Audio | Request::End | Request::Cancel => {}
        }
    }
}

fn init_backends(state: &mut State, cpu_only: bool) {
    if state.backends_ready {
        return;
    }
    state.backends_ready = true;
    let result = if cpu_only {
        transcribe_cpp::init_backends_with(None::<&std::path::Path>, BackendMask::CPU)
    } else {
        transcribe_cpp::init_backends_default()
    };
    if let Err(e) = result {
        eprintln!("[worker] backend init: {e}");
    }
}

fn list_devices() -> Vec<DeviceInfo> {
    transcribe_cpp::devices()
        .into_iter()
        .map(|d| {
            use transcribe_cpp::DeviceType;
            DeviceInfo {
                gpu: matches!(d.device_type, DeviceType::Gpu | DeviceType::Igpu),
                discrete: matches!(d.device_type, DeviceType::Gpu),
                name: d.name,
                description: d.description,
                kind: d.kind,
                memory_total: d.memory_total,
            }
        })
        .collect()
}

fn load(state: &mut State, path: &str, acceleration: &str, vad_path: Option<&str>) -> Result<ModelInfo> {
    init_backends(state, acceleration == "cpu");
    state.loaded = None;
    let options = if acceleration == "cpu" {
        ModelOptions { backend: Backend::Cpu, ..Default::default() }
    } else if let Some(name) = acceleration.strip_prefix("gpu:") {
        let device = transcribe_cpp::devices()
            .into_iter()
            .find(|d| d.name == name)
            .ok_or_else(|| anyhow!("The selected GPU ({name}) is unavailable."))?;
        let backend = match device.kind.as_str() {
            "vulkan" => Backend::Vulkan,
            "cuda" => Backend::Cuda,
            "rocm" => Backend::Rocm,
            "metal" => Backend::Metal,
            _ => Backend::Auto,
        };
        ModelOptions { backend, device: Some(device), ..Default::default() }
    } else {
        ModelOptions::default()
    };
    let model = Model::load_with(path, &options).context("loading the model")?;
    if !model.roles().contains(Role::Asr) {
        bail!("This GGUF is not a speech-recognition model.");
    }
    let caps = model.capabilities()?;
    let session = model.session()?;
    let vad = vad_path.and_then(|p| match load_vad(p) {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!("[worker] Silero VAD unavailable ({e:#}); using raw audio.");
            None
        }
    });
    let info = ModelInfo {
        backend: model.backend(),
        device: model.device().map(|d| d.description).unwrap_or_default(),
        arch: model.arch(),
        languages: caps.languages.clone(),
        supports_streaming: caps.supports_streaming,
        supports_translation: caps.supports_translate,
        supports_long_form: model.supports(Feature::LongForm),
        supports_vocabulary: model.supports(Feature::Vocabulary),
        max_audio_ms: caps.max_audio_ms,
        has_vad: vad.is_some(),
    };
    state.loaded = Some(Loaded { model, session, vad, info: info.clone() });
    Ok(info)
}

fn load_vad(path: &str) -> Result<VadSession> {
    // VAD is tiny; keep it on the CPU so it never competes with the GPU model.
    let model = Model::load_with(path, &ModelOptions { backend: Backend::Cpu, ..Default::default() })?;
    let info = model.vad_info()?;
    if info.sample_rate != RATE as i32 || info.frame_samples != FRAME as i32 {
        bail!("Unsupported Silero model frames.");
    }
    Ok(model.vad_session()?)
}

fn run_options(options: &SessionOptions, info: &ModelInfo) -> RunOptions {
    let mut run = RunOptions { timestamps: TimestampKind::None, ..Default::default() };
    run.language = options.language.clone();
    if options.translate && info.supports_translation {
        run.task = Task::Translate;
        run.target_language = Some("en".into());
    }
    if info.supports_vocabulary && !options.vocabulary.is_empty() && run.task != Task::Translate {
        run.vocabulary = options.vocabulary.clone();
    }
    run
}

/// Skip the rest of a session we cannot serve.
fn drain_session(rx: &Receiver<Incoming>) {
    while let Ok((req, _)) = rx.recv() {
        if matches!(req, Request::End | Request::Cancel) {
            return;
        }
    }
    std::process::exit(0);
}

enum Input {
    Audio(Vec<f32>),
    End,
    Cancel,
}

/// Wait for the next message of the session, batching queued audio together.
fn next_input(rx: &Receiver<Incoming>, timeout: Option<Duration>) -> Option<Input> {
    let first = match timeout {
        Some(t) => match rx.recv_timeout(t) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => return None,
            Err(RecvTimeoutError::Disconnected) => std::process::exit(0),
        },
        None => rx.recv().unwrap_or_else(|_| std::process::exit(0)),
    };
    let mut audio = match first {
        (Request::Audio, payload) => bytes_to_pcm(&payload),
        (Request::End, _) => return Some(Input::End),
        (Request::Cancel, _) => return Some(Input::Cancel),
        _ => Vec::new(),
    };
    // Batch any audio that queued up while we were busy; stop at control messages
    // by peeking one at a time.
    loop {
        match rx.try_recv() {
            Ok((Request::Audio, payload)) => audio.extend(bytes_to_pcm(&payload)),
            Ok((Request::End, _)) => {
                PENDING_END.store(true, Ordering::Relaxed);
                break;
            }
            Ok((Request::Cancel, _)) => return Some(Input::Cancel),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Some(Input::Audio(audio))
}

static PENDING_END: AtomicBool = AtomicBool::new(false);

fn next(rx: &Receiver<Incoming>) -> Input {
    if PENDING_END.swap(false, Ordering::Relaxed) {
        return Input::End;
    }
    next_input(rx, None).unwrap_or(Input::End)
}

/// Returns (input seconds, kept seconds, mode).
fn run_session(
    loaded: &mut Loaded,
    options: &SessionOptions,
    rx: &Receiver<Incoming>,
    out: &Out,
) -> Result<(f64, f64, &'static str)> {
    PENDING_END.store(false, Ordering::Relaxed);
    let run = run_options(options, &loaded.info);
    if options.live && loaded.info.supports_streaming {
        return stream_session(loaded, &run, rx, out);
    }
    let live = options.live && loaded.vad.is_some();
    let need_vad = options.filter_silence || !loaded.info.supports_long_form || live;
    let mut vad = if need_vad { loaded.vad.as_mut() } else { None };
    if let Some(v) = vad.as_mut() {
        v.stream_reset();
    }
    let use_vad = vad.is_some();
    let mut seg = Segmenter::new(
        options.filter_silence && use_vad,
        loaded.info.supports_long_form,
        loaded.info.max_audio_ms,
    );
    let mut language = None;
    let mut batch_text: Vec<String> = Vec::new();
    let mut vad_failed = false;
    loop {
        let input = next(rx);
        let final_ = match input {
            Input::Cancel => return Ok((seg.samples() as f64 / RATE as f64, 0.0, "cancelled")),
            Input::Audio(pcm) => {
                seg.append(&pcm);
                if let Some(v) = vad.as_mut().filter(|_| !vad_failed) {
                    match v.stream_feed(&pcm) {
                        Ok(r) => seg.score(r.first_frame as usize, &r.probs),
                        Err(e) => {
                            eprintln!("[worker] VAD failed ({e}); using raw audio.");
                            vad_failed = true;
                        }
                    }
                }
                false
            }
            Input::End => {
                if let Some(v) = vad.as_mut().filter(|_| !vad_failed) {
                    match v.stream_flush() {
                        Ok(r) => seg.score(r.first_frame as usize, &r.probs),
                        Err(_) => vad_failed = true,
                    }
                }
                true
            }
        };
        if !use_vad || vad_failed {
            seg.score_all_voiced();
        }
        let chunks = if final_ {
            seg.take(true)
        } else if live && !vad_failed {
            seg.take_at_pause(LIVE_PAUSE_MS)
        } else {
            seg.take(false)
        };
        for chunk in chunks {
            let mut texts = Vec::new();
            transcribe_chunk(&mut loaded.session, &chunk, &run, &mut texts, &mut language)?;
            let text = texts.join(" ").trim().to_string();
            if text.is_empty() {
                continue;
            }
            if live {
                out.send(&Event::Piece { text, language: language.clone() });
            } else {
                batch_text.push(text);
            }
        }
        if final_ {
            if !batch_text.is_empty() {
                out.send(&Event::Piece { text: batch_text.join(" "), language: language.clone() });
            }
            let mode = if live { "live (pauses)" } else { "batch" };
            return Ok((seg.samples() as f64 / RATE as f64, if use_vad { seg.kept_seconds() } else { seg.samples() as f64 / RATE as f64 }, mode));
        }
    }
}

fn transcribe_chunk(
    session: &mut Session,
    chunk: &[f32],
    run: &RunOptions,
    texts: &mut Vec<String>,
    language: &mut Option<String>,
) -> Result<()> {
    match session.run(chunk, run) {
        Ok(t) => {
            texts.push(t.text.trim().to_string());
            if language.is_none() {
                *language = t.language.filter(|l| !l.is_empty());
            }
            Ok(())
        }
        Err(TError::InputTooLong(_) | TError::OutputTruncated { .. } | TError::OutputRepetition { .. })
            if chunk.len() > 4000 =>
        {
            let mid = chunk.len() / 2;
            transcribe_chunk(session, &chunk[..mid], run, texts, language)?;
            transcribe_chunk(session, &chunk[mid..], run, texts, language)
        }
        Err(e) => Err(e.into()),
    }
}

/// Native streaming: committed text only grows, so it can be typed right away.
fn stream_session(
    loaded: &mut Loaded,
    run: &RunOptions,
    rx: &Receiver<Incoming>,
    out: &Out,
) -> Result<(f64, f64, &'static str)> {
    let mut stream = loaded.session.stream(run, &StreamOptions::default())?;
    let mut agree = WordAgreement::default();
    let mut samples = 0usize;
    let debug = std::env::var_os("SPEAKERSS_DEBUG").is_some();
    let send = |words: Vec<String>| {
        if !words.is_empty() {
            out.send(&Event::Piece { text: words.join(" "), language: None });
        }
    };
    loop {
        match next(rx) {
            Input::Cancel => {
                stream.reset();
                return Ok((samples as f64 / RATE as f64, 0.0, "cancelled"));
            }
            Input::Audio(pcm) => {
                samples += pcm.len();
                let update = stream.feed(&pcm)?;
                if update.result_changed || update.committed_changed || update.tentative_changed {
                    let full = stream.text().full;
                    if debug {
                        eprintln!("[stream] rev={} full={full:?}", update.revision);
                    }
                    send(agree.update(&full, false));
                }
            }
            Input::End => {
                stream.finalize()?;
                send(agree.update(&stream.text().full, true));
                let secs = samples as f64 / RATE as f64;
                return Ok((secs, secs, "live (streaming)"));
            }
        }
    }
}

/// Decides which words of a streaming hypothesis are safe to type.
///
/// Streaming models re-decode the whole utterance on every update and may
/// revise earlier words. A word is typed once it has read the same in three
/// consecutive hypotheses (and isn't the last, possibly unfinished, word).
/// Already-typed words are located by matching the last few of them, so a
/// revision earlier in the text (e.g. a dropped "um") doesn't shift anything.
#[derive(Default)]
pub struct WordAgreement {
    typed: Vec<String>,
    history: std::collections::VecDeque<Vec<String>>,
}

fn norm_word(w: &str) -> String {
    w.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

impl WordAgreement {
    const AGREE: usize = 2;

    /// Index in `words` right after the already-typed text, if it can be found.
    /// Tries the last 3 typed words, then 2, then 1 (shorter matches only near
    /// where we expect them, to avoid false hits on common words).
    fn align(&self, words: &[String]) -> Option<usize> {
        if self.typed.is_empty() {
            return Some(0);
        }
        let normed: Vec<String> = words.iter().map(|w| norm_word(w)).collect();
        // `dropped`: trailing typed words the model has since revised away
        // (e.g. a filler). Prefer explaining the hypothesis without dropping any.
        for dropped in 0..=self.typed.len().saturating_sub(1).min(2) {
            let end = self.typed.len() - dropped;
            let expected = end as isize;
            for k in (1..=end.min(3)).rev() {
                let tail: Vec<String> = self.typed[end - k..end].iter().map(|w| norm_word(w)).collect();
                let window = if k == 3 && dropped == 0 { isize::MAX } else { 4 };
                let hit = (k..=normed.len())
                    .filter(|&j| normed[j - k..j] == tail[..])
                    .filter(|&j| (j as isize - expected).abs() <= window)
                    .min_by_key(|&j| (j as isize - expected).abs());
                if hit.is_some() {
                    return hit;
                }
            }
        }
        None
    }

    pub fn update(&mut self, full: &str, final_: bool) -> Vec<String> {
        let words: Vec<String> = full.split_whitespace().map(str::to_string).collect();
        let Some(at) = self.align(&words) else {
            if final_ {
                // Last resort at the end: assume the word count still lines up.
                let rest: Vec<String> = words.iter().skip(self.typed.len()).cloned().collect();
                self.typed.extend(rest.iter().cloned());
                return rest;
            }
            // Can't tell where we are; wait for a clearer hypothesis.
            self.history.clear();
            return Vec::new();
        };
        let mut fresh: Vec<String> = words[at..].to_vec();
        if final_ {
            self.typed.extend(fresh.iter().cloned());
            self.history.clear();
            return fresh;
        }
        fresh.pop(); // the last word may still be growing
        let mut stable = fresh.len();
        for previous in &self.history {
            let agree = previous
                .iter()
                .zip(&fresh)
                .take_while(|(a, b)| norm_word(a) == norm_word(b))
                .count();
            stable = stable.min(agree);
        }
        if self.history.len() < Self::AGREE {
            stable = 0;
        }
        self.history.push_back(fresh.clone());
        if self.history.len() > Self::AGREE {
            self.history.pop_front();
        }
        if stable == 0 {
            return Vec::new();
        }
        let out: Vec<String> = fresh[..stable].to_vec();
        self.typed.extend(out.iter().cloned());
        // Hypotheses are relative to what has been typed; restart agreement.
        self.history.clear();
        self.history.push_back(fresh[stable..].to_vec());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::WordAgreement;

    #[test]
    fn types_stable_words_and_survives_revisions() {
        let mut a = WordAgreement::default();
        let mut typed = Vec::new();
        for h in [
            "Hello",
            "Hello this is",
            "Hello, this is a",
            "Hello, this is a test",
            "Hello, this is a test of the",
            "Hello, this is a test of the app. Um, I",
            "Hello, this is a test of the app. Um, I am speaking",
            "Hello, this is a test of the app. Um, I am speaking",
            "Hello, this is a test of the app. I am speaking a few",
            "Hello, this is a test of the app. I am speaking a few",
            "Hello, this is a test of the app. I am speaking a few sentences",
            "Hello, this is a test of the app. I am speaking a few sentences now.",
        ] {
            typed.extend(a.update(h, false));
        }
        typed.extend(a.update("Hello, this is a test of the app. I am speaking a few sentences now.", true));
        let text = typed.join(" ");
        assert!(text.starts_with("Hello, this is a test"), "{text}");
        assert!(text.ends_with("I am speaking a few sentences now."), "{text}");
        assert!(!text.contains("speaking speaking"), "{text}");
    }
}

// =====================================================================
// Client side (used by the app and the settings window)
// =====================================================================

pub enum WorkerMsg {
    Event(Event),
    Exited,
}

pub struct WorkerClient {
    child: Child,
    tx: Sender<(Request, Vec<u8>)>,
    pub alive: Arc<AtomicBool>,
}

impl WorkerClient {
    pub fn spawn(on_message: impl Fn(WorkerMsg) + Send + 'static) -> Result<WorkerClient> {
        let exe = std::env::current_exe()?;
        let _ = std::fs::create_dir_all(crate::config::data_dir());
        let stderr = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(crate::config::data_dir().join("worker.log"))
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        let mut cmd = Command::new(exe);
        cmd.arg("--worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().context("starting the speech worker")?;
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel::<(Request, Vec<u8>)>();
        std::thread::spawn(move || {
            for (req, payload) in rx {
                if write_frame(&mut stdin, &req, &payload).is_err() {
                    break;
                }
            }
            let _ = stdin.flush();
        });
        let a = alive.clone();
        std::thread::spawn(move || {
            while let Ok((event, _)) = read_frame::<Event>(&mut stdout) {
                on_message(WorkerMsg::Event(event));
            }
            a.store(false, Ordering::Relaxed);
            on_message(WorkerMsg::Exited);
        });
        Ok(WorkerClient { child, tx, alive })
    }

    pub fn send(&self, request: Request) {
        let _ = self.tx.send((request, Vec::new()));
    }

    pub fn send_audio(&self, pcm: &[f32]) {
        let _ = self.tx.send((Request::Audio, pcm_to_bytes(pcm)));
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

impl Drop for WorkerClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Ask a short-lived worker which compute devices exist.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn discover_devices(timeout: Duration) -> Vec<DeviceInfo> {
    let (tx, rx) = mpsc::channel();
    let Ok(worker) = WorkerClient::spawn(move |m| {
        if let WorkerMsg::Event(Event::Devices { devices }) = m {
            let _ = tx.send(devices);
        }
    }) else {
        return Vec::new();
    };
    worker.send(Request::Devices);
    let devices = rx.recv_timeout(timeout).unwrap_or_default();
    drop(worker);
    devices
}
