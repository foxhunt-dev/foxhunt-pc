//! Yellowstone PC Settings Mod (`mods\yellowstone_pc_settings.dll`).
//!
//! First-party native mod built strictly against `yellowstone-mod-sdk` (ABI v1).
//! Registers three native categories directly inside GTA VI's Pause Menu -> Settings:
//! 1. `PC Graphics` — Presets (incl. Dev Ultra), Display Mode, Upscaler (DLSS 4 / AMD FSR / TAA2),
//!    DLSS Preset, NIS Sharpness, Frame Generation, Reflex, Texture Detail, HUD Mode, Save & Restart.
//! 2. `Advanced Graphics` — All live RAGE `0x6F8` engine graphics knobs + Reset All Defaults.
//! 3. `PC System` — Mouse Look Sensitivity, VRAM Budget, and Save & Restart.

use std::ffi::{CString, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use yellowstone_mod_sdk::{
    HUD_EXPANDED, HUD_MINI, HUD_OFF, MENU_PAGE_DISPLAY, MENU_PAGE_UI, RageSettingChoice,
    RageSettingDesc, YELLOWSTONE_MOD_API_VERSION, YellowstoneModApi, YellowstoneModInfo,
};

static API: OnceLock<&'static YellowstoneModApi> = OnceLock::new();
static CAT_PC_GFX: AtomicU32 = AtomicU32::new(0);
static CAT_ADV_GFX: AtomicU32 = AtomicU32::new(0);

static MOD_INFO: YellowstoneModInfo = YellowstoneModInfo {
    abi_version: YELLOWSTONE_MOD_API_VERSION,
    name: c"Yellowstone PC Settings".as_ptr(),
    version: c"1.0.0".as_ptr(),
    author: c"Yellowstone Team".as_ptr(),
    description: c"Native GTA VI Pause Menu -> Settings integration for PC Graphics, RAGE Engine, and Controls".as_ptr(),
};

#[unsafe(no_mangle)]
pub unsafe extern "C" fn yellowstone_mod_info() -> *const YellowstoneModInfo {
    &MOD_INFO
}

fn api() -> &'static YellowstoneModApi {
    API.get().expect("yellowstone_pc_settings not initialized")
}

// ---------------------------------------------------------------------------
// Curated Graphics Preset Row (shared across PC Graphics & Advanced Graphics)
// ---------------------------------------------------------------------------

const PRESET_CHOICES: &[&str] = &[
    "Series X Ultra (Default)",
    "Dev Ultra (Beyond Console)",
    "High 60+ (Balanced)",
    "Max Raw FPS",
    "Custom",
];

unsafe extern "C" fn get_preset(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let p = unsafe { (api().rage_current_preset)() };
    if p < 0 {
        unsafe { *out_mod = 1 };
        4
    } else {
        unsafe { *out_mod = u8::from(p != 0) };
        p as u32
    }
}

unsafe extern "C" fn set_preset(_ud: *mut c_void, idx: u32) {
    if idx <= 3 {
        unsafe {
            (api().rage_apply_preset)(idx);
            (api().menu_refresh)(0);
        }
    }
}

// ---------------------------------------------------------------------------
// PC Display, Upscaler, Frame Gen, Reflex, HUD, Controls Callbacks
// ---------------------------------------------------------------------------

unsafe extern "C" fn get_display_mode(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let m = unsafe { (api().get_display_mode)() };
    // Menu order: 0=Borderless Fullscreen, 1=Fullscreen, 2=Windowed
    let idx = match m {
        2 => 1,
        0 => 2,
        _ => 0,
    };
    unsafe { *out_mod = u8::from(idx != 0) };
    idx
}

unsafe extern "C" fn set_display_mode(_ud: *mut c_void, idx: u32) {
    let m = match idx {
        1 => 2, // Fullscreen
        2 => 0, // Windowed
        _ => 1, // Borderless
    };
    unsafe { (api().set_display_mode)(m) };
}

unsafe extern "C" fn get_upscaler_backend(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let b = unsafe { (api().get_upscaler_backend)() };
    unsafe { *out_mod = u8::from(b != 0) };
    b.min(3)
}

unsafe extern "C" fn set_upscaler_backend(_ud: *mut c_void, idx: u32) {
    unsafe { (api().set_upscaler_backend)(idx.min(3)) };
}

const SCALES: &[f32] = &[1.00, 0.77, 0.67, 0.58, 0.50];

unsafe extern "C" fn get_upscaler_scale(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let s = unsafe { (api().get_upscaler_scale)() };
    let idx = if s >= 0.95 {
        0
    } else if s >= 0.72 {
        1
    } else if s >= 0.62 {
        2
    } else if s >= 0.54 {
        3
    } else {
        4
    };
    unsafe { *out_mod = u8::from(idx != 2) };
    idx
}

unsafe extern "C" fn set_upscaler_scale(_ud: *mut c_void, idx: u32) {
    let s = SCALES.get(idx as usize).copied().unwrap_or(0.67);
    unsafe { (api().set_upscaler_scale)(s) };
}

unsafe extern "C" fn get_dlss_preset(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let p = unsafe { (api().get_dlss_preset)() };
    unsafe { *out_mod = u8::from(p != 0) };
    p.min(4)
}

unsafe extern "C" fn set_dlss_preset(_ud: *mut c_void, idx: u32) {
    unsafe { (api().set_dlss_preset)(idx.min(4)) };
}

const SHARPNESS_STEPS: &[f32] = &[0.00, 0.10, 0.20, 0.30, 0.40, 0.50];

unsafe extern "C" fn get_sharpness(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let s = unsafe { (api().get_sharpness)() };
    let idx = ((s * 10.0).round() as i32).clamp(0, 5) as u32;
    unsafe { *out_mod = u8::from(idx != 2) };
    idx
}

unsafe extern "C" fn set_sharpness(_ud: *mut c_void, idx: u32) {
    let s = SHARPNESS_STEPS.get(idx as usize).copied().unwrap_or(0.20);
    unsafe { (api().set_sharpness)(s) };
}

unsafe extern "C" fn get_fg(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let f = unsafe { (api().get_frame_gen)() };
    unsafe { *out_mod = u8::from(f != 0) };
    f.min(3)
}

unsafe extern "C" fn set_fg(_ud: *mut c_void, idx: u32) {
    let _ = unsafe { (api().set_frame_gen)(idx.min(3)) };
}

unsafe extern "C" fn get_fg_backend(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let b = unsafe { (api().get_fg_backend)() };
    unsafe { *out_mod = u8::from(b != 0) };
    b.min(3)
}

unsafe extern "C" fn set_fg_backend(_ud: *mut c_void, idx: u32) {
    unsafe { (api().set_fg_backend)(idx.min(3)) };
}

unsafe extern "C" fn get_reflex(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let r = unsafe { (api().get_reflex)() };
    unsafe { *out_mod = u8::from(r != 0) };
    r.min(2)
}

unsafe extern "C" fn set_reflex(_ud: *mut c_void, idx: u32) {
    unsafe { (api().set_reflex)(idx.min(2)) };
}

unsafe extern "C" fn get_tex_detail(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let t = unsafe { (api().get_texture_detail)() };
    unsafe { *out_mod = u8::from(t != 0) };
    t.min(2)
}

unsafe extern "C" fn set_tex_detail(_ud: *mut c_void, idx: u32) {
    unsafe { (api().set_texture_detail)(idx.min(2)) };
}

unsafe extern "C" fn get_hud(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    // Menu order: 0=Mini, 1=Expanded, 2=Off
    let m = unsafe { (api().get_hud_mode)() };
    let idx = match m {
        HUD_MINI => 0,
        HUD_EXPANDED => 1,
        _ => 2,
    };
    unsafe { *out_mod = u8::from(idx != 0) };
    idx
}

unsafe extern "C" fn set_hud(_ud: *mut c_void, idx: u32) {
    let m = match idx {
        0 => HUD_MINI,
        1 => HUD_EXPANDED,
        _ => HUD_OFF,
    };
    unsafe { (api().set_hud_mode)(m) };
}

const SENS_STEPS: &[u32] = &[40, 60, 80, 100, 120, 150, 180, 220, 260, 300];

unsafe extern "C" fn get_mouse_sens(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let cur = unsafe { (api().get_mouse_sens_x100)() };
    let idx = SENS_STEPS
        .iter()
        .enumerate()
        .min_by_key(|&(_, &v)| v.abs_diff(cur))
        .map_or(3, |(i, _)| i as u32);
    unsafe { *out_mod = u8::from(idx != 3) };
    idx
}

unsafe extern "C" fn set_mouse_sens(_ud: *mut c_void, idx: u32) {
    let v = SENS_STEPS.get(idx as usize).copied().unwrap_or(100);
    unsafe { (api().set_mouse_sens_x100)(v) };
}

const VRAM_CAPS_MB: &[u32] = &[0, 8192, 10240, 12288, 16384, 20480, 24576];

unsafe extern "C" fn get_vram_cap(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let cur = unsafe { (api().get_vram_budget_mb)() };
    let idx = VRAM_CAPS_MB
        .iter()
        .enumerate()
        .min_by_key(|&(_, &v)| v.abs_diff(cur))
        .map_or(0, |(i, _)| i as u32);
    unsafe { *out_mod = u8::from(idx != 0) };
    idx
}

unsafe extern "C" fn set_vram_cap(_ud: *mut c_void, idx: u32) {
    let v = VRAM_CAPS_MB.get(idx as usize).copied().unwrap_or(0);
    unsafe { (api().set_vram_budget_mb)(v) };
}

unsafe extern "C" fn get_action_ready(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    unsafe { *out_mod = 0 };
    0
}

unsafe extern "C" fn set_reset_engine(_ud: *mut c_void, idx: u32) {
    if idx != 0 {
        unsafe {
            (api().rage_setting_reset_all)();
            (api().menu_refresh)(0);
        }
    }
}

unsafe extern "C" fn set_save_restart(_ud: *mut c_void, idx: u32) {
    if idx != 0 {
        unsafe { (api().save_and_restart)() };
    }
}

// ---------------------------------------------------------------------------
// Dynamic RAGE `0x6F8` Engine Setting Row Binding
// ---------------------------------------------------------------------------

struct EngineRowCtx {
    key: CString,
    values: Vec<f64>,
}

unsafe extern "C" fn get_engine_row(ud: *mut c_void, out_mod: *mut u8) -> u32 {
    if ud.is_null() {
        return 0;
    }
    let ctx = unsafe { &*(ud as *const EngineRowCtx) };
    let mut val = 0.0f64;
    let mut is_ov = 0u8;
    let ok = unsafe { (api().rage_setting_get)(ctx.key.as_ptr(), &mut val, &mut is_ov) };
    unsafe { *out_mod = is_ov };
    if ok == 0 || is_ov == 0 {
        return 0; // Index 0 = "Title Default"
    }
    ctx.values
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| (*a - val).abs().total_cmp(&(*b - val).abs()))
        .map_or(0, |(i, _)| (i + 1) as u32)
}

unsafe extern "C" fn set_engine_row(ud: *mut c_void, idx: u32) {
    if ud.is_null() {
        return;
    }
    let ctx = unsafe { &*(ud as *const EngineRowCtx) };
    if idx == 0 {
        unsafe { (api().rage_setting_reset)(ctx.key.as_ptr()) };
    } else if let Some(&v) = ctx.values.get((idx - 1) as usize) {
        unsafe { (api().rage_setting_set)(ctx.key.as_ptr(), v) };
    }
    unsafe {
        (api().menu_refresh)(CAT_PC_GFX.load(Ordering::Relaxed));
        (api().menu_refresh)(CAT_ADV_GFX.load(Ordering::Relaxed));
    }
}

/// Curated RAGE `0x6F8` engine settings surfaced in `Advanced Graphics` (live-safe + high-impact).
const ADV_ENGINE_KEYS: &[(&str, &str, u32)] = &[
    ("volumetrics_quality", "Lighting & Ray Tracing", 2),
    ("rt_directional_shadows", "Lighting & Ray Tracing", 2),
    ("rt_local_shadows", "Lighting & Ray Tracing", 2),
    ("rt_dynamic_shadows", "Lighting & Ray Tracing", 2),
    ("global_illumination_quality", "Lighting & Ray Tracing", 2),
    ("reflection_quality", "Lighting & Ray Tracing", 2),
    ("directional_shadow_quality", "Shadows & Environment", 3),
    ("shadow_soft_shadows", "Shadows & Environment", 3),
    ("lighting_quality", "Shadows & Environment", 3),
    ("water_quality", "Shadows & Environment", 3),
    ("particle_quality", "Shadows & Environment", 3),
    ("clouds_quality", "Shadows & Environment", 3),
    ("grass_lod", "World Detail & Performance", 4),
    ("lod_scale", "World Detail & Performance", 4),
    ("vrs_enabled", "World Detail & Performance", 4),
    ("async_compute_enabled", "World Detail & Performance", 4),
    ("motion_blur", "World Detail & Performance", 4),
    ("frame_rate", "World Detail & Performance", 4),
];

#[unsafe(no_mangle)]
pub unsafe extern "C" fn yellowstone_mod_init(api_ptr: *const YellowstoneModApi) -> i32 {
    if api_ptr.is_null() {
        return -1;
    }
    // SAFETY: host guarantees `api_ptr` lives for the entire process lifetime.
    let host: &'static YellowstoneModApi = unsafe { &*api_ptr };
    if host.api_version < YELLOWSTONE_MOD_API_VERSION {
        return -2;
    }
    let _ = API.set(host);

    // ── Category 1: PC Graphics ────────────────────────────────────────────
    let cat_gfx = host.register_category("PC Graphics", MENU_PAGE_DISPLAY);
    CAT_PC_GFX.store(cat_gfx, Ordering::Relaxed);
    if cat_gfx != 0 {
        host.register_row(
            cat_gfx,
            "Quality Preset",
            1,
            "Graphics Preset",
            "One-click native RAGE engine quality preset (live, zero restart). Dev Ultra maxes RT, shadows, volumetrics, and LODs.",
            PRESET_CHOICES,
            get_preset,
            set_preset,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Display & Upscaling",
            2,
            "Display Mode",
            "Switch live between Borderless Fullscreen, Fullscreen (Topmost), and Windowed (Alt+Enter also toggles anytime).",
            &["Borderless Fullscreen", "Fullscreen", "Windowed"],
            get_display_mode,
            set_display_mode,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Display & Upscaling",
            2,
            "Upscaler Backend",
            "Select Auto (DLSS 4 on NVIDIA, FSR 3.1 on AMD), NVIDIA DLSS 4, AMD FSR 3.1, or Native TAA2.",
            &["Auto (Recommended)", "NVIDIA DLSS 4", "AMD FSR 3.1", "Native TAA2"],
            get_upscaler_backend,
            set_upscaler_backend,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Display & Upscaling",
            2,
            "Upscaler Quality",
            "Internal render resolution scale for DLSS 4 / AMD FSR 3.1 (applies live).",
            &[
                "DLAA / Native (100%)",
                "Ultra Quality (77%)",
                "Quality (67%)",
                "Balanced (58%)",
                "Performance (50%)",
            ],
            get_upscaler_scale,
            set_upscaler_scale,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Display & Upscaling",
            2,
            "DLSS Model Preset",
            "Select NVIDIA DLSS neural model (Preset M Transformer v2 recommended on RTX 40/50 & 30-series).",
            &[
                "Preset M (Transformer v2)",
                "Preset K (Transformer)",
                "Preset J (Transformer)",
                "Preset L",
                "Preset E (CNN)",
            ],
            get_dlss_preset,
            set_dlss_preset,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Display & Upscaling",
            2,
            "Image Sharpness (NIS)",
            "Linear HDR sharpening pass applied after upscaling (0% disables).",
            &["0% (Off)", "10%", "20% (Default)", "30%", "40%", "50%"],
            get_sharpness,
            set_sharpness,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Frame Generation & Latency",
            3,
            "Frame Generation",
            "OFF by default for raw native FPS. When enabled, the F3 HUD displays both Real FPS and Generated FPS.",
            &["Off (Raw Native FPS)", "2x (1 Generated)", "3x (2 Generated)", "4x (3 Generated)"],
            get_fg,
            set_fg,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Frame Generation & Latency",
            3,
            "Frame Gen Backend",
            "Choose Auto (DLSS FG on NVIDIA, FSR FG on AMD), NVIDIA DLSS FG, AMD FSR FG, or MVFG.",
            &["Auto", "NVIDIA DLSS FG", "AMD FSR FG", "Motion-Vector FG"],
            get_fg_backend,
            set_fg_backend,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Frame Generation & Latency",
            3,
            "NVIDIA Reflex Low Latency",
            "Reduces render queue latency on NVIDIA GPUs (Off gives maximum raw throughput).",
            &["Off", "On", "On + Boost"],
            get_reflex,
            set_reflex,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Quality & Telemetry",
            4,
            "Streamed Texture Detail",
            "Adjusts streamed texture mip band live to save VRAM on 12-16 GB GPUs.",
            &["Ultra (Full Mips)", "High (-1 Mip)", "Medium (-2 Mips)"],
            get_tex_detail,
            set_tex_detail,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Quality & Telemetry",
            4,
            "Telemetry HUD (F3)",
            "Cycles the Yellowstone FPS & frametime overlay (also bound to F3 anytime).",
            &["Mini Bar", "Expanded Dashboard", "Off"],
            get_hud,
            set_hud,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_gfx,
            "Session",
            5,
            "Save Game & Restart",
            "Flushes saves + pipeline cache and cleanly relaunches Yellowstone with all saved settings.",
            &["Ready", "Save & Restart Now"],
            get_action_ready,
            set_save_restart,
            std::ptr::null_mut(),
        );
    }

    // ── Category 2: Advanced Graphics (Live RAGE 0x6F8 Engine Knobs) ───────
    let cat_adv = host.register_category("Advanced Graphics", MENU_PAGE_DISPLAY);
    CAT_ADV_GFX.store(cat_adv, Ordering::Relaxed);
    if cat_adv != 0 {
        host.register_row(
            cat_adv,
            "Engine Preset",
            1,
            "Graphics Preset",
            "Quickly switch between Series X Ultra, Dev Ultra (Beyond Console), High 60+, and Max Raw FPS.",
            PRESET_CHOICES,
            get_preset,
            set_preset,
            std::ptr::null_mut(),
        );

        let total = unsafe { (host.rage_setting_count)() };
        for &(wanted_key, sec_name, sec_order) in ADV_ENGINE_KEYS {
            for i in 0..total {
                let mut desc = RageSettingDesc {
                    key: std::ptr::null(),
                    label: std::ptr::null(),
                    choice_count: 0,
                    live_capable: 0,
                    _pad: [0; 3],
                };
                if unsafe { (host.rage_setting_desc)(i, &mut desc) } == 0 {
                    continue;
                }
                let k = YellowstoneModApi::cstr_to_str(desc.key);
                if k != wanted_key || desc.choice_count == 0 {
                    continue;
                }
                let label = YellowstoneModApi::cstr_to_str(desc.label);
                let mut choice_strs: Vec<String> = vec!["Title Default".to_owned()];
                let mut values: Vec<f64> = Vec::with_capacity(desc.choice_count as usize);
                for ci in 0..desc.choice_count {
                    let mut ch = RageSettingChoice {
                        label: std::ptr::null(),
                        value: 0.0,
                    };
                    if unsafe { (host.rage_setting_choice)(i, ci, &mut ch) } != 0 {
                        choice_strs.push(YellowstoneModApi::cstr_to_str(ch.label).to_owned());
                        values.push(ch.value);
                    }
                }
                let choice_refs: Vec<&str> = choice_strs.iter().map(String::as_str).collect();
                let ctx = Box::into_raw(Box::new(EngineRowCtx {
                    key: CString::new(wanted_key).unwrap(),
                    values,
                }));
                let row_desc = match desc.live_capable {
                    1 => "Native RAGE engine graphics parameter. Applies live immediately.",
                    2 => "Native RAGE engine graphics parameter. Applies live shortly after you stop stepping (brief frame reset).",
                    _ => "Native RAGE engine graphics parameter. Saved for next restart (use Save Game & Restart at the bottom to apply safely).",
                };
                host.register_row(
                    cat_adv,
                    sec_name,
                    sec_order,
                    label,
                    row_desc,
                    &choice_refs,
                    get_engine_row,
                    set_engine_row,
                    ctx.cast::<c_void>(),
                );
                break;
            }
        }

        host.register_row(
            cat_adv,
            "Reset",
            5,
            "Reset Engine Overrides",
            "Restores all RAGE 0x6F8 graphics fields back to unmodified Series X title defaults.",
            &["Ready", "Reset All to Default"],
            get_action_ready,
            set_reset_engine,
            std::ptr::null_mut(),
        );
    }

    // ── Category 3: PC System & Controls ───────────────────────────────────
    let cat_sys = host.register_category("PC System", MENU_PAGE_UI);
    if cat_sys != 0 {
        host.register_row(
            cat_sys,
            "Controls & Input",
            1,
            "Mouse Look Sensitivity",
            "Adjusts native PC mouse-look camera sensitivity live (F8 toggles mouse look).",
            &[
                "0.4x", "0.6x", "0.8x", "1.0x (Default)", "1.2x", "1.5x", "1.8x", "2.2x", "2.6x",
                "3.0x",
            ],
            get_mouse_sens,
            set_mouse_sens,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_sys,
            "Memory & Streaming",
            2,
            "VRAM Texture Budget",
            "Caps the GPU texture residency budget live (Automatic fits your GPU automatically).",
            &["Automatic", "8 GB", "10 GB", "12 GB", "16 GB", "20 GB", "24 GB"],
            get_vram_cap,
            set_vram_cap,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat_sys,
            "Session",
            3,
            "Save Game & Restart",
            "Flushes saves + pipeline cache and cleanly relaunches Yellowstone.",
            &["Ready", "Save & Restart Now"],
            get_action_ready,
            set_save_restart,
            std::ptr::null_mut(),
        );
    }

    host.log_str("[MOD:PC-Settings] Registered PC Graphics, Advanced Graphics, and PC System inside native GTA VI Pause Menu -> Settings");
    0
}
