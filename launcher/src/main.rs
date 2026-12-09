#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod precompile;

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, FontId, RichText, Stroke, Vec2};
use foxhunt_gpu::nvprofile::{
    self, DEFAULT_EXE as NV_DEFAULT_EXE, InstallError as NvInstallError, NvProfileStatus,
    RECOMMENDED_MB as NV_RECOMMENDED_MB,
};
use foxhunt_gpu::precompile::GpuInfo;

use crate::config::{
    ConsoleMode, DisplayMode, DlssPreset, GpuPreset, GraphicsProfile, LauncherConfig, PromptStyle,
    UpscalerMode,
};
use crate::precompile::{Phase, PrecompileHandle};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// Yellowstone palette: deep obsidian slate + warm gold + emerald action.
const BG_WINDOW: Color32 = Color32::from_rgb(13, 17, 23);
const BG_CARD: Color32 = Color32::from_rgb(22, 27, 36);
const BG_CARD_ALT: Color32 = Color32::from_rgb(28, 35, 47);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(45, 55, 72);
const ACCENT_GOLD: Color32 = Color32::from_rgb(234, 179, 64);
const ACCENT_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);
const ACCENT_BLUE: Color32 = Color32::from_rgb(96, 165, 250);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 249);
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);

const RESOLUTIONS: &[(u32, u32, &str)] = &[
    (1920, 1080, "1920 x 1080 (1080p)"),
    (2560, 1440, "2560 x 1440 (1440p)"),
    (3440, 1440, "3440 x 1440 (Ultrawide)"),
    (3840, 2160, "3840 x 2160 (4K UHD)"),
];

const FPS_CAPS: &[u32] = &[60, 90, 120, 144, 165, 240];

#[derive(Clone, Debug)]
enum PatchState {
    Idle,
    Running,
    Success(String),
    Failed(String),
}

#[derive(Clone, Debug)]
enum NvHeapState {
    Checking,
    NotNvidia,
    Active { mb: u32, profile: String },
    NeedsElevation,
    Warning(String),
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

struct YellowstoneApp {
    runtime_dir: PathBuf,
    cfg: LauncherConfig,
    gpu_info: Arc<Mutex<Option<Result<GpuInfo, String>>>>,
    nv_heap: Arc<Mutex<NvHeapState>>,
    patch_state: Arc<Mutex<PatchState>>,
    precompile: Option<Arc<PrecompileHandle>>,
    cached_shader_count: usize,
    last_cache_refresh: Instant,
    game_child: Option<Child>,
    show_advanced: bool,
    show_logs: bool,
    log_tail: String,
    last_log_refresh: Instant,
    toast: Option<(String, Color32, Instant)>,
}

impl YellowstoneApp {
    fn new(runtime_dir: PathBuf) -> Self {
        let cfg = LauncherConfig::load(&runtime_dir);
        let shaders_dir = runtime_dir.join("pc_storage").join("shaders");
        let cached_shader_count = precompile::count_cached_files(&shaders_dir);
        let show_advanced = cfg.preset == GpuPreset::Custom;

        let gpu_info = Arc::new(Mutex::new(None));
        let gpu_slot = Arc::clone(&gpu_info);
        let nv_heap = Arc::new(Mutex::new(NvHeapState::Checking));
        let nv_slot = Arc::clone(&nv_heap);
        std::thread::Builder::new()
            .name("yellowstone-gpu-probe".into())
            .spawn(move || {
                let res = foxhunt_gpu::precompile::probe_primary_gpu();
                *gpu_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                let nv = probe_and_auto_apply_nv_heap();
                *nv_slot.lock().unwrap_or_else(|e| e.into_inner()) = nv;
            })
            .ok();

        Self {
            runtime_dir,
            cfg,
            gpu_info,
            nv_heap,
            patch_state: Arc::new(Mutex::new(PatchState::Idle)),
            precompile: None,
            cached_shader_count,
            last_cache_refresh: Instant::now(),
            game_child: None,
            show_advanced,
            show_logs: false,
            log_tail: String::new(),
            last_log_refresh: Instant::now() - Duration::from_secs(10),
            toast: None,
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>, color: Color32) {
        self.toast = Some((msg.into(), color, Instant::now()));
    }

    fn native_exe_path(&self) -> PathBuf {
        self.runtime_dir.join("game_pc_native.exe")
    }

    fn runtime_dll_path(&self) -> PathBuf {
        self.runtime_dir.join("yellowstone_pc.dll")
    }

    fn recomp_cli_path(&self) -> PathBuf {
        self.runtime_dir.join("yellowstone_recomp_cli.exe")
    }

    fn shaders_dir(&self) -> PathBuf {
        self.runtime_dir.join("pc_storage").join("shaders")
    }

    fn pipelines_dir(&self) -> PathBuf {
        self.runtime_dir.join("pc_storage").join("pipelines")
    }

    fn shader_replace_dir(&self) -> Option<PathBuf> {
        let p = self.runtime_dir.join("shader-replace");
        p.is_dir().then_some(p)
    }

    fn dlss_dir(&self) -> Option<PathBuf> {
        let p = self.runtime_dir.join("dlss");
        p.is_dir().then_some(p)
    }

    fn is_game_running(&mut self) -> bool {
        if let Some(child) = self.game_child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) => {
                    self.game_child = None;
                    false
                }
                Ok(None) => true,
                Err(_) => {
                    self.game_child = None;
                    false
                }
            }
        } else {
            false
        }
    }

    fn start_binary_setup(&mut self) {
        let Some(retail_exe) = self.cfg.retail_exe() else {
            self.set_toast("Select your retail game folder first.", ACCENT_RED);
            return;
        };
        let cli = self.recomp_cli_path();
        if !cli.is_file() {
            self.set_toast("yellowstone_recomp_cli.exe is missing from this folder.", ACCENT_RED);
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

    fn launch_game(&mut self) {
        let Some(retail_exe) = self.cfg.retail_exe() else {
            self.set_toast("Please select your retail game folder in Step 2.", ACCENT_RED);
            return;
        };
        let game_dir = retail_exe.parent().unwrap_or(Path::new(".")).to_path_buf();
        let native_exe = self.native_exe_path();
        if !native_exe.is_file() {
            self.set_toast("Click 'Build Native PC Binary' in Step 2 first.", ACCENT_GOLD);
            return;
        }
        if !self.runtime_dll_path().is_file() {
            self.set_toast("yellowstone_pc.dll was not found next to the launcher.", ACCENT_RED);
            return;
        }
        if let Err(e) = self.cfg.save(&self.runtime_dir) {
            self.set_toast(e, ACCENT_RED);
            return;
        }
        if let Err(e) = self.cfg.write_ini(&self.runtime_dir) {
            self.set_toast(e, ACCENT_RED);
            return;
        }

        let storage_dir = self.runtime_dir.join("pc_storage");
        let _ = std::fs::create_dir_all(&storage_dir);

        // Best-effort ensure NVIDIA's 2048 MiB DRS shader heap is saved before spawning the game.
        let need_nv_retry = {
            let g = self.nv_heap.lock().unwrap_or_else(|e| e.into_inner());
            !matches!(*g, NvHeapState::Active { .. } | NvHeapState::NotNvidia)
        };
        if need_nv_retry {
            let refreshed = probe_and_auto_apply_nv_heap();
            *self.nv_heap.lock().unwrap_or_else(|e| e.into_inner()) = refreshed;
        }

        let old_path = std::env::var("PATH").unwrap_or_default();
        let new_path = format!(
            "{};{};{}",
            self.runtime_dir.display(),
            game_dir.display(),
            old_path
        );

        let mut cmd = Command::new(&native_exe);
        cmd.current_dir(&game_dir)
            .env("PATH", new_path)
            .env("YS_CONSOLE", self.cfg.console_mode.env_val())
            .env("YS_GRAPHICS_PROFILE", self.cfg.graphics_profile.env_val())
            .env("YS_RESOLUTION", self.cfg.resolution_str())
            .env("YS_STORAGE_DIR", &storage_dir)
            .env("YS_PROMPTS", self.cfg.prompt_style.env_val())
            .env("YS_MOUSE_SENS", format!("{:.2}", self.cfg.mouse_sens.clamp(0.1, 10.0)))
            .env("FOXHUNT_UPSCALER_SCALE", self.cfg.upscaler.env_scale())
            .env("FOXHUNT_DLSS_PRESET", self.cfg.dlss_preset.env_val())
            .env("FOXHUNT_SHARPENING", format!("{:.2}", self.cfg.sharpness.clamp(0.0, 1.0)))
            .env("FOXHUNT_DISPLAY_MODE", self.cfg.display_mode.env_val())
            .env("FOXHUNT_HUD", if self.cfg.hud_enabled { "1" } else { "0" })
            .env("FOXHUNT_DLSS_FG", if self.cfg.frame_gen { "1" } else { "0" });

        if let Some(dlss) = self.dlss_dir() {
            cmd.env("FOXHUNT_DLSS_PATH", dlss);
        }
        if let Some(sr) = self.shader_replace_dir() {
            cmd.env("FOXHUNT_SHADER_REPLACE", sr);
        }

        match cmd.spawn() {
            Ok(child) => {
                self.game_child = Some(child);
                self.set_toast("Launching Yellowstone Native PC...", ACCENT_GREEN);
            }
            Err(e) => {
                self.set_toast(format!("Failed to start game: {e}"), ACCENT_RED);
            }
        }
    }

    fn stop_game(&mut self) {
        if let Some(mut child) = self.game_child.take() {
            let _ = child.kill();
            let _ = child.wait();
            self.set_toast("Game stopped.", ACCENT_GOLD);
        }
    }

    fn refresh_log_tail(&mut self) {
        let trace = self.runtime_dir.join("pc_storage").join("gpu_trace.log");
        let boot = self.runtime_dir.join("yellowstone_pc_boot.log");
        let chosen = if trace.is_file() { trace } else { boot };
        if let Ok(text) = std::fs::read_to_string(&chosen) {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(24);
            self.log_tail = lines[start..].join("\n");
        } else {
            self.log_tail = "No runtime logs yet. Launch the game to generate gpu_trace.log.".to_owned();
        }
        self.last_log_refresh = Instant::now();
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(14, 12))
}

impl eframe::App for YellowstoneApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Keep UI live while precompiling, patching, or game running.
        let precompile_snap = self.precompile.as_ref().map(|h| h.snapshot());
        let precompiling = precompile_snap
            .as_ref()
            .is_some_and(|s| matches!(s.phase, Phase::ProbingGpu | Phase::ScanningFiles | Phase::Compiling));
        let patch_state = self.patch_state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let patching = matches!(patch_state, PatchState::Running);
        let running = self.is_game_running();

        if precompiling || patching || running || self.show_logs {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        if self.last_cache_refresh.elapsed() >= Duration::from_secs(2)
            || precompile_snap.as_ref().is_some_and(|s| s.phase == Phase::Done)
        {
            if !precompiling {
                self.cached_shader_count = precompile::count_cached_files(&self.shaders_dir());
                self.last_cache_refresh = Instant::now();
            }
        }
        if self.show_logs && self.last_log_refresh.elapsed() >= Duration::from_secs(1) {
            self.refresh_log_tail();
        }

        // Top Header Bar
        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::new()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(egui::Margin::symmetric(18, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("YELLOWSTONE")
                                    .font(FontId::proportional(20.0))
                                    .strong()
                                    .color(ACCENT_GOLD),
                            );
                            ui.label(
                                RichText::new("NATIVE PC LAUNCHER")
                                    .font(FontId::proportional(13.0))
                                    .strong()
                                    .color(TEXT_MUTED),
                            );
                        });
                        let gpu_text = {
                            let guard = self.gpu_info.lock().unwrap_or_else(|e| e.into_inner());
                            match guard.as_ref() {
                                Some(Ok(info)) => format!(
                                    "Detected GPU: {} ({:.1} GB VRAM · Wave{})",
                                    info.name,
                                    info.vram_mb as f64 / 1024.0,
                                    info.wave_max
                                ),
                                Some(Err(e)) => format!("GPU Probe: {e}"),
                                None => "Detecting Direct3D 12 GPU...".to_owned(),
                            }
                        };
                        ui.label(RichText::new(gpu_text).size(12.0).color(TEXT_MUTED));
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (badge_text, badge_color) = if running {
                            ("GAME RUNNING", ACCENT_GREEN)
                        } else if precompiling {
                            ("PRECOMPILING SHADERS", ACCENT_GOLD)
                        } else if self.cfg.retail_exe().is_some() && self.native_exe_path().is_file() {
                            ("READY TO PLAY", ACCENT_GREEN)
                        } else {
                            ("SETUP NEEDED", ACCENT_GOLD)
                        };
                        egui::Frame::new()
                            .fill(badge_color.gamma_multiply(0.16))
                            .stroke(Stroke::new(1.0, badge_color))
                            .corner_radius(CornerRadius::same(14))
                            .inner_margin(egui::Margin::symmetric(10, 4))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(badge_text)
                                        .size(11.0)
                                        .strong()
                                        .color(badge_color),
                                );
                            });
                    });
                });
            });

        // Bottom Action Bar (Big Play Button + Utility Shortcuts)
        egui::TopBottomPanel::bottom("footer")
            .frame(
                egui::Frame::new()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(egui::Margin::symmetric(18, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .add_sized(Vec2::new(135.0, 38.0), egui::Button::new("Open Storage / Saves"))
                        .clicked()
                    {
                        let dir = self.runtime_dir.join("pc_storage");
                        let _ = std::fs::create_dir_all(&dir);
                        let _ = Command::new("explorer.exe").arg(&dir).spawn();
                    }

                    let log_label = if self.show_logs { "Hide Live Logs" } else { "Show Live Logs" };
                    if ui
                        .add_sized(Vec2::new(115.0, 38.0), egui::Button::new(log_label))
                        .clicked()
                    {
                        self.show_logs = !self.show_logs;
                        if self.show_logs {
                            self.refresh_log_tail();
                        }
                    }

                    if let Some((msg, color, when)) = &self.toast {
                        if when.elapsed() < Duration::from_secs(6) {
                            ui.add_space(8.0);
                            ui.label(RichText::new(msg).size(12.5).color(*color));
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let ready = self.cfg.retail_exe().is_some()
                            && self.native_exe_path().is_file()
                            && self.runtime_dll_path().is_file()
                            && !precompiling
                            && !patching;

                        if running {
                            let btn = egui::Button::new(
                                RichText::new("STOP GAME")
                                    .size(15.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(ACCENT_RED)
                            .corner_radius(CornerRadius::same(8));
                            if ui.add_sized(Vec2::new(175.0, 42.0), btn).clicked() {
                                self.stop_game();
                            }
                        } else {
                            let fill = if ready {
                                ACCENT_GREEN
                            } else {
                                Color32::from_rgb(55, 65, 81)
                            };
                            let text_col = if ready {
                                Color32::from_rgb(10, 18, 12)
                            } else {
                                TEXT_MUTED
                            };
                            let btn = egui::Button::new(
                                RichText::new("PLAY")
                                    .size(16.0)
                                    .strong()
                                    .color(text_col),
                            )
                            .fill(fill)
                            .corner_radius(CornerRadius::same(8));
                            if ui.add_enabled_ui(ready, |ui| ui.add_sized(Vec2::new(175.0, 42.0), btn)).inner.clicked() {
                                self.launch_game();
                            }
                        }
                    });
                });
            });

        // Main Scrollable Body
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG_WINDOW).inner_margin(egui::Margin::same(16)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    // =======================================================
                    // STEP 1: GPU PRESET & DISPLAY SETTINGS
                    // =======================================================
                    card_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("1. Choose Your GPU Preset")
                                    .size(15.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let label = if self.show_advanced {
                                    "Hide Settings ▲"
                                } else {
                                    "Customize Settings ▼"
                                };
                                if ui.small_button(label).clicked() {
                                    self.show_advanced = !self.show_advanced;
                                }
                            });
                        });
                        ui.add_space(6.0);

                        let presets = [
                            GpuPreset::Rtx3090,
                            GpuPreset::Rtx5090,
                            GpuPreset::HighFps,
                            GpuPreset::Custom,
                        ];
                        ui.columns(4, |cols| {
                            for (i, preset) in presets.iter().enumerate() {
                                let selected = self.cfg.preset == *preset;
                                let fill = if selected {
                                    ACCENT_GOLD.gamma_multiply(0.18)
                                } else {
                                    BG_CARD_ALT
                                };
                                let stroke = if selected {
                                    Stroke::new(1.5, ACCENT_GOLD)
                                } else {
                                    Stroke::new(1.0, BORDER_SUBTLE)
                                };
                                let resp = cols[i]
                                    .add_sized(
                                        Vec2::new(cols[i].available_width(), 44.0),
                                        egui::Button::new(
                                            RichText::new(preset.title())
                                                .size(13.0)
                                                .strong()
                                                .color(if selected { ACCENT_GOLD } else { TEXT_PRIMARY }),
                                        )
                                        .fill(fill)
                                        .stroke(stroke)
                                        .corner_radius(CornerRadius::same(8)),
                                    )
                                    .on_hover_text(preset.subtitle());
                                if resp.clicked() {
                                    self.cfg.apply_preset(*preset);
                                    if *preset == GpuPreset::Custom {
                                        self.show_advanced = true;
                                    }
                                    let _ = self.cfg.save(&self.runtime_dir);
                                }
                            }
                        });

                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!(
                                "Active: {} · {} · {} · {} · Sharpness {:.0}% · {} FPS Cap · Frame Gen OFF{}",
                                self.cfg.resolution_str(),
                                self.cfg.display_mode.label(),
                                self.cfg.graphics_profile.label(),
                                self.cfg.upscaler.label(),
                                self.cfg.sharpness * 100.0,
                                self.cfg.fps_cap,
                                if self.cfg.vram_cap_mb > 0 {
                                    format!(" · VRAM Cap {} GB", self.cfg.vram_cap_mb / 1024)
                                } else {
                                    " · Auto VRAM".to_owned()
                                }
                            ))
                            .size(12.0)
                            .color(TEXT_MUTED),
                        );

                        if self.show_advanced {
                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(8.0);
                            let mut changed = false;

                            egui::Grid::new("settings_grid")
                                .num_columns(4)
                                .spacing([16.0, 8.0])
                                .show(ui, |ui| {
                                    ui.label("Resolution:");
                                    let cur_res = RESOLUTIONS
                                        .iter()
                                        .find(|(w, h, _)| *w == self.cfg.width && *h == self.cfg.height)
                                        .map(|(_, _, s)| *s)
                                        .unwrap_or("Custom");
                                    egui::ComboBox::from_id_salt("res_combo")
                                        .selected_text(cur_res)
                                        .width(185.0)
                                        .show_ui(ui, |ui| {
                                            for &(w, h, label) in RESOLUTIONS {
                                                if ui
                                                    .selectable_label(
                                                        self.cfg.width == w && self.cfg.height == h,
                                                        label,
                                                    )
                                                    .clicked()
                                                {
                                                    self.cfg.width = w;
                                                    self.cfg.height = h;
                                                    changed = true;
                                                }
                                            }
                                        });

                                    ui.label("Upscaler (DLSS 4):");
                                    egui::ComboBox::from_id_salt("upscaler_combo")
                                        .selected_text(self.cfg.upscaler.label())
                                        .width(185.0)
                                        .show_ui(ui, |ui| {
                                            for mode in [
                                                UpscalerMode::Dlaa,
                                                UpscalerMode::UltraQuality,
                                                UpscalerMode::Quality,
                                                UpscalerMode::Balanced,
                                                UpscalerMode::Performance,
                                            ] {
                                                if ui
                                                    .selectable_value(&mut self.cfg.upscaler, mode, mode.label())
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            }
                                        });
                                    ui.end_row();

                                    ui.label("Display Mode:");
                                    egui::ComboBox::from_id_salt("display_combo")
                                        .selected_text(self.cfg.display_mode.label())
                                        .width(185.0)
                                        .show_ui(ui, |ui| {
                                            for mode in [DisplayMode::Borderless, DisplayMode::Windowed] {
                                                if ui
                                                    .selectable_value(&mut self.cfg.display_mode, mode, mode.label())
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            }
                                        });

                                    ui.label("Graphics Quality:");
                                    egui::ComboBox::from_id_salt("gfx_combo")
                                        .selected_text(self.cfg.graphics_profile.label())
                                        .width(185.0)
                                        .show_ui(ui, |ui| {
                                            for prof in [
                                                GraphicsProfile::Ultra,
                                                GraphicsProfile::High,
                                                GraphicsProfile::Medium,
                                            ] {
                                                if ui
                                                    .selectable_value(&mut self.cfg.graphics_profile, prof, prof.label())
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            }
                                        });
                                    ui.end_row();

                                    ui.label("Console Mode:");
                                    egui::ComboBox::from_id_salt("console_combo")
                                        .selected_text(self.cfg.console_mode.label())
                                        .width(185.0)
                                        .show_ui(ui, |ui| {
                                            for mode in [ConsoleMode::SeriesX, ConsoleMode::SeriesS] {
                                                if ui
                                                    .selectable_value(&mut self.cfg.console_mode, mode, mode.label())
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            }
                                        });

                                    ui.label("FPS Cap:");
                                    egui::ComboBox::from_id_salt("fps_combo")
                                        .selected_text(format!("{} FPS", self.cfg.fps_cap))
                                        .width(185.0)
                                        .show_ui(ui, |ui| {
                                            for &cap in FPS_CAPS {
                                                if ui
                                                    .selectable_value(&mut self.cfg.fps_cap, cap, format!("{cap} FPS"))
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            }
                                        });
                                    ui.end_row();

                                    ui.label("Sharpness:");
                                    let mut sharp_pct = (self.cfg.sharpness * 100.0).round() as i32;
                                    if ui
                                        .add(egui::Slider::new(&mut sharp_pct, 0..=50).suffix("%"))
                                        .changed()
                                    {
                                        self.cfg.sharpness = (sharp_pct as f32) / 100.0;
                                        changed = true;
                                    }

                                    ui.label("Options:");
                                    ui.horizontal(|ui| {
                                        if ui.checkbox(&mut self.cfg.hud_enabled, "Telemetry HUD").changed() {
                                            let _ = self.cfg.save(&self.runtime_dir);
                                        }
                                        if ui.checkbox(&mut self.cfg.vsync, "VSync").changed() {
                                            changed = true;
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("VRAM Cap:");
                                    let vram_label = if self.cfg.vram_cap_mb == 0 {
                                        "Auto (OS Budget)".to_owned()
                                    } else {
                                        format!("{} GB ({} MB)", self.cfg.vram_cap_mb / 1024, self.cfg.vram_cap_mb)
                                    };
                                    egui::ComboBox::from_id_salt("vram_combo")
                                        .selected_text(vram_label)
                                        .width(185.0)
                                        .show_ui(ui, |ui| {
                                            for &(mb, lbl) in &[
                                                (0u32, "Auto (OS Budget)"),
                                                (10240, "10 GB (12 GB GPU)"),
                                                (14336, "14 GB (16 GB GPU)"),
                                                (20480, "20 GB (RTX 3090 / 4090)"),
                                                (28672, "28 GB (RTX 5090)"),
                                            ] {
                                                if ui.selectable_value(&mut self.cfg.vram_cap_mb, mb, lbl).changed() {
                                                    changed = true;
                                                }
                                            }
                                        });

                                    ui.label("Button Prompts:");
                                    egui::ComboBox::from_id_salt("prompts_combo")
                                        .selected_text(self.cfg.prompt_style.label())
                                        .width(185.0)
                                        .show_ui(ui, |ui| {
                                            for style in [
                                                PromptStyle::Auto,
                                                PromptStyle::PlayStation,
                                                PromptStyle::Keyboard,
                                                PromptStyle::Xbox,
                                            ] {
                                                if ui
                                                    .selectable_value(&mut self.cfg.prompt_style, style, style.label())
                                                    .changed()
                                                {
                                                    let _ = self.cfg.save(&self.runtime_dir);
                                                }
                                            }
                                        });
                                    ui.end_row();

                                    ui.label("Mouse Look (F8):");
                                    let mut sens_pct = (self.cfg.mouse_sens * 100.0).round() as i32;
                                    if ui
                                        .add(egui::Slider::new(&mut sens_pct, 25..=300).suffix("%"))
                                        .changed()
                                    {
                                        self.cfg.mouse_sens = (sens_pct as f32) / 100.0;
                                        let _ = self.cfg.save(&self.runtime_dir);
                                    }

                                    ui.label("DLSS Model:");
                                    egui::ComboBox::from_id_salt("dlss_preset_combo")
                                        .selected_text(self.cfg.dlss_preset.label())
                                        .width(185.0)
                                        .show_ui(ui, |ui| {
                                            for p in [DlssPreset::M, DlssPreset::K, DlssPreset::E] {
                                                if ui
                                                    .selectable_value(&mut self.cfg.dlss_preset, p, p.label())
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            }
                                        });
                                    ui.end_row();
                                });

                            if changed {
                                self.cfg.preset = GpuPreset::Custom;
                                let _ = self.cfg.save(&self.runtime_dir);
                            }
                        }
                    });

                    ui.add_space(10.0);

                    // =======================================================
                    // STEP 2: GAME FOLDER & ONE-CLICK NATIVE BINARY BUILD
                    // =======================================================
                    card_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("2. Game Folder & One-Click Setup")
                                    .size(15.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new("(strictly read-only — your game files are never modified)")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        });
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            let edit = egui::TextEdit::singleline(&mut self.cfg.game_dir)
                                .hint_text("Select the folder containing game_scarlett_master.exe...")
                                .desired_width(ui.available_width() - 105.0);
                            if ui.add(edit).changed() {
                                let _ = self.cfg.save(&self.runtime_dir);
                            }
                            if ui.add_sized(Vec2::new(92.0, 26.0), egui::Button::new("Browse...")).clicked() {
                                if let Some(folder) = rfd::FileDialog::new()
                                    .set_title("Select Retail Game Folder (containing game_scarlett_master.exe)")
                                    .pick_folder()
                                {
                                    self.cfg.game_dir = folder.display().to_string();
                                    let _ = self.cfg.save(&self.runtime_dir);
                                }
                            }
                        });

                        ui.add_space(8.0);
                        let has_retail = self.cfg.retail_exe().is_some();
                        let has_native = self.native_exe_path().is_file();
                        let has_dll = self.runtime_dll_path().is_file();

                        ui.horizontal(|ui| {
                            let (r_txt, r_col) = if has_retail {
                                ("✓ Retail game_scarlett_master.exe found", ACCENT_GREEN)
                            } else {
                                ("• Select your retail game folder above", ACCENT_GOLD)
                            };
                            ui.label(RichText::new(r_txt).size(12.5).color(r_col));
                            ui.add_space(16.0);
                            let (n_txt, n_col) = if has_native {
                                ("✓ game_pc_native.exe ready", ACCENT_GREEN)
                            } else {
                                ("• Native PC binary not built yet", ACCENT_GOLD)
                            };
                            ui.label(RichText::new(n_txt).size(12.5).color(n_col));
                            if !has_dll {
                                ui.add_space(12.0);
                                ui.label(RichText::new("✗ yellowstone_pc.dll missing").size(12.5).color(ACCENT_RED));
                            }
                        });

                        let nv_state = self.nv_heap.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        match nv_state {
                            NvHeapState::NotNvidia => {}
                            NvHeapState::Checking => {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new("• Checking NVIDIA D3D12 shader heap profile...")
                                        .size(12.0)
                                        .color(TEXT_MUTED),
                                );
                            }
                            NvHeapState::Active { mb, profile } => {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!(
                                        "✓ NVIDIA Shader Heap: {mb} MiB (10-min crash fix active)"
                                    ))
                                    .size(12.0)
                                    .color(ACCENT_GREEN),
                                )
                                .on_hover_text(format!("NVIDIA DRS profile \"{profile}\" (0x001ABC0F = {mb} MiB)"));
                            }
                            NvHeapState::NeedsElevation => {
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("⚠ NVIDIA Shader Heap is still at 512 MiB default (can crash after ~10 min)")
                                            .size(12.0)
                                            .color(ACCENT_GOLD),
                                    );
                                    if ui
                                        .small_button("Fix NVIDIA Shader Heap (Admin)")
                                        .clicked()
                                    {
                                        match run_elevated_nv_profile_fix() {
                                            Ok(()) => {
                                                self.set_toast(
                                                    "Applying 2048 MiB NVIDIA Shader Heap profile...",
                                                    ACCENT_GOLD,
                                                );
                                                let nv_slot = Arc::clone(&self.nv_heap);
                                                std::thread::spawn(move || {
                                                    for _ in 0..20 {
                                                        std::thread::sleep(Duration::from_millis(300));
                                                        if let NvProfileStatus::Configured { profile_name, mb } =
                                                            nvprofile::query_status(NV_DEFAULT_EXE)
                                                        {
                                                            if mb >= NV_RECOMMENDED_MB {
                                                                *nv_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                                                    NvHeapState::Active {
                                                                        mb,
                                                                        profile: profile_name,
                                                                    };
                                                                return;
                                                            }
                                                        }
                                                    }
                                                });
                                            }
                                            Err(e) => self.set_toast(e, ACCENT_RED),
                                        }
                                    }
                                });
                            }
                            NvHeapState::Warning(ref msg) => {
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!("⚠ NVIDIA Shader Heap: {msg}"))
                                            .size(12.0)
                                            .color(ACCENT_GOLD),
                                    );
                                    if ui.small_button("Retry 2048 MiB Fix").clicked() {
                                        let nv_slot = Arc::clone(&self.nv_heap);
                                        *nv_slot.lock().unwrap_or_else(|e| e.into_inner()) = NvHeapState::Checking;
                                        std::thread::spawn(move || {
                                            let nv = probe_and_auto_apply_nv_heap();
                                            *nv_slot.lock().unwrap_or_else(|e| e.into_inner()) = nv;
                                        });
                                    }
                                });
                            }
                        }

                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let btn_label = if patching {
                                "Building Native PC Binary..."
                            } else if has_native {
                                "Rebuild Native PC Binary"
                            } else {
                                "Build Native PC Binary (One-Click)"
                            };
                            let btn = egui::Button::new(
                                RichText::new(btn_label)
                                    .size(13.0)
                                    .strong()
                                    .color(if has_retail && !patching {
                                        Color32::from_rgb(15, 20, 28)
                                    } else {
                                        TEXT_MUTED
                                    }),
                            )
                            .fill(if has_retail && !patching {
                                ACCENT_GOLD
                            } else {
                                BG_CARD_ALT
                            })
                            .corner_radius(CornerRadius::same(7));

                            if ui
                                .add_enabled_ui(has_retail && !patching && !running, |ui| {
                                    ui.add_sized(Vec2::new(240.0, 32.0), btn)
                                })
                                .inner
                                .clicked()
                            {
                                self.start_binary_setup();
                            }

                            match &patch_state {
                                PatchState::Running => {
                                    ui.spinner();
                                    ui.label(RichText::new("Rewriting PE sections & trampolines...").size(12.0).color(ACCENT_GOLD));
                                }
                                PatchState::Success(s) => {
                                    ui.label(RichText::new(s).size(12.0).color(ACCENT_GREEN));
                                }
                                PatchState::Failed(e) => {
                                    ui.label(RichText::new(e).size(12.0).color(ACCENT_RED));
                                }
                                PatchState::Idle => {}
                            }
                        });
                    });

                    ui.add_space(10.0);

                    // =======================================================
                    // STEP 3: OFFLINE SHADER PRECOMPILER
                    // =======================================================
                    card_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("3. Precompile Shaders")
                                    .size(15.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new("(eliminates first-play shader stutter for your exact GPU)")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!("{} shaders on disk", self.cached_shader_count))
                                        .size(12.0)
                                        .strong()
                                        .color(if self.cached_shader_count > 0 {
                                            ACCENT_BLUE
                                        } else {
                                            TEXT_MUTED
                                        }),
                                );
                            });
                        });
                        ui.add_space(8.0);

                        let has_retail = self.cfg.retail_exe().is_some();
                        ui.horizontal(|ui| {
                            if precompiling {
                                if ui
                                    .add_sized(
                                        Vec2::new(150.0, 32.0),
                                        egui::Button::new(
                                            RichText::new("Cancel Precompile").strong().color(Color32::WHITE),
                                        )
                                        .fill(ACCENT_RED)
                                        .corner_radius(CornerRadius::same(7)),
                                    )
                                    .clicked()
                                {
                                    if let Some(h) = &self.precompile {
                                        h.cancel();
                                    }
                                }
                            } else {
                                let btn = egui::Button::new(
                                    RichText::new("Precompile Shaders Now")
                                        .size(13.0)
                                        .strong()
                                        .color(if has_retail { Color32::WHITE } else { TEXT_MUTED }),
                                )
                                .fill(if has_retail {
                                    Color32::from_rgb(37, 99, 235)
                                } else {
                                    BG_CARD_ALT
                                })
                                .corner_radius(CornerRadius::same(7));

                                if ui
                                    .add_enabled_ui(has_retail && !running, |ui| {
                                        ui.add_sized(Vec2::new(200.0, 32.0), btn)
                                    })
                                    .inner
                                    .clicked()
                                {
                                    let game_dir = PathBuf::from(self.cfg.game_dir.trim());
                                    let handle = precompile::start(
                                        game_dir,
                                        self.shaders_dir(),
                                        self.shader_replace_dir(),
                                        None,
                                    );
                                    self.precompile = Some(handle);
                                }
                            }

                            ui.add_space(8.0);
                            if ui
                                .add_enabled_ui(!precompiling && !running && self.cached_shader_count > 0, |ui| {
                                    ui.add_sized(Vec2::new(135.0, 32.0), egui::Button::new("Clear Shader Cache"))
                                })
                                .inner
                                .clicked()
                            {
                                match precompile::clear_cache(&self.shaders_dir(), &self.pipelines_dir()) {
                                    Ok(n) => {
                                        self.cached_shader_count = 0;
                                        self.set_toast(format!("Cleared {n} cached shader/pipeline files."), ACCENT_GOLD);
                                    }
                                    Err(e) => self.set_toast(e, ACCENT_RED),
                                }
                            }
                        });

                        if let Some(snap) = &precompile_snap {
                            ui.add_space(8.0);
                            let frac = if snap.files_total > 0 {
                                (snap.files_done as f32 / snap.files_total as f32).clamp(0.0, 1.0)
                            } else if snap.phase == Phase::Done {
                                1.0
                            } else {
                                0.0
                            };
                            let bar = egui::ProgressBar::new(frac)
                                .fill(match snap.phase {
                                    Phase::Done => ACCENT_GREEN,
                                    Phase::Error | Phase::Cancelled => ACCENT_RED,
                                    _ => ACCENT_GOLD,
                                })
                                .text(format!(
                                    "{:.0}% · Files {}/{} · Shaders {}/{} (New {} · Cached {}) · {:.1}s",
                                    frac * 100.0,
                                    snap.files_done,
                                    snap.files_total,
                                    snap.containers_done,
                                    snap.containers_total,
                                    snap.compiled,
                                    snap.cached,
                                    snap.elapsed_secs
                                ));
                            ui.add(bar);

                            let status_color = match snap.phase {
                                Phase::Done => ACCENT_GREEN,
                                Phase::Error => ACCENT_RED,
                                Phase::Cancelled => ACCENT_GOLD,
                                _ => TEXT_MUTED,
                            };
                            ui.label(RichText::new(&snap.status_line).size(12.0).color(status_color));
                            if precompiling && !snap.current_file.is_empty() {
                                ui.label(
                                    RichText::new(format!("Scanning: {}", snap.current_file))
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                            }
                        }
                    });

                    // Optional Live Log Drawer
                    if self.show_logs {
                        ui.add_space(10.0);
                        card_frame().show(ui, |ui| {
                            ui.label(
                                RichText::new("Live Runtime Log (pc_storage/gpu_trace.log)")
                                    .size(13.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.add_space(4.0);
                            egui::ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.log_tail)
                                        .font(egui::TextStyle::Monospace)
                                        .desired_width(f32::INFINITY)
                                        .interactive(false),
                                );
                            });
                        });
                    }
                });
            });
    }
}

fn runtime_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn run_cli_if_requested(rt: &Path) -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--check-nv-profile") {
        match nvprofile::query_status(NV_DEFAULT_EXE) {
            NvProfileStatus::NoNvidiaDriver => {
                println!("NVIDIA DRS: no NVIDIA driver detected (nothing to do)");
                return Some(0);
            }
            NvProfileStatus::Configured { profile_name, mb } => {
                println!(
                    "NVIDIA DRS: {NV_DEFAULT_EXE} -> profile \"{profile_name}\", shader heap = {mb} MiB (0x{:08X})",
                    nvprofile::bytes_of(mb)
                );
                return Some(if mb >= 1024 { 0 } else { 2 });
            }
            NvProfileStatus::Default512 { existing_profile } => {
                match existing_profile {
                    Some(p) => println!(
                        "NVIDIA DRS: {NV_DEFAULT_EXE} -> profile \"{p}\", shader heap = default 512 MiB (NOT SET)"
                    ),
                    None => println!(
                        "NVIDIA DRS: {NV_DEFAULT_EXE} -> no profile, shader heap = default 512 MiB (NOT SET)"
                    ),
                }
                return Some(2);
            }
            NvProfileStatus::Error(e) => {
                eprintln!("NVIDIA DRS query error: {e}");
                return Some(1);
            }
        }
    }
    if let Some(pos) = args.iter().position(|a| a == "--apply-nv-profile") {
        let mb = args
            .get(pos + 1)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(NV_RECOMMENDED_MB);
        match nvprofile::ensure_shader_heap(NV_DEFAULT_EXE, mb) {
            Ok(msg) => {
                println!("NVIDIA DRS OK: {msg}");
                return Some(0);
            }
            Err(NvInstallError::NoNvidiaDriver) => {
                println!("NVIDIA DRS: no NVIDIA driver detected (nothing to do)");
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
        let targets: Vec<String> = args[pos + 3..].iter().map(|s| s.to_ascii_lowercase()).collect();
        let _ = std::fs::create_dir_all(&out_dir);
        let _ = foxhunt_gpu::precompile::init(&rt.join("pc_storage").join("shaders"), None);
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
                        let c = foxhunt_shader::Container::parse(&bytes).ok();
                        let native = c
                            .as_ref()
                            .and_then(|c| c.part(foxhunt_shader::FourCC::DXIL))
                            .and_then(|p| foxhunt_shader::native_programs(p.data).ok())
                            .and_then(|mut v| v.pop());
                        let trans = foxhunt_shader::emit::translate(&bytes);
                        println!(
                            "FOUND hash={short} name={name} kind=0x{:02x} container={}B",
                            rec.kind,
                            bytes.len()
                        );
                        if let Some(np) = native {
                            println!(
                                "  native: stage={:?} wave64={} code={}B vgprs={} used={}",
                                np.stage,
                                np.wave64,
                                np.code.len(),
                                np.vgprs,
                                np.used.len()
                            );
                        }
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
        viewport: egui::ViewportBuilder::default()
            .with_title("Yellowstone — Native PC Launcher")
            .with_inner_size([840.0, 640.0])
            .with_min_inner_size([740.0, 560.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Yellowstone — Native PC Launcher",
        options,
        Box::new(move |cc| {
            let mut visuals = egui::Visuals::dark();
            visuals.window_fill = BG_WINDOW;
            visuals.panel_fill = BG_WINDOW;
            visuals.widgets.noninteractive.bg_fill = BG_CARD;
            visuals.widgets.inactive.bg_fill = BG_CARD_ALT;
            visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 48, 66);
            visuals.selection.bg_fill = ACCENT_GOLD.gamma_multiply(0.35);
            cc.egui_ctx.set_visuals(visuals);
            Ok(Box::new(YellowstoneApp::new(rt)))
        }),
    )
}
