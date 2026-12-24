//! Microphone capture (Windows) and WAV loading: any format in, 16 kHz mono f32 out.

use anyhow::{Result, anyhow};
#[cfg(windows)]
use anyhow::Context;
#[cfg(windows)]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

#[cfg(windows)]
pub fn input_device_names() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices()
        .map(|devs| devs.filter_map(|d| d.description().ok().map(|n| n.name().to_string())).collect())
        .unwrap_or_default()
}

#[cfg(windows)]
fn pick_device(name: &str) -> Result<cpal::Device> {
    let host = cpal::default_host();
    if !name.is_empty() {
        if let Ok(mut devs) = host.input_devices() {
            if let Some(d) = devs.find(|d| d.description().is_ok_and(|n| n.name() == name)) {
                return Ok(d);
            }
        }
        crate::config::log(format!("Microphone '{name}' not found; using the default."));
    }
    host.default_input_device().ok_or_else(|| anyhow!("No microphone found."))
}

/// Downmixes and resamples to 16 kHz with a box filter + linear interpolation.
struct Resampler {
    step: f64,
    pos: f64,
    prev: f32,
    acc: Vec<f32>,
}

impl Resampler {
    fn new(rate: u32) -> Self {
        Resampler { step: rate as f64 / 16_000.0, pos: 0.0, prev: 0.0, acc: Vec::new() }
    }

    fn process(&mut self, mono: &[f32], out: &mut Vec<f32>) {
        if (self.step - 1.0).abs() < 1e-9 {
            out.extend_from_slice(mono);
            return;
        }
        // Light low-pass when decimating: average over the step width.
        let width = self.step.floor().max(1.0) as usize;
        let filtered: Vec<f32> = if width > 1 {
            self.acc.extend_from_slice(mono);
            let n = self.acc.len();
            let keep = width - 1;
            let mut f = Vec::with_capacity(n.saturating_sub(keep));
            let mut sum: f32 = self.acc[..keep.min(n)].iter().sum();
            for i in keep..n {
                sum += self.acc[i];
                f.push(sum / width as f32);
                sum -= self.acc[i - keep];
            }
            let tail = self.acc[n.saturating_sub(keep)..].to_vec();
            self.acc = tail;
            f
        } else {
            mono.to_vec()
        };
        // Linear interpolation across chunk boundaries (`prev` is sample -1).
        let n = filtered.len() as f64;
        while self.pos < n {
            let i = self.pos.floor();
            let t = (self.pos - i) as f32;
            let idx = i as isize;
            let a = if idx == 0 { self.prev } else { filtered[(idx - 1) as usize] };
            let b = filtered[idx as usize];
            out.push(a + (b - a) * t);
            self.pos += self.step;
        }
        self.pos -= n;
        if let Some(&last) = filtered.last() {
            self.prev = last;
        }
    }
}

/// A running capture. Dropping it stops the microphone.
#[cfg(windows)]
pub struct Capture {
    _stream: cpal::Stream,
}

/// Start capturing; `on_audio` receives 16 kHz mono chunks on the audio thread.
#[cfg(windows)]
pub fn start(device_name: &str, mut on_audio: impl FnMut(&[f32]) + Send + 'static) -> Result<Capture> {
    let device = pick_device(device_name)?;
    let config = device.default_input_config().context("reading the microphone format")?;
    let channels = config.channels() as usize;
    let rate = config.sample_rate();
    let stream_config = cpal::StreamConfig {
        channels: config.channels(),
        sample_rate: rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let mut resampler = Resampler::new(rate);
    let mut out = Vec::new();
    let mut mono = Vec::new();
    let mut handle = move |samples: &mut dyn Iterator<Item = f32>| {
        mono.clear();
        let mut frame_sum = 0.0;
        let mut c = 0;
        for s in samples {
            frame_sum += s;
            c += 1;
            if c == channels {
                mono.push(frame_sum / channels as f32);
                frame_sum = 0.0;
                c = 0;
            }
        }
        out.clear();
        resampler.process(&mono, &mut out);
        if !out.is_empty() {
            on_audio(&out);
        }
    };
    let err = |e: cpal::Error| {
        // WASAPI reports a harmless overrun when a stream starts.
        if !e.to_string().contains("underrun or overrun") {
            crate::config::log(format!("microphone error: {e}"));
        }
    };
    let stream = match config.sample_format() {
        cpal::SampleFormat::I16 => device.build_input_stream(
            stream_config,
            move |data: &[i16], _: &_| handle(&mut data.iter().map(|&s| s as f32 / 32768.0)),
            err,
            None,
        )?,
        cpal::SampleFormat::I32 => device.build_input_stream(
            stream_config,
            move |data: &[i32], _: &_| handle(&mut data.iter().map(|&s| s as f32 / 2147483648.0)),
            err,
            None,
        )?,
        cpal::SampleFormat::U8 => device.build_input_stream(
            stream_config,
            move |data: &[u8], _: &_| handle(&mut data.iter().map(|&s| (s as f32 - 128.0) / 128.0)),
            err,
            None,
        )?,
        _ => device.build_input_stream(
            stream_config,
            move |data: &[f32], _: &_| handle(&mut data.iter().copied()),
            err,
            None,
        )?,
    };
    stream.play().context("starting the microphone")?;
    Ok(Capture { _stream: stream })
}

/// Decode a 16-bit/32-bit-float PCM WAV and resample to 16 kHz mono (CLI testing).
pub fn read_wav(path: &std::path::Path) -> Result<Vec<f32>> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(anyhow!("not a WAV file"));
    }
    let (mut fmt, mut channels, mut rate, mut bits) = (0u16, 1usize, 16000u32, 16u16);
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &bytes[at + 8..(at + 8 + size).min(bytes.len())];
        if id == b"fmt " {
            fmt = u16::from_le_bytes([body[0], body[1]]);
            channels = u16::from_le_bytes([body[2], body[3]]) as usize;
            rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            bits = u16::from_le_bytes([body[14], body[15]]);
            if fmt == 0xFFFE && body.len() >= 26 {
                fmt = u16::from_le_bytes([body[24], body[25]]);
            }
        } else if id == b"data" {
            let samples: Vec<f32> = match (fmt, bits) {
                (1, 16) => body.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect(),
                (3, 32) => body.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect(),
                _ => return Err(anyhow!("unsupported WAV format {fmt}/{bits}-bit")),
            };
            let mono: Vec<f32> = samples.chunks(channels).map(|f| f.iter().sum::<f32>() / f.len() as f32).collect();
            let mut out = Vec::new();
            Resampler::new(rate).process(&mono, &mut out);
            return Ok(out);
        }
        at += 8 + size + (size & 1);
    }
    Err(anyhow!("WAV has no data chunk"))
}
