# Yellowstone / Foxhunt — Native PC Port & Launcher

Cleanroom **Direct Native PC Binary Port**, **Vendored D3D12/DXR/Audio/HID Engine**, and **Native Windows Desktop Launcher** (`YellowstoneLauncher.exe`) for retail build `1.0.2.1` — supporting both **NVIDIA RTX (DLSS 4)** and **AMD Radeon RX (FSR 3.1 / 4)**.

> **Zero Game Files Policy:** This repository and all release archives contain **zero** copyrighted game files, retail binaries, assets, saves, or precompiled game shaders. Your retail game folder is kept strictly **read-only** at all times — `game_pc_native.exe` and the local shader cache are generated offline on your PC from your own retail files via one click inside `YellowstoneLauncher.exe`.

---

## Highlights (v0.26.0 — Waves 1–26)

- **100% Native x86-64 Execution** (`game_pc_native.exe` + unified `yellowstone_pc.dll`, zero console shim DLLs, zero CPU emulation, strictly offline).
- **NVIDIA RTX & AMD Radeon RX Support:**
  - **NVIDIA RTX:** DLSS 4 Super Resolution with smart per-mode Transformer presets (**Preset K** default for DLAA / Quality / Balanced to minimize edge/foliage shimmer, **Preset M** for Performance / Ultra Performance), FidelityFX reactive & transparency mask forwarding, optional DLSS Frame Generation (`OFF` by default), and one-click NVIDIA 2048 MiB shader heap profile (`DRS 0x001ABC0F`).
  - **AMD Radeon RX:** Native AMD FidelityFX FSR 3.1 / 4 Super Resolution & optional FSR 3.1 Frame Generation (`OFF` by default), auto-selected on first launch when an AMD GPU is detected.
- **High-Speed Open-World Pipeline:**
  - Hybrid Deferred `CmdStream` + 6-worker Parallel Replay (`-79.6%` host command lists), Async Pipelined Present, compact 24 B `CmdOp`, zero GPU→CPU copyback (`0.0 MB/frame`), DXR 1.1 hardware ray tracing with TLS TLAS prebuild cache, and **30–50× faster AVX2 SIMD `zlib-rs` DirectStorage** pinned off the primary gaming CCD (CCD1 isolation on dual-CCD Ryzen X3D CPUs).
- **Native PC Input, Audio & First-Party Mods:**
  - Sony **DualSense / DualSense Edge / DualShock 4** (native Win32 HID over USB & Bluetooth with rumble + automatic PlayStation button prompts — no DS4Windows or Steam Input needed), **Xbox / XInput** (`0..3`), and **Keyboard + Raw Mouse-Look** (`F8`).
  - Native Windows WASAPI / XAudio2 mix, AVX2 FFT convolution reverb, and dedicated MMCSS `"Pro Audio"` XMA2 + Opus/SRC decoders.
  - Built-in mod loader (`mods\*.dll` / `*.asi`) shipping with first-party **PC Graphics Settings** (hooked directly into GTA VI's native Pause Menu + `F10` / `L1+R1+Options` with live Save-and-Restart) and **Teleport Menu** (`F9` / `F11`).
- **D3D12 Agility SDK `1.620.2` via `ID3D12DeviceFactory`:** Enables `ID3D12Device15` + `D3D12_OPTIONS22` (64-bit byte-offset buffer views) and `D3D12_OPTIONS16` (ReBAR `GPU_UPLOAD` heap) on bare Windows 10/11 without Developer Mode.

---

## Step-by-Step Install & Launcher Guide (End User)

### Requirements
- **OS:** Windows 10 or Windows 11 (64-bit) with up-to-date NVIDIA or AMD drivers
- **CPU:** Any modern x86-64 CPU with AVX2 (Intel Haswell+ / AMD Zen 1+ — portable `x86-64-v3` binary)
- **GPU:** DirectX 12 / DXR 1.1+ GPU (**NVIDIA RTX 20/30/40/50** or **AMD Radeon RX 6000/7000/9000**)
- **Game Files:** Your own retail `1.0.2.1` folder containing `game_scarlett_master.exe` (kept strictly read-only)

### Which Release Zip Should I Download?
Both portable archives contain the exact same portable AVX2 runtime, **both** NVIDIA `dlss\` and AMD `fsr\` libraries, Agility SDK `1.620.2`, `YellowstoneLauncher.exe`, and `mods\`:
- **`Yellowstone-PC-Portable.zip`** — Universal portable bundle (auto-detects NVIDIA RTX or AMD Radeon on first launch).
- **`Yellowstone-PC-RTX3090.zip`** — Same universal NVIDIA + AMD bundle with the **RTX 3090 (24 GB)** preset pre-configured (`1440p · Series X Ultra · DLSS 4 Quality Preset K · 20 GB VRAM Cap · Frame Gen OFF`).

### Step-by-Step Setup in `YellowstoneLauncher.exe`

1. **Extract the Zip to Its Own Folder**
   - Extract `Yellowstone-PC-Portable.zip` (or `Yellowstone-PC-RTX3090.zip`) into a dedicated folder such as `D:\Yellowstone-PC\`.
   - **Do NOT extract it inside your retail game folder.** Keep your retail folder separate and untouched.

2. **Launch `YellowstoneLauncher.exe`**
   - Double-click `YellowstoneLauncher.exe`.
   - On first run, the launcher automatically probes your GPU and selects an appropriate preset (**RTX 3090 (24 GB)** on NVIDIA or **AMD RX 7900 / 9070 XT** on AMD). You can switch presets anytime on the **Overview** tab (**RTX 5090**, **RTX 3090**, **AMD RX 7900 / 9070 XT**, **AMD RX 7800 XT**, or **High-FPS 1080p**).

3. **Select Your Retail Game Folder**
   - On the **Overview** tab, click **`SELECT GAME FOLDER`** (or go to the **Game Files** tab and click **`BROWSE...`**).
   - Pick the folder containing `game_scarlett_master.exe`. Your retail folder is only ever read — never modified.

4. **Build the Native PC Binary (One-Time, Offline)**
   - Click **`BUILD NATIVE PC BINARY`** on the **Overview** tab.
   - The launcher runs `yellowstone_recomp_cli.exe` locally to generate `game_pc_native.exe` in your Yellowstone folder (takes a few seconds).

5. **NVIDIA RTX Only — Apply the 2048 MiB Shader Heap Fix (One-Time)**
   - If the **Overview** tab shows an amber warning (`NVIDIA Shader Heap is at default 512 MiB`), click **`APPLY 2048 MiB FIX (ADMIN)`** and approve the UAC prompt.
   - This raises NVIDIA's per-app D3D12 shader heap (`DRS 0x001ABC0F`) for `game_pc_native.exe` from 512 MiB → 2048 MiB, preventing the ~10-minute `0x887A0005` Device Removed crash during extended open-world play.
   - *(AMD Radeon users do not need this step — the warning is automatically hidden on AMD GPUs.)*

6. **Precompile Shaders (Recommended Before First Launch)**
   - Click **`PRECOMPILE SHADERS`** (or open the **Shader Cache** tab) and click **`PRECOMPILE ALL SHADERS`**.
   - This translates retail GFX10 shaders into native PC DXIL SM 6.6 for your exact GPU into `pc_storage\shaders`, eliminating first-play shader compile stutter.

7. **Customize Graphics & Controls (Optional)**
   - **Graphics tab:** Choose **Display Mode** (`Borderless Fullscreen` recommended), **Resolution**, **Console Mode / Profile**, **Upscaler** (`Auto`, `NVIDIA DLSS 4`, or `AMD FSR 3.1 / 4`), **DLSS Preset** (`Preset K` recommended for DLAA/Quality/Balanced), **Sharpening** (`0.05` subtle or `0.0` off), **Frame Generation** (`OFF` by default), and **Mods (`mods\`)**.
   - **Controls & Input tab:** Set **Button Prompts** (`Auto`, `PlayStation`, `Xbox`, or `Keyboard`) and **PC Mouse-Look Sensitivity**.

8. **Click `PLAY YELLOWSTONE`!**
   - All saves, shader caches, settings, and logs stay cleanly inside `pc_storage\` next to `YellowstoneLauncher.exe`.

---

## In-Game Hotkeys & Controls

| Action | Keyboard / Mouse | Controller |
| :--- | :--- | :--- |
| **Telemetry HUD (Mini / Full / Off)** | `F3` | — |
| **PC Graphics Settings & Save+Restart** | `Pause → Settings → PC Graphics` or `F10` | `L1 + R1 + Options` |
| **Raw Mouse-Look Toggle** | `F8` (`Esc` releases cursor) | — |
| **Teleport Menu (bundled mod)** | `F9` / `F11` | — |

- **PlayStation DualSense / DualSense Edge / DualShock 4:** Plug-and-play over USB or Bluetooth with native rumble and automatic PlayStation prompts (close DS4Windows / Steam Input if running).
- **Xbox / XInput:** Plug-and-play (slots `0–3`).

---

## Repository Layout

- `launcher/` — Native Windows desktop GUI (`YellowstoneLauncher.exe`, `eframe`/`egui` + `wgpu` + offline shader precompiler)
- `gpu_engine/` — Optimized vendored D3D12 / DXR 1.1 / DLSS 4 / FSR 3.1 / Scarlett GPU compute detiler engine
- `gpu_bridge/` — Static Rust library (`yellowstone_gpu_bridge.lib`) linking `gpu_engine` + AVX2 `zlib-rs` + native XMA2/Opus decoders into `yellowstone_pc.dll`
- `crates/` — Self-contained pure-Rust support crates (`foxhunt-core`, `foxhunt-formats`, `foxhunt-game`, `foxhunt-loader`, `foxhunt-pe`, `foxhunt-pipeline`, `foxhunt-shader`, `foxhunt-tracy`, `yellowstone-mod-sdk`)
- `mods/` — First-party native mods (`mods\*.dll`)
- `src/` & `include/` — C++20 PE32+ static rewriter, `.recomp` hook dispatcher, Win32 HID DualSense + XInput, WASAPI audio, cleanroom GDK/Xbox Live surface, and DirectStorage
- `tools/` — `yellowstone_recomp_cli` (offline PE rewriter & DLL rebinder)
- `tests/` — CTest verification suite (`yellowstone_recomp_tests`)
- `docs/devlog/` — Engineering devlog ([yellowstone-devlog.md](docs/devlog/yellowstone-devlog.md))

---

## Building From Source (Windows 10/11 x64)

Prerequisites: **Visual Studio 2022/2026 Build Tools (C++20)**, **CMake >= 3.24**, **Ninja**, and **Rust >= 1.88**.

```powershell
# Portable AVX2 release build (runs on any modern Intel or AMD CPU):
cmd /c "`"C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\VC\Auxiliary\Build\vcvars64.bat`" >nul && set RUSTFLAGS=-C target-cpu=x86-64-v3 && cargo build --release -p yellowstone-gpu-bridge -p yellowstone-launcher && cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Release && cmake --build build && ctest --test-dir build --output-on-failure"
```

Or use `scripts/build_local.ps1` (`-NativeCpu` optional for local AVX-512/Zen 5 tuning).
