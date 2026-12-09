//! Native PC Performance `.recomp` Hooks for RAGE 1.0.2.1:
//! - Descriptor Table Fills & Global Descriptor Table Serialization (`tablefill`, `global_tables`)
//! - Bindless View Slot Deferred Recycling (`view_pool_free` -> `foxhunt_gpu::slotfree` + `descriptor`)
//! - Write-Combined Heap On-Demand Commit/Decommit (`wcdemand`: `wc_heap_alloc` / `wc_heap_free`)
//! - Reflex Low-Latency Frame Markers & Pipeline Compile Wait (`ingame_tick`, `post_frame_token`, `render_phases_create`)
//! - Streaming Texture Mip Detail Band (`stream_band` -> `foxhunt_gpu::cardmem`)
//! - Streaming Pager Replacement (`stream_pager` -> `foxhunt_gpu::pager` + `pieces`)
//! - Streamed Physical Chunk Finalization (`streamed_final` -> `foxhunt_gpu::streamed`)

use std::cell::Cell;
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, TryLockError};
use std::time::{Duration, Instant};

use crate::heap_events::InstallHookFn;

pub type VirtAllocFn = extern "system" fn(*mut c_void, usize, u32, u64, u32) -> *mut c_void;
pub type DsInFlightFn = extern "C" fn(usize, usize) -> u8;
pub type HookImportFn =
    extern "C" fn(*const c_char, *const c_char, *const c_void, *mut *const c_void) -> i32;

// ===========================================================================
// Verified RAGE 1.0.2.1 RVAs & Globals (all detours pre-relocated in `.recomp`)
// ===========================================================================

// Descriptor table fills + persistent global tables
const RVA_DESC_TABLE_FILL_GFX: u32 = 0x04D9_EFD0;
const RVA_DESC_TABLE_FILL_CMP: u32 = 0x04EE_C8E0;
const GLOBAL_DESC_OBJECTS: usize = 0x0765_0D90;
const GLOBAL_DESC_COUNT: usize = 124;
const GLOBAL_DESC_MADE: usize = 0x0765_118C;
const GLOBAL_DESC_LAYOUT_AT: usize = 8;
const GLOBAL_DESC_TABLE_AT: usize = 0x10;

// Global descriptor table bind serialization
const RVA_GLOBAL_TABLE_BIND_GFX: u32 = 0x004D_5880;
const RVA_GLOBAL_TABLE_BIND_CMP: u32 = 0x0010_2830;
const GLOBAL_TABLE_WRITTEN_RVA: usize = 0x0765_1190;
const GLOBAL_TABLE_BLOCKS: usize = 62;

// Bindless view pool free
const RVA_VIEW_POOL_FREE: u32 = 0x04FB_0580;

// Write-combined heap on-demand
const WC_HEAP_ALLOCATOR_RVA: usize = 0x071C_2808;
const RVA_WC_HEAP_ALLOC: u32 = 0x0221_A620;
const RVA_WC_HEAP_FREE: u32 = 0x053E_A000;

// Reflex & render phases pipeline sync
const RVA_INGAME_TICK: u32 = 0x0081_2620;
const RVA_POST_FRAME_TOKEN: u32 = 0x0248_44D0;
const RVA_RENDER_PHASES_CREATE: u32 = 0x01D8_7EF0;

// Stream band texture detail drop
const RVA_STREAM_BAND: u32 = 0x04F5_0520;

// Streaming pager replacements
const RVA_PAGER_INIT: u32 = 0x01E6_C110;
const RVA_PAGER_ALLOC_MAP: u32 = 0x0014_C640;
const RVA_PAGER_FREE_MAP: u32 = 0x04F8_ED40;
const RVA_PAGER_SPAN_ENCODE: u32 = 0x04FF_D920;
const RVA_PAGER_READBACK_DEST: u32 = 0x0097_99E0;

const PAGER_LOCK_RVA: usize = 0x071B_FAD8;
const PAGER_LOCK_FN_RVA: usize = 0x0000_4B40;
const PAGER_UNLOCK_FN_RVA: usize = 0x04D9_DAB0;
const PAGER_USED_RVA: usize = 0x098D_26D8;
const PAGER_BUDGET_RVA: usize = 0x09C3_E060;
const PAGER_STARVED_RVA: usize = 0x098D_26D0;
const PAGER_PEAK_RVA: usize = 0x075D_DB98;
const PAGER_CATEGORIES_RVA: usize = 0x098D_26E0;
const PAGER_PRERESERVED_RVA: usize = 0x071B_F970;
const PAGER_PRERESERVED_SIZE_RVA: usize = 0x071B_F980;
const PAGER_WINDOW_A_RVA: usize = 0x09E1_DAC0;
const PAGER_WINDOW_SIZE_RVA: usize = 0x09E1_DAC8;
const PAGER_WINDOW_B_RVA: usize = 0x09E1_DAD0;

// Readback helper functions inside retail 1.0.2.1
const RB_SUBSTITUTE: usize = 0x0248_4B20;
const RB_BLOCKS: usize = 0x0515_1F10;
const RB_BITS: usize = 0x04D9_F3C0;
const RB_GETTER: usize = 0x0097_9BC0;
const RB_SET_GETTER: usize = 0x0019_C380;
const RB_COPY_WANTED: usize = 0x04F6_68F0;
const RB_NEW16: usize = 0x04F9_7130;
const RB_PLAIN_SIZE: usize = 0x0097_9820;

// Streamed physical chunks finalization
const RVA_STREAMED_PLACE: u32 = 0x050F_75C0;
const RVA_STREAMED_RELEASE: u32 = 0x04F8_EB60;
const RVA_STREAMED_RELEASE_MAP: u32 = 0x04F8_EA40;
const RVA_VERTEX_FILL_0: u32 = 0x009B_1CC0;
const RVA_VERTEX_FILL_1: u32 = 0x00F8_33E0;
const RVA_VERTEX_FILL_2: u32 = 0x0336_1680;

// DXR Raytracing BVH structure memory
const RVA_BVH_ALLOC: u32 = 0x056A_BF90;
const RVA_BVH_FREE: u32 = 0x00BF_AFB0;
const BVH_ARENA_RVA: usize = 0x0842_0808;
const BVH_ALLOC_FAIL_RVA: usize = 0x0840_DB20;

// Bink2 Video Planes Writeback (tex_bink_writeback_frame_planes, verified build 1.0.2.1)
const RVA_VIDEO_PLANES: u32 = 0x0532_F140;
const VIDEO_NO_TEXTURES_AT: usize = 408;
const VIDEO_STATE_AT: usize = 452;
const VIDEO_PLAYING: u8 = 9;
const VIDEO_SET_AT: usize = 108;
const VIDEO_SETS_AT: usize = 112;
const VIDEO_SET_STRIDE: usize = 80;
const VIDEO_PLANE_STRIDE: usize = 16;
const VIDEO_SETS: usize = 3;
const VIDEO_PLANES: usize = 5;

// In-Game Warp & Benchmark Telemetry RVAs (verified build 1.0.2.1)
const WARP_LOCAL_PLAYER: usize = 0x0AB5_6E38;
const WARP_UI_FRONTEND: usize = 0x0984_8C01;
const WARP_MGR_ACTIVE: usize = 0x09DD_7D4D;
const WARP_BUSY: usize = 0x0712_878D;
const WARP_PARAMS_INIT: usize = 0x01AB_46F0;
const WARP_START_PLAYER: usize = 0x01C0_F870;
const WARP_WAYPOINT_MGR: usize = 0x074F_C268;
const WARP_SECTOR_SIZE: f32 = 32.0;

// Verified build 1.0.2.1 BLAKE3 identity (used to select build tables in `foxhunt-game`)
const RETAIL_BLAKE3: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const TLS_INDEX_RVA: usize = 0x06E0_8B2C;
const WC_HEAP_CAP: u64 = 0xF000_0000;
const ALIAS_PAGES_CAP: u32 = 0x8000;

/// Returns the calling thread's static TLS block for the main `game_pc_native.exe` image.
pub(crate) fn title_tls_block() -> usize {
    let base = PERF_IMAGE_BASE.load(Ordering::Acquire);
    let array: usize;
    // SAFETY: reads the Windows x64 TEB ThreadLocalStoragePointer at gs:[0x58].
    unsafe {
        std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly, preserves_flags));
    }
    let index = if base != 0 {
        // SAFETY: `TlsIndex` is a 4-byte global in the mapped retail PE image.
        unsafe { ((base + TLS_INDEX_RVA) as *const u32).read_volatile() as usize }
    } else {
        0
    };
    // SAFETY: the TEB TLS array has a valid slot for `index`.
    unsafe { ((array + index * 8) as *const usize).read() }
}

/// Enlarges the title's write-combined heap (`0xF000_0000`) and alias pool (`0x8000` 64 KiB pages = 2 GiB)
/// so 1440p/4K PC render targets fit without hitting console memory-size asserts.
fn patch_capacities(base: usize) -> u32 {
    let Some(c) = foxhunt_game::hooks::hooks(RETAIL_BLAKE3).and_then(|h| h.capacities.as_ref()) else {
        return 0;
    };
    let mut patched = 0u32;
    for &(rva, size) in &c.wc_heap {
        // SAFETY: verified 1.0.2.1 image mapped at `base`, before title threads start.
        if unsafe { foxhunt_loader::patch(base + rva, &size.to_le_bytes(), &WC_HEAP_CAP.to_le_bytes()) }.is_ok() {
            patched += 1;
        }
    }
    if let Ok(table) = foxhunt_loader::near_data(base + c.alias_page_table, ALIAS_PAGES_CAP as usize * 8) {
        let lea = |rva: usize, head: [u8; 3], to: usize| -> Option<[u8; 7]> {
            let disp = i32::try_from(to as i64 - (base + rva + 7) as i64).ok()?;
            let mut code = [0u8; 7];
            code[..3].copy_from_slice(&head);
            code[3..].copy_from_slice(&disp.to_le_bytes());
            Some(code)
        };
        let image = base + c.alias_page_table;
        let mut moved = 0usize;
        for &(rva, head) in &c.alias_page_table_uses {
            let ok = match (lea(rva, head, image), lea(rva, head, table)) {
                (Some(old), Some(new)) => unsafe { foxhunt_loader::patch(base + rva, &old, &new) }.is_ok(),
                _ => false,
            };
            if !ok {
                break;
            }
            moved += 1;
        }
        if moved == c.alias_page_table_uses.len() {
            for &(rva, opcode, count) in &c.alias_pages {
                let make = |n: u32| {
                    let mut code = [opcode; 5];
                    code[1..].copy_from_slice(&n.to_le_bytes());
                    code
                };
                if unsafe { foxhunt_loader::patch(base + rva, &make(count), &make(ALIAS_PAGES_CAP)) }.is_ok() {
                    patched += 1;
                }
            }
            crate::log_msg(&format!(
                "[GPU-BRIDGE] Capacities enlarged: WC_HEAP=0x{WC_HEAP_CAP:X}, ALIAS_POOL={} MiB (table=0x{table:X})",
                ALIAS_PAGES_CAP as usize >> 4
            ));
        } else {
            for &(rva, head) in &c.alias_page_table_uses[..moved] {
                if let (Some(old), Some(new)) = (lea(rva, head, image), lea(rva, head, table)) {
                    let _ = unsafe { foxhunt_loader::patch(base + rva, &new, &old) };
                }
            }
        }
    }
    patched
}

/// Patches RAGE's constant buffer uploads to 256-byte alignment (`mov r8d, 0x10` -> `mov r8d, 0x100`)
/// so every draw binds constant tables directly in-place instead of copying 11,000+ CBVs/frame to scratch.
fn patch_constant_uploads(base: usize) -> u32 {
    let Some(hooks) = foxhunt_game::hooks::hooks(RETAIL_BLAKE3).filter(|h| !h.constant_alignments.is_empty()) else {
        return 0;
    };
    let placed = hooks
        .constant_alignments
        .iter()
        .filter(|&&rva| unsafe {
            foxhunt_loader::patch(base + rva, &[0x41, 0xB8, 0x10, 0, 0, 0], &[0x41, 0xB8, 0, 1, 0, 0]).is_ok()
        })
        .count() as u32;
    crate::log_msg(&format!(
        "[GPU-BRIDGE] Patched {placed}/{} constant buffer uploads to 256-byte in-place alignment",
        hooks.constant_alignments.len()
    ));
    placed
}

// ===========================================================================
// Telemetry Counters
// ===========================================================================

static PERF_IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
static INGAME_TICKS: AtomicU64 = AtomicU64::new(0);
static WC_ALLOCS: AtomicU64 = AtomicU64::new(0);
static WC_FREES: AtomicU64 = AtomicU64::new(0);
static STREAM_BAND_CALLS: AtomicU64 = AtomicU64::new(0);
static PAGER_ALLOCS: AtomicU64 = AtomicU64::new(0);
static VIEW_SLOT_FREES: AtomicU64 = AtomicU64::new(0);
static BVH_HOOKED: AtomicBool = AtomicBool::new(false);
static WARPS_TRIGGERED: AtomicU64 = AtomicU64::new(0);

pub fn ingame_ticks() -> u64 {
    INGAME_TICKS.load(Ordering::Relaxed)
}
pub fn wc_allocs() -> u64 {
    WC_ALLOCS.load(Ordering::Relaxed)
}
pub fn wc_frees() -> u64 {
    WC_FREES.load(Ordering::Relaxed)
}
pub fn stream_band_calls() -> u64 {
    STREAM_BAND_CALLS.load(Ordering::Relaxed)
}
pub fn pager_allocs() -> u64 {
    PAGER_ALLOCS.load(Ordering::Relaxed)
}
pub fn view_slot_frees() -> u64 {
    VIEW_SLOT_FREES.load(Ordering::Relaxed)
}
pub fn bvh_hooked() -> u32 {
    u32::from(BVH_HOOKED.load(Ordering::Relaxed))
}
pub fn warps_triggered() -> u64 {
    WARPS_TRIGGERED.load(Ordering::Relaxed)
}

// ===========================================================================
// 1. Descriptor Table Fills (`foxhunt_gpu::tablefill`)
// ===========================================================================

static TABLE_FILLS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

fn table_filled<const N: usize>(block: u64, layout: u64, table: u64) -> u64 {
    let orig: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(TABLE_FILLS[N].load(Ordering::Acquire)) };
    let r = orig(block, layout, table);
    foxhunt_gpu::tablefill::filled(table, layout);
    r
}

extern "system" fn table_filled_gfx(block: u64, layout: u64, table: u64) -> u64 {
    table_filled::<0>(block, layout, table)
}

extern "system" fn table_filled_cmp(block: u64, layout: u64, table: u64) -> u64 {
    table_filled::<1>(block, layout, table)
}

// ===========================================================================
// 2. Global Descriptor Table Bind Serialization
// ===========================================================================

static GLOBAL_TABLE_BINDS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static GLOBAL_TABLE_WRITTEN: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static GLOBAL_TABLE_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static GLOBAL_TABLE_INSIDE: Cell<bool> = const { Cell::new(false) };
}

fn global_table_bound<const N: usize>(context: u64, block: u64) -> u64 {
    let orig: extern "system" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(GLOBAL_TABLE_BINDS[N].load(Ordering::Acquire)) };
    let index = block as u32 as usize;
    let written = index < GLOBAL_TABLE_WRITTEN[1].load(Ordering::Relaxed)
        && unsafe { ((GLOBAL_TABLE_WRITTEN[0].load(Ordering::Relaxed) + index) as *const u8).read_volatile() } & 1 != 0;
    if written || GLOBAL_TABLE_INSIDE.get() {
        return orig(context, block);
    }
    let held = match GLOBAL_TABLE_LOCK.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => GLOBAL_TABLE_LOCK.lock().unwrap_or_else(|e| e.into_inner()),
    };
    GLOBAL_TABLE_INSIDE.set(true);
    let r = orig(context, block);
    GLOBAL_TABLE_INSIDE.set(false);
    drop(held);
    r
}

extern "system" fn global_table_bound_gfx(context: u64, block: u64) -> u64 {
    global_table_bound::<0>(context, block)
}

extern "system" fn global_table_bound_cmp(context: u64, block: u64) -> u64 {
    global_table_bound::<1>(context, block)
}

// ===========================================================================
// 3. Bindless View Pool Slot Recycling (`foxhunt_gpu::slotfree` + `descriptor`)
// ===========================================================================

extern "system" fn view_pool_freed(slot: u64) -> u64 {
    VIEW_SLOT_FREES.fetch_add(1, Ordering::Relaxed);
    foxhunt_gpu::descriptor::view_slot_freeing(slot);
    foxhunt_gpu::slotfree::defer(slot);
    foxhunt_gpu::descriptor::view_slot_freed(slot);
    0
}

// ===========================================================================
// 4. Write-Combined Heap On-Demand (`foxhunt_gpu::wcdemand`)
// ===========================================================================

static WC_HEAP_ALLOC_ORIG: AtomicUsize = AtomicUsize::new(0);
static WC_HEAP_FREE_ORIG: AtomicUsize = AtomicUsize::new(0);

extern "system" fn wc_heap_alloc(allocator: u64, size: u64, align: u64) -> u64 {
    WC_ALLOCS.fetch_add(1, Ordering::Relaxed);
    let orig: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(WC_HEAP_ALLOC_ORIG.load(Ordering::Acquire)) };
    let at = orig(allocator, size, align);
    foxhunt_gpu::wcdemand::allocated(allocator as usize, at as usize, size as usize);
    at
}

extern "system" fn wc_heap_free(allocator: u64, at: u64) -> u64 {
    WC_FREES.fetch_add(1, Ordering::Relaxed);
    foxhunt_gpu::wcdemand::freeing(allocator as usize, at as usize);
    let orig: extern "system" fn(u64, u64) -> u64 =
        unsafe { std::mem::transmute(WC_HEAP_FREE_ORIG.load(Ordering::Acquire)) };
    orig(allocator, at)
}

// ===========================================================================
// 5. Reflex Low-Latency & Render Phase Pipeline Sync
// ===========================================================================

static INGAME_TICK_ORIG: AtomicUsize = AtomicUsize::new(0);
static POST_FRAME_TOKEN_ORIG: AtomicUsize = AtomicUsize::new(0);
static PHASES_CREATE_ORIG: AtomicUsize = AtomicUsize::new(0);

extern "system" fn ingame_ticking(state: usize) -> usize {
    INGAME_TICKS.fetch_add(1, Ordering::Relaxed);
    let orig: extern "system" fn(usize) -> usize =
        unsafe { std::mem::transmute(INGAME_TICK_ORIG.load(Ordering::Acquire)) };
    foxhunt_gpu::reflex::tick_begin();
    let r = orig(state);
    warp_tick_poll();
    foxhunt_gpu::reflex::tick_end();
    r
}

// ===========================================================================
// 5b. Native PC In-Game Teleport & Open-World Benchmark Suite (F9/F10/F11)
// ===========================================================================

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(vkey: i32) -> i16;
}

#[repr(C, align(16))]
struct AlignedVec4([f32; 4]);

#[repr(C, align(16))]
struct WarpParamsBuf([u8; 0x80]);

struct WarpSpot {
    name: &'static str,
    x: f32,
    y: f32,
    z: f32,
    heading_deg: f32,
}

const BENCH_SPOTS: [WarpSpot; 5] = [
    WarpSpot { name: "Vice Beach - Ocean Strip", x: 1448.1, y: 360.0, z: 10.0, heading_deg: 270.0 },
    WarpSpot { name: "Vice City - Downtown", x: -2.1, y: 51.2, z: 10.0, heading_deg: 180.0 },
    WarpSpot { name: "Vice Beach - South Promenade", x: 1250.0, y: -350.0, z: 10.0, heading_deg: 90.0 },
    WarpSpot { name: "Leonida - Highway Overpass", x: -450.0, y: 950.0, z: 25.0, heading_deg: 0.0 },
    WarpSpot { name: "Vice City - Bayfront", x: 640.0, y: -120.0, z: 12.0, heading_deg: 45.0 },
];

static WARP_SPOT_IDX: AtomicU32 = AtomicU32::new(0);
static WARP_KEY_MASK: AtomicU32 = AtomicU32::new(0);
static TOUR_ACTIVE: AtomicBool = AtomicBool::new(false);
static TOUR_LAST: Mutex<Option<Instant>> = Mutex::new(None);
static AUTO_BENCH_STARTED: AtomicBool = AtomicBool::new(false);

fn ptr_ok(p: u64) -> bool {
    p >= 0x10000 && p < 0x0000_8000_0000_0000
}

unsafe fn read_player_xyz(base: usize) -> Option<[f32; 3]> {
    unsafe {
        let ped = ((base + WARP_LOCAL_PLAYER) as *const u64).read_unaligned();
        if !ptr_ok(ped) {
            return None;
        }
        let lx = ((ped + 0x70) as *const f32).read_unaligned();
        let ly = ((ped + 0x74) as *const f32).read_unaligned();
        let lz = ((ped + 0x78) as *const f32).read_unaligned();
        let packed = ((ped + 0x7C) as *const u32).read_unaligned();
        let sx = (packed & 0xFFFF) as i16 as f32;
        let sy = ((packed >> 16) & 0xFFFF) as i16 as f32;
        let x = lx + sx * WARP_SECTOR_SIZE;
        let y = ly + sy * WARP_SECTOR_SIZE;
        (x.is_finite() && y.is_finite() && lz.is_finite()).then_some([x, y, lz])
    }
}

unsafe fn read_gps_waypoint(base: usize) -> Option<(f32, f32)> {
    unsafe {
        let wp_mgr = ((base + WARP_WAYPOINT_MGR) as *const u64).read_unaligned();
        if !ptr_ok(wp_mgr) {
            return None;
        }
        let blip = ((wp_mgr + 0x08) as *const u64).read_unaligned();
        let pending = ((wp_mgr + 0x2E) as *const u8).read();
        if blip != 0 || pending != 0 {
            let x = ((wp_mgr + 0x14) as *const f32).read_unaligned();
            let y = ((wp_mgr + 0x18) as *const f32).read_unaligned();
            if x.is_finite() && y.is_finite() && (x.abs() > 0.01 || y.abs() > 0.01) {
                return Some((x, y));
            }
        }
        None
    }
}

unsafe fn trigger_player_warp(base: usize, label: &str, x: f32, y: f32, z: f32, heading_deg: f32) -> bool {
    type WarpInitFn = unsafe extern "system" fn(
        *mut WarpParamsBuf,
        *const AlignedVec4,
        *const AlignedVec4,
        f32,
        u8,
        u8,
        f32,
    ) -> *mut WarpParamsBuf;
    type StartWarpFn = unsafe extern "system" fn(*const WarpParamsBuf) -> u8;

    let init_fn: WarpInitFn = unsafe { std::mem::transmute(base + WARP_PARAMS_INIT) };
    let start_fn: StartWarpFn = unsafe { std::mem::transmute(base + WARP_START_PLAYER) };

    let mut params = WarpParamsBuf([0u8; 0x80]);
    let pos = AlignedVec4([x, y, z, 0.0]);
    let vel = AlignedVec4([0.0, 0.0, 0.0, 0.0]);
    let heading_rad = heading_deg
        .to_radians()
        .clamp(-std::f32::consts::PI, std::f32::consts::PI);

    let ok = unsafe {
        init_fn(&mut params, &pos, &vel, heading_rad, 1, 1, -1.0f32);
        start_fn(&params) != 0
    };
    if ok {
        WARPS_TRIGGERED.fetch_add(1, Ordering::Relaxed);
        let msg = format!("[WARP] Teleported to {label} ({x:.1}, {y:.1}, {z:.1}) hdg={heading_deg:.0}");
        tracing::info!("{msg}");
        crate::log_msg(&msg);
    }
    ok
}

fn warp_tick_poll() {
    let base = PERF_IMAGE_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    let (in_world, busy) = unsafe {
        let frontend = ((base + WARP_UI_FRONTEND) as *const u8).read_volatile() != 0;
        let mgr_active = ((base + WARP_MGR_ACTIVE) as *const u8).read_volatile() != 0;
        let warp_busy = ((base + WARP_BUSY) as *const u8).read_volatile() != 0;
        let pos = read_player_xyz(base);
        let spawned = pos.is_some_and(|p| p[0].abs() > 1.0 || p[1].abs() > 1.0);
        (!frontend && spawned, mgr_active || warp_busy)
    };
    if !in_world {
        return;
    }

    // Optional automated benchmark mode via env var `YS_WARP_TEST=1`
    if !AUTO_BENCH_STARTED.load(Ordering::Relaxed)
        && std::env::var("YS_WARP_TEST").is_ok_and(|v| v.trim() == "1")
        && !AUTO_BENCH_STARTED.swap(true, Ordering::AcqRel)
    {
        TOUR_ACTIVE.store(true, Ordering::Release);
        crate::log_msg("[WARP] YS_WARP_TEST=1 detected: starting automated open-world teleport benchmark");
    }

    // Edge-detect F9 (0x78), F6 (0x75, moved off F10 so F10 opens the Pause & Settings Menu), F11 (0x7A)
    const VK_F9: i32 = 0x78;
    const VK_F6: i32 = 0x75;
    const VK_F11: i32 = 0x7A;
    let f9 = (unsafe { GetAsyncKeyState(VK_F9) } as u16 & 0x8000) != 0;
    let f6 = (unsafe { GetAsyncKeyState(VK_F6) } as u16 & 0x8000) != 0;
    let f11 = (unsafe { GetAsyncKeyState(VK_F11) } as u16 & 0x8000) != 0;
    let now_mask = (u32::from(f9)) | (u32::from(f6) << 1) | (u32::from(f11) << 2);
    let prev_mask = WARP_KEY_MASK.swap(now_mask, Ordering::Relaxed);
    let pressed = now_mask & !prev_mask;

    if (pressed & 4) != 0 {
        let on = !TOUR_ACTIVE.load(Ordering::Relaxed);
        TOUR_ACTIVE.store(on, Ordering::Release);
        let msg = if on {
            "[WARP] F11 Auto-Benchmark Tour: STARTED (12s dwell per open-world spot)"
        } else {
            "[WARP] F11 Auto-Benchmark Tour: STOPPED"
        };
        tracing::info!("{msg}");
        crate::log_msg(msg);
    }

    if busy {
        return;
    }

    if (pressed & 1) != 0 {
        // F9: warp to next curated open-world benchmark spot
        let idx = (WARP_SPOT_IDX.fetch_add(1, Ordering::Relaxed) as usize) % BENCH_SPOTS.len();
        let sp = &BENCH_SPOTS[idx];
        unsafe { trigger_player_warp(base, sp.name, sp.x, sp.y, sp.z, sp.heading_deg) };
        if let Ok(mut t) = TOUR_LAST.lock() {
            *t = Some(Instant::now());
        }
        return;
    }

    if (pressed & 2) != 0 {
        // F6: warp to active Pause Map GPS Waypoint
        if let Some((wx, wy)) = unsafe { read_gps_waypoint(base) } {
            unsafe { trigger_player_warp(base, "Map Waypoint", wx, wy, 25.0, 0.0) };
        } else {
            crate::log_msg("[WARP] F6 pressed but no active Map GPS Waypoint set");
        }
        return;
    }

    if TOUR_ACTIVE.load(Ordering::Acquire) {
        if let Ok(mut last) = TOUR_LAST.lock() {
            let due = match *last {
                None => true,
                Some(t) => t.elapsed() >= Duration::from_secs(12),
            };
            if due {
                let idx = (WARP_SPOT_IDX.fetch_add(1, Ordering::Relaxed) as usize) % BENCH_SPOTS.len();
                let sp = &BENCH_SPOTS[idx];
                if unsafe { trigger_player_warp(base, sp.name, sp.x, sp.y, sp.z, sp.heading_deg) } {
                    *last = Some(Instant::now());
                }
            }
        }
    }
}

// ===========================================================================
// 5c. DXR Raytracing BVH Structure Memory (`foxhunt_gpu::bvh`)
// ===========================================================================

static BVH_ALLOC_ORIG: AtomicUsize = AtomicUsize::new(0);
static BVH_FREE_ORIG: AtomicUsize = AtomicUsize::new(0);

extern "system" fn bvh_alloc(size: u64) -> u64 {
    foxhunt_gpu::bvh::structure_block(size, |sz| {
        let orig: extern "system" fn(u64) -> u64 =
            unsafe { std::mem::transmute(BVH_ALLOC_ORIG.load(Ordering::Acquire)) };
        orig(sz)
    })
}

extern "system" fn bvh_freed(memory: u64) -> u64 {
    if !foxhunt_gpu::bvh::structure_freed(memory) {
        return 0;
    }
    let orig: extern "system" fn(u64) -> u64 =
        unsafe { std::mem::transmute(BVH_FREE_ORIG.load(Ordering::Acquire)) };
    orig(memory)
}

extern "system" fn frame_token_posting(token: u64) -> u64 {
    let orig: extern "system" fn(u64) -> u64 =
        unsafe { std::mem::transmute(POST_FRAME_TOKEN_ORIG.load(Ordering::Acquire)) };
    foxhunt_gpu::reflex::frame_posted(token);
    orig(token)
}

extern "system" fn phases_created() -> u64 {
    let orig: extern "system" fn() -> u64 =
        unsafe { std::mem::transmute(PHASES_CREATE_ORIG.load(Ordering::Acquire)) };
    crate::log_msg("[GPU-BRIDGE] frame_render_phases_create() entered");
    let r = orig();
    if std::env::var("FOXHUNT_WAIT_ALL_PSOS").is_ok_and(|v| v.trim() == "1") {
        crate::log_msg("[GPU-BRIDGE] FOXHUNT_WAIT_ALL_PSOS=1: waiting for all queued PSOs...");
        foxhunt_gpu::pipeline::wait_until_all_made();
    } else {
        crate::log_msg("[GPU-BRIDGE] frame_render_phases_create() complete (background PSO workers continue asynchronously)");
    }
    r
}

// ===========================================================================
// 5d. Bink2 Video Planes Upload (`foxhunt_gpu::texevents::video_written`)
// ===========================================================================

static VIDEO_WRITEBACK_ORIG: AtomicUsize = AtomicUsize::new(0);
static VIDEO_CALLS: AtomicU64 = AtomicU64::new(0);

extern "system" fn video_planes_written_back(player: u64, b: u64, c: u64, d: u64) -> u64 {
    use foxhunt_gpu::texevents::VideoSkip;
    let orig: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(VIDEO_WRITEBACK_ORIG.load(Ordering::Acquire)) };
    let result = orig(player, b, c, d);
    let p = player as *const u8;
    if p.is_null() {
        return result;
    }
    let (no_textures, state) = unsafe { (p.add(VIDEO_NO_TEXTURES_AT).read(), p.add(VIDEO_STATE_AT).read()) };
    let vc = VIDEO_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if vc <= 5 || vc == 60 {
        crate::log_msg(&format!(
            "[VIDEO] planes_written_back #{vc}: player={player:#x} no_tex={no_textures} state={state}"
        ));
    }
    if no_textures != 0 {
        foxhunt_gpu::texevents::video_skipped(VideoSkip::NoTextures);
        return result;
    }
    if state != VIDEO_PLAYING {
        foxhunt_gpu::texevents::video_skipped(VideoSkip::NotPlaying);
        return result;
    }
    let set = unsafe { p.add(VIDEO_SET_AT).cast::<u32>().read_unaligned() };
    if (set as usize) >= VIDEO_SETS {
        foxhunt_gpu::texevents::video_skipped(VideoSkip::SetIndex);
        return result;
    }
    let mut present = Vec::with_capacity(VIDEO_PLANES);
    for plane in 0..VIDEO_PLANES {
        let (buffer, allocate) = unsafe {
            let at = p.add(VIDEO_SETS_AT + VIDEO_SET_STRIDE * (set as usize) + VIDEO_PLANE_STRIDE * plane);
            (at.cast::<u64>().read_unaligned(), at.add(8).cast::<u32>().read_unaligned())
        };
        if allocate != 0 && buffer != 0 {
            present.push((plane as u32, buffer as usize));
        }
    }
    foxhunt_gpu::texevents::video_written(pager_windows(), player as usize, set, &present);
    result
}

// ===========================================================================
// 6. Stream Band Texture Detail (`foxhunt_gpu::cardmem`)
// ===========================================================================

extern "system" fn stream_band(d2: f32, thresholds: *const f32, n: u32, scale: f32) -> u32 {
    STREAM_BAND_CALLS.fetch_add(1, Ordering::Relaxed);
    let x = d2 * scale;
    let i = if n == 0 || thresholds.is_null() {
        0
    } else {
        let slice = unsafe { std::slice::from_raw_parts(thresholds, n as usize) };
        slice.iter().position(|&t| t > x).unwrap_or(n as usize)
    };
    let band = 3u32.saturating_sub(i as u32);
    band.saturating_sub(foxhunt_gpu::cardmem::texture_drop())
}

// ===========================================================================
// 7. Streaming Pager (`foxhunt_gpu::pager` + `pieces`) & Streamed Finalization
// ===========================================================================

struct PagerGlobals {
    base: usize,
    window_a: usize,
    window_size: usize,
    window_b: usize,
    prereserved: usize,
    prereserved_size: usize,
}

static PAGER_GLOBALS: OnceLock<PagerGlobals> = OnceLock::new();
static XMEM_VALLOC: OnceLock<VirtAllocFn> = OnceLock::new();
static DS_IN_FLIGHT: OnceLock<DsInFlightFn> = OnceLock::new();

static STREAMED_RELEASE_ORIG: AtomicUsize = AtomicUsize::new(0);
static STREAMED_RELEASE_MAP_ORIG: AtomicUsize = AtomicUsize::new(0);
static VERTEX_FILLS_ORIG: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

fn ds_in_flight_shim(at: usize, len: usize) -> bool {
    DS_IN_FLIGHT.get().is_some_and(|f| f(at, len) != 0)
}

fn pager_windows() -> foxhunt_gpu::streamed::Windows {
    let Some(g) = PAGER_GLOBALS.get() else {
        return foxhunt_gpu::streamed::Windows { cpu: 0, size: 0, gpu: 0 };
    };
    unsafe {
        foxhunt_gpu::streamed::Windows {
            cpu: (g.window_a as *const usize).read_volatile(),
            size: (g.window_size as *const usize).read_volatile(),
            gpu: (g.window_b as *const usize).read_volatile(),
        }
    }
}

extern "system" fn pager_init(window_size: u64, _pool_size: u64) -> u64 {
    let Some(g) = PAGER_GLOBALS.get() else {
        return 0;
    };
    let Some(&valloc) = XMEM_VALLOC.get() else {
        return 0;
    };
    let read = |at: usize| unsafe { (at as *const u64).read_volatile() };
    if read(g.window_a) != 0 {
        return 0;
    }
    let (pre, pre_size) = (read(g.prereserved), read(g.prereserved_size));
    let size = if pre != 0 && pre_size != 0 { pre_size } else { window_size } as usize;
    const MEM_RESERVE: u32 = 0x2000;
    const PAGE_READWRITE: u32 = 4;
    let arena = valloc(std::ptr::null_mut(), size, MEM_RESERVE, 0x21, PAGE_READWRITE);
    if arena.is_null() {
        foxhunt_gpu::pager::not_reserved(size);
        return 0;
    }
    foxhunt_gpu::pager::open(arena as usize, size);
    let pieces = valloc(std::ptr::null_mut(), size, MEM_RESERVE, 0x21, PAGE_READWRITE);
    if pieces.is_null() {
        foxhunt_gpu::pieces::not_reserved(size);
    } else {
        foxhunt_gpu::pieces::open(pieces as usize, size);
    }
    unsafe {
        (g.window_size as *mut u64).write_volatile(size as u64);
        (g.window_b as *mut u64).write_volatile(arena as u64);
        (g.window_a as *mut u64).write_volatile(arena as u64);
    }
    1
}

extern "system" fn pager_alloc_map(_cmds: usize, map: *mut u8) -> u64 {
    PAGER_ALLOCS.fetch_add(1, Ordering::Relaxed);
    u64::from(unsafe { foxhunt_gpu::pager::alloc_map(map) })
}

extern "system" fn pager_free_map(_cmds: usize, map: *mut u8) {
    unsafe { foxhunt_gpu::pager::free_map(map) }
}

extern "system" fn pager_span_encode(_address: u64, _size: u64) -> u64 {
    0
}

extern "system" fn pager_readback_dest(item: *mut u8) -> u64 {
    let Some(g) = PAGER_GLOBALS.get() else {
        return 0;
    };
    let at = |rva: usize| g.base + rva;
    let (substitute, blocks, bits, getter, set_getter, copy_wanted, new16, plain_size) = unsafe {
        (
            std::mem::transmute::<usize, extern "system" fn(u32) -> u32>(at(RB_SUBSTITUTE)),
            std::mem::transmute::<usize, extern "system" fn(u32, u32, u32) -> u32>(at(RB_BLOCKS)),
            std::mem::transmute::<usize, extern "system" fn(u32) -> u32>(at(RB_BITS)),
            std::mem::transmute::<usize, extern "system" fn(*mut u8) -> usize>(at(RB_GETTER)),
            std::mem::transmute::<usize, extern "system" fn(*mut u8, usize)>(at(RB_SET_GETTER)),
            std::mem::transmute::<usize, extern "system" fn(usize, u8) -> u64>(at(RB_COPY_WANTED)),
            std::mem::transmute::<usize, extern "system" fn(u64) -> u64>(at(RB_NEW16)),
            std::mem::transmute::<usize, extern "system" fn(*mut u8) -> u32>(at(RB_PLAIN_SIZE)),
        )
    };
    unsafe {
        let mut format = u32::from(item.add(0xF).read());
        if (format <= 0x37 && (0x0080_0100_0010_0000u64 >> format) & 1 != 0) || format == 0x76 {
            format = substitute(format);
            item.add(0xF).write(format as u8);
        }
        let texture = item.add(0x30).cast::<*mut u8>().read_unaligned();
        let bc = (format.wrapping_sub(0x46) as u8) < 0xF
            || (format.wrapping_sub(0x5E) as u8) < 6
            || (format.wrapping_sub(0x79) as u8) < 4;
        let shift = u32::from(bc) * 2;
        let width = blocks(u32::from(item.add(8).cast::<u16>().read_unaligned()), format, 0);
        let height = blocks(u32::from(item.add(0xA).cast::<u16>().read_unaligned()), format, 0);
        let row = (bits(format).wrapping_mul(width) >> ((shift ^ 3) & 31)).wrapping_add(0xFF) & 0xFFFF_FF00;
        let pitch = if row >= 0x101 { row } else { 0x100 };
        item.add(0x58).cast::<u32>().write_unaligned(pitch);
        let depth = if item.add(0xE).read() == 3 {
            u32::from(item.add(0xC).cast::<u16>().read_unaligned())
        } else {
            1
        };
        item.add(0x24)
            .cast::<u32>()
            .write_unaligned(depth.wrapping_mul(height).wrapping_mul(pitch >> shift));
        item.add(0x50).cast::<u64>().write_unaligned(0);

        // A texture written by the GPU card: give the readback item a host copyback block
        // in plain layout so CPU readers see the GPU's pixels cleanly.
        let resource = texture.add(0x20).cast::<usize>().read_unaligned();
        if crate::copyback::card_written(resource) {
            let mut block = [0u64; 4];
            let b = block.as_mut_ptr().cast::<u8>();
            std::ptr::copy_nonoverlapping(item.add(8).cast_const(), b, 14);
            b.add(8).write(0);
            b.add(0xC).write(b.add(0xC).read() & !0x10);
            b.add(0xE).write(texture.add(0x10).read() & 3);
            b.add(0x18)
                .cast::<u32>()
                .write_unaligned(u32::from(texture.add(0xE).cast::<u16>().read_unaligned()));
            b.add(0x1C).write(item.add(0x48).read());
            let layout = getter(b);
            set_getter(item, layout);
            return crate::copyback::item_block(item as usize, resource, layout);
        }

        let mut block = [0u64; 4];
        let b = block.as_mut_ptr().cast::<u8>();
        b.cast::<u64>().write_unaligned(texture.add(0x38).cast::<u64>().read_unaligned());
        b.add(6).cast::<u64>().write_unaligned(texture.add(0x3E).cast::<u64>().read_unaligned());
        b.add(0xE).write(texture.add(0x10).read() & 3);
        b.add(0x10).cast::<u64>().write_unaligned(item.add(0x40).cast::<u64>().read_unaligned());
        b.add(0x18)
            .cast::<u32>()
            .write_unaligned(u32::from(texture.add(0xE).cast::<u16>().read_unaligned()));
        b.add(0x1C).write(item.add(0x48).read());
        set_getter(item, getter(b));

        let mut memory = texture.add(0x18).cast::<u64>().read_unaligned();
        if memory == 0 {
            let resource = texture.add(0x20).cast::<*mut usize>().read_unaligned();
            let vtable = resource.read() as *const usize;
            let gpu_address: extern "system" fn(*mut usize) -> u64 = std::mem::transmute(vtable.add(11).read());
            memory = gpu_address(resource);
        }
        let bytes = u32::from(texture.add(0xC).cast::<u16>().read_unaligned() & 0xFFF)
            .wrapping_mul(texture.add(8).cast::<u32>().read_unaligned());
        if copy_wanted(texture.add(0x30).cast::<usize>().read_unaligned(), texture.add(0x44).read()) != 0 {
            memory = new16(u64::from(bytes));
            item.add(0x50).cast::<u64>().write_unaligned(memory);
        }
        item.add(0x18).cast::<u64>().write_unaligned(memory);
        let size = if bytes != 0 { bytes } else { plain_size(item.add(8)) };
        item.add(0x24).cast::<u32>().write_unaligned(size);
        u64::from(size)
    }
}

unsafe fn physical_chunks(map: *const u8) -> Vec<(usize, usize)> {
    unsafe {
        let (virtuals, physicals) = (usize::from(map.read()), usize::from(map.add(1).read()));
        (virtuals..virtuals + physicals)
            .map(|i| {
                let chunk = map.add(16 + 24 * i).cast::<u64>();
                (chunk.add(1).read_unaligned() as usize, chunk.add(2).read_unaligned() as usize)
            })
            .collect()
    }
}

extern "system" fn chunks_placed(map: *const u8) {
    if map.is_null() {
        return;
    }
    let chunks = unsafe { physical_chunks(map) };
    foxhunt_gpu::streamed::placed(pager_windows(), &chunks);
}

extern "system" fn chunk_released(address: u64, size: u64, is_physical: u64) -> u64 {
    let orig: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(STREAMED_RELEASE_ORIG.load(Ordering::Acquire)) };
    if is_physical & 0xff != 0 {
        foxhunt_gpu::streamed::released(
            pager_windows(),
            address as usize,
            size as usize,
            foxhunt_gpu::streamed::Release::Chunk,
        );
    }
    orig(address, size, is_physical)
}

extern "system" fn map_released(manager: usize, map: *const u8) -> u64 {
    let orig: extern "system" fn(usize, *const u8) -> u64 =
        unsafe { std::mem::transmute(STREAMED_RELEASE_MAP_ORIG.load(Ordering::Acquire)) };
    if !map.is_null() {
        let (whole, chunks) = unsafe { (map.add(2).cast::<u16>().read_unaligned() != 0, physical_chunks(map)) };
        let windows = pager_windows();
        for (address, size) in chunks {
            if address != 0 && (whole || size < 0x801) {
                foxhunt_gpu::streamed::released(windows, address, size, foxhunt_gpu::streamed::Release::InMap);
            }
        }
    }
    orig(manager, map)
}

fn vertex_copy_filled<const N: usize>(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    let orig: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(VERTEX_FILLS_ORIG[N].load(Ordering::Acquire)) };
    let result = orig(owner, b, c, d);
    if owner != 0 {
        let (memory, len) = unsafe {
            let copy = (owner as *const u8).add(32).cast::<usize>().read_unaligned();
            let buffer = if copy == 0 {
                0
            } else {
                (copy as *const u8).add(32).cast::<usize>().read_unaligned()
            };
            if buffer == 0 {
                (0, 0)
            } else {
                let p = buffer as *const u8;
                let count = p.add(8).cast::<u32>().read_unaligned() as usize;
                let stride = (p.add(0xC).cast::<u16>().read_unaligned() & 0xFFF) as usize;
                let mem = p.add(0x18).cast::<u64>().read_unaligned() as usize;
                (mem, count * stride)
            }
        };
        foxhunt_gpu::streamed::filled(pager_windows(), memory, len);
    }
    result
}

extern "system" fn vertex_copy_filled_0(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    vertex_copy_filled::<0>(owner, b, c, d)
}
extern "system" fn vertex_copy_filled_1(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    vertex_copy_filled::<1>(owner, b, c, d)
}
extern "system" fn vertex_copy_filled_2(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    vertex_copy_filled::<2>(owner, b, c, d)
}

// ===========================================================================
// 11. DLSS Super Resolution & Frame Generation (`upscaler_mode` + `camera_source`)
// ===========================================================================

static UPSCALER_PICK_ORIG: AtomicUsize = AtomicUsize::new(0);
static UPSCALER_CAPS_ADDR: AtomicUsize = AtomicUsize::new(0);
static FSR_RENDER_SIZE_ORIG: AtomicUsize = AtomicUsize::new(0);
static RESET_SIZES_ORIG: AtomicUsize = AtomicUsize::new(0);
static VIEWPORTS_CFG: OnceLock<(foxhunt_game::hooks::Viewports, usize)> = OnceLock::new();

fn dlssfg_camera() -> Option<foxhunt_gpu::dlssfg::Camera> {
    let (v, base) = VIEWPORTS_CFG.get()?;
    let block = title_tls_block();
    if block == 0 {
        return None;
    }
    // SAFETY: title TLS block and viewport globals in the mapped retail 1.0.2.1 image.
    unsafe {
        let flags = ((block + v.thread_flags) as *const u32).read_unaligned();
        let index = ((base + v.index[usize::from(flags & v.thread_mask != 0)]) as *const i32).read_volatile();
        if !(0..16).contains(&index) {
            return None;
        }
        let record = base + v.table + index as usize * v.record;
        let matrix = ((record + v.camera) as *const [[f32; 4]; 4]).read_volatile();
        let [near, far, fov_degrees, aspect] = ((record + v.perspective) as *const [f32; 4]).read_volatile();
        Some(foxhunt_gpu::dlssfg::Camera { matrix, near, far, fov_degrees, aspect })
    }
}

extern "system" fn upscaler_mode_picked() -> u32 {
    let orig: extern "system" fn() -> u32 =
        unsafe { std::mem::transmute(UPSCALER_PICK_ORIG.load(Ordering::Acquire)) };
    let picked = orig();
    let caps = unsafe { (UPSCALER_CAPS_ADDR.load(Ordering::Relaxed) as *const u8).read_volatile() };
    let answered = if picked == 6 && (caps & 0x40) != 0 && foxhunt_gpu::dlss::answers() {
        7
    } else {
        picked
    };
    foxhunt_gpu::dlss::mode_picked(picked, answered);
    answered
}

extern "system" fn fsr_render_size(
    fsr: usize,
    width: *mut i32,
    height: *mut i32,
    out_width: i32,
    out_height: i32,
) -> i32 {
    let orig: extern "system" fn(usize, *mut i32, *mut i32, i32, i32) -> i32 =
        unsafe { std::mem::transmute(FSR_RENDER_SIZE_ORIG.load(Ordering::Acquire)) };
    orig(fsr, width, height, out_width, out_height);
    let (w, h) = foxhunt_gpu::dlss::render_size(out_width, out_height);
    unsafe {
        width.write(w);
        height.write(h);
    }
    h
}

extern "system" fn reset_sizes() {
    foxhunt_gpu::dlss::resetting();
    let orig: extern "system" fn() =
        unsafe { std::mem::transmute(RESET_SIZES_ORIG.load(Ordering::Acquire)) };
    orig();
}

fn install_dlss_hooks(
    image_base: usize,
    install_fn: InstallHookFn,
    hook_import_fn: HookImportFn,
) -> u32 {
    if !foxhunt_gpu::dlss::wanted() {
        return 0;
    }
    let Some(mode) = foxhunt_game::hooks::hooks(RETAIL_BLAKE3).and_then(|h| h.upscaler_mode) else {
        return 0;
    };
    let dll = c"amd_fidelityfx_loader_xbox";
    let syms: [(&std::ffi::CStr, *const c_void); 4] = [
        (c"ffxCreateContext", foxhunt_gpu::dlss::create_context as *const c_void),
        (c"ffxDestroyContext", foxhunt_gpu::dlss::destroy_context as *const c_void),
        (c"ffxDispatch", foxhunt_gpu::dlss::dispatch as *const c_void),
        (c"ffxQuery", foxhunt_gpu::dlss::query as *const c_void),
    ];
    let mut hooked_imps = 0u32;
    for (sym, entry) in syms {
        let mut orig: *const c_void = std::ptr::null();
        if hook_import_fn(dll.as_ptr(), sym.as_ptr(), entry, &mut orig) != 0 {
            hooked_imps += 1;
        }
    }
    if hooked_imps != 4 {
        crate::log_msg(&format!("[GPU-BRIDGE] DLSS IAT hook skipped (found {hooked_imps}/4 ffx imports)"));
        return 0;
    }
    UPSCALER_CAPS_ADDR.store(image_base + mode.caps, Ordering::Relaxed);
    let mut n = 0u32;
    let rs_ok = place(
        install_fn,
        mode.render_size.rva as u32,
        fsr_render_size as *const c_void,
        Some(&FSR_RENDER_SIZE_ORIG),
    );
    if !rs_ok {
        return 0;
    }
    n += 1;
    let pick_ok = place(
        install_fn,
        mode.pick.rva as u32,
        upscaler_mode_picked as *const c_void,
        Some(&UPSCALER_PICK_ORIG),
    );
    if !pick_ok {
        return n;
    }
    n += 1;
    if place(
        install_fn,
        mode.reset_sizes.rva as u32,
        reset_sizes as *const c_void,
        Some(&RESET_SIZES_ORIG),
    ) {
        foxhunt_gpu::dlss::reset_hooked(image_base + mode.reset_request);
        n += 1;
    }
    if let Some(vp) = foxhunt_game::hooks::hooks(RETAIL_BLAKE3).and_then(|h| h.viewports) {
        let _ = VIEWPORTS_CFG.set((vp, image_base));
        foxhunt_gpu::dlssfg::set_camera_source(dlssfg_camera);
    }
    crate::log_msg(&format!(
        "[GPU-BRIDGE] DLSS SR/FG upscaler hooks installed (4 ffx IAT + {n} upscaler detours + camera_source)"
    ));
    n
}

// ===========================================================================
// Master Installer (Loader-Lock Safe inside DllMain before title code runs)
// ===========================================================================

fn place(install_fn: InstallHookFn, rva: u32, hook: *const c_void, orig_slot: Option<&AtomicUsize>) -> bool {
    let mut orig: *const c_void = std::ptr::null();
    if install_fn(rva, hook, &mut orig) != 0 {
        if let Some(slot) = orig_slot {
            slot.store(orig as usize, Ordering::Release);
        }
        true
    } else {
        false
    }
}

pub fn install_all(
    image_base: usize,
    install_fn: InstallHookFn,
    valloc_fn: Option<VirtAllocFn>,
    ds_in_flight_fn: Option<DsInFlightFn>,
    hook_import_fn: Option<HookImportFn>,
) -> u32 {
    PERF_IMAGE_BASE.store(image_base, Ordering::Release);
    let disabled = std::env::var("YS_DISABLE_HOOKS").unwrap_or_default().to_ascii_lowercase();
    let skip = |tag: &str| disabled == "all" || disabled.split(',').any(|s| s.trim() == tag);
    if !disabled.is_empty() {
        crate::log_msg(&format!("[GPU-BRIDGE] YS_DISABLE_HOOKS={disabled}"));
    }
    let mut count = 0u32;

    // 0. Expand parallel subrender recording threads (5 -> 8 PC threads) BEFORE other hooks.
    if !skip("subrender") {
        crate::subrender::recording_threads(RETAIL_BLAKE3, image_base);
    }

    // 0b. Patch constant buffer uploads to 256-byte alignment (in-place CBV binding, eliminates 11k copies/frame).
    if !skip("constants") {
        count += patch_constant_uploads(image_base);
    }

    // 1. Graphics Frame-Heap Feed (17 hooks -> GPU compute scatter-copy)
    if !skip("heap") {
        count += crate::heap_events::install(image_base, install_fn);
    }

    // 2. Descriptor Table Fills (2 hooks + persistent global tables)
    if !skip("tables") {
        foxhunt_gpu::tablefill::persistent_tables(
            image_base + GLOBAL_DESC_OBJECTS,
            GLOBAL_DESC_COUNT,
            image_base + GLOBAL_DESC_MADE,
            GLOBAL_DESC_LAYOUT_AT,
            GLOBAL_DESC_TABLE_AT,
        );
        if place(install_fn, RVA_DESC_TABLE_FILL_GFX, table_filled_gfx as *const c_void, Some(&TABLE_FILLS[0])) {
            count += 1;
        }
        if place(install_fn, RVA_DESC_TABLE_FILL_CMP, table_filled_cmp as *const c_void, Some(&TABLE_FILLS[1])) {
            count += 1;
        }

        // 3. Global Descriptor Table Bind Serialization (2 hooks)
        GLOBAL_TABLE_WRITTEN[0].store(image_base + GLOBAL_TABLE_WRITTEN_RVA, Ordering::Relaxed);
        GLOBAL_TABLE_WRITTEN[1].store(GLOBAL_TABLE_BLOCKS, Ordering::Relaxed);
        if place(
            install_fn,
            RVA_GLOBAL_TABLE_BIND_GFX,
            global_table_bound_gfx as *const c_void,
            Some(&GLOBAL_TABLE_BINDS[0]),
        ) {
            count += 1;
        }
        if place(
            install_fn,
            RVA_GLOBAL_TABLE_BIND_CMP,
            global_table_bound_cmp as *const c_void,
            Some(&GLOBAL_TABLE_BINDS[1]),
        ) {
            count += 1;
        }
    }

    // 4. Bindless View Pool Deferred Slot Recycling (1 hook)
    if !skip("slotfree") {
        let mut orig: *const c_void = std::ptr::null();
        if install_fn(RVA_VIEW_POOL_FREE, view_pool_freed as *const c_void, &mut orig) != 0 && !orig.is_null() {
            foxhunt_gpu::slotfree::placed(orig as usize);
            count += 1;
        }
    }

    // 5. Write-Combined Heap On-Demand Commit/Decommit (2 hooks)
    if !skip("wcdemand") {
        foxhunt_gpu::title_wc_heap(image_base + WC_HEAP_ALLOCATOR_RVA);
        let wc_a = place(install_fn, RVA_WC_HEAP_ALLOC, wc_heap_alloc as *const c_void, Some(&WC_HEAP_ALLOC_ORIG));
        let wc_f = place(install_fn, RVA_WC_HEAP_FREE, wc_heap_free as *const c_void, Some(&WC_HEAP_FREE_ORIG));
        if wc_a {
            count += 1;
        }
        if wc_f {
            count += 1;
        }
        if wc_a && wc_f {
            foxhunt_gpu::wcdemand::arm(image_base + WC_HEAP_ALLOCATOR_RVA);
        }
        if !skip("capacities") {
            count += patch_capacities(image_base);
        }
    }

    // 6. Reflex Low-Latency & Render Phase Pipeline Sync (3 hooks)
    if !skip("reflex") {
        if place(install_fn, RVA_INGAME_TICK, ingame_ticking as *const c_void, Some(&INGAME_TICK_ORIG)) {
            count += 1;
        }
        if place(install_fn, RVA_POST_FRAME_TOKEN, frame_token_posting as *const c_void, Some(&POST_FRAME_TOKEN_ORIG)) {
            count += 1;
        }
        if place(install_fn, RVA_RENDER_PHASES_CREATE, phases_created as *const c_void, Some(&PHASES_CREATE_ORIG)) {
            count += 1;
        }
    }

    // 7. Stream Band Texture Detail (1 replacement)
    if !skip("band") && place(install_fn, RVA_STREAM_BAND, stream_band as *const c_void, None) {
        foxhunt_gpu::cardmem::texture_drop_placed();
        count += 1;
    }

    // 8. Streaming Pager Replacement (5 replacements) + Streamed Physical Chunk Finalization (6 hooks)
    if !skip("pager") && let (Some(valloc), Some(in_flight)) = (valloc_fn, ds_in_flight_fn) {
        let _ = XMEM_VALLOC.set(valloc);
        let _ = DS_IN_FLIGHT.set(in_flight);
        let _ = PAGER_GLOBALS.set(PagerGlobals {
            base: image_base,
            window_a: image_base + PAGER_WINDOW_A_RVA,
            window_size: image_base + PAGER_WINDOW_SIZE_RVA,
            window_b: image_base + PAGER_WINDOW_B_RVA,
            prereserved: image_base + PAGER_PRERESERVED_RVA,
            prereserved_size: image_base + PAGER_PRERESERVED_SIZE_RVA,
        });
        foxhunt_gpu::pager::install(
            foxhunt_gpu::pager::Title {
                lock: image_base + PAGER_LOCK_RVA,
                lock_fn: image_base + PAGER_LOCK_FN_RVA,
                unlock_fn: image_base + PAGER_UNLOCK_FN_RVA,
                used: image_base + PAGER_USED_RVA,
                budget: image_base + PAGER_BUDGET_RVA,
                starved: image_base + PAGER_STARVED_RVA,
                peak: image_base + PAGER_PEAK_RVA,
                categories: image_base + PAGER_CATEGORIES_RVA,
            },
            ds_in_flight_shim,
            None,
        );
        let pager_repls: [(u32, *const c_void); 5] = [
            (RVA_PAGER_INIT, pager_init as *const c_void),
            (RVA_PAGER_ALLOC_MAP, pager_alloc_map as *const c_void),
            (RVA_PAGER_FREE_MAP, pager_free_map as *const c_void),
            (RVA_PAGER_SPAN_ENCODE, pager_span_encode as *const c_void),
            (RVA_PAGER_READBACK_DEST, pager_readback_dest as *const c_void),
        ];
        for (rva, hook) in pager_repls {
            if place(install_fn, rva, hook, None) {
                count += 1;
            }
        }

        // Streamed finalization hooks (releases first, then placement, plus vertex copy fills)
        let fills: [(u32, *const c_void, usize); 3] = [
            (RVA_VERTEX_FILL_0, vertex_copy_filled_0 as *const c_void, 0),
            (RVA_VERTEX_FILL_1, vertex_copy_filled_1 as *const c_void, 1),
            (RVA_VERTEX_FILL_2, vertex_copy_filled_2 as *const c_void, 2),
        ];
        for (rva, hook, idx) in fills {
            if place(install_fn, rva, hook, Some(&VERTEX_FILLS_ORIG[idx])) {
                count += 1;
            }
        }
        let rel1 = place(install_fn, RVA_STREAMED_RELEASE, chunk_released as *const c_void, Some(&STREAMED_RELEASE_ORIG));
        let rel2 = place(
            install_fn,
            RVA_STREAMED_RELEASE_MAP,
            map_released as *const c_void,
            Some(&STREAMED_RELEASE_MAP_ORIG),
        );
        if rel1 {
            count += 1;
        }
        if rel2 {
            count += 1;
        }
        if rel1 && rel2 && place(install_fn, RVA_STREAMED_PLACE, chunks_placed as *const c_void, None) {
            count += 1;
        }

        // Bink2 video frame plane upload hook (uses pager_windows() above)
        if place(
            install_fn,
            RVA_VIDEO_PLANES,
            video_planes_written_back as *const c_void,
            Some(&VIDEO_WRITEBACK_ORIG),
        ) {
            count += 1;
        }

        // Mip streaming & loaded texture handle replacements (REQUIRED whenever stream_pager is active)
        if !skip("mips") {
            match crate::mips::install(RETAIL_BLAKE3, image_base) {
                Ok(()) => {
                    count += 25;
                    crate::log_msg("[GPU-BRIDGE] Installed 23 mips function replacements + 2 ramp call-sites");
                }
                Err(e) => {
                    crate::log_msg(&format!("[GPU-BRIDGE] WARNING mips::install failed: {e}"));
                }
            }
        }
    }

    // 9. Streamed GPU Geometry Pieces (6 replacements) + Write-Combined Finalization (8 detours)
    if !skip("pieces") {
        count += crate::pieces::install(image_base, install_fn);
    }

    // 9b. GPU->CPU Readback Buffer Copybacks (water/ocean/readback CPU views: 7 replacements + 1 call-site)
    if !skip("copyback") {
        match crate::copyback::install(RETAIL_BLAKE3, image_base, install_fn) {
            Ok(n) => {
                count += n;
                crate::log_msg(&format!("[GPU-BRIDGE] Installed {n} copyback hooks (7 replacements + 1 call-site)"));
            }
            Err(e) => {
                crate::log_msg(&format!("[GPU-BRIDGE] WARNING copyback::install failed: {e}"));
            }
        }
    }

    // 10. DXR Raytracing BVH Structure Memory (2 detours + 4 XboxBvhBuilder.dll IAT hooks)
    if !skip("bvh") && let Some(hook_imp) = hook_import_fn {
        foxhunt_gpu::bvh::arena_at(image_base + BVH_ARENA_RVA, Some(image_base + BVH_ALLOC_FAIL_RVA));
        let b_alloc = place(install_fn, RVA_BVH_ALLOC, bvh_alloc as *const c_void, Some(&BVH_ALLOC_ORIG));
        let b_free = place(install_fn, RVA_BVH_FREE, bvh_freed as *const c_void, Some(&BVH_FREE_ORIG));
        if b_alloc {
            count += 1;
        }
        if b_free {
            count += 1;
        }
        if b_alloc && b_free {
            let dll = c"xboxbvhbuilder";
            let syms: [(&std::ffi::CStr, *const c_void, bool); 4] = [
                (
                    c"?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@",
                    foxhunt_gpu::bvh::prebuild as *const c_void,
                    true,
                ),
                (
                    c"?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@",
                    foxhunt_gpu::bvh::build as *const c_void,
                    false,
                ),
                (
                    c"?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@",
                    foxhunt_gpu::bvh::rehydrate as *const c_void,
                    false,
                ),
                (
                    c"?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@",
                    foxhunt_gpu::bvh::copy as *const c_void,
                    false,
                ),
            ];
            let mut hooked_imps = 0u32;
            let mut console_prebuild = 0usize;
            for (sym, entry, is_prebuild) in syms {
                let mut orig: *const c_void = std::ptr::null();
                if hook_imp(dll.as_ptr(), sym.as_ptr(), entry, &mut orig) != 0 {
                    if is_prebuild {
                        console_prebuild = orig as usize;
                    }
                    hooked_imps += 1;
                }
            }
            if hooked_imps == 4 {
                foxhunt_gpu::bvh::now_hooked(console_prebuild);
                BVH_HOOKED.store(true, Ordering::Release);
            }
        }
    }

    // 11. DLSS Super Resolution & Frame Generation (4 ffx IAT + 3 upscaler detours + camera_source)
    if !skip("dlss") && let Some(hook_imp) = hook_import_fn {
        count += install_dlss_hooks(image_base, install_fn, hook_imp);
    }

    // 12. Native RAGE SettingsManager metadata (chained cleanly through RagePcHooks's existing apply/needs_update detours)
    if !skip("settings")
        && let Some(mgr) = foxhunt_game::hooks::hooks(RETAIL_BLAKE3).and_then(|h| h.settings)
    {
        crate::rage_settings::init_metadata(mgr);
    }

    count
}
