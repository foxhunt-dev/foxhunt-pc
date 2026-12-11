//! Yellowstone Native Mod Loader (`.dll` / `.asi`) & `YellowstoneModApi` v1 Host.
//!
//! Scans `<exe-dir>\mods\` and `%LOCALAPPDATA%\Yellowstone\mods\` (deduplicated by
//! filename, sorted alphabetically) and loads every `.dll` and `.asi` via `LoadLibraryW`.
//!
//! - Mods exporting `yellowstone_mod_init(const YellowstoneModApi* api) -> i32` receive
//!   the full host API to register native GTA VI Pause Menu -> Settings tabs/rows,
//!   control RAGE `0x6F8` settings, control display/upscaler/FG/HUD, warp the player,
//!   register per-tick callbacks, and install prologue-verified inline detours.
//! - Standard community `.asi` / `.dll` mods without `yellowstone_mod_init` still load
//!   via `DllMain` just like an ASI loader.
//! - Set `YS_NO_MODS=1` to disable mod loading cleanly.

use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use foxhunt_game::settings::SETTINGS;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use yellowstone_mod_sdk::{
    ModInfoFn, ModInitFn, ModRowGetFn, ModRowSetFn, ModTickFn, RageSettingChoice,
    RageSettingDesc, YELLOWSTONE_MOD_API_VERSION, YellowstoneModApi,
};

static GAME_BASE: AtomicUsize = AtomicUsize::new(0);
static LOADED_ONCE: AtomicBool = AtomicBool::new(false);
static API_TABLE: OnceLock<YellowstoneModApi> = OnceLock::new();

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct LoadedMod {
    pub file_name: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub sdk_mod: bool,
}

static LOADED_MODS: Mutex<Vec<LoadedMod>> = Mutex::new(Vec::new());

struct TickEntry {
    cb: ModTickFn,
    user_data: usize,
}

static TICK_CALLBACKS: Mutex<Vec<TickEntry>> = Mutex::new(Vec::new());

/// Static C-string cache for `RageSettingDesc` / `RageSettingChoice` pointers.
struct CachedSettingMeta {
    key: CString,
    label: CString,
    choices: Vec<(CString, f64)>,
    live_capable: u8,
}

static SETTING_META: OnceLock<Vec<CachedSettingMeta>> = OnceLock::new();

fn setting_meta() -> &'static [CachedSettingMeta] {
    SETTING_META.get_or_init(|| {
        SETTINGS
            .iter()
            .map(|s| {
                let key = CString::new(s.key).unwrap_or_else(|_| CString::new("").unwrap());
                let label = CString::new(s.label).unwrap_or_else(|_| CString::new("").unwrap());
                let choices = s
                    .choices
                    .iter()
                    .map(|c| {
                        let cl = CString::new(c.text).unwrap_or_else(|_| CString::new("").unwrap());
                        (cl, c.value)
                    })
                    .collect();
                let live_capable = if crate::rage_settings::is_restart_only(s) {
                    0u8
                } else if matches!(s.when, foxhunt_game::settings::When::Now) {
                    1u8
                } else {
                    2u8
                };
                CachedSettingMeta {
                    key,
                    label,
                    choices,
                    live_capable,
                }
            })
            .collect()
    })
}

// ---------------------------------------------------------------------------
// `YellowstoneModApi` Host Trampolines
// ---------------------------------------------------------------------------

unsafe extern "C" fn api_log(msg: *const c_char) {
    if msg.is_null() {
        return;
    }
    if let Ok(s) = unsafe { CStr::from_ptr(msg) }.to_str() {
        crate::log_msg(s);
    }
}

unsafe extern "C" fn api_menu_register_category(title: *const c_char, page_style: u32) -> u32 {
    if title.is_null() {
        return 0;
    }
    let Ok(s) = unsafe { CStr::from_ptr(title) }.to_str() else {
        return 0;
    };
    crate::native_pause_menu::register_category(s, page_style)
}

unsafe extern "C" fn api_menu_register_row(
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
) -> u32 {
    if section_title.is_null()
        || row_title.is_null()
        || row_desc.is_null()
        || choices.is_null()
        || choice_count == 0
    {
        return 0;
    }
    // SAFETY: caller passes valid NUL-terminated C strings and array of `choice_count` pointers.
    unsafe {
        let Ok(sec) = CStr::from_ptr(section_title).to_str() else { return 0 };
        let Ok(title) = CStr::from_ptr(row_title).to_str() else { return 0 };
        let Ok(desc) = CStr::from_ptr(row_desc).to_str() else { return 0 };
        let slice = std::slice::from_raw_parts(choices, choice_count as usize);
        let mut choice_vec = Vec::with_capacity(slice.len());
        for &p in slice {
            let text = if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            };
            choice_vec.push(text);
        }
        u32::from(crate::native_pause_menu::register_row(
            category_id,
            sec,
            section_order,
            title,
            desc,
            &choice_vec,
            get_cb,
            set_cb,
            user_data,
        ))
    }
}

unsafe extern "C" fn api_menu_refresh(category_id: u32) {
    crate::native_pause_menu::refresh_live_rows(category_id);
}

unsafe extern "C" fn api_is_amd_gpu() -> u32 {
    u32::from(foxhunt_gpu::is_amd_adapter())
}

unsafe extern "C" fn api_get_display_mode() -> u32 {
    crate::pause_menu::api_get_display_mode()
}

unsafe extern "C" fn api_set_display_mode(mode: u32) {
    crate::pause_menu::api_set_display_mode(mode);
}

unsafe extern "C" fn api_get_hud_mode() -> u32 {
    u32::from(foxhunt_gpu::foxhunt_hud::mode())
}

unsafe extern "C" fn api_set_hud_mode(mode: u32) {
    foxhunt_gpu::foxhunt_hud::set_mode(mode.min(2) as u8);
    crate::pause_menu::api_sync_hud_enabled(mode != u32::from(foxhunt_gpu::foxhunt_hud::MODE_OFF));
}

unsafe extern "C" fn api_get_upscaler_backend() -> u32 {
    crate::pause_menu::api_get_upscaler_backend()
}

unsafe extern "C" fn api_set_upscaler_backend(backend: u32) {
    crate::pause_menu::api_set_upscaler_backend(backend);
}

unsafe extern "C" fn api_get_upscaler_scale() -> f32 {
    crate::pause_menu::api_get_upscaler_scale()
}

unsafe extern "C" fn api_set_upscaler_scale(scale: f32) {
    crate::pause_menu::api_set_upscaler_scale(scale);
}

unsafe extern "C" fn api_get_dlss_preset() -> u32 {
    crate::pause_menu::api_get_dlss_preset()
}

unsafe extern "C" fn api_set_dlss_preset(preset_idx: u32) {
    crate::pause_menu::api_set_dlss_preset(preset_idx);
}

unsafe extern "C" fn api_get_sharpness() -> f32 {
    crate::pause_menu::api_get_sharpness()
}

unsafe extern "C" fn api_set_sharpness(sharpness: f32) {
    crate::pause_menu::api_set_sharpness(sharpness);
}

unsafe extern "C" fn api_get_frame_gen() -> u32 {
    crate::pause_menu::api_get_frame_gen()
}

unsafe extern "C" fn api_set_frame_gen(extra_frames: u32) -> u32 {
    crate::pause_menu::api_set_frame_gen(extra_frames)
}

unsafe extern "C" fn api_get_fg_backend() -> u32 {
    crate::pause_menu::api_get_fg_backend()
}

unsafe extern "C" fn api_set_fg_backend(backend: u32) {
    crate::pause_menu::api_set_fg_backend(backend);
}

unsafe extern "C" fn api_get_reflex() -> u32 {
    crate::pause_menu::api_get_reflex()
}

unsafe extern "C" fn api_set_reflex(mode: u32) {
    crate::pause_menu::api_set_reflex(mode);
}

unsafe extern "C" fn api_get_texture_detail() -> u32 {
    crate::pause_menu::api_get_texture_detail()
}

unsafe extern "C" fn api_set_texture_detail(drop_level: u32) {
    crate::pause_menu::api_set_texture_detail(drop_level);
}

unsafe extern "C" fn api_get_vram_budget_mb() -> u32 {
    crate::pause_menu::api_get_vram_budget_mb()
}

unsafe extern "C" fn api_set_vram_budget_mb(mb: u32) {
    crate::pause_menu::api_set_vram_budget_mb(mb);
}

unsafe extern "C" fn api_get_mouse_sens_x100() -> u32 {
    crate::pause_menu::api_get_mouse_sens_x100()
}

unsafe extern "C" fn api_set_mouse_sens_x100(x100: u32) {
    crate::pause_menu::api_set_mouse_sens_x100(x100);
}

unsafe extern "C" fn api_persist_config() {
    crate::pause_menu::api_persist_config();
}

unsafe extern "C" fn api_save_and_restart() {
    crate::pause_menu::api_save_and_restart();
}

unsafe extern "C" fn api_rage_setting_count() -> u32 {
    setting_meta().len() as u32
}

unsafe extern "C" fn api_rage_setting_desc(index: u32, out_desc: *mut RageSettingDesc) -> u32 {
    if out_desc.is_null() {
        return 0;
    }
    let Some(m) = setting_meta().get(index as usize) else {
        return 0;
    };
    // SAFETY: valid non-null output pointer.
    unsafe {
        *out_desc = RageSettingDesc {
            key: m.key.as_ptr(),
            label: m.label.as_ptr(),
            choice_count: m.choices.len() as u32,
            live_capable: m.live_capable,
            _pad: [0; 3],
        };
    }
    1
}

unsafe extern "C" fn api_rage_setting_choice(
    index: u32,
    choice_index: u32,
    out_choice: *mut RageSettingChoice,
) -> u32 {
    if out_choice.is_null() {
        return 0;
    }
    let Some(m) = setting_meta().get(index as usize) else {
        return 0;
    };
    let Some((label, value)) = m.choices.get(choice_index as usize) else {
        return 0;
    };
    // SAFETY: valid non-null output pointer.
    unsafe {
        *out_choice = RageSettingChoice {
            label: label.as_ptr(),
            value: *value,
        };
    }
    1
}

unsafe extern "C" fn api_rage_setting_get(
    key: *const c_char,
    out_value: *mut f64,
    out_is_override: *mut u8,
) -> u32 {
    if key.is_null() {
        return 0;
    }
    let Ok(k) = unsafe { CStr::from_ptr(key) }.to_str() else {
        return 0;
    };
    let Some((val, is_ov)) = crate::rage_settings::get_effective(k) else {
        return 0;
    };
    unsafe {
        if !out_value.is_null() {
            *out_value = val;
        }
        if !out_is_override.is_null() {
            *out_is_override = u8::from(is_ov);
        }
    }
    1
}

unsafe extern "C" fn api_rage_setting_set(key: *const c_char, value: f64) -> u32 {
    if key.is_null() {
        return 0;
    }
    let Ok(k) = unsafe { CStr::from_ptr(key) }.to_str() else {
        return 0;
    };
    let (live, _) = crate::rage_settings::set_override(k, Some(value));
    crate::pause_menu::api_persist_config();
    u32::from(live)
}

unsafe extern "C" fn api_rage_setting_reset(key: *const c_char) {
    if key.is_null() {
        return;
    }
    if let Ok(k) = unsafe { CStr::from_ptr(key) }.to_str() {
        crate::rage_settings::clear_override(k);
        crate::pause_menu::api_persist_config();
    }
}

unsafe extern "C" fn api_rage_setting_reset_all() {
    crate::rage_settings::clear_all_overrides();
    crate::pause_menu::api_persist_config();
}

unsafe extern "C" fn api_rage_apply_preset(preset_id: u32) {
    crate::pause_menu::api_apply_preset(preset_id);
}

unsafe extern "C" fn api_rage_current_preset() -> i32 {
    crate::pause_menu::api_current_preset()
}

unsafe extern "C" fn api_is_ingame() -> u32 {
    u32::from(crate::perf_hooks::world_is_ingame())
}

unsafe extern "C" fn api_is_warp_busy() -> u32 {
    u32::from(crate::perf_hooks::world_is_warp_busy())
}

unsafe extern "C" fn api_get_player_pos(
    out_x: *mut f32,
    out_y: *mut f32,
    out_z: *mut f32,
) -> u32 {
    let Some([x, y, z]) = crate::perf_hooks::world_player_pos() else {
        return 0;
    };
    unsafe {
        if !out_x.is_null() { *out_x = x; }
        if !out_y.is_null() { *out_y = y; }
        if !out_z.is_null() { *out_z = z; }
    }
    1
}

unsafe extern "C" fn api_warp_to(
    label: *const c_char,
    x: f32,
    y: f32,
    z: f32,
    heading_deg: f32,
) -> u32 {
    let name = if label.is_null() {
        "Custom Spot"
    } else {
        unsafe { CStr::from_ptr(label) }.to_str().unwrap_or("Custom Spot")
    };
    u32::from(crate::perf_hooks::world_warp_to(name, x, y, z, heading_deg))
}

unsafe extern "C" fn api_warp_to_waypoint() -> u32 {
    u32::from(crate::perf_hooks::world_warp_to_waypoint())
}

unsafe extern "C" fn api_register_tick(cb: ModTickFn, user_data: *mut c_void) {
    TICK_CALLBACKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(TickEntry {
            cb,
            user_data: user_data as usize,
        });
}

unsafe extern "C" fn api_install_detour(
    rva: usize,
    expected_prologue: *const u8,
    prologue_len: usize,
    detour_fn: *const c_void,
    out_orig: *mut usize,
) -> u32 {
    let base = GAME_BASE.load(Ordering::Acquire);
    if base == 0 || expected_prologue.is_null() || prologue_len == 0 || detour_fn.is_null() {
        return 0;
    }
    // SAFETY: caller provides valid prologue slice and detour target; trampoline address is returned.
    unsafe {
        let pro = std::slice::from_raw_parts(expected_prologue, prologue_len);
        let orig_slot = Box::leak(Box::new(AtomicUsize::new(0)));
        match foxhunt_loader::detour(base + rva, pro, &[], detour_fn as usize, orig_slot) {
            Ok(()) => {
                if !out_orig.is_null() {
                    *out_orig = orig_slot.load(Ordering::Acquire);
                }
                1
            }
            Err(_) => 0,
        }
    }
}

fn build_api(base: usize) -> &'static YellowstoneModApi {
    API_TABLE.get_or_init(|| YellowstoneModApi {
        api_version: YELLOWSTONE_MOD_API_VERSION,
        struct_size: size_of::<YellowstoneModApi>() as u32,
        game_base: base,
        log: api_log,
        menu_register_category: api_menu_register_category,
        menu_register_row: api_menu_register_row,
        menu_refresh: api_menu_refresh,
        is_amd_gpu: api_is_amd_gpu,
        get_display_mode: api_get_display_mode,
        set_display_mode: api_set_display_mode,
        get_hud_mode: api_get_hud_mode,
        set_hud_mode: api_set_hud_mode,
        get_upscaler_backend: api_get_upscaler_backend,
        set_upscaler_backend: api_set_upscaler_backend,
        get_upscaler_scale: api_get_upscaler_scale,
        set_upscaler_scale: api_set_upscaler_scale,
        get_dlss_preset: api_get_dlss_preset,
        set_dlss_preset: api_set_dlss_preset,
        get_sharpness: api_get_sharpness,
        set_sharpness: api_set_sharpness,
        get_frame_gen: api_get_frame_gen,
        set_frame_gen: api_set_frame_gen,
        get_fg_backend: api_get_fg_backend,
        set_fg_backend: api_set_fg_backend,
        get_reflex: api_get_reflex,
        set_reflex: api_set_reflex,
        get_texture_detail: api_get_texture_detail,
        set_texture_detail: api_set_texture_detail,
        get_vram_budget_mb: api_get_vram_budget_mb,
        set_vram_budget_mb: api_set_vram_budget_mb,
        get_mouse_sens_x100: api_get_mouse_sens_x100,
        set_mouse_sens_x100: api_set_mouse_sens_x100,
        persist_config: api_persist_config,
        save_and_restart: api_save_and_restart,
        rage_setting_count: api_rage_setting_count,
        rage_setting_desc: api_rage_setting_desc,
        rage_setting_choice: api_rage_setting_choice,
        rage_setting_get: api_rage_setting_get,
        rage_setting_set: api_rage_setting_set,
        rage_setting_reset: api_rage_setting_reset,
        rage_setting_reset_all: api_rage_setting_reset_all,
        rage_apply_preset: api_rage_apply_preset,
        rage_current_preset: api_rage_current_preset,
        is_ingame: api_is_ingame,
        is_warp_busy: api_is_warp_busy,
        get_player_pos: api_get_player_pos,
        warp_to: api_warp_to,
        warp_to_waypoint: api_warp_to_waypoint,
        register_tick: api_register_tick,
        install_detour: api_install_detour,
    })
}

/// Dispatches all mod tick callbacks once per gameplay tick.
pub fn dispatch_tick() {
    let entries: Vec<(ModTickFn, usize)> = {
        let g = TICK_CALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_empty() {
            return;
        }
        g.iter().map(|e| (e.cb, e.user_data)).collect()
    };
    for (cb, ud) in entries {
        // SAFETY: callback registered by a loaded mod DLL that remains resident for process lifetime.
        unsafe { cb(ud as *mut c_void) };
    }
}

fn mod_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.join("mods"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        dirs.push(local.join("Yellowstone").join("mods"));
    }
    dirs
}

fn load_single_mod(path: &Path, api: &'static YellowstoneModApi) {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: NUL-terminated UTF-16 DLL path.
    let hmod = unsafe { LoadLibraryW(wide.as_ptr()) };
    if hmod.is_null() {
        let err = unsafe { GetLastError() };
        crate::log_msg(&format!(
            "[MODS] Failed to load '{}' (Win32 error {err})",
            path.display()
        ));
        return;
    }

    let mut name = stem;
    let mut version = "1.0".to_owned();
    let mut author = "Community".to_owned();
    let mut sdk_mod = false;

    // SAFETY: querying optional Yellowstone Mod SDK exports from loaded module.
    unsafe {
        if let Some(info_sym) = GetProcAddress(hmod, c"yellowstone_mod_info".as_ptr().cast()) {
            let info_fn: ModInfoFn = std::mem::transmute(info_sym);
            let info_ptr = info_fn();
            if !info_ptr.is_null() {
                let info = *info_ptr;
                if !info.name.is_null() {
                    name = CStr::from_ptr(info.name).to_string_lossy().into_owned();
                }
                if !info.version.is_null() {
                    version = CStr::from_ptr(info.version).to_string_lossy().into_owned();
                }
                if !info.author.is_null() {
                    author = CStr::from_ptr(info.author).to_string_lossy().into_owned();
                }
            }
        }
        if let Some(init_sym) = GetProcAddress(hmod, c"yellowstone_mod_init".as_ptr().cast()) {
            let init_fn: ModInitFn = std::mem::transmute(init_sym);
            let rc = init_fn(api as *const YellowstoneModApi);
            sdk_mod = true;
            if rc != 0 {
                crate::log_msg(&format!(
                    "[MODS] Mod '{name}' ({file_name}) init returned error code {rc}"
                ));
            }
        }
    }

    crate::log_msg(&format!(
        "[MODS] Loaded '{name}' v{version} by {author} ({file_name}, {})",
        if sdk_mod { "Yellowstone SDK v1" } else { "Native DLL/ASI" }
    ));
    LOADED_MODS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(LoadedMod {
            file_name,
            name,
            version,
            author,
            sdk_mod,
        });
}

/// Loads all `.dll` and `.asi` mods from `<exe-dir>\mods\` and `%LOCALAPPDATA%\Yellowstone\mods\`.
/// Safe to call once on the startup thread after `native_pause_menu::install()` and `perf_hooks`
/// are active (outside `DllMain` loader lock).
pub fn load_all(game_base: usize) {
    if LOADED_ONCE.swap(true, Ordering::AcqRel) {
        return;
    }
    GAME_BASE.store(game_base, Ordering::Release);
    if std::env::var("YS_NO_MODS")
        .or_else(|_| std::env::var("FOXHUNT_NO_MODS"))
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "on"))
    {
        crate::log_msg("[MODS] Mod loader disabled via YS_NO_MODS=1");
        return;
    }

    let api = build_api(game_base);
    let mut seen: HashSet<String> = HashSet::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    for dir in mod_search_dirs() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut found: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("dll") || ext.eq_ignore_ascii_case("asi")
                    })
            })
            .collect();
        found.sort();
        for p in found {
            if let Some(fname) = p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase())
                && seen.insert(fname)
            {
                paths.push(p);
            }
        }
    }

    if paths.is_empty() {
        crate::log_msg("[MODS] No mods found in mods\\ folder (drop .dll or .asi files there to load)");
        return;
    }

    for p in paths {
        load_single_mod(&p, api);
    }
    let (cats, rows, strs) = crate::native_pause_menu::stats();
    let count = LOADED_MODS.lock().unwrap_or_else(|e| e.into_inner()).len();
    crate::log_msg(&format!(
        "[MODS] Mod loader finished: {count} mod(s) active | Native GTA VI Pause Menu: {cats} categories, {rows} rows, {strs} labels"
    ));
}
