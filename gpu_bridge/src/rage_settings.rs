//! Native RAGE `SettingsManager` Hook Backend (`0x6F8`-byte settings block).
//!
//! Chained cleanly through `RagePcHooks`'s existing `frame_settings_mgr_apply` (`0x1D7_0C40`)
//! and `frame_settings_mgr_needs_update` (`0x4F_6C90`) detours so resolution/UI/profile rewrites
//! and our live Pause Menu engine graphics overrides work together with zero slot conflict.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use foxhunt_game::hooks::SettingsManager;
use foxhunt_game::settings::{BLOCK_SIZE, Kind, Page, SETTINGS, Setting, Target, When};

/// True for settings that MUST only apply on restart (`When::Start(_)` or `Page::Untested`
/// in-block `When::Reset` fields such as `reflection_quality`, `global_illumination_quality`,
/// `mirror_quality`, or `volumetrics_lighting_quality` whose mid-session console alias-pool
/// teardown corrupts host GPU regions and crashes GTA VI's render workers).
pub fn is_restart_only(def: &Setting) -> bool {
    match def.when {
        When::Start(_) => true,
        When::Reset => def.page == Page::Untested && def.target.in_block(),
        When::Now => false,
    }
}

struct DebouncedResetState {
    seq: u64,
    pending: BTreeMap<String, Option<f64>>,
    worker_running: bool,
}

static DEBOUNCED: Mutex<DebouncedResetState> = Mutex::new(DebouncedResetState {
    seq: 0,
    pending: BTreeMap::new(),
    worker_running: false,
});

fn schedule_debounced_resets(entries: Vec<(String, Option<f64>)>) {
    if entries.is_empty() {
        return;
    }
    let spawn = {
        let mut d = DEBOUNCED.lock().unwrap_or_else(|e| e.into_inner());
        for (k, v) in entries {
            d.pending.insert(k, v);
        }
        d.seq = d.seq.wrapping_add(1);
        if d.worker_running {
            false
        } else {
            d.worker_running = true;
            true
        }
    };
    if !spawn {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("ys-settings-reset-debounce".into())
        .spawn(|| {
            loop {
                let target_seq = {
                    let d = DEBOUNCED.lock().unwrap_or_else(|e| e.into_inner());
                    d.seq
                };
                std::thread::sleep(std::time::Duration::from_millis(750));
                let flushed = {
                    let mut d = DEBOUNCED.lock().unwrap_or_else(|e| e.into_inner());
                    if d.seq != target_seq {
                        continue;
                    }
                    d.worker_running = false;
                    std::mem::take(&mut d.pending)
                };
                if !flushed.is_empty() && is_live() {
                    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(st) = guard.as_mut() {
                        for (k, v) in flushed {
                            st.pending.insert(k, v);
                        }
                        QUEUED.store(true, Ordering::Release);
                    }
                }
                break;
            }
        });
}

static MGR_CFG: OnceLock<SettingsManager> = OnceLock::new();
static HOOKED_LIVE: AtomicBool = AtomicBool::new(false);
static QUEUED: AtomicBool = AtomicBool::new(false);

struct EngineState {
    overrides: BTreeMap<String, f64>,
    title_defaults: BTreeMap<String, f64>,
    pending: BTreeMap<String, Option<f64>>,
    applied_once: bool,
    loaded_disk: bool,
}

impl EngineState {
    fn new() -> Self {
        Self {
            overrides: BTreeMap::new(),
            title_defaults: BTreeMap::new(),
            pending: BTreeMap::new(),
            applied_once: false,
            loaded_disk: false,
        }
    }
}

static STATE: Mutex<Option<EngineState>> = Mutex::new(None);

fn config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("yellowstone_launcher.json")))
        .unwrap_or_else(|| PathBuf::from("yellowstone_launcher.json"))
}

fn ensure_loaded(st: &mut EngineState) {
    if st.loaded_disk {
        return;
    }
    st.loaded_disk = true;
    let Ok(text) = std::fs::read_to_string(config_path()) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) else {
        return;
    };
    if let Some(map) = val.get("engine").and_then(|v| v.as_object()) {
        for (k, v) in map {
            if let Some(n) = v.as_f64() {
                st.overrides.insert(k.clone(), n);
            }
        }
    }
}

fn find_def(key: &str) -> Option<&'static foxhunt_game::settings::Setting> {
    SETTINGS.iter().find(|s| s.key == key)
}

unsafe fn read_field(block: *const u8, at: usize, kind: Kind) -> f64 {
    unsafe {
        let p = block.add(at);
        match kind {
            Kind::Bool => f64::from(p.read()),
            Kind::U32 => f64::from(p.cast::<u32>().read_unaligned()),
            Kind::I32 => f64::from(p.cast::<i32>().read_unaligned()),
            Kind::F32 => f64::from(p.cast::<f32>().read_unaligned()),
        }
    }
}

unsafe fn write_field(block: *mut u8, at: usize, kind: Kind, v: f64) {
    unsafe {
        let p = block.add(at);
        match kind {
            Kind::Bool => p.write(u8::from(v != 0.0)),
            Kind::U32 => p.cast::<u32>().write_unaligned(v as u32),
            Kind::I32 => p.cast::<i32>().write_unaligned(v as i32),
            Kind::F32 => p.cast::<f32>().write_unaligned(v as f32),
        }
    }
}

/// Registers RAGE 1.0.2.1's `SettingsManager` offsets (callbacks run via `RagePcHooks`).
pub fn init_metadata(mgr: SettingsManager) {
    let _ = MGR_CFG.set(mgr);
    HOOKED_LIVE.store(true, Ordering::Release);
    crate::log_msg("[SETTINGS] Native RAGE SettingsManager live engine hook chained into RagePcHooks");
}

/// Called from `RagePcHooks::hook_settings_apply` right before calling original `frame_settings_mgr_apply`.
pub fn on_apply(block: *mut u8) {
    if block.is_null() {
        return;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(EngineState::new);
    ensure_loaded(st);
    let first = !st.applied_once;
    st.applied_once = true;

    let mut applied_log = Vec::new();
    for def in SETTINGS {
        let Target::Field { at, kind } = def.target else {
            continue;
        };
        // SAFETY: `block` is RAGE's valid 0x6F8-byte settings block.
        let cur = unsafe { read_field(block, at, kind) };
        if first {
            st.title_defaults.insert(def.key.to_owned(), cur);
        }
        if let Some(&want) = st.overrides.get(def.key) {
            // SAFETY: `block` is writable before original `frame_settings_mgr_apply`.
            unsafe { write_field(block, at, kind, want) };
            if first {
                applied_log.push(format!("{}={want}", def.key));
            }
        }
    }
    if first {
        if !applied_log.is_empty() {
            crate::log_msg(&format!(
                "[SETTINGS] Captured {} RAGE 0x6F8 defaults; applied saved native engine overrides: {}",
                st.title_defaults.len(),
                applied_log.join(", ")
            ));
        } else {
            crate::log_msg(&format!(
                "[SETTINGS] Captured {} RAGE 0x6F8 title defaults (0 engine overrides active)",
                st.title_defaults.len()
            ));
        }
    }
}

/// Called from `RagePcHooks::hook_settings_needs_update` every frame.
pub fn on_needs_update(manager: usize) {
    if !QUEUED.load(Ordering::Acquire) || manager == 0 {
        return;
    }
    let Some(m) = MGR_CFG.get() else {
        return;
    };
    // SAFETY: offsets from KNOWN_BUILDS[0].settings for retail build 1.0.2.1.
    let busy = unsafe {
        ((manager + m.pending_flag_at) as *const u8).read() != 0
            || ((manager + m.restart_flag_at) as *const u8).read() != 0
    };
    if busy {
        return;
    }

    let mut copy = vec![0u128; BLOCK_SIZE.div_ceil(16)];
    let block = copy.as_mut_ptr().cast::<u8>();
    // SAFETY: `manager + current_at` holds RAGE's current 0x6F8-byte settings block.
    unsafe {
        std::ptr::copy_nonoverlapping((manager + m.current_at) as *const u8, block, BLOCK_SIZE);
    }

    let mut applied_keys = Vec::new();
    {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = guard.as_mut() {
            let pending = std::mem::take(&mut st.pending);
            for (key, val_opt) in pending {
                let Some(def) = find_def(&key) else {
                    continue;
                };
                let Target::Field { at, kind } = def.target else {
                    continue;
                };
                let effective = val_opt.or_else(|| st.title_defaults.get(&key).copied());
                if let Some(v) = effective {
                    // SAFETY: `block` is our aligned 0x6F8-byte scratch copy.
                    unsafe { write_field(block, at, kind, v) };
                    applied_keys.push(format!("{key}={v}"));
                }
            }
        }
        QUEUED.store(false, Ordering::Release);
    }

    if !applied_keys.is_empty() {
        // SAFETY: calls RAGE's own `frame_settings_mgr_set(manager, block)` vtable slot (+0x40),
        // committing live fields on this frame or triggering a clean in-engine frame reset!
        let changed = unsafe {
            let vtable = *(manager as *const usize);
            let set_fn: extern "system" fn(usize, usize) -> u8 =
                std::mem::transmute(*((vtable + m.set_slot) as *const usize));
            set_fn(manager, block as usize)
        };
        crate::log_msg(&format!(
            "[SETTINGS] Live RAGE SettingsManager commit ({}): {}",
            if changed & 1 != 0 { "applied" } else { "unchanged" },
            applied_keys.join(", ")
        ));
    }
}

pub fn is_live() -> bool {
    HOOKED_LIVE.load(Ordering::Acquire)
}

pub fn get_override(key: &str) -> Option<f64> {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(EngineState::new);
    ensure_loaded(st);
    st.overrides.get(key).copied()
}

pub fn get_title_default(key: &str) -> Option<f64> {
    let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|st| st.title_defaults.get(key).copied())
}

/// Returns `(effective_value, is_override)` for a RAGE `0x6F8` setting key.
pub fn get_effective(key: &str) -> Option<(f64, bool)> {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(EngineState::new);
    ensure_loaded(st);
    if let Some(&v) = st.overrides.get(key) {
        return Some((v, true));
    }
    if let Some(&v) = st.title_defaults.get(key) {
        return Some((v, false));
    }
    find_def(key).and_then(|d| d.choices.first().map(|c| (c.value, false)))
}

pub fn clear_override(key: &str) {
    let _ = set_override(key, None);
}

pub fn clear_all_overrides() {
    let keys: Vec<&'static str> = SETTINGS.iter().map(|s| s.key).collect();
    let batch: Vec<(&str, Option<f64>)> = keys.into_iter().map(|k| (k, None)).collect();
    let _ = set_overrides_batch(&batch);
}

pub fn snapshot_overrides() -> BTreeMap<String, f64> {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(EngineState::new);
    ensure_loaded(st);
    st.overrides.clone()
}

/// Sets (or clears back to title default when `val` is `None`) a native RAGE settings block field.
/// - `When::Now`: queues immediate live commit through `frame_settings_mgr_set`.
/// - Safe `When::Reset`: debounces 750 ms so rapid `<` / `>` stepping triggers ONE clean reset.
/// - Restart-only (`When::Start(_)` or `Page::Untested + When::Reset`): persists to overrides/JSON
///   only (never triggers a mid-session render-pool crash).
pub fn set_override(key: &str, val: Option<f64>) -> (bool, bool) {
    let def = find_def(key);
    let restart_only = def.is_some_and(is_restart_only);
    let is_reset = def.is_some_and(|d| matches!(d.when, When::Reset));
    {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let st = guard.get_or_insert_with(EngineState::new);
        ensure_loaded(st);
        match val {
            Some(v) => {
                st.overrides.insert(key.to_owned(), v);
            }
            None => {
                st.overrides.remove(key);
            }
        }
        if !restart_only && !is_reset {
            st.pending.insert(key.to_owned(), val);
        }
    }
    if restart_only {
        crate::log_msg(&format!(
            "[SETTINGS] Saved restart-only setting {}={:?} (applies on next start / Save & Restart)",
            key, val
        ));
        return (false, true);
    }
    if !is_live() {
        return (false, is_reset);
    }
    if is_reset {
        schedule_debounced_resets(vec![(key.to_owned(), val)]);
        (true, true)
    } else {
        QUEUED.store(true, Ordering::Release);
        (true, false)
    }
}

/// Atomically applies a batch of native RAGE `0x6F8` overrides (or `None` to
/// restore title default), queueing live-safe `When::Now` fields immediately,
/// debouncing safe `When::Reset` fields, and saving restart-only fields for next start.
pub fn set_overrides_batch(entries: &[(&str, Option<f64>)]) -> bool {
    let mut queued_now = false;
    let mut deferred_resets = Vec::new();
    {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let st = guard.get_or_insert_with(EngineState::new);
        ensure_loaded(st);
        for &(key, val) in entries {
            match val {
                Some(v) => {
                    st.overrides.insert(key.to_owned(), v);
                }
                None => {
                    st.overrides.remove(key);
                }
            }
            let def = find_def(key);
            if def.is_some_and(is_restart_only) {
                continue;
            }
            if def.is_some_and(|d| matches!(d.when, When::Reset)) {
                deferred_resets.push((key.to_owned(), val));
            } else {
                st.pending.insert(key.to_owned(), val);
                queued_now = true;
            }
        }
    }
    if is_live() {
        if queued_now {
            QUEUED.store(true, Ordering::Release);
        }
        if !deferred_resets.is_empty() {
            schedule_debounced_resets(deferred_resets);
        }
        true
    } else {
        false
    }
}
