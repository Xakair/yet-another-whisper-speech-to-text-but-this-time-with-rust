//! Silence cutting and chunking driven by Silero VAD frame probabilities.
//! Ported from T3 Code's speech/audio.ts, plus pause-based cuts for live typing.
//!
//! - Frames scored "voiced" for ~60 ms open a speech region; ~450 ms of audio
//!   before the onset is kept so word starts are not clipped.
//! - A hangover of ~450 ms keeps trailing audio after speech ends.
//! - With `filter_silence`, everything outside speech regions is dropped.
//! - Models without long-form support get chunks cut at the best pause.
//! - Live mode cuts a chunk as soon as the speaker pauses.

pub const RATE: usize = 16_000;
pub const FRAME: usize = 512;

pub struct Segmenter {
    filter_silence: bool,
    eligible: bool,
    prefill: usize,
    onset: usize,
    tail: usize,
    maximum: usize,
    minimum: usize,
    target: f64,
    pcm: Vec<f32>,
    probs: Vec<f32>,
    keep: Vec<bool>,
    start: usize,
    in_speech: bool,
    onset_count: usize,
    hangover: usize,
    /// Consecutive unvoiced frames at the end.
    silent_run: usize,
    /// Any voiced frame since the last cut.
    voiced_since_cut: bool,
}

#[derive(Clone, Copy)]
struct Candidate {
    cut: usize,
    gap: f64,
}

impl Segmenter {
    pub fn new(filter_silence: bool, long_form: bool, max_audio_ms: i64) -> Self {
        let ms = |ms: usize| (ms * RATE).div_ceil(1000 * FRAME);
        let cap = 40 * RATE;
        let maximum = if max_audio_ms > 0 {
            cap.min(((max_audio_ms as usize * RATE) / 2000).max(1))
        } else {
            cap
        };
        Segmenter {
            filter_silence,
            eligible: !long_form,
            prefill: ms(450),
            onset: ms(60),
            tail: ms(450),
            maximum,
            minimum: (5 * RATE).min(maximum / 4),
            target: ((30 * RATE) as f64).min(maximum as f64 * 0.75),
            pcm: Vec::new(),
            probs: Vec::new(),
            keep: Vec::new(),
            start: 0,
            in_speech: false,
            onset_count: 0,
            hangover: 0,
            silent_run: 0,
            voiced_since_cut: false,
        }
    }

    pub fn append(&mut self, pcm: &[f32]) {
        self.pcm.extend_from_slice(pcm);
    }

    pub fn samples(&self) -> usize {
        self.pcm.len()
    }

    #[cfg(test)]
    pub fn scored_frames(&self) -> usize {
        self.probs.len()
    }

    /// Score frames (must continue exactly where the last call stopped).
    pub fn score(&mut self, first_frame: usize, scores: &[f32]) {
        assert_eq!(first_frame, self.probs.len(), "VAD frames out of sequence");
        for &p in scores {
            let p = if p.is_finite() { p.clamp(0.0, 1.0) } else { 0.0 };
            let i = self.probs.len();
            self.probs.push(p);
            self.keep.push(false);
            let voiced = p > 0.3;
            if voiced {
                self.silent_run = 0;
                self.voiced_since_cut = true;
            } else {
                self.silent_run += 1;
            }
            if !self.in_speech && voiced {
                self.onset_count += 1;
                if self.onset_count >= self.onset {
                    self.in_speech = true;
                    self.hangover = self.tail;
                    self.onset_count = 0;
                    for j in i.saturating_sub(self.prefill)..=i {
                        self.keep[j] = true;
                    }
                }
            } else if self.in_speech && voiced {
                self.hangover = self.tail;
                self.keep[i] = true;
            } else if self.in_speech && self.hangover > 0 {
                self.hangover -= 1;
                self.keep[i] = true;
            } else {
                self.in_speech = false;
                self.onset_count = 0;
            }
        }
    }

    /// Mark everything as speech (used when no VAD is available).
    pub fn score_all_voiced(&mut self) {
        let frames = self.pcm.len().div_ceil(FRAME);
        let first = self.probs.len();
        if frames > first {
            let ones = vec![1.0; frames - first];
            self.score(first, &ones);
        }
    }

    pub fn kept_seconds(&self) -> f64 {
        (self.keep.iter().filter(|k| **k).count() * FRAME) as f64 / RATE as f64
    }

    fn read(&self, from: usize, to: usize) -> Vec<f32> {
        let to = to.min(self.pcm.len());
        if from >= to {
            return Vec::new();
        }
        if !self.filter_silence {
            return self.pcm[from..to].to_vec();
        }
        let mut out = Vec::with_capacity(to - from);
        let mut at = from;
        while at < to {
            let end = to.min((at / FRAME + 1) * FRAME);
            if self.keep.get(at / FRAME).copied().unwrap_or(false) {
                out.extend_from_slice(&self.pcm[at..end]);
            }
            at = end;
        }
        out
    }

    fn pauses(&self, samples: usize, final_: bool) -> Vec<Candidate> {
        let rate = RATE as f64;
        let mut segments: Vec<(usize, usize)> = Vec::new();
        let mut speech_start: Option<usize> = None;
        let mut silence_start: Option<usize> = None;
        for (i, &p) in self.probs.iter().enumerate() {
            let at = i * FRAME;
            if p >= 0.5 {
                silence_start = None;
                speech_start.get_or_insert(at);
            } else if p < 0.35 {
                if let Some(ss) = speech_start {
                    let s0 = *silence_start.get_or_insert(at);
                    if (at - s0) as f64 >= 0.1 * rate {
                        if (s0 - ss) as f64 > 0.25 * rate {
                            segments.push((ss, s0));
                        }
                        speech_start = None;
                        silence_start = None;
                    }
                }
            }
        }
        if let Some(ss) = speech_start {
            if samples > ss && (samples - ss) as f64 > 0.25 * rate {
                segments.push((ss, samples));
            }
        }
        let mut candidates = Vec::new();
        let mut end = 0;
        for (s, e) in segments {
            if s > end {
                candidates.push(Candidate { cut: (end + s) / 2, gap: (s - end) as f64 / rate });
            }
            end = e;
        }
        if final_ && samples > end {
            candidates.push(Candidate { cut: (end + samples) / 2, gap: (samples - end) as f64 / rate });
        }
        candidates
    }

    /// Chunks ready for transcription. With `final_`, flushes everything.
    pub fn take(&mut self, final_: bool) -> Vec<Vec<f32>> {
        let samples = self.pcm.len().min(self.probs.len() * FRAME);
        if final_ && self.onset_count > 0 {
            let n = self.probs.len();
            for i in n.saturating_sub(1 + self.prefill)..n {
                self.keep[i] = true;
            }
        }
        let mut chunks = Vec::new();
        let lookahead = self.minimum.max((self.prefill + self.onset) * FRAME);
        let slack = if final_ { 0 } else { lookahead };
        if self.eligible && samples - self.start > self.maximum + slack {
            let candidates = self.pauses(samples, final_);
            while samples - self.start > self.maximum + slack {
                let mut best: Option<(usize, f64)> = None;
                let mut fallback: Option<(usize, f64)> = None;
                for c in &candidates {
                    if c.cut < self.start {
                        continue;
                    }
                    let position = c.cut - self.start;
                    if position < self.minimum || position > self.maximum {
                        continue;
                    }
                    let off = (position as f64 - self.target) / RATE as f64;
                    let score = c.gap.min(1.0) - off.abs() * if off > 0.0 { 0.1 } else { 0.05 };
                    if fallback.is_none_or(|f| score > f.1) {
                        fallback = Some((c.cut, score));
                    }
                    if samples - c.cut >= self.minimum && best.is_none_or(|b| score > b.1) {
                        best = Some((c.cut, score));
                    }
                }
                let span = samples - self.start;
                let hard = self.start + if span < self.maximum + self.minimum { span / 2 } else { self.maximum };
                let cut = best.or(fallback).map(|b| b.0).unwrap_or(hard);
                let chunk = self.read(self.start, cut);
                if !chunk.is_empty() {
                    chunks.push(chunk);
                }
                self.start = cut;
            }
        }
        if final_ && samples > self.start {
            let chunk = self.read(self.start, self.pcm.len());
            if !chunk.is_empty() {
                chunks.push(chunk);
            }
            self.start = self.pcm.len();
        }
        chunks
    }

    /// Live mode: once the speaker has paused for `pause_ms` after saying
    /// something, everything since the last cut is ready. Long monologues
    /// without pauses still get cut by `take(false)`.
    pub fn take_at_pause(&mut self, pause_ms: usize) -> Vec<Vec<f32>> {
        let mut chunks = self.take(false);
        let pause_frames = (pause_ms * RATE).div_ceil(1000 * FRAME);
        let samples = self.pcm.len().min(self.probs.len() * FRAME);
        if self.voiced_since_cut && self.silent_run >= pause_frames && !self.in_speech {
            // Cut in the middle of the pause so the next chunk keeps its lead-in.
            let cut = samples.saturating_sub((self.silent_run * FRAME) / 2).max(self.start);
            let speech = self.keep[self.start / FRAME..cut.div_ceil(FRAME).min(self.keep.len())]
                .iter()
                .filter(|k| **k)
                .count();
            if speech * FRAME >= RATE / 4 {
                let chunk = self.read(self.start, cut);
                if !chunk.is_empty() {
                    chunks.push(chunk);
                }
            }
            self.start = cut;
            self.voiced_since_cut = false;
        }
        chunks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(seg: &mut Segmenter, voiced: bool, seconds: f64) {
        let n = (seconds * RATE as f64) as usize / FRAME * FRAME;
        let first = seg.scored_frames();
        seg.append(&vec![0.1; n]);
        seg.score(first, &vec![if voiced { 0.9 } else { 0.05 }; n / FRAME]);
    }

    #[test]
    fn cuts_silence() {
        let mut seg = Segmenter::new(true, true, 0);
        feed(&mut seg, false, 3.0);
        feed(&mut seg, true, 2.0);
        feed(&mut seg, false, 3.0);
        let chunks = seg.take(true);
        assert_eq!(chunks.len(), 1);
        let secs = chunks[0].len() as f64 / RATE as f64;
        assert!(secs > 2.5 && secs < 3.2, "{secs}");
    }

    #[test]
    fn live_cuts_at_pauses() {
        let mut seg = Segmenter::new(true, true, 0);
        feed(&mut seg, true, 1.5);
        assert!(seg.take_at_pause(600).is_empty());
        feed(&mut seg, false, 0.8);
        let first = seg.take_at_pause(600);
        assert_eq!(first.len(), 1);
        feed(&mut seg, true, 1.0);
        feed(&mut seg, false, 0.3);
        assert!(seg.take_at_pause(600).is_empty());
        let rest = seg.take(true);
        assert_eq!(rest.len(), 1);
    }

    #[test]
    fn splits_long_audio_for_short_models() {
        let mut seg = Segmenter::new(false, false, 30_000);
        for _ in 0..6 {
            feed(&mut seg, true, 8.0);
            feed(&mut seg, false, 0.6);
        }
        let chunks = seg.take(true);
        assert!(chunks.len() >= 3);
        assert!(chunks.iter().all(|c| c.len() <= 15 * RATE + FRAME));
    }
}
