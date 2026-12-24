# speakerss

Local dictation that lives in the system tray. Press a hotkey, speak, and the text
appears in whatever app has focus. Runs on [transcribe.cpp](https://github.com/handy-computer/transcribe.cpp)
(Vulkan GPU or CPU), entirely offline.

## Use

- **Ctrl + Shift + Space** starts dictating; press it again to stop (or switch to *hold to talk*).
- With **Write while I speak** on, text is typed as you go:
  - models marked *streams* (Parakeet Unified, Nemotron streaming, Moonshine streaming…) type word by word,
    about a second behind your voice;
  - other models type each phrase after a short pause.
- With it off, the whole dictation is pasted at once when you stop (your clipboard is restored).
- While you dictate, a small capsule at the bottom center of the screen shows a live waveform that
  follows your voice, then a colored wave while the last text is transcribed. It fades in and out,
  never takes focus, and clicks pass through it; turn it off in settings
  (`speakerss --demo-indicator` plays it with a simulated voice).
- Left-click the tray icon for settings; right-click for the menu.
  The icon also turns red while listening and amber while transcribing.

Settings: hotkey, model (with download and per-device recommendations), GPU/CPU,
language, microphone, filler-word removal, custom words, start with Windows.

## Build

Needs Rust, CMake and Visual Studio's C++ tools.

```
powershell scripts/fetch-native.ps1   # prebuilt transcribe.cpp + Vulkan DLLs (once)
cargo build --release
target\release\speakerss.exe
```

The crate compiles transcribe.cpp from source (CPU only, used for linking). `build.rs` then copies
the prebuilt bundle from `native/package` next to the exe, so the GPU works without the Vulkan SDK.
Ship the exe together with the `*.dll` files beside it.

## Remote Server (Podman)

You can run speech processing on a home server (CPU or GPU) and let your laptop stream audio to it
— including live word-by-word typing — while optionally falling back to a local model when away from home.

### 1. Start the server with Podman Compose

On your server:

```bash
# CPU (works out of the box):
podman compose up -d --build

# AMD / Intel GPU (Vulkan):
podman compose -f compose.yaml -f compose.vulkan.yaml up -d --build

# NVIDIA GPU (Vulkan via Podman CDI):
podman compose -f compose.yaml -f compose.nvidia.yaml up -d --build
```

On first boot, the server downloads the configured model (default: `parakeet-unified-en-0.6b-gguf`)
and Silero VAD into the `speakerss_data` volume and generates a pairing token. View the token and status with:

```bash
podman compose logs -f
```

Copy `.env.example` to `.env` if you want to set your own `SPEAKERSS_TOKEN`, `SPEAKERSS_MODEL`, or port.
Make sure TCP port `47810` (and UDP `47809` for LAN auto-discovery) are allowed through the server firewall.

### 2. Connect from your laptop

**Fastest (one copy + one click):**
Copy the `speakerss://<host>:<port>?token=<token>` link from the server logs, then either:
- Open **Settings** (left-click the tray icon) → **Processing** → click **Paste server link** (or paste the link directly into the **Server address** field), **or**
- Run `speakerss connect "speakerss://<host>:<port>?token=<token>"` in a terminal (the running tray app picks it up automatically).

**Or manually:**
1. Open **Settings** → **Processing** and select **Remote server**.
2. Click **Scan LAN** (or paste your server's `host:47810` / Tailscale IP).
3. Paste the pairing token from the server logs and click **Test connection**.
4. Choose whether to enable **Fall back to local model if server is unreachable** (on by default).

## CLI

```
speakerss serve [--port 47810] [--public-host <ip>] [--model <id>] [--token <tok>] [--cpu]
speakerss connect "speakerss://<host>:47810?token=<tok>"               # save & test remote server
speakerss discover                                                     # scan LAN for servers
speakerss models                                                       # list catalog & installed models
speakerss transcribe meeting.wav [--live] [--cpu] [--server host:port] # same pipeline, prints the text
speakerss download handy-computer/parakeet-unified-en-0.6b-gguf
speakerss --settings
```

## How it works

| | |
|---|---|
| `app.rs` | tray icon, global hotkey, controller: mic → local worker or remote server → typing |
| `worker.rs` | `speakerss --worker` child process that owns the native model, so a crash can't take the app down; GPU failures retry on the CPU |
| `server.rs` | headless TCP streaming server (`speakerss serve`) + UDP LAN discovery responder |
| `remote.rs` | streaming TCP client, LAN discovery, and connection test used by the tray app and settings |
| `segmenter.rs` | Silero VAD silence cutting, chunking for short-context models, pause detection for live mode |
| `worker.rs` `WordAgreement` | live streaming: a word is typed once three consecutive hypotheses agree on it |
| `overlay.rs` | the animated on-screen indicator (layered Win32 window, software-rendered) |
| `icon.rs` | the app icon, drawn in code; `build.rs` turns it into the exe's .ico |
| `output.rs` | `SendInput` Unicode typing, or clipboard paste with restore |
| `models.rs` | catalog, finding models already downloaded by T3 Code / Handy / Hugging Face, downloads (resumable, SHA-256 checked), device-fit ratings |
| `settings.rs` | egui settings window (separate process, started on demand) |

Data and settings: `%APPDATA%\speakerss` on Windows, `~/.local/share/speakerss` on Linux (`SPEAKERSS_HOME` overrides).
The previous Electron version is in `legacy/`.
