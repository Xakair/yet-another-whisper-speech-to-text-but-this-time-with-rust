//! Framing between the app, its local inference worker (stdin/stdout), and a
//! remote speakerss server (TCP).
//! Frame = u32 LE header length, JSON header, u32 LE payload length, payload.
//! Audio travels as raw f32 LE samples in the payload.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::models::DeviceInfo;

pub const PROTOCOL_VERSION: u32 = 1;
pub const DISCOVERY_PROBE: &[u8] = b"speakerss:discover:v1";

const MAX_HEADER_BYTES: usize = 1024 * 1024;
const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Request {
    /// List compute devices (no model needed).
    Devices,
    /// Load a model. `acceleration`: "auto" | "cpu" | "gpu:<device name>".
    Load { path: String, acceleration: String, vad_path: Option<String> },
    /// Start a dictation. Audio follows in `Audio` frames, then `End` or `Cancel`.
    Begin(SessionOptions),
    Audio,
    End,
    Cancel,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionOptions {
    pub live: bool,
    pub filter_silence: bool,
    pub language: Option<String>,
    pub translate: bool,
    pub vocabulary: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Event {
    Devices { devices: Vec<DeviceInfo> },
    Loaded { info: ModelInfo },
    /// A piece of transcribed text, ready to be written out.
    Piece { text: String, language: Option<String> },
    /// The dictation is finished; no more pieces follow.
    Done { input_seconds: f64, kept_seconds: f64, ms: u64, mode: String },
    Error { message: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelInfo {
    pub backend: String,
    pub device: String,
    pub arch: String,
    pub languages: Vec<String>,
    pub supports_streaming: bool,
    pub supports_translation: bool,
    pub supports_long_form: bool,
    pub supports_vocabulary: bool,
    pub max_audio_ms: i64,
    pub has_vad: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub model_id: String,
    pub model_name: String,
    pub model_info: ModelInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryReply {
    pub app: String,
    pub version: String,
    pub name: String,
    pub port: u16,
    pub model: String,
    pub backend: String,
    pub device: String,
    pub streaming: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NetRequest {
    Hello { token: String, protocol: u32 },
    Ping,
    Begin(SessionOptions),
    Audio,
    End,
    Cancel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum NetEvent {
    Welcome { info: ServerInfo },
    Pong,
    Piece { text: String, language: Option<String> },
    Done { input_seconds: f64, kept_seconds: f64, ms: u64, mode: String },
    Error { message: String },
}

pub fn write_frame<T: Serialize>(w: &mut impl Write, header: &T, payload: &[u8]) -> io::Result<()> {
    let json = serde_json::to_vec(header).map_err(io::Error::other)?;
    w.write_all(&(json.len() as u32).to_le_bytes())?;
    w.write_all(&json)?;
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

pub fn read_frame<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> io::Result<(T, Vec<u8>)> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let header_len = u32::from_le_bytes(len) as usize;
    if header_len > MAX_HEADER_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame header too large"));
    }
    let mut json = vec![0u8; header_len];
    r.read_exact(&mut json)?;
    r.read_exact(&mut len)?;
    let payload_len = u32::from_le_bytes(len) as usize;
    if payload_len > MAX_PAYLOAD_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame payload too large"));
    }
    let mut payload = vec![0u8; payload_len];
    r.read_exact(&mut payload)?;
    let header = serde_json::from_slice(&json).map_err(io::Error::other)?;
    Ok((header, payload))
}

pub fn pcm_to_bytes(pcm: &[f32]) -> Vec<u8> {
    pcm.iter().flat_map(|s| s.to_le_bytes()).collect()
}

pub fn bytes_to_pcm(bytes: &[u8]) -> Vec<f32> {
    bytes.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// Constant-time string comparison for pairing tokens.
pub fn token_matches(given: &str, expected: &str) -> bool {
    let a = given.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_and_token_check() {
        let mut buf = Vec::new();
        let pcm = vec![0.25f32, -0.5, 0.75];
        write_frame(&mut buf, &NetRequest::Audio, &pcm_to_bytes(&pcm)).unwrap();
        let (req, payload) = read_frame::<NetRequest>(&mut buf.as_slice()).unwrap();
        assert!(matches!(req, NetRequest::Audio));
        assert_eq!(bytes_to_pcm(&payload), pcm);

        assert!(token_matches("abc123", "abc123"));
        assert!(!token_matches("abc123", "abc124"));
        assert!(!token_matches("abc", "abcd"));
    }
}
