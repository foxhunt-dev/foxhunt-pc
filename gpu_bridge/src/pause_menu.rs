//! In-game Pause & Settings Menu (`F10` or Controller `L1+R1+Options` / `LB+RB+Menu`).
//!
//! Rendered directly over the live frame via `foxhunt_gpu::overlay::show` (works on both
//! NVIDIA DLSS 4 and AMD FSR 3.1/4, with or without Frame Generation, borderless or windowed).
//!
//! - Live settings (`[LIVE]`) apply immediately on the running GPU/runtime.
//! - Restart-required settings (`[RESTART]`) persist immediately to `yellowstone_launcher.json`
//!   and highlight `[ SAVE GAME & RESTART NOW ]`, which flushes saves + pipeline cache,
//!   triggers a clean backup snapshot, spawns `YellowstoneLauncher.exe --relaunch <pid>`,
//!   and cleanly exits so the game restarts automatically with the new settings applied.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use foxhunt_gpu::overlay::{self, Band, Panel, Row, Span, Tone};
use serde::{Deserialize, Serialize};

/// Action bits passed from `pc_platform.cpp` input polling.
pub const ACT_UP: u32 = 1 << 0;
pub const ACT_DOWN: u32 = 1 << 1;
pub const ACT_LEFT: u32 = 1 << 2;
pub const ACT_RIGHT: u32 = 1 << 3;
pub const ACT_CONFIRM: u32 = 1 << 4;
pub const ACT_BACK: u32 = 1 << 5;
pub const ACT_TOGGLE: u32 = 1 << 6;
pub const ACT_RESTART_KEY: u32 = 1 << 7;
pub const ACT_PREV_PAGE: u32 = 1 << 8;
pub const ACT_NEXT_PAGE: u32 = 1 << 9;

const COLUMNS: u16 = 74;
const REPEAT_AFTER: Duration = Duration::from_millis(320);
const REPEAT_EVERY: Duration = Duration::from_millis(85);

/// Callback into `pc_platform.cpp` to update mouse sensitivity live (x100 integer).
type MouseSensFn = extern "C" fn(u32);
/// Callback into `pc_platform.cpp` to flush all local `XGameSave` files + create a safety backup.
type FlushSavesFn = extern "C" fn() -> u32;

static MOUSE_SENS_CB: std::sync::OnceLock<MouseSensFn> = std::sync::OnceLock::new();
static FLUSH_SAVES_CB: std::sync::OnceLock<FlushSavesFn> = std::sync::OnceLock::new();
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
static RESTART_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static LAST_SENS_X100: AtomicU32 = AtomicU32::new(100);

pub fn register_callbacks(mouse_sens: Option<MouseSensFn>, flush_saves: Option<FlushSavesFn>) {
    if let Some(f) = mouse_sens {
        let _ = MOUSE_SENS_CB.set(f);
    }
    if let Some(f) = flush_saves {
        let _ = FLUSH_SAVES_CB.set(f);
    }
}

/// Shared schema with `launcher/src/config.rs` (`yellowstone_launcher.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct SavedConfig {
    preset: String,
    game_dir: String,
    width: u32,
    height: u32,
    display_mode: String,
    console_mode: String,
    graphics_profile: String,
    upscaler_backend: String,
    upscaler: String,
    dlss_preset: String,
    sharpness: f32,
    prompt_style: String,
    mouse_sens: f32,
    fps_cap: u32,
    vram_cap_mb: u32,
    vsync: bool,
    hud_enabled: bool,
    frame_gen: bool,
    fg_multiplier: u32,
    fg_backend: String,
    reflex: String,
    #[serde(default)]
    engine: BTreeMap<String, f64>,
}

impl Default for SavedConfig {
    fn default() -> Self {
        Self {
            preset: "Custom".to_owned(),
            game_dir: String::new(),
            width: 2560,
            height: 1440,
            display_mode: "Borderless".to_owned(),
            console_mode: "SeriesX".to_owned(),
            graphics_profile: "Ultra".to_owned(),
            upscaler_backend: "Auto".to_owned(),
            upscaler: "Quality".to_owned(),
            dlss_preset: "M".to_owned(),
            sharpness: 0.20,
            prompt_style: "Auto".to_owned(),
            mouse_sens: 1.0,
            fps_cap: 120,
            vram_cap_mb: 20480,
            vsync: false,
            hud_enabled: true,
            frame_gen: false,
            fg_multiplier: 2,
            fg_backend: "Auto".to_owned(),
            reflex: "Off".to_owned(),
            engine: BTreeMap::new(),
        }
    }
}

fn config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("yellowstone_launcher.json")))
        .unwrap_or_else(|| PathBuf::from("yellowstone_launcher.json"))
}

fn load_config_with_env() -> SavedConfig {
    let mut cfg = std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str::<SavedConfig>(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();

    // Sync active launch environment overrides so the menu reflects the exact live session.
    if let Ok(res) = std::env::var("YS_RESOLUTION")
        && let Some((w, h)) = res.split_once('x').or_else(|| res.split_once('X'))
        && let (Ok(w), Ok(h)) = (w.trim().parse::<u32>(), h.trim().parse::<u32>())
        && w >= 640
        && h >= 480
    {
        cfg.width = w;
        cfg.height = h;
    }
    if let Ok(v) = std::env::var("FOXHUNT_DISPLAY_MODE") {
        cfg.display_mode = match v.trim().to_ascii_lowercase().as_str() {
            "windowed" | "window" => "Windowed".to_owned(),
            "fullscreen" | "exclusive" => "Fullscreen".to_owned(),
            _ => "Borderless".to_owned(),
        };
    }
    if let Ok(v) = std::env::var("YS_CONSOLE") {
        cfg.console_mode = if v.trim().eq_ignore_ascii_case("series-s") {
            "SeriesS".to_owned()
        } else {
            "SeriesX".to_owned()
        };
    }
    if let Ok(v) = std::env::var("YS_GRAPHICS_PROFILE") {
        cfg.graphics_profile = match v.trim().to_ascii_lowercase().as_str() {
            "medium" | "med" => "Medium".to_owned(),
            "high" => "High".to_owned(),
            _ => "Ultra".to_owned(),
        };
    }
    if let Ok(v) = std::env::var("FOXHUNT_UPSCALER") {
        cfg.upscaler_backend = match v.trim().to_ascii_lowercase().as_str() {
            "dlss" => "Dlss".to_owned(),
            "fsr" => "Fsr".to_owned(),
            "own" | "taa2" | "off" => "Taa2".to_owned(),
            _ => "Auto".to_owned(),
        };
    }
    if let Ok(v) = std::env::var("FOXHUNT_UPSCALER_SCALE") {
        let s = v.trim().parse::<f32>().unwrap_or(0.67);
        cfg.upscaler = if s >= 0.95 {
            "Dlaa".to_owned()
        } else if s >= 0.72 {
            "UltraQuality".to_owned()
        } else if s >= 0.62 {
            "Quality".to_owned()
        } else if s >= 0.54 {
            "Balanced".to_owned()
        } else {
            "Performance".to_owned()
        };
    }
    if let Ok(v) = std::env::var("FOXHUNT_DLSS_PRESET") {
        let p = v.trim().to_ascii_uppercase();
        if matches!(p.as_str(), "M" | "K" | "E") {
            cfg.dlss_preset = p;
        }
    }
    if let Ok(v) = std::env::var("FOXHUNT_SHARPENING")
        && let Ok(s) = v.trim().parse::<f32>()
    {
        cfg.sharpness = s.clamp(0.0, 1.0);
    }
    if let Ok(v) = std::env::var("YS_PROMPTS") {
        cfg.prompt_style = match v.trim().to_ascii_lowercase().as_str() {
            "playstation" | "ps" | "ps5" => "PlayStation".to_owned(),
            "keyboard" | "kbm" => "Keyboard".to_owned(),
            "xbox" => "Xbox".to_owned(),
            _ => "Auto".to_owned(),
        };
    }
    if let Ok(v) = std::env::var("YS_MOUSE_SENS")
        && let Ok(s) = v.trim().parse::<f32>()
    {
        cfg.mouse_sens = s.clamp(0.2, 3.0);
    }
    if let Ok(v) = std::env::var("YS_FPS_CAP")
        && let Ok(c) = v.trim().parse::<u32>()
    {
        cfg.fps_cap = c;
    }
    if let Ok(v) = std::env::var("FOXHUNT_VSYNC") {
        cfg.vsync = v.trim() == "1";
    }
    if let Ok(v) = std::env::var("FOXHUNT_DLSS_FG")
        && let Ok(n) = v.trim().parse::<u32>()
    {
        cfg.frame_gen = n > 0;
        if n > 0 {
            cfg.fg_multiplier = (n + 1).clamp(2, 4);
        }
    }
    if let Ok(v) = std::env::var("FOXHUNT_FG_BACKEND") {
        cfg.fg_backend = match v.trim().to_ascii_lowercase().as_str() {
            "dlss" => "Dlss".to_owned(),
            "fsr" => "Fsr".to_owned(),
            "mvfg" => "Mvfg".to_owned(),
            _ => "Auto".to_owned(),
        };
    }
    if let Ok(v) = std::env::var("FOXHUNT_REFLEX") {
        cfg.reflex = match v.trim().to_ascii_lowercase().as_str() {
            "on" | "1" => "On".to_owned(),
            "boost" => "Boost".to_owned(),
            _ => "Off".to_owned(),
        };
    }
    if cfg.game_dir.is_empty()
        && let Ok(cwd) = std::env::current_dir()
    {
        cfg.game_dir = cwd.display().to_string();
    }
    LAST_SENS_X100.store((cfg.mouse_sens * 100.0).round() as u32, Ordering::Relaxed);
    cfg
}

fn save_config(cfg: &mut SavedConfig) -> Result<(), String> {
    cfg.engine = crate::rage_settings::snapshot_overrides();
    let path = config_path();
    let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).map_err(|e| e.to_string())?;
    if std::fs::rename(&tmp, &path).is_err() {
        std::fs::write(&path, &json).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Item {
    // Tab 0: Display, Upscaling & Runtime
    UpscalerBackend,
    UpscalerQuality,
    DlssPreset,
    Sharpening,
    Exposure,
    FrameGen,
    FrameGenBackend,
    Reflex,
    TextureDetail,
    FpsCap,
    MouseSens,
    Hud,
    // Boot-time restart-required settings
    Resolution,
    DisplayMode,
    ConsoleMode,
    ButtonPrompts,
    Vsync,
    // Tab 1: Native RAGE 0x6F8 Engine Graphics (Live / In-Engine Frame Reset)
    EnginePreset,
    Engine(&'static str),
    ResetEngineDefaults,
    // Actions
    SaveAndRestart,
    Resume,
}

struct EngineRow {
    key: &'static str,
    label: &'static str,
    choices: &'static [(&'static str, f64)],
    is_reset: bool,
}

const QUAL4: &[(&str, f64)] = &[("Low", 0.0), ("Medium", 1.0), ("High", 2.0), ("Ultra", 3.0)];
const BOOL2: &[(&str, f64)] = &[("Off", 0.0), ("On", 1.0)];
const LOD_SCALE: &[(&str, f64)] = &[
    ("0.25x", 0.25),
    ("0.50x", 0.50),
    ("0.75x", 0.75),
    ("1.0x", 1.0),
    ("1.5x", 1.5),
    ("2.0x", 2.0),
];

const ENGINE_ROWS: &[EngineRow] = &[
    EngineRow { key: "volumetrics_quality", label: "Volumetrics (Fog/Shafts)", choices: QUAL4, is_reset: false },
    EngineRow { key: "rt_directional_shadows", label: "RT Sun Shadows", choices: QUAL4, is_reset: false },
    EngineRow { key: "rt_local_shadows", label: "RT Local Shadows", choices: QUAL4, is_reset: false },
    EngineRow { key: "rt_dynamic_shadows", label: "RT Dynamic Shadows", choices: BOOL2, is_reset: false },
    EngineRow { key: "vrs_enabled", label: "Variable-Rate Shading", choices: BOOL2, is_reset: false },
    EngineRow { key: "async_compute_enabled", label: "Async Compute", choices: BOOL2, is_reset: false },
    EngineRow { key: "directional_shadow_quality", label: "Sun Shadow Quality", choices: QUAL4, is_reset: true },
    EngineRow { key: "global_illumination_quality", label: "Global Illumination", choices: QUAL4, is_reset: true },
    EngineRow { key: "reflection_quality", label: "Reflection Quality", choices: QUAL4, is_reset: true },
    EngineRow { key: "shadow_soft_shadows", label: "Soft Shadows", choices: QUAL4, is_reset: true },
    EngineRow { key: "lighting_quality", label: "Lighting Quality", choices: QUAL4, is_reset: false },
    EngineRow { key: "water_quality", label: "Water Quality", choices: QUAL4, is_reset: false },
    EngineRow { key: "particle_quality", label: "Particle Quality", choices: QUAL4, is_reset: false },
    EngineRow { key: "grass_lod", label: "Grass Detail Distance", choices: LOD_SCALE, is_reset: false },
    EngineRow { key: "lod_scale", label: "Object LOD Distance", choices: LOD_SCALE, is_reset: false },
    EngineRow { key: "motion_blur", label: "Motion Blur", choices: BOOL2, is_reset: true },
];

const TAB0_ITEMS: &[Item] = &[
    Item::UpscalerBackend,
    Item::UpscalerQuality,
    Item::DlssPreset,
    Item::Sharpening,
    Item::Exposure,
    Item::FrameGen,
    Item::FrameGenBackend,
    Item::Reflex,
    Item::TextureDetail,
    Item::FpsCap,
    Item::MouseSens,
    Item::Hud,
    Item::Resolution,
    Item::DisplayMode,
    Item::ConsoleMode,
    Item::ButtonPrompts,
    Item::Vsync,
    Item::SaveAndRestart,
    Item::Resume,
];

const TAB1_ITEMS: &[Item] = &[
    Item::EnginePreset,
    Item::Engine("volumetrics_quality"),
    Item::Engine("rt_directional_shadows"),
    Item::Engine("rt_local_shadows"),
    Item::Engine("rt_dynamic_shadows"),
    Item::Engine("vrs_enabled"),
    Item::Engine("async_compute_enabled"),
    Item::Engine("directional_shadow_quality"),
    Item::Engine("global_illumination_quality"),
    Item::Engine("reflection_quality"),
    Item::Engine("shadow_soft_shadows"),
    Item::Engine("lighting_quality"),
    Item::Engine("water_quality"),
    Item::Engine("particle_quality"),
    Item::Engine("grass_lod"),
    Item::Engine("lod_scale"),
    Item::Engine("motion_blur"),
    Item::ResetEngineDefaults,
    Item::Resume,
];

const RESOLUTIONS: &[(u32, u32)] = &[
    (1920, 1080),
    (2560, 1440),
    (3440, 1440),
    (3840, 2160),
];
const FPS_CAPS: &[u32] = &[30, 40, 60, 90, 120];
const EXPOSURES: &[f64] = &[-1.5, -1.0, -0.5, -0.25, 0.0, 0.25, 0.5, 1.0, 1.5];

struct MenuState {
    initialized: bool,
    open: bool,
    swallow: bool,
    tab: usize,
    cursor: usize,
    scroll: usize,
    exposure_idx: usize,
    held: u32,
    repeat: Option<(u32, Instant)>,
    cfg: SavedConfig,
    needs_restart: bool,
    restart_reasons: Vec<&'static str>,
    status_note: String,
}

impl MenuState {
    fn active_items(&self) -> &'static [Item] {
        if self.tab == 0 { TAB0_ITEMS } else { TAB1_ITEMS }
    }
}

impl Default for MenuState {
    fn default() -> Self {
        Self {
            initialized: false,
            open: false,
            swallow: false,
            tab: 0,
            cursor: 0,
            scroll: 0,
            exposure_idx: 4, // 0.0 EV
            held: 0,
            repeat: None,
            cfg: SavedConfig::default(),
            needs_restart: false,
            restart_reasons: Vec::new(),
            status_note: String::new(),
        }
    }
}

static STATE: Mutex<Option<MenuState>> = Mutex::new(None);

fn current_engine_preset_idx() -> Option<usize> {
    let ov = crate::rage_settings::snapshot_overrides();
    let eq = |k: &str, want: Option<f64>| match (ov.get(k).copied(), want) {
        (None, None) => true,
        (Some(a), Some(b)) => (a - b).abs() < 1e-4,
        _ => false,
    };
    if ENGINE_ROWS.iter().all(|r| ov.get(r.key).is_none()) {
        return Some(0);
    }
    let is_dev_ultra = ENGINE_ROWS.iter().all(|r| {
        let want = match r.key {
            "volumetrics_quality"
            | "rt_directional_shadows"
            | "rt_local_shadows"
            | "directional_shadow_quality"
            | "global_illumination_quality"
            | "reflection_quality"
            | "shadow_soft_shadows"
            | "lighting_quality"
            | "water_quality"
            | "particle_quality" => Some(3.0),
            "rt_dynamic_shadows" => Some(1.0),
            "vrs_enabled" | "motion_blur" => Some(0.0),
            "grass_lod" | "lod_scale" => Some(2.0),
            _ => None,
        };
        eq(r.key, want)
    });
    if is_dev_ultra {
        return Some(1);
    }
    let is_high60 = ENGINE_ROWS.iter().all(|r| {
        let want = match r.key {
            "volumetrics_quality" => Some(1.0),
            "rt_local_shadows" => Some(0.0),
            "vrs_enabled" => Some(1.0),
            "directional_shadow_quality" => Some(2.0),
            "shadow_soft_shadows" => Some(1.0),
            "motion_blur" => Some(0.0),
            _ => None,
        };
        eq(r.key, want)
    });
    if is_high60 {
        return Some(2);
    }
    let is_maxfps = ENGINE_ROWS.iter().all(|r| {
        let want = match r.key {
            "volumetrics_quality" => Some(0.0),
            "rt_directional_shadows" => Some(0.0),
            "rt_local_shadows" => Some(0.0),
            "rt_dynamic_shadows" => Some(0.0),
            "vrs_enabled" => Some(1.0),
            "directional_shadow_quality" => Some(1.0),
            "shadow_soft_shadows" => Some(0.0),
            "lighting_quality" => Some(1.0),
            "water_quality" => Some(1.0),
            "particle_quality" => Some(1.0),
            "grass_lod" => Some(0.5),
            "lod_scale" => Some(0.75),
            "motion_blur" => Some(0.0),
            _ => None,
        };
        eq(r.key, want)
    });
    if is_maxfps {
        return Some(3);
    }
    None
}

fn mark_restart(st: &mut MenuState, what: &'static str) {
    st.needs_restart = true;
    if !st.restart_reasons.contains(&what) {
        st.restart_reasons.push(what);
    }
    st.status_note = format!(
        "{what} saved — select SAVE GAME & RESTART (or press R/Y) to apply"
    );
}

fn step_item(st: &mut MenuState, item: Item, delta: i32) {
    let is_amd = foxhunt_gpu::is_amd_adapter();
    match item {
        Item::UpscalerBackend => {
            let opts = ["Auto", "Dlss", "Fsr", "Taa2"];
            let idx = opts.iter().position(|&x| x == st.cfg.upscaler_backend).unwrap_or(0);
            let next = ((idx as i32 + delta).rem_euclid(opts.len() as i32)) as usize;
            st.cfg.upscaler_backend = opts[next].to_owned();
            let ask = match opts[next] {
                "Dlss" => Some(foxhunt_gpu::dlss::DLSS),
                "Fsr" => Some(foxhunt_gpu::dlss::FSR),
                "Taa2" => Some(foxhunt_gpu::dlss::OWN),
                _ => None,
            };
            foxhunt_gpu::dlss::ask_upscaler(ask);
            st.status_note = format!("Upscaler switched live: {}", foxhunt_gpu::dlss::status());
        }
        Item::UpscalerQuality => {
            let opts = ["Dlaa", "UltraQuality", "Quality", "Balanced", "Performance"];
            let scales = [1.0, 0.77, 2.0 / 3.0, 0.58, 0.50];
            let idx = opts.iter().position(|&x| x == st.cfg.upscaler).unwrap_or(2);
            let next = ((idx as i32 + delta).rem_euclid(opts.len() as i32)) as usize;
            st.cfg.upscaler = opts[next].to_owned();
            foxhunt_gpu::dlss::ask_scale(scales[next]);
            st.status_note = format!("Render scale set to {:.0}% (live)", scales[next] * 100.0);
        }
        Item::DlssPreset => {
            if is_amd {
                st.status_note = "DLSS preset applies to NVIDIA RTX GPUs (AMD uses FSR 3.1/4)".to_owned();
                return;
            }
            let opts = ["M", "K", "E"];
            let codes = [13u32, 11, 5];
            let idx = opts.iter().position(|&x| x == st.cfg.dlss_preset).unwrap_or(0);
            let next = ((idx as i32 + delta).rem_euclid(opts.len() as i32)) as usize;
            st.cfg.dlss_preset = opts[next].to_owned();
            foxhunt_gpu::dlss::ask_preset(codes[next]);
            st.status_note = format!("DLSS Preset {} applied live", opts[next]);
        }
        Item::Sharpening => {
            let pct = ((st.cfg.sharpness * 100.0).round() as i32 + delta * 10).clamp(0, 100);
            st.cfg.sharpness = pct as f32 / 100.0;
            foxhunt_gpu::sharpen::ask(f64::from(st.cfg.sharpness));
            st.status_note = format!("HDR Sharpening set to {pct}% (live)");
        }
        Item::Exposure => {
            let next = (st.exposure_idx as i32 + delta).clamp(0, (EXPOSURES.len() - 1) as i32) as usize;
            st.exposure_idx = next;
            let ev = EXPOSURES[next];
            foxhunt_gpu::planes::ask_exposure(ev);
            st.status_note = format!("Live Exposure set to {ev:+.2} EV");
        }
        Item::FrameGen => {
            let cur = if !st.cfg.frame_gen {
                0i32
            } else {
                (st.cfg.fg_multiplier.clamp(2, 4) - 1) as i32
            };
            let next = (cur + delta).rem_euclid(4) as u32;
            st.cfg.frame_gen = next > 0;
            if next > 0 {
                st.cfg.fg_multiplier = next + 1;
            }
            let got = foxhunt_gpu::dlssfg::ask(next);
            st.status_note = if next == 0 {
                "Frame Generation OFF (raw native FPS)".to_owned()
            } else {
                format!("Frame Gen {}x requested (active {}x)", next + 1, got + 1)
            };
        }
        Item::FrameGenBackend => {
            let opts = ["Auto", "Dlss", "Fsr", "Mvfg"];
            let idx = opts.iter().position(|&x| x == st.cfg.fg_backend).unwrap_or(0);
            let next = ((idx as i32 + delta).rem_euclid(opts.len() as i32)) as usize;
            st.cfg.fg_backend = opts[next].to_owned();
            let ask = match opts[next] {
                "Dlss" => Some(1),
                "Fsr" => Some(2),
                "Mvfg" => Some(3),
                _ => None,
            };
            foxhunt_gpu::dlssfg::ask_generator(ask);
            st.status_note = format!("Frame Gen backend: {} (live)", opts[next]);
        }
        Item::Reflex => {
            if is_amd {
                st.status_note = "NVIDIA Reflex is NVIDIA-only (use AMD Anti-Lag in Adrenalin)".to_owned();
                return;
            }
            let opts = ["Off", "On", "Boost"];
            let modes = [
                foxhunt_gpu::reflex::Mode::Off,
                foxhunt_gpu::reflex::Mode::On,
                foxhunt_gpu::reflex::Mode::Boost,
            ];
            let idx = opts.iter().position(|&x| x == st.cfg.reflex).unwrap_or(0);
            let next = ((idx as i32 + delta).rem_euclid(opts.len() as i32)) as usize;
            st.cfg.reflex = opts[next].to_owned();
            foxhunt_gpu::reflex::set(modes[next]);
            st.status_note = format!("NVIDIA Reflex: {} (live)", opts[next]);
        }
        Item::TextureDetail => {
            let opts = ["Ultra", "High", "Medium"];
            let idx = opts.iter().position(|&x| x == st.cfg.graphics_profile).unwrap_or(0);
            let next = ((idx as i32 + delta).rem_euclid(opts.len() as i32)) as usize;
            st.cfg.graphics_profile = opts[next].to_owned();
            foxhunt_gpu::cardmem::ask_texture_drop(next as u32);
            st.status_note = format!("Streamed texture detail: {} (live)", opts[next]);
        }
        Item::MouseSens => {
            let cur = (st.cfg.mouse_sens * 10.0).round() as i32;
            let next = (cur + delta).clamp(2, 30);
            st.cfg.mouse_sens = next as f32 / 10.0;
            let x100 = (next * 10) as u32;
            LAST_SENS_X100.store(x100, Ordering::Relaxed);
            if let Some(cb) = MOUSE_SENS_CB.get() {
                cb(x100);
            }
            st.status_note = format!("Mouse look sensitivity: {:.1}x (live)", st.cfg.mouse_sens);
        }
        Item::Hud => {
            // Cycle Mini -> Expanded -> Off -> Mini (in sync with F3).
            let next_mode = match foxhunt_gpu::foxhunt_hud::mode() {
                foxhunt_gpu::foxhunt_hud::MODE_MINI => {
                    if delta < 0 { foxhunt_gpu::foxhunt_hud::MODE_OFF } else { foxhunt_gpu::foxhunt_hud::MODE_FULL }
                }
                foxhunt_gpu::foxhunt_hud::MODE_FULL => {
                    if delta < 0 { foxhunt_gpu::foxhunt_hud::MODE_MINI } else { foxhunt_gpu::foxhunt_hud::MODE_OFF }
                }
                _ => {
                    if delta < 0 { foxhunt_gpu::foxhunt_hud::MODE_FULL } else { foxhunt_gpu::foxhunt_hud::MODE_MINI }
                }
            };
            foxhunt_gpu::foxhunt_hud::set_mode(next_mode);
            st.cfg.hud_enabled = next_mode != foxhunt_gpu::foxhunt_hud::MODE_OFF;
            st.status_note = format!(
                "Telemetry HUD: {} (press F3 anytime)",
                match next_mode {
                    foxhunt_gpu::foxhunt_hud::MODE_MINI => "Mini",
                    foxhunt_gpu::foxhunt_hud::MODE_FULL => "Expanded",
                    _ => "Off",
                }
            );
        }
        // Restart-required settings
        Item::Resolution => {
            let idx = RESOLUTIONS
                .iter()
                .position(|&(w, h)| w == st.cfg.width && h == st.cfg.height)
                .unwrap_or(1);
            let next = ((idx as i32 + delta).rem_euclid(RESOLUTIONS.len() as i32)) as usize;
            st.cfg.width = RESOLUTIONS[next].0;
            st.cfg.height = RESOLUTIONS[next].1;
            mark_restart(st, "Resolution");
        }
        Item::DisplayMode => {
            let opts = ["Borderless", "Fullscreen", "Windowed"];
            let idx = opts.iter().position(|&x| x == st.cfg.display_mode).unwrap_or(0);
            let next = ((idx as i32 + delta).rem_euclid(opts.len() as i32)) as usize;
            st.cfg.display_mode = opts[next].to_owned();
            let mode = match opts[next] {
                "Fullscreen" => foxhunt_gpu::DISPLAY_FULLSCREEN,
                "Windowed" => foxhunt_gpu::DISPLAY_WINDOWED,
                _ => foxhunt_gpu::DISPLAY_BORDERLESS,
            };
            foxhunt_gpu::set_display_mode(mode);
            st.status_note = format!("Display Mode: {} (live, Alt+Enter toggles)", opts[next]);
        }
        Item::ConsoleMode => {
            st.cfg.console_mode = if st.cfg.console_mode == "SeriesX" {
                "SeriesS".to_owned()
            } else {
                "SeriesX".to_owned()
            };
            mark_restart(st, "Console Profile");
        }
        Item::ButtonPrompts => {
            let opts = ["Auto", "PlayStation", "Keyboard", "Xbox"];
            let idx = opts.iter().position(|&x| x == st.cfg.prompt_style).unwrap_or(0);
            let next = ((idx as i32 + delta).rem_euclid(opts.len() as i32)) as usize;
            st.cfg.prompt_style = opts[next].to_owned();
            mark_restart(st, "Button Prompts");
        }
        Item::FpsCap => {
            let idx = FPS_CAPS.iter().position(|&c| c == st.cfg.fps_cap).unwrap_or(4);
            let next = ((idx as i32 + delta).rem_euclid(FPS_CAPS.len() as i32)) as usize;
            st.cfg.fps_cap = FPS_CAPS[next];
            let (live, _) = crate::rage_settings::set_override("frame_rate", Some(f64::from(st.cfg.fps_cap)));
            if live {
                st.status_note = format!("RAGE Frame-Rate Cap set to {} FPS (live)", st.cfg.fps_cap);
            } else {
                mark_restart(st, "FPS Cap");
            }
        }
        Item::Vsync => {
            st.cfg.vsync = !st.cfg.vsync;
            mark_restart(st, "VSync");
        }
        Item::EnginePreset => {
            // 0 = Series X Ultra (Default), 1 = Dev Ultra (Beyond Console), 2 = High 60+ (Balanced), 3 = Max Raw FPS
            let cur_idx = current_engine_preset_idx().unwrap_or(0);
            let next_idx = ((cur_idx as i32 + delta).rem_euclid(4)) as usize;
            let (name, batch): (&str, Vec<(&str, Option<f64>)>) = match next_idx {
                0 => (
                    "Series X Ultra (Default)",
                    ENGINE_ROWS.iter().map(|r| (r.key, None)).collect(),
                ),
                1 => (
                    "Dev Ultra (Beyond Console)",
                    ENGINE_ROWS
                        .iter()
                        .map(|r| {
                            let v = match r.key {
                                "volumetrics_quality"
                                | "rt_directional_shadows"
                                | "rt_local_shadows"
                                | "directional_shadow_quality"
                                | "global_illumination_quality"
                                | "reflection_quality"
                                | "shadow_soft_shadows"
                                | "lighting_quality"
                                | "water_quality"
                                | "particle_quality" => Some(3.0),
                                "rt_dynamic_shadows" => Some(1.0),
                                "vrs_enabled" | "motion_blur" => Some(0.0),
                                "grass_lod" | "lod_scale" => Some(2.0),
                                _ => None,
                            };
                            (r.key, v)
                        })
                        .collect(),
                ),
                2 => (
                    "High 60+ (Balanced)",
                    ENGINE_ROWS
                        .iter()
                        .map(|r| {
                            let v = match r.key {
                                "volumetrics_quality" => Some(1.0),
                                "rt_local_shadows" => Some(0.0),
                                "vrs_enabled" => Some(1.0),
                                "directional_shadow_quality" => Some(2.0),
                                "shadow_soft_shadows" => Some(1.0),
                                "motion_blur" => Some(0.0),
                                _ => None,
                            };
                            (r.key, v)
                        })
                        .collect(),
                ),
                _ => (
                    "Max Raw FPS (No Flicker)",
                    ENGINE_ROWS
                        .iter()
                        .map(|r| {
                            let v = match r.key {
                                "volumetrics_quality" => Some(0.0),
                                "rt_directional_shadows" => Some(0.0),
                                "rt_local_shadows" => Some(0.0),
                                "rt_dynamic_shadows" => Some(0.0),
                                "vrs_enabled" => Some(1.0),
                                "directional_shadow_quality" => Some(1.0),
                                "shadow_soft_shadows" => Some(0.0),
                                "lighting_quality" => Some(1.0),
                                "water_quality" => Some(1.0),
                                "particle_quality" => Some(1.0),
                                "grass_lod" => Some(0.5),
                                "lod_scale" => Some(0.75),
                                "motion_blur" => Some(0.0),
                                _ => None,
                            };
                            (r.key, v)
                        })
                        .collect(),
                ),
            };
            let live = crate::rage_settings::set_overrides_batch(&batch);
            st.status_note = if live {
                format!("Native RAGE preset '{name}' committed live (zero restart)")
            } else {
                mark_restart(st, "Engine Preset");
                format!("Native RAGE preset '{name}' saved for next start")
            };
        }
        Item::Engine(key) => {
            if let Some(row) = ENGINE_ROWS.iter().find(|r| r.key == key) {
                // Index 0 = Title Default (None), 1..=choices.len() = explicit choice
                let total = row.choices.len() + 1;
                let cur_idx = match crate::rage_settings::get_override(key) {
                    None => 0usize,
                    Some(v) => row
                        .choices
                        .iter()
                        .position(|&(_, cv)| (cv - v).abs() < 1e-4)
                        .map_or(0, |i| i + 1),
                };
                let next_idx = ((cur_idx as i32 + delta).rem_euclid(total as i32)) as usize;
                let (val_opt, val_name) = if next_idx == 0 {
                    (None, "Title Default")
                } else {
                    let (lbl, v) = row.choices[next_idx - 1];
                    (Some(v), lbl)
                };
                let (live, is_reset) = crate::rage_settings::set_override(key, val_opt);
                st.status_note = if live {
                    if is_reset {
                        format!("{}: {val_name} -> triggering RAGE live frame reset", row.label)
                    } else {
                        format!("{}: {val_name} applied live via RAGE SettingsManager", row.label)
                    }
                } else {
                    mark_restart(st, row.label);
                    format!("{}: {val_name} saved for next start", row.label)
                };
            }
        }
        Item::ResetEngineDefaults => {
            let batch: Vec<(&str, Option<f64>)> = ENGINE_ROWS.iter().map(|r| (r.key, None)).collect();
            let _ = crate::rage_settings::set_overrides_batch(&batch);
            st.status_note = "All native RAGE engine graphics reset to Title Default (live)".to_owned();
        }
        Item::SaveAndRestart | Item::Resume => {}
    }
    st.cfg.preset = "Custom".to_owned();
    let _ = save_config(&mut st.cfg);
}

fn trigger_save_and_restart(st: &mut MenuState) {
    if RESTART_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        return;
    }
    st.status_note = "Saving game data, pipeline cache & settings... Restarting!".to_owned();
    render_panel(st);

    // 1. Persist settings to yellowstone_launcher.json
    let _ = save_config(&mut st.cfg);
    // 2. Flush all local XGameSave containers + create backup snapshot on disk
    if let Some(flush) = FLUSH_SAVES_CB.get() {
        let count = flush();
        crate::log_msg(&format!(
            "[PAUSE-MENU] Flushed & backed up {count} local save file(s) before restart"
        ));
    }
    // 3. Persist D3D12 pipeline cache cleanly
    foxhunt_gpu::pipeline::save_pipeline_cache();

    // 4. Spawn detached relauncher (`YellowstoneLauncher.exe --relaunch <pid>`)
    let pid = std::process::id();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let launcher = exe_dir.join("YellowstoneLauncher.exe");
    let spawned = if launcher.is_file() {
        std::process::Command::new(&launcher)
            .args(["--relaunch", &pid.to_string()])
            .current_dir(&exe_dir)
            .spawn()
    } else {
        // Fallback: relaunch game_pc_native.exe directly via cmd delay
        let game = exe_dir.join("game_pc_native.exe");
        let work = if st.cfg.game_dir.is_empty() {
            std::env::current_dir().unwrap_or_else(|_| exe_dir.clone())
        } else {
            PathBuf::from(&st.cfg.game_dir)
        };
        std::process::Command::new("cmd")
            .args(["/C", "timeout", "/t", "1", "/nobreak", ">nul", "&&", "start", "", &game.display().to_string()])
            .current_dir(&work)
            .spawn()
    };

    match spawned {
        Ok(_) => {
            crate::log_msg(&format!(
                "[PAUSE-MENU] Spawned relaunch helper for PID {pid}; exiting cleanly to apply settings"
            ));
            // Give the OS 150ms to settle disk flushes before exiting cleanly.
            std::thread::sleep(Duration::from_millis(150));
            std::process::exit(0);
        }
        Err(e) => {
            RESTART_IN_PROGRESS.store(false, Ordering::SeqCst);
            st.status_note = format!("Restart failed ({e}) — settings saved, restart manually");
            render_panel(st);
        }
    }
}

fn item_display(st: &MenuState, item: Item) -> (&'static str, String, &'static str, Tone) {
    let is_amd = foxhunt_gpu::is_amd_adapter();
    match item {
        Item::UpscalerBackend => {
            let val = match st.cfg.upscaler_backend.as_str() {
                "Dlss" => "NVIDIA DLSS 4",
                "Fsr" => "AMD FSR 3.1 / 4",
                "Taa2" => "Title TAA2",
                _ => if is_amd { "Auto (AMD FSR)" } else { "Auto (DLSS 4)" },
            };
            ("Upscaler Backend", val.to_owned(), "LIVE", Tone::Now)
        }
        Item::UpscalerQuality => {
            let val = match st.cfg.upscaler.as_str() {
                "Dlaa" => "Native / DLAA (100%)",
                "UltraQuality" => "Ultra Quality (77%)",
                "Quality" => "Quality (67%)",
                "Balanced" => "Balanced (58%)",
                _ => "Performance (50%)",
            };
            ("Upscaler Quality", val.to_owned(), "LIVE", Tone::Now)
        }
        Item::DlssPreset => {
            let val = if is_amd {
                "N/A (AMD GPU)".to_owned()
            } else {
                format!("Preset {}", st.cfg.dlss_preset)
            };
            ("DLSS Model Preset", val, if is_amd { "NV" } else { "LIVE" }, if is_amd { Tone::Dim } else { Tone::Now })
        }
        Item::Sharpening => (
            "HDR Sharpening",
            format!("{}%", (st.cfg.sharpness * 100.0).round() as u32),
            "LIVE",
            Tone::Now,
        ),
        Item::Exposure => (
            "Exposure (EV)",
            format!("{:+.2} EV", EXPOSURES[st.exposure_idx]),
            "LIVE",
            Tone::Now,
        ),
        Item::FrameGen => {
            let val = if !st.cfg.frame_gen {
                "Off (Raw FPS)".to_owned()
            } else {
                format!("{}x Generated", st.cfg.fg_multiplier.clamp(2, 4))
            };
            ("Frame Generation", val, "LIVE", Tone::Now)
        }
        Item::FrameGenBackend => {
            let val = match st.cfg.fg_backend.as_str() {
                "Dlss" => "NVIDIA DLSS-FG",
                "Fsr" => "AMD FSR 3.1 FG",
                "Mvfg" => "MVFG (Universal)",
                _ => if is_amd { "Auto (FSR FG)" } else { "Auto (DLSS/MVFG)" },
            };
            ("Frame Gen Engine", val.to_owned(), "LIVE", Tone::Now)
        }
        Item::Reflex => {
            let val = if is_amd { "N/A (AMD GPU)" } else { st.cfg.reflex.as_str() };
            ("NVIDIA Reflex", val.to_owned(), if is_amd { "NV" } else { "LIVE" }, if is_amd { Tone::Dim } else { Tone::Now })
        }
        Item::TextureDetail => (
            "Texture Mip Detail",
            match st.cfg.graphics_profile.as_str() {
                "Medium" => "Medium (-2 Mips)".to_owned(),
                "High" => "High (-1 Mip)".to_owned(),
                _ => "Ultra (Full)".to_owned(),
            },
            "LIVE",
            Tone::Now,
        ),
        Item::MouseSens => (
            "Mouse Look Sens (F8)",
            format!("{:.1}x", st.cfg.mouse_sens),
            "LIVE",
            Tone::Now,
        ),
        Item::Hud => (
            "Telemetry HUD (F3)",
            match foxhunt_gpu::foxhunt_hud::mode() {
                foxhunt_gpu::foxhunt_hud::MODE_MINI => "Mini (F3)",
                foxhunt_gpu::foxhunt_hud::MODE_FULL => "Expanded (F3)",
                _ => "Off (F3)",
            }
            .to_owned(),
            "LIVE",
            Tone::Now,
        ),
        Item::Resolution => (
            "Output Resolution",
            format!("{}x{}", st.cfg.width, st.cfg.height),
            "RESTART",
            Tone::Later,
        ),
        Item::DisplayMode => (
            "Display Mode (Alt+Enter)",
            match st.cfg.display_mode.as_str() {
                "Fullscreen" => "Fullscreen (Topmost)",
                "Windowed" => "Windowed",
                _ => "Borderless Fullscreen",
            }
            .to_owned(),
            "LIVE",
            Tone::Now,
        ),
        Item::ConsoleMode => (
            "Console Fidelity",
            if st.cfg.console_mode == "SeriesS" {
                "Series S (High-FPS)"
            } else {
                "Series X (Full)"
            }
            .to_owned(),
            "RESTART",
            Tone::Later,
        ),
        Item::ButtonPrompts => (
            "Button Prompts",
            st.cfg.prompt_style.clone(),
            "RESTART",
            Tone::Later,
        ),
        Item::FpsCap => (
            "Frame-Rate Cap",
            format!("{} FPS", st.cfg.fps_cap),
            if crate::rage_settings::is_live() { "LIVE" } else { "RESTART" },
            if crate::rage_settings::is_live() { Tone::Now } else { Tone::Later },
        ),
        Item::Vsync => (
            "VSync",
            if st.cfg.vsync { "On" } else { "Off" }.to_owned(),
            "RESTART",
            Tone::Later,
        ),
        Item::EnginePreset => {
            let lbl = match current_engine_preset_idx() {
                Some(0) => "Series X Ultra (Default)",
                Some(1) => "Dev Ultra (Beyond Console)",
                Some(2) => "High 60+ (Balanced)",
                Some(3) => "Max Raw FPS",
                _ => "Custom",
            };
            let (tag, tone) = if crate::rage_settings::is_live() {
                ("RESET", Tone::Now)
            } else {
                ("RESTART", Tone::Later)
            };
            ("Quick Engine Preset", lbl.to_owned(), tag, tone)
        }
        Item::Engine(key) => {
            if let Some(row) = ENGINE_ROWS.iter().find(|r| r.key == key) {
                let val_str = match crate::rage_settings::get_override(key) {
                    Some(v) => row
                        .choices
                        .iter()
                        .find(|&&(_, cv)| (cv - v).abs() < 1e-4)
                        .map_or_else(|| format!("{v:.2}"), |&(lbl, _)| lbl.to_owned()),
                    None => match crate::rage_settings::get_title_default(key) {
                        Some(tv) => {
                            let tlbl = row
                                .choices
                                .iter()
                                .find(|&&(_, cv)| (cv - tv).abs() < 1e-4)
                                .map_or_else(|| format!("{tv:.1}"), |&(lbl, _)| lbl.to_owned());
                            format!("Title ({tlbl})")
                        }
                        None => "Title Default".to_owned(),
                    },
                };
                let (tag, tone) = if !crate::rage_settings::is_live() {
                    ("RESTART", Tone::Later)
                } else if row.is_reset {
                    ("RESET", Tone::Value)
                } else {
                    ("LIVE", Tone::Now)
                };
                (row.label, val_str, tag, tone)
            } else {
                (key, "?".to_owned(), "LIVE", Tone::Dim)
            }
        }
        Item::ResetEngineDefaults => (
            "Reset Engine to Title Defaults",
            "Enter / Cross / A".to_owned(),
            "LIVE",
            Tone::Value,
        ),
        Item::SaveAndRestart => (
            if st.needs_restart {
                ">> SAVE GAME & RESTART NOW <<"
            } else {
                "Save Game & Restart"
            },
            if st.needs_restart {
                "APPLY CHANGES".to_owned()
            } else {
                "Enter / Cross / A".to_owned()
            },
            if st.needs_restart { "READY" } else { "ACTION" },
            if st.needs_restart { Tone::Later } else { Tone::Value },
        ),
        Item::Resume => (
            "Resume Game",
            "Esc / Circle / B".to_owned(),
            "CLOSE",
            Tone::Dim,
        ),
    }
}

fn render_panel(st: &MenuState) {
    let gpu_name = foxhunt_gpu::adapter_name();
    let vendor_tag = if foxhunt_gpu::is_amd_adapter() {
        "AMD RADEON · FSR READY"
    } else {
        "NVIDIA RTX · DLSS 4"
    };
    let mut rows = Vec::new();
    rows.push(Row {
        band: Band::Title,
        spans: vec![
            Span {
                column: 2,
                text: "YELLOWSTONE PAUSE & SETTINGS MENU".to_owned(),
                tone: Tone::Heading,
            },
            Span {
                column: 44,
                text: format!("{gpu_name} ({vendor_tag})"),
                tone: Tone::Value,
            },
        ],
    });
    let tab_bar = if st.tab == 0 {
        "[1/2 DISPLAY & UPSCALING]   2/2 RAGE ENGINE GRAPHICS   (Tab / L1 / R1)"
    } else {
        " 1/2 DISPLAY & UPSCALING   [2/2 RAGE ENGINE GRAPHICS]  (Tab / L1 / R1)"
    };
    rows.push(Row {
        band: Band::Plain,
        spans: vec![Span {
            column: 2,
            text: tab_bar.to_owned(),
            tone: Tone::Heading,
        }],
    });
    rows.push(Row {
        band: Band::Plain,
        spans: vec![Span {
            column: 2,
            text: "Up/Down: Select   Left/Right: Adjust   Tab/LB/RB: Page   F10/Esc/B: Close".to_owned(),
            tone: Tone::Dim,
        }],
    });
    rows.push(Row { band: Band::Rule, spans: Vec::new() });

    const VISIBLE: usize = 13;
    let items = st.active_items();
    let end = (st.scroll + VISIBLE).min(items.len());
    for idx in st.scroll..end {
        let item = items[idx];
        let (label, val, tag, tag_tone) = item_display(st, item);
        let selected = idx == st.cursor;
        let is_restart_btn = item == Item::SaveAndRestart && st.needs_restart;
        rows.push(Row {
            band: if selected { Band::Selected } else { Band::Plain },
            spans: vec![
                Span {
                    column: 2,
                    text: if selected { format!("> {label}") } else { format!("  {label}") },
                    tone: if is_restart_btn {
                        Tone::Later
                    } else if selected {
                        Tone::Heading
                    } else {
                        Tone::Text
                    },
                },
                Span {
                    column: 35,
                    text: if matches!(item, Item::SaveAndRestart | Item::Resume | Item::ResetEngineDefaults) {
                        val
                    } else if selected {
                        format!("< {val} >")
                    } else {
                        val
                    },
                    tone: if is_restart_btn { Tone::Later } else { Tone::Value },
                },
                Span {
                    column: 64,
                    text: format!("[{tag}]"),
                    tone: tag_tone,
                },
            ],
        });
    }

    rows.push(Row { band: Band::Rule, spans: Vec::new() });
    if st.needs_restart {
        rows.push(Row {
            band: Band::Plain,
            spans: vec![Span {
                column: 2,
                text: format!(
                    "RESTART NEEDED ({}) — Press R/Y or select SAVE GAME & RESTART",
                    st.restart_reasons.join(", ")
                ),
                tone: Tone::Later,
            }],
        });
    }
    let note = if st.status_note.is_empty() {
        format!(
            "Live Upscaler: {} | FG: {}",
            foxhunt_gpu::dlss::status(),
            {
                let fg = foxhunt_gpu::dlssfg::status();
                if fg.is_empty() { "Off (Raw FPS)".to_owned() } else { fg }
            }
        )
    } else {
        st.status_note.clone()
    };
    rows.push(Row {
        band: Band::Plain,
        spans: vec![Span {
            column: 2,
            text: note,
            tone: Tone::Dim,
        }],
    });

    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

/// Polled each input frame from `pc_platform.cpp`.
/// Returns `1` while the menu is open (or swallowing button release after close)
/// so the game ignores navigation inputs; returns `0` during normal gameplay.
pub fn poll(actions: u32) -> u32 {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(MenuState::default);
    if !st.initialized {
        st.cfg = load_config_with_env();
        st.initialized = true;
    }

    let pressed = actions & !st.held;
    let now = Instant::now();
    let dirs = actions & (ACT_UP | ACT_DOWN | ACT_LEFT | ACT_RIGHT);
    let mut step = pressed;
    if dirs != 0 {
        match st.repeat {
            Some((prev, next_at)) if prev == dirs => {
                if now >= next_at {
                    step |= dirs;
                    st.repeat = Some((dirs, now + REPEAT_EVERY));
                }
            }
            _ => {
                st.repeat = Some((dirs, now + REPEAT_AFTER));
            }
        }
    } else {
        st.repeat = None;
    }
    st.held = actions;

    if st.swallow {
        if actions == 0 {
            st.swallow = false;
            return 0;
        }
        return 1;
    }

    if !st.open {
        if pressed & ACT_TOGGLE != 0 {
            st.open = true;
            MENU_OPEN.store(true, Ordering::Release);
            st.status_note.clear();
            render_panel(st);
            return 1;
        }
        return 0;
    }

    // Menu is open
    if pressed & (ACT_TOGGLE | ACT_BACK) != 0 {
        st.open = false;
        st.swallow = actions != 0;
        MENU_OPEN.store(false, Ordering::Release);
        overlay::hide();
        return 1;
    }

    if st.needs_restart && (pressed & ACT_RESTART_KEY != 0) {
        trigger_save_and_restart(st);
        return 1;
    }

    let mut dirty = false;
    if pressed & (ACT_PREV_PAGE | ACT_NEXT_PAGE) != 0 {
        st.tab = 1 - st.tab;
        st.cursor = 0;
        st.scroll = 0;
        dirty = true;
    }
    let items = st.active_items();
    if step & ACT_UP != 0 {
        st.cursor = if st.cursor == 0 { items.len() - 1 } else { st.cursor - 1 };
        dirty = true;
    }
    if step & ACT_DOWN != 0 {
        st.cursor = (st.cursor + 1) % items.len();
        dirty = true;
    }
    const VISIBLE: usize = 13;
    if st.cursor < st.scroll {
        st.scroll = st.cursor;
    } else if st.cursor >= st.scroll + VISIBLE {
        st.scroll = st.cursor + 1 - VISIBLE;
    }

    let cur_item = items[st.cursor];
    if step & ACT_LEFT != 0 {
        step_item(st, cur_item, -1);
        dirty = true;
    } else if step & ACT_RIGHT != 0 {
        step_item(st, cur_item, 1);
        dirty = true;
    } else if pressed & ACT_CONFIRM != 0 {
        match cur_item {
            Item::SaveAndRestart => {
                trigger_save_and_restart(st);
                return 1;
            }
            Item::Resume => {
                st.open = false;
                st.swallow = actions != 0;
                MENU_OPEN.store(false, Ordering::Release);
                overlay::hide();
                return 1;
            }
            _ => {
                step_item(st, cur_item, 1);
                dirty = true;
            }
        }
    }

    if dirty {
        render_panel(st);
    }
    1
}

// ===========================================================================
// Shared Live State Accessors for `YellowstoneModApi` (`mod_loader.rs`)
// ===========================================================================

fn with_state<R>(f: impl FnOnce(&mut MenuState) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(MenuState::default);
    if !st.initialized {
        st.cfg = load_config_with_env();
        st.initialized = true;
    }
    f(st)
}

pub(crate) fn api_get_display_mode() -> u32 {
    with_state(|st| match st.cfg.display_mode.as_str() {
        "Windowed" => 0,
        "Fullscreen" => 2,
        _ => 1,
    })
}

pub(crate) fn api_set_display_mode(mode: u32) {
    with_state(|st| {
        let (label, gpu_mode) = match mode {
            0 => ("Windowed", foxhunt_gpu::DISPLAY_WINDOWED),
            2 => ("Fullscreen", foxhunt_gpu::DISPLAY_FULLSCREEN),
            _ => ("Borderless", foxhunt_gpu::DISPLAY_BORDERLESS),
        };
        st.cfg.display_mode = label.to_owned();
        foxhunt_gpu::set_display_mode(gpu_mode);
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_sync_hud_enabled(enabled: bool) {
    with_state(|st| {
        st.cfg.hud_enabled = enabled;
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_get_upscaler_backend() -> u32 {
    with_state(|st| match st.cfg.upscaler_backend.as_str() {
        "Dlss" => 1,
        "Fsr" => 2,
        "Taa2" => 3,
        _ => 0,
    })
}

pub(crate) fn api_set_upscaler_backend(backend: u32) {
    with_state(|st| {
        let (name, ask) = match backend {
            1 => ("Dlss", Some(foxhunt_gpu::dlss::DLSS)),
            2 => ("Fsr", Some(foxhunt_gpu::dlss::FSR)),
            3 => ("Taa2", Some(foxhunt_gpu::dlss::OWN)),
            _ => ("Auto", None),
        };
        st.cfg.upscaler_backend = name.to_owned();
        foxhunt_gpu::dlss::ask_upscaler(ask);
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_get_upscaler_scale() -> f32 {
    with_state(|st| match st.cfg.upscaler.as_str() {
        "Dlaa" => 1.0,
        "UltraQuality" => 0.77,
        "Quality" => 0.67,
        "Balanced" => 0.58,
        "Performance" => 0.50,
        _ => 0.67,
    })
}

pub(crate) fn api_set_upscaler_scale(scale: f32) {
    let clamped = scale.clamp(0.50, 1.00);
    with_state(|st| {
        st.cfg.upscaler = if clamped >= 0.95 {
            "Dlaa"
        } else if clamped >= 0.72 {
            "UltraQuality"
        } else if clamped >= 0.62 {
            "Quality"
        } else if clamped >= 0.54 {
            "Balanced"
        } else {
            "Performance"
        }
        .to_owned();
        foxhunt_gpu::dlss::ask_scale(f64::from(clamped));
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_get_dlss_preset() -> u32 {
    with_state(|st| match st.cfg.dlss_preset.as_str() {
        "K" => 1,
        "J" => 2,
        "L" => 3,
        "E" => 4,
        _ => 0,
    })
}

pub(crate) fn api_set_dlss_preset(preset_idx: u32) {
    with_state(|st| {
        let (name, code) = match preset_idx {
            1 => ("K", 11u32),
            2 => ("J", 10u32),
            3 => ("L", 12u32),
            4 => ("E", 5u32),
            _ => ("M", 13u32),
        };
        st.cfg.dlss_preset = name.to_owned();
        foxhunt_gpu::dlss::ask_preset(code);
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_get_sharpness() -> f32 {
    with_state(|st| st.cfg.sharpness)
}

pub(crate) fn api_set_sharpness(sharpness: f32) {
    let s = sharpness.clamp(0.0, 0.50);
    with_state(|st| {
        st.cfg.sharpness = s;
        foxhunt_gpu::sharpen::ask(f64::from(s));
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_get_frame_gen() -> u32 {
    with_state(|st| {
        if !st.cfg.frame_gen {
            0
        } else {
            st.cfg.fg_multiplier.clamp(2, 4) - 1
        }
    })
}

pub(crate) fn api_set_frame_gen(extra_frames: u32) -> u32 {
    let count = extra_frames.min(3);
    with_state(|st| {
        st.cfg.frame_gen = count > 0;
        if count > 0 {
            st.cfg.fg_multiplier = count + 1;
        }
        let got = foxhunt_gpu::dlssfg::ask(count);
        let _ = save_config(&mut st.cfg);
        got
    })
}

pub(crate) fn api_get_fg_backend() -> u32 {
    with_state(|st| match st.cfg.fg_backend.as_str() {
        "Dlss" => 1,
        "Fsr" => 2,
        "Mvfg" => 3,
        _ => 0,
    })
}

pub(crate) fn api_set_fg_backend(backend: u32) {
    with_state(|st| {
        let (name, ask) = match backend {
            1 => ("Dlss", Some(1u32)),
            2 => ("Fsr", Some(2u32)),
            3 => ("Mvfg", Some(3u32)),
            _ => ("Auto", None),
        };
        st.cfg.fg_backend = name.to_owned();
        foxhunt_gpu::dlssfg::ask_generator(ask);
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_get_reflex() -> u32 {
    with_state(|st| match st.cfg.reflex.as_str() {
        "On" => 1,
        "Boost" => 2,
        _ => 0,
    })
}

pub(crate) fn api_set_reflex(mode: u32) {
    if foxhunt_gpu::is_amd_adapter() {
        return;
    }
    with_state(|st| {
        let (name, m) = match mode {
            1 => ("On", foxhunt_gpu::reflex::Mode::On),
            2 => ("Boost", foxhunt_gpu::reflex::Mode::Boost),
            _ => ("Off", foxhunt_gpu::reflex::Mode::Off),
        };
        st.cfg.reflex = name.to_owned();
        foxhunt_gpu::reflex::set(m);
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_get_texture_detail() -> u32 {
    with_state(|st| match st.cfg.graphics_profile.as_str() {
        "High" => 1,
        "Medium" => 2,
        _ => 0,
    })
}

pub(crate) fn api_set_texture_detail(drop_level: u32) {
    let drop_clamped = drop_level.min(2);
    with_state(|st| {
        st.cfg.graphics_profile = match drop_clamped {
            1 => "High",
            2 => "Medium",
            _ => "Ultra",
        }
        .to_owned();
        foxhunt_gpu::cardmem::ask_texture_drop(drop_clamped);
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_get_vram_budget_mb() -> u32 {
    with_state(|st| st.cfg.vram_cap_mb)
}

pub(crate) fn api_set_vram_budget_mb(mb: u32) {
    with_state(|st| {
        st.cfg.vram_cap_mb = mb;
        let bytes = if mb == 0 { None } else { Some(u64::from(mb) * 1024 * 1024) };
        foxhunt_gpu::cardmem::ask(bytes);
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_get_mouse_sens_x100() -> u32 {
    with_state(|st| (st.cfg.mouse_sens * 100.0).round().clamp(20.0, 300.0) as u32)
}

pub(crate) fn api_set_mouse_sens_x100(x100: u32) {
    let c = x100.clamp(20, 300);
    with_state(|st| {
        st.cfg.mouse_sens = c as f32 / 100.0;
        LAST_SENS_X100.store(c, Ordering::Relaxed);
        if let Some(cb) = MOUSE_SENS_CB.get() {
            cb(c);
        }
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_persist_config() {
    with_state(|st| {
        st.cfg.engine = crate::rage_settings::snapshot_overrides();
        let _ = save_config(&mut st.cfg);
    });
}

pub(crate) fn api_save_and_restart() {
    with_state(|st| {
        st.cfg.engine = crate::rage_settings::snapshot_overrides();
        trigger_save_and_restart(st);
    });
}

pub(crate) fn api_current_preset() -> i32 {
    current_engine_preset_idx().map_or(-1, |i| i as i32)
}

pub(crate) fn api_apply_preset(preset_id: u32) {
    let batch: Vec<(&str, Option<f64>)> = match preset_id {
        0 => ENGINE_ROWS.iter().map(|r| (r.key, None)).collect(),
        1 => ENGINE_ROWS
            .iter()
            .map(|r| {
                let v = match r.key {
                    "volumetrics_quality"
                    | "rt_directional_shadows"
                    | "rt_local_shadows"
                    | "directional_shadow_quality"
                    | "global_illumination_quality"
                    | "reflection_quality"
                    | "shadow_soft_shadows"
                    | "lighting_quality"
                    | "water_quality"
                    | "particle_quality" => Some(3.0),
                    "rt_dynamic_shadows" => Some(1.0),
                    "vrs_enabled" | "motion_blur" => Some(0.0),
                    "grass_lod" | "lod_scale" => Some(2.0),
                    _ => None,
                };
                (r.key, v)
            })
            .collect(),
        2 => ENGINE_ROWS
            .iter()
            .map(|r| {
                let v = match r.key {
                    "volumetrics_quality" => Some(1.0),
                    "rt_local_shadows" => Some(0.0),
                    "vrs_enabled" => Some(1.0),
                    "directional_shadow_quality" => Some(2.0),
                    "shadow_soft_shadows" => Some(1.0),
                    "motion_blur" => Some(0.0),
                    _ => None,
                };
                (r.key, v)
            })
            .collect(),
        _ => ENGINE_ROWS
            .iter()
            .map(|r| {
                let v = match r.key {
                    "volumetrics_quality" => Some(0.0),
                    "rt_directional_shadows" => Some(0.0),
                    "rt_local_shadows" => Some(0.0),
                    "rt_dynamic_shadows" => Some(0.0),
                    "vrs_enabled" => Some(1.0),
                    "directional_shadow_quality" => Some(1.0),
                    "shadow_soft_shadows" => Some(0.0),
                    "lighting_quality" => Some(1.0),
                    "water_quality" => Some(1.0),
                    "particle_quality" => Some(1.0),
                    "grass_lod" => Some(0.5),
                    "lod_scale" => Some(0.75),
                    "motion_blur" => Some(0.0),
                    _ => None,
                };
                (r.key, v)
            })
            .collect(),
    };
    let _ = crate::rage_settings::set_overrides_batch(&batch);
    api_persist_config();
}
