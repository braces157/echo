<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/svg/echo-horizontal-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/brand/svg/echo-horizontal-color.svg" />
    <img alt="Echo" src="assets/brand/svg/echo-horizontal-color.svg" width="240" />
  </picture>

  <p><strong>A tiny, offline speech-to-text pill for Windows.</strong><br />
  Press a shortcut, talk, stop, and the text lands where you were typing.</p>

  <p>
    <a href="https://github.com/braces157/echo/releases/latest">
      <img src="https://img.shields.io/github/v/release/braces157/echo?style=flat&color=ff4a1c&label=release" alt="Latest Release" />
    </a>
    <a href="https://huggingface.co/braces157/qwen3-asr-1.7b-vietnamese-english-v6">
      <img src="https://img.shields.io/badge/Hugging%20Face-Qwen3--ASR%20v6-141415?style=flat" alt="Hugging Face Model" />
    </a>
    <img src="https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-141415?style=flat" alt="Windows 10/11 x64" />
    <img src="https://img.shields.io/badge/rust-2021-141415?style=flat" alt="Rust 2021" />
    <a href="LICENSE">
      <img src="https://img.shields.io/badge/license-MIT-141415?style=flat" alt="MIT License" />
    </a>
  </p>

  <p>
    <a href="https://github.com/braces157/echo/releases/latest"><strong>Download Echo for Windows (.zip)</strong></a> ·
    <a href="https://huggingface.co/braces157/qwen3-asr-1.7b-vietnamese-english-v6"><strong>Get the v6 Model (Hugging Face)</strong></a> ·
    <a href="#native-settings">Settings</a> ·
    <a href="#build-from-source">Build from Source</a>
  </p>

  <br />
  <img src="assets/screenshots/pill-showcase.png" alt="Echo floating pill in Field Aluminum, Field Carbon, and Monolith finishes, alongside Transcribing, Pasted, and Error retry states" width="880" />
</div>

---

Written in Rust on plain Win32 (`tiny-skia` + `fontdue`, no Electron, no WebView2, no browser runtime): a single **1.8 MB** executable that uses **0% CPU** while idle in the system tray. Built to run local fine-tuned **[Qwen3-ASR 1.7B](https://github.com/braces157/qwen3-asr-vietnamese-english)** models on your GPU so nothing you say leaves your machine — with built-in support for OpenAI-compatible HTTP servers, `whisper.cpp`, and arbitrary CLI transcribers.

## At a glance

| Metric | Value |
| --- | --- |
| Executable size (`echo.exe`) | **1.78 MB** stripped release binary |
| Idle footprint | **0% CPU** (blocking Win32 message loop), ~20 MB working set; Settings UI destroyed on close (**0 MB** idle) |
| Quantized model size | **~1.6 GB** (`Q5_K_M` with measured importance matrix — **17.9% WER** on 255 held-out clips, matching full precision) |
| Idle GPU memory | Engine sleeps after **10 min** idle, releasing **>2 GB** VRAM/RAM; wakes in ~1 s on shortcut |
| Microphone DSP latency | **8 ms** hop (256-sample sqrt-Hann STFT at 16 kHz mono, pure Rust, zero external crates) |
| Unit tests | **132** automated tests across audio DSP, VAD, streaming chunking, GGUF conversion, pasting, training capture, and UI |

---

## Install

Download **`Echo-v0.1.0-windows-x64.zip`** from the [latest release](https://github.com/braces157/echo/releases/latest), unzip it anywhere (e.g. `D:\Echo`), and run **`echo.exe`**.

To verify the download in PowerShell:

```powershell
Get-FileHash .\Echo-v0.1.0-windows-x64.zip -Algorithm SHA256
```

Compare the output against `SHA256SUMS.txt` on the release page.

Echo starts quietly in the system tray. Until a model is added, it runs in **Demo Mode** — real microphone capture, real pill animations, real pasting, placeholder transcript — so you can test the full loop immediately.

### Controls

| Action | Result |
| --- | --- |
| `Ctrl+Shift+Space` | Show the pill and start recording. Press again to stop and paste (or hold in Push-to-talk mode) |
| Click the orange key | Stop and paste (or retry on error) |
| `Esc` or click **×** | Cancel and discard the recording |
| Drag the pill body | Reposition the pill; stays where you leave it across restarts |
| Right-click pill or tray icon | Start/stop dictation, toggle **Auto-Stop on Silence**, open **Settings…**, copy/paste last transcript, or retry failed audio |

---

## Add a model

### Recommended models

| Model | Link | Notes |
| --- | --- | --- |
| **Qwen3-ASR 1.7B Vietnamese & Non-Native English (v6 LoRA)** | [Hugging Face](https://huggingface.co/braces157/qwen3-asr-1.7b-vietnamese-english-v6) · [Training & benchmarks](https://github.com/braces157/qwen3-asr-vietnamese-english) | 100% real-speech v6 LoRA weight soup: cuts Echo GGUF conversational WER by **-1.5% sym / -7.3% raw** vs v5 (`18.89%` with hints, `0` distractor FPs), hits **7.71%** on real VN coding talks, **100% English stability**, and **~343 ms** mean warm latency (`CC BY-NC-SA 4.0`) |
| **Qwen3-ASR 1.7B (Base)** | [Hugging Face](https://huggingface.co/Qwen/Qwen3-ASR-1.7B) | Official base model — use standalone or alongside the v6 LoRA adapter |

### Install in one step

**Drop the downloaded model folder or `.zip` onto `Add model.cmd`** (or click **Add model…** in **Settings → Model**). Conversion takes about a minute and Echo switches to the new model immediately, even while running.

Supported inputs:
- **LoRA adapter** (folder or `.zip`, e.g. [braces157/qwen3-asr-1.7b-vietnamese-english-v6](https://huggingface.co/braces157/qwen3-asr-1.7b-vietnamese-english-v6)) — locates the base [`Qwen/Qwen3-ASR-1.7B`](https://huggingface.co/Qwen/Qwen3-ASR-1.7B) folder nearby (or prompts for it), merges the adapter weights, and quantizes to `Q5_K_M` automatically (optional `--quant Q8_0|F16` and `--audio-f16` CLI flags supported).
- **Full Hugging Face model** (`config.json`, `*.safetensors`, and tokenizer files).
- **Pre-converted GGUF pair** (audio encoder + decoder `.gguf`).

Each model is stored in its own folder under `models/` (~1.6 GB each). Switch between models in **Settings → Model**, or delete a folder to remove one.

---

## Key features

### Real-time microphone enhancement
Built-in 16 kHz mono speech conditioning in [src/audio/enhance.rs](src/audio/enhance.rs) runs before metering, VAD, ASR, and training capture — toggleable independently in **Settings → Microphone**:
- **Input device picker**: Choose any active Windows WASAPI microphone (falls back seamlessly to System Default if unplugged, including mid-recording hot-swap).
- **Noise reduction**: 80 Hz 2nd-order Butterworth high-pass filter (removes DC offset, 50/60 Hz hum, desk thumps, breath pops) followed by a 256-pt (8 ms hop) Decision-Directed Wiener spectral denoiser with Minimum Statistics + MCRA noise tracking (`-13 dB` floor cap so soft consonants and immediate speech on frame 0 stay intact).
- **Auto volume leveling**: Speech-aware AGC targeting `-18 dBFS` (`-12 dB` to `+15.6 dB`) that boosts only active speech (never pumping background silence during pauses), paired with a C¹ soft-knee peak limiter (`-0.35 dBFS` ceiling) to prevent clipping.

### Toggleable auto-stop on silence
Opt-in (**off by default**) — toggle directly from the tray menu (**Auto-Stop on Silence**) or **Settings → General**:
- Waits until real speech is heard (thinking before speaking, keyboard clicks, and steady fan noise do not trigger it).
- Stops and transcribes automatically after your chosen pause (`5s`, `6s`, `7s` presets or a `3s–15s` slider; default `6s`).
- Resets immediately if you resume talking before the timeout, and automatically stays out of the way while holding Push-to-talk.

### Streaming look-ahead transcription
- **Works ahead while you talk**: On every brief pause (and every 4 s of continuous speech), Echo transcribes what you have said so far while reusing the KV-cache prefix via [engine/changes.patch](engine/changes.patch). When you hit stop — or when auto-stop fires — the text is usually already finished.
- **Trailing silence guard**: Appends 0.5 s of clean silence before final decoding (without mutating saved training audio) to prevent final-consonant cutoffs and improve sentence-end punctuation.
- **Auto language + English stumble tidying**: `language = "auto"` lets Qwen3-ASR 1.7B detect English and Vietnamese cleanly and tidies repeated English stumbles (`"I I want to to fix it"` → `"I want to fix it"`).
- **Vocabulary hints**: `prompt` in `config.toml` primes developer/domain terms into the engine's prompt cache at warm-up at zero extra dictation latency.
- **Process isolation**: Runs `engine\llama-server.exe` inside a Windows Job Object with background GPU priority while listening and full priority on stop, auto-restarting if the engine ever crashes.

### Smart pasting
- **Clipboard preservation**: Snapshots and restores previous clipboard contents (plain text, rich text, screenshots, files) after pasting, and marks dictated text to stay out of Windows `Win+V` history.
- **Terminal aware**: Sends `Shift+Insert` to terminals and `Ctrl+V` everywhere else.
- **Admin window fallback**: Elevated apps block synthetic input from non-elevated apps; Echo shows *Copied, press Ctrl+V* and leaves the text on the clipboard.

### Local training dataset & clip reviewer
Every real dictation can be saved locally into `%LOCALAPPDATA%\Echo\training` (`audio/*.wav` 16 kHz mono + `metadata.jsonl` in Hugging Face `audiofolder` / Qwen3-ASR format):
- Automatically trims silence and stop-key clicks, compacts long dead-air pauses (>2 s) with crossfades, deduplicates over-repeated phrases, and flags clips for `review` when detecting clipping, low SNR, speaking-rate anomalies, repetition-loop rescues, >30 s duration, or quick re-dictations.
- Includes an on-demand localhost reviewer (**Settings → Training → Review clips…**) to replay waveforms, edit transcripts/languages, verify or delete clips, and export `train_verified.jsonl` / `train_ready.jsonl`.

---

## Native Settings

Everything lives in a lightweight native `tiny-skia` window opened on demand from the tray or pill right-click menu and destroyed completely when closed (**0 MB** idle RAM).

<table>
  <tr>
    <td><img src="assets/screenshots/settings-general.png" alt="Echo Settings — General tab" width="430" /></td>
    <td><img src="assets/screenshots/settings-microphone.png" alt="Echo Settings — Microphone tab" width="430" /></td>
  </tr>
  <tr>
    <td align="center"><em>General — shortcut recorder, recording mode, auto-stop on silence, sounds, startup, clipboard</em></td>
    <td align="center"><em>Microphone — device selector, noise reduction, auto volume, silence floor, max length</em></td>
  </tr>
</table>

<div align="center">
  <img src="assets/screenshots/settings-appearance.png" alt="Echo Settings — Appearance tab" width="440" /><br />
  <em>Appearance — Field Aluminum, Field Carbon, and Monolith finishes, live preview, position memory</em>
</div>

---

## Configuration & providers

Echo stores settings in `%APPDATA%\Echo\config.toml` (or `./echo.toml` next to `echo.exe` for portable mode). Every option is documented in [echo.example.toml](echo.example.toml).

Supported transcription providers (`transcription.provider`):
- `auto` *(default)* — uses your newest local model in `models/`, else HTTP if configured, else CLI command, else Demo mode.
- `local` — built-in `engine\llama-server.exe` running your local GGUF model.
- `http` — any OpenAI-compatible (`/v1/audio/transcriptions`, vLLM, Groq, etc.) or `whisper.cpp` (`/inference`) endpoint. API keys are read from an environment variable (`ECHO_ASR_API_KEY` by default) and never stored in TOML.
- `command` — any external executable taking `{audio_path}` and printing text or `{"text": "..."}` to stdout.
- `demo` — no model required.

---

## Build from source

Requires Windows 10/11 (x64) and Rust (MSVC toolchain).

```powershell
git clone https://github.com/braces157/echo.git
cd echo
cargo test
cargo build --release
```

This builds:
- `target\release\echo.exe` — main tray application and floating pill
- `target\release\add-model.exe` — model converter / quantizer used by `Add model.cmd`
- `target\release\preview.exe` — headless renderer that dumps every pill finish and state to PNG

> **Local engine binaries**: Git tracks the source patch ([engine/changes.patch](engine/changes.patch)), quantization importance matrix ([engine/importance.gguf](engine/importance.gguf)), and third-party licenses, not the compiled Windows `.dll`/`.exe` files. To run local Qwen3-ASR models from a source build, either copy the `engine/` binaries from the [latest release ZIP](https://github.com/braces157/echo/releases/latest) or build [llama.cpp](https://github.com/ggml-org/llama.cpp) with `engine/changes.patch` applied.

---

## Project layout

| Path | Role |
| --- | --- |
| `src/win32/` | Blocking Win32 tray/hotkey controller, DWM layered pill window, display-synced frame pacer, native Settings window |
| `src/settings_ui.rs` | Pure `tiny-skia` + `fontdue` Settings layout, hit-testing, and renderer |
| `src/render/` & `src/state.rs` | Floating pill physics state machine, LED/reel hardware renderer, and DPI-exact tray icons |
| `src/audio/` | WASAPI microphone capture & device enumeration, real-time speech enhancer DSP (`enhance.rs`), silence tracker, key clicks |
| `src/voice.rs`, `src/dictation.rs`, `src/scribe.rs` | Adaptive energy VAD, streaming look-ahead chunking with prefix reuse, English stumble tidying |
| `src/provider/` | Local `llama-server` lifecycle & KV-cache streaming, HTTP (OpenAI / `whisper.cpp`), CLI command, and Demo providers |
| `src/add_model/` | Safetensors/LoRA reader, GGUF writer, and `llama-quantize` driver |
| `src/training.rs` & `src/review.rs` | Local dataset cleaner/classifier and on-demand localhost clip reviewer |
| `src/paste.rs` & `src/startup.rs` | Full clipboard snapshot/restore, terminal-aware pasting, HKCU startup registration |
| `assets/brand/` | Official Echo SVG/PNG marks, favicons, Windows `.ico`, and [brand guidelines](assets/brand/brand-guidelines.md) |

---

## License

Echo is licensed under the [MIT License](LICENSE).

The bundled local inference runtime includes binaries from [llama.cpp](https://github.com/ggml-org/llama.cpp) ([MIT](engine/LICENSE-llama.cpp.txt)) and LLVM OpenMP ([Apache 2.0 with LLVM Exception](engine/LICENSE-LLVM-OpenMP.txt)); Echo's prefix-reuse engine diff is in [engine/changes.patch](engine/changes.patch).
