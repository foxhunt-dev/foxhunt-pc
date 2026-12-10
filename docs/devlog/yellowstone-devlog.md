# Yellowstone — Native PC Port Engineering Devlog & Roadmap

> **Unified Native PC Runtime (`game_pc_native.exe` + `yellowstone_pc.dll`)**
> *Cleanroom static PE rewrite & vendored D3D12/DXR/Audio/HID PC engine for retail build `1.0.2.1` (strictly read-only game directory)*
>
> **Last Updated:** `2026-12-10` · **Target Focus:** Maximum **RAW Native FPS** (Frame Generation **OFF** by default), flat frametimes, and lean VRAM/RAM
> **Reference Rig:** AMD Ryzen 9 9950X3D (16c/32t · 96 MB 3D V-Cache CCD0) · NVIDIA RTX 5090 (32 GB, ReBAR `GPU_UPLOAD` active) · 64 GB DDR5 · Windows 11 · D3D12 Agility SDK `1.620.2` (`ID3D12Device15` + `D3D12_OPTIONS22`)

---

## Quick Telemetry Snapshot (Zero Frame Generation)

| Preset / Resolution | Upscaler (Internal -> Output) | Raw In-Game FPS | Median / 95th / 99th / Max | Heavy ~8.5k-Draw City | CPU Prep | System RAM | Dropped Draws |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **Series X + Ultra** (`1440p`, unrecorded, **DXIL Opt Wave 4**) | DLSS 4 Balanced Preset M + 20% NIS (`1488x832` -> `2560x1440`) | **`74.7–76.8 FPS`** (avg **`75.5`**) | **`13.3 / 14.0 / 14.5 / 14.7 ms`** (`69.0 FPS` 1% low) | **`49.5 FPS`** (`20.2 ms`, 8.1k draws) | **`1.7 ms`** | **`10.3 GB`** | **`0`** |
| *Previous Series X + Ultra (`1440p`, Wave 3 / `bd2bec4`)* | *DLSS 4 Balanced Preset M + 20% NIS (`1488x832` -> `2560x1440`)* | *`69.8 FPS`* | *`14.4 / 15.8 / 16.3 / 16.7 ms`* (`61.3 FPS` 1% low) | *`~44–45 FPS`* | *`1.7 ms`* | *`10.3 GB`* | *`0`* |
| **Series X + Ultra** (`1080p`, unrecorded, **Wave 2**) | DLSS 4 Quality (`1280x720` -> `1920x1080`) | **`88.5–89.7 FPS`** | **`11.4 / 13.1 / 13.7 / 14.6 ms`** | **`61.7 FPS`** (`15.3 ms` med) | **`1.7 ms`** | **`10.55 GB`** | **`0`** |
| **Series X + Ultra** (`1440p`, unrecorded, **Wave 2**) | DLSS 4 Quality (`1712x960` -> `2560x1440`) | **`79.9 FPS`** | **`12.5 / 14.8 / 15.6 / 15.9 ms`** | **`63.0 FPS`** (`15.2 ms` med) | **`1.6 ms`** | **`10.70 GB`** | **`0`** |
| *Previous Series X + Ultra (`1080p`, Wave 1)* | *DLSS 4 Quality (`1280x720` -> `1920x1080`)* | *`82.7–82.8 FPS`* | *`11.6 / 13.6 / 15.9 ms`* | *`61.3 FPS` (`15.2 ms` med)* | *`1.8–1.9 ms`* | *`9.38 GB`* | *`0`* |
| *Previous Series X + Ultra (`1440p`, pre-Wave 1/2)* | *DLSS 4 Quality (`1712x960` -> `2560x1440`)* | *`63.0–63.3 FPS`* | *`15.8 / 17.7 / 18.7 ms`* | — | *`2.0–2.1 ms`* | *`~10.0 GB`* | *`0`* |
| **Series S + High-FPS** (`1440p`, unrecorded) | DLSS 4 Balanced (`1488x832` -> `2560x1440`) | **`66.5–68.5 FPS`** | **`14.6–15.0 ms`** | — | **`1.7 ms`** | **`9.5 GB`** | **`0`** |
| *Reference Foxhunt `dist` baseline* | *Zen 5 Fat-LTO baseline on same PC* | *`53.4–58.5 FPS`* | *`17.1–18.7 ms`* | — | *`2.5–2.9 ms`* | — | *`0`* |

- **GPU Utilization:** `95–100% BUSY` · **`0.0–0.1 ms` GPU wait** · **Zero** frame generation (`FOXHUNT_DLSS_FG=0`) · **Zero** sky/denoiser flicker.
- **Frametime rock-solidity (zero spikes above `16 ms`!):**
  - `1080p` Series X + Ultra (436 settled frames): **`11.4 ms`** median, **`13.7 ms`** 99th (`73.0 FPS` 1% low), **`14.6 ms` worst single frame** (`68.5 FPS` min), **`0.8 ms`** median frame-to-frame delta.
  - `1440p` Series X + Ultra (398 settled frames): **`12.5 ms`** median, **`15.6 ms`** 99th (`64.1 FPS` 1% low), **`15.9 ms` worst single frame** (`62.9 FPS` min — every single frame >60 FPS raw!).

---

## Architecture Status: Native PC vs Console Translation Surface

Yellowstone performs **zero CPU emulation**. The rewritten binary (`game_pc_native.exe`) executes x86-64 instructions directly on host silicon with offline `.recomp` trampolines and a single unified native runtime DLL (`yellowstone_pc.dll`).

| Subsystem | Status | Implementation | Remaining Console Translation / Work |
| :--- | :---: | :--- | :--- |
| **1. Binary & Loader** | **100% Native** | Offline PE static rewriter, `.recomp` trampoline table, unified `yellowstone_pc.dll` IAT (zero shim DLLs) | None — direct native x86-64 Windows PE execution |
| **2. CPU Scheduling & OS** | **100% Native** | Ryzen 9950X3D 96 MB 3D V-Cache CCD0 thread affinity (`mask=0xFFFF`), 0.5 ms `NtSetTimerResolution`, virtual `ConsoleMode` registry hooks | None |
| **3. Graphics Pipeline (`gpu_engine`)** | **~85% Optimized** | Vendored Zen 5 Fat-LTO D3D12 engine; lock-free `SingleOwner` `HostList` (`deferred`/`scratch`/`named`/`entries`/`leases`/`open_uavs`); zero-clone `Memo::find`; dirty-range `Sent::constants`; `uint4`/`uint2` ReBAR copy-scatter (`1024 B` chunk / `256 KiB` cap); targeted `D3D12_BUFFER_BARRIER`s (`heapfeed` + `pieces` + `Shadow::owned`); scoped RTAS & targeted UAV barriers; Agility SDK `1.620.2` (`ID3D12Device15`) | D3D12X -> PC D3D12 command/shadow translation; next: cross-call `BarrierX` coalescing, selective `behind_copies()`, inter-list bubble reduction |
| **4. Shaders, Upscaling & RT** | **Cached Native** | GFX10 -> DXIL SM 6.6 static shader translation cached on disk; DLSS 4 (Preset M); DXR 1.1 hardware ray tracing | Console shaders ship as AMD GFX10 machine code (translated once & disk-cached); next: incremental TLAS refits |
| **5. Audio Pipeline** | **Native PC + SW Codecs** | Native Windows `xaudio2_9.dll` / WASAPI mix; AVX2 FFT convolution reverb (`XDsp*`); MMCSS `"Pro Audio"` XMA2 hardware decoder (`AcpHal*`); `opus-pure` + pitch-ramp SRC (`XApu*`) | PC lacks Xbox SHAPE/APU silicon, so XMA2 & Opus/SRC decode on dedicated background CPU thread |
| **6. Input, Storage & Platform** | **100% Native** | Native Win32 HID for Sony DualSense / DualSense Edge / DualShock 4 (Bluetooth & USB + CRC-32 rumble), XInput slots `0..3`, keyboard/mouse, Win32 file I/O + AVX2 `zlib-rs`/`bcpack`, local disk `XGameSave` | Offline cleanroom GDK/Xbox Live surface (`XUser`/`XAsync`/`XPackage`) |

---

## Engineering Roadmap (Next Optimization Waves)

### Wave A — GPU Barrier & Command-List Efficiency (Shipped & Verified)
- [x] **Agility SDK `1.620.2` via `ID3D12SDKConfiguration1::CreateDeviceFactory`** (`host.rs`): enables `ID3D12Device15` + `D3D12_OPTIONS22` (`CreateByteOffsetViewsSupported=true`) without PE exports on `game_pc_native.exe`, permanently fixing the 4 GiB buffer-view device-removal crash (`0x887A0005`).
- [x] **Targeted `D3D12_BUFFER_BARRIER` lowering (`heapfeed`, `pieces`, `Shadow::owned`)** (`barriers.rs`, `shadow.rs`): replaces full-GPU L2-flushing `D3D12_GLOBAL_BARRIER`s with targeted `D3D12_BUFFER_BARRIER`s (with per-resource subsumption & coalescing and non-allocating `shadow::existing_exclusive`).
- [x] **Scoped RTAS Enhanced Barrier & Targeted UAV Barriers** (`rt.rs`, `host.rs`): replaces legacy full-GPU null-resource UAV stalls in RTAS post-build, `give_sizes`, `HostList::prelude`, `card_constants_at`, `small_and_heap_send`, and `card_before` with scoped Enhanced or per-resource UAV barriers.
- [x] **Deferred cross-call barrier coalescing & `access_covers` fix** (`barriers.rs`, `host.rs`): accumulate adjacent `BarrierX` calls on `HostList` and flush once before Draw/Dispatch/Indirect/Copy/Clear/Close; fixed `access_covers` so narrower barriers never wrongly absorb `ACCESS_COMMON`.
- [x] **Hybrid Deferred Command-Stream Replay & Adaptive List Merging** (`cmdstream.rs`, `host.rs`, `perf_flags.rs`): cuts host command lists by **-50% (`205.0 -> 102.4/frame`)** with adaptive worker-thread auto-materialization (`FOXHUNT_DEFERRED_MAX_OPS=256`), boosting real unprofiled Vice City FPS **`60.59 -> 61.95 FPS`**, p95 **`17.63 -> 16.96 ms`**, and p99 **`18.41 -> 17.64 ms`**.

### Wave B — CPU Recording & Copy-Queue Overlap (Shipped & Verified)
- [x] **Vectorized `uint4`/`uint2` Copy-Scatter + ReBAR `GPU_UPLOAD` ring + wider `1024 B` / `256 KiB` scatter envelope** (`host.rs`, `heapfeed.rs`): upgraded `COPY_SCATTER_CS` to 128-bit `Load4`/`Store4`, placed the scatter descriptor ring in ReBAR VRAM, moved `HeapBatch::target` to `&'static ID3D12Resource`, replaced `copy_waited` mutex with `[AtomicU64; 2]`, and slashed DMA copies `147 -> 72/frame` (fed-heap DMA fallbacks `-96%`, `78 -> 3/frame`).
- [x] **Dirty-range root constant updates & zero-clone `Memo::find`** (`draw.rs`): diffs `[first..=last]` dirty dwords in `Sent::constants` across `9,109` constant binds/frame, borrows `&Arc<Shadow>` from `Memo::find` (zero atomic refcount bouncing across recording threads), and uses cached `s.gpu_base()` in `view_bias`.
- [x] **Lock-free `HostList` recording fields** (`host.rs`): moved `deferred` (`SingleOwner<RefCell<Deferred>>`), `scratch`, `named`, `entries`, `away`, `twins`, `leases`, `open_uavs`, and `indirect_args` off `Mutex` to zero-lock `SingleOwner<T>`.
- [ ] **Selective `behind_copies()` synchronization** (`host.rs`): eliminate the remaining `0.15 ms/frame` graphics-queue stall behind copy-queue uploads on submissions that don't read newly-written heap ranges.

### Wave C — Long-Session Streaming & Memory Hygiene
- [ ] **Open-world VRAM/RAM stability soak** (`F9`/`F11` teleport & driving tours): tighten idle `shadow` / `scratch` / `BVH` eviction so VRAM stays flat around `6.7–8.1 GB` and RAM around `9.5–10.0 GB` over multi-hour sessions.
- [ ] **Optional DualSense adaptive trigger forwarding** (`pc_platform.cpp`): map RAGE trigger resistance curves onto Bluetooth/USB DualSense `0x31`/`0x02` output reports.

---

## Devlog History

### Entry 28 — `2026-12-10` · Wave 16 + 17B: CPU Hotspot Fast Paths & Async Pipelined Present (`74.09 FPS` Avg / `74.6` Peak DLSS 4 Quality, `62.3 FPS` 1% Low, `57.9 FPS` DLAA 1% Low)
- **Live Thread-CPU & RIP Hotspot Profiling (`1080p` Series X Ultra, `FOXHUNT_CARD_TIMES=0`, `FOXHUNT_DLSS_FG=0`):**
  - Zero-suspension `GetThreadTimes` + 728 RIP sweeps across 40 hot threads (`10.13` total cores; no thread >48% CPU) mapped the exact hottest 4 KiB pages in `yellowstone_pc.dll`: all 8 RAGE render workers spent `24–26%` CPU in `draw.rs::readable`/`table_constants`, `draw.rs::list_entry_with`/`bind`, and `draw.rs::stand`/`tablefill::entries`, while 5 RAGE workers spent `6–7%` CPU in `slotfree::defer`, `heapfeed::written`, and descriptor teardown.
  - **Proved CPU ceiling (`0.50x` vs `0.67x`):** `0.50x` DLSS Performance (`960x544`) and `0.67x` DLSS Quality (`1280x720`) produced identical frametimes (`13.6 ms` p50, `0.0 ms` GPU wait), proving `1080p` DLSS Quality at untouched Series X Ultra (`~6,100 draws/frame`) is 100% CPU-bound on RTX 5090 (`~8.6 ms` RAGE simulation/visibility/culling in `game_pc_native.exe` + `~4.9 ms` `yellowstone_pc.dll` recording/submit).
  - **Proved Deferred-Merge + Parallel Replay CPU win (`1080p` DLSS 4 Quality):** `FOXHUNT_DEFERRED_MERGE=0` (`206.3` host lists/frame) averaged **`65.82 FPS`** (`15.07 ms` p50, `17.61 ms` p99 / `56.8 FPS` 1% low, `21.30 ms` max) vs Wave 16+17B **`74.09 FPS`** (**`+8.27 FPS` / `+12.6%`**, `-1.66 ms` p50, `-1.55 ms` p99).
- **Implemented Wave 16 CPU Recording/Contention Fast Paths & Wave 17B Async Pipelined Present (`gpu_engine/src/{draw,slotfree,heapfeed,texevents,host,queue,cmdstream,perf_flags}.rs`):**
  - **`draw.rs`:** thread-local `local_constants_in_place` counter (flushed once per list instead of cross-CCD atomic bouncing per CBV); direct `fed_held_list` + `host.heap_view()` in `table_constants()` (eliminates global `FED` `Arc<Shadow>` clone/drop); compacted `Built::records` from `Vec<Option<[u64; 4]>>` (40 B) to `Vec<[u64; 4]>` (32 B) with an in-place `same_layout` fast path in `State::stand()` (skips `tablefill::entries()` + `Vec` swap/copy on `~80%` of transient tables); TLS `CAST_USE_DIRTY` guard in `State::bind()` (skips `CastUse::clear` on `~98%` of draws).
  - **`slotfree.rs`:** worker threads only push `(slot, frame)` in `slotfree::defer()` (unless `> LIMIT`), letting `Host::submit`'s `slotfree::send()` batch-drain ready slots 9x/frame off worker threads; gated `FRAME[DEFERRED]`/`MOST` behind `diagnostics`.
  - **`heapfeed.rs`:** gated `count()` behind `tracing::enabled!(DEBUG)` (eliminating `18,430` cross-CCD `LOCK XADD`s/frame); inlined tiny non-model copies (`<= 512 B`, >80% of `9,215` calls/frame) directly under `FEED` to avoid `EPOCH_IN_FLIGHT` `AcqRel`/`Release` atomic bouncing.
  - **`texevents.rs`:** lock-free 8 KiB 65,536-bit monotonic Bloom bitset (`SEEN_HANDLES: [AtomicU64; 1024]`) so `slot_freed()` returns in ~1 ns without locking `REGISTRY`/`FREED`/`HELD` on ~95% of transient view frees.
  - **`host.rs` + `queue.rs`:** **Async Pipelined Present (`SubmitJob::Present`, `FOXHUNT_ASYNC_PRESENT=1` default ON)** with `ON_SUBMIT_WORKER` deadlock guard in `drain_submit_queue()`, `PRESENTER_READY` Frame-1 sync guard, 1-frame backpressure (`pending_presents < 1`), clean fallback when `diagnostics`/`slfg`/`dlssfg`/`capture` is active, and `if !own` isolation in `Host::submit` so `execute_own(copy)` inside Frame N's async Present never steals Frame N+1's uploads.
  - **`cmdstream.rs` + `perf_flags.rs`:** expanded `ReplayPool` from `4 -> 6` workers (0% CPU when parked) and tuned default `FOXHUNT_REPLAY_CHUNK_OPS` `1600 -> 1200`.
- **Real Unprofiled Vice City Benchmarks (`FOXHUNT_CARD_TIMES=0`, `FOXHUNT_DLSS_FG=0`, `1080p` Series X Ultra, `~6,080–6,110 draws/frame`, `13/13` Rust unit tests + `1/1` CTest, `0` errors, `0` dropped draws):**
  - **DLSS 4 Quality (`0.67x`, Preset M, 20% NIS):** **`74.09 FPS`** avg (peak **`74.6 FPS`**, **`+1.85 FPS`** vs Wave 15 `72.24`, **`+8.27 FPS`** vs `DEFERRED_MERGE=0` `65.82`) · **`13.41 ms`** p50 (`-0.41 ms`) · **`15.20 ms`** p95 · **`16.06 ms`** p99 (**`62.3 FPS` 1% low**) · **`17.65 ms` avg / `18.40 ms` max** worst frame (**`-2.30 ms`** tighter than Wave 15's `20.70 ms`) · **`0.03 ms`** GPU wait (down from `0.46 ms`).
  - **Native DLAA (`1.0x`, GPU-bound on RTX 5090):** **`61.46 FPS`** avg · **`16.26 ms`** p50 · **`16.93 ms`** p95 · **`17.28 ms`** p99 (**`57.9 FPS` 1% low — new best!**) · **`0.36 ms`** median delta / **`1.12 ms`** p95 delta (new best smoothness) · **`1.98 ms`** GPU wait (`-0.75 ms` less synchronous blocking).
  - **Memory Hygiene:** Flat working set over settled runtime (`17.81 -> 17.71 GB` DLSS Q; `17.53 -> 17.44 GB` DLAA; zero memory growth).

### Entry 27 — `2026-12-09` · Wave 15: Parallel Multi-Threaded `CmdStream` Replay (`-79.6%` Host Lists, `-50%` Submit Prep, `57.6 FPS` 1% Low)
- **Implemented 4-Worker Parallel Async `CmdStream` Replay (`gpu_engine/src/cmdstream.rs`, `host.rs`, `perf_flags.rs`):**
  - Added persistent low-latency `ReplayPool` (`4` workers `foxhunt-replay-0..3`, 0% CPU when parked), `ReplaySlot<T>` completion futures, and balanced `partition_replay_chunks()` (keeps `MergedBarriers` attached to the chunk preceding its target lists).
  - Enabled unlimited deferred list merging (`FOXHUNT_DEFERRED_MAX_OPS=0`) whenever `FOXHUNT_PARALLEL_REPLAY=1` (default ON, `FOXHUNT_REPLAY_CHUNK_OPS=1600`), partitioning heavy deferred runs into up to 4 concurrent `DIRECT` command lists replayed **in parallel** with `Host::submit`'s `batch.flush`, `take_snapshots`, `texture_send`, `small_and_heap_send`, `sparse::send`, and `card_before` stages (with RAII `PendingReplays::Drop` join safety).
  - Fixed `PREP_FRAMES` accumulation in unprofiled mode so `submit:` reports exact per-frame counts (`subs=9.0`, `lists=41.8`, `deferred_merged=112.5`, `direct=3.0`, `elided_heaps=72`, `elided_roots=17`).
- **Real Unprofiled Vice City Benchmark (`FOXHUNT_CARD_TIMES=0`, `1080p` Native DLAA Ultra, Frame Gen OFF, RTX 5090, 16 settled 5s windows):**
  - **Host Command Lists:** **`205.0 → 41.8/frame` (`-79.6%`)** · `72` elided `SetDescriptorHeaps`/frame · `17` elided `SetRootSignature`/frame.
  - **Submit `preparing:` CPU:** cut in half from `7.35 ms` (single-threaded unlimited merge) down to **`3.69 ms`**, eliminating all p95/p99 submit-thread stalls (`gpuW = 2.73 ms` — CPU finishes ~2.7 ms ahead of RTX 5090 every frame).
  - **Frametimes & 1% Low (best pacing of the entire port):** **`61.55 FPS`** avg · **`16.22 ms`** p50 · **`16.94 ms`** p95 (`-0.69 ms` vs control) · **`17.36 ms`** p99 (**`57.6 FPS` 1% low**, **`-1.05 ms` / `+3.3 FPS`** vs `18.41 ms` control) · **`0.39 ms`** median frame-to-frame delta (`1.5–1.9 ms` worst delta) · `0` dropped draws · `0` GPU errors · `4/4` `cmdstream::tests` + `1/1` CTest passed.
  - **DLSS 4 Quality (`0.67x`, Frame Gen OFF, `~6,200 draws/frame`):** **`72.0–73.3 FPS`** (`13.6–13.9 ms` median, `14.8–15.2 ms` p95, `15.7–16.5 ms` p99, `40.5` host lists/frame) with only **`0.4–0.5 ms` GPU wait** — proving that with DLSS 4 Quality, the next wall to `100+ FPS` raw is the **CPU recording/submit budget (`~13.3 ms`)** alongside DXR BLAS refits & async compute on the GPU.

### Entry 26 — `2026-12-09` · Wave 14: Hybrid Deferred Command-Stream Replay (`cmdstream.rs`), Adaptive Auto-Materialization & `barriers::access_covers` Fix
- **Implemented Hybrid Deferred Command-Stream Replay (`gpu_engine/src/cmdstream.rs`, `host.rs`, `draw.rs`, `list.rs`, `barriers.rs`, `query.rs`, `indirect.rs`, `dlssfg.rs`, `hudless.rs`, `texture.rs`, `perf_flags.rs`):**
  - **Zero-allocation-per-op `CmdStream` + `ReplayState` (`cmdstream.rs`):** title worker threads record standard D3D12 draw/dispatch/mesh/indirect/state/barrier/copy/clear/query commands into reusable flat POD + interned-COM arenas without calling `ID3D12CommandAllocator::Reset` / `ID3D12GraphicsCommandList::Close`. At `Host::submit`, consecutive deferred `HostList`s replay into a single pooled `DIRECT` command list (folding adjacent `MergedBarriers` inline), eliding redundant cross-list `SetDescriptorHeaps`, `SetGraphics/ComputeRootSignature`, `SetPipelineState`, and `IASetPrimitiveTopology` calls while restoring D3D12 per-list defaults (`OMSetRenderTargets` lazily skipped when the next list immediately binds RTs, `OMSetStencilRef(0)`, non-null `OMSetBlendFactor(&[0.0; 4])` avoiding `nvwgf2umx.dll` NULL-deref, `OMSetDepthBounds(0.0, 1.0)`).
  - **Compiler-enforced hybrid direct fallback:** made `HostList::raw_list` / `raw_list7` private; rare external-SDK or diagnostic paths (`rt.rs`, `dlss.rs`, `fsr.rs`, `sharpen.rs`, `cardzones.rs`, `capture.rs`, `foxhunt_intro.rs`) call `direct_list()` / `direct_list7()`, which flushes pending barriers, opens `raw_list`, and replays `cmd_stream` transparently.
  - **Adaptive auto-materialization (`FOXHUNT_DEFERRED_MAX_OPS=256` default, `FOXHUNT_DEFERRED_MERGE=0` kill-switch):** empirically discovered that merging *all* 555 title lists on the single submit thread (`max_ops=0`) cut lists to `29.4/frame` and pushed median to `15.9 ms` (`62.3–63.1 FPS`), but drove single-thread `preparing:` from `2.45 -> 7.35 ms` (`p95 20.98 ms` jitter). Auto-materializing heavy draw lists (`>= 256` ops) right on RAGE's parallel worker cores keeps heavy draws multi-threaded while merging all small/medium lists into pooled command lists at submit.
- **Fixed `barriers::compact_entries::access_covers` bug (`gpu_engine/src/barriers.rs`):** `(wider & narrower) == narrower` previously returned `true` when `narrower == ACCESS_COMMON (0)`, allowing a narrower barrier to wrongly subsume `ACCESS_COMMON`. Fixed with explicit `ACCESS_COMMON` checks (`2/2` `barriers::compact_tests` + `2/2` `cmdstream::tests` passed, zero warnings).
- **Empirical discipline (Option B1 barriers/RTAS + Wave 12 `opt.rs`):** live A/B proved splitting depth-twin barriers into legacy `ResourceBarrier(UAV)` calls broke enhanced-barrier coalescing (`-0.3–0.5 ms`), and modifying `crates/foxhunt-shader` invalidated all 290k cached shaders (`~10+ min` cold driver PSO recompile); reverted both so the warm shader cache hits 100% and every shipped change is a verified unprofiled win.
- **Real Unprofiled Vice City A/B Benchmark (`FOXHUNT_CARD_TIMES=0`, `1080p` Native DLAA Ultra, Frame Gen OFF, RTX 5090, exact same DLL, ~15–16 settled 5s windows each):**
  - **Control (`FOXHUNT_DEFERRED_MERGE=0`, `6,129 draws/frame`):** `60.59 FPS` avg · `16.44 ms` p50 · `17.63 ms` p95 · `18.41 ms` p99 (`54.3 FPS` 1% low) · `0.47 ms` delta · `205.0` lists/frame.
  - **Option A v2 Default (`FOXHUNT_DEFERRED_MAX_OPS=256`, `6,128 draws/frame`):** **`61.95 FPS`** avg (`+1.36 FPS`, peak `62.6 FPS`) · **`16.13 ms`** p50 (`-0.31 ms`) · **`16.96 ms`** p95 (`-0.67 ms`) · **`17.64 ms`** p99 (`56.7 FPS` 1% low, **`-0.77 ms` / `+2.4 FPS`**) · **`0.46 ms`** delta · **`102.4` lists/frame (`-50.1%`)** · `~40` elided `SetDescriptorHeaps`/frame · `0` dropped draws · `0` GPU errors.

### Entry 25 — `2026-12-09` · Wave 13: Submission Coalescing, Pre-List Batching, Queue-Aware `end_at_write` & Exact `205`-List Telemetry
- **Implemented 4 Submission-Level Bubble Reductions (`gpu_engine/src/list.rs`, `queue.rs`, `host.rs`):**
  - **Queue-aware `WAITED` bitmask (`list.rs`):** tracks `GRAPHICS` vs `COMPUTE` waiter bits per 8-byte word so `write_value` only splits `HostList` / `send_groups` when the *other* host queue waits on that slot — eliding **`56.0` redundant same-queue `end_at_write` splits/frame** (`end_splits = 0.0`), verified by `waited_by_other_queue_tracks_graphics_vs_compute_bits`.
  - **Consecutive ready `Held::Run` coalescing (`queue.rs::drain_held`):** merges immediately ready cut parts across met `Wait`/`Value` items into one `execute_late` (`merged_q = 1.0/frame`), reducing `copy_scatter` dispatches (`11.8 -> 10.7`) and copy-queue GPU waits (`0.132 -> 0.077 ms/frame`, `-42%`).
  - **Back-to-back `SubmitJob::Run` coalescing (`host.rs::submit_worker`):** merges contiguous same-queue async submit jobs without crossing `Signal` boundaries, preserving exact `PENDING_SUBMITS` / `SUBMIT_ACTIVE` accounting.
  - **Pre-submission layer list batching (`host.rs`):** batches `object_send`, `texture_send`, `mips_send`, and readback `small_and_heap_send` lists (`pre_batched = 4.3/frame`) into `Host::submit`'s single `ExecuteCommandLists` call on `GRAPHICS` (flushing early only if `card_before` submits).
- **Real Unprofiled Vice City Benchmark (`FOXHUNT_CARD_TIMES=0`, `1080p` Native DLAA Ultra, Frame Gen OFF, `~6,085 draws/frame`):**
  - **Baseline (`4591a64`):** `60.7 FPS` avg · `16.5 ms` median · `17.2 ms` 95th · `17.5 ms` 99th (`57.1 FPS` 1% low).
  - **After Wave 13:** **`60.8 FPS`** avg · **`16.5 ms`** median · **`17.2 ms`** 95th · **`17.6 ms`** 99th (`56.8 FPS` 1% low), **`hud_ram = 9.34 GiB`**, `0` dropped draws.
  - **Key Diagnostic Finding (`submit:` telemetry):** `subs = 9.0`, `pre_batched = 4.3`, `preludes = 0.0`, `end_splits = 0.0`, **`lists = 205.0`** — proving the remaining `~1.56 ms` (`between lists: 1.02 ms` + `list start: 0.54 ms`) comes directly from RAGE's own 205 parallel `CreateCommandList` objects inside its 9 submissions, requiring a deferred command-stream IR + single-list replay (or targeting top GPU shaders like `compute 6d7fe774` `1.59 ms`, `pixel 456f02b5` `0.71 ms`, and async-compute RTAS builds `0.48 ms`) for the next multi-ms FPS jump.

### Entry 24 — `2026-12-09` · Multi-Pool System RAM Trimming (-409 MiB Idle DXIL + Staging/Allocator/Arena Hygiene) & Empirical ReBAR `GPU_UPLOAD` `heapfeed` A/B Study
- **Multi-Pool System RAM Trimming (`gpu_engine/src/pipeline.rs`, `host.rs`, `allocators.rs`, `shadow.rs`, `heapfeed.rs`, `pieces.rs`, `texevents.rs`):**
  - **Fixed `pipeline::trim_idle_dxil()` starvation (`QUIET_MS` `15s -> 2s`):** occasional background shader compiles during open-world streaming previously reset the 15s quiet timer forever; lowering the quiet window to 2s (while keeping `TRIM_INTERVAL_MS = 15s` and `make::waiting() == 0`) immediately reclaimed **`409 MiB` (`7,013` shaders)** of startup translated DXIL from System RAM in live Vice City (`hud_ram` down to **`9.50–9.68 GiB`**).
  - **Tightened idle pool retention across 5 subsystems:** `ram_idle_ms()` (`10s -> 5s` normal, `5s -> 3s` `<8 GiB`), `shadow::trim_staging` & `heapfeed::trim_staging` (`keep_max 4 -> 1` arena = `16 MiB` steady-state), `allocators::trim_idle()` (capping `FREE[DIRECT]` at `16`, `FREE[COPY]` at `6`), and `pieces::trim_idle()` / `texevents::trim_idle()` (releasing idle `32 MiB` streaming upload arenas after 10s quiet via `foxhunt-reaper`).
  - Added live `hud_ram={:.2}G` (`PrivateWorkingSetSize`) telemetry to `FOXHUNT_CARD_TIMES=1` `preparing breakdown` logs.
- **Zero-Copy ReBAR `GPU_UPLOAD` `heapfeed` (`host.rs`, `shadow.rs`, `heapfeed.rs`) — Live RTX 5090 A/B Benchmark (`FOXHUNT_CARD_TIMES=1`, `1080p` Native DLAA Ultra, Vice City):**
  - Implemented a full lock-free ReBAR `GPU_UPLOAD` direct-write fast path (`uav_buffer_in_gpu_upload_heap`, `REBAR_PTR`, `REBAR_IN_FLIGHT`, `CARDS_OWN`, `_mm_sfence` + `flush_rebar()`), completely eliminating `heapfeed` staging arenas and `copy_scatter` (`11.7 dispatches / 7,313 copies -> 0.0 dispatches / 0 copies`, cutting `small_send` `1.51 -> 0.88 ms/frame`, copy-queue waits `0.132 -> 0.047 ms`, and RAM by `-230 MiB`).
  - **Crucial empirical GPU finding on RTX 5090:** while CPU `small_send` dropped `-0.63 ms/frame`, NVIDIA's BAR1 `GPU_UPLOAD` UAV coherency slowed `compute 6d7fe7745ab9c6d8` (3 dispatches/frame) from **`0.356 ms`** (`DEFAULT` VRAM) to **`1.585 ms`** (`GPU_UPLOAD` BAR1) — costing **`+0.69 ms`** total GPU (`17.52 -> 18.21 ms`, **`53.9 -> 51.6 FPS`** profiled).
  - **Data-driven default:** kept `D3D12_HEAP_TYPE_DEFAULT` + `copy_scatter` as the default for maximum RTX FPS, while keeping zero-copy ReBAR `heapfeed` available opt-in via **`FOXHUNT_REBAR_HEAPFEED=1`** for AMD SAM/RDNA3-4 testing and CPU-bound scenarios.
  - Verified **`8/8`** Rust unit tests (`heapfeed` + `descriptor`), **`1/1`** CTest, zero crashes across two 135s live Vice City runs, and `ZERO_GAME_FILES_AUDIT=PASS`.

### Entry 23 — `2026-12-09` · Fixed 450 MB/min System RAM Leak & Long-Session FPS Collapse (`VIEWS` / `SHAPE_PAGES` Descriptor Padding Canonicalization)
- **Live Forensic Root Cause (captured from a 65-minute open-world session at `39.13 GiB` Private RAM / `22.4 FPS` / `8.7 ms` CPU prep):**
  - `VirtualQueryEx` + `ReadProcessMemory` analysis of `yellowstone_pc.dll` (`VIEWS` static table) revealed **`SHAPE_PAGES` 100% exhausted (`4,194,304 / 4,194,304`)**, causing every subsequent placed buffer SRV/UAV (`~12,364/sec`) to spill into **`VIEWS.list`** (`37.4M` entries, `8.50 GiB` single `Vec<(View, u32)>`) and **`VIEWS.index`** (`37.4M` entries, `~14 GiB` `BTreeMap<View, u32>` across `13,700+` Windows Segment Heap blocks), while serializing recording threads on `VIEWS.lock()` and climbing CPU `preparing:` from `1.5 ms` to `8.7 ms`.
  - Sampling live entries proved `99.95%` were `View::Placed` `D3D12_SRV_DIMENSION_BUFFER` views (`addr < 1 TiB`) carrying **uninitialized stack floats** in C struct padding word `desc[3]` (`88.1%` non-zero, alignment gap before `FirstElement: u64`), unused union word `desc[9]` (`89.6%` non-zero), and unused console tail words `desc[12..15]` (`36.0%` non-zero). `shape_of()` had previously normalized only `resource[1]` and `resource[13]`.
- **Fix (`gpu_engine/src/descriptor.rs`, `gpu_engine/src/host.rs`):**
  - Added `normalize_srv_words()` and `normalize_uav_words()` canonicalizing `desc[3]` padding and every unused union tail word across all 12 `D3D12_SRV_DIMENSION` and 9 `D3D12_UAV_DIMENSION` variants, plus `normalize_placed_desc()` zeroing unused `desc[12..15]`.
  - Applied canonicalization at descriptor ingestion (`create_srv`, `create_uav`, `create_placed_srv`, `create_placed_uav`, `write_mip_view`) and inside `shape_of()`, shrinking `Shape` from `(bool, [u32; 14], [u32; 14])` to `(bool, [u32; 14], [u32; 10])` (faster `shape_hash` + 16 B smaller per shape).
  - Added compile-time/unit layout verification (`shape_of_normalizes_view_padding_and_unused_union_words`) asserting exact `size_of` / `offset_of!` against `D3D12_SHADER_RESOURCE_VIEW_DESC`, `D3D12_UNORDERED_ACCESS_VIEW_DESC`, and all 18 union structs, plus once-only capacity warning and `views: list=... free=... shapes=...` telemetry in `FOXHUNT_CARD_TIMES=1`.
- **Verified Live Vice City Soak (`1080p` Native DLAA Ultra, `6,466 draws/frame`):**
  - `VIEWS.list`: **rock-flat at `8,350`** (`0` new entries over 45s at 6.4k draws/frame, down from `+12,364/sec`).
  - `SHAPE_PAGES`: **`18,766 / 4,194,304` (`0.45%` of capacity)**, down from `4,194,304 (100% full)`.
  - System RAM: **flat at `17.41 GiB` Working Set / `20.86 GiB` Private (`0.00 GiB` growth)** and flat `2.6–2.9 ms` profiled CPU prep (`0` dropped draws, `0` GPU errors).

### Entry 22 — `2026-12-09` · Native GTA VI Pause Menu -> Settings Integration + Yellowstone Modding Platform (`.dll`/`.asi` Mod Loader + 2 First-Party Shipping Mods)
- **Hooked GTA VI's Real Built-In Pause Menu -> Settings (`gpu_bridge/src/native_pause_menu.rs`, zero `.rpf` edits):**
  - Installed the 3 prologue-verified build `1.0.2.1` hooks (`CText::FindEntry` `0x0375_80d0`, `CSettingsMenu::AddSettingsCategory` `0x023a_5790`, `FinalizeSections` `0x0239_e0a0`) backed by a dynamic, thread-safe, mod-extensible registry (`YellowstoneRowItem` `0x80`-byte `SpecialRowItem` ABI + `0xD8`-byte `PropertyPath` cloning, verified with compile-time layout assertions).
  - Any mod can register its own native Pause Menu -> Settings categories, sections, and `< Value >` carousel/action rows using GTA VI's real UI assets, fonts, controller/mouse navigation, descriptions, and audio.
- **Built Yellowstone Modding SDK v1 & Native `.dll`/`.asi` Mod Loader (`crates/yellowstone-mod-sdk`, `include/yellowstone_mod_sdk.h`, `gpu_bridge/src/mod_loader.rs`):**
  - Scans `<exe-dir>\mods\` and `%LOCALAPPDATA%\Yellowstone\mods\` for `.dll` and `.asi` mods (toggleable via Launcher checkbox or `YS_NO_MODS=1`).
  - Standard `.asi`/`.dll` mods load via `DllMain`; Yellowstone SDK mods exporting `yellowstone_mod_init(const YellowstoneModApi*)` receive the full C-ABI host table (native Pause Menu builder, live display/upscaler/FG/HUD/Reflex/controls API, live RAGE `0x6F8` engine settings & presets, player position & teleport API, gameplay tick callbacks, and prologue-verified inline detour installer).
- **Shipped Two Standalone First-Party Mods in `mods\` (included in Portable & RTX 3090 releases):**
  1. **`mods\yellowstone_pc_settings.dll`** (`130 KB`): registers **`PC Graphics`** (Presets incl. `Dev Ultra`, Display Mode, Upscaler Backend/Quality, DLSS Preset, NIS Sharpness, Frame Gen `2x–4x`, Reflex, Texture Detail, HUD Mode, Save & Restart), **`Advanced Graphics`** (live RAGE `0x6F8` engine graphics knobs + Reset), and **`PC System`** (Mouse Sensitivity, VRAM Budget, Save & Restart) directly inside GTA VI's Pause Menu -> Settings (`F10` overlay also kept as quick-access fallback).
  2. **`mods\yellowstone_teleport.dll`** (`129 KB`): registers **`Teleport`** directly inside GTA VI's Pause Menu -> Settings (Map GPS Waypoint, 5 Vice City landmarks, Auto-Benchmark Tour) and owns the `F6` / `F9` / `F11` / `YS_WARP_TEST=1` tick handler cleanly outside the core runtime.
- **Live-Verified End-to-End in Vice City:** `2` mods loaded -> **`4` native Pause Menu categories, `42` rows, `169` localized labels**, live `YS_WARP_TEST=1` teleport triggered from `yellowstone_teleport.dll` (`Vice Beach - Ocean Strip`), `1/1` CTest, and `ZERO_GAME_FILES_AUDIT=PASS`.

### Entry 21 — `2026-12-09` · True Fullscreen & Borderless Fullscreen Fix (Zero Taskbar Across FoxHunt Intro & Game, `UAC_InputIndicatorOverlayWnd` Hijack Fix, Live `F10` / `Alt+Enter`)
- **Root-caused why Fullscreen & Borderless showed the Windows Taskbar and ignored `FOXHUNT_DISPLAY_MODE`:**
  1. **`title_window()` hijacked Windows' `UAC_InputIndicatorOverlayWnd` (`WS_EX_NOACTIVATE`):** `EnumWindows` matched the OS IME/input indicator helper window before RAGE's real `sgaWindowClass` window — because `WS_EX_NOACTIVATE` windows can never become foreground, Windows 11 always kept the Taskbar on top of both the FoxHunt intro and gameplay.
  2. **RAGE created `sgaWindowClass` as bordered `WS_OVERLAPPEDWINDOW` (`0x14CF0000`) + `WS_EX_WINDOWEDGE` (`0x100`), and its `WndProc` ignored `WM_APP_BORDERLESS` / `Alt+Enter`:** plus `switch_borderless()` stripped `WS_OVERLAPPEDWINDOW` without setting `WS_POPUP`, and the process lacked Per-Monitor V2 DPI awareness.
- **Fixes (`pc_platform.cpp`, `pc_runtime_dll.cpp`, `gpu_engine/src/host.rs`, `gpu_bridge/`, `launcher/`):**
  - Enabled **Per-Monitor V2 DPI awareness** (`SetProcessDpiAwarenessContext`) on the main thread before RAGE creates its window so `rcMonitor` uses exact physical pixels on 100%–200% scaled displays.
  - Filtered `title_window()` to skip `WS_EX_NOACTIVATE`, `WS_EX_TOOLWINDOW`, `< 200px` helper windows, and OS/IME/console classes (`UAC_InputIndicatorOverlayWnd`, `IME`, `ConsoleWindowClass`, etc.) so `sgaWindowClass` is always targeted.
  - Added IAT **`hook_CreateWindowExA`** in `pc_platform.cpp` so `sgaWindowClass` is born directly in true **`WS_POPUP | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN` (`0x96000000`)** over exact physical `rcMonitor` (`WS_EX_APPWINDOW` for **Borderless Fullscreen**, `WS_EX_APPWINDOW | WS_EX_TOPMOST` for **Fullscreen**) from microsecond 0 — covering **both the 12-second FoxHunt intro and the entire game** with zero taskbar and zero windowed flash.
  - Subclassed `sgaWindowClass` (`title_subclass_proc`) to handle live **`Alt+Enter`**, live **`F10` Display Mode** switching (`Borderless Fullscreen` / `Fullscreen` / `Windowed` — no restart needed!), and **`WM_ACTIVATEAPP`** (releases `TOPMOST` cleanly on Alt-Tab and re-buries the Taskbar on refocus).
  - Added **Fullscreen** option alongside **Borderless Fullscreen** and **Windowed** in `YellowstoneLauncher.exe` and `F10` Pause Menu.
  - Live-verified all 3 modes (`borderless`, `fullscreen`, `windowed`) through the FoxHunt intro with `1/1` CTest and `ZERO_GAME_FILES_AUDIT=PASS`.

### Entry 20 — `2026-12-09` · Telemetry HUD Overhaul (`F3` Mini -> Expanded -> Off Cycle, Frame Gen HUD Rendering, Live Real vs Generated FPS)
- **Wired `F3` (`VK_F3`) Hotkey & Default-Mini HUD (`gpu_engine/src/foxhunt_hud.rs`, `gpu_bridge/src/pause_menu.rs`):**
  - Root-caused `F3` doing nothing: `foxhunt_hud::cycle_mode()` existed but nothing polled `VK_F3`, and `foxhunt_hud::frame()` early-returned while Off.
  - Added foreground-guarded, edge-triggered `VK_F3` polling at the top of `foxhunt_hud::frame()` (before the `MODE_OFF` early return so `F3` can always bring the HUD back from Off).
  - Changed startup default from Full to **Mini (`512x28` compact bar)** when `FOXHUNT_HUD` is enabled (`FOXHUNT_HUD=full` still starts Expanded; `FOXHUNT_HUD=0|off` starts Off), cycling **`Mini -> Expanded -> Off -> Mini`** on `F3`.
  - Fixed the inverted `Item::Hud` toggle in `F10` Pause Menu (`pause_menu.rs`) so it stays live-synced with `F3` and cycles `Mini (F3) -> Expanded (F3) -> Off (F3)`.
- **Fixed HUD Disappearing Under Frame Generation & Added Real vs Generated FPS (`gpu_engine/src/dlssfg.rs`, `foxhunt_hud.rs`):**
  - Added `foxhunt_hud::draw(...)` to `dlssfg::Presenting::show()` so the HUD stamps cleanly on every presented frame when DLSS FG / FSR FG / MVFG is active (bumped upload ring to `6` slots / `RETIRE_AFTER = 64` for 240–300+ FG FPS).
  - Added monotonic `TOTAL_GENERATED` tracking and `dlssfg::hud_info()` (covering both native DLSS/FSR/MVFG and Streamline DLSS-G), plus accurate upscaler badge detection (`DLSS 4` / `FSR` / `DITTO` / `NATIVE`).
  - When Frame Gen is ON, **Mini** displays **`OUT FPS | REAL:xx.x | GEN:+xx.x 2X/3X/4X | MS | VRAM | F3:EXPAND`** and **Expanded** displays **`OUT FPS`** hero alongside **`REAL FPS`**, **`GEN FPS (+xx.x 2X)`**, **`1% REAL`**, **`REAL MS`**, and **`GPU STALL`**.
  - Verified **`2/2`** `foxhunt_hud` unit tests, **`1/1`** CTest, and live Vice City `FOXHUNT_HUD_CAPTURE=1` screenshots across Mini (FG OFF), Mini (DLSS FG 2x), and Expanded (DLSS FG 2x).

### Entry 19 — `2026-12-09` · DXIL Wave 11A (`SLOT_SHIFTS <= 0x80` + Unsigned Add-Wrap Elision), Dev Ultra Live Verification & `F10` Pause Menu Preset
- **DXIL Wave 11A (`crates/foxhunt-shader/src/emit/bitcode/opt.rs`):**
  - Expanded `max_u32()` with exact 32-bit unsigned upper bounds for `SLOT_SHIFTS` (`t253` `<= SHIFT_STRUCTURE = 0x80`), `Shl` (`u32::MAX << shift` even on unknown LHS), `Add`, `Mul`, `UDiv`, and `URem`.
  - Added unsigned add-wrap & constant-bounded `icmp ult`/`ule`/`ugt`/`uge` folding in `simplify()`, eliminating provably non-wrapping `shifted()` wrap checks (`icmp ult (add off, shift), shift` + `select`) and redundant `UMin(_, 0x7FFF_FFC0)` buffer-offset clamps.
  - Passed **`59/59`** `foxhunt-shader` unit & live D3D12 GPU tests (including new `wave11_slot_shifts_bounds_and_unsigned_add_wrap_elision`), **`1/1`** CTest, dual NVIDIA `wave32` + AMD `wave64` `dxc -dumpbin` audit (`rc=0` on all 5 hot shaders), and precompiled all **`25,753 / 25,753`** retail shaders (`0` panics).
- **Live Dev Ultra Verification & `F10` Pause Menu Preset (`gpu_bridge/src/pause_menu.rs`, `perf_hooks.rs`):**
  - Live-tested **52 maxed RAGE `0x6F8` Dev Ultra overrides** (`ultra=3` across shadows/GI/RT/volumetrics/water/reflections/BVH/POM/trees, `lod_scale=2.0`, `grass_lod=2.0`, `tex_lod_scale_global=2.0`, `small_cull_threshold=0`, `ssro_sample_count=8`, `water_reflection_res=2048x1024`, `volumetrics_raymarch_resolution_unclamped=1`, `vrs_enabled=0`) across **15 consecutive Vice City teleports** at `2560x1440` (DLSS 4 Balanced, Frame Gen OFF) with `0` GPU errors, `0` dropped draws, and GPU-direct PNG screenshot verification (`43.2–44.2 FPS` in `7,400–7,800`-draw dense urban, `48.6 FPS` ocean strip, `60–67 FPS` mid-density).
  - Added one-click **`Dev Ultra (Beyond Console)`** preset to Tab 2 of the `F10` Pause Menu (`Series X Ultra -> Dev Ultra -> High 60+ -> Max Raw FPS`).
  - Replaced the 2 underwater/brush `BENCH_SPOTS` teleport coordinates in `perf_hooks.rs` (`South Promenade`, `Bayfront`) with dry Vice City street spots (`Midtown Ave`, `North Strip`).
- **Live Wave 11 Verification (`2560x1440` Full Series X Ultra, DLSS 4 Balanced, Frame Gen OFF):**
  - Held **`62.0–63.4 FPS` (`15.8–16.1 ms/frame`, `99th 18.8–19.2 ms`, worst `19.6 ms`, `0` errors, `0` dropped draws)** even on a heavy **`6,573–6,979`-draw** Vice City traffic window.
  - Refreshed portable AVX2 `Yellowstone-PC-Portable.zip` & `Yellowstone-PC-RTX3090.zip` (`ZERO_GAME_FILES_AUDIT=PASS`).

### Entry 18 — `2026-12-09` · DXIL Wave 10 (`Saturate(v_mul_legacy_f32)` + Sign-of-Zero-Blind 10-Inst `FMax`/`FMin` Guard Elision + `select i1`/`FACTS` + `lshr(shl)` Folding: `68.6–70.0 FPS` `1080p` / `67.0–69.5 FPS` `1440p` Full Series X Ultra)
- **DXIL Wave 10 (`crates/foxhunt-shader/src/emit/bitcode/opt.rs`):**
  - **Exact `Saturate(v_mul_legacy_f32(a, b))` Guard Elision:** per D3D12 spec, `Saturate` maps both `NaN` and `-0.0` to `+0.0`, so `Saturate(v_mul_legacy_f32(a, b)) === Saturate(fmul(a, b))` for **all** float pairs (including `0 * Inf` and `0 * NaN`) with zero finiteness precondition.
  - **Sign-of-Zero-Blind `v_max_f32`/`v_min_f32` 10-Instruction Guard Elision (`elide_legacy_muls()`):** elides the 10-instruction `((bitcast(a) | bitcast(b)) & 0x7FFF_FFFF) == 0` signed-zero guard around `FMax`/`FMin` whenever all transitive consumers are sign-of-zero-blind (both 2-operand and constant-`0.0` folded forms), also unlocking downstream `FMin(FMax(x, 0.0), 1.0) -> Saturate(x)` fusion.
  - **Boolean `select i1` Canonicalization, `FACTS` Propagation & Branch Flip:** teaches `learn()` to extract both operands from constant-branch `select i1`, canonicalizes `select(c, false, true)` → `xor(c, true)`, `select(c, true, y)` → `or(c, y)`, `select(c, x, false)` → `and(c, x)`, simplifies nested implied-condition `select` chains, and flips `CondBr(xor(c, true), t, f)` → `CondBr(c, f, t)`.
  - **Byte/Short Zero-Extract Folding:** collapses `lshr(shl(x, k), k)` → `and(x, all >> k)` in-place across packed attribute/mask unpacks.
  - **Verified DXIL Reductions (`dxc -dumpbin rc=0` on BOTH NVIDIA `wave32` AND AMD `wave64`):**
    - `2af15279e972b948` (`#1` pixel): **`16,273 -> 15,675` IR lines (`-598` lines, `-3,388 B`, `-130` selects, `-104` `oeq0` guards)** — cumulative **`-1,680` lines (`-9.7%`)** since Wave 7!
    - `9b330a4c15bc3e97` (`#5` mesh): **`7,960 -> 7,677` IR lines (`-283` lines, `-1,540 B`, `-52` selects, `-44` `oeq0`)**
    - `b0e293b1b8fa5a77` (`#6` pixel): **`2,765 -> 2,688` IR lines (`-77` lines, `-412 B`, `-12` selects, `-10` `oeq0`)**
    - `456f02b52910aabc` (`#2` pixel): **`980 -> 957` IR lines (`-23` lines, `-8` `oeq0`)**
  - Passed **`58/58`** `foxhunt-shader` unit & live D3D12 GPU tests (including new `wave10_saturate_legacy_mul_fmax_soz_select_i1_and_zext_shift`), **`1/1`** CTest, and precompiled all **`25,753 / 25,753`** retail shaders (`36/36` archives, `0` panics, `144.0s`).
- **Live Vice City 3D Verification (Full Unmodified Series X Ultra, Frame Gen OFF, `0` errors, `0` dropped draws, `0 being made`):**
  - **`1920x1080` (DLSS 4 Quality `0.67` + 20% NIS, `5,728–5,898` draws/frame):** **`68.6 FPS` average (`70.0 FPS` peak, `14.3–14.9 ms/frame`)**, **99th `17.1–17.7 ms` (`56.5–58.5 FPS` 1% low)**, worst single frame **`17.5–18.0 ms`**, **`1.9–2.0 ms` CPU prep**.
  - **`2560x1440` (DLSS 4 Balanced `0.58` + 20% NIS, `5,526–5,578` draws/frame):** **`67.0–69.5 FPS` (`14.4–15.0 ms/frame`)**, **99th `17.9–18.8 ms`**, shortest **`7.4–9.9 ms` (`101–135 FPS`)**, **`2.0–2.1 ms` CPU prep**.
  - Refreshed portable AVX2 `Yellowstone-PC-Portable.zip` & `Yellowstone-PC-RTX3090.zip` (`ZERO_GAME_FILES_AUDIT=PASS`).

### Entry 17 — `2026-12-09` · DXIL Wave 9A/9B (Direct `FMad` Lowering + Sign-of-Zero-Blind `v_mul_legacy_f32` Guard Elision) & Wave 9C Inter-List Barrier Folding (`-33%` Inter-List Submission Gaps)
- **DXIL Wave 9A/9B (`crates/foxhunt-shader/src/emit/lower.rs`, `opt.rs`):**
  - **Wave 9A (Direct `FMad` Lowering for Non-Legacy `v_mad_f32` / `v_madak_f32` / `v_madmk_f32` / `v_mac_f32`):** lowered non-legacy GFX10 MAD/MAC instructions straight to `dx.op.tertiary.f32(FMad)` (opcode 46) instead of separate `Bin::Mul` + `Bin::Add`, cutting intermediate IR and letting downstream `FMad` folding fire immediately.
  - **Wave 9B (Sign-of-Zero-Blind `v_mul_legacy_f32` Guard Elision — `elide_legacy_muls()`):**
    - Proves backward sign-of-zero blindness across the SSA graph (`Absorb`: float `Cmp`, `FpToSi`/`FpToUi`, `FAbs`, `Saturate`, `Cos`, `Exp`, `Frc`, `dx.op.sample*`, `storeOutput`/`storeVertexOutput`/`storePrimitiveOutput`; `Propagate`: float `Add`/`Sub`/`Mul`, `FMax`/`FMin`, `FMad`, `Sin`, `Sqrt`, `Round_*`, `dot*`, `Select`, `Phi`, and VGPR-roundtrip `Bitcast`; `Sensitive`: `FDiv`, `Rcp`, `Log`, `Rsqrt`, `legacyF32ToF16`, integer/bitwise ops, `rawBufferStore`/`bufferStore`/`textureStore`).
    - Elides `select(oeq(x, 0.0), +0.0, fmul(a, b))` whenever the other factor is provably finite (exact for ALL `NaN`/`±Inf` up to `±0.0`) and `select(or(oeq(a, 0.0), oeq(b, 0.0)), +0.0, fmul(a, b))` when both factors are finite, auto-declaring `dx.op.tertiary.f32` if newly exposed `FAdd(FMul, c)` chains can fuse into `FMad`.
    - Split `drop_dead_insts()` for mid-pipeline dead `bitcast` cleanup and fixed a latent multi-call out-of-bounds bug in `drop_unused_functions()` / `drop_unused_tables()` (restricting declaration renumbering strictly to live block instructions — caught by full 25,753-shader precompilation).
  - **Verified DXIL Reductions (`dxc -dumpbin rc=0` on BOTH NVIDIA `wave32` AND AMD `wave64`):**
    - `2af15279e972b948` (`#2` shader): **`16,449 -> 16,273` IR lines (`-176` lines, `-1,012 B`, `-112` `oeq0` guards, `-86` `select`s)**
    - `b0e293b1b8fa5a77` (`#6` shader): **`2,802 -> 2,765` IR lines (`-37` lines, `-16` `oeq0` guards, `-16` `select`s)**
    - `9b330a4c15bc3e97` (`#5` shader): **`7,972 -> 7,960` IR lines (`-12` lines, `-12` `oeq0` guards)**
    - `456f02b52910aabc` (`#1` shader): **`988 -> 980` IR lines (`-8` lines)**
  - Passed **`57/57`** `foxhunt-shader` unit & live D3D12 GPU tests (including new `wave9_sign_of_zero_blind_legacy_mul_elision_and_fmad_fusion`), **`1/1`** CTest, and precompiled all **`25,753 / 25,753`** retail shaders (`36/36` archives, `0` errors).
- **Wave 9C Inter-List Submission Overhead Reduction (`gpu_engine/src/host.rs`, `copyback.rs`):**
  - Folded pending `MergedBarriers` directly into the head of `Host::sync_list` (repeat-list syncs) and `copyback::behind` (trailing readback texture copies), eliminating standalone barrier-only command lists before sync and readback passes while keeping `behind_copies(queue)` unconditional before `send_groups`.
- **Live Vice City Verification (`2560x1440` Full Series X Ultra, DLSS 4 Preset M Balanced + 20% NIS, Frame Gen OFF):**
  - **`FOXHUNT_CARD_TIMES=1` GPU Profile Delta vs Wave 8:**
    - `between lists: lists of one submission`: **`1.019 ms (115.1 gaps) -> 0.684 ms (107.6 gaps)` (`-0.335 ms/frame`, `-33%`)**
    - `between lists: after list start, before a draw/dispatch`: **`0.414 ms (55.5 stretches) -> 0.297 ms (49.5 stretches)` (`-0.117 ms/frame`, `-28%`)**
    - `between lists: after copies back behind the lists`: **`0.109 ms -> 0.098 ms` (`-0.011 ms/frame`)**
    - Total measured inter-list GPU overhead cut: **`-0.463 ms/frame`**!
  - Steady-state Vice City 3D telemetry (zero errors, zero dropped draws, `0 being made`): **`1.9 ms/frame` CPU prep** (down from `2.0–2.2 ms`), **`0.0 ms` copies**, **`61.6–63.4 FPS`** (`15.8–16.2 ms/frame`) on a denser `5,426–5,723`-draw Vice City traffic/TOD window.
  - Refreshed portable AVX2 `Yellowstone-PC-Portable.zip` & `Yellowstone-PC-RTX3090.zip` (`ZERO_GAME_FILES_AUDIT=PASS`).

### Entry 16 — `2026-12-09` · Live GPU Pass Profile & DXIL Wave 8A/8B/8C (Hardware `legacyF32ToF16` RTZ + `lshr 31 -> slt` + `FMad` Fusion: `68.4–69.5 FPS` Full Series X Ultra `1440p`, `+10%` Raw FPS)
- **Live GPU Pass & Per-Shader Millisecond Profile (`FOXHUNT_CARD_TIMES=1`, 295 Vice City frames):**
  - Identified the actual hottest shaders on RTX 5090: `#1` `pixel 456f02b52910aabc` (`PS_CompositeIndirectDrawBlend`, `0.616 ms`), `#2` `pixel 2af15279e972b948` (`PS_VehicleLiveryOffOnlyDeferred_NoDeform`, `0.576 ms`, `17,355` IR lines), `#5` `mesh 9b330a4c15bc3e97` (`0.230 ms`), and `#6` `pixel b0e293b1b8fa5a77` (`PS_DeferredTextured`, `0.229 ms`).
  - Discovered that `lower.rs::f16_bits(f, true)` was emitting **26 software ALU/select instructions** per round-toward-zero `f32 -> f16` conversion (`v_cvt_pkrtz_f16_f32`), repeated 30+ times inside `#2` alone (`~750` wasted IR instructions), while bindless descriptor fetches emitted `lshr i32 %x, 31` + `icmp ne 0` and smoothstep polynomials missed `FMad` fusion and `v_mul_legacy_f32` guard elision.
- **DXIL Wave 8A/8B/8C (`crates/foxhunt-shader/src/emit/lower.rs`, `opt.rs`):**
  - **Wave 8A (Hardware `dx.op.legacyF32ToF16` for RTZ `f32 -> f16`):** replaced the 26-instruction software RTZ emulation in `f16_bits(f, true)` with single-cycle hardware `dx.op.legacyF32ToF16` (opcode 130, native RTZ on NVIDIA RTX, AMD RDNA, and WARP) + added `max_u32 = 0xFFFF` in `opt.rs` to automatically elide trailing `& 0xFFFF` masks.
  - **Wave 8B (Sign-Bit `lshr 31` Collapse):** folds `icmp ne/eq (lshr i32 x, 31), 0/1` → `icmp slt/sge x, 0`, deleting `lshr` instructions across every bindless descriptor lookup.
  - **Wave 8C (`FMad` Fusion + Smoothstep/Bounded `v_mul_legacy_f32` Elision):** fuses `FAdd`/`FSub` + `FMul` → `dx.op.tertiary.f32(FMad)` (`46`), propagates `is_finite_f32`/`is_nonneg_f32`/`is_pos_f32` through bounded/smoothstep expressions, and folds `fcmp oeq/une/one x, 0.0` on provably non-zero floats.
  - **Verified DXIL Reductions (`dxc -dumpbin rc=0` on BOTH NVIDIA `wave32` AND AMD `wave64`):**
    - `2af15279e972b948` (`#2` shader): **`17,355 -> 16,449` IR lines (`-906` lines, `-4,980 B`, `-198` selects, `-197` `lshr`s, `31` hardware `legacyF32ToF16`, `+8` fused `FMad`)**
    - `b0e293b1b8fa5a77` (`#6` shader): **`3,004 -> 2,802` IR lines (`-202` lines / `-6.7%`, `-42` selects, `8` hardware `legacyF32ToF16`)**
    - `9b330a4c15bc3e97` (`#5` shader): **`8,008 -> 7,972` IR lines (`-36` lines, `-24` `lshr`s)**
    - `456f02b52910aabc` (`#1` shader): **`998 -> 988` IR lines (`+4` fused `FMad`, `-4` `lshr`s)**
  - Passed **`56/56`** `foxhunt-shader` unit & live D3D12 GPU tests, **`1/1`** CTest, and precompiled all **`25,753`** retail shaders (`36/36` archives).
- **Live Vice City Verification (Full Unmodified Series X Ultra, `2560x1440`, DLSS 4 Preset M Balanced + 20% NIS, Frame Gen OFF):**
  - Across `1,030` consecutive settled frames (`5,442–5,483 draws/frame`, `0` errors, `0` dropped draws, `0` pending PSOs):
    - **`68.4 FPS` average** (**`69.2–69.5 FPS`** peak window, **`14.5–14.8 ms/frame`**, shortest **`7.4 ms` / `135 FPS`**)
    - **Median `14.6–14.7 ms`**, **99th `18.9–19.4 ms`**, **`2.0–2.2 ms` CPU prep**, **`0.0 ms` copies** — a **`+6.0 to +6.5 FPS` (`+10%`) raw FPS jump** over Wave 7 on the exact same scene!
  - Refreshed portable AVX2 `Yellowstone-PC-Portable.zip` & `Yellowstone-PC-RTX3090.zip` (`ZERO_GAME_FILES_AUDIT=PASS`).

### Entry 15 — `2026-12-09` · DXIL Wave 7A/7B (`Saturate` Fusion + `Select` Flip), No-Op Texture Barrier Elision, Tab 2 One-Click RAGE Presets & AMD Wave64 Audit
- **DXIL Shader Optimizer Wave 7A/7B (`crates/foxhunt-shader/src/emit/bitcode/opt.rs`):**
  - **Wave 7A (`Saturate` Fusion & `FMin`/`FMax` Folding):** folds `FMin(1.0, FMax(0.0, x))` → native `dx.op.unary.f32(Saturate, x)` (100% bit-exact for all 32-bit floats including `NaN` and `-0.0`), `FMax(0.0, FMin(1.0, x))` → `Saturate(x)` when finite, `Saturate(Saturate(x))` / `FMax(0.0, Saturate)` / `FMin(1.0, Saturate)` collapse, plus constant & self `FMin`/`FMax` folding.
  - **Wave 7B (`Select` & Predicate Cleanup):** rewrites `select(xor(c, true), t, f)` → `select(c, f, t)` (killing inverted-mask `xor`s from RDNA2 `v_cndmask` and exposing inner-select merging), folds `select(x == y, x, y)` → `y`, and collapses `icmp eq/ne (select c, k1, k2), k` → `c` (`s_cselect_b32` + `s_cmp_lg_u32`).
  - **Dual NVIDIA Wave32 + AMD RDNA2/3/4 Wave64 `dxc -dumpbin` Audit (`rc=0` on both):**
    - `776d835da5ffa646` (`CS_Gather_Classified_18`): `8,309 -> 8,288` IR lines (`-123` IR lines since Wave 4, `63,748B`, `84` fused `Saturate` ops).
    - `6539386abadf88c7` (`PS_PropFoliageDeferredTo_GBuffer`): `2,013 -> 2,004` IR lines (`18,005B`, `8` fused `Saturate` ops).
  - Verified **`55/55`** `foxhunt-shader` unit & live D3D12 GPU tests, **`1/1`** CTest, and full offline precompilation of all **`25,753`** retail shaders (`36/36` archives).
- **No-Op Read-Only Texture Barrier Elision (`gpu_engine/src/barriers.rs`):**
  - Strips pure RAR same-layout, non-discard, non-`UNDEFINED` texture barriers (`ACCESS_PURE_READ`) in `Pending::push`, eliminating unnecessary GPU pipeline stalls and allowing barrier-only lists containing only RAR no-ops to skip submission completely.
- **Tab 2 One-Click Zero-Restart Native RAGE Engine Presets (`gpu_bridge/src/rage_settings.rs`, `pause_menu.rs`):**
  - Added atomic `rage_settings::set_overrides_batch()` and a **Quick Engine Preset** selector at the top of Tab 2 (`F10` / `L1+R1+Options`): **Series X Ultra (Default)**, **High 60+ (Balanced)**, and **Max Raw FPS (No Flicker)** — committing all 16 native `0x6F8` fields in a single `frame_settings_mgr_set` call with zero restart.
- **Live Vice City Verification (`2560x1440`, Full Series X Ultra, DLSS 4 Balanced, Frame Gen OFF):**
  - Sustained **`60.6–63.6 FPS`** (`15.9–16.5 ms/frame`, shortest `10.6 ms` / `94.3 FPS`, **`0.0 ms` GPU wait**, **`0.0–0.1 ms` copies**, **`0` errors**, **`0` dropped draws**, **`0` pending PSOs**).
  - Refreshed portable AVX2 `Yellowstone-PC-Portable.zip` & `Yellowstone-PC-RTX3090.zip` (`ZERO_GAME_FILES_AUDIT=PASS`).

### Entry 14 — `2026-12-09` · DXIL Wave 5D/6A/6B Shader Optimizer + Early Copy-Fence Signalling (`66.3 FPS` Average / `59.2 FPS` 1% Low Full Series X Ultra `1440p`, Zero FG)
- **DXIL Shader Optimizer Wave 5D & Wave 6A/6B (`crates/foxhunt-shader/src/emit/bitcode/opt.rs`):**
  - **Wave 5D (Leading-Lane `rawBufferLoad` Trimming in `narrow_raw_loads`):** trims dead *leading* lanes (`lowest = 1..3`) on 32-bit `rawBufferLoad.{f32,i32}` by advancing the StructuredBuffer `elementOffset` or ByteAddressBuffer `byte_offset` (`+4/+8/+12`, mathematically guarded against wrap by `max_u32 <= u32::MAX - 16` + alignment clamp) and rewriting `extractvalue` lanes downward, cutting wasted 16-byte vector traffic and VGPR pressure.
  - **Wave 6A (Bit-Exact Algebraic & Sign/Abs Folds in `simplify`):** folds `Sub(a,a)`/`Xor(a,a) -> 0`, associative constant chains (`Add`/`And`/`Or`/`Xor`, nested `Shl`/`LShr`), double-XOR sign-bit cancellation (`(x^y)^y -> x`), bounded-bitmask `And` elision, `bitcast_f32(bitcast_i32(f) & 0x7FFF_FFFF) -> FAbs(f)` (or `f` directly when already non-negative), and redundant `FAbs(FAbs(f))`.
  - **Wave 6B (Atomic-Free SRV Write-Free Loop LICM):** unlocks loop-invariant hoisting of proven read-only SRV (`annotateHandle` `IsUAV == 0`) buffer & explicit-LOD texture reads inside any natural loop with zero `Effect::Writes` in atomic-free shaders — hoisting raymarch/lighting/volumetric SRV reads out of compute loops even when the shader writes its final result to a UAV after the loop (while preserving cross-threadgroup UAV spin-wait safety).
  - Verified **`54/54`** `foxhunt-shader` unit & live D3D12 GPU tests (including dedicated Wave 5D/6A/6B coverage), **`dxc -dumpbin` (`rc=0`)** on top retail shaders (`776d835da5ffa646`: `8,320 -> 8,309` IR lines, `63,948 -> 63,892` bytes, `57` native `FAbs` ops), **`1/1`** CTest, and full offline precompilation of all **`25,753`** retail shaders (`36/36` archives in `131.3s`).
- **Early Copy-Fence Signalling (`gpu_engine/src/host.rs`):**
  - Added `Host::signal_copies_if_needed()` immediately after `small_and_heap_send` (ahead of `sparse::send`, `card_before`, `Touch::of`, and queue ordering) so the GPU copy engine executes and signals `copy_fence` concurrently with CPU submission prep — letting `Host::behind_copies(queue)` hit its 5-ns `GetCompletedValue() >= value` fast path without forcing a cross-queue `ID3D12CommandQueue::Wait` stall (while keeping `keep_copy` allocator retirement strictly fence-ordered).
- **Live Vice City Verification (Full Unmodified Series X Ultra, `2560x1440`, DLSS 4 Preset M Balanced + 20% NIS, Frame Gen OFF):**
  - Across `1,332` consecutive settled 3D frames (`5,558–5,589 draws/frame`, `0` errors, `0` dropped draws, `0` pending PSOs):
    - **`66.3 FPS` average** (**`66.6 FPS`** peak window, **`15.0–15.2 ms/frame`**)
    - **Median `15.0–15.1 ms`**, **95th `16.4 ms`**, **99th `16.9–17.2 ms` (`58.1–59.2 FPS` 1% lows!)**, **`0.6–0.7 ms` median frame-to-frame variance**
    - **`2.6 ms` CPU prep**, **`0.0–0.1 ms` copy time**, **`0.2–0.5 ms` GPU wait** — running full untouched Series X Ultra faster than previously tuned engine settings!
  - Refreshed portable AVX2 `Yellowstone-PC-Portable.zip` & `Yellowstone-PC-RTX3090.zip` (`ZERO_GAME_FILES_AUDIT=PASS`).

### Entry 13 — `2026-12-09` · Native RAGE `SettingsManager` (`0x6F8`) 2-Tab Live Hook, `MergedBarriers` → `prelude` Folding & DXIL Wave 5A/5B/5C (`62.7–66.2 FPS` Raw 1440p, `0.6 ms` Jitter)
- **Native RAGE `SettingsManager` (`0x6F8`-Byte Settings Block) Hook Chained into `RagePcHooks` (`gpu_bridge/src/rage_settings.rs`, `rage_pc_hooks.cpp`, `pause_menu.rs`, `pc_platform.cpp`, `launcher/src/config.rs`):**
  - Chained `ys_gpu_rage_settings_on_apply` and `ys_gpu_rage_settings_on_needs_update` cleanly inside `RagePcHooks::hook_settings_apply` (`0x01D70C40`) and `hook_settings_needs_update` (`0x004F6C90`), capturing all 89 RAGE `0x6F8` title defaults on first apply and committing live/`When::Reset` overrides directly through RAGE's own `frame_settings_mgr_set` vtable slot (`+0x40`) with zero detour-slot collision and zero process restart.
  - Upgraded the `F10` / `L1+R1+Options` Pause Menu to a 2-tab layout (`Tab` / `LB` / `RB` / `L1` / `R1`):
    - **Tab 1 (`DISPLAY & UPSCALING`)**: promoted **FPS Cap** (`0x660`) and **Exposure EV** to zero-restart live apply alongside Upscaler Backend/Quality/Preset, Sharpening, Frame Gen, Reflex, Mip Detail, Mouse Sens, HUD, plus 4 boot-time settings with automatic **`[ SAVE GAME & RESTART NOW ]`**.
    - **Tab 2 (`RAGE ENGINE GRAPHICS · NATIVE 0x6F8 HOOK`)**: 16 live/frame-reset RAGE engine knobs (`volumetrics_quality`, `rt_directional_shadows`, `rt_local_shadows`, `rt_dynamic_shadows`, `vrs_enabled`, `async_compute_enabled`, `directional_shadow_quality`, `global_illumination_quality`, `reflection_quality`, `shadow_soft_shadows`, `lighting_quality`, `water_quality`, `particle_quality`, `grass_lod`, `lod_scale`, `motion_blur`) plus 1-click Reset to Title Default and `engine` persistence in `yellowstone_launcher.json` (with UTF-8 BOM stripping across all JSON loaders).
- **Intra-Submission `MergedBarriers` → `prelude` Command-List Folding (`gpu_engine/src/host.rs`):**
  - Folded pending coalesced barrier-only lists directly into the head of `HostList::prelude` (`ID3D12GraphicsCommandList7`) instead of emitting a separate barrier command list before prelude copies, reducing per-frame host command-list submission overhead.
- **DXIL Shader Optimizer Wave 5 (`crates/foxhunt-shader/src/emit/bitcode/opt.rs`):**
  - **Wave 5A (`known_nonzero_u32`):** folds `icmp eq/ne x, 0` when `x` is provably non-zero (e.g. `FMax(pos_const, y)` / `FMin(pos_a, pos_b)` / `Or` with non-zero bits), eliminating dead 6-instruction signed-zero guard chains in volumetric raymarch loops (`776d835da5ffa646`: `8,411 -> 8,320` DXIL IR lines, `-14` loop `select`s, `64,448B -> 63,948B`).
  - **Wave 5B (`stores_to_textures` + `FixedFuncs::tex_read`):** unlocks `FIXED` cross-block CSE & LICM for explicit-LOD derivative-free texture reads (`textureLoad`, `sampleLevel`, `sampleGrad`, `sampleCmpLevelZero`, `textureGather`) when a shader performs zero texture writes.
  - **Wave 5C (General Multi-Lane `coalesce_raw_loads`):** generalizes contiguous `+4`-byte `rawBufferLoad` merging from `mask=1` only to all `mask in {1, 3, 7}` up to `float4` (`mask=15`).
  - Verified **`53/53`** `foxhunt-shader` unit & live D3D12 GPU tests, **`1/1`** CTest, and offline precompilation of all **`25,753`** retail shaders (`22,759` newly Wave-5 translated + `2,994` cached, `36/36` archives in `92.8s`).
- **Live Vice City Verification (`2560x1440`, DLSS 4 Preset M Balanced, Frame Gen OFF, Zero Errors, Zero Dropped Draws):**
  - Confirmed `[SETTINGS] Captured 89 RAGE 0x6F8 defaults; applied saved native engine overrides: motion_blur=0, directional_shadow_quality=2, volumetrics_quality=1, rt_local_shadows=0, shadow_soft_shadows=1, vrs_enabled=1` with **zero visual artifacts** and **`0` errors**.
  - Sustained **`62.7 FPS` average (`66.2 FPS` peak window, `15.1–16.8 ms/frame`, `99th percentile 17.1–19.7 ms` / `51–58 FPS` 1% lows, `0.6–0.7 ms` median frame-to-frame variance, `2.5 ms` prep)** across `1,264` consecutive live 3D Vice City frames (`5,500–6,200 draws/frame`) with **raw native frames (Frame Gen OFF)**.
  - Added zero-overhead 60-frame rolling FPS telemetry (`fps=%.1f dt=%.2fms`) to `[LIVE-3D]` in `pc_runtime_dll.cpp` and refreshed portable AVX2 `Yellowstone-PC-Portable.zip` & `Yellowstone-PC-RTX3090.zip` (`104.04 MB`, `ZERO_GAME_FILES_AUDIT=PASS`).

### Entry 12 — `2026-12-09` · Full AMD Radeon + NVIDIA RTX Compatibility, In-Game Pause & Settings Menu (Live Apply + Save & Restart) & Classic Obsidian `wgpu` Launcher
- **Full AMD Radeon (RX 6000/7000/9000 · RDNA2/3/4) + NVIDIA RTX Compatibility (`gpu_engine`, `gpu_bridge`, `pc_platform.cpp`, `pc_runtime_dll.cpp`):**
  - Bundled official AMD FidelityFX SDK DX12 binaries (`fsr/amd_fidelityfx_loader_dx12.dll`, `amd_fidelityfx_upscaler_dx12.dll`, `amd_fidelityfx_framegeneration_dx12.dll`) alongside NVIDIA NGX DLSS 4 (`dlss/`) with automatic fallback discovery in `gpu_engine/src/ffx.rs` and `gpu_bridge/src/lib.rs`.
  - Updated `gpu_bridge` initialization to prepare **both** NVIDIA DLSS 4 and AMD FSR 3.1/4 + AMD FSR 3.1 Frame Generation + vendor-neutral MVFG simultaneously (independent of NVIDIA availability), respecting `FOXHUNT_UPSCALER=auto|dlss|fsr|own` and `FOXHUNT_FG_BACKEND=auto|dlss|fsr|mvfg` (with Frame Gen strictly OFF by default).
  - Eliminated all remaining hardcoded developer paths (`D:\yellowstone\recomp\out\pc_storage\`) from `pc_platform.cpp` and `pc_runtime_dll.cpp` so saves, save backups, shader caches, and PSO caches resolve dynamically relative to `yellowstone_pc.dll` on any drive or PC.
- **In-Game Pause & Settings Menu (`F10` / Controller `L1+R1+Options` / `LB+RB+Menu`) with Automatic Save Game & Restart (`gpu_bridge/src/pause_menu.rs`, `pc_platform.cpp`, `launcher/src/main.rs`):**
  - Built a full interactive GPU-overlay settings menu rendered over both NVIDIA DLSS and AMD FSR frames, suppressing gameplay input while open.
  - **10 `[LIVE]` settings apply immediately** without restarting: Upscaler Backend (Auto / DLSS 4 / AMD FSR 3.1/4 / Native TAA), Upscaler Quality, DLSS Preset (M/K/E), HDR Sharpening, Frame Generation (Off / 2x–4x), Frame Gen Engine (Auto / DLSS / FSR / MVFG), NVIDIA Reflex, Texture Mip Detail, Mouse-Look Sensitivity, and Telemetry HUD (`F3`).
  - **7 `[RESTART]` settings** (Resolution, Display Mode, Console Fidelity, Engine Preset, Button Prompts, FPS Cap, VSync) immediately persist to `yellowstone_launcher.json` and activate **`[ SAVE GAME & RESTART NOW ]`** (or press `R` / Triangle / `Y`), which flushes all in-memory `XGameSave` containers to disk, writes a safety backup snapshot to `pc_storage/saves_backup/latest/`, saves the D3D12 pipeline cache, spawns `YellowstoneLauncher.exe --relaunch <pid>`, and cleanly exits so the game restarts automatically with the new configuration.
  - Moved GPS Waypoint Teleport hotkey from `F10` -> `F6` so `F10` cleanly owns the Settings Menu.
- **Classic Obsidian & Sunset-Copper `wgpu` Desktop Launcher Redesign (`launcher/`):**
  - Ported the frameless sharp-corner (`DwmSetWindowAttribute`) obsidian & sunset-copper `wgpu` launcher architecture with the animated Vice sunset skyline + swaying palms WGSL hero shader, 14-polygon geometric emblem, copper gradient progress bar, and 6 sidebar tabs (**Overview**, **Graphics**, **Controls**, **Shader cache**, **Game files**, **About**).
  - Added automatic GPU vendor detection (AMD Radeon vs NVIDIA RTX), one-click hardware presets (`RTX 5090/4090`, `RTX 3090`, `AMD RX 7900/9070 XT`, `AMD RX 7800/6800 XT`, `1080p High-FPS`), AMD FSR 3.1/4 & FG selectors, NVIDIA-only 2048 MiB DRS Shader Heap button (hidden on AMD GPUs in favor of `AMD FidelityFX FSR 3.1/4 Ready`), live offline GFX10->DXIL shader precompiler, and `--relaunch <pid>` CLI support.
- **Shipped Universal Portable AVX2 Package (`dist/Yellowstone-PC-Portable.zip` + refreshed `dist/Yellowstone-PC-RTX3090.zip`):**
  - Portable `x86-64-v3` (AVX2) build bundling both `fsr\` (AMD) and `dlss\` (NVIDIA) + `D3D12\` Agility SDK `1.620.2` + `shader-replace\`, verified **`ZERO_GAME_FILES_AUDIT=PASS`**.

### Entry 11 — `2026-12-09` · Dual-CCD1/E-Core Background PSO Isolation & DXIL Scalar-to-Vector `rawBufferLoad` Coalescing
- **Dual-CCD1 / E-Core Background Worker Isolation (`gpu_bridge/src/lib.rs`):**
  - Wired `foxhunt_gpu::on_background_thread` and `foxhunt_gpu::set_background_core_count` inside `ys_gpu_set_frame_thread_mask` using the complement process affinity mask (`bg_mask = proc_mask & !fast_mask`).
  - On dual-CCD X3D CPUs like Ryzen 9 9950X3D (`mask=0xFFFF` CCD0 96 MB 3D V-Cache for title/render threads -> `mask=0xFFFF0000` 16 logical CPUs on CCD1 for `workers=14` background PSO compilers, disk cache writers, and COM reapers), eliminates 3D V-Cache eviction and render-thread starvation during PSO compilation (`29.6 FPS / 11.7 ms SUB` -> **`53.9 FPS / 4.2 ms SUB` even mid-compile**).
- **DXIL Scalar-to-Vector `rawBufferLoad` Coalescing (`crates/foxhunt-shader/src/emit/bitcode/opt.rs`):**
  - Added `coalesce_raw_loads()` to merge contiguous `+4`-byte scalar `rawBufferLoad.{f32,i32}` (`mask=1`, `align=4`) calls within a basic block (respecting intervening `Effect::Writes` and strict SSA block order) into `mask=3/7/15` vector loads, allowing `drop_dead()` to strip all redundant address, shift-wrap, and `UMin` instructions.
  - Verified on top retail shaders: heavy city foliage `6539386abadf88c7` **`73 -> 55` loads (-24.7%, `-106` IR lines)**, volumetric `776d835da5ffa646` **`263 -> 241` loads (`-110` IR lines)**, standard G-Buffer `d9fcb8a4425fc59b` **`31 -> 27` loads (-13%)**.
- **Live Verification & A/B Results (`53/53` `foxhunt-shader` unit & GPU tests, `1/1` CTest, `25,753` retail shaders precompiled in `157.3s`, zero errors):**
  - Dense **5,793–6,507-draw** open-world scene (1440p Series X Ultra, DLSS 4 Preset M + 20% NIS, FG OFF): **`64.9–66.2 FPS`** (`15.1–15.4 ms` median, `17.0 ms` 99th / `58.8 FPS` 1% low, `17.2 ms` worst frame over 332 frames, `62.8 FPS` at `6,507` draws, `0` dropped draws) — up from `56–60 FPS` in the same dense open-world area!

### Entry 10 — `2026-12-09` · Universal Bit-Exact DXIL Shader Optimizer (Wave-Uniform LICM, Binding Hoisting, Known-Bound `UMin` Elision & `rawBufferLoad` Mask Narrowing)
- **Analyzed the top GPU-bound translated console shaders via `dxc -dumpbin` (`YellowstoneLauncher --inspect-shaders`):**
  - #1 heaviest shader (`compute 776d835da5ffa646`, `scattering_transmittance_system:CS_Gather_Classified_18`, `1.29–1.48 ms/frame`) executed `37` `createHandleFromHeap`, `15` `createHandleFromBinding`, and `189` `rawBufferLoad` calls inside nested volumetric raymarch loops, plus `345` `UMin` bounds clamps and `66/150` over-wide `mask=15` (`float4`) loads with dead upper lanes.
- **Implemented four 100% bit-exact universal DXIL passes in `crates/foxhunt-shader/src/emit/bitcode/opt.rs` (accelerating all `25,753` retail shaders on both RTX 5090 & RTX 3090):**
  1. **Entry Static-Binding Hoisting (`hoist_entry_bindings`):** hoists all constant-operand `createHandleFromBinding` + constant-property `annotateHandle` calls to entry block `0` (matching DXC's layout so `REUSE` deduplicates static bindings across branches and loops — `22 -> 12` on `776d835da5ffa646`).
  2. **Wave-Uniform & Natural-Loop LICM (`hoist_loops`):** identifies reducible natural loops innermost-first, runs conservative wave-uniformity analysis (preventing any `nonUniform=false` lane-divergence UB and keeping outer-loop VGPR/UR pressure tight), and hoists loop-invariant descriptor handles, `SLOT_TABLES`/`SLOT_SHIFTS`/`SLOT_STRIDES` reads, `cbufferLoadLegacy`, `must_exec` non-trapping ops/reads, and compact-inner-loop (`<= 32` BBs) uniform immutable SRV reads into dedicated preheaders (`776d835da5ffa646` loop handles **`37 -> 0`**, loop bindings **`15 -> 0`**, loop `rawBufferLoad` **`189 -> 109`**, loop IR **`6,422 -> 5,659`** lines).
  3. **Known-Upper-Bound (`max_u32`) `UMin` Elision & Nested Clamp Folding (`simplify`):** tracks conservative unsigned 32-bit upper bounds across shifts/masks/OR/select/ZExt/UMin and folds provably redundant `UMin(x, K)` clamps (`-21%` to `-44%` across top shaders: `345 -> 264` on `776d835da5ffa646`, `106 -> 76` on foliage `6539386abadf88c7`, `43 -> 32` on `456f02b52910aabc`).
  4. **`rawBufferLoad` Prefix Mask Narrowing (`narrow_raw_loads`) + Bit-Exact `legacy_mul` Elision:** narrows `mask=15` (`float4`) loads to the tightest valid DXIL prefix (`1/3/7`) covering live `Extract` lanes (`66/150` narrowed on `776d835da5ffa646`, `9/18` on `456f02b52910aabc`) and drops provably redundant `v_mul_legacy_f32` zero-check selects on finite/non-negative operands and `Saturate(legacy_mul)`.
- **Verified & Live A/B Benchmarked (`52/52` `foxhunt-shader` unit & live D3D12 GPU tests, `1/1` CTest, `25,753` retail shaders precompiled with zero failures):**
  - **`compute 776d835da5ffa646`:** `1.29–1.48 ms` -> **`0.929–0.949 ms`** (**`-28% to -36%`**)
  - **`pixel 456f02b52910aabc`:** `0.70 ms` -> **`0.579–0.591 ms`** (**`-16%`**)
  - **Clean Unprofiled 1440p Series X Ultra (DLSS 4 Preset M + 20% NIS, FG OFF):** `69.8 FPS` -> **`74.7–76.8 FPS` (avg `75.5 FPS`, `+5.7 FPS` / `+8.2%`)**, median **`13.3 ms`** (`-1.1 ms`), 99th **`14.4–14.6 ms` (`69.0 FPS` 1% low, `+7.7 FPS`!)**, **worst single frame over 379 frames `14.7 ms`** (below 60 Hz budget!), `0` errors, `0` dropped draws.

### Entry 09 — `2026-12-09` · Native PC Experience Push: PlayStation/KBM Prompts, Raw Mouse-Look, Wave 3 Barrier Coalescing & 26,632 Offline-Precompiled DXIL Shaders
- **Native PlayStation DualSense & PC Keyboard On-Screen Button Prompts (`foxhunt-game::prompts::hook`, `gpu_bridge`, `pc_platform.cpp`):**
  - Added live PE host-image installation (`install_in_host_image`) hooked into RAGE's Scaleform icon movie (`0x062F3388` / `0x00EBBA60`) with lazy input-device auto-detection (`YS_PROMPTS=auto|playstation|keyboard|xbox`): automatically draws crisp **PlayStation DualSense symbols (`✕ ○ □ △ L1 R1 L2 R2 L3 R3 Options Touchpad D-Pad`)** when a DualSense/DS4 is connected, **PC Keyboard Keycaps** when playing on KBM, or native Xbox icons when an XInput pad is connected.
- **Native PC Raw Mouse Camera Look (`F8`) & Ergonomic KBM Controls (`pc_platform.cpp`):**
  - Implemented real `IGameInputReading::GetMouseState` (`0x80`), smooth cursor-locked raw mouse look (`F8` toggle, `Esc`/focus-loss auto-release, configurable `YS_MOUSE_SENS` slider), LMB/RMB shoot & aim, MMB look-behind, and PC bindings (`WASD`, `Space`/`Shift`, `Ctrl`, `F` enter vehicle, `R` reload, `Q`/`E`).
- **Wave 3 D3D12 Pipeline Optimizations & Opt-In Hardware DRED (`barriers.rs`, `host.rs`, `list.rs`, `rt.rs`):**
  - Implemented cross-call deferred `BarrierX` coalescing (`Pending` batch on `HostList` with texture-conflict guards and bidirectional global + per-resource buffer subsumption before draws/dispatches/copies/clears/resolves/close).
  - Removed unnecessary copy-queue fence wait from the `execute_own` swapchain Present copy fast path.
  - Switched hardware DRED back to opt-in (`FOXHUNT_D3D12_DRED=1`) now that the 2048 MiB NVIDIA Shader Heap crash fix is active — lifting raw **1440p Series X Ultra + DLSS 4 Preset M + 20% NIS HDR Sharpening (Frame Gen OFF)** from `59.2 FPS` -> **`70.1 FPS` (`+18.4%` raw FPS, `14.3 ms` med, `16.0 ms` 99th / `62.5 FPS` 1% low, `16.5 ms` worst frame, `10.34 GB` RAM, `0` dropped draws)**.
- **True PC ReBAR Zero-DMA Buffer Objects (`shadow.rs`):**
  - Upgraded `Shadow::uploaded_copy` (CPU-written dynamic `bufobj` buffers `<= 8 MiB`) to allocate directly in ReBAR `D3D12_HEAP_TYPE_GPU_UPLOAD` VRAM (`rebar_data`) with exact `MAPPED[0]` Drop accounting and seamless fallback on non-ReBAR GPUs.
  - Bypasses `OWNED_SENDS` mutex, staging-arena allocation, and `copy_queue` `CopyBufferRegion` DMA completely — slashing **`obj` DMA copies `73 -> 0/frame` (-100%)**, total DMA **`85 -> 12/frame` (-85.9%)**, copy-list record time **`0.28 -> 0.15 ms` (-46.4%)**, and unprofiled CPU prep **`1.9 -> 1.7 ms/frame`** (`2.4 -> 1.9 ms` in heavy 8.2k-draw city, `-21%`).
- **State-Only Empty List Elimination & Consecutive Barrier-Only Command List Coalescing (`barriers.rs`, `host.rs`):**
  - Upgraded `empty_no_ops` to skip culled state-only worker command lists (`!has_gpu_op && !has_pending_barriers && !has_away && hudless == 0`) while still preserving deferred CPU copies and bottom-of-pipe fence signals.
  - Added `MergedBarriers` + pooled `BARRIER_LISTS` with zero-overhead single-list reuse (`record_keep` on worker threads + `take_single()`), coalescing `2+` consecutive barrier-only title lists into a single DIRECT command list (`between lists: lists of one submission` **`1.046 -> 0.860 ms`**, **`152.2 -> 121.7`** stretches / **30.5 command lists eliminated per frame**, `WAIT_COPY` **`-41%`**, profiled FPS `59.0 -> 60.0 FPS`, clean unprofiled **`69.8 FPS` raw 1440p Series X Ultra + DLSS 4 Preset M + 20% NIS**, `14.4 ms` med / `16.3 ms` 99th / **`16.7 ms` worst frame over 348 frames**).
- **100% Offline `shaders.rpf` Precompilation & DLSS Model Selector (`launcher/`):**
  - Skipped non-shader `.ttpf` terrain texture packs & media archives in `launcher/src/precompile.rs`, cutting warm full-folder scans to **`8.6s` (`36/36` files)** and precompiling **`26,632` native PC DXIL SM 6.6 shaders** on disk (zero runtime GFX10 translation left in `shaders.rpf`).
  - Added **Button Prompts**, **Mouse Look Sensitivity**, and **DLSS Model (`Preset M` Sharpest Transformer v2 / `Preset K` Balanced Transformer / `Preset E` Fastest Raw FPS CNN)** controls to `YellowstoneLauncher.exe` and refreshed `Yellowstone-PC-RTX3090.zip`.

### Entry 08 — `2026-12-09` · Hardware DRED Root-Cause Diagnosis & Automatic NVIDIA 2048 MiB Shader Heap Fix
- **100% root-caused the ~10-minute open-world `DXGI_ERROR_DEVICE_REMOVED (0x887A0005)` crash via hardware DRED:**
  - Always-on hardware DRED (`gpu_trace_crash3_dred_backup.log`, frame `28,800` / ~10 min live play) printed the exact smoking gun:
    `breadcrumbs (done/count, list) []; no list was in flight and no page fault: the device was removed outside our command lists`.
  - Confirmed via NvAPI DRS query that `game_pc_native.exe` had no NVIDIA driver profile, leaving it on NVIDIA's fixed **512 MiB per-app D3D12 shader heap**. After ~10 minutes of world streaming, RAGE's compiled graphics/compute/DXR pipelines fill that 512 MiB driver heap and NVIDIA removes the D3D12 device outside our command lists (zero page faults, zero TDR).
- **Implemented built-in NVIDIA DRS Shader Heap Manager (`gpu_engine/src/nvprofile.rs`, `gpu_bridge/src/lib.rs`, `launcher/src/main.rs`):**
  - Registers `"Yellowstone Native PC (shader heap)"` bound to `game_pc_native.exe` with NVIDIA DRS DWORD `0x001ABC0F = 2048 MiB` (`0x80000000`, 4x the default limit).
  - Integrated directly into `YellowstoneLauncher.exe` (auto-check + status indicator + 1-click **`Fix NVIDIA Shader Heap (Admin)`** UAC elevation button + `--check-nv-profile` / `--apply-nv-profile 2048` / `--remove-nv-profile` CLI flags) and startup verification logging in `yellowstone_pc.dll`.
  - Refreshed portable AVX2 (`x86-64-v3`) `Yellowstone-PC-RTX3090.zip` (zero game files).

### Entry 07 — `2026-12-09` · DLSS 4 Preset M + Agility SDK `1.620.2` PE Exports Fix, Native Desktop Launcher, Offline Shader Precompiler & RTX 3090 Portable Edition
- **Root-caused & fixed blurry gameplay (DLSS 4 refusal `0xBAD00002` under `ID3D12DeviceFactory`):**
  - When `host.rs` created an isolated `ID3D12DeviceFactory` device for Agility SDK `1.620.2`, NVIDIA `_nvngx.dll` refused init (`0xBAD00002`), causing silent fallback to RAGE's blurry console TAA2 upscaler with `sharpen=0.00`.
  - Updated [rage_pe_rewriter.cpp](file:///D:/yellowstone/recomp/src/rage_pe_rewriter.cpp) to emit a sorted PE32+ Export Directory (`D3D12SDKPath = ".\\D3D12\\"`, `D3D12SDKVersion = 620`, preserving `__XMemAllocationHooks__`) + a 12-byte `IMAGE_REL_BASED_DIR64` `.reloc` entry for ASLR directly into `game_pc_native.exe`'s `.recomp` section.
  - Updated [host.rs](file:///D:/yellowstone/recomp/gpu_engine/src/host.rs) to use standard process-global `D3D12CreateDevice` whenever the host PE exports `D3D12SDKVersion` -> verified **simultaneously active**: **`ID3D12Device15=true`**, **`D3D12_OPTIONS22=true`**, **`D3D12_OPTIONS16` (`gpu_upload_heap=true`)**, **`DLSS 4 Preset M` (`1712x960 -> 2560x1440`)**, and **linear HDR NIS Sharpening (`20%` default)**.
- **Long-session stability hardening (`shadow.rs`, `host.rs`):**
  - Restricted Change 7's `shadow::existing_exclusive` targeted `D3D12_BUFFER_BARRIER` lowering strictly to committed non-sparse `Shadow::owned` buffers (excluding multi-slot sparse `pieces` reserved buffers).
  - Enabled lightweight hardware **DRED page-fault + auto-breadcrumb reporting** by default (`markers=false`, zero per-draw `SetMarker` overhead) so any future GPU fault logs exact faulting VA, allocation name, and command op.
- **Shipped Native Windows Desktop Launcher (`YellowstoneLauncher.exe`), Offline Shader Precompiler & Portable AVX2 RTX 3090 Package:**
  - Built single-`.exe` dark desktop GUI (`launcher/`, `eframe`/`egui` + `rfd`, zero browser/Python) featuring one-click **RTX 3090 (24 GB)**, **RTX 5090 / 4090**, **12–16 GB High-FPS**, and **Custom** presets, **DLAA (Native 100%) / Ultra Quality / Quality / Balanced / Performance**, **NIS Sharpness slider (`0–50%`)**, one-click read-only PE rewriter + support-DLL rebinder, and multi-threaded **Offline Shader Precompiler** (probing the user's real GPU for 100% runtime-exact shader cache keys).
  - Removed all hardcoded developer paths from `pc_platform.cpp` and `gpu_bridge/src/lib.rs`, packaged portable AVX2 (`x86-64-v3`) `Yellowstone-PC-RTX3090.zip` (`51.5 MB`, zero game files), and published clean standalone private repo `foxhunt-dev/foxhunt-pc`.

### Entry 06 — `2026-12-09` · Wave 2 Optimizations: `89.7 FPS` Raw 1080p / `79.9 FPS` Raw 1440p Series X Ultra (`14.6 ms` / `15.9 ms` Worst Frame, Zero FG)
- **Every change built with zero warnings, passed `1/1` CTest, and live-verified for 80s in Vice City gameplay (Frame Gen OFF):**
  1. **Change 5** (`host.rs` — lock-free `HostList::deferred`, `leases`, `open_uavs`, `indirect_args` via `SingleOwner<RefCell<...>>`): eliminated atomic SRWLOCK traffic across 59 recording/submission call sites; cut unprofiled CPU prep by `-0.2 ms` (`1.9 -> 1.7 ms`, 9k-draw city `2.3 -> 2.1 ms`).
  2. **Change 6** (`host.rs`, `heapfeed.rs` — wider `SCATTER_CHUNK_BYTES = 1024` / `SCATTER_MAX_BYTES = 256 KiB`, `&'static ID3D12Resource` `HeapBatch::target`, atomic `copy_waited`): slashed DMA copies in half (**`147 -> 72 dma/frame`**), cut fed-heap DMA fallbacks **96%** (`78 -> 3/frame`), and reduced GPU time `-0.17 ms` (`14.10 -> 13.93 ms`).
  3. **Change 7** (`shadow.rs`, `barriers.rs` — non-allocating `shadow::existing_exclusive` + targeted `D3D12_BUFFER_BARRIER` lowering for `pieces` and `Shadow::owned`): cut GPU time another **`-0.31 ms`** (`13.93 -> 13.58–13.65 ms`).
  4. **Change 8** (`draw.rs`, `rt.rs`, `host.rs` — zero-`Arc::clone` borrowed `Memo::find` across per-draw/constant/root-view lookups, cached `s.gpu_base()` in `view_bias`, and replacing remaining legacy null-resource UAV stalls in `rt::give_sizes`, `HostList::prelude`, `card_constants_at`, `small_and_heap_send`, and `card_before` with scoped Enhanced / per-resource UAV barriers): cut GPU time another **`-0.27 ms`** (`13.65 -> 13.32–13.40 ms`, **`-0.75 ms` total GPU saved across Wave 2**), finished multi-threaded draw recording ~2 ms earlier per frame, and lifted profiled FPS `+4.5–5.0 FPS`.
- **Clean unprofiled production results (Frame Gen OFF, DLSS 4 Quality `0.67`, zero errors, zero dropped draws):**
  - **1080p Series X + Ultra:** **`88.5–89.7 FPS`** (`11.4 ms` median, `13.1 ms` 95th, **`13.7 ms` 99th / `73.0 FPS` 1% low**, **`14.6 ms` worst single frame** over 436 settled frames, `0.8 ms` median delta, `1.7 ms` CPU prep, `10.55 GB` RAM) — **`+6.3 FPS` raw over Wave 1!**
  - **1440p Series X + Ultra:** **`79.9 FPS`** (`12.5 ms` median, `14.8 ms` 95th, **`15.6 ms` 99th / `64.1 FPS` 1% low**, **`15.9 ms` worst single frame** over 398 settled frames, `1.6 ms` CPU prep, `10.70 GB` RAM, **`63.0 FPS`** heavy 8.3k-draw city) — **every single frame above 60 FPS raw (`+26.4%` raw FPS vs Entry 04)!**

### Entry 05 — `2026-12-09` · Long-Session Crash Fix (Agility SDK `1.620.2` / `ID3D12Device15`) & Wave A/B Optimizations (`82.8 FPS` 1080p / `79.0 FPS` 1440p Series X Ultra, Zero FG)
- **Root-caused & fixed `DXGI_ERROR_DEVICE_REMOVED (0x887A0005)` after ~7 min open-world driving:**
  - `game_pc_native.exe` lacked `D3D12SDKVersion`/`D3D12SDKPath` PE exports, causing Windows to ignore `out\D3D12\D3D12Core.dll` (`1.620.2`) and fall back to inbox System32 D3D12 (`ID3D12Device15=false`, `D3D12_OPTIONS22=false`), which removes the device when a buffer SRV crosses 4 GiB.
  - Wired `ID3D12SDKConfiguration1::CreateDeviceFactory(620, ".\D3D12\")` directly inside `gpu_engine\src\host.rs` -> verified **`ID3D12Device15=true`**, **`D3D12_OPTIONS22` (`CreateByteOffsetViewsSupported=true`)**, and **`D3D12_OPTIONS16` (`GPUUploadHeapSupported=true` ReBAR)**.
  - Hardened stability by restoring `LATE_MOST = 256` (within `IDLE_FRAMES = 4` safety margin) and adding `self.behind_copies(queue)` + accurate submission tracking to the `execute_own` Present fast path.
- **Step-by-step verified optimization progression (tested live after every single change, `1080p` Series X Ultra, `FOXHUNT_CARD_TIMES=1`, Frame Gen OFF):**
  1. Post-fix baseline: `71.9 FPS` (`14.0 ms` med, `12.59 ms` GPU, `2.0 ms` prep, `49.6 FPS` 9k-draw city)
  2. **Change 1** (`uint4`/`uint2` `ByteAddressBuffer` scatter copy + ReBAR `GPU_UPLOAD` desc ring + cached `CopyCmd` interfaces): prep `2.0 -> 1.8 ms`, `small_send` `1.39 -> 1.32 ms`, copy-queue wait `0.132 -> 0.123 ms`, 9k-draw city `49.6 -> 53.0 FPS`
  3. **Change 2** (Targeted `D3D12_BUFFER_BARRIER` lowering for fed-heap buffers): `72.2 FPS`, GPU time `12.69 -> 12.47 ms`, GPU wait `0.5 -> 0.3 ms`
  4. **Change 3** (Dirty-range `[first..=last]` `Sent::constants` + lock-free `SingleOwner<T>` on `HostList` recording fields): **`74.1 FPS`**, median `13.9 -> 13.5 ms`, GPU time `12.47 -> 12.17 ms`
  5. **Change 4** (Scoped `SYNC_BUILD_RTAS` Enhanced Barrier + removed duplicate `uav_barrier()` in `rt.rs`): **`75.2 FPS`** (`13.4 ms` med, `15.2 ms` 95th, `1.7 ms` prep, `53.8 FPS` 9k-draw city)
- **Clean unprofiled production results (Frame Gen OFF, zero errors, zero dropped draws):**
  - **1080p Series X + Ultra (DLSS Quality):** **`82.7–82.8 FPS`** (`11.6 ms` median, `13.6 ms` 95th, `15.9 ms` 99th, `0.8 ms` median delta, `9.38 GB` RAM)
  - **1440p Series X + Ultra (DLSS Quality):** **`79.0 FPS`** (`12.6 ms` median, `14.8 ms` 95th, `18.2 ms` 99th, `1.7 ms` prep — **+25.0% raw FPS over Entry 04's `63.0–63.3 FPS`!**)

### Entry 04 — `2026-12-08` · Native Audio Decoders (XMA2 + Opus/SRC) & Native DualSense Bluetooth/USB HID
- **Fixed broken/missing in-game audio:** replaced stubbed `XApu*` (which had wrong 1-arg `XApuConnect` ABI) and decoder-less `AcpHal*` with a real MMCSS `"Pro Audio"` high-priority **XMA2 hardware decoder** (`audio_xma.rs`) and full **`opus-pure` + pitch-ramping SRC** decoder (`audio_opus.rs`).
- **Fixed PS5 DualSense controller:** implemented a zero-dependency Win32 HID reader + CRC-32 Bluetooth rumble driver directly in `pc_platform.cpp` supporting **DualSense (`054C:0CE6`)**, **DualSense Edge (`054C:0DF2`)**, and **DualShock 4** over both Bluetooth (`0x31`/`0x11` + `0x01` fallback) and USB, plus automatic XInput slot `0..3` scanning.
- **Verified Series X + Ultra frametimes at 1440p:** `63.0–63.3 FPS` raw (DLSS Quality, FG OFF), `15.8 ms` median, `17.7 ms` 95th, `18.7 ms` 99th, **`19.4 ms` longest frame** over 320 settled frames (`1.2 ms` median delta, `8.1 GB` VRAM, `10.0 GB` RAM).

### Entry 03 — `2026-12-08` · Vendored `gpu_engine` Deep Optimization Pass (+21.5% Raw 1440p FPS, No Frame Gen)
- Vendored `gpu_engine` directly into `D:\yellowstone\recomp\gpu_engine` and built with Zen 5 native Fat-LTO (`-C target-cpu=native`, `lto = "fat"`, `codegen-units = 1`).
- **Key changes:**
  - Replaced `List::state` & `List::uploads` `Mutex`es with `UnsafeCell` (~250,000 SRWLOCK ops/frame eliminated across 8 recording threads) + stack `[Barrier; 16]` fast-path + lock-free `HAS_WAITED`.
  - Replaced `Root::Constants(Vec<u32>)` with inline `SmallConsts` (11,000+ heap allocs/frame eliminated) + per-list batched `local_drawn`/`local_dispatched` atomics.
  - Added bidirectional barrier subsumption in `compact_globals()` + batched `HostList::stated_batch()` + gated `HostList::used_pipeline` `BTreeSet<String>` allocs behind `diagnostics`.
  - Raised `LATE_MOST` (`256 -> 512`, cutting `submission not yet sent` GPU starvation by **31%**) and swapchain `BUFFERS` (`2 -> 3`).
  - Added fast-path `Host::submit` for `execute_own` (present copy) so Present skips `small_and_heap_send` and `behind_copies` GPU stalls.
  - Replaced `MARKS.heaps` mutex with lock-free `[[AtomicUsize; 2]; 3]` (4,000+ locks/frame eliminated).
  - Enabled 0.5 ms Windows timer (`timeBeginPeriod(1)` + `NtSetTimerResolution(5000)`), skipped `sleep(Duration::ZERO)` yields in `frame::wait`, and defaulted `FOXHUNT_REFLEX=off` + `FOXHUNT_SHARPENING=0.0` for maximum raw throughput.
- **Result:** 1440p raw FPS jumped from **`55.1–56.4 FPS` -> `66.5–68.5 FPS`** unrecorded (`63.5–65.2 FPS` recording 1440p60 MP4, `100%` GPU busy, `1.7 ms` CPU prep); 1080p reached **`65.7–70.5 FPS`** (`54.4` 1% low).

### Entry 02 — `2026-12-08` · 9950X3D V-Cache CCD0 Placement, 8-Thread Subrender & Settings Offset Fix
- Fixed missing `+0x450` system-section offset in `rage_pc_hooks.cpp` (`0x638..0x660`), unlocking `120 FPS` cap and custom PC resolutions for both Series X and Series S UI memory pools while respecting sky/denoiser-sensitive keys.
- Added dynamic 3D V-Cache CCD0 detection (`GetLogicalProcessorInformationEx` -> `mask=0xFFFF`, 16 logical CPUs) + virtual `ConsoleMode` registry hooks (`0x64` Series X / `0x60` Series S).
- A/B verified 8-thread subrender expansion (`5 -> 8` recording threads, async compute off) delivers **+31% raw FPS** over 5 threads + async compute (`56.7` vs `43.4 FPS`).

### Entry 01 — `2026-12-08` · Unified Native PC Port Bring-Up (`game_pc_native.exe` + `yellowstone_pc.dll`)
- Eliminated separate console shim DLLs in favor of a single statically-linked `yellowstone_pc.dll` (C++20 platform/hooks + Rust GPU bridge) running unmodified read-only `D:\GTA6\GTA6` assets directly into live Vice City gameplay with `0` dropped draws.
