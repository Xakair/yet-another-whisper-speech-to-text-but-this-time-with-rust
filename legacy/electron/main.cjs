// Desktop shell: tray icon, global shortcut, recording overlay, paste into the focused app.
const { app, BrowserWindow, Tray, Menu, globalShortcut, clipboard, ipcMain, nativeImage, session, screen, shell } = require("electron");
const path = require("node:path");
const zlib = require("node:zlib");
const { execFile } = require("node:child_process");

if (!app.requestSingleInstanceLock()) app.quit();

let win;
let overlay;
let tray;
let server;
let quitting = false;
let currentHotkey;

// ---------- tiny PNG icons (no asset files needed) ----------
function circleIcon(size, [r, g, b]) {
  const raw = Buffer.alloc((size * 4 + 1) * size);
  const c = (size - 1) / 2;
  for (let y = 0; y < size; y++) {
    raw[y * (size * 4 + 1)] = 0;
    for (let x = 0; x < size; x++) {
      const d = Math.hypot(x - c, y - c);
      const alpha = Math.max(0, Math.min(1, size * 0.42 - d + 0.5));
      const o = y * (size * 4 + 1) + 1 + x * 4;
      raw[o] = r; raw[o + 1] = g; raw[o + 2] = b; raw[o + 3] = Math.round(alpha * 255);
    }
  }
  const crcTable = Array.from({ length: 256 }, (_, n) => { let k = n; for (let i = 0; i < 8; i++) k = k & 1 ? 0xedb88320 ^ (k >>> 1) : k >>> 1; return k >>> 0; });
  const crc = (buf) => { let x = 0xffffffff; for (const byte of buf) x = crcTable[(x ^ byte) & 255] ^ (x >>> 8); return (x ^ 0xffffffff) >>> 0; };
  const chunk = (type, data) => { const len = Buffer.alloc(4); len.writeUInt32BE(data.length); const td = Buffer.concat([Buffer.from(type), data]); const cr = Buffer.alloc(4); cr.writeUInt32BE(crc(td)); return Buffer.concat([len, td, cr]); };
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(size, 0); ihdr.writeUInt32BE(size, 4); ihdr[8] = 8; ihdr[9] = 6;
  const png = Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk("IHDR", ihdr), chunk("IDAT", zlib.deflateSync(raw)), chunk("IEND", Buffer.alloc(0))]);
  return nativeImage.createFromBuffer(png);
}
const ICONS = {
  idle: () => circleIcon(32, [120, 120, 115]),
  recording: () => circleIcon(32, [229, 89, 79]),
  transcribing: () => circleIcon(32, [217, 160, 63]),
  error: () => circleIcon(32, [180, 65, 58]),
};

// ---------- paste into whatever app has focus ----------
let user32;
function pressPaste() {
  if (process.platform === "win32") {
    try {
      user32 ??= (() => {
        const koffi = require("koffi");
        const lib = koffi.load("user32.dll");
        return { keybd_event: lib.func("void __stdcall keybd_event(uint8_t bVk, uint8_t bScan, uint32_t dwFlags, uintptr_t dwExtraInfo)") };
      })();
      const KEYUP = 2;
      for (const vk of [0x12, 0x10, 0x5b]) user32.keybd_event(vk, 0, KEYUP, 0); // release Alt/Shift/Win left over from the shortcut
      user32.keybd_event(0x11, 0, 0, 0);
      user32.keybd_event(0x56, 0, 0, 0);
      user32.keybd_event(0x56, 0, KEYUP, 0);
      user32.keybd_event(0x11, 0, KEYUP, 0);
      return;
    } catch (error) {
      console.warn(`[speakerss] native paste failed: ${error.message}`);
    }
    execFile("powershell.exe", ["-NoProfile", "-Command", "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait('^v')"]);
  } else if (process.platform === "darwin") {
    execFile("osascript", ["-e", 'tell application "System Events" to keystroke "v" using command down']);
  } else {
    execFile("xdotool", ["key", "--clearmodifiers", "ctrl+v"], (error) => { if (error) execFile("wtype", ["-M", "ctrl", "v", "-m", "ctrl"]); });
  }
}

function deliver(text, mode) {
  if (mode === "none" || !text) return;
  if (mode === "clipboard") { clipboard.writeText(text); return; }
  const previous = clipboard.readText();
  clipboard.writeText(text);
  setTimeout(() => {
    pressPaste();
    // Put the user's clipboard back once the target app has read it.
    setTimeout(() => { if (clipboard.readText() === text) clipboard.writeText(previous); }, 700);
  }, 60);
}

// ---------- overlay pill shown while dictating ----------
function showOverlay(state) {
  const labels = { recording: "● Listening", transcribing: "… Transcribing", error: "Transcription failed" };
  if (!labels[state]) { overlay?.hide(); return; }
  if (!overlay || overlay.isDestroyed()) {
    overlay = new BrowserWindow({ width: 190, height: 40, frame: false, transparent: true, resizable: false, movable: false, focusable: false, skipTaskbar: true, alwaysOnTop: true, show: false, hasShadow: false, webPreferences: { sandbox: true } });
    overlay.setIgnoreMouseEvents(true);
    overlay.setAlwaysOnTop(true, "screen-saver");
    overlay.loadURL(`data:text/html,${encodeURIComponent(`<body style="margin:0;display:grid;place-items:center;height:100vh;background:transparent;font:600 13px system-ui,'Segoe UI';overflow:hidden"><div id=p style="background:#1d1d1bee;color:#fff;padding:8px 16px;border-radius:99px">…</div></body>`)}`);
  }
  const { workArea } = screen.getDisplayNearestPoint(screen.getCursorScreenPoint());
  overlay.setPosition(Math.round(workArea.x + workArea.width / 2 - 95), workArea.y + workArea.height - 80);
  const apply = () => overlay.webContents.executeJavaScript(`document.getElementById("p").textContent=${JSON.stringify(labels[state])}`).catch(() => {});
  overlay.webContents.isLoading() ? overlay.webContents.once("did-finish-load", apply) : apply();
  overlay.showInactive();
  if (state === "error") setTimeout(() => overlay?.hide(), 2500);
}

function registerHotkey(accelerator) {
  if (currentHotkey) globalShortcut.unregister(currentHotkey);
  currentHotkey = undefined;
  try {
    if (globalShortcut.register(accelerator, () => win?.webContents.send("toggle"))) {
      currentHotkey = accelerator;
      return true;
    }
  } catch {}
  return false;
}

async function createWindow() {
  const { startServer } = await import("../src/server.js");
  const { loadConfig } = await import("../src/config.js");
  try {
    server = await startServer();
  } catch (error) {
    // Another speakerss (e.g. `npm run serve`) may already own the port; use it.
    if (error.code !== "EADDRINUSE") throw error;
    server = { address: `http://127.0.0.1:${loadConfig().lan.port}`, close: async () => {} };
  }

  session.defaultSession.setPermissionRequestHandler((_wc, permission, callback) => callback(["media", "clipboard-sanitized-write", "clipboard-read"].includes(permission)));
  session.defaultSession.setPermissionCheckHandler((_wc, permission) => ["media", "clipboard-sanitized-write", "clipboard-read"].includes(permission));

  win = new BrowserWindow({
    width: 980, height: 760, minWidth: 380, minHeight: 420, title: "speakerss", icon: ICONS.recording(), autoHideMenuBar: true,
    webPreferences: { preload: path.join(__dirname, "preload.cjs"), backgroundThrottling: false, contextIsolation: true, sandbox: true },
  });
  win.webContents.setWindowOpenHandler(({ url }) => { shell.openExternal(url); return { action: "deny" }; });
  win.on("close", (e) => { if (!quitting) { e.preventDefault(); win.hide(); } });
  // Use the saved shortcut; if another app owns it, take the first free fallback and remember it.
  const { updateConfig } = await import("../src/config.js");
  const wanted = loadConfig().hotkey;
  const free = [wanted, "CommandOrControl+Shift+Space", "Alt+Shift+Space", "CommandOrControl+Alt+D", "F9"].find((accelerator) => registerHotkey(accelerator));
  if (!free) console.warn(`[speakerss] Could not register any global shortcut (tried ${wanted}).`);
  else if (free !== wanted) { console.warn(`[speakerss] ${wanted} is taken; using ${free}.`); updateConfig({ hotkey: free }); }
  await win.loadURL(server.address);

  tray = new Tray(ICONS.idle());
  tray.setToolTip("speakerss");
  const menu = () => Menu.buildFromTemplate([
    { label: `Start / stop dictation (${(currentHotkey ?? "no shortcut").replace("CommandOrControl", "Ctrl")})`, click: () => win.webContents.send("toggle") },
    { label: "Open speakerss", click: () => { win.show(); win.focus(); } },
    { type: "separator" },
    { label: "Quit", click: () => { quitting = true; app.quit(); } },
  ]);
  tray.setContextMenu(menu());
  tray.on("click", () => { win.isVisible() ? win.hide() : win.show(); });

  tray.setContextMenu(menu());
  ipcMain.handle("set-hotkey", (_e, accelerator) => { const ok = registerHotkey(accelerator); tray.setContextMenu(menu()); return ok; });
  ipcMain.on("status", (_e, state) => {
    tray.setImage((ICONS[state] ?? ICONS.idle)());
    showOverlay(state);
  });
  ipcMain.on("deliver", (_e, text, mode) => deliver(text, mode));
}

app.on("second-instance", () => { win?.show(); win?.focus(); });
app.whenReady().then(createWindow).catch((error) => { console.error(error); app.quit(); });
app.on("before-quit", () => { quitting = true; });
app.on("will-quit", async () => { globalShortcut.unregisterAll(); await server?.close(); });
app.on("window-all-closed", () => {});
