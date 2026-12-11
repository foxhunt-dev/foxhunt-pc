//! Yellowstone — Native wgpu Desktop Launcher & Runtime Control Center
//! Classic obsidian & sunset-copper industrial UI with full AMD Radeon + NVIDIA RTX support,
//! offline GFX10 -> DXIL SM 6.6 shader precompilation, and `--relaunch <pid>` save-and-restart.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod fox_logo;
mod hero_wgpu;
mod precompile;
mod saves;
mod theme;
mod updater;
mod views;

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{
    Align, Color32, CornerRadius, CursorIcon, FontId, Id, LayerId, Layout, Margin, Order, Pos2,
    Rect, ResizeDirection, RichText, Sense, Stroke, StrokeKind, ViewportCommand, vec2,
};
use foxhunt_gpu::nvprofile::{
    self, DEFAULT_EXE as NV_DEFAULT_EXE, InstallError as NvInstallError, NvProfileStatus,
    RECOMMENDED_MB as NV_RECOMMENDED_MB,
};
use foxhunt_gpu::precompile::GpuInfo;

use crate::config::{GpuPreset, LauncherConfig};
use crate::precompile::{Phase, PrecompileHandle};
use crate::views::Page;

const WINDOW_TITLE: &str = "Yellowstone — Native PC Runtime";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Other,
}

#[derive(Clone, Debug)]
pub enum PatchState {
    Idle,
    Running,
    Success(String),
    Failed(String),
}

#[derive(Clone, Debug)]
pub enum NvHeapState {
    Checking,
    NotNvidia,
    Active { mb: u32, profile: String },
    NeedsElevation,
    Warning(String),
}

fn runtime_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn detect_vendor_from_name(name: &str) -> GpuVendor {
    let lower = name.to_ascii_lowercase();
    if lower.contains("amd") || lower.contains("radeon") {
        GpuVendor::Amd
    } else if lower.contains("nvidia") || lower.contains("geforce") || lower.contains("rtx") || lower.contains("gtx") {
        GpuVendor::Nvidia
    } else {
        GpuVendor::Other
    }
}

/// Picks a VRAM-safe first-run preset for the user's detected GPU so 8–10 GB cards
/// (RTX 3070 / 3070 Ti / 4060 / RX 7600) never default to 1440p Series X Ultra.
fn recommended_preset_for_gpu(vendor: GpuVendor, name: &str, vram_mb: u64) -> GpuPreset {
    if vram_mb > 0 && vram_mb <= 10_752 {
        return GpuPreset::LowVram8Gb;
    }
    match vendor {
        GpuVendor::Amd => {
            if vram_mb > 0 && vram_mb <= 18_432 {
                GpuPreset::AmdRx7800
            } else {
                GpuPreset::AmdRx7900
            }
        }
        GpuVendor::Nvidia => {
            if vram_mb > 0 && vram_mb <= 14_336 {
                GpuPreset::HighFps
            } else if name.to_ascii_lowercase().contains("3090") {
                GpuPreset::Rtx3090
            } else {
                GpuPreset::Rtx5090
            }
        }
        GpuVendor::Other => GpuPreset::HighFps,
    }
}

#[cfg(test)]
mod preset_tests {
    use super::*;

    #[test]
    fn selects_vram_safe_preset_for_8gb_12gb_16gb_24gb_gpus() {
        assert_eq!(recommended_preset_for_gpu(GpuVendor::Nvidia, "NVIDIA GeForce RTX 3070 Ti", 8032), GpuPreset::LowVram8Gb);
        assert_eq!(recommended_preset_for_gpu(GpuVendor::Nvidia, "NVIDIA GeForce RTX 3080", 10078), GpuPreset::LowVram8Gb);
        assert_eq!(recommended_preset_for_gpu(GpuVendor::Amd, "AMD Radeon RX 7600", 8176), GpuPreset::LowVram8Gb);
        assert_eq!(recommended_preset_for_gpu(GpuVendor::Nvidia, "NVIDIA GeForce RTX 4070", 12012), GpuPreset::HighFps);
        assert_eq!(recommended_preset_for_gpu(GpuVendor::Amd, "AMD Radeon RX 9070 XT", 16304), GpuPreset::AmdRx7800);
        assert_eq!(recommended_preset_for_gpu(GpuVendor::Amd, "AMD Radeon RX 7900 XTX", 24560), GpuPreset::AmdRx7900);
        assert_eq!(recommended_preset_for_gpu(GpuVendor::Nvidia, "NVIDIA GeForce RTX 3090", 24576), GpuPreset::Rtx3090);
        assert_eq!(recommended_preset_for_gpu(GpuVendor::Nvidia, "NVIDIA GeForce RTX 5090", 32607), GpuPreset::Rtx5090);
    }
}

fn probe_and_auto_apply_nv_heap() -> NvHeapState {
    match nvprofile::query_status(NV_DEFAULT_EXE) {
        NvProfileStatus::NoNvidiaDriver => NvHeapState::NotNvidia,
        NvProfileStatus::Configured { profile_name, mb } if mb >= NV_RECOMMENDED_MB => {
            NvHeapState::Active {
                mb,
                profile: profile_name,
            }
        }
        NvProfileStatus::Configured { .. } | NvProfileStatus::Default512 { .. } => {
            match nvprofile::ensure_shader_heap(NV_DEFAULT_EXE, NV_RECOMMENDED_MB) {
                Ok(_) => match nvprofile::query_status(NV_DEFAULT_EXE) {
                    NvProfileStatus::Configured { profile_name, mb } => NvHeapState::Active {
                        mb,
                        profile: profile_name,
                    },
                    _ => NvHeapState::Active {
                        mb: NV_RECOMMENDED_MB,
                        profile: nvprofile::PROFILE_NAME.to_owned(),
                    },
                },
                Err(NvInstallError::NoNvidiaDriver) => NvHeapState::NotNvidia,
                Err(NvInstallError::NeedsElevation(_)) => NvHeapState::NeedsElevation,
                Err(NvInstallError::Other(e)) => NvHeapState::Warning(e),
            }
        }
        NvProfileStatus::Error(e) => NvHeapState::Warning(e),
    }
}

fn run_elevated_nv_profile_fix() -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let params: Vec<u16> = format!("--apply-nv-profile {NV_RECOMMENDED_MB}\0")
        .encode_utf16()
        .collect();
    let res = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            SW_HIDE,
        )
    } as isize;
    if res <= 32 {
        Err(format!("UAC elevation was cancelled or failed (code {res})."))
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn wait_for_pid_exit(pid: u32, timeout_ms: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

    if pid == 0 {
        return;
    }
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !h.is_null() {
            let _ = WaitForSingleObject(h, timeout_ms);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(windows)]
fn enforce_sharp_win32_window() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumThreadWindows(
            thread_id: u32,
            cb: unsafe extern "system" fn(isize, isize) -> i32,
            lparam: isize,
        ) -> i32;
    }
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attr: u32,
            pv_attr: *const std::ffi::c_void,
            cb_attr: u32,
        ) -> i32;
    }

    unsafe extern "system" fn on_hwnd(hwnd: isize, _lparam: isize) -> i32 {
        if hwnd != 0 {
            let corner_pref: u32 = 1; // DWMWCP_DONOTROUND -> razor-sharp 90 deg edges on Win11
            let border_color: u32 = 0x0036_2B28;
            unsafe {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    33,
                    (&raw const corner_pref).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    34,
                    (&raw const border_color).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
        }
        1
    }

    unsafe {
        let _ = EnumThreadWindows(GetCurrentThreadId(), on_hwnd, 0);
    }
}

pub struct YellowstoneApp {
    pub runtime_dir: PathBuf,
    pub cfg: LauncherConfig,
    pub page: Page,
    pub gpu_vendor: GpuVendor,
    pub gpu_info: Arc<Mutex<Option<Result<GpuInfo, String>>>>,
    pub nv_heap: Arc<Mutex<NvHeapState>>,
    pub patch_state: Arc<Mutex<PatchState>>,
    pub update_state: Arc<Mutex<updater::UpdateState>>,
    pub staged_launcher_exe: Arc<Mutex<Option<PathBuf>>>,
    pub local_save_summary: (usize, Vec<String>, u64),
    pub detected_saves: Vec<saves::DiscoveredSaveSource>,
    pub save_status: Option<(String, Color32)>,
    pub precompile: Option<Arc<PrecompileHandle>>,
    pub cached_shader_count: usize,
    pub last_cache_refresh: Instant,
    pub game_child: Option<Child>,
    pub log_tail: String,
    pub last_log_refresh: Instant,
    pub toast: Option<(String, Color32, Instant)>,
    pub started: Instant,
    pub target_format: wgpu::TextureFormat,
    pub adapter_info: String,
    sharp_corners_applied: bool,
    first_run_preset_pending: bool,
    screenshot_path: Option<String>,
    screenshot_frame: u32,
}

impl YellowstoneApp {
    fn new(cc: &eframe::CreationContext<'_>, runtime_dir: PathBuf) -> Self {
        theme::apply(&cc.egui_ctx);

        let (target_format, adapter_info, wgpu_vendor) = if let Some(rs) = cc.wgpu_render_state.as_ref() {
            let info = rs.adapter.get_info();
            let v = match info.vendor {
                0x1002 => GpuVendor::Amd,
                0x10de => GpuVendor::Nvidia,
                _ => detect_vendor_from_name(&info.name),
            };
            (rs.target_format, format!("{} ({:?})", info.name, info.backend), v)
        } else {
            (wgpu::TextureFormat::Bgra8UnormSrgb, "wgpu".into(), GpuVendor::Other)
        };

        let (mut cfg, loaded_from_disk) = LauncherConfig::load(&runtime_dir);
        if !loaded_from_disk {
            // Auto-pick the ideal first-run preset for the user's GPU vendor!
            if wgpu_vendor == GpuVendor::Amd {
                cfg.apply_preset(GpuPreset::AmdRx7900);
            } else if adapter_info.to_ascii_lowercase().contains("3090") {
                cfg.apply_preset(GpuPreset::Rtx3090);
            }
        }
        if cfg.game_dir.is_empty()
            && let Ok(env_dir) = std::env::var("YS_GAME_DIR")
            && Path::new(&env_dir).join("game_scarlett_master.exe").is_file()
        {
            cfg.game_dir = env_dir;
        }

        let shaders_dir = runtime_dir.join("pc_storage").join("shaders");
        let cached_shader_count = precompile::count_cached_files(&shaders_dir);

        let gpu_info = Arc::new(Mutex::new(None));
        let gpu_slot = Arc::clone(&gpu_info);
        let nv_heap = Arc::new(Mutex::new(if wgpu_vendor == GpuVendor::Amd {
            NvHeapState::NotNvidia
        } else {
            NvHeapState::Checking
        }));
        let nv_slot = Arc::clone(&nv_heap);
        std::thread::Builder::new()
            .name("yellowstone-gpu-probe".into())
            .spawn(move || {
                let res = foxhunt_gpu::precompile::probe_primary_gpu();
                let is_amd = res.as_ref().is_ok_and(|g| detect_vendor_from_name(&g.name) == GpuVendor::Amd);
                *gpu_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                let nv = if is_amd {
                    NvHeapState::NotNvidia
                } else {
                    probe_and_auto_apply_nv_heap()
                };
                *nv_slot.lock().unwrap_or_else(|e| e.into_inner()) = nv;
            })
            .ok();

        let local_save_summary = saves::local_saves_summary(&runtime_dir);
        let screenshot_path = std::env::var("YS_LAUNCHER_SCREENSHOT").ok();

        let mut app = Self {
            runtime_dir,
            cfg,
            page: Page::Overview,
            gpu_vendor: wgpu_vendor,
            gpu_info,
            nv_heap,
            patch_state: Arc::new(Mutex::new(PatchState::Idle)),
            update_state: Arc::new(Mutex::new(updater::UpdateState::Idle)),
            staged_launcher_exe: Arc::new(Mutex::new(None)),
            local_save_summary,
            detected_saves: Vec::new(),
            save_status: None,
            precompile: None,
            cached_shader_count,
            last_cache_refresh: Instant::now(),
            game_child: None,
            log_tail: String::new(),
            last_log_refresh: Instant::now() - Duration::from_secs(10),
            toast: None,
            started: Instant::now(),
            target_format,
            adapter_info,
            sharp_corners_applied: false,
            first_run_preset_pending: !loaded_from_disk,
            screenshot_path,
            screenshot_frame: 0,
        };
        app.refresh_log_tail();
        app
    }

    pub fn set_toast(&mut self, msg: impl Into<String>, color: Color32) {
        self.toast = Some((msg.into(), color, Instant::now()));
    }

    pub fn native_exe_path(&self) -> PathBuf {
        self.runtime_dir.join("game_pc_native.exe")
    }

    pub fn runtime_dll_path(&self) -> PathBuf {
        self.runtime_dir.join("yellowstone_pc.dll")
    }

    pub fn recomp_cli_path(&self) -> PathBuf {
        self.runtime_dir.join("yellowstone_recomp_cli.exe")
    }

    pub fn shaders_dir(&self) -> PathBuf {
        self.runtime_dir.join("pc_storage").join("shaders")
    }

    pub fn pipelines_dir(&self) -> PathBuf {
        self.runtime_dir.join("pc_storage").join("pipelines")
    }

    pub fn shader_replace_dir(&self) -> Option<PathBuf> {
        let p = self.runtime_dir.join("shader-replace");
        p.is_dir().then_some(p)
    }

    pub fn fsr_dir(&self) -> Option<PathBuf> {
        let p = self.runtime_dir.join("fsr");
        p.join("amd_fidelityfx_loader_dx12.dll").is_file().then_some(p)
    }

    pub fn gpu_short_display(&self) -> String {
        let g = self.gpu_info.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(Ok(info)) = g.as_ref() {
            let short = info
                .name
                .trim_start_matches("NVIDIA GeForce ")
                .trim_start_matches("AMD Radeon ");
            format!("{short} ({} GB)", (info.vram_mb + 512) / 1024)
        } else {
            self.adapter_info
                .split(" (")
                .next()
                .unwrap_or("DirectX 12 GPU")
                .trim_start_matches("NVIDIA GeForce ")
                .trim_start_matches("AMD Radeon ")
                .to_owned()
        }
    }

    pub fn is_game_running(&mut self) -> bool {
        if let Some(child) = self.game_child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    self.game_child = None;
                    false
                }
                Ok(None) => true,
            }
        } else {
            false
        }
    }

    pub fn trigger_nv_heap_elevation(&mut self) {
        match run_elevated_nv_profile_fix() {
            Ok(()) => {
                self.set_toast("Elevated NVIDIA 2048 MiB DRS fix applied — re-checking...", theme::STATUS_OK);
                let nv_slot = Arc::clone(&self.nv_heap);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1200));
                    let st = probe_and_auto_apply_nv_heap();
                    *nv_slot.lock().unwrap_or_else(|e| e.into_inner()) = st;
                });
            }
            Err(e) => self.set_toast(e, theme::STATUS_ERR),
        }
    }

    pub fn start_binary_setup(&mut self) {
        let Some(retail_exe) = self.cfg.retail_exe() else {
            self.set_toast("Select your retail game folder in Game Files first.", theme::STATUS_ERR);
            return;
        };
        let cli = self.recomp_cli_path();
        if !cli.is_file() {
            self.set_toast("yellowstone_recomp_cli.exe is missing next to the launcher.", theme::STATUS_ERR);
            return;
        }
        let out_exe = self.native_exe_path();
        let runtime_dir = self.runtime_dir.clone();
        let game_dir = retail_exe.parent().unwrap_or(Path::new(".")).to_path_buf();
        let state = Arc::clone(&self.patch_state);
        *state.lock().unwrap_or_else(|e| e.into_inner()) = PatchState::Running;

        std::thread::Builder::new()
            .name("yellowstone-recomp".into())
            .spawn(move || {
                let run_cli = |args: &[&std::ffi::OsStr]| -> Result<(), String> {
                    let output = Command::new(&cli)
                        .args(args)
                        .creation_flags(CREATE_NO_WINDOW)
                        .output()
                        .map_err(|e| format!("Could not run recomp CLI: {e}"))?;
                    if output.status.success() {
                        Ok(())
                    } else {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        let detail = if !stderr.trim().is_empty() {
                            stderr.trim().lines().last().unwrap_or("Rewrite failed").to_owned()
                        } else {
                            stdout.trim().lines().last().unwrap_or("Rewrite failed").to_owned()
                        };
                        Err(detail)
                    }
                };

                let res = (|| -> Result<String, String> {
                    run_cli(&[
                        std::ffi::OsStr::new("--port-pc"),
                        retail_exe.as_os_str(),
                        out_exe.as_os_str(),
                    ])?;
                    if !out_exe.is_file() {
                        return Err("game_pc_native.exe was not written.".to_owned());
                    }
                    let mut rebound = 0u32;
                    for dll in ["Bink2Scarlett.dll", "XboxBvhBuilder.dll"] {
                        let src_dll = game_dir.join(dll);
                        if src_dll.is_file() {
                            let dst_dll = runtime_dir.join(dll);
                            run_cli(&[
                                std::ffi::OsStr::new("--rebind-dll"),
                                src_dll.as_os_str(),
                                dst_dll.as_os_str(),
                            ])?;
                            rebound += 1;
                        }
                    }
                    Ok(format!(
                        "Native PC binary + {rebound} support DLLs built cleanly (retail folder untouched)!"
                    ))
                })();

                let next = match res {
                    Ok(msg) => PatchState::Success(msg),
                    Err(e) => PatchState::Failed(format!("Setup failed: {e}")),
                };
                *state.lock().unwrap_or_else(|e| e.into_inner()) = next;
            })
            .ok();
    }

    pub fn start_precompile(&mut self) {
        let Some(retail_exe) = self.cfg.retail_exe() else {
            self.set_toast("Select your retail game folder in Game Files first.", theme::STATUS_ERR);
            return;
        };
        let game_dir = retail_exe.parent().unwrap_or(Path::new(".")).to_path_buf();
        let cache_dir = self.shaders_dir();
        let _ = std::fs::create_dir_all(&cache_dir);
        let sr = self.shader_replace_dir();
        self.precompile = Some(precompile::start(game_dir, cache_dir, sr, None));
        self.set_toast("Precompiling retail GFX10 shaders to DXIL SM 6.6...", theme::ACCENT);
    }

    pub fn clear_shader_cache(&mut self) {
        match precompile::clear_cache(&self.shaders_dir(), &self.pipelines_dir()) {
            Ok(n) => {
                self.cached_shader_count = 0;
                self.set_toast(format!("Cleared {n} cached shader/pipeline files."), theme::STATUS_OK);
            }
            Err(e) => self.set_toast(e, theme::STATUS_ERR),
        }
    }

    pub fn launch_game(&mut self) {
        // Best-effort NVIDIA 2048 MiB DRS check before launch (no-op on AMD GPUs).
        if self.gpu_vendor == GpuVendor::Nvidia {
            let need_nv = {
                let g = self.nv_heap.lock().unwrap_or_else(|e| e.into_inner());
                !matches!(*g, NvHeapState::Active { .. } | NvHeapState::NotNvidia)
            };
            if need_nv {
                let refreshed = probe_and_auto_apply_nv_heap();
                *self.nv_heap.lock().unwrap_or_else(|e| e.into_inner()) = refreshed;
            }
        }

        match self.cfg.build_launch_command(&self.runtime_dir) {
            Ok(mut cmd) => match cmd.spawn() {
                Ok(child) => {
                    self.game_child = Some(child);
                    self.set_toast("Launching Yellowstone Native PC...", theme::STATUS_OK);
                }
                Err(e) => self.set_toast(format!("Failed to spawn game: {e}"), theme::STATUS_ERR),
            },
            Err(e) => self.set_toast(e, theme::STATUS_ERR),
        }
    }

    pub fn stop_game(&mut self) {
        if let Some(mut child) = self.game_child.take() {
            let _ = child.kill();
            let _ = child.wait();
            self.set_toast("Game process terminated.", theme::STATUS_WARN);
        }
    }

    pub fn export_diagnostic_logs(&mut self) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let storage_dir = self.runtime_dir.join("pc_storage");
        let _ = std::fs::create_dir_all(&storage_dir);
        let stage_dir = storage_dir.join(format!("_logs_stage_{ts}"));
        let zip_path = storage_dir.join(format!("yellowstone_logs_{ts}.zip"));
        let _ = std::fs::remove_dir_all(&stage_dir);
        if let Err(e) = std::fs::create_dir_all(&stage_dir) {
            self.set_toast(format!("Failed to stage logs: {e}"), theme::STATUS_ERR);
            return;
        }

        let mut copied = 0usize;
        let mut copy_if_exists = |src: PathBuf, dst_name: &str| {
            if src.is_file() && std::fs::copy(&src, stage_dir.join(dst_name)).is_ok() {
                copied += 1;
            }
        };

        copy_if_exists(storage_dir.join("gpu_trace.log"), "gpu_trace.log");
        if storage_dir.join("yellowstone_pc_boot.log").is_file() {
            copy_if_exists(storage_dir.join("yellowstone_pc_boot.log"), "yellowstone_pc_boot.log");
        } else {
            copy_if_exists(self.runtime_dir.join("yellowstone_pc_boot.log"), "yellowstone_pc_boot.log");
        }
        copy_if_exists(self.runtime_dir.join("yellowstone_launcher.json"), "yellowstone_launcher.json");
        copy_if_exists(self.runtime_dir.join("yellowstone_pc.ini"), "yellowstone_pc.ini");

        // Write a concise system & save-layout summary (zero personal data or save contents).
        let mut info = String::new();
        info.push_str(&format!("Yellowstone Launcher: {}\n", updater::APP_VERSION));
        info.push_str(&format!("Adapter: {}\n", self.adapter_info));
        {
            let g = self.gpu_info.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(Ok(gi)) = g.as_ref() {
                info.push_str(&format!(
                    "GPU Probe: {} | VRAM: {} MB | WaveMax: {} | ViewHeap: {}\n",
                    gi.name, gi.vram_mb, gi.wave_max, gi.view_heap_size
                ));
            }
        }
        info.push_str(&format!("Cached Shaders: {}\n", self.cached_shader_count));
        info.push_str("\nSaves Directory Layout (filenames & sizes only):\n");
        let saves_dir = storage_dir.join("saves");
        if let Ok(rd) = std::fs::read_dir(&saves_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let cname = entry.file_name().to_string_lossy().into_owned();
                    info.push_str(&format!("  [container] {cname}\n"));
                    if let Ok(brd) = std::fs::read_dir(&p) {
                        for b in brd.flatten() {
                            let sz = b.metadata().map(|m| m.len()).unwrap_or(0);
                            info.push_str(&format!("    - {} ({} bytes)\n", b.file_name().to_string_lossy(), sz));
                        }
                    }
                }
            }
        } else {
            info.push_str("  (no pc_storage\\saves folder)\n");
        }
        let _ = std::fs::write(stage_dir.join("system_info.txt"), info);

        let ps_stage = stage_dir.display().to_string().replace('\'', "''");
        let ps_zip = zip_path.display().to_string().replace('\'', "''");
        let status = Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!("Compress-Archive -Path '{ps_stage}\\*' -DestinationPath '{ps_zip}' -Force"),
            ])
            .status();
        let _ = std::fs::remove_dir_all(&stage_dir);

        match status {
            Ok(s) if s.success() && zip_path.is_file() => {
                let name = zip_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "yellowstone_logs.zip".to_owned());
                self.set_toast(
                    format!("Exported {copied} log/config files -> pc_storage\\{name}"),
                    theme::STATUS_OK,
                );
                let _ = Command::new("explorer.exe")
                    .arg(format!("/select,{}", zip_path.display()))
                    .spawn();
            }
            _ => {
                self.set_toast("Failed to create diagnostic log zip.".to_owned(), theme::STATUS_ERR);
            }
        }
    }

    pub fn check_for_updates(&mut self) {
        {
            let mut st = self.update_state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*st, updater::UpdateState::Checking | updater::UpdateState::Updating(_)) {
                return;
            }
            *st = updater::UpdateState::Checking;
        }
        let state = Arc::clone(&self.update_state);
        let prefer_3090 = self.runtime_dir.join("README_RTX3090.txt").is_file();
        std::thread::Builder::new()
            .name("yellowstone-update-check".into())
            .spawn(move || {
                let next = match updater::check_latest_release(prefer_3090) {
                    Ok(info) if info.is_newer => updater::UpdateState::Available(info),
                    Ok(info) => updater::UpdateState::UpToDate { latest_tag: info.tag },
                    Err(e) => updater::UpdateState::Failed(e),
                };
                *state.lock().unwrap_or_else(|e| e.into_inner()) = next;
            })
            .ok();
    }

    pub fn apply_available_update(&mut self, info: updater::ReleaseInfo) {
        if self.is_game_running() {
            self.set_toast(
                "Close the running game first before installing an update.",
                theme::STATUS_WARN,
            );
            return;
        }
        {
            let mut st = self.update_state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*st, updater::UpdateState::Updating(_)) {
                return;
            }
            *st = updater::UpdateState::Updating(format!("Preparing {}...", info.tag));
        }
        let state = Arc::clone(&self.update_state);
        let staged_slot = Arc::clone(&self.staged_launcher_exe);
        let rt = self.runtime_dir.clone();
        std::thread::Builder::new()
            .name("yellowstone-updater".into())
            .spawn(move || {
                let st_progress = Arc::clone(&state);
                let res = updater::download_and_apply_update(&rt, &info, |msg| {
                    *st_progress.lock().unwrap_or_else(|e| e.into_inner()) =
                        updater::UpdateState::Updating(msg.to_owned());
                });
                match res {
                    Ok(Some(staged_exe)) => {
                        *staged_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(staged_exe);
                        *state.lock().unwrap_or_else(|e| e.into_inner()) =
                            updater::UpdateState::ReadyToRestart(info.tag);
                    }
                    Ok(None) => {
                        *state.lock().unwrap_or_else(|e| e.into_inner()) =
                            updater::UpdateState::UpToDate { latest_tag: info.tag };
                    }
                    Err(e) => {
                        *state.lock().unwrap_or_else(|e| e.into_inner()) =
                            updater::UpdateState::Failed(e);
                    }
                }
            })
            .ok();
    }

    pub fn restart_into_updated_launcher(&mut self, ctx: &egui::Context) {
        let staged = self
            .staged_launcher_exe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(staged_exe) = staged {
            match updater::spawn_launcher_self_swap(&self.runtime_dir, &staged_exe) {
                Ok(()) => ctx.send_viewport_cmd(ViewportCommand::Close),
                Err(e) => self.set_toast(e, theme::STATUS_ERR),
            }
        }
    }

    pub fn refresh_saves(&mut self) {
        self.local_save_summary = saves::local_saves_summary(&self.runtime_dir);
    }

    pub fn scan_external_saves(&mut self) {
        self.detected_saves = saves::auto_detect_sources(&self.runtime_dir);
        let msg = if self.detected_saves.is_empty() {
            "No external Foxhunt/LARP/Yellowstone saves auto-detected — use IMPORT FROM FOLDER...".to_owned()
        } else {
            format!(
                "Found {} external save source(s) ready to migrate.",
                self.detected_saves.len()
            )
        };
        let col = if self.detected_saves.is_empty() {
            theme::TEXT_MUTED
        } else {
            theme::STATUS_OK
        };
        self.save_status = Some((msg, col));
    }

    pub fn migrate_saves_from(&mut self, source: &Path) {
        if self.is_game_running() {
            self.save_status = Some((
                "Close the running game first before migrating saves.".to_owned(),
                theme::STATUS_WARN,
            ));
            return;
        }
        match saves::migrate_from_folder(source, &self.runtime_dir) {
            Ok(rep) => {
                self.refresh_saves();
                let backup_note = if rep.backup_dir.is_some() {
                    " (previous saves backed up)"
                } else {
                    ""
                };
                let msg = format!(
                    "Migrated {} container(s) / {} file(s) ({:.1} KB) from {}{backup_note}.",
                    rep.containers_imported,
                    rep.blobs_imported,
                    rep.bytes_copied as f64 / 1024.0,
                    rep.format.label()
                );
                self.save_status = Some((msg.clone(), theme::STATUS_OK));
                self.set_toast(msg, theme::STATUS_OK);
            }
            Err(e) => {
                self.save_status = Some((e.clone(), theme::STATUS_ERR));
                self.set_toast(e, theme::STATUS_ERR);
            }
        }
    }

    pub fn backup_saves_now(&mut self) {
        match saves::backup_local_saves(&self.runtime_dir, "manual") {
            Ok(Some(dir)) => {
                let msg = format!("Saves backed up to {}", dir.display());
                self.save_status = Some((msg.clone(), theme::STATUS_OK));
                self.set_toast("Local saves backed up.", theme::STATUS_OK);
            }
            Ok(None) => {
                self.save_status = Some((
                    "No local saves in pc_storage\\saves to back up yet.".to_owned(),
                    theme::TEXT_MUTED,
                ));
            }
            Err(e) => {
                self.save_status = Some((e, theme::STATUS_ERR));
            }
        }
    }

    pub fn refresh_log_tail(&mut self) {
        let trace = self.runtime_dir.join("pc_storage").join("gpu_trace.log");
        let boot = self.runtime_dir.join("yellowstone_pc_boot.log");
        let chosen = if trace.is_file() { trace } else { boot };
        if let Ok(text) = std::fs::read_to_string(&chosen) {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(20);
            self.log_tail = lines[start..].join("\n");
        } else {
            self.log_tail = "No runtime logs yet. Click PLAY YELLOWSTONE to generate gpu_trace.log.".to_owned();
        }
        self.last_log_refresh = Instant::now();
    }
}

fn titlebar_button(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    is_close: bool,
    draw_glyph: impl FnOnce(&egui::Painter, Rect, Color32),
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let bg = if resp.is_pointer_button_down_on() {
        if is_close {
            Color32::from_rgb(0xa8, 0x2c, 0x22)
        } else {
            Color32::from_rgb(0x22, 0x24, 0x30)
        }
    } else if resp.hovered() {
        if is_close {
            Color32::from_rgb(0xc8, 0x38, 0x2b)
        } else {
            Color32::from_rgb(0x1b, 0x1d, 0x27)
        }
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, CornerRadius::ZERO, bg);
    }
    let fg = if resp.hovered() {
        if is_close {
            Color32::WHITE
        } else {
            theme::TEXT_PRIMARY
        }
    } else {
        theme::TEXT_MUTED
    };
    draw_glyph(ui.painter(), rect, fg);
    resp
}

fn handle_frameless_resize(ctx: &egui::Context) {
    if ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
        return;
    }
    let screen = ctx.screen_rect();
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    const EDGE: f32 = 6.0;
    let left = pos.x <= screen.left() + EDGE;
    let right = pos.x >= screen.right() - EDGE;
    let top = pos.y <= screen.top() + EDGE;
    let bottom = pos.y >= screen.bottom() - EDGE;

    let dir = match (left, right, top, bottom) {
        (true, false, true, false) => Some((ResizeDirection::NorthWest, CursorIcon::ResizeNwSe)),
        (false, true, true, false) => Some((ResizeDirection::NorthEast, CursorIcon::ResizeNeSw)),
        (true, false, false, true) => Some((ResizeDirection::SouthWest, CursorIcon::ResizeNeSw)),
        (false, true, false, true) => Some((ResizeDirection::SouthEast, CursorIcon::ResizeNwSe)),
        (true, false, false, false) => Some((ResizeDirection::West, CursorIcon::ResizeHorizontal)),
        (false, true, false, false) => Some((ResizeDirection::East, CursorIcon::ResizeHorizontal)),
        (false, false, true, false) => Some((ResizeDirection::North, CursorIcon::ResizeVertical)),
        (false, false, false, true) => Some((ResizeDirection::South, CursorIcon::ResizeVertical)),
        _ => None,
    };

    if let Some((resize_dir, cursor)) = dir {
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(ViewportCommand::BeginResize(resize_dir));
        }
    }
}

impl eframe::App for YellowstoneApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.sharp_corners_applied {
            #[cfg(windows)]
            enforce_sharp_win32_window();
            self.sharp_corners_applied = true;
        }
        if self.first_run_preset_pending {
            let probed = {
                let g = self.gpu_info.lock().unwrap_or_else(|e| e.into_inner());
                g.as_ref().map(|r| r.as_ref().ok().map(|info| (info.name.clone(), info.vram_mb)))
            };
            if let Some(maybe_gpu) = probed {
                self.first_run_preset_pending = false;
                if let Some((name, vram_mb)) = maybe_gpu
                    && vram_mb > 0
                {
                    let vendor = detect_vendor_from_name(&name);
                    let recommended = recommended_preset_for_gpu(vendor, &name, vram_mb);
                    if self.cfg.preset != recommended && self.cfg.preset != GpuPreset::Custom {
                        self.cfg.apply_preset(recommended);
                    }
                }
            }
        }
        handle_frameless_resize(ctx);

        let elapsed = self.started.elapsed().as_secs_f32();

        // Refresh disk shader count periodically (and live while precompiling)
        let precompile_active = self.precompile.as_ref().is_some_and(|h| h.is_running());
        if self.last_cache_refresh.elapsed() >= Duration::from_secs(if precompile_active { 1 } else { 4 }) {
            self.cached_shader_count = precompile::count_cached_files(&self.shaders_dir());
            self.last_cache_refresh = Instant::now();
        }
        if self.is_game_running() && self.last_log_refresh.elapsed() >= Duration::from_secs(2) {
            self.refresh_log_tail();
        }

        // Keep animated wgpu hero & active jobs smooth
        if self.page == Page::Overview
            || precompile_active
            || self.is_game_running()
            || self.screenshot_path.is_some()
        {
            ctx.request_repaint();
        }

        // Optional automated verification screenshot capture
        if self.screenshot_path.is_some() {
            self.screenshot_frame += 1;
            if self.screenshot_frame == 12 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            }
            let mut captured = false;
            ctx.input(|i| {
                for ev in &i.events {
                    if let egui::Event::Screenshot { image, .. } = ev
                        && let Some(path) = self.screenshot_path.take()
                    {
                        let _ = save_rgba_bmp(&path, image.size[0], image.size[1], image.as_raw());
                        captured = true;
                    }
                }
            });
            if captured {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        // Sharp Frameless Titlebar Chrome
        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        egui::TopBottomPanel::top("ys_header")
            .exact_height(48.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_CHROME)
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(Margin {
                        left: 18,
                        right: 0,
                        top: 0,
                        bottom: 0,
                    })
                    .stroke(Stroke::new(1.0, theme::BORDER_CHROME)),
            )
            .show(ctx, |ui| {
                let header_rect = ui.max_rect();
                let controls_w = 44.0 * 3.0;
                let drag_rect = Rect::from_min_max(
                    header_rect.min,
                    Pos2::new((header_rect.max.x - controls_w).max(header_rect.min.x), header_rect.max.y),
                );
                let drag_resp = ui.interact(drag_rect, Id::new("ys_titlebar_drag"), Sense::click_and_drag());
                if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }
                if drag_resp.double_clicked() {
                    ctx.send_viewport_cmd(ViewportCommand::Maximized(!is_maximized));
                }

                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    fox_logo::widget(ui, 24.0, false);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Y E L L O W S T O N E")
                            .font(FontId::proportional(14.5))
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    ui.label(theme::small_mono("NATIVE PC RUNTIME", theme::TEXT_MUTED));

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        let btn_size = vec2(44.0, 48.0);

                        if titlebar_button(ui, btn_size, true, |p, r, c| {
                            let d = 4.5;
                            let ctr = r.center();
                            let s = Stroke::new(1.25, c);
                            p.line_segment([Pos2::new(ctr.x - d, ctr.y - d), Pos2::new(ctr.x + d, ctr.y + d)], s);
                            p.line_segment([Pos2::new(ctr.x + d, ctr.y - d), Pos2::new(ctr.x - d, ctr.y + d)], s);
                        })
                        .clicked()
                        {
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }

                        if titlebar_button(ui, btn_size, false, |p, r, c| {
                            let ctr = r.center();
                            let s = Stroke::new(1.15, c);
                            if is_maximized {
                                let front = Rect::from_center_size(Pos2::new(ctr.x - 1.5, ctr.y + 1.5), vec2(8.0, 8.0));
                                let back = Rect::from_center_size(Pos2::new(ctr.x + 1.5, ctr.y - 1.5), vec2(8.0, 8.0));
                                p.rect_stroke(back, CornerRadius::ZERO, s, StrokeKind::Inside);
                                p.rect_filled(front, CornerRadius::ZERO, theme::BG_CHROME);
                                p.rect_stroke(front, CornerRadius::ZERO, s, StrokeKind::Inside);
                            } else {
                                let sq = Rect::from_center_size(ctr, vec2(9.0, 9.0));
                                p.rect_stroke(sq, CornerRadius::ZERO, s, StrokeKind::Inside);
                            }
                        })
                        .clicked()
                        {
                            ctx.send_viewport_cmd(ViewportCommand::Maximized(!is_maximized));
                        }

                        if titlebar_button(ui, btn_size, false, |p, r, c| {
                            let ctr = r.center();
                            p.line_segment(
                                [Pos2::new(ctr.x - 5.0, ctr.y), Pos2::new(ctr.x + 5.0, ctr.y)],
                                Stroke::new(1.25, c),
                            );
                        })
                        .clicked()
                        {
                            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                        }

                        let (sep_rect, _) = ui.allocate_exact_size(vec2(1.0, 20.0), Sense::hover());
                        ui.painter().line_segment(
                            [sep_rect.center_top(), sep_rect.center_bottom()],
                            Stroke::new(1.0, theme::BORDER_CHROME),
                        );
                        ui.add_space(14.0);
                        let badge = match self.gpu_vendor {
                            GpuVendor::Amd => "AMD RADEON · WGPU",
                            GpuVendor::Nvidia => "NVIDIA RTX · WGPU",
                            GpuVendor::Other => "DIRECTX 12 · WGPU",
                        };
                        ui.label(theme::small_mono(badge, theme::TEXT_MUTED));
                    });
                });
            });

        // Bottom Footer Chrome
        egui::TopBottomPanel::bottom("ys_footer")
            .exact_height(38.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_CHROME)
                    .inner_margin(Margin::symmetric(22, 0))
                    .stroke(Stroke::new(1.0, theme::BORDER_CHROME)),
            )
            .show(ctx, |ui| {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.label(theme::small_mono("● YELLOWSTONE NATIVE PC", theme::ACCENT));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(theme::small_mono(
                            format!("{} · {}", updater::APP_VERSION, self.adapter_info),
                            theme::TEXT_FOOTER,
                        ));
                    });
                });
            });

        // Left Navigation Rail (190px)
        let running = self.is_game_running();
        let ready = self.cfg.retail_exe().is_some()
            && self.native_exe_path().is_file()
            && self.runtime_dll_path().is_file();

        egui::SidePanel::left("ys_sidebar")
            .exact_width(190.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_CHROME)
                    .stroke(Stroke::new(1.0, theme::BORDER_CHROME))
                    .inner_margin(Margin::symmetric(0, 18)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(20.0);
                    ui.label(theme::small_mono("LIBRARY", theme::TEXT_MUTED));
                });
                ui.add_space(8.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                for p in Page::ALL {
                    if views::nav_button(ui, p.title(), self.page == p).clicked() {
                        self.page = p;
                    }
                }

                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add_space(20.0);
                        ui.vertical(|ui| {
                            let (status_txt, status_col) = if running {
                                ("● Session active", theme::ACCENT)
                            } else if ready {
                                ("● Runtime ready", theme::STATUS_OK)
                            } else {
                                ("● Setup required", theme::STATUS_WARN)
                            };
                            ui.label(theme::small_mono(status_txt, status_col));
                            ui.label(theme::small_mono("Portable installation", theme::TEXT_MUTED));
                        });
                    });
                });
            });

        // Main Content Panel
        let mut goto_page: Option<Page> = None;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_ROOT)
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(Margin::same(24)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| match self.page {
                    Page::Overview => views::render_overview(ui, self, elapsed, self.target_format, &mut goto_page),
                    Page::Graphics => views::render_graphics(ui, self),
                    Page::Controls => views::render_controls(ui, self),
                    Page::ShaderCache => views::render_shader_cache(ui, self),
                    Page::GameFiles => views::render_game_files(ui, self),
                    Page::About => views::render_about(ui, self),
                });
            });

        if let Some(p) = goto_page {
            self.page = p;
        }

        // Crisp 1px razor-sharp 90 deg outer window border
        let fg = ctx.layer_painter(LayerId::new(Order::Foreground, Id::new("ys_outer_border")));
        fg.rect_stroke(
            ctx.screen_rect(),
            CornerRadius::ZERO,
            Stroke::new(1.0, Color32::from_rgb(0x28, 0x2b, 0x36)),
            StrokeKind::Inside,
        );
    }
}

fn save_rgba_bmp(path: &str, width: usize, height: usize, rgba: &[u8]) -> std::io::Result<()> {
    let row_bytes = width * 4;
    let pixel_size = row_bytes * height;
    let file_size = 54 + pixel_size;
    let mut buf = Vec::with_capacity(file_size);
    buf.extend_from_slice(b"BM");
    buf.extend_from_slice(&(file_size as u32).to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&54u32.to_le_bytes());
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&(width as i32).to_le_bytes());
    buf.extend_from_slice(&(-(height as i32)).to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&32u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&(pixel_size as u32).to_le_bytes());
    buf.extend_from_slice(&2835u32.to_le_bytes());
    buf.extend_from_slice(&2835u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    for px in rgba.chunks_exact(4) {
        buf.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
    }
    std::fs::write(path, buf)
}

fn run_cli_if_requested(rt: &Path) -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();

    // Automatic Save & Restart helper invoked by the in-game F10 Pause Menu:
    //   YellowstoneLauncher.exe --relaunch <game_pid>
    if let Some(pos) = args.iter().position(|a| a == "--relaunch") {
        let old_pid = args.get(pos + 1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        #[cfg(windows)]
        wait_for_pid_exit(old_pid, 10_000);
        // Brief grace delay so D3D12/file handles fully release before relaunching.
        std::thread::sleep(Duration::from_millis(400));

        let (mut cfg, _) = LauncherConfig::load(rt);
        if cfg.game_dir.is_empty()
            && let Ok(env_dir) = std::env::var("YS_GAME_DIR")
            && Path::new(&env_dir).join("game_scarlett_master.exe").is_file()
        {
            cfg.game_dir = env_dir;
        }
        match cfg.build_launch_command(rt) {
            Ok(mut cmd) => match cmd.spawn() {
                Ok(_) => return Some(0),
                Err(e) => {
                    eprintln!("Relaunch spawn error: {e}");
                    return Some(1);
                }
            },
            Err(e) => {
                eprintln!("Relaunch config error: {e}");
                return Some(1);
            }
        }
    }

    if args.iter().any(|a| a == "--check-nv-profile") {
        match nvprofile::query_status(NV_DEFAULT_EXE) {
            NvProfileStatus::NoNvidiaDriver => println!("NVIDIA DRS: No NVIDIA driver present (AMD/Intel GPU)"),
            NvProfileStatus::Configured { profile_name, mb } => {
                println!("NVIDIA DRS: Configured profile=\"{profile_name}\" heap={mb} MiB");
            }
            NvProfileStatus::Default512 { existing_profile } => {
                println!("NVIDIA DRS: Default 512 MiB (profile={existing_profile:?})");
            }
            NvProfileStatus::Error(e) => {
                eprintln!("NVIDIA DRS query error: {e}");
                return Some(1);
            }
        }
        return Some(0);
    }

    if let Some(pos) = args.iter().position(|a| a == "--apply-nv-profile") {
        let mb = args
            .get(pos + 1)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(NV_RECOMMENDED_MB);
        match nvprofile::ensure_shader_heap(NV_DEFAULT_EXE, mb) {
            Ok(msg) => {
                println!("NVIDIA DRS OK: {msg}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("NVIDIA DRS error: {e}");
                return Some(1);
            }
        }
    }

    if args.iter().any(|a| a == "--remove-nv-profile") {
        match nvprofile::remove_profile() {
            Ok(msg) => {
                println!("NVIDIA DRS OK: {msg}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("NVIDIA DRS error: {e}");
                return Some(1);
            }
        }
    }

    if args.iter().any(|a| a == "--probe-gpu") {
        match foxhunt_gpu::precompile::probe_primary_gpu() {
            Ok(info) => {
                println!(
                    "GPU: {} | VRAM: {} MB | WaveMax: {} | ViewHeap: {}",
                    info.name, info.vram_mb, info.wave_max, info.view_heap_size
                );
                return Some(0);
            }
            Err(e) => {
                eprintln!("GPU probe error: {e}");
                return Some(1);
            }
        }
    }

    if let Some(pos) = args.iter().position(|a| a == "--inspect-shaders") {
        let game_dir = PathBuf::from(args.get(pos + 1).map(String::as_str).unwrap_or(""));
        let out_dir = PathBuf::from(args.get(pos + 2).map(String::as_str).unwrap_or("."));
        let mut targets: Vec<String> = args[pos + 3..].iter().map(|s| s.to_ascii_lowercase()).collect();
        let force_wave64 = targets.iter().any(|t| t == "--wave64");
        targets.retain(|t| t != "--wave64");
        let _ = std::fs::create_dir_all(&out_dir);
        let _ = foxhunt_gpu::precompile::init(&rt.join("pc_storage").join("shaders"), None);
        if force_wave64 {
            foxhunt_shader::emit::set_host_max_wave(64);
            println!("AUDIT_MODE wave=64 (AMD RDNA2/3/4)");
        }
        let shaders_rpf = game_dir.join("shaders.rpf");
        match std::fs::read(&shaders_rpf) {
            Ok(data) => {
                let mut found = 0usize;
                for rec in foxhunt_game::sgd5::records(&data) {
                    let Some(bytes) = rec.unpack() else { continue };
                    let hash = blake3::hash(&bytes).to_hex();
                    let short = &hash[..16];
                    if targets.iter().any(|t| short.starts_with(t.as_str())) {
                        found += 1;
                        let name = rec.name.unwrap_or("<unnamed>");
                        let trans = foxhunt_shader::emit::translate(&bytes);
                        println!("FOUND hash={short} name={name} kind=0x{:02x} container={}B", rec.kind, bytes.len());
                        match trans {
                            Ok(hs) => {
                                println!("  translated: dxil={}B", hs.dxil.len());
                                let _ = std::fs::write(out_dir.join(format!("{short}.dxil")), &hs.dxil);
                            }
                            Err(e) => println!("  translate_err: {e}"),
                        }
                        let _ = std::fs::write(out_dir.join(format!("{short}.dxbc")), &bytes);
                    }
                }
                println!("INSPECT_DONE found={found}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("Failed to read {}: {e}", shaders_rpf.display());
                return Some(1);
            }
        }
    }

    if let Some(pos) = args.iter().position(|a| a == "--precompile") {
        let game_dir = PathBuf::from(args.get(pos + 1).map(String::as_str).unwrap_or(""));
        let cache_dir = args
            .iter()
            .position(|a| a == "--cache-dir")
            .and_then(|p| args.get(p + 1))
            .map(PathBuf::from)
            .unwrap_or_else(|| rt.join("pc_storage").join("shaders"));
        let limit = args
            .iter()
            .position(|a| a == "--limit")
            .and_then(|p| args.get(p + 1))
            .and_then(|v| v.parse::<usize>().ok());
        let sr = rt.join("shader-replace");
        let handle = precompile::start(game_dir, cache_dir, sr.is_dir().then_some(sr), limit);
        while handle.is_running() {
            std::thread::sleep(Duration::from_millis(100));
        }
        let snap = handle.snapshot();
        println!(
            "Precompile {:?}: compiled={} cached={} skipped={} files={}/{} elapsed={:.1}s | {}",
            snap.phase,
            snap.compiled,
            snap.cached,
            snap.skipped,
            snap.files_done,
            snap.files_total,
            snap.elapsed_secs,
            snap.status_line
        );
        return Some(if snap.phase == Phase::Done { 0 } else { 1 });
    }

    None
}

fn main() -> eframe::Result<()> {
    let rt = runtime_dir();
    if let Some(code) = run_cli_if_requested(&rt) {
        std::process::exit(code);
    }

    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_title(WINDOW_TITLE)
            .with_decorations(false)
            .with_icon(fox_logo::window_icon())
            .with_inner_size([1140.0, 740.0])
            .with_min_inner_size([820.0, 580.0]),
        wgpu_options: egui_wgpu::WgpuConfiguration {
            present_mode: wgpu::PresentMode::AutoVsync,
            ..Default::default()
        },
        ..Default::default()
    };

    eframe::run_native(
        WINDOW_TITLE,
        options,
        Box::new(move |cc| Ok(Box::new(YellowstoneApp::new(cc, rt)))),
    )
}
