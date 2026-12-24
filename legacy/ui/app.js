// speakerss control panel. Works in the desktop app and in a plain browser at http://127.0.0.1:47810.
const $ = (id) => document.getElementById(id);
const bridge = window.speakerss; // present only inside the desktop app
const api = async (path, body) => {
  const init = body === undefined ? {} : body instanceof ArrayBuffer || ArrayBuffer.isView(body)
    ? { method: "POST", body, headers: { "content-type": "application/octet-stream" } }
    : { method: "POST", body: JSON.stringify(body), headers: { "content-type": "application/json" } };
  const response = await fetch(path, init);
  const data = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(data.error ?? `HTTP ${response.status}`);
  return data;
};
const toast = (text) => { const t = $("toast"); t.textContent = text; t.classList.add("show"); clearTimeout(toast.timer); toast.timer = setTimeout(() => t.classList.remove("show"), 3500); };
const gb = (n) => (n >= 1e9 ? `${(n / 1e9).toFixed(1)} GB` : `${Math.round(n / 1e6)} MB`);
const langName = (() => { const names = new Intl.DisplayNames(["en"], { type: "language" }); return (code) => { try { return names.of(code); } catch { return code; } }; })();
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);

let config;
let modelsData;
let status;

// ---------------- tabs ----------------
for (const button of document.querySelectorAll(".tabs button")) {
  button.onclick = () => {
    for (const b of document.querySelectorAll(".tabs button")) b.setAttribute("aria-selected", String(b === button));
    for (const s of document.querySelectorAll(".tab")) s.classList.toggle("active", s.id === `tab-${button.dataset.tab}`);
    if (button.dataset.tab === "models") refreshModels();
    if (button.dataset.tab === "network") renderNetwork();
  };
}

// ---------------- status ----------------
async function refreshStatus() {
  try {
    status = await api("/api/status");
    const dot = $("engineDot");
    dot.className = `dot ${status.busy ? "busy" : status.model || status.engine === "remote" ? "ok" : "err"}`;
    $("engineLine").textContent = status.engine === "remote"
      ? `Remote: ${config?.engine.url || "not set"}`
      : status.model
        ? `${status.model.name}${status.loaded ? ` · ${status.loaded.device ?? status.loaded.backend}` : " · not loaded"}`
        : "No model installed";
  } catch {
    $("engineDot").className = "dot err";
    $("engineLine").textContent = "Server not reachable";
  }
}

// ---------------- recording ----------------
const WORKLET = `class Tap extends AudioWorkletProcessor { process(inputs) { const ch = inputs[0][0]; if (ch) this.port.postMessage(ch.slice(0)); return true; } } registerProcessor("tap", Tap);`;
let rec = null; // { stream, ctx, node, chunks, started, lastVoice, heardVoice }
let busy = false;

async function startRecording() {
  if (rec || busy) return;
  try {
    const stream = await navigator.mediaDevices.getUserMedia({
      audio: { deviceId: config.microphone ? { exact: config.microphone } : undefined, channelCount: 1, echoCancellation: false, noiseSuppression: true, autoGainControl: true },
    });
    const ctx = new AudioContext({ sampleRate: 16000 });
    await ctx.audioWorklet.addModule(URL.createObjectURL(new Blob([WORKLET], { type: "text/javascript" })));
    const source = ctx.createMediaStreamSource(stream);
    const node = new AudioWorkletNode(ctx, "tap");
    rec = { stream, ctx, node, chunks: [], started: performance.now(), lastVoice: performance.now(), heardVoice: false, level: 0 };
    node.port.onmessage = ({ data }) => {
      rec.chunks.push(data);
      let sum = 0;
      for (const v of data) sum += v * v;
      const rms = Math.sqrt(sum / data.length);
      rec.level = Math.max(rms, rec.level * 0.85);
      if (rms > 0.015) { rec.lastVoice = performance.now(); rec.heardVoice = true; }
      const limit = Number(config.autoStopSilenceSeconds) * 1000;
      if (limit > 0 && rec.heardVoice && performance.now() - rec.lastVoice > limit) stopRecording();
    };
    source.connect(node);
    $("recordBtn").classList.add("on");
    bridge?.setStatus("recording");
    drawMeter();
  } catch (error) {
    rec = null;
    setState(`Microphone error: ${error.message}`);
    bridge?.setStatus("error");
  }
}

function drawMeter() {
  const canvas = $("meter");
  const g = canvas.getContext("2d");
  const history = [];
  const color = getComputedStyle(document.documentElement).getPropertyValue("--accent");
  const frame = () => {
    if (!rec) { g.clearRect(0, 0, canvas.width, canvas.height); return; }
    history.push(Math.min(1, rec.level * 6));
    if (history.length > 80) history.shift();
    g.clearRect(0, 0, canvas.width, canvas.height);
    g.fillStyle = color;
    history.forEach((v, i) => { const h = Math.max(2, v * canvas.height); g.fillRect(i * 4, (canvas.height - h) / 2, 2.5, h); });
    setState(`Recording ${((performance.now() - rec.started) / 1000).toFixed(1)} s`);
    requestAnimationFrame(frame);
  };
  frame();
}

async function stopRecording() {
  if (!rec) return;
  const { stream, ctx, chunks } = rec;
  rec = null;
  stream.getTracks().forEach((t) => t.stop());
  await ctx.close();
  $("recordBtn").classList.remove("on");
  const length = chunks.reduce((n, c) => n + c.length, 0);
  const pcm = new Float32Array(length);
  let at = 0;
  for (const c of chunks) { pcm.set(c, at); at += c.length; }
  await transcribe(pcm, "Microphone");
}

async function transcribe(pcm, label) {
  if (pcm.length < 1600) { setState("Too short"); bridge?.setStatus("idle"); return; }
  busy = true;
  $("recordBtn").classList.add("wait");
  setState("Transcribing…");
  bridge?.setStatus("transcribing");
  try {
    const result = await api("/api/transcribe", pcm.buffer);
    $("result").value = result.text;
    const cut = result.inputSeconds && result.keptSeconds != null ? ` · ${result.inputSeconds.toFixed(1)}s → ${result.keptSeconds.toFixed(1)}s after silence cut` : "";
    $("stats").textContent = `${result.via}${result.model ? ` · ${result.model}` : ""}${result.device ? ` · ${result.device}` : ""}${cut}${result.ms ? ` · ${result.ms} ms` : ""}${result.fallback ? " · remote failed, used local" : ""}`;
    setState(result.text ? "Done" : "Nothing heard");
    addHistory(result.text, label);
    if (result.text) bridge?.deliver(result.text, config.output);
    bridge?.setStatus("idle");
  } catch (error) {
    setState(`Failed: ${error.message}`);
    bridge?.setStatus("error");
  } finally {
    busy = false;
    $("recordBtn").classList.remove("wait");
    refreshStatus();
  }
}

const setState = (text) => { $("recState").textContent = text; };
const toggle = () => (rec ? stopRecording() : startRecording());
$("recordBtn").onclick = toggle;
bridge?.onToggle(toggle);
$("copyBtn").onclick = () => navigator.clipboard.writeText($("result").value).then(() => toast("Copied"));

const history = [];
function addHistory(text, label) {
  if (!text) return;
  history.unshift({ text, label, at: new Date() });
  history.length = Math.min(history.length, 20);
  $("history").innerHTML = history.slice(1).map((h, i) => `<div class="item" data-i="${i + 1}">${esc(h.text)}<small>${h.label} · ${h.at.toLocaleTimeString()}</small></div>`).join("");
}
$("history").onclick = (e) => { const item = e.target.closest(".item"); if (item) navigator.clipboard.writeText(history[item.dataset.i].text).then(() => toast("Copied")); };

// file transcription: the browser decodes any format, OfflineAudioContext resamples to 16 kHz mono
async function transcribeFile(file) {
  setState(`Decoding ${file.name}…`);
  try {
    const decoded = await new AudioContext().decodeAudioData(await file.arrayBuffer());
    const offline = new OfflineAudioContext(1, Math.ceil(decoded.duration * 16000), 16000);
    const source = offline.createBufferSource();
    source.buffer = decoded;
    source.connect(offline.destination);
    source.start();
    const rendered = await offline.startRendering();
    await transcribe(rendered.getChannelData(0), file.name);
  } catch (error) {
    setState(`Could not read ${file.name}: ${error.message}`);
  }
}
const drop = $("dropzone");
$("fileInput").onchange = (e) => e.target.files[0] && transcribeFile(e.target.files[0]);
drop.ondragover = (e) => { e.preventDefault(); drop.classList.add("over"); };
drop.ondragleave = () => drop.classList.remove("over");
drop.ondrop = (e) => { e.preventDefault(); drop.classList.remove("over"); if (e.dataTransfer.files[0]) transcribeFile(e.dataTransfer.files[0]); };

// ---------------- models ----------------
let pollTimer;
async function refreshModels(fresh = false) {
  try {
    modelsData = await api(fresh ? "/api/models/rescan" : "/api/models", fresh ? {} : undefined);
  } catch (error) {
    $("modelList").textContent = error.message;
    return;
  }
  renderModels();
  clearTimeout(pollTimer);
  if (modelsData.models.some((m) => m.download && m.download.state !== "error")) pollTimer = setTimeout(() => refreshModels(), 1000);
}

function fitLabel(r) {
  return { fast: "Runs fast here", good: "Runs well here", slow: "Slow here", "too-slow": "Too slow here", "too-big": "Too big for this device", unknown: "Speed unknown" }[r.fit];
}

function modelRow(m) {
  const r = m.rating;
  const active = modelsData.selected === m.id;
  const dl = m.download;
  let actions;
  if (dl && dl.state !== "error") {
    const pct = dl.size ? (dl.downloaded / dl.size) * 100 : 0;
    actions = `<div><div class="progress"><i style="width:${pct.toFixed(1)}%"></i></div><small class="fine">${dl.state === "verifying" ? "Verifying…" : `${gb(dl.downloaded)} / ${gb(dl.size)}`}</small></div><button class="ghost" data-act="cancel" data-id="${esc(m.id)}">Cancel</button>`;
  } else if (m.installed) {
    actions = `${active ? `<span class="chip ok">In use</span>` : `<button data-act="select" data-id="${esc(m.id)}">Use</button>`}${m.installed.source === "speakerss" ? `<button class="ghost" data-act="remove" data-id="${esc(m.id)}" title="Delete file">Delete</button>` : ""}`;
  } else {
    actions = `<button class="ghost" data-act="download" data-id="${esc(m.id)}">Download ${gb(m.size)}</button>`;
  }
  const langs = m.languages.length > 3 ? `${m.languages.length} languages` : m.languages.map(langName).join(", ");
  return `<div class="model ${active ? "active" : ""}">
    <div><span class="name">${esc(m.name)}</span> ${m.pick ? `<span class="chip star">★ Best fit</span>` : ""}</div>
    <div class="actions">${actions}</div>
    <div class="desc">${esc(m.description)}${m.installed && m.installed.source !== "speakerss" ? ` · using ${esc(m.installed.source)}'s copy` : ""}${dl?.state === "error" ? ` · <span style="color:var(--bad)">${esc(dl.error)}</span>` : ""}</div>
    <div class="facts"><span class="chip ${r.fit}">${fitLabel(r)}</span>${r.seconds != null ? `<span class="chip">${r.seconds}s per 30s on ${r.tier === "cpu" ? "CPU" : "GPU"}</span>` : ""}${r.error != null ? `<span class="chip">${r.error}% errors (${r.grade})</span>` : ""}<span class="chip">${gb(m.size)}</span><span class="chip">${esc(langs)}</span>${m.supportsTranslation ? `<span class="chip">translates</span>` : ""}</div>
  </div>`;
}

function renderModels() {
  const d = modelsData;
  const gpu = d.gpu;
  $("deviceCard").innerHTML = `
    <div><b>${esc(gpu ? gpu.name : "No GPU acceleration")}</b><span>${gpu ? `${gb(gpu.memoryTotal)} video memory · Vulkan/Metal` : "Models run on the CPU"}</span></div>
    <div><b>${gb(d.ram)}</b><span>system memory</span></div>
    <div><b>${d.models.filter((m) => m.installed).length + d.custom.length}</b><span>models installed</span></div>
    <div><b>${d.vadInstalled ? "Ready" : "Downloads on first use"}</b><span>silence detection (Silero)</span></div>`;
  $("picks").innerHTML = d.picks.map((id) => d.models.find((m) => m.id === id)).map((m) => `<div class="pick">
      <span class="name">${esc(m.name)}</span><span class="desc">${esc(m.description)}</span>
      <span class="fine">${m.rating.seconds}s per 30s · ${m.rating.error}% errors · ${gb(m.size)}</span>
      ${m.installed ? (d.selected === m.id ? `<span class="chip ok">In use</span>` : `<button data-act="select" data-id="${esc(m.id)}">Use</button>`) : m.download ? `<span class="fine">Downloading…</span>` : `<button data-act="download" data-id="${esc(m.id)}">Download ${gb(m.size)}</button>`}
    </div>`).join("");

  const langSel = $("modelLang");
  if (!langSel.options.length) {
    const all = [...new Set(d.models.flatMap((m) => m.languages))].sort((a, b) => langName(a).localeCompare(langName(b)));
    langSel.innerHTML = `<option value="">All languages</option>` + all.map((l) => `<option value="${l}">${esc(langName(l))}</option>`).join("");
  }
  const search = $("modelSearch").value.trim().toLowerCase();
  const lang = langSel.value;
  const sort = $("modelSort").value;
  const fitRank = { fast: 0, good: 1, slow: 2, unknown: 3, "too-slow": 4, "too-big": 5 };
  const key = {
    fit: (m) => (m.installed ? -1000 : 0) + (m.pick ? -100 : 0) + fitRank[m.rating.fit] * 10 + (m.rating.error ?? 50) / 10,
    accuracy: (m) => m.rating.error ?? Infinity,
    speed: (m) => m.rating.seconds ?? Infinity,
    size: (m) => m.size,
  }[sort];
  const list = d.models
    .filter((m) => (!lang || m.languages.includes(lang)) && (!$("installedOnly").checked || m.installed) && (!search || `${m.name} ${m.description} ${m.id}`.toLowerCase().includes(search)))
    .sort((a, b) => key(a) - key(b));
  $("modelList").innerHTML = list.map(modelRow).join("") || `<div class="model">No models match.</div>`;

  $("sources").innerHTML = d.sources.map((s) => `<li class="${s.exists ? "" : "missing"}">${esc(s.label)}: <code>${esc(s.dir)}</code>${s.exists ? "" : " (not found)"}</li>`).join("");
  $("customList").innerHTML = d.custom.map((c) => `<div class="model ${d.selected === c.id ? "active" : ""}">
      <div><span class="name">${esc(c.name)}</span></div>
      <div class="actions">${d.selected === c.id ? `<span class="chip ok">In use</span>` : `<button data-act="select" data-id="${esc(c.id)}">Use</button>`}</div>
      <div class="desc">${esc(c.path)} · ${gb(c.size)} · not in the catalog, so speed and fit are unknown</div></div>`).join("");
}

document.addEventListener("click", async (e) => {
  const button = e.target.closest("button[data-act]");
  if (!button) return;
  const { act, id } = button.dataset;
  button.disabled = true;
  try {
    if (act === "download") { await api("/api/models/download", { id }); toast("Download started"); }
    if (act === "cancel") await api("/api/models/cancel", { id });
    if (act === "remove" && confirm("Delete this model file?")) await api("/api/models/remove", { id });
    if (act === "select") { await api("/api/models/select", { id }); toast("Model selected, loading…"); config = await api("/api/config"); }
    if (act === "use-remote") { $("remoteUrl").value = id; $("remoteToken").focus(); }
  } catch (error) {
    toast(error.message);
  }
  await refreshModels();
  refreshStatus();
});
for (const id of ["modelSearch", "modelLang", "modelSort", "installedOnly"]) $(id).addEventListener("input", () => modelsData && renderModels());
$("rescanBtn").onclick = () => refreshModels(true);
$("addFolderBtn").onclick = async () => {
  const dir = $("folderInput").value.trim();
  if (!dir) return;
  config = await api("/api/config", { extraModelDirs: [...new Set([...config.extraModelDirs, dir])] });
  $("folderInput").value = "";
  refreshModels(true);
};

// ---------------- network ----------------
function renderNetwork() {
  for (const b of $("engineMode").querySelectorAll("button")) b.classList.toggle("on", b.dataset.mode === config.engine.mode);
  $("remoteBox").style.display = config.engine.mode === "remote" ? "" : "none";
  $("remoteUrl").value = config.engine.url;
  $("remoteToken").value = config.engine.token;
  $("lanEnabled").checked = config.lan.enabled;
  $("lanName").value = config.lan.name;
  $("lanPort").value = config.lan.port;
  const listening = status?.lan?.listening;
  $("lanInfo").innerHTML = listening
    ? `Sharing is on. Other devices connect to ${status.lan.addresses.map((a) => `<code>http://${a}:${config.lan.port}</code>`).join(" or ")} with pairing token <code>${esc(status.token)}</code>.`
    : config.lan.enabled ? "Restart speakerss to start sharing." : "";
}
$("engineMode").onclick = async (e) => {
  const mode = e.target.closest("button")?.dataset.mode;
  if (!mode) return;
  config = await api("/api/config", { engine: { mode } });
  renderNetwork();
  refreshStatus();
};
$("scanBtn").onclick = async () => {
  $("scanState").textContent = "Scanning…";
  const { devices } = await api("/api/discover");
  const others = devices.filter((d) => !d.self);
  $("scanState").textContent = others.length ? "" : "No other speakerss devices answered. Make sure sharing is on there and the port is allowed through the firewall.";
  $("found").innerHTML = others.map((d) => `<div class="dev"><div><b>${esc(d.name)}</b><small>${esc(d.url)}${d.model ? ` · ${esc(d.model)}` : ""}</small></div><button class="ghost" data-act="use-remote" data-id="${esc(d.url)}">Use</button></div>`).join("");
};
$("saveRemoteBtn").onclick = async () => {
  const url = $("remoteUrl").value.trim();
  const token = $("remoteToken").value.trim();
  config = await api("/api/config", { engine: { url, token } });
  $("remoteState").textContent = "Testing…";
  try {
    const { info } = await api("/api/remote/test", { url, token });
    $("remoteState").textContent = `Connected to ${info.name}${info.model ? ` (${info.model})` : ""}`;
  } catch (error) {
    $("remoteState").textContent = `Failed: ${error.message}`;
  }
  refreshStatus();
};
for (const id of ["lanEnabled", "lanName", "lanPort"]) $(id).addEventListener("change", async () => {
  config = await api("/api/config", { lan: { enabled: $("lanEnabled").checked, name: $("lanName").value.trim() || "speakerss", port: Number($("lanPort").value) || 47810 } });
  renderNetwork();
  toast(bridge ? "Restart speakerss to apply" : "Restart the server to apply");
});

// ---------------- settings ----------------
async function renderMics() {
  let mics = [];
  try {
    mics = (await Promise.race([navigator.mediaDevices.enumerateDevices(), new Promise((_, r) => setTimeout(r, 3000))])).filter((d) => d.kind === "audioinput");
  } catch {}
  $("micSelect").innerHTML = `<option value="">System default</option>` + mics.filter((m) => m.deviceId && m.deviceId !== "default").map((m) => `<option value="${esc(m.deviceId)}">${esc(m.label || "Microphone")}</option>`).join("");
  $("micSelect").value = config.microphone;
}

function renderSettings() {
  renderMics();
  const languages = ["auto", ...[...new Set((modelsData?.models ?? []).flatMap((m) => m.languages))].sort((a, b) => langName(a).localeCompare(langName(b)))];
  $("langSelect").innerHTML = languages.map((l) => `<option value="${l}">${l === "auto" ? "Detect automatically" : esc(langName(l))}</option>`).join("");
  $("langSelect").value = config.language;
  const gpus = (modelsData?.devices ?? []).filter((d) => d.type !== "cpu");
  $("accelSelect").innerHTML = `<option value="auto">Automatic (GPU, falls back to CPU)</option><option value="cpu">CPU only</option>` + gpus.map((g) => `<option value="gpu:${esc(g.id)}">${esc(g.name)}</option>`).join("");
  $("accelSelect").value = config.acceleration;
  $("unloadSelect").value = String(config.unloadMinutes);
  $("hotkeyInput").value = config.hotkey;
  $("outputSelect").value = config.output;
  $("autoStopSelect").value = String(config.autoStopSilenceSeconds);
  $("filterSilence").checked = config.filterSilence;
  $("removeFillers").checked = config.removeFillerWords;
  $("translate").checked = config.translateToEnglish;
  $("customWords").value = config.customWords.map((w) => (w.aliases?.length ? `${w.term}: ${w.aliases.join(", ")}` : w.term)).join("\n");
  $("cleanupEnabled").checked = config.cleanup.enabled;
  $("cleanupUrl").value = config.cleanup.url;
  $("cleanupModel").value = config.cleanup.model;
  $("hotkeyHint").textContent = bridge ? `Press ${config.hotkey.replace("CommandOrControl", "Ctrl")} anywhere to start and stop dictation.` : "Tip: run the desktop app (npm start) for a global shortcut and paste-into-any-app.";
}
$("saveSettingsBtn").onclick = async () => {
  const customWords = $("customWords").value.split("\n").map((line) => line.trim()).filter(Boolean).map((line) => {
    const [term, aliases = ""] = line.split(":");
    return { term: term.trim(), aliases: aliases.split(",").map((a) => a.trim()).filter(Boolean) };
  });
  config = await api("/api/config", {
    microphone: $("micSelect").value, language: $("langSelect").value, acceleration: $("accelSelect").value,
    unloadMinutes: Number($("unloadSelect").value), hotkey: $("hotkeyInput").value.trim() || "CommandOrControl+Alt+Space",
    output: $("outputSelect").value, autoStopSilenceSeconds: Number($("autoStopSelect").value),
    filterSilence: $("filterSilence").checked, removeFillerWords: $("removeFillers").checked, translateToEnglish: $("translate").checked,
    customWords, cleanup: { enabled: $("cleanupEnabled").checked, url: $("cleanupUrl").value.trim(), model: $("cleanupModel").value.trim() },
  });
  const hotkeyOk = bridge ? await bridge.setHotkey(config.hotkey) : true;
  $("settingsState").textContent = hotkeyOk ? "Saved" : "Saved, but that shortcut is unavailable (in use by another app?)";
  renderSettings();
};

// ---------------- boot ----------------
config = await api("/api/config");
await refreshStatus();
renderSettings();
refreshModels().then(renderSettings);
setInterval(refreshStatus, 5000);
api("/api/prepare", {}).then(refreshStatus).catch(() => {});

const startTab = location.hash.slice(1);
if (startTab) document.querySelector(`.tabs button[data-tab="${startTab}"]`)?.click();
