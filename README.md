<div align="center">

<h1><img src="public/logo.png" width="80" align="absmiddle"> ReLightHost</h1>

**A real-time audio plugin host built with Rust, React, and Tauri**

ReLightHost is a desktop audio host for loading external plugins into a linear chain, routing live audio through them, and managing the whole session from a native Tauri app.

[![Downloads](https://img.shields.io/github/downloads/hiimgyn/ReLightHost/total?style=for-the-badge&color=0d7adf&label=downloads)](https://github.com/hiimgyn/ReLightHost/releases)
[![Version](https://img.shields.io/github/v/release/hiimgyn/ReLightHost?style=for-the-badge&color=9b72cf&label=version)](https://github.com/hiimgyn/ReLightHost/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows-0d7adf?style=for-the-badge)](https://github.com/hiimgyn/ReLightHost/releases)
[![Rust](https://img.shields.io/badge/rust-1.77%2B-orange?style=for-the-badge&logo=rust&logoColor=white)](https://www.rust-lang.org)
[![Tauri](https://img.shields.io/badge/tauri-2.x-24c8db?style=for-the-badge&logo=tauri&logoColor=white)](https://tauri.app)

</div>

---

## Overview

ReLightHost is a lightweight plugin host with a focus on live audio routing, session restore, and a clean workflow for managing plugins. It supports VST3, VST2, CLAP, and its own add-ons, and it keeps the audio chain, device configuration, mute state, and loopback state in sync with the backend.

The app is centered around a drag-and-drop signal chain, a searchable plugin library, native plugin GUI support where available, and a footer that surfaces latency, plugin count, CPU, RAM, and VU metering in real time.

VST3, VST2, and CLAP hosting are all implemented as raw FFI against each format's native ABI — no host-side SDK dependency for any of the three. Plugin GUI windows embed natively (Win32 `HWND`, cross-process where relevant) instead of any web-based or remote-rendered approach.

> **Platform note:** ReLightHost is Windows-only. The audio backend (WASAPI and ASIO), VST3/VST2/CLAP hosting and native GUI embedding all use Win32 directly; other platforms are not supported or tested.

---

## Features

| Feature | Description |
|---|---|
| Plugin chain | Add, remove, reorder, swap, bypass, and rename plugins in a linear processing chain — drag a card anywhere to move it, or use the arrow keys |
| Plugin library | Search, filter, and group plugins by manufacturer before adding them to the chain |
| Multi-format support | VST3, VST2 (.dll), CLAP, and add-ons — all hosted via raw FFI, no per-format SDK dependency |
| Native GUI support | Open plugin editors in native windows when the plugin exposes one |
| Crash resilience | Plugin scanning runs in a child process, panics inside a plugin call bypass that plugin, and after an unclean exit the app names the plugin that was loaded (see [Crash Resilience](#crash-resilience)) |
| Audio routing | Select input/output devices, monitor live audio, and toggle hardware loopback |
| Real-time meters | Live VU meter, LUFS loudness, xrun counter, CPU and RAM monitoring in the app footer |
| Per-plugin controls | Wet/dry mix and output gain, click-free bypass that keeps the chain's latency constant, A/B compare, named presets, `.vstpreset` import, generic parameter panel with the plugin's own value text |
| Tempo | Host BPM with tap tempo, sent to every plugin's transport |
| Remote control | Global hotkeys and MIDI (CC / note / program change, with learn) for mute, bypass and plugin parameters |
| Session restore | Restore audio settings and plugin state on launch |
| Auto-save | Structural chain changes are persisted automatically |
| System tray | Minimize to tray, click the tray icon to mute/unmute, double-click to open the window, optional icon border in any color, and a full iconized tray menu (mute/monitor-output toggles reflect live state, one-click Reload Audio) |
| Startup options | Windows startup registration and show-hidden behavior on launch |
| Theme support | Persistent dark and light themes, each with its own animated loading screen (moonlit night / sunny sky) |
| 9 languages | English, Tiếng Việt, 简体中文, 日本語, 한국어, Español, Français, Deutsch, Português — follows the system language on first run, switchable from the header |
| AI & DSP add-ons | DeepFilterNet 3 (AI SOTA speech denoiser), Compressor, RNNoise, and Voice Designer |
| Pro-Audio Modern GUI | Metal rotary dials (`AudioKnob` with 5x fine-tuning), interactive dynamic transfer curves, 3-band Bode plots, dual oscilloscopes, and neural VAD orbs |

---

## Screenshots

![Main window, dark theme](Screenshot.webp)

![Main window, light theme](Screenshot-light.webp)

| Loading, dark theme | Loading, light theme |
|---|---|
| ![Loading screen, dark theme](Screenshot-loading.webp) | ![Loading screen, light theme](Screenshot-loading-light.webp) |

---

## Tech Stack

<details>
<summary><strong>Frontend</strong></summary>
<br>

| Technology | Role |
|---|---|
| React 19 | UI framework |
| TypeScript | Type safety |
| Vite 8 | Build tool and dev server |
| In-house UI kit (`src/ui`) | Components: dialogs, menus, forms, notifications |
| Phosphor Icons | Icon set |
| Zustand | State management |
| Tailwind CSS 4 | Utility styling |

</details>

<details>
<summary><strong>Backend</strong></summary>
<br>

| Technology | Role |
|---|---|
| Tauri 2 | Desktop shell and IPC bridge |
| windows (WASAPI) | Shared and exclusive-mode audio I/O, device notifications |
| asio-sys | ASIO driver I/O |
| vst3-rs | VST3 hosting bindings |
| Raw FFI (no crate) | VST2 hosting — direct `AEffect`/dispatcher ABI, no SDK dependency |
| Raw FFI (no crate) | CLAP hosting — direct C ABI, no SDK dependency |
| windows-sys | Native Win32 interop — window embedding, tray, DPI, process/job management |
| ringbuf | Lock-free audio buffers |
| parking_lot | Fast synchronization primitives |
| deep_filter & tract | DeepFilterNet 3 ONNX neural inference engine with dedicated MMCSS Pro Audio worker thread |
| nnnoiseless | RNNoise suppression (Noise Suppressor add-on) |
| serde / serde_json | Session, preset, and IPC serialization |
| sysinfo | CPU and RAM monitoring |

</details>

---

## Getting Started

### Prerequisites

- Node.js 20+
- pnpm 9+
- Rust stable 1.77+
- Tauri CLI v2
- Visual Studio Build Tools with the C++ workload
- LLVM (libclang) and the Steinberg ASIO SDK — see [Audio Notes](#audio-notes)

### Install and Run

```powershell
pnpm install
pnpm tauri dev
```

### Build

```powershell
pnpm tauri build
```

Optional checks:

```powershell
pnpm build
cd src-tauri
cargo check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

### Release Signing

If you build signed updater artifacts, set `TAURI_SIGNING_PRIVATE_KEY` before running a release build. If the key is password-protected, also set `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`.

```powershell
$env:TAURI_SIGNING_PRIVATE_KEY = @"
PASTE_YOUR_PRIVATE_KEY_HERE
"@
pnpm tauri build
```

---

## Audio Notes

ReLightHost talks to WASAPI directly and to ASIO through `asio-sys`. ASIO is the lowest-latency path when a driver is available; WASAPI runs in shared mode (using the engine's shortest period when the driver offers one) or exclusive mode (float, 24-bit or 16-bit PCM, whichever the device accepts).

Input and output on different devices run on different clocks; the output side resamples by a fraction of a percent to follow the input instead of dropping or repeating samples. The footer shows latency, lost frames (xruns) and momentary / short-term loudness (LUFS).

`asio-sys` needs the Steinberg ASIO SDK and libclang at build time: install LLVM (`winget install LLVM.LLVM`, with `LIBCLANG_PATH` pointing at its `bin` folder) and set `CPAL_ASIO_DIR` to the location of the Steinberg ASIO SDK before building.

```powershell
$env:CPAL_ASIO_DIR = "C:\ASIO_SDK"
```

With Steinberg's current SDK download, also add the SDK root to the include path, since its headers include each other relative to it: set `CXXFLAGS` and `BINDGEN_EXTRA_CLANG_ARGS` to `-IC:/ASIO_SDK` (forward slashes).

---

## Plugin Support

| Format | Extension | Hosting | GUI | Notes |
|---|---|---|---|---|
| VST3 | `.vst3` | `vst3-rs` (COM/vtable bindings) | Native when supported | Binary state persistence |
| VST2 | `.dll` | Raw FFI, no crate | Plugin-provided, native window | Chunk-based state persistence (`effGetChunk`/`effSetChunk`) |
| CLAP | `.clap` | Raw FFI, no crate | Plugin-provided | Native plugin format support |
| Add-ons | - | Native Rust DSP | React UI | Processors shipped with the app (`addons/`) |

### Default Scan Paths

Windows:

```
C:\Program Files\Common Files\VST3
C:\Program Files\VSTPlugins
C:\Program Files\Steinberg\VSTPlugins
C:\Program Files\Common Files\CLAP
%LOCALAPPDATA%\Programs\Common\CLAP
%LOCALAPPDATA%\Programs\Common\VST2
```

Custom directories can be added from Plugin Settings.

---

## Crash Resilience

A plugin crashing the whole app is the worst failure mode for a live audio host, so ReLightHost layers a few defenses:

- **Panic protection** — Rust-side panics inside a plugin call are caught and turned into a bypass instead of taking the process down.
- **Native fault guard** — an access violation (or similar hardware fault) raised inside a plugin's `process()` call is caught by an SEH guard; the plugin is bypassed for good and never called again.
- **Per-block safety** — the plugin chain never blocks the real-time audio callback waiting on a plugin; a busy or slow plugin is skipped for that block rather than causing an underrun.
- **Isolate (per plugin, opt-in)** — a VST3/VST2/CLAP plugin can be switched to run in its own process from its slot menu. If it crashes anywhere (audio, editor, its own threads), only that plugin stops: its card shows the crash and **Restart plugin** brings it back with its last saved settings. Costs two context switches per block, no added latency.
- **Out-of-process scanning** — each plugin binary is probed in a child process, so a plugin that crashes while being scanned only takes that child down.
- **Unclean-exit report** — if the app disappeared last time, the next launch names the plugin(s) that were loaded when it happened.

> **Limit:** unless isolated, plugins are hosted in-process. Only faults raised during audio processing are guarded: a native crash elsewhere in a plugin's code (its editor, its own threads, load/unload) or memory it corrupted before faulting can still end the app; the autosaved session is restored on the next launch.

---

## Add-ons & Pro-Audio GUI

The add-ons (one crate plus its React UI each, under `addons/`) are compiled into the host with dedicated low-latency algorithms and high-end hardware-inspired visual editors (rotary knobs with 5x precision `Shift` fine-tuning, dynamic interactive curves, real-time oscilloscopes, and neural energy meters):

### AI Noise Suppressor (DeepFilterNet 3 Pro)

State-of-the-Art speech enhancement powered by [DeepFilterNet 3](https://github.com/Rikorose/DeepFilterNet) with deep complex-valued spectrogram filtering and ERB psychoacoustic denoising.
- **Embedded low-latency model** (`DeepFilterNet3_ll_onnx` at 10ms frame hop, 48 kHz); other device rates (44.1 / 88.2 / 96 / 192 kHz) are resampled around it.
- **Mono-aware**: when both channels carry the same signal (a mono microphone), a single-channel model runs instead of two.
- **Lock-free real-time audio isolation**: In-flight audio never blocks; neural inference executes asynchronously on an MMCSS *Pro Audio* priority worker thread via lock-free SPSC ring buffers.
- **Visuals & Controls**: High-res dual oscilloscope (raw noise floor vs clean voice), pulsating neural VAD speech energy orb, max attenuation limit (0–60 dB), Post-filter Strength, wet/dry mix, and output trim.

### Compressor Pro

Feed-forward RMS compressor with quadratic soft-knee, makeup gain, and parallel wet/dry mixing.
- **Visuals & Controls**: Interactive dynamic transfer curve with draggable knee threshold handle, real-time audio dot tracker, 1:1 unity line, and vertical Gain Reduction (GR) meter.

### Voice Designer

Four-stage vocal enhancement channel strip:
- **3-Band Semi-Parametric EQ**: Interactive 20Hz–20kHz logarithmic Bode plot canvas with draggable Low (200Hz), Mid (2kHz), and High (8kHz) gain nodes.
- **Tape Saturation (Drive)**: Harmonic warmth generation.
- **Stereo Doubler (Width)**: Haas-effect stereo widening.
- **Limiter (Ceiling)**: Lookahead brickwall peak protection (-12 dB to 0 dB).
- **Gate, High-pass and De-esser**: Downward expander, 20–200 Hz rumble filter and sibilance control, each off by default.

### Noise Suppressor (RNNoise)

Ultra-lightweight classic neural speech denoiser powered by RNNoise with live dual-layer oscilloscope, neural VAD orb, gating threshold, and gain compensation.

---

## Project Structure

```
ReLightHost/
├── src/                        # Frontend (React + TypeScript)
│   ├── App.tsx                 # Session restore and window lifecycle
│   ├── components/             # Layout, chain, audio, plugin, settings, GUI panels
│   ├── stores/                 # Zustand state stores
│   └── lib/                    # Tauri wrappers and shared types
├── addons/                     # Add-ons: one crate + React UI each
│   ├── api/                    # AddonProcessor trait and descriptors
│   ├── compressor/  deep-filter/  noise-suppressor/  voice/
│   ├── ui-common/              # Shared GUI components (knobs, meters, host.ts)
│   ├── golden/                 # Golden renders for the DSP regression tests
│   └── registry.ts             # Add-on GUI registry
└── src-tauri/                  # Backend (Rust)
    ├── src/
    │   ├── lib.rs               # App state, commands, tray setup
    │   ├── audio/               # Audio engine, WASAPI / ASIO backends, VU meter
    │   ├── bootstrap/           # Window and tray bootstrapping
    │   ├── commands/            # IPC commands
    │   ├── core/                # Session, autosave, timing, threading
    │   ├── domain/               # Config and preset models
    │   └── plugins/
    │       ├── core/             # Scanner, instance manager, crash protection
    │       ├── processor/        # VST3 / VST2 / CLAP hosting (raw FFI)
    │       ├── gui/               # Native plugin editor window embedding
    │       └── addons.rs          # Add-on registry (wires in addons/*)
    └── icons/tray/               # Tray menu icons
```

---

## Contributing

Contributions are welcome. Open an issue first if you want to discuss a larger change.

```bash
pnpm build
cd src-tauri && cargo check
```

---

<div align="center">

Made with 💖 by Gyn

</div>
