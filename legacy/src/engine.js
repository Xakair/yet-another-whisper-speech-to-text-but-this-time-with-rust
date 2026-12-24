// Transcription engine: owns the native worker process, routes to a remote device when configured.
import { fork } from "node:child_process";
import { fileURLToPath } from "node:url";
import path from "node:path";
import { loadConfig } from "./config.js";
import { CATALOG, scanInstalled, ensureVad } from "./models.js";
import { removeFillerWords, makeTextCorrector, normalizeCustomWords, cleanupWithOllama } from "./text.js";

const WORKER = fileURLToPath(new URL("./worker.js", import.meta.url));
const SAMPLE_RATE = 16000;

class Worker {
  constructor(env = {}) {
    this.child = fork(WORKER, [], {
      execPath: process.execPath,
      serialization: "advanced",
      stdio: ["ignore", "inherit", "inherit", "ipc"],
      env: { ...process.env, ELECTRON_RUN_AS_NODE: "1", ...env },
    });
    this.pending = null;
    this.queue = Promise.resolve();
    this.ready = new Promise((resolve, reject) => {
      this.child.once("error", reject);
      this.child.on("message", (m) => {
        if (m?.type === "ready") resolve();
        else if (m?.type === "reply" && this.pending) {
          const p = this.pending;
          this.pending = null;
          m.ok ? p.resolve(m) : p.reject(new Error(m.error));
        }
      });
    });
    this.child.once("exit", (code, signal) => {
      this.dead = true;
      this.pending?.reject(new Error(`Speech process exited (${signal ?? code}).`));
      this.pending = null;
    });
  }
  /** Requests are serialized: the native side handles one at a time. */
  send(message) {
    const run = this.queue.then(async () => {
      await this.ready;
      if (this.dead) throw new Error("Speech process is not running.");
      return new Promise((resolve, reject) => {
        this.pending = { resolve, reject };
        this.child.send(message, (error) => { if (error) { this.pending = null; reject(error); } });
      });
    });
    this.queue = run.catch(() => {});
    return run;
  }
  kill() {
    this.dead = true;
    try { this.child.kill("SIGKILL"); } catch {}
  }
}

/** transcribe.cpp wants the GGUF's exact language spelling (e.g. "de-DE"). */
function nativeLanguage(advertised, language) {
  if (!language || language === "auto") return undefined;
  const tag = (v) => v.toLowerCase().replaceAll("_", "-");
  const wanted = tag(language);
  return advertised.find((e) => e === language) ?? advertised.find((e) => tag(e) === wanted)
    ?? advertised.find((e) => tag(e).split("-", 1)[0] === wanted) ?? language;
}

const LANGUAGE_NAMES = { english: "en", german: "de", french: "fr", polish: "pl", spanish: "es", portuguese: "pt", italian: "it", russian: "ru" };
/** Detected language may come back as a code ("en", "en-US") or a name ("English"). */
function normalizeDetected(value) {
  if (!value) return undefined;
  const v = value.trim().toLowerCase();
  return LANGUAGE_NAMES[v] ?? (/^[a-z]{2,3}([-_].*)?$/.test(v) ? v.split(/[-_]/)[0] : undefined);
}

export class Engine {
  constructor() {
    this.loaded = null; // { key, worker, info, path, modelId }
    this.unloadTimer = null;
    this.busy = 0;
    this.lastResult = null;
    this.devicesPromise = null;
  }

  /** GPU/CPU devices transcribe.cpp can use (cached; discovery spawns a short-lived process). */
  devices() {
    this.devicesPromise ??= (async () => {
      const worker = new Worker();
      try {
        return (await Promise.race([worker.send({ kind: "discover" }), new Promise((_, r) => setTimeout(() => r(new Error("Device discovery timed out.")), 20000))])).devices;
      } finally {
        worker.kill();
      }
    })().catch((error) => { this.devicesPromise = null; console.warn(`[speakerss] ${error.message}`); return []; });
    return this.devicesPromise;
  }

  async resolveModel(config = loadConfig()) {
    const { installed, custom } = await scanInstalled();
    let id = config.modelId;
    if (id?.startsWith("file:")) {
      const file = id.slice(5);
      const entry = custom.find((c) => c.path === file);
      return { id, path: file, name: entry?.name ?? path.basename(file), catalog: null };
    }
    if (!id || !installed.has(id)) {
      // Fall back to the best installed model: catalog-recommended first, then anything.
      id = CATALOG.find((m) => m.recommended && installed.has(m.id))?.id ?? CATALOG.find((m) => installed.has(m.id))?.id;
      if (!id && custom[0]) return { id: `file:${custom[0].path}`, path: custom[0].path, name: custom[0].name, catalog: null };
    }
    if (!id) return null;
    const catalog = CATALOG.find((m) => m.id === id);
    return { id, path: installed.get(id).path, name: catalog.name, catalog };
  }

  async load(model, acceleration) {
    const key = `${model.path}|${acceleration}`;
    if (this.loaded?.key === key && !this.loaded.worker.dead) return this.loaded;
    await this.unload();
    const worker = new Worker(acceleration === "cpu" ? { TRANSCRIBE_BACKENDS: "cpu" } : {});
    try {
      const { info } = await worker.send({ kind: "load", path: model.path, acceleration });
      this.loaded = { key, worker, info, path: model.path, modelId: model.id, acceleration };
      return this.loaded;
    } catch (error) {
      worker.kill();
      throw error;
    }
  }

  async unload() {
    clearTimeout(this.unloadTimer);
    this.loaded?.worker.kill();
    this.loaded = null;
  }

  scheduleUnload() {
    clearTimeout(this.unloadTimer);
    const minutes = loadConfig().unloadMinutes;
    if (minutes < 0 || !this.loaded) return;
    this.unloadTimer = setTimeout(() => { if (!this.busy) this.unload(); else this.scheduleUnload(); }, minutes * 60000);
    this.unloadTimer.unref?.();
  }

  /** Preload so the first dictation is instant. */
  async prepare() {
    const config = loadConfig();
    if (config.engine.mode === "remote") return null;
    const model = await this.resolveModel(config);
    if (!model) throw new Error("No speech model installed. Download one from the Models tab.");
    const loaded = await this.loadWithFallback(model, config.acceleration);
    this.scheduleUnload();
    return loaded.info;
  }

  async loadWithFallback(model, acceleration) {
    try {
      return await this.load(model, acceleration);
    } catch (error) {
      if (acceleration !== "auto") throw error;
      console.warn(`[speakerss] GPU load failed (${error.message}); retrying on CPU.`);
      return await this.load(model, "cpu");
    }
  }

  /**
   * Transcribe 16 kHz mono Float32 PCM.
   * `options` override saved settings (used when a remote client sends its preferences).
   */
  async transcribe(pcm, options = {}, { allowRemote = true } = {}) {
    const config = loadConfig();
    const opts = {
      language: options.language ?? config.language,
      translateToEnglish: options.translateToEnglish ?? config.translateToEnglish,
      filterSilence: options.filterSilence ?? config.filterSilence,
      removeFillerWords: options.removeFillerWords ?? config.removeFillerWords,
      customWords: options.customWords ?? config.customWords,
    };
    let result;
    if (allowRemote && config.engine.mode === "remote" && config.engine.url) {
      try {
        result = await this.transcribeRemote(pcm, opts, config.engine);
      } catch (error) {
        const local = await this.resolveModel(config).catch(() => null);
        if (!local) throw new Error(`Remote device failed (${error.message}) and no local model is installed.`);
        console.warn(`[speakerss] Remote failed (${error.message}); falling back to local model.`);
        result = { ...(await this.transcribeLocal(pcm, opts, config)), fallback: error.message };
      }
    } else {
      result = await this.transcribeLocal(pcm, opts, config);
    }
    if (config.cleanup.enabled && allowRemote) result.text = await cleanupWithOllama(result.text, config.cleanup);
    this.lastResult = { ...result, at: Date.now() };
    return result;
  }

  async transcribeLocal(pcm, opts, config) {
    if (pcm.length === 0) return { text: "", via: "local" };
    const model = await this.resolveModel(config);
    if (!model) throw new Error("No speech model installed. Download one from the Models tab.");
    this.busy++;
    try {
      let loaded = await this.loadWithFallback(model, config.acceleration);
      const info = loaded.info;
      const language = info.languages.length === 1 ? info.languages[0] : opts.language;
      const translate = opts.translateToEnglish && info.supportsTranslation && language !== "en";
      const dictionary = normalizeCustomWords(opts.customWords);
      const terms = dictionary.map((d) => d.term);
      const useVocabulary = info.supportsVocabulary && !translate && terms.length > 0;
      const hint = nativeLanguage(info.languages, language);
      const nativeOptions = {
        timestamps: "none",
        ...(hint ? { language: hint } : {}),
        ...(translate ? { task: "translate", targetLanguage: "en" } : {}),
        ...(useVocabulary ? { vocabulary: terms } : {}),
      };
      const vadPath = opts.filterSilence || !info.supportsLongForm ? await ensureVad() : undefined;
      const send = (l) => l.worker.send({ kind: "transcribe", pcm, options: nativeOptions, filterSilence: opts.filterSilence, vadPath });
      let reply;
      try {
        reply = await send(loaded);
      } catch (error) {
        if (config.acceleration !== "auto" || info.backend.toLowerCase() === "cpu") throw error;
        console.warn(`[speakerss] GPU inference failed (${error.message}); retrying on CPU.`);
        loaded = await this.load(model, "cpu");
        reply = await send(loaded);
      }
      let text = makeTextCorrector(useVocabulary ? [] : terms, dictionary)(reply.text);
      const spoken = translate ? "en" : language !== "auto" ? language : normalizeDetected(reply.language);
      if (opts.removeFillerWords) text = removeFillerWords(text, spoken);
      return {
        text: text.trim(),
        via: "local",
        model: model.name,
        backend: loaded.info.backend,
        device: loaded.info.device,
        inputSeconds: reply.inputSeconds,
        keptSeconds: reply.keptSeconds,
        usedVad: reply.usedVad,
        language: spoken,
        ms: reply.ms,
      };
    } finally {
      this.busy--;
      this.scheduleUnload();
    }
  }

  async transcribeRemote(pcm, opts, remote) {
    const url = `${remote.url.replace(/\/$/, "")}/api/v1/transcribe`;
    const response = await fetch(url, {
      method: "POST",
      headers: {
        "content-type": "application/octet-stream",
        authorization: `Bearer ${remote.token}`,
        "x-speakerss-options": encodeURIComponent(JSON.stringify(opts)),
      },
      body: Buffer.from(pcm.buffer, pcm.byteOffset, pcm.byteLength),
      signal: AbortSignal.timeout(Math.ceil(Math.max(30000, (pcm.length / SAMPLE_RATE) * 4000))),
    });
    const body = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(body.error ?? `HTTP ${response.status}`);
    return { ...body, via: `remote (${body.host ?? new URL(url).host})` };
  }

  async status() {
    const config = loadConfig();
    const model = await this.resolveModel(config).catch(() => null);
    return {
      engine: config.engine.mode,
      model: model && { id: model.id, name: model.name },
      loaded: this.loaded && { modelId: this.loaded.modelId, backend: this.loaded.info.backend, device: this.loaded.info.device, languages: this.loaded.info.languages, supportsTranslation: this.loaded.info.supportsTranslation },
      busy: this.busy > 0,
      lastResult: this.lastResult,
    };
  }
}
