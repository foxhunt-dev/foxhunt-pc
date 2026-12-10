//! Yellowstone Native PC Modding SDK (ABI v1).
//!
//! Community and first-party mods compile as standard Windows `.dll` or `.asi`
//! libraries placed in `<game-dir>/mods/` (or `%LOCALAPPDATA%/Yellowstone/mods/`).
//!
//! Exporting `yellowstone_mod_init(const YellowstoneModApi* api) -> i32` receives
//! the full host vtable to:
//! - Register native categories, sections, and `< Value >` carousel rows directly
//!   inside GTA VI's built-in Pause Menu -> Settings (`CSettingsMenu` + `fwui` + `CText`).
//! - Read/write live RAGE `0x6F8` engine graphics settings and presets.
//! - Control PC display, upscaler (DLSS 4 / AMD FSR 3.1 / TAA2), Frame Generation,
//!   Reflex, HUD, and Save & Restart.
//! - Query player position, teleport to coordinates or GPS waypoints, and hook game ticks.
//! - Install prologue-verified native detours via `install_detour`.

#![allow(non_camel_case_types)]

use std::ffi::{CStr, CString, c_char, c_void};

/// Current Mod SDK ABI version.
pub const YELLOWSTONE_MOD_API_VERSION: u32 = 1;

/// Category page template style inside GTA VI's native Pause Menu -> Settings.
pub const MENU_PAGE_DISPLAY: u32 = 0;
pub const MENU_PAGE_UI: u32 = 1;

/// Display mode constants.
pub const DISPLAY_WINDOWED: u32 = 0;
pub const DISPLAY_BORDERLESS: u32 = 1;
pub const DISPLAY_FULLSCREEN: u32 = 2;

/// Telemetry HUD mode constants.
pub const HUD_EXPANDED: u32 = 0;
pub const HUD_MINI: u32 = 1;
pub const HUD_OFF: u32 = 2;

/// Curated RAGE graphics preset IDs.
pub const PRESET_SERIES_X_ULTRA: u32 = 0;
pub const PRESET_DEV_ULTRA: u32 = 1;
pub const PRESET_HIGH_60: u32 = 2;
pub const PRESET_MAX_RAW_FPS: u32 = 3;

/// Optional mod metadata exported by `yellowstone_mod_info() -> *const YellowstoneModInfo`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct YellowstoneModInfo {
    pub abi_version: u32,
    pub name: *const c_char,
    pub version: *const c_char,
    pub author: *const c_char,
    pub description: *const c_char,
}

// SAFETY: pointers in `YellowstoneModInfo` are static C string literals.
unsafe impl Sync for YellowstoneModInfo {}

/// Callback invoked by GTA VI's native Pause Menu to read a row's current choice index.
/// Return `(index as u32) | (if is_modified { 0x8000_0000 } else { 0 })`, or use
/// `out_modified` (`*mut u8`) and return the choice index (`0..choices_count`).
pub type ModRowGetFn = unsafe extern "C" fn(user_data: *mut c_void, out_modified: *mut u8) -> u32;

/// Callback invoked by GTA VI's native Pause Menu when the user steps a carousel row
/// left/right or activates an action row.
pub type ModRowSetFn = unsafe extern "C" fn(user_data: *mut c_void, new_index: u32);

/// Callback invoked once per gameplay tick (main engine loop).
pub type ModTickFn = unsafe extern "C" fn(user_data: *mut c_void);

/// Metadata for one RAGE `0x6F8` engine setting exposed to mods.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RageSettingDesc {
    pub key: *const c_char,
    pub label: *const c_char,
    pub choice_count: u32,
    pub live_capable: u8,
    pub _pad: [u8; 3],
}

/// Metadata for one discrete choice of a RAGE `0x6F8` engine setting.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RageSettingChoice {
    pub label: *const c_char,
    pub value: f64,
}

/// Complete C-ABI host API table passed to `yellowstone_mod_init(const YellowstoneModApi* api)`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct YellowstoneModApi {
    pub api_version: u32,
    pub struct_size: u32,
    /// Runtime base address of `game_pc_native.exe`.
    pub game_base: usize,

    /// Writes a UTF-8 message to `yellowstone_pc_boot.log` and `gpu_trace.log`.
    pub log: unsafe extern "C" fn(msg: *const c_char),

    // ── Native GTA VI Pause Menu -> Settings Builder API ───────────────────
    /// Registers a new top-level category in GTA VI's Pause Menu -> Settings.
    /// Returns the assigned category ID (`0xF081_0001+`), or `0` on error.
    pub menu_register_category:
        unsafe extern "C" fn(title: *const c_char, page_style: u32) -> u32,

    /// Registers a native `< Value >` carousel / action row inside `category_id`.
    /// `choices` is an array of `choice_count` NUL-terminated UTF-8 strings.
    /// Returns `1` on success, `0` on error.
    pub menu_register_row: unsafe extern "C" fn(
        category_id: u32,
        section_title: *const c_char,
        section_order: u32,
        row_title: *const c_char,
        row_desc: *const c_char,
        choices: *const *const c_char,
        choice_count: u32,
        get_cb: ModRowGetFn,
        set_cb: ModRowSetFn,
        user_data: *mut c_void,
    ) -> u32,

    /// Refreshes all live native UI rows currently visible in `category_id`
    /// (or all categories when `category_id == 0`).
    pub menu_refresh: unsafe extern "C" fn(category_id: u32),

    // ── Live PC Display, Upscaler, Frame Gen, HUD & Controls API ───────────
    pub is_amd_gpu: unsafe extern "C" fn() -> u32,
    pub get_display_mode: unsafe extern "C" fn() -> u32,
    pub set_display_mode: unsafe extern "C" fn(mode: u32),
    pub get_hud_mode: unsafe extern "C" fn() -> u32,
    pub set_hud_mode: unsafe extern "C" fn(mode: u32),
    /// Upscaler backend: `0=Auto`, `1=DLSS 4`, `2=FSR`, `3=TAA2`.
    pub get_upscaler_backend: unsafe extern "C" fn() -> u32,
    pub set_upscaler_backend: unsafe extern "C" fn(backend: u32),
    /// Upscaler scale factor (`0.50..=1.00`).
    pub get_upscaler_scale: unsafe extern "C" fn() -> f32,
    pub set_upscaler_scale: unsafe extern "C" fn(scale: f32),
    /// DLSS preset index: `0=M`, `1=K`, `2=J`, `3=L`, `4=E`.
    pub get_dlss_preset: unsafe extern "C" fn() -> u32,
    pub set_dlss_preset: unsafe extern "C" fn(preset_idx: u32),
    /// NIS HDR sharpness (`0.0..=0.5`).
    pub get_sharpness: unsafe extern "C" fn() -> f32,
    pub set_sharpness: unsafe extern "C" fn(sharpness: f32),
    /// Frame Generation extra frames per real frame: `0=Off`, `1=2x`, `2=3x`, `3=4x`.
    pub get_frame_gen: unsafe extern "C" fn() -> u32,
    pub set_frame_gen: unsafe extern "C" fn(extra_frames: u32) -> u32,
    /// Frame Gen backend: `0=Auto`, `1=DLSS`, `2=FSR`, `3=MVFG`.
    pub get_fg_backend: unsafe extern "C" fn() -> u32,
    pub set_fg_backend: unsafe extern "C" fn(backend: u32),
    /// NVIDIA Reflex: `0=Off`, `1=On`, `2=Boost`.
    pub get_reflex: unsafe extern "C" fn() -> u32,
    pub set_reflex: unsafe extern "C" fn(mode: u32),
    /// Streamed texture mip drop: `0=Ultra`, `1=High`, `2=Medium`.
    pub get_texture_detail: unsafe extern "C" fn() -> u32,
    pub set_texture_detail: unsafe extern "C" fn(drop_level: u32),
    /// VRAM budget cap in MiB (`0 = Automatic`).
    pub get_vram_budget_mb: unsafe extern "C" fn() -> u32,
    pub set_vram_budget_mb: unsafe extern "C" fn(mb: u32),
    /// Mouse look sensitivity scaled by 100 (`20..=300`, `100 = 1.0x`).
    pub get_mouse_sens_x100: unsafe extern "C" fn() -> u32,
    pub set_mouse_sens_x100: unsafe extern "C" fn(x100: u32),
    /// Persists active settings to `yellowstone_launcher.json`.
    pub persist_config: unsafe extern "C" fn(),
    /// Flushes local saves + pipeline cache and cleanly relaunches the game.
    pub save_and_restart: unsafe extern "C" fn(),

    // ── Live RAGE `0x6F8` Engine Settings API ──────────────────────────────
    pub rage_setting_count: unsafe extern "C" fn() -> u32,
    pub rage_setting_desc:
        unsafe extern "C" fn(index: u32, out_desc: *mut RageSettingDesc) -> u32,
    pub rage_setting_choice: unsafe extern "C" fn(
        index: u32,
        choice_index: u32,
        out_choice: *mut RageSettingChoice,
    ) -> u32,
    pub rage_setting_get: unsafe extern "C" fn(
        key: *const c_char,
        out_value: *mut f64,
        out_is_override: *mut u8,
    ) -> u32,
    pub rage_setting_set: unsafe extern "C" fn(key: *const c_char, value: f64) -> u32,
    pub rage_setting_reset: unsafe extern "C" fn(key: *const c_char),
    pub rage_setting_reset_all: unsafe extern "C" fn(),
    /// Applies a curated preset (`PRESET_*`) live into RAGE `0x6F8`.
    pub rage_apply_preset: unsafe extern "C" fn(preset_id: u32),
    /// Returns active `PRESET_*` ID (`0..=3`), or `-1` if Custom.
    pub rage_current_preset: unsafe extern "C" fn() -> i32,

    // ── World, Player & Teleport API ───────────────────────────────────────
    pub is_ingame: unsafe extern "C" fn() -> u32,
    pub is_warp_busy: unsafe extern "C" fn() -> u32,
    pub get_player_pos:
        unsafe extern "C" fn(out_x: *mut f32, out_y: *mut f32, out_z: *mut f32) -> u32,
    pub warp_to: unsafe extern "C" fn(
        label: *const c_char,
        x: f32,
        y: f32,
        z: f32,
        heading_deg: f32,
    ) -> u32,
    pub warp_to_waypoint: unsafe extern "C" fn() -> u32,
    /// Registers a per-tick callback executed on RAGE's main gameplay tick.
    pub register_tick: unsafe extern "C" fn(cb: ModTickFn, user_data: *mut c_void),

    // ── Low-level Detour Helper for Native Code Mods ───────────────────────
    /// Installs a prologue-verified inline detour at `game_base + rva`.
    /// Returns `1` on success, `0` on failure.
    pub install_detour: unsafe extern "C" fn(
        rva: usize,
        expected_prologue: *const u8,
        prologue_len: usize,
        detour_fn: *const c_void,
        out_orig: *mut usize,
    ) -> u32,
}

// SAFETY: function pointers and static base address are thread-safe to share.
unsafe impl Sync for YellowstoneModApi {}
unsafe impl Send for YellowstoneModApi {}

/// Mod entry point signature exported as `#[unsafe(no_mangle)] pub unsafe extern "C" fn yellowstone_mod_init(...)`.
pub type ModInitFn = unsafe extern "C" fn(api: *const YellowstoneModApi) -> i32;

/// Optional metadata export signature `yellowstone_mod_info() -> *const YellowstoneModInfo`.
pub type ModInfoFn = unsafe extern "C" fn() -> *const YellowstoneModInfo;

// ---------------------------------------------------------------------------
// Ergonomic Rust Helpers for Mod Authors
// ---------------------------------------------------------------------------

impl YellowstoneModApi {
    pub fn log_str(&self, msg: &str) {
        if let Ok(c) = CString::new(msg.replace('\0', " ")) {
            unsafe { (self.log)(c.as_ptr()) };
        }
    }

    pub fn register_category(&self, title: &str, page_style: u32) -> u32 {
        let Ok(c) = CString::new(title.replace('\0', " ")) else {
            return 0;
        };
        unsafe { (self.menu_register_category)(c.as_ptr(), page_style) }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_row(
        &self,
        category_id: u32,
        section_title: &str,
        section_order: u32,
        row_title: &str,
        row_desc: &str,
        choices: &[&str],
        get_cb: ModRowGetFn,
        set_cb: ModRowSetFn,
        user_data: *mut c_void,
    ) -> bool {
        let Ok(sec) = CString::new(section_title.replace('\0', " ")) else {
            return false;
        };
        let Ok(title) = CString::new(row_title.replace('\0', " ")) else {
            return false;
        };
        let Ok(desc) = CString::new(row_desc.replace('\0', " ")) else {
            return false;
        };
        let choice_cstrs: Vec<CString> = choices
            .iter()
            .map(|s| CString::new(s.replace('\0', " ")).unwrap_or_else(|_| CString::new("").unwrap()))
            .collect();
        let choice_ptrs: Vec<*const c_char> = choice_cstrs.iter().map(|c| c.as_ptr()).collect();
        unsafe {
            (self.menu_register_row)(
                category_id,
                sec.as_ptr(),
                section_order,
                title.as_ptr(),
                desc.as_ptr(),
                choice_ptrs.as_ptr(),
                choice_ptrs.len() as u32,
                get_cb,
                set_cb,
                user_data,
            ) != 0
        }
    }

    pub fn cstr_to_str<'a>(ptr: *const c_char) -> &'a str {
        if ptr.is_null() {
            return "";
        }
        unsafe { CStr::from_ptr(ptr) }.to_str().unwrap_or("")
    }
}
