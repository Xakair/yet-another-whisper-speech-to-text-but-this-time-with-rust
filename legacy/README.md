# speakerss

Standalone local voice transcription, built from how T3 Code does it: the same
[transcribe.cpp](https://github.com/handy-computer/transcribe.cpp) engine, model catalog,
Silero silence cutting and text cleanup, without the rest of T3 Code.

## Run

```
npm install
node node_modules/electron/install.js   # only if npm skipped Electron's download
npm start                               # desktop app: tray icon + global shortcut
npm run serve                           # headless server + UI at http://127.0.0.1:47810
```

Press the global shortcut (Ctrl+Shift+Space here, because Ctrl+Alt+Space was taken) in any
app to start dictating, then press it again to stop. The text is pasted into the focused app,
and your clipboard is restored afterwards.

## What it does

- **Uses models you already have.** It scans T3 Code (`~/.t3/userdata/speech/models`), Handy,
  the Hugging Face cache and any folders you add, and uses those files where they are without copying them.
  Catalog models are matched by file name and size. Any other `.gguf` in your own folders
  shows up as a custom model.
- **Recommends models that fit this machine.** It detects GPUs (Vulkan/Metal) and their memory,
  plus system RAM, then rates all 59 catalog models with Handy's benchmarks (speed per 30 s of audio,
  word error rate per language). The top three come out as "Best for this device".
- **Downloads models automatically.** Downloads come from Hugging Face at pinned revisions,
  resume after interruptions and are SHA-256 verified. Silero VAD (1 MB) downloads on first use.
- **Cuts silence.** Silero VAD drops silence before inference, keeping a ~450 ms lead-in and tail.
  For models without long-form support it splits long audio at natural pauses.
- **Cleans up the text.** Filler words are removed using the detected language, and custom words
  are fixed by fuzzy matching or aliases. Optional cleanup with a local Ollama model.
- **Can use another device on your network.** Turn on *Share this device* on a machine with a
  good GPU, then on the other machine pick *Another device on my network* → *Scan network*, and
  enter its pairing token. If that device is unreachable, it falls back to a local model.
- **Uses the GPU, with a CPU fallback.** If the GPU fails, it retries on the CPU. Native inference
  runs in a separate process, so a crash can't take the app down. The model unloads after an
  idle timeout.

## CLI

```
node src/cli.js models [--all]          # what's installed, what fits
node src/cli.js download parakeet-unified-en-0.6b-gguf
node src/cli.js transcribe meeting.wav
node src/cli.js serve --lan             # headless sharing box (prints pairing token)
```

## Security

- The control API and UI only answer on loopback, and requests from other websites (cross-origin) are refused.
- Over the LAN only `/api/v1/info` and `/api/v1/transcribe` are exposed, and transcription needs
  the pairing token. Traffic is plain HTTP, so use it on trusted networks (or over Tailscale).
- Discovery uses UDP broadcast on port 47809. HTTP uses 47810 by default. Both need to be allowed
  through the firewall on the sharing device.

## Data

Settings and downloaded models: `%APPDATA%\speakerss` (`SPEAKERSS_HOME` overrides).
