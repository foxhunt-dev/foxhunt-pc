//! Yellowstone Vice City Teleport & Benchmark Mod (`mods\yellowstone_teleport.dll`).
//!
//! First-party native mod built strictly against `yellowstone-mod-sdk` (ABI v1).
//! - Adds a native `Teleport` category right inside GTA VI's Pause Menu -> Settings
//!   (Warp to Map Waypoint, 5 Vice City locations, and Auto-Benchmark Tour toggle).
//! - Registers a gameplay tick callback handling instant hotkeys:
//!   - `F6` = Warp to active Map GPS Waypoint
//!   - `F9` = Cycle curated Vice City open-world locations
//!   - `F11` = Start / Stop 12s/spot Auto-Benchmark Tour (`YS_WARP_TEST=1` auto-starts)

use std::ffi::{CString, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use yellowstone_mod_sdk::{
    MENU_PAGE_UI, YELLOWSTONE_MOD_API_VERSION, YellowstoneModApi, YellowstoneModInfo,
};

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(vkey: i32) -> i16;
}

struct WarpSpot {
    name: &'static str,
    x: f32,
    y: f32,
    z: f32,
    heading_deg: f32,
}

const SPOTS: [WarpSpot; 5] = [
    WarpSpot { name: "Vice Beach - Ocean Strip", x: 1448.1, y: 360.0, z: 10.0, heading_deg: 270.0 },
    WarpSpot { name: "Vice City - Downtown", x: -2.1, y: 51.2, z: 10.0, heading_deg: 180.0 },
    WarpSpot { name: "Leonida - Highway Overpass", x: -450.0, y: 950.0, z: 25.0, heading_deg: 0.0 },
    WarpSpot { name: "Vice City - Midtown Ave", x: 180.0, y: 420.0, z: 14.0, heading_deg: 90.0 },
    WarpSpot { name: "Vice Beach - North Strip", x: 1380.0, y: 680.0, z: 12.0, heading_deg: 180.0 },
];

static API: OnceLock<&'static YellowstoneModApi> = OnceLock::new();
static SPOT_IDX: AtomicU32 = AtomicU32::new(0);
static KEY_MASK: AtomicU32 = AtomicU32::new(0);
static TOUR_ACTIVE: AtomicBool = AtomicBool::new(false);
static TOUR_LAST: Mutex<Option<Instant>> = Mutex::new(None);
static AUTO_TEST_STARTED: AtomicBool = AtomicBool::new(false);
/// Deferred warp requested while Pause Menu is open (fires on the very first in-world tick after unpausing!).
static PENDING_WARP: Mutex<Option<PendingWarp>> = Mutex::new(None);

#[derive(Clone, Copy)]
enum PendingWarp {
    Waypoint,
    Spot(usize),
}

static MOD_INFO: YellowstoneModInfo = YellowstoneModInfo {
    abi_version: YELLOWSTONE_MOD_API_VERSION,
    name: c"Yellowstone Teleport & Tour".as_ptr(),
    version: c"1.0.0".as_ptr(),
    author: c"Yellowstone Team".as_ptr(),
    description: c"Vice City Teleport menu inside GTA VI Pause Menu -> Settings + F6 Waypoint / F9 Spot / F11 Tour hotkeys".as_ptr(),
};

#[unsafe(no_mangle)]
pub unsafe extern "C" fn yellowstone_mod_info() -> *const YellowstoneModInfo {
    &MOD_INFO
}

fn api() -> &'static YellowstoneModApi {
    API.get().expect("yellowstone_teleport not initialized")
}

fn execute_spot_warp(idx: usize) -> bool {
    let sp = &SPOTS[idx % SPOTS.len()];
    let Ok(c) = CString::new(sp.name) else {
        return false;
    };
    let ok = unsafe { (api().warp_to)(c.as_ptr(), sp.x, sp.y, sp.z, sp.heading_deg) != 0 };
    if ok {
        if let Ok(mut last) = TOUR_LAST.lock() {
            *last = Some(Instant::now());
        }
    }
    ok
}

// ---------------------------------------------------------------------------
// Native GTA VI Pause Menu -> Settings ("Teleport") Callbacks
// ---------------------------------------------------------------------------

unsafe extern "C" fn get_action_ready(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    unsafe { *out_mod = 0 };
    0
}

unsafe extern "C" fn set_warp_waypoint(_ud: *mut c_void, idx: u32) {
    if idx != 0 {
        if unsafe { (api().is_ingame)() } != 0 {
            let _ = unsafe { (api().warp_to_waypoint)() };
        } else {
            *PENDING_WARP.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingWarp::Waypoint);
            api().log_str("[MOD:Teleport] Waypoint warp queued — close Pause Menu to teleport");
        }
    }
}

unsafe extern "C" fn get_selected_spot(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    unsafe { *out_mod = 0 };
    SPOT_IDX.load(Ordering::Relaxed) % (SPOTS.len() as u32)
}

unsafe extern "C" fn set_selected_spot(_ud: *mut c_void, idx: u32) {
    let i = (idx as usize) % SPOTS.len();
    SPOT_IDX.store(i as u32, Ordering::Relaxed);
    if unsafe { (api().is_ingame)() } != 0 {
        let _ = execute_spot_warp(i);
    } else {
        *PENDING_WARP.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingWarp::Spot(i));
        api().log_str(&format!(
            "[MOD:Teleport] Queued warp to '{}' — close Pause Menu to teleport",
            SPOTS[i].name
        ));
    }
}

unsafe extern "C" fn set_quick_spot(ud: *mut c_void, idx: u32) {
    if idx != 0 {
        let spot_i = (ud as usize) % SPOTS.len();
        SPOT_IDX.store(spot_i as u32, Ordering::Relaxed);
        if unsafe { (api().is_ingame)() } != 0 {
            let _ = execute_spot_warp(spot_i);
        } else {
            *PENDING_WARP.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingWarp::Spot(spot_i));
            api().log_str(&format!(
                "[MOD:Teleport] Queued warp to '{}' — close Pause Menu to teleport",
                SPOTS[spot_i].name
            ));
        }
    }
}

unsafe extern "C" fn get_tour(_ud: *mut c_void, out_mod: *mut u8) -> u32 {
    let on = TOUR_ACTIVE.load(Ordering::Relaxed);
    unsafe { *out_mod = u8::from(on) };
    u32::from(on)
}

unsafe extern "C" fn set_tour(_ud: *mut c_void, idx: u32) {
    let on = idx != 0;
    TOUR_ACTIVE.store(on, Ordering::Relaxed);
    if let Ok(mut last) = TOUR_LAST.lock() {
        *last = None;
    }
    api().log_str(if on {
        "[MOD:Teleport] Auto-Benchmark Tour STARTED (12s dwell per open-world spot)"
    } else {
        "[MOD:Teleport] Auto-Benchmark Tour STOPPED"
    });
}

// ---------------------------------------------------------------------------
// Per-Tick Gameplay Handler (F6 / F9 / F11 / Deferred Pause Warp / Tour)
// ---------------------------------------------------------------------------

unsafe extern "C" fn on_game_tick(_ud: *mut c_void) {
    let host = api();
    if unsafe { (host.is_ingame)() } == 0 {
        return;
    }

    // Optional unattended benchmark tour via YS_WARP_TEST=1
    if !AUTO_TEST_STARTED.load(Ordering::Relaxed)
        && std::env::var("YS_WARP_TEST").is_ok_and(|v| v.trim() == "1")
        && !AUTO_TEST_STARTED.swap(true, Ordering::AcqRel)
    {
        TOUR_ACTIVE.store(true, Ordering::Release);
        host.log_str("[MOD:Teleport] YS_WARP_TEST=1 detected: starting automated open-world teleport benchmark");
    }

    const VK_F6: i32 = 0x75;
    const VK_F9: i32 = 0x78;
    const VK_F11: i32 = 0x7A;
    let f9 = (unsafe { GetAsyncKeyState(VK_F9) } as u16 & 0x8000) != 0;
    let f6 = (unsafe { GetAsyncKeyState(VK_F6) } as u16 & 0x8000) != 0;
    let f11 = (unsafe { GetAsyncKeyState(VK_F11) } as u16 & 0x8000) != 0;
    let now_mask = u32::from(f9) | (u32::from(f6) << 1) | (u32::from(f11) << 2);
    let prev_mask = KEY_MASK.swap(now_mask, Ordering::Relaxed);
    let pressed = now_mask & !prev_mask;

    if (pressed & 4) != 0 {
        let on = !TOUR_ACTIVE.load(Ordering::Relaxed);
        TOUR_ACTIVE.store(on, Ordering::Release);
        host.log_str(if on {
            "[MOD:Teleport] F11 Auto-Benchmark Tour: STARTED (12s dwell per spot)"
        } else {
            "[MOD:Teleport] F11 Auto-Benchmark Tour: STOPPED"
        });
    }

    if unsafe { (host.is_warp_busy)() } != 0 {
        return;
    }

    // Execute any warp selected from the Pause Menu the instant the player closes the Pause Menu!
    if let Some(pending) = PENDING_WARP.lock().unwrap_or_else(|e| e.into_inner()).take() {
        match pending {
            PendingWarp::Waypoint => {
                let _ = unsafe { (host.warp_to_waypoint)() };
            }
            PendingWarp::Spot(i) => {
                let _ = execute_spot_warp(i);
            }
        }
        return;
    }

    if (pressed & 1) != 0 {
        let idx = (SPOT_IDX.fetch_add(1, Ordering::Relaxed) as usize) % SPOTS.len();
        let _ = execute_spot_warp(idx);
        return;
    }

    if (pressed & 2) != 0 {
        let _ = unsafe { (host.warp_to_waypoint)() };
        return;
    }

    if TOUR_ACTIVE.load(Ordering::Acquire) {
        if let Ok(last) = TOUR_LAST.lock() {
            let due = match *last {
                None => true,
                Some(t) => t.elapsed() >= Duration::from_secs(12),
            };
            if due {
                let idx = (SPOT_IDX.fetch_add(1, Ordering::Relaxed) as usize) % SPOTS.len();
                let _ = execute_spot_warp(idx);
            }
        }
    }
}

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

    let cat = host.register_category("Teleport", MENU_PAGE_UI);
    if cat != 0 {
        host.register_row(
            cat,
            "Map Waypoint",
            1,
            "Warp to GPS Waypoint (F6)",
            "Place a waypoint on the GTA VI Pause Map, then step right here (or press F6 in-world) to teleport.",
            &["Ready", "Warp to Waypoint"],
            get_action_ready,
            set_warp_waypoint,
            std::ptr::null_mut(),
        );
        host.register_row(
            cat,
            "Vice City Locations",
            2,
            "Quick Destination (F9)",
            "Select a Vice City landmark to warp immediately upon closing the Pause Menu (or press F9 in-world).",
            &[
                "Vice Beach - Ocean Strip",
                "Vice City - Downtown",
                "Leonida - Highway Overpass",
                "Vice City - Midtown Ave",
                "Vice Beach - North Strip",
            ],
            get_selected_spot,
            set_selected_spot,
            std::ptr::null_mut(),
        );
        for (i, sp) in SPOTS.iter().enumerate() {
            host.register_row(
                cat,
                "Direct Landmarks",
                3,
                sp.name,
                "Step right to queue an immediate teleport to this Vice City location.",
                &["Ready", "Teleport Here"],
                get_action_ready,
                set_quick_spot,
                i as *mut c_void,
            );
        }
        host.register_row(
            cat,
            "Benchmarking",
            4,
            "Auto-Benchmark Tour (F11)",
            "Cycles automatically through all 5 Vice City spots every 12 seconds for performance testing.",
            &["Off", "Running (12s / Spot)"],
            get_tour,
            set_tour,
            std::ptr::null_mut(),
        );
    }

    unsafe { (host.register_tick)(on_game_tick, std::ptr::null_mut()) };
    host.log_str("[MOD:Teleport] Registered native Pause Menu 'Teleport' category + F6/F9/F11 hotkeys");
    0
}
