// Model catalog, discovery of models already on disk, downloads and device-fit recommendations.
import fs from "node:fs";
import fsp from "node:fs/promises";
import path from "node:path";
import os from "node:os";
import crypto from "node:crypto";
import { createRequire } from "node:module";
import { knownModelDirs, modelsDir, loadConfig } from "./config.js";

const require = createRequire(import.meta.url);
export const CATALOG = require("./catalog.json");

export const SILERO_VAD = {
  id: "handy-computer/silero-vad-v6.2-gguf",
  revision: "97bbd75179f535e4708bccdf61e9278b8b60dfc7",
  filename: "silero-vad-v6.2-F32.gguf",
  size: 1241056,
  sha256: "0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6",
};

const byFile = new Map([...CATALOG, SILERO_VAD].map((m) => [`${m.filename}:${m.size}`, m]));
const MAX_DEPTH = 6;
const MAX_ENTRIES = 20000;

async function walk(root, visit) {
  const stack = [{ dir: root, depth: 0 }];
  let seen = 0;
  while (stack.length && seen < MAX_ENTRIES) {
    const { dir, depth } = stack.pop();
    let entries;
    try { entries = await fsp.readdir(dir, { withFileTypes: true }); } catch { continue; }
    for (const entry of entries) {
      if (++seen > MAX_ENTRIES) break;
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) { if (depth < MAX_DEPTH && entry.name !== "blobs") stack.push({ dir: full, depth: depth + 1 }); continue; }
      if (!entry.name.toLowerCase().endsWith(".gguf")) continue;
      try {
        const stat = await fsp.stat(full); // follows HF snapshot symlinks
        if (stat.isFile()) await visit(full, stat.size, entry.name);
      } catch {}
    }
  }
}

let scanCache;
/** Finds catalog models (and custom GGUFs in user folders) without copying anything. */
export async function scanInstalled({ fresh = false } = {}) {
  if (scanCache && !fresh && Date.now() - scanCache.at < 15000) return scanCache.result;
  const config = loadConfig();
  const sources = [
    { label: "speakerss", dir: modelsDir(), custom: true },
    ...knownModelDirs().map((s) => ({ ...s, custom: false })),
    ...config.extraModelDirs.map((dir) => ({ label: "Your folder", dir, custom: true })),
  ];
  const installed = new Map(); // catalog id -> { path, source }
  const custom = new Map(); // path -> { path, size, name, source }
  let vadPath;
  for (const source of sources) {
    await walk(source.dir, async (file, size, name) => {
      if (name.endsWith(".part")) return;
      const known = byFile.get(`${name}:${size}`);
      if (known === SILERO_VAD) { vadPath ??= file; return; }
      if (known) { if (!installed.has(known.id)) installed.set(known.id, { path: file, source: source.label }); return; }
      if (source.custom && !/silero|vad/i.test(name)) custom.set(file, { path: file, size, name: name.replace(/\.gguf$/i, ""), source: source.label });
    });
  }
  const result = { installed, custom: [...custom.values()], vadPath, sources: sources.map((s) => ({ label: s.label, dir: s.dir, exists: fs.existsSync(s.dir) })) };
  scanCache = { at: Date.now(), result };
  return result;
}
export const invalidateScan = () => { scanCache = undefined; };

// ---------- downloads ----------
const downloads = new Map(); // id -> { downloaded, size, state, error, controller }

export function downloadState(id) {
  const d = downloads.get(id);
  return d && { downloaded: d.downloaded, size: d.size, state: d.state, error: d.error };
}

async function sha256(file) {
  const hash = crypto.createHash("sha256");
  for await (const chunk of fs.createReadStream(file, { highWaterMark: 4 << 20 })) hash.update(chunk);
  return hash.digest("hex");
}

/** Resumable download with SHA-256 verification. Resolves to the final path. */
export function downloadModel(model) {
  const existing = downloads.get(model.id);
  if (existing?.promise && existing.state !== "error") return existing.promise;
  const controller = new AbortController();
  const job = { downloaded: 0, size: model.size, state: "downloading", controller };
  downloads.set(model.id, job);
  job.promise = (async () => {
    const dir = modelsDir();
    await fsp.mkdir(dir, { recursive: true });
    const finalPath = path.join(dir, model.filename);
    const partial = `${finalPath}.part`;
    const url = `https://huggingface.co/${model.id}/resolve/${model.revision}/${model.filename}`;
    for (let attempt = 1; attempt <= 4; attempt++) {
      let offset = 0;
      try { offset = (await fsp.stat(partial)).size; } catch {}
      if (offset > model.size) { await fsp.rm(partial, { force: true }); offset = 0; }
      if (offset === model.size) break;
      try {
        const response = await fetch(url, { headers: offset ? { Range: `bytes=${offset}-` } : {}, signal: controller.signal });
        const resumed = offset > 0 && response.status === 206;
        if (!resumed && response.status !== 200) throw new Error(`HTTP ${response.status}`);
        if (!resumed) offset = 0;
        job.downloaded = offset;
        const out = fs.createWriteStream(partial, { flags: resumed ? "a" : "w" });
        try {
          for await (const chunk of response.body) {
            job.downloaded += chunk.byteLength;
            if (!out.write(chunk)) await new Promise((r) => out.once("drain", r));
          }
        } finally {
          await new Promise((r) => out.end(r));
        }
      } catch (error) {
        if (controller.signal.aborted) throw new Error("Download cancelled.");
        if (attempt === 4) throw error;
        await new Promise((r) => setTimeout(r, 1500 * attempt));
      }
    }
    job.state = "verifying";
    if ((await fsp.stat(partial)).size !== model.size || (await sha256(partial)) !== model.sha256) {
      await fsp.rm(partial, { force: true });
      throw new Error("Downloaded file failed SHA-256 verification.");
    }
    await fsp.rename(partial, finalPath);
    job.state = "done";
    invalidateScan();
    return finalPath;
  })();
  job.promise.catch((error) => { job.state = "error"; job.error = error.message; }).finally(() => {
    if (job.state === "done") downloads.delete(model.id);
  });
  return job.promise;
}

export function cancelDownload(id) {
  downloads.get(id)?.controller.abort();
  downloads.delete(id);
}

/** Make sure Silero VAD is present (tiny; auto-downloaded on first use). */
export async function ensureVad() {
  const { vadPath } = await scanInstalled();
  if (vadPath) return vadPath;
  try { return await downloadModel(SILERO_VAD); } catch { return undefined; }
}

export async function removeModel(id) {
  const { installed } = await scanInstalled({ fresh: true });
  const entry = installed.get(id);
  if (!entry) return;
  // Only delete files we own; models borrowed from T3/Handy/HF are left alone.
  if (!path.resolve(entry.path).startsWith(path.resolve(modelsDir()))) throw new Error(`This model belongs to ${entry.source}; remove it there.`);
  await fsp.rm(entry.path, { force: true });
  invalidateScan();
}

// ---------- device fit ----------
/**
 * Rates every catalog model for this machine using Handy's published benchmarks
 * (seconds to transcribe 30 s of audio, word error rate per language).
 */
export function rateModels(devices, languages) {
  const ram = os.totalmem();
  const gpus = devices.filter((d) => d.type === "gpu" || d.type === "igpu").sort((a, b) => (b.type === "gpu") - (a.type === "gpu") || b.memoryTotal - a.memoryTotal);
  const gpu = gpus[0];
  const lang = languages[0] ?? "en";
  const ratings = new Map();
  for (const model of CATALOG) {
    const need = model.size * 1.25 + 300e6;
    const onGpu = gpu && (gpu.memoryTotal === 0 || need <= gpu.memoryTotal * 0.85);
    const tier = onGpu ? "accelerated" : "cpu";
    const seconds = model.benchmark?.secondsPer30s?.[tier];
    const fitsRam = need <= ram * 0.6;
    const error = model.benchmark?.accuracy?.[lang]?.errorPercent;
    const speaks = languages.every((l) => model.languages.includes(l));
    let fit;
    if (!onGpu && !fitsRam) fit = "too-big";
    else if (seconds == null) fit = "unknown";
    else if (seconds <= 2.5) fit = "fast";
    else if (seconds <= 8) fit = "good";
    else if (seconds <= 16) fit = "slow";
    else fit = "too-slow";
    ratings.set(model.id, { tier, seconds, fit, error, grade: model.benchmark?.accuracy?.[lang]?.grade, speaks, device: onGpu ? gpu.name : "CPU" });
  }
  // Best picks: language-capable, runs comfortably, ranked by accuracy with a speed penalty.
  const candidates = CATALOG.filter((m) => {
    const r = ratings.get(m.id);
    return r.speaks && (r.fit === "fast" || r.fit === "good") && r.error != null;
  }).map((m) => {
    const r = ratings.get(m.id);
    return { id: m.id, score: r.error + Math.max(0, r.seconds - 1.5) * 0.35 + m.size / 4e9 };
  }).sort((a, b) => a.score - b.score);
  const picks = candidates.slice(0, 3).map((c) => c.id);
  return { ratings, picks, gpu: gpu ?? null, ram, language: lang };
}
