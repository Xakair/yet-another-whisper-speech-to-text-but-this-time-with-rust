#!/usr/bin/env node
// speakerss CLI
//   speakerss serve [--lan] [--port N]     run headless (e.g. on a GPU box others offload to)
//   speakerss transcribe <file.wav>        transcribe a file with the current settings
//   speakerss models                       list models, what's installed, and what fits this device
//   speakerss download <model id>          download a catalog model
//   speakerss token                        print the pairing token for LAN clients
import fs from "node:fs";
import os from "node:os";
import { loadConfig, updateConfig } from "./config.js";
import { CATALOG, downloadModel, ensureVad, downloadState } from "./models.js";
import { Engine } from "./engine.js";
import { decodeWav } from "./wav.js";
import { startServer, listModels } from "./server.js";

const [command = "help", ...args] = process.argv.slice(2);
const flag = (name) => args.includes(`--${name}`);
const option = (name) => { const i = args.indexOf(`--${name}`); return i >= 0 ? args[i + 1] : undefined; };
const gb = (n) => `${(n / 1e9).toFixed(n < 1e9 ? 2 : 1)} GB`;

if (command === "serve") {
  if (flag("lan")) updateConfig({ lan: { enabled: true } });
  const port = option("port") ? Number(option("port")) : undefined;
  const app = await startServer({ port });
  const config = loadConfig();
  console.log(`speakerss listening on ${app.address}`);
  if (config.lan.enabled) {
    const ips = Object.values(os.networkInterfaces()).flat().filter((i) => i?.family === "IPv4" && !i.internal).map((i) => `http://${i.address}:${app.port}`);
    console.log(`LAN offload enabled as "${config.lan.name}": ${ips.join(", ")}`);
    console.log(`Pairing token: ${config.token}`);
  }
  app.engine.prepare().then((info) => info && console.log(`Model ready on ${info.backend} (${info.device ?? "?"})`)).catch((e) => console.warn(e.message));
} else if (command === "transcribe") {
  const file = args.find((a) => !a.startsWith("--"));
  if (!file) throw new Error("Usage: speakerss transcribe <file.wav>");
  const engine = new Engine();
  const pcm = decodeWav(fs.readFileSync(file));
  const result = await engine.transcribe(pcm, { filterSilence: flag("no-vad") ? false : undefined });
  console.log(result.text);
  console.error(`[${result.via} · ${result.model ?? ""} · ${result.backend ?? ""} · ${result.inputSeconds?.toFixed(1)}s audio → ${result.keptSeconds?.toFixed(1)}s after silence cut · ${result.ms} ms]`);
  await engine.unload();
} else if (command === "models") {
  const engine = new Engine();
  const data = await listModels(engine);
  console.log(`Device: ${data.gpu ? `${data.gpu.name} (${gb(data.gpu.memoryTotal)})` : "CPU only"} · RAM ${gb(data.ram)}`);
  for (const m of data.models.filter((m) => m.installed || m.pick || flag("all"))) {
    const r = m.rating;
    console.log(`${m.pick ? "★" : " "} ${m.installed ? "✓" : " "} ${m.id.padEnd(58)} ${gb(m.size).padStart(8)}  ${r.fit.padEnd(8)} ${r.seconds ?? "?"}s/30s  err ${r.error ?? "?"}%${m.installed ? `  [${m.installed.source}]` : ""}`);
  }
  for (const c of data.custom) console.log(`  ✓ ${c.id}`);
  console.log("★ = recommended for this device, ✓ = installed. Use --all to list the whole catalog.");
  process.exit(0);
} else if (command === "download") {
  const model = CATALOG.find((m) => m.id === args[0] || m.id.endsWith(`/${args[0]}`));
  if (!model) throw new Error("Unknown model id. See `speakerss models --all`.");
  const timer = setInterval(() => { const s = downloadState(model.id); if (s) process.stderr.write(`\r${s.state} ${gb(s.downloaded)} / ${gb(s.size)}   `); }, 500);
  const file = await downloadModel(model);
  await ensureVad();
  clearInterval(timer);
  if (!loadConfig().modelId) updateConfig({ modelId: model.id });
  console.log(`\nSaved ${file}`);
} else if (command === "token") {
  console.log(loadConfig().token);
} else {
  console.log(fs.readFileSync(new URL(import.meta.url), "utf8").split("\n").slice(1, 8).map((l) => l.replace(/^\/\/ ?/, "")).join("\n"));
}
