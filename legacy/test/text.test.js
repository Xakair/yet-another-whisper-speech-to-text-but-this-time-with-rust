import { test } from "node:test";
import assert from "node:assert/strict";
import { removeFillerWords, makeTextCorrector, normalizeCustomWords } from "../src/text.js";
import { createSpeechAudio } from "../src/audio.js";

test("removes fillers and fixes capitalization", () => {
  assert.equal(removeFillerWords("Hello. Um, this is, uh, a test.", "en"), "Hello. This is, a test.");
  assert.equal(removeFillerWords("Hmm we should go", undefined), "We should go");
  assert.equal(removeFillerWords("Comprei um carro", "pt"), "Comprei um carro"); // "um" is a word in Portuguese
});

test("custom words fix near misses and aliases", () => {
  const dict = normalizeCustomWords([{ term: "Kubernetes", aliases: ["cube and eighties"] }, "Qwen"]);
  const fix = makeTextCorrector(dict.map((d) => d.term), dict);
  assert.equal(fix("deploy it to cube and eighties"), "deploy it to Kubernetes");
  assert.equal(fix("we run kubernetis here"), "we run Kubernetes here");
});

test("silence is cut around speech", () => {
  const audio = createSpeechAudio({ frameSamples: 512, filterSilence: true, nativeStreaming: false, longForm: true, maxAudioMs: 0 });
  const frames = 300;
  audio.append(new Float32Array(frames * 512));
  const probs = Array.from({ length: frames }, (_, i) => (i >= 100 && i < 150 ? 0.9 : 0.01));
  audio.score(0, probs);
  const kept = audio.take(true).reduce((n, c) => n + c.length, 0) / 16000;
  assert.ok(kept > 1.6 && kept < 3, `kept ${kept}s of ${(frames * 512) / 16000}s`);
});
