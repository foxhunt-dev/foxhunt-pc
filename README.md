# Yellowstone — Native PC Port & Launcher

Cleanroom **Direct Native PC Binary Port**, **Vendored D3D12/DXR/Audio/HID Engine**, and **Native Windows Desktop Launcher** (`YellowstoneLauncher.exe`) for retail build `1.0.2.1`.

> **Zero Game Files Policy:** This repository contains **zero** copyrighted game files, retail binaries, assets, saves, or precompiled game shaders. The retail game folder is strictly **read-only** at all times — `game_pc_native.exe` and the shader cache are generated locally from the user's own retail files via one click inside `YellowstoneLauncher.exe`.

---

## Highlights (Wave 2 — Zero Frame Generation)
- **100% Native x86-64 Execution** (`game_pc_native.exe` + single unified `yellowstone_pc.dll`, zero console shim DLLs).
- **Native Windows Desktop Launcher (`YellowstoneLauncher.exe`)**:
  - One-click **GPU Presets**: **RTX 3090 (24 GB)**, **RTX 5090 / 4090 (Ultra Raw)**, **12–16 GB High-FPS (Series S)**, and **Custom**.
  - One-click **Native PC Binary Setup** (runs `yellowstone_recomp_cli.exe --port-pc` + `--rebind-dll` locally, strictly read-only on your game folder).
  - Built-in **Offline Shader Precompiler** with live D3D12 GPU probing (`WaveLaneCountMax` + descriptor heap capacity) and multi-threaded GFX10 -> DXIL SM 6.6 translation directly into `pc_storage/shaders` to eliminate first-play shader stutter.
- **Verified Raw Performance (Frame Generation OFF, DLSS 4 Quality `0.67`, RTX 5090 + 9950X3D):**
  - **1080p Series X + Ultra:** **`88.5–89.7 FPS`** (`11.4 ms` med, `13.7 ms` 99th, `14.6 ms` worst frame, `0` dropped draws)
  - **1440p Series X + Ultra:** **`79.9 FPS`** (`12.5 ms` med, `15.6 ms` 99th, `15.9 ms` worst frame, `1.6 ms` CPU prep, `0` dropped draws)
- **Full Native PC Input & Audio:** Native Win32 HID DualSense / DualSense Edge / DualShock 4 (Bluetooth & USB + CRC-32 rumble), XInput `0..3`, keyboard stand-in, native WASAPI/XAudio2 mix, AVX2 FFT convolution reverb (`XDsp*`), and MMCSS `"Pro Audio"` XMA2 + Opus/SRC decoders.
- **D3D12 Agility SDK `1.620.2` via `ID3D12DeviceFactory`:** Unlocks `ID3D12Device15` + `D3D12_OPTIONS22` (64-bit byte-offset buffer views) and `D3D12_OPTIONS16` (ReBAR `GPU_UPLOAD` heap) on bare Windows 10/11 without Developer Mode.

---

## Repository Layout
- `launcher/` — Native Windows desktop GUI (`YellowstoneLauncher.exe`, `eframe`/`egui` + offline shader precompiler)
- `gpu_engine/` — Optimized vendored D3D12 / DXR 1.1 / DLSS 4 / Scarlett GPU compute detiler engine
- `gpu_bridge/` — Static Rust library (`yellowstone_gpu_bridge.lib`) linking `gpu_engine` + native XMA2/Opus decoders into `yellowstone_pc.dll`
- `crates/` — Self-contained pure-Rust support crates (`foxhunt-core`, `foxhunt-formats`, `foxhunt-game`, `foxhunt-loader`, `foxhunt-pe`, `foxhunt-pipeline`, `foxhunt-shader`, `foxhunt-tracy`)
- `src/` & `include/` — C++20 PE32+ static rewriter, `.recomp` hook dispatcher, Win32 HID DualSense + XInput, WASAPI audio, cleanroom GDK/Xbox Live surface, and DirectStorage
- `tools/` — `yellowstone_recomp_cli` (offline PE rewriter & DLL rebinder) and CLI diagnostics
- `tests/` — CTest verification suite (`yellowstone_recomp_tests`)
- `docs/devlog/` — Engineering devlog ([yellowstone-devlog.md](docs/devlog/yellowstone-devlog.md))

---

## Building From Source (Windows 10/11 x64)

Prerequisites: **Visual Studio 2022/2026 Build Tools (C++20)**, **CMake >= 3.24**, **Ninja**, and **Rust >= 1.88**.

```powershell
# Portable AVX2 build (runs on any modern Intel or AMD CPU):
cmd /c "`"C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\VC\Auxiliary\Build\vcvars64.bat`" >nul && set RUSTFLAGS=-C target-cpu=x86-64-v3 && cargo build --release -p yellowstone-gpu-bridge -p yellowstone-launcher && cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Release && cmake --build build && ctest --test-dir build --output-on-failure"
```

*(For local maximum performance on Zen 5 / AVX-512 rigs, replace `-C target-cpu=x86-64-v3` with `-C target-cpu=native`.)*

---

## Quick Start (End User)
1. Extract the release folder (`YellowstoneLauncher.exe`, `yellowstone_pc.dll`, `yellowstone_recomp_cli.exe`, `D3D12\D3D12Core.dll`, `dlss\nvngx_dlss.dll`, `shader-replace\`).
2. Open **`YellowstoneLauncher.exe`**, select your GPU preset (e.g., **RTX 3090 (24 GB)**), and browse to your retail game folder containing `game_scarlett_master.exe`.
3. Click **Build Native PC Binary (One-Click)**, then click **Precompile Shaders Now** (recommended before first launch), and hit **PLAY**.
