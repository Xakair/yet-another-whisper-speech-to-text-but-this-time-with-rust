// HTTP server: control panel + local API (loopback only) + LAN API (token protected) + UDP discovery.
import http from "node:http";
import dgram from "node:dgram";
import os from "node:os";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { timingSafeEqual } from "node:crypto";
import { loadConfig, updateConfig, dataDir, modelsDir } from "./config.js";
import { CATALOG, scanInstalled, invalidateScan, downloadModel, downloadState, cancelDownload, removeModel, rateModels, ensureVad } from "./models.js";
import { Engine } from "./engine.js";

const UI_DIR = fileURLToPath(new URL("../ui/", import.meta.url));
const MAX_BODY = 16000 * 4 * 60 * 30; // 30 minutes of audio
const DISCOVERY_MESSAGE = "speakerss:discover:v1";
export const DISCOVERY_PORT = 47809; // fixed UDP port, independent of each device's HTTP port
const VERSION = "0.1.0";

const isLoopback = (address) => address === "127.0.0.1" || address === "::1" || address === "::ffff:127.0.0.1";

function readBody(req, limit) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let size = 0;
    req.on("data", (chunk) => {
      size += chunk.length;
      if (size > limit) { reject(Object.assign(new Error("Request too large."), { status: 413 })); req.destroy(); }
      else chunks.push(chunk);
    });
    req.on("end", () => resolve(Buffer.concat(chunks)));
    req.on("error", reject);
  });
}

function pcmFromBody(buffer) {
  if (buffer.length % 4 !== 0) throw Object.assign(new Error("Body must be 16 kHz mono Float32 PCM."), { status: 400 });
  const pcm = new Float32Array(buffer.length / 4);
  Buffer.from(pcm.buffer).set(buffer);
  for (let i = 0; i < pcm.length; i++) if (!Number.isFinite(pcm[i])) pcm[i] = 0; else if (pcm[i] > 1) pcm[i] = 1; else if (pcm[i] < -1) pcm[i] = -1;
  return pcm;
}

const tokenMatches = (given, expected) => {
  const a = Buffer.from(String(given ?? ""));
  const b = Buffer.from(expected);
  return a.length === b.length && timingSafeEqual(a, b);
};

export async function listModels(engine) {
  const config = loadConfig();
  const [{ installed, custom, sources, vadPath }, devices, current] = await Promise.all([scanInstalled(), engine.devices(), engine.resolveModel(config).catch(() => null)]);
  const languages = config.language === "auto" ? ["en"] : [config.language];
  const { ratings, picks, gpu, ram } = rateModels(devices, languages);
  return {
    devices, gpu, ram, picks, sources, vadInstalled: Boolean(vadPath), modelsDir: modelsDir(),
    selected: current?.id ?? null,
    models: CATALOG.map((m) => ({
      id: m.id, name: m.name, description: m.description, size: m.size, languages: m.languages, license: m.license,
      recommended: m.recommended, supportsStreaming: m.supportsStreaming, supportsTranslation: m.supportsTranslation, supportsLanguageDetection: m.supportsLanguageDetection,
      benchmark: m.benchmark,
      installed: installed.has(m.id) ? installed.get(m.id) : null,
      download: downloadState(m.id) ?? null,
      rating: ratings.get(m.id),
      pick: picks.includes(m.id),
    })),
    custom: custom.map((c) => ({ id: `file:${c.path}`, ...c })),
  };
}

function lanAddresses() {
  return Object.values(os.networkInterfaces()).flat().filter((i) => i && i.family === "IPv4" && !i.internal);
}

/** Broadcast a discovery probe and collect replies from speakerss devices on the LAN. */
export function discover(timeoutMs = 1500) {
  return new Promise((resolve) => {
    const socket = dgram.createSocket({ type: "udp4", reuseAddr: true });
    const found = new Map();
    const own = new Set(lanAddresses().map((i) => i.address));
    socket.on("message", (msg, rinfo) => {
      try {
        const info = JSON.parse(msg.toString());
        if (info.app !== "speakerss") return;
        const url = `http://${rinfo.address}:${info.port}`;
        found.set(url, { ...info, url, address: rinfo.address, self: own.has(rinfo.address) });
      } catch {}
    });
    socket.on("error", () => {});
    socket.bind(0, () => {
      socket.setBroadcast(true);
      const targets = new Set(["255.255.255.255"]);
      for (const i of lanAddresses()) {
        const ip = i.address.split(".").map(Number);
        const mask = i.netmask.split(".").map(Number);
        targets.add(ip.map((b, k) => (b & mask[k]) | (~mask[k] & 255)).join("."));
      }
      for (const target of targets) socket.send(DISCOVERY_MESSAGE, DISCOVERY_PORT, target);
    });
    setTimeout(() => { socket.close(); resolve([...found.values()]); }, timeoutMs);
  });
}

export async function startServer({ port, host } = {}) {
  const config = loadConfig();
  const engine = new Engine();
  const lanEnabled = config.lan.enabled;
  port ??= config.lan.port;
  host ??= lanEnabled ? "0.0.0.0" : "127.0.0.1";

  const json = (res, status, body) => {
    res.writeHead(status, { "content-type": "application/json", "cache-control": "no-store" });
    res.end(JSON.stringify(body));
  };

  const routes = {
    // ---- LAN API (other devices) ----
    "GET /api/v1/info": async () => {
      const status = await engine.status();
      return { app: "speakerss", version: VERSION, name: loadConfig().lan.name, model: status.model?.name ?? null, device: status.loaded?.device ?? null };
    },
    "POST /api/v1/transcribe": async (req) => {
      const options = JSON.parse(decodeURIComponent(req.headers["x-speakerss-options"] ?? "%7B%7D"));
      const pcm = pcmFromBody(await readBody(req, MAX_BODY));
      const result = await engine.transcribe(pcm, options, { allowRemote: false });
      return { ...result, host: loadConfig().lan.name };
    },
    // ---- local control API ----
    "GET /api/status": async () => ({ ...(await engine.status()), lan: { ...loadConfig().lan, listening: lanEnabled, addresses: lanAddresses().map((i) => i.address) }, token: loadConfig().token, dataDir: dataDir() }),
    "GET /api/config": async () => loadConfig(),
    "POST /api/config": async (req) => {
      const patch = JSON.parse((await readBody(req, 1e6)).toString() || "{}");
      delete patch.token;
      const before = loadConfig();
      const reloadModel = ["modelId", "acceleration"].some((k) => k in patch && patch[k] !== before[k]);
      const after = updateConfig(patch);
      if ("extraModelDirs" in patch) invalidateScan();
      if (reloadModel) await engine.unload();
      return after;
    },
    "GET /api/models": async () => listModels(engine),
    "POST /api/models/rescan": async () => { invalidateScan(); return listModels(engine); },
    "POST /api/models/download": async (req) => {
      const { id } = JSON.parse((await readBody(req, 1e4)).toString());
      const model = CATALOG.find((m) => m.id === id);
      if (!model) throw Object.assign(new Error("Unknown model."), { status: 404 });
      downloadModel(model).then(async () => {
        await ensureVad();
        if (!loadConfig().modelId) updateConfig({ modelId: id });
      }).catch(() => {});
      return { started: true };
    },
    "POST /api/models/cancel": async (req) => { cancelDownload(JSON.parse((await readBody(req, 1e4)).toString()).id); return { ok: true }; },
    "POST /api/models/remove": async (req) => {
      const { id } = JSON.parse((await readBody(req, 1e4)).toString());
      if (engine.loaded?.modelId === id) await engine.unload();
      await removeModel(id);
      if (loadConfig().modelId === id) updateConfig({ modelId: null });
      return { ok: true };
    },
    "POST /api/models/select": async (req) => {
      const { id } = JSON.parse((await readBody(req, 1e4)).toString());
      updateConfig({ modelId: id });
      await engine.unload();
      engine.prepare().catch(() => {});
      return { ok: true };
    },
    "POST /api/prepare": async () => ({ info: await engine.prepare() }),
    "POST /api/transcribe": async (req) => engine.transcribe(pcmFromBody(await readBody(req, MAX_BODY))),
    "GET /api/discover": async () => ({ devices: await discover() }),
    "POST /api/remote/test": async (req) => {
      const { url, token } = JSON.parse((await readBody(req, 1e4)).toString());
      const silence = new Float32Array(16000 * 0.5);
      const info = await fetch(`${url.replace(/\/$/, "")}/api/v1/info`, { signal: AbortSignal.timeout(5000) }).then((r) => r.json());
      const result = await engine.transcribeRemote(silence, { filterSilence: false }, { url, token });
      return { info, ok: true, result };
    },
  };

  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url, "http://localhost");
    const local = isLoopback(req.socket.remoteAddress);
    try {
      if (url.pathname.startsWith("/api/")) {
        const isLanApi = url.pathname.startsWith("/api/v1/");
        if (!local && !isLanApi) return json(res, 403, { error: "Control API is only available on this device." });
        if (!local && url.pathname !== "/api/v1/info" && !tokenMatches((req.headers.authorization ?? "").replace(/^Bearer\s+/i, ""), loadConfig().token)) {
          return json(res, 401, { error: "Wrong or missing pairing token." });
        }
        // Block other websites from driving the local API through the browser.
        const origin = req.headers.origin;
        if (origin && origin !== `http://${req.headers.host}` && !origin.startsWith("file://")) return json(res, 403, { error: "Cross-origin request refused." });
        const handler = routes[`${req.method} ${url.pathname}`];
        if (!handler) return json(res, 404, { error: "Not found." });
        return json(res, 200, await handler(req, url));
      }
      if (!local) return json(res, 403, { error: "Not available over the network." });
      const file = url.pathname === "/" ? "index.html" : url.pathname.slice(1);
      const full = path.join(UI_DIR, path.normalize(file));
      if (!full.startsWith(UI_DIR) || !fs.existsSync(full)) return json(res, 404, { error: "Not found." });
      const types = { ".html": "text/html; charset=utf-8", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml", ".png": "image/png" };
      res.writeHead(200, { "content-type": types[path.extname(full)] ?? "application/octet-stream" });
      fs.createReadStream(full).pipe(res);
    } catch (error) {
      console.error(`[speakerss] ${req.method} ${url.pathname}: ${error.message}`);
      if (!res.headersSent) json(res, error.status ?? 500, { error: error.message });
    }
  });
  server.requestTimeout = 0;

  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(port, host, resolve);
  });

  let udp;
  if (lanEnabled) {
    udp = dgram.createSocket({ type: "udp4", reuseAddr: true });
    udp.on("message", async (msg, rinfo) => {
      if (msg.toString() !== DISCOVERY_MESSAGE) return;
      const status = await engine.status().catch(() => ({}));
      const reply = JSON.stringify({ app: "speakerss", version: VERSION, name: loadConfig().lan.name, port, model: status.model?.name ?? null });
      udp.send(reply, rinfo.port, rinfo.address);
    });
    udp.on("error", (error) => console.warn(`[speakerss] discovery disabled: ${error.message}`));
    udp.bind(DISCOVERY_PORT);
  }

  const address = `http://127.0.0.1:${port}`;
  return {
    engine, port, address, server,
    close: async () => { udp?.close(); server.close(); await engine.unload(); },
  };
}
