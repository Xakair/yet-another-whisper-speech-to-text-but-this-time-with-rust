// Isolated native inference process (a crash or hang in native code cannot take
// down the app). Modeled on T3 Code's speech worker. Talks over Node IPC.
import { createSpeechAudio } from "./audio.js";

const speech = await import("transcribe-cpp");
let model;
let vadModel;
let vad;

const reply = (payload) => process.send({ type: "reply", ...payload });

async function ensureVad(vadPath) {
  if (vad) return true;
  try {
    vadModel = await speech.TranscribeModel.load(vadPath, { backend: "cpu" });
    if (vadModel.vadInfo.sampleRate !== 16000 || vadModel.vadInfo.frameSamples !== 512) throw new Error("Unsupported Silero model frames.");
    vad = vadModel.createVadSession({ nThreads: 1 });
    return true;
  } catch (error) {
    vad?.dispose();
    vadModel?.dispose();
    vad = vadModel = undefined;
    console.warn(`[speakerss] Silero VAD unavailable (${error.message}); using raw audio with bounded chunks.`);
    return false;
  }
}

async function transcribeAll(pcm, options, filterSilence, vadPath) {
  const longForm = model.supports("long_form");
  // VAD is needed to cut silence, and to find good chunk boundaries for models
  // that cannot take long audio in one pass.
  let useVad = Boolean(vadPath) && (filterSilence || !longForm) && (await ensureVad(vadPath));
  const audio = createSpeechAudio({ frameSamples: 512, filterSilence: useVad && filterSilence, nativeStreaming: false, longForm, maxAudioMs: model.capabilities.maxAudioMs });
  audio.append(pcm);
  const frames = Math.ceil(pcm.length / 512);
  if (useVad) {
    try {
      await vad.streamReset();
      const fed = await vad.streamFeed(pcm);
      audio.score(fed.firstFrame, fed.probs);
      const tail = await vad.streamFlush();
      audio.score(tail.firstFrame, tail.probs);
    } catch (error) {
      console.warn(`[speakerss] VAD failed (${error.message}); transcribing raw audio.`);
      useVad = false;
    }
  }
  const chunker = useVad ? audio : createSpeechAudio({ frameSamples: 512, filterSilence: false, nativeStreaming: false, longForm, maxAudioMs: model.capabilities.maxAudioMs });
  if (!useVad) {
    chunker.append(pcm);
    chunker.score(0, new Array(frames).fill(1));
  }
  const texts = [];
  let detected = "";
  const run = async (chunk) => {
    try {
      const result = await model.transcribe(chunk, options);
      texts.push(result.text);
      detected ||= result.language ?? "";
    } catch (error) {
      const name = error?.constructor?.name;
      if ((name !== "OutputTruncated" && name !== "InputTooLong") || chunk.length <= 4000) throw error;
      const middle = Math.floor(chunk.length / 2);
      await run(chunk.subarray(0, middle));
      await run(chunk.subarray(middle));
    }
  };
  const chunks = chunker.take(true);
  for (const chunk of chunks) if (chunk.length) await run(chunk);
  const kept = chunks.reduce((n, c) => n + c.length, 0) / 16000;
  return { text: texts.map((t) => t.trim()).filter(Boolean).join(" "), language: detected, inputSeconds: pcm.length / 16000, keptSeconds: kept, usedVad: useVad };
}

process.on("message", async (message) => {
  try {
    if (message.kind === "discover") {
      const devices = await speech.getAvailableBackendsAsync();
      reply({ ok: true, devices: devices.map((d) => ({ id: JSON.stringify([d.kind, d.deviceId ?? d.name]), kind: d.kind, type: d.deviceType, name: d.description || d.name, memoryTotal: d.memoryTotal, memoryFree: d.memoryFree })) });
    } else if (message.kind === "load") {
      let device;
      if (message.acceleration.startsWith("gpu:")) {
        device = (await speech.getAvailableBackendsAsync()).find((d) => (d.deviceType === "gpu" || d.deviceType === "igpu") && JSON.stringify([d.kind, d.deviceId ?? d.name]) === message.acceleration.slice(4));
        if (!device) throw new Error("The selected GPU is unavailable.");
      }
      model = await speech.TranscribeModel.load(message.path, device ? { device } : { backend: message.acceleration });
      if (!model.roles.includes("asr")) throw new Error(`This GGUF is not a speech-recognition model (roles: ${model.roles.join(", ")}).`);
      const caps = model.capabilities;
      reply({ ok: true, info: { backend: model.backend, device: model.device?.description || model.device?.name, arch: model.arch, variant: model.variant, languages: caps.languages, supportsStreaming: caps.supportsStreaming, supportsTranslation: caps.supportsTranslate, supportsLanguageDetection: caps.supportsLanguageDetect, supportsLongForm: model.supports("long_form"), supportsVocabulary: model.supports("vocabulary") } });
    } else if (message.kind === "transcribe") {
      const started = performance.now();
      const result = await transcribeAll(new Float32Array(message.pcm), message.options, message.filterSilence, message.vadPath);
      reply({ ok: true, ...result, ms: Math.round(performance.now() - started) });
    }
  } catch (error) {
    reply({ ok: false, error: error instanceof Error ? error.message : String(error) });
  }
});
// Native teardown during in-flight inference can segfault; just die.
process.on("disconnect", () => process.kill(process.pid, "SIGKILL"));
process.send({ type: "ready" });
