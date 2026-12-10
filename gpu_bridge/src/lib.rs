//! Native PC GPU & Shader Translation Bridge (`yellowstone_gpu_bridge.lib`).
//!
//! Statically linked directly into `yellowstone_pc.dll` so `game_pc_native.exe`
//! executes RAGE 1.0.2.1's AMD GFX10 shaders (translated to PC DXIL SM 6.6 with
//! persistent disk caching), bindless descriptors, GPU detiling, raytracing BVHs,
//! and multi-plane `PresentX` frames live on discrete PC D3D12/DXGI 1.6 hardware.

use std::ffi::{CStr, c_char, c_void};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

mod audio_opus;
mod audio_xma;
mod copyback;
mod heap_events;
mod mips;
mod mod_loader;
mod native_pause_menu;
mod pause_menu;
mod perf_hooks;
mod pieces;
mod rage_settings;
mod subrender;

use foxhunt_formats::bcpack::{self, Tables};
use foxhunt_formats::texture::{Dimension, Error as TexError, Layout, Swizzle, Texture, TextureDesc};
use foxhunt_gpu::console::{self, Console};
use foxhunt_gpu::object::{HRESULT, Iid, Object, S_OK};

const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;

pub type AllocFn = extern "system" fn(usize, u64) -> *mut c_void;
pub type FreeFn = extern "system" fn(*mut c_void, u64);
pub type LogFn = extern "C" fn(*const c_char);
pub type PresentNotifyFn = extern "C" fn(u64);

static LOG_CB: OnceLock<LogFn> = OnceLock::new();
static EARLY_LOGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static PRESENT_CB: OnceLock<PresentNotifyFn> = OnceLock::new();
static PRESENT_COUNT: AtomicU64 = AtomicU64::new(0);
static BCPACK_TABLES: OnceLock<Option<Tables>> = OnceLock::new();
static INIT_ONCE: OnceLock<()> = OnceLock::new();

pub(crate) fn log_msg(msg: &str) {
    if let Some(cb) = LOG_CB.get() {
        if let Ok(cs) = std::ffi::CString::new(msg) {
            cb(cs.as_ptr());
        }
    } else if let Ok(mut buf) = EARLY_LOGS.lock() {
        buf.push(msg.to_owned());
    }
}

fn flush_early_logs() {
    let Some(cb) = LOG_CB.get() else { return };
    if let Ok(mut buf) = EARLY_LOGS.lock() {
        for msg in buf.drain(..) {
            if let Ok(cs) = std::ffi::CString::new(msg) {
                cb(cs.as_ptr());
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_subrender_expanded() -> u32 {
    u32::from(subrender::is_expanded())
}

static FRAME_THREAD_MASK: AtomicU64 = AtomicU64::new(0);
static BG_THREAD_MASK: AtomicU64 = AtomicU64::new(0);

unsafe extern "system" {
    fn GetCurrentProcess() -> isize;
    fn GetCurrentThread() -> isize;
    fn GetProcessAffinityMask(
        h_process: isize,
        lp_process_affinity_mask: *mut usize,
        lp_system_affinity_mask: *mut usize,
    ) -> i32;
    fn SetThreadAffinityMask(h_thread: isize, mask: usize) -> usize;
}

fn bind_frame_thread() {
    let m = FRAME_THREAD_MASK.load(Ordering::Acquire) as usize;
    if m != 0 {
        unsafe {
            SetThreadAffinityMask(GetCurrentThread(), m);
        }
    }
}

fn bind_background_thread() {
    let m = BG_THREAD_MASK.load(Ordering::Acquire) as usize;
    if m != 0 {
        unsafe {
            SetThreadAffinityMask(GetCurrentThread(), m);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_set_frame_thread_mask(affinity_mask: u64) {
    FRAME_THREAD_MASK.store(affinity_mask, Ordering::Release);
    if affinity_mask != 0 {
        foxhunt_gpu::on_frame_thread(bind_frame_thread);
        // Isolate background PSO compilers, disk cache writers, and COM reapers
        // onto the complement cluster (e.g. CCD1 on dual-CCD X3D CPUs or E-cores
        // on Intel hybrid CPUs) so they never evict the title's 3D V-Cache or
        // starve render/submit threads during pipeline warmup.
        let mut proc_mask: usize = 0;
        let mut sys_mask: usize = 0;
        let ok = unsafe {
            GetProcessAffinityMask(GetCurrentProcess(), &mut proc_mask, &mut sys_mask)
        };
        if ok != 0 {
            let bg_mask = (proc_mask as u64) & !affinity_mask;
            let bg_count = bg_mask.count_ones() as usize;
            if bg_count >= 2 {
                BG_THREAD_MASK.store(bg_mask, Ordering::Release);
                foxhunt_gpu::set_background_core_count(bg_count);
                foxhunt_gpu::on_background_thread(bind_background_thread);
                log_msg(&format!(
                    "[GPU-BRIDGE] Background worker CPU isolation: mask=0x{bg_mask:X} ({bg_count} logical CPUs off V-Cache/P-core cluster)"
                ));
            }
        }
    }
}

static PAD_DETECTOR: OnceLock<extern "C" fn() -> u32> = OnceLock::new();

fn resolve_prompt_style() -> Option<foxhunt_game::prompts::Style> {
    use foxhunt_game::prompts::Style;
    let raw = std::env::var("YS_PROMPTS").unwrap_or_else(|_| "auto".to_owned());
    match raw.trim().to_ascii_lowercase().as_str() {
        "xbox" | "off" | "0" | "none" => {
            log_msg("[PROMPTS] Keeping native Xbox button prompts (YS_PROMPTS=xbox)");
            None
        }
        "playstation" | "ps" | "ps5" | "dualsense" | "ds4" => {
            log_msg("[PROMPTS] Using PlayStation DualSense button prompts (YS_PROMPTS=playstation)");
            Some(Style::PlayStation)
        }
        "keyboard" | "kbm" | "pc" | "keys" => {
            log_msg("[PROMPTS] Using PC Keyboard keycap prompts (YS_PROMPTS=keyboard)");
            Some(Style::KeyCaps)
        }
        _ => {
            let kind = PAD_DETECTOR.get().map_or(0, |f| f());
            match kind {
                2 => {
                    log_msg("[PROMPTS] Auto-detected DualSense/DS4 -> PlayStation button prompts");
                    Some(Style::PlayStation)
                }
                1 => {
                    log_msg("[PROMPTS] Auto-detected XInput controller -> Xbox button prompts");
                    None
                }
                _ => {
                    log_msg("[PROMPTS] Auto-detected Keyboard & Mouse -> PC keycap prompts");
                    Some(Style::KeyCaps)
                }
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_install_prompt_hooks(
    image_base: usize,
    image_size: usize,
    pad_detector: Option<extern "C" fn() -> u32>,
) -> u32 {
    if let Some(f) = pad_detector {
        let _ = PAD_DETECTOR.set(f);
    }
    let raw = std::env::var("YS_PROMPTS").unwrap_or_else(|_| "auto".to_owned());
    if matches!(raw.trim().to_ascii_lowercase().as_str(), "xbox" | "off" | "0" | "none") {
        return 0;
    }
    // SAFETY: called during DLL_PROCESS_ATTACH before title UI threads start.
    match unsafe {
        foxhunt_game::prompts::hook::install_in_host_image(
            image_base,
            image_size,
            foxhunt_game::KNOWN_BUILDS[0].key_prompts,
            resolve_prompt_style,
        )
    } {
        Ok(()) => 1,
        Err(_) => 0,
    }
}

fn on_host_gpu_failure(what: &str) -> ! {
    log_msg(&format!("[GPU-BRIDGE] FATAL host GPU failure: {what}"));
    std::process::exit(0x887A_0005u32 as i32);
}

fn on_host_present() {
    let n = PRESENT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if let Some(cb) = PRESENT_CB.get() {
        cb(n);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_bridge_init(
    shader_cache_dir: *const c_char,
    xmem_alloc: Option<AllocFn>,
    xmem_free: Option<FreeFn>,
    log_fn: Option<LogFn>,
    present_fn: Option<PresentNotifyFn>,
    width: u32,
    height: u32,
    borderless: u32,
    vram_cap_bytes: u64,
    texture_drop: u32,
    fps_cap: u32,
) -> i32 {
    if let Some(cb) = log_fn {
        let _ = LOG_CB.set(cb);
        flush_early_logs();
    }
    if let Some(cb) = present_fn {
        let _ = PRESENT_CB.set(cb);
    }

    INIT_ONCE.get_or_init(|| {
        std::panic::set_hook(Box::new(|info| {
            log_msg(&format!("[GPU-BRIDGE] RUST PANIC: {info}"));
        }));
        if fps_cap > 60 && fps_cap <= 240 && std::env::var_os("FOXHUNT_FRAME_RATE").is_none() {
            // SAFETY: called once during single-threaded GPU bridge init before frame pacing starts.
            unsafe { std::env::set_var("FOXHUNT_FRAME_RATE", fps_cap.to_string()) };
        }
        // Cap non-lasting graphics PSO waits at 8 ms by default (lasting pipelines still wait)
        // so encountering a brand-new world shader never freezes gameplay for 1-4 seconds.
        if std::env::var_os("FOXHUNT_PIPELINE_WAIT_MS").is_none() {
            // SAFETY: called once during single-threaded GPU bridge init before workers start.
            unsafe { std::env::set_var("FOXHUNT_PIPELINE_WAIT_MS", "8") };
        }
        // Route foxhunt-gpu tracing to `<exe_dir>\pc_storage\gpu_trace.log` (or `YS_STORAGE_DIR`).
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        let storage_dir = std::env::var_os("YS_STORAGE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("pc_storage")))
            });
        let log_file = storage_dir.as_ref().and_then(|dir| {
            let _ = std::fs::create_dir_all(dir);
            std::fs::File::create(dir.join("gpu_trace.log")).ok()
        });
        if let Some(f) = log_file {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(f))
                .try_init();
        } else {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .try_init();
        }

        // Ensure NVIDIA's D3D12 per-app shader heap (DRS 0x001ABC0F) is raised from the 512 MiB
        // default to 2048 MiB so extended open-world play does not hit 0x887A0005 Device Removed.
        let current_exe_name = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| foxhunt_gpu::nvprofile::DEFAULT_EXE.to_owned());
        match foxhunt_gpu::nvprofile::query_status(&current_exe_name) {
            foxhunt_gpu::nvprofile::NvProfileStatus::NoNvidiaDriver => {}
            foxhunt_gpu::nvprofile::NvProfileStatus::Configured { profile_name, mb }
                if mb >= foxhunt_gpu::nvprofile::RECOMMENDED_MB =>
            {
                let msg = format!(
                    "NVIDIA DRS shader heap active for {current_exe_name}: {mb} MiB (profile \"{profile_name}\")"
                );
                log_msg(&format!("[GPU-BRIDGE] {msg}"));
                tracing::info!("{msg}");
            }
            foxhunt_gpu::nvprofile::NvProfileStatus::Configured { .. }
            | foxhunt_gpu::nvprofile::NvProfileStatus::Default512 { .. } => {
                match foxhunt_gpu::nvprofile::ensure_shader_heap(
                    &current_exe_name,
                    foxhunt_gpu::nvprofile::RECOMMENDED_MB,
                ) {
                    Ok(ok_msg) => {
                        log_msg(&format!("[GPU-BRIDGE] NVIDIA DRS auto-configured: {ok_msg}"));
                        tracing::info!("NVIDIA DRS auto-configured: {ok_msg}");
                    }
                    Err(err) => {
                        log_msg(&format!(
                            "[GPU-BRIDGE] WARNING: NVIDIA shader heap is still at default 512 MiB ({err}); run YellowstoneLauncher.exe --apply-nv-profile 2048"
                        ));
                        tracing::warn!(
                            "NVIDIA shader heap still at default 512 MiB ({err}); run YellowstoneLauncher.exe --apply-nv-profile 2048"
                        );
                    }
                }
            }
            foxhunt_gpu::nvprofile::NvProfileStatus::Error(e) => {
                tracing::debug!("NVIDIA DRS query note: {e}");
            }
        }

        let series_s = std::env::var("YS_CONSOLE")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "series-s" | "s" | "lockhart"));
        console::set(if series_s { Console::SeriesS } else { Console::SeriesX });
        if std::env::var_os("FOXHUNT_NO_HOLD").is_none() {
            unsafe { std::env::set_var("FOXHUNT_NO_HOLD", "1") };
        }
        if std::env::var_os("FOXHUNT_SHADER_REPLACE").is_none() {
            let candidates = [
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("shader-replace"))),
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().and_then(|d| d.parent()).map(|d| d.join("shader-replace"))),
            ];
            if let Some(dir) = candidates.into_iter().flatten().find(|d| d.is_dir()) {
                // SAFETY: called once during single-threaded GPU bridge init before worker threads start.
                unsafe { std::env::set_var("FOXHUNT_SHADER_REPLACE", &dir) };
            } else {
                unsafe { std::env::set_var("FOXHUNT_SHADER_REPLACE", "0") };
            }
        }
        if let Err(err) = foxhunt_gpu::shader_replace::open() {
            log_msg(&format!("[GPU-BRIDGE] shader_replace::open note: {err}"));
        }
        if std::env::var_os("FOXHUNT_DLSS_PATH").is_none() {
            let dlss_candidates = [
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("dlss"))),
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().and_then(|d| d.parent()).map(|d| d.join("dlss"))),
            ];
            if let Some(dir) = dlss_candidates.into_iter().flatten().find(|d| d.is_dir()) {
                // SAFETY: called once during single-threaded GPU bridge init before worker threads start.
                unsafe { std::env::set_var("FOXHUNT_DLSS_PATH", &dir) };
            }
        }
        if std::env::var_os("FOXHUNT_FSR_PATH").is_none() {
            let fsr_candidates = [
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("fsr"))),
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().and_then(|d| d.parent()).map(|d| d.join("fsr"))),
            ];
            if let Some(dir) = fsr_candidates.into_iter().flatten().find(|d| d.is_dir()) {
                // SAFETY: called once during single-threaded GPU bridge init before worker threads start.
                unsafe { std::env::set_var("FOXHUNT_FSR_PATH", &dir) };
            }
        }
        if foxhunt_gpu::dlss::wanted() {
            // Prepare BOTH NVIDIA DLSS 4 (NGX) and AMD FidelityFX FSR 3.1/4 so
            // NVIDIA RTX GPUs can use DLSS or FSR, and AMD Radeon RX 6000/7000/9000
            // GPUs automatically run native AMD FSR 3.1 / FSR 4 + FSR Frame Gen.
            match foxhunt_gpu::dlss::prepare() {
                Ok(line) => {
                    log_msg(&format!("[GPU-BRIDGE] DLSS ready: {line}"));
                }
                Err(why) => {
                    log_msg(&format!("[GPU-BRIDGE] DLSS unavailable: {why}"));
                    foxhunt_gpu::dlss::missing(foxhunt_gpu::dlss::DLSS, &why);
                }
            }
            match foxhunt_gpu::fsr::prepare(foxhunt_gpu::ffx::Library::Amd) {
                Ok(line) => {
                    log_msg(&format!("[GPU-BRIDGE] FSR ready: {line}"));
                }
                Err(why) => {
                    log_msg(&format!("[GPU-BRIDGE] FSR unavailable: {why}"));
                    foxhunt_gpu::dlss::missing(foxhunt_gpu::dlss::FSR, &why);
                }
            }
            // Apply explicit upscaler backend choice (auto = DLSS on NVIDIA, FSR on AMD).
            let upscaler_req = std::env::var("FOXHUNT_UPSCALER")
                .unwrap_or_else(|_| "auto".to_owned());
            let upscaler_ask = match upscaler_req.trim().to_ascii_lowercase().as_str() {
                "dlss" => Some(foxhunt_gpu::dlss::DLSS),
                "fsr" | "fsr3" | "fsr4" => Some(foxhunt_gpu::dlss::FSR),
                "own" | "taa2" | "taa" | "native" => Some(foxhunt_gpu::dlss::OWN),
                _ => None,
            };
            foxhunt_gpu::dlss::ask_upscaler(upscaler_ask);

            // Always prepare Frame Generation across DLSS-FG, AMD FSR 3.1 FG, and vendor-neutral MVFG.
            for fg_line in foxhunt_gpu::dlssfg::prepare() {
                log_msg(&format!("[GPU-BRIDGE] FrameGen: {fg_line}"));
            }
            let fg_backend_req = std::env::var("FOXHUNT_FG_BACKEND")
                .unwrap_or_else(|_| "auto".to_owned());
            let fg_backend_ask = match fg_backend_req.trim().to_ascii_lowercase().as_str() {
                "dlss" => Some(1),
                "fsr" => Some(2),
                "mvfg" => Some(3),
                _ => None,
            };
            foxhunt_gpu::dlssfg::ask_generator(fg_backend_ask);

            // Frame Generation is strictly OFF by default (raw native rendered FPS).
            // Opt-in only via explicit FOXHUNT_DLSS_FG=1..3 or the F10 Pause Menu.
            let fg_ask: u32 = std::env::var("FOXHUNT_DLSS_FG")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0);
            if fg_ask > 0 {
                let got = foxhunt_gpu::dlssfg::ask(fg_ask);
                log_msg(&format!(
                    "[GPU-BRIDGE] FrameGen opt-in enabled: backend={fg_backend_req} asked={fg_ask} active_generated={got} ({}x)",
                    got + 1
                ));
            } else {
                let _ = foxhunt_gpu::dlssfg::ask(0);
                log_msg("[GPU-BRIDGE] FrameGen: OFF (raw native rendered frames)");
            }
        }
        // DLSS Super Resolution scale (default 0.58 = Balanced for sharp high-FPS 1440p/1080p)
        // and subtle NIS sharpening (default 0.1).
        let dlss_scale: f64 = std::env::var("FOXHUNT_UPSCALER_SCALE")
            .ok()
            .and_then(|v| {
                let t = v.trim().to_ascii_lowercase();
                match t.as_str() {
                    "native" => Some(1.0),
                    "ultra quality" | "ultra_quality" => Some(0.77),
                    "quality" => Some(2.0 / 3.0),
                    "balanced" => Some(0.58),
                    "performance" => Some(0.5),
                    "ultra performance" | "ultra_performance" => Some(1.0 / 3.0),
                    _ => t.parse::<f64>().ok().filter(|s| (0.33..=1.0).contains(s)),
                }
            })
            .unwrap_or(0.58);
        foxhunt_gpu::dlss::ask_scale(dlss_scale);
        // Default subtle NIS HDR sharpening (0.20) for crisp DLSS 4 / DLAA visuals;
        // set FOXHUNT_SHARPENING=0.0 to disable or 0.1..1.0 to customize.
        let sharpen: f64 = std::env::var("FOXHUNT_SHARPENING")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|s| (0.0..=1.0).contains(s))
            .unwrap_or(0.20);
        foxhunt_gpu::sharpen::ask(sharpen);

        // Default Reflex to Off for maximum raw throughput (eliminates ~2 ms/frame update-thread
        // sleep and lets our triple-buffered swapchain + LATE_MOST=512 keep the RTX 5090 ~98% fed;
        // overridable via FOXHUNT_REFLEX=on|boost).
        let reflex_mode = match std::env::var("FOXHUNT_REFLEX")
            .unwrap_or_else(|_| "off".to_owned())
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "1" | "on" => foxhunt_gpu::reflex::Mode::On,
            "boost" => foxhunt_gpu::reflex::Mode::Boost,
            _ => foxhunt_gpu::reflex::Mode::Off,
        };
        foxhunt_gpu::reflex::set(reflex_mode);
        log_msg(&format!(
            "[GPU-BRIDGE] Upscaler scale={dlss_scale:.3}, sharpen={sharpen:.2}, Reflex={reflex_mode:?}"
        ));
        if width >= 640 && height >= 360 {
            foxhunt_gpu::set_present_size(width, height);
        }
        let disp_mode = match std::env::var("FOXHUNT_DISPLAY_MODE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "windowed" | "window" => foxhunt_gpu::DISPLAY_WINDOWED,
            "fullscreen" | "exclusive" => foxhunt_gpu::DISPLAY_FULLSCREEN,
            "borderless" | "borderless-fullscreen" | "borderless_fullscreen" => foxhunt_gpu::DISPLAY_BORDERLESS,
            _ => {
                if borderless != 0 {
                    foxhunt_gpu::DISPLAY_BORDERLESS
                } else {
                    foxhunt_gpu::DISPLAY_WINDOWED
                }
            }
        };
        foxhunt_gpu::set_display_mode(disp_mode);

        if vram_cap_bytes > 0 {
            foxhunt_gpu::cardmem::ask(Some(vram_cap_bytes));
        }
        if texture_drop > 0 {
            foxhunt_gpu::cardmem::ask_texture_drop(texture_drop);
        }

        if !shader_cache_dir.is_null() {
            // SAFETY: caller passes a valid NUL-terminated UTF-8 path string.
            if let Ok(s) = unsafe { CStr::from_ptr(shader_cache_dir) }.to_str() {
                if !s.is_empty() {
                    let dir = PathBuf::from(s);
                    let _ = std::fs::create_dir_all(&dir);
                    let pipe_dir = dir.with_file_name("pipelines");
                    let _ = std::fs::create_dir_all(&pipe_dir);
                    foxhunt_gpu::pipeline::use_pipeline_cache(pipe_dir);
                    foxhunt_gpu::shader_cache::use_shader_cache(dir);
                }
            }
        }

        if let (Some(a), Some(f)) = (xmem_alloc, xmem_free) {
            foxhunt_gpu::resource::use_allocator(a, f);
        }
        foxhunt_gpu::on_failure(on_host_gpu_failure);
        foxhunt_gpu::queue::on_present(on_host_present);
        log_msg("[GPU-BRIDGE] Native PC D3D12 + GFX10->DXIL SM 6.6 shader engine initialized");
    });
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_configure_virtual_memory(params: *const c_void) -> HRESULT {
    foxhunt_gpu::device::configure_virtual_memory(params.cast_mut().cast())
}

#[repr(C)]
struct WrappedDevice {
    vtable: *const [*const c_void; 160],
    object_tail: u64,
    null_constant_buffer: u64,
    out_of_line: [u32; 16],
}
const _: () = assert!(std::mem::size_of::<WrappedDevice>() == 0x58);
// SAFETY: static vtable pointer and immutable inline-disable flag matching foxhunt_gpu::device::Device.
unsafe impl Sync for WrappedDevice {}

static mut WRAPPED_VTABLE: [*const c_void; 160] = [std::ptr::null(); 160];
static mut WRAPPED_DEVICE: WrappedDevice = WrappedDevice {
    vtable: std::ptr::null(),
    object_tail: 0,
    null_constant_buffer: 0,
    out_of_line: [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
};
static WRAP_ONCE: OnceLock<()> = OnceLock::new();

extern "system" fn dev_page_pool_ok(_this: *const c_void) -> HRESULT {
    S_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_create_device(
    adapter: *const c_void,
    params: *const u32,
    iid: *const Iid,
    out: *mut *const Object,
) -> HRESULT {
    let hr = foxhunt_gpu::device::create(adapter, params, iid, out);
    if hr == S_OK && !out.is_null() {
        // SAFETY: `device::create` wrote a valid pointer to `foxhunt_gpu::device::DEVICE` (0x58 bytes).
        let raw = unsafe { *out };
        if !raw.is_null() {
            WRAP_ONCE.get_or_init(|| unsafe {
                let src_vt = *(raw as *const *const *const c_void);
                let dst = &raw mut WRAPPED_VTABLE;
                std::ptr::copy_nonoverlapping(src_vt, (*dst).as_mut_ptr(), 160);
                // Slot 74 (0x250) RegisterPagePoolX & Slot 75 (0x258) UnregisterPagePoolX -> S_OK
                (*dst)[74] = dev_page_pool_ok as *const c_void;
                (*dst)[75] = dev_page_pool_ok as *const c_void;
                // Copy exact 0x58-byte Device layout (including Object header + out_of_line at +0x18),
                // then point only the vtable slot at WRAPPED_VTABLE.
                let dst_dev = &raw mut WRAPPED_DEVICE;
                std::ptr::copy_nonoverlapping(raw.cast::<u8>(), dst_dev.cast::<u8>(), 0x58);
                (*dst_dev).vtable = dst.cast_const();
            });
            unsafe { *out = (&raw const WRAPPED_DEVICE).cast() };
        }
    }
    hr
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_serialize_root_signature(
    desc: *const foxhunt_gpu::root::Desc,
    version: u32,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    foxhunt_gpu::root::serialize(desc, version, blob, error)
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_serialize_versioned_root_signature(
    desc: *const foxhunt_gpu::root::VersionedDesc,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    foxhunt_gpu::root::serialize_versioned(desc, blob, error)
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_create_root_deserializer(
    data: *const c_void,
    size: usize,
    iid: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    foxhunt_gpu::root::create_deserializer(data.cast::<u8>(), size, iid, out)
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_notify_region_reserved(
    base: usize,
    len: usize,
    kind: u32,
    flags: u64,
    protect: u32,
    title_placed: u32,
) {
    foxhunt_gpu::regions::reserved(base, len, kind, flags, protect, title_placed != 0);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_notify_kernel_write_begin(at: usize, len: usize) {
    foxhunt_gpu::kernel_write_begins(at, len);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_notify_kernel_wrote(at: usize, len: usize) {
    foxhunt_gpu::kernel_wrote(at, len);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_mips_destination(at: usize, len: usize) -> *mut c_void {
    match foxhunt_gpu::mips::destination(at, len) {
        foxhunt_gpu::mips::Destination::Title => std::ptr::null_mut(),
        foxhunt_gpu::mips::Destination::Refused => 1usize as *mut c_void,
        dest @ foxhunt_gpu::mips::Destination::Buffer(_) => {
            Box::into_raw(Box::new(dest)).cast()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_mips_landed(token: *mut c_void, ok: u32) {
    let raw = token as usize;
    if raw <= 1 {
        return;
    }
    // SAFETY: produced by `ys_gpu_mips_destination` for `Destination::Buffer`.
    let dest = unsafe { Box::from_raw(token.cast::<foxhunt_gpu::mips::Destination>()) };
    foxhunt_gpu::mips::landed(*dest, ok != 0);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_notify_remapping_begin(at: usize, len: usize) -> *mut c_void {
    let guard: Box<dyn std::any::Any> = Box::new(foxhunt_gpu::title_memory_remapping(at, len));
    Box::into_raw(Box::new(guard)).cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_notify_remapping_end(guard: *mut c_void) {
    if !guard.is_null() {
        // SAFETY: produced by `ys_gpu_notify_remapping_begin`.
        drop(unsafe { Box::from_raw(guard.cast::<Box<dyn std::any::Any>>()) });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_notify_remapped(at: usize, len: usize) {
    foxhunt_gpu::title_memory_remapped(at, len);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_notify_view_mapped(base: usize, len: usize, section: usize, offset: u64) {
    foxhunt_gpu::title_memory_view(base, len, section, offset);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_notify_view_again(at: usize, len: usize) {
    foxhunt_gpu::title_memory_view_again(at, len);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_save_pipeline_cache() {
    foxhunt_gpu::pipeline::save_pipeline_cache();
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_feed_watchdog_at(addr: usize) {
    if addr != 0 {
        foxhunt_gpu::pipeline::feed_watchdog_at(addr);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_tablefill_filled(table: u64, layout: u64) {
    foxhunt_gpu::tablefill::filled(table, layout);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_tablefill_persistent(
    objects: usize,
    count: usize,
    made: usize,
    layout_at: usize,
    table_at: usize,
) {
    foxhunt_gpu::tablefill::persistent_tables(objects, count, made, layout_at, table_at);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_presented_frames() -> u64 {
    PRESENT_COUNT.load(Ordering::Relaxed)
}

#[repr(C)]
pub struct YsGpuPerfStats {
    pub frame_flips: u64,
    pub writeback_calls: u64,
    pub ingame_ticks: u64,
    pub wc_alloc_calls: u64,
    pub wc_free_calls: u64,
    pub stream_band_calls: u64,
    pub pager_allocs: u64,
    pub view_slot_frees: u64,
    pub pieces_created: u64,
    pub warps_triggered: u64,
    pub bvh_hooked: u32,
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_install_perf_hooks(
    image_base: usize,
    install_fn: Option<heap_events::InstallHookFn>,
    valloc_fn: Option<perf_hooks::VirtAllocFn>,
    ds_in_flight_fn: Option<perf_hooks::DsInFlightFn>,
    hook_import_fn: Option<perf_hooks::HookImportFn>,
) -> u32 {
    let Some(install_fn) = install_fn else {
        return 0;
    };
    perf_hooks::install_all(image_base, install_fn, valloc_fn, ds_in_flight_fn, hook_import_fn)
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_wcdemand_on_demand(kind: u32, flags: u64, protect: u32) -> i32 {
    i32::from(foxhunt_gpu::wcdemand::on_demand(kind, flags, protect))
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_wcdemand_reserved(base: usize, len: usize, protect: u32) {
    foxhunt_gpu::wcdemand::reserved(base, len, protect);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_perf_stats(out: *mut YsGpuPerfStats) {
    if let Some(dst) = unsafe { out.as_mut() } {
        *dst = YsGpuPerfStats {
            frame_flips: heap_events::flip_count(),
            writeback_calls: heap_events::writeback_count(),
            ingame_ticks: perf_hooks::ingame_ticks(),
            wc_alloc_calls: perf_hooks::wc_allocs(),
            wc_free_calls: perf_hooks::wc_frees(),
            stream_band_calls: perf_hooks::stream_band_calls(),
            pager_allocs: perf_hooks::pager_allocs(),
            view_slot_frees: perf_hooks::view_slot_frees(),
            pieces_created: pieces::pieces_created(),
            warps_triggered: perf_hooks::warps_triggered(),
            bvh_hooked: perf_hooks::bvh_hooked(),
        };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_decode_bcpack(
    bc_fmt: u8,
    src: *const u8,
    src_len: usize,
    dst: *mut u8,
    dst_len: usize,
) -> i32 {
    if src.is_null() || dst.is_null() || src_len == 0 || dst_len == 0 {
        return 0;
    }
    let tables = BCPACK_TABLES.get_or_init(|| Tables::builtin().ok());
    let Some(tables) = tables.as_ref() else {
        return 0;
    };
    // SAFETY: caller passes valid source and destination buffers.
    let (s, d) = unsafe { (std::slice::from_raw_parts(src, src_len), std::slice::from_raw_parts_mut(dst, dst_len)) };
    match bcpack::decode(bc_fmt, s, d, tables) {
        Ok(()) => 1,
        Err(_) => 0,
    }
}

/// High-speed AVX2 SIMD Zlib / raw-DEFLATE inflater backed by `zlib-rs` for
/// DirectStorage `.rpf` streaming reads (replaces the bit-by-bit scalar C++
/// Huffman loop with 30-50x faster native decompression on CCD1 workers).
#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_inflate_zlib(
    src: *const u8,
    src_len: usize,
    dst: *mut u8,
    dst_cap: usize,
    out_written: *mut usize,
) -> i32 {
    if src.is_null() || dst.is_null() || src_len < 2 || dst_cap == 0 {
        return 0;
    }
    // SAFETY: caller provides valid source and destination byte slices.
    let s = unsafe { std::slice::from_raw_parts(src, src_len) };
    let d = unsafe { std::slice::from_raw_parts_mut(dst, dst_cap) };

    // Strip RFC 1950 2-byte (+ optional 4-byte FDICT) header when present, matching
    // Xbox DirectStorage streams that may omit trailing Adler-32 checksums.
    let stripped = if (s[0] & 0x0F) == 8 && (((u32::from(s[0]) << 8) | u32::from(s[1])) % 31) == 0 {
        let hdr = if (s[1] & 0x20) != 0 { 6 } else { 2 };
        (s.len() > hdr).then(|| &s[hdr..])
    } else {
        None
    };

    thread_local! {
        static INFLATER: std::cell::RefCell<zlib_rs::Inflate> =
            std::cell::RefCell::new(zlib_rs::Inflate::new(false, 15));
    }

    INFLATER.with(|cell| {
        let mut inf = cell.borrow_mut();
        let mut try_inflate = |input: &[u8]| -> Option<usize> {
            inf.reset(false);
            match inf.decompress(input, d, zlib_rs::InflateFlush::Finish) {
                Ok(zlib_rs::Status::StreamEnd) => Some(inf.total_out() as usize),
                _ => None,
            }
        };
        let written = stripped.and_then(&mut try_inflate).or_else(|| try_inflate(s));
        if let Some(written) = written {
            if !out_written.is_null() {
                // SAFETY: caller provided valid out_written pointer.
                unsafe { *out_written = written };
            }
            1
        } else {
            0
        }
    })
}

// ===========================================================================
// Native Texture Layout Computer backed by `foxhunt_formats::texture`
// (Guarantees 100% swizzle/mip-tail consistency with `foxhunt-gpu`'s detiler)
// ===========================================================================
const E_FAIL_HR: HRESULT = 0x8000_4005_u32 as i32;
const SWIZZLED: u32 = 0x100;
const ROW_MAJOR: u32 = 1;
const ALLOW_RENDER_TARGET: u32 = 1;
const ALLOW_DEPTH_STENCIL: u32 = 2;
const TEXTURE_1D: u32 = 2;
const TEXTURE_3D: u32 = 4;
const MIPS: usize = 15;
const TILE: u64 = 64 << 10;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct XgResourceDesc {
    pub dimension: u32,
    pub alignment: u64,
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u16,
    pub mips: u16,
    pub format: u32,
    pub samples: u32,
    pub quality: u32,
    pub layout: u32,
    pub flags: u32,
}

fn xg_suggested(desc: &XgResourceDesc) -> Swizzle {
    if desc.dimension == TEXTURE_1D {
        Swizzle::LINEAR
    } else if desc.flags & ALLOW_DEPTH_STENCIL != 0 {
        Swizzle::SW_64KB_Z_X
    } else if desc.flags & ALLOW_RENDER_TARGET != 0 {
        Swizzle::SW_64KB_R_X
    } else {
        Swizzle::SW_4KB_S
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_xg_suggest_swizzle(
    desc: *const XgResourceDesc,
    _flags: u32,
    out: *mut u32,
) -> HRESULT {
    // SAFETY: caller passes optional pointers.
    match unsafe { (desc.as_ref(), out.as_mut()) } {
        (Some(d), Some(o)) => {
            *o = SWIZZLED | xg_suggested(d).0;
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

#[repr(C)]
struct XgComputer {
    vtable: &'static XgVtable,
    refs: AtomicU32,
    desc: XgResourceDesc,
    mips: u32,
    texture: Texture,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct XgMipOut {
    size: u64,
    offset: u64,
    slice_size: u64,
    pitch_texels: u32,
    pitch_bytes: u32,
    alignment: u32,
    padded: [u32; 3],
    elements: [u32; 2],
    texels: [u32; 2],
    depth_or_array: u32,
    samples: u32,
    swizzle: u32,
    bank_rotation: [u64; 2],
    slice_depth: u32,
    in_tail: u32,
    tail_position: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XgPlaneOut {
    usage: u32,
    size: u64,
    slice_size: u64,
    offset: u64,
    alignment: u64,
    element_bytes: u32,
    standard_mips: u32,
    tail_mips: u32,
    mips: [XgMipOut; MIPS],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XgLayoutOut {
    size: u64,
    alignment: u64,
    mips: u32,
    planes: u32,
    plane: [XgPlaneOut; 4],
    dimension: u32,
}

#[repr(C)]
struct XgPackedMips {
    standard: u8,
    packed: u8,
    tiles: u32,
    start: u32,
}

#[repr(C)]
struct XgSubresourceTiling {
    width: u32,
    height: u16,
    depth: u16,
    start: u32,
}

fn xg_tail_swizzle(swizzle: Swizzle) -> u32 {
    match swizzle.0 {
        2 | 6 | 10 | 18 | 22 | 26 => Swizzle::SW_256B_D.0,
        23 | 27 => 3,
        24 => swizzle.0,
        _ => Swizzle::SW_256B_S.0,
    }
}

fn xg_mip_out(desc: &XgResourceDesc, l: &Layout, i: usize) -> XgMipOut {
    let m = &l.mips[i];
    let bpe = u64::from(l.desc.element_bytes);
    let block = l.desc.block;
    let three_d = desc.dimension == TEXTURE_3D;
    let array = u32::from(desc.depth_or_array).max(1);
    let mut out = XgMipOut {
        pitch_texels: m.pitch * block,
        pitch_bytes: m.pitch * l.desc.element_bytes,
        padded: [m.pitch, m.rows, if three_d { m.depth_pitch } else { array }],
        elements: [m.width, m.height],
        texels: [((desc.width >> i) as u32).max(1), (desc.height >> i).max(1)],
        depth_or_array: if three_d { m.depth } else { array },
        samples: l.desc.samples,
        slice_depth: l.block[2],
        ..XgMipOut::default()
    };
    let slice = u64::from(m.pitch) * u64::from(m.rows) * bpe;
    let depth = u64::from(if three_d { m.depth_pitch } else { 1 });
    match m.tail {
        None => {
            out.offset = m.offset;
            out.slice_size = slice * u64::from(l.desc.samples);
            out.size = out.slice_size * depth;
            out.alignment = l.alignment as u32;
            out.swizzle = l.desc.swizzle.0;
        }
        Some(t) => {
            out.in_tail = 1;
            out.alignment = 256;
            out.swizzle = xg_tail_swizzle(l.desc.swizzle);
            if l.thick {
                out.slice_size = l.alignment / u64::from(l.block[2]);
                out.tail_position = t.x | (t.y << 11);
            } else {
                out.offset = u64::from(t.offset);
                out.slice_size = slice;
            }
            out.size = out.slice_size * depth;
        }
    }
    out
}

extern "system" fn xg_addref(this: *mut XgComputer) -> u32 {
    // SAFETY: valid computer object.
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

extern "system" fn xg_release(this: *mut XgComputer) -> u32 {
    // SAFETY: valid computer object.
    let left = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) - 1 };
    if left == 0 {
        // SAFETY: last reference dropped.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

extern "system" fn xg_layout(this: *mut XgComputer, out: *mut XgLayoutOut) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: valid computer & output struct.
    let c = unsafe { &*this };
    let out = unsafe {
        out.write_bytes(0, 1);
        &mut *out
    };
    out.size = c.texture.size;
    out.alignment = c.texture.alignment;
    out.mips = c.mips;
    out.planes = c.texture.planes.len() as u32;
    out.dimension = c.desc.dimension;
    let depth = c.desc.flags & ALLOW_DEPTH_STENCIL != 0 && (c.texture.planes.len() > 1 || c.mips == 1);
    for (plane, p) in out.plane.iter_mut().zip(&c.texture.planes) {
        let l = &p.layout;
        plane.usage = match (p.stencil, depth) {
            (true, _) => 8,
            (false, true) => 7,
            (false, false) => 1,
        };
        plane.size = l.size;
        plane.slice_size = l.slice_size;
        plane.offset = p.offset;
        plane.alignment = l.alignment;
        plane.element_bytes = l.desc.element_bytes;
        plane.standard_mips = l.first_tail_mip;
        plane.tail_mips = c.mips - l.first_tail_mip;
        for (i, mip) in plane.mips.iter_mut().take(l.mips.len()).enumerate() {
            *mip = xg_mip_out(&c.desc, l, i);
        }
    }
    S_OK
}

extern "system" fn xg_elem_offset(
    this: *mut XgComputer,
    plane: u32,
    mip: u32,
    x: u64,
    y: u32,
    z: u32,
    _sample: u32,
    bit: *mut u32,
) -> u64 {
    if !bit.is_null() {
        // SAFETY: optional output.
        unsafe { bit.write(0) };
    }
    // SAFETY: valid computer.
    let c = unsafe { &*this };
    let Some(p) = c.texture.planes.get(plane as usize) else { return 0; };
    let x = u32::try_from(x).unwrap_or(u32::MAX);
    p.layout.offset(mip, x, y, z).map_or(0, |at| p.offset + at)
}

extern "system" fn xg_copy_into(
    this: *mut XgComputer,
    tiled: *mut u8,
    plane: u32,
    subresource: u32,
    linear: *const u8,
    row: u32,
    depth: u32,
) -> HRESULT {
    if tiled.is_null() || linear.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: valid computer & buffers.
    let c = unsafe { &*this };
    let Some(p) = c.texture.planes.get(plane as usize) else { return E_INVALIDARG; };
    let l = &p.layout;
    let (mip, slice) = (subresource % c.mips, subresource / c.mips);
    let Some(m) = l.mips.get(mip as usize) else { return E_INVALIDARG; };
    let bytes = m.width as usize * l.desc.element_bytes as usize;
    let depths = l.subresource_depth(mip) as usize;
    let lin_len = (depths - 1) * depth as usize + (m.height as usize - 1) * row as usize + bytes;
    let (tiled_s, linear_s) = unsafe {
        (
            std::slice::from_raw_parts_mut(tiled.add(p.offset as usize), l.size as usize),
            std::slice::from_raw_parts(linear, lin_len),
        )
    };
    match l.tile(tiled_s, mip, slice, linear_s, row as usize, depth as usize) {
        Ok(()) => S_OK,
        Err(TexError::Unsupported) => E_NOTIMPL,
        Err(_) => E_INVALIDARG,
    }
}

extern "system" fn xg_copy_from(
    this: *mut XgComputer,
    linear: *mut u8,
    plane: u32,
    subresource: u32,
    _sample: u32,
    tiled: *const u8,
    row: u32,
    depth: u32,
) -> HRESULT {
    if tiled.is_null() || linear.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: valid computer & buffers.
    let c = unsafe { &*this };
    let Some(p) = c.texture.planes.get(plane as usize) else { return E_INVALIDARG; };
    let l = &p.layout;
    let (mip, slice) = (subresource % c.mips, subresource / c.mips);
    let Some(m) = l.mips.get(mip as usize) else { return E_INVALIDARG; };
    let bytes = m.width as usize * l.desc.element_bytes as usize;
    let depths = l.subresource_depth(mip) as usize;
    let lin_len = (depths - 1) * depth as usize + (m.height as usize - 1) * row as usize + bytes;
    let (tiled_s, linear_s) = unsafe {
        (
            std::slice::from_raw_parts(tiled.add(p.offset as usize), l.size as usize),
            std::slice::from_raw_parts_mut(linear, lin_len),
        )
    };
    match l.detile(tiled_s, mip, slice, linear_s, row as usize, depth as usize) {
        Ok(()) => S_OK,
        Err(TexError::Unsupported) => E_NOTIMPL,
        Err(_) => E_INVALIDARG,
    }
}

extern "system" fn xg_tiling(
    this: *mut XgComputer,
    tiles: *mut u32,
    packed: *mut XgPackedMips,
    shape: *mut [u32; 3],
    count: *mut u32,
    first: u32,
    out: *mut XgSubresourceTiling,
) -> HRESULT {
    // SAFETY: valid computer.
    let c = unsafe { &*this };
    let l = &c.texture.planes[0].layout;
    if l.alignment != TILE {
        return E_FAIL_HR;
    }
    if l.thick {
        return E_NOTIMPL;
    }
    let standard = l.first_tail_mip;
    let tail = standard < c.mips;
    let tail_tiles = match standard {
        0 => l.slice_size / TILE,
        s if s < c.mips => l.mips[s as usize - 1].offset / TILE,
        _ => 0,
    };
    let block = l.desc.block;
    unsafe {
        if let Some(t) = tiles.as_mut() {
            *t = (l.size / TILE) as u32;
        }
        if let Some(p) = packed.as_mut() {
            *p = XgPackedMips {
                standard: standard as u8,
                packed: (c.mips - standard) as u8,
                tiles: tail_tiles as u32,
                start: 0,
            };
        }
        if let Some(s) = shape.as_mut() {
            *s = [l.block[0] * block, l.block[1] * block, l.block[2]];
        }
        if let Some(n) = count.as_mut() {
            let slices = if tail { l.slices.min(2) } else { l.slices };
            let wanted = (standard * slices).saturating_sub(first).min(*n);
            for i in 0..wanted {
                let (slice, mip) = ((first + i) / standard, (first + i) % standard);
                let m = &l.mips[mip as usize];
                let entry = if tail && slice > 0 {
                    XgSubresourceTiling { width: 0, height: 0, depth: 0, start: 0 }
                } else {
                    XgSubresourceTiling {
                        width: m.pitch / l.block[0],
                        height: (m.rows / l.block[1]) as u16,
                        depth: 1,
                        start: ((u64::from(slice) * l.slice_size + m.offset) / TILE) as u32,
                    }
                };
                out.add(i as usize).write(entry);
            }
            *n = wanted;
        }
    }
    S_OK
}

extern "system" fn xg_unused(_: *mut XgComputer) -> HRESULT {
    E_NOTIMPL
}

#[repr(C)]
struct XgVtable([*const (); 13]);
// SAFETY: function pointers only.
unsafe impl Sync for XgVtable {}

static XG_VTABLE: XgVtable = XgVtable([
    xg_addref as *const (),
    xg_release as *const (),
    xg_layout as *const (),
    xg_unused as *const (),
    xg_unused as *const (),
    xg_unused as *const (),
    xg_elem_offset as *const (),
    xg_unused as *const (),
    xg_copy_into as *const (),
    xg_copy_from as *const (),
    xg_tiling as *const (),
    xg_unused as *const (),
    xg_unused as *const (),
]);

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_xg_create_texture_computer(
    desc: *const XgResourceDesc,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: caller passes pointers.
    let (Some(&desc), false) = (unsafe { desc.as_ref() }, out.is_null()) else {
        return E_INVALIDARG;
    };
    let dimension = match desc.dimension {
        TEXTURE_1D => Dimension::Tex1d,
        3 => Dimension::Tex2d,
        TEXTURE_3D => Dimension::Tex3d,
        _ => return E_INVALIDARG,
    };
    let swizzle = match desc.layout {
        0 => xg_suggested(&desc),
        ROW_MAJOR => Swizzle::LINEAR,
        l if l & !0xff == SWIZZLED => Swizzle(l & 0xff),
        _ => return E_INVALIDARG,
    };
    let Ok(width) = u32::try_from(desc.width) else { return E_INVALIDARG; };
    let Ok(texture) = Texture::new(&TextureDesc {
        dimension,
        width,
        height: desc.height,
        depth_or_array: u32::from(desc.depth_or_array),
        mips: u32::from(desc.mips),
        format: desc.format,
        samples: desc.samples.max(1),
        swizzle,
    }) else {
        return E_INVALIDARG;
    };
    let mips = texture.planes[0].layout.mips.len() as u32;
    if mips as usize > MIPS {
        return E_INVALIDARG;
    }
    let comp = Box::new(XgComputer {
        vtable: &XG_VTABLE,
        refs: AtomicU32::new(1),
        desc,
        mips,
        texture,
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(comp).cast()) };
    S_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_pause_menu_register(
    mouse_sens: Option<extern "C" fn(u32)>,
    flush_saves: Option<extern "C" fn() -> u32>,
) {
    pause_menu::register_callbacks(mouse_sens, flush_saves);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_pause_menu_poll(actions: u32) -> u32 {
    pause_menu::poll(actions)
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_rage_settings_on_apply(block: *mut c_void) {
    rage_settings::on_apply(block.cast::<u8>());
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_rage_settings_on_needs_update(manager: usize) {
    rage_settings::on_needs_update(manager);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_load_mods(game_base: usize) {
    mod_loader::load_all(game_base);
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_patch_console_insns(host_base: usize) -> u32 {
    // SAFETY: called once from DllMain before any title thread executes.
    match unsafe { foxhunt_loader::patch_mapped_module(host_base) } {
        Ok(n) => n as u32,
        Err(e) => {
            log_msg(&format!("[CPU-COMPAT] console_insn patch skipped: {e}"));
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ys_gpu_emulate_console_insn(exception_pointers: *mut c_void) -> i32 {
    // SAFETY: called from pc_vectored_exception_logger with Windows EXCEPTION_POINTERS*.
    i32::from(unsafe { foxhunt_loader::emulate_console_insn_exception(exception_pointers) })
}
