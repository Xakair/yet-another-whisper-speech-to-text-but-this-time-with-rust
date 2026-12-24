// Persistent settings and well-known paths.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import crypto from "node:crypto";

const home = os.homedir();

export function dataDir() {
  if (process.env.SPEAKERSS_HOME) return process.env.SPEAKERSS_HOME;
  if (process.platform === "win32") return path.join(process.env.APPDATA ?? path.join(home, "AppData", "Roaming"), "speakerss");
  if (process.platform === "darwin") return path.join(home, "Library", "Application Support", "speakerss");
  return path.join(process.env.XDG_DATA_HOME ?? path.join(home, ".local", "share"), "speakerss");
}

export const modelsDir = () => path.join(dataDir(), "models");

/** Folders where other apps keep transcribe.cpp GGUF models. Used in place, never copied. */
export function knownModelDirs() {
  const appData = process.platform === "win32"
    ? [path.join(home, "AppData", "Roaming")]
    : process.platform === "darwin"
      ? [path.join(home, "Library", "Application Support")]
      : [path.join(home, ".local", "share"), path.join(home, ".config")];
  return [
    { label: "T3 Code", dir: path.join(home, ".t3", "userdata", "speech", "models") },
    ...appData.map((dir) => ({ label: "Handy", dir: path.join(dir, "com.pais.handy", "models") })),
    { label: "Hugging Face cache", dir: path.join(process.env.HF_HOME ?? path.join(home, ".cache", "huggingface"), "hub") },
  ];
}

export const DEFAULTS = {
  modelId: null, // catalog id, or "file:<absolute path>" for a custom GGUF
  acceleration: "auto", // "auto" | "cpu" | "gpu:<device id>"
  language: "auto",
  translateToEnglish: false,
  filterSilence: true,
  removeFillerWords: true,
  customWords: [], // [{ term, aliases: [] }]
  unloadMinutes: 15, // 0 = immediately after use, -1 = never
  extraModelDirs: [],
  engine: { mode: "local", url: "", token: "" }, // where transcription runs
  lan: { enabled: false, port: 47810, name: os.hostname() }, // serve this device to others
  hotkey: "CommandOrControl+Alt+Space",
  autoStopSilenceSeconds: 0, // 0 = off
  output: "paste", // "paste" | "clipboard" | "none"
  microphone: "",
  cleanup: { enabled: false, url: "http://127.0.0.1:11434", model: "" }, // optional Ollama cleanup
};

const file = () => path.join(dataDir(), "config.json");

function merge(base, patch) {
  const out = { ...base };
  for (const [key, value] of Object.entries(patch ?? {})) {
    out[key] = value && typeof value === "object" && !Array.isArray(value) && base[key] && typeof base[key] === "object" && !Array.isArray(base[key])
      ? merge(base[key], value)
      : value;
  }
  return out;
}

let cached;
export function loadConfig() {
  if (cached) return cached;
  let stored = {};
  try { stored = JSON.parse(fs.readFileSync(file(), "utf8")); } catch {}
  cached = merge(DEFAULTS, stored);
  if (!cached.token) {
    cached.token = crypto.randomBytes(9).toString("base64url");
    saveConfig();
  }
  return cached;
}

export function saveConfig() {
  fs.mkdirSync(dataDir(), { recursive: true });
  const tmp = `${file()}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, JSON.stringify(cached, null, 2), { mode: 0o600 });
  fs.renameSync(tmp, file());
}

export function updateConfig(patch) {
  cached = merge(loadConfig(), patch);
  saveConfig();
  return cached;
}
