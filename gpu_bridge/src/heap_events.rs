//! Native PC Graphics Frame-Heap Feed (`heap_events` -> `foxhunt_gpu::heapfeed`).
//!
//! Hooks all 17 RAGE 1.0.2.1 graphics-heap write/flip/kick/material/drawpacket/view-finish
//! functions via pre-relocated `.recomp` trampolines so `foxhunt_gpu::heapfeed` receives exact
//! CPU-written byte ranges and uploads them through GPU compute scatter-copy instead of falling
//! back to per-buffer host copies.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};

use foxhunt_gpu::heapfeed::{self, Event};
use foxhunt_gpu::reflex;

pub type InstallHookFn = extern "C" fn(u32, *const c_void, *mut *const c_void) -> i32;

// Verified RAGE 1.0.2.1 RVAs (all pre-relocated in `.recomp`)
const RVA_WRITEBACK: u32 = 0x04E4_B670;
const RVA_FLIP: u32 = 0x0267_84B0;
const RVA_ENQUEUE_LISTS: u32 = 0x002A_42D0;
const RVA_ENQUEUE_BATCH: u32 = 0x0060_7530;
const RVA_DISCARD_BATCH: u32 = 0x001F_6130;
const RVA_KICK: u32 = 0x0005_7300;
const RVA_KICK_ASYNC: u32 = 0x0009_4460;
const RVA_END_PHASE_SUBMIT: u32 = 0x0006_0780;
const RVA_MATERIAL_CREATE: u32 = 0x04F9_66A0;
const RVA_MATERIAL_SET_PARAM: u32 = 0x04F9_6890;
const RVA_MATERIAL_COPY_PARAM: u32 = 0x0128_08C0;
const RVA_MATERIAL_SET_TEXTURE: u32 = 0x04F6_69B0;
const RVA_MATERIAL_REBUILD_TEXTURES: u32 = 0x0249_A790;
const RVA_MATERIAL_BIND: u32 = 0x04DA_8BD0;
const RVA_RECORD_REBUILD: u32 = 0x04F3_F640;
const RVA_DRAWPACKET_BUILD: u32 = 0x035A_3B80;
const RVA_VIEW_FINISH: u32 = 0x0003_1890;

// Verified RAGE 1.0.2.1 FrameHeapGlobals
const FH_BASE: usize = 0x077A_E310;
const FH_STATE: usize = 0x077A_E340;
const FH_BUFFERS: usize = 0x077A_E1D0;
const FH_BUFFER_STRIDE: usize = 0x18;
const FH_BUFFER_SLOTS: usize = 3;
const FH_SIZES: usize = 0x077A_E260;
const FH_COUNTS: usize = 0x077A_E280;
const FH_WRITTEN_BACK: [usize; 3] = [1, 2, 3];
const FH_CARDS: [usize; 1] = [4];
const FH_GPUPOOL: usize = 0x077A_E390;
const FH_GPUPOOL_SIZE: usize = 0x077A_E398;

// Verified RAGE 1.0.2.1 TransientPages
const TP_POOL_BASE: usize = 0x075D_F1B8;
const TP_POOL_SIZE: usize = 0x075D_F1D0;
const TP_PAGE_COUNT: usize = 0x075D_F1C8;
const TP_PAGE_SIZE: usize = 0x075D_F1CC;
const TP_BATCH_ENTRIES_AT: usize = 0x58;
const TP_ENTRY_NEXT_AT: usize = 0x70;
const TP_ENTRY_FREED_AT: usize = 0x68;
const TP_PAGE_NEXT_AT: usize = 0x38;
const TP_PAGE_MEMORY_AT: usize = 0x10;
const TP_ENTRY_TAKEN_AT: usize = 0x60;
const TP_PAGE_NEXT_TAKEN_AT: usize = 0x30;
const TP_PAGE_AT: usize = 0x88;
const TP_CURSOR_AT: usize = 0x90;
const TP_LEFT_AT: usize = 0x98;
const TP_TRIM: usize = 0x80;
const TP_CONTEXT_CMDBUF_AT: usize = 0x1_2780;
const TP_SUBMIT_FLAG_AT: usize = 0xC;
const TP_SUBMIT_FLAG: u8 = 1;

// Verified RAGE 1.0.2.1 MaterialInstances
const MAT_HANDLES_AT: usize = 0x30;
const MAT_HANDLE: usize = 16;
const MAT_STAMP_AT: usize = 8;
const MAT_BLOCK_COUNT_AT: usize = 0;
const MAT_BLOCK_SIZES_AT: usize = 24;
const MAT_PARAMS_AT: usize = 80;
const MAT_PARAM_STRIDE: usize = 16;
const MAT_PARAM_BLOCK_AT: usize = 8;
const MAT_PARAM_KIND_AT: usize = 12;
const MAT_PARAM_CONSTANT: u8 = 3;
const MAT_TABLE_SLOTS_AT: usize = 3325;
const MAT_TABLE_SLOT: usize = 4;
const MAT_BIND_ROOT_AT: usize = 0;
const MAT_BIND_VIEW_AT: usize = 1;
const MAT_BIND_TEXTURES_AT: usize = 2;
const MAT_NO_ROOT_CONSTANT: u8 = 0xFF;

// Verified RAGE 1.0.2.1 RecordPool & DrawPacket
const RP_REBUILD_AT: usize = 16;
const RP_INDEX_MASK: u64 = 0x3F_FFFF;
const RP_POOL: usize = 0x08F2_37C8;
const RP_RECORDS_AT: usize = 16;
const RP_STRIDE_AT: usize = 32;
const RP_RECORD: usize = 48;
const DRAW_RECORD_AT: usize = 0x60;
const DRAW_RECORD: usize = 92;

// Verified RAGE 1.0.2.1 ViewItems
const VI_VIEW_AT: usize = 0x184;
const VI_LISTS: usize = 0x0856_3F08;
const VI_LIST_STRIDE: usize = 16;
const VI_COUNT_AT: usize = 4;
const VI_ENTRIES_AT: usize = 8;
const VI_ENTRY: usize = 24;
const VI_ENTRY_ENTITY_AT: usize = 8;
const VI_SKIP_AT: usize = 0x33C;
const VI_SKIP_BIT: u8 = 4;
const VI_ITEM_COUNT_AT: usize = 0x2B0;
const VI_ITEMS_AT: usize = 0x160;
const VI_ITEMS_MOST: usize = 23;
const VI_ITEM_KEY_AT: usize = 0xA0;
const VI_VIEW_SHIFT: u32 = 25;
const VI_SUB_SHIFT: u32 = 23;
const VI_SUB_MASK: u32 = 3;
const VI_LOD_LISTS_AT: usize = 0x28;
const VI_LODS: usize = 4;
const VI_LIST_ENTRY: usize = 4;
const VI_RECORD_COUNT_AT: usize = 32;
const VI_MAP: usize = 0x0876_FC48;
const VI_MAP_GROUP: usize = 0x90;
const VI_ENTRY_OBJECT_AT: usize = 0;
const VI_POOL_AT: usize = 0x30;
const VI_POOLS: usize = 0x0ABB_E7C0;
const VI_POOL_STRIDE_AT: usize = 8;
const VI_POOL_GENERATIONS_AT: usize = 0x28;

static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);

static ORIGINALS: [AtomicUsize; 17] = [const { AtomicUsize::new(0) }; 17];
const WRITEBACK: usize = 0;
const FLIP: usize = 1;
const ENQUEUE_LISTS: usize = 2;
const ENQUEUE_BATCH: usize = 3;
const KICK: usize = 4;
const KICK_ASYNC: usize = 5;
const END_PHASE_SUBMIT: usize = 6;
const MATERIAL_CREATE: usize = 7;
const MATERIAL_SET_PARAM: usize = 8;
const MATERIAL_SET_TEXTURE: usize = 9;
const MATERIAL_REBUILD_TEXTURES: usize = 10;
const MATERIAL_BIND: usize = 11;
const RECORD_REBUILD: usize = 12;
const DRAWPACKET_BUILD: usize = 13;
const DISCARD_BATCH: usize = 14;
const VIEW_FINISH: usize = 15;
const MATERIAL_COPY_PARAM: usize = 16;

static FLIP_COUNT: AtomicU64 = AtomicU64::new(0);
static WRITEBACK_COUNT: AtomicU64 = AtomicU64::new(0);

pub fn flip_count() -> u64 {
    FLIP_COUNT.load(Ordering::Relaxed)
}

pub fn writeback_count() -> u64 {
    WRITEBACK_COUNT.load(Ordering::Relaxed)
}

#[inline]
unsafe fn original<F: Copy>(row: usize) -> F {
    let at = ORIGINALS[row].load(Ordering::Acquire);
    // SAFETY: stored by `.recomp` dispatcher before hook can run.
    unsafe { std::mem::transmute_copy(&at) }
}

#[inline]
unsafe fn load<T: Copy>(address: usize) -> T {
    // SAFETY: caller ensures `address` is readable for `T`.
    unsafe { (address as *const T).read_unaligned() }
}

#[inline]
unsafe fn global<T: Copy>(address: usize) -> T {
    // SAFETY: caller ensures `address` is an aligned title global.
    unsafe { (address as *const T).read_volatile() }
}

static SEEN: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const WALK_STOPPED: usize = 0;
const OUTSIDE: usize = 1;
const STALE_MARK: usize = 2;
const KICK_BELOW_TRIM: usize = 3;
const END_PHASE_BELOW_TRIM: usize = 4;
const ASYNC_KICK_ALLOCATED: usize = 5;
const BIND_WHILE_SETTING: usize = 6;
const BIND_WAITED: usize = 7;

fn seen(what: usize, n: u64) {
    SEEN[what].fetch_add(n, Ordering::Relaxed);
}

const FLIPS_PER_LINE: u64 = 300;
const WALK_GUARD: usize = 1 << 16;

struct Pool {
    base: usize,
    page: usize,
    marks: Box<[AtomicUsize]>,
}

impl Pool {
    fn mark(&self, memory: usize) -> Option<&AtomicUsize> {
        let offset = memory.wrapping_sub(self.base);
        if offset % self.page != 0 {
            return None;
        }
        self.marks.get(offset / self.page)
    }
}

struct Marks {
    // Lock-free `[base, end]` pairs per written-back frame heap (eliminates
    // 4,000+ mutex locks/frame on the `written_back` hot path).
    heaps: [[AtomicUsize; 2]; 3],
    pool: OnceLock<Pool>,
}

static MARKS: Marks = Marks {
    heaps: [const { [const { AtomicUsize::new(0) }, const { AtomicUsize::new(0) }] }; 3],
    pool: OnceLock::new(),
};

impl Marks {
    #[inline]
    fn job_wrote(&self, i: usize, base: usize, end: usize) {
        self.heaps[i][1].store(end, Ordering::Relaxed);
        self.heaps[i][0].store(base, Ordering::Release);
    }

    #[inline]
    fn job_end(&self, i: usize, base: usize) -> Option<usize> {
        let of = self.heaps[i][0].swap(0, Ordering::AcqRel);
        let end = self.heaps[i][1].swap(0, Ordering::Relaxed);
        (of == base && base != 0).then_some(end)
    }

    fn pool(&self, image: usize) -> Option<&Pool> {
        if let Some(pool) = self.pool.get() {
            return Some(pool);
        }
        // SAFETY: title globals written once by `transient_pool_init`.
        let (base, page, count) = unsafe {
            (
                global::<usize>(image + TP_POOL_BASE),
                global::<u32>(image + TP_PAGE_SIZE) as usize,
                global::<u32>(image + TP_PAGE_COUNT) as usize,
            )
        };
        if base == 0 || page == 0 || count == 0 {
            return None;
        }
        let marks = (0..count).map(|_| AtomicUsize::new(0)).collect();
        let _ = self.pool.set(Pool { base, page, marks });
        self.pool.get()
    }
}

extern "system" fn written_back(address: usize, len: usize) -> u64 {
    WRITEBACK_COUNT.fetch_add(1, Ordering::Relaxed);
    // SAFETY: original trampoline pointer.
    let orig: extern "system" fn(usize, usize) -> u64 = unsafe { original(WRITEBACK) };
    if !heapfeed::on() {
        return orig(address, len);
    }
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if image != 0 {
        if len > 0 {
            heapfeed::written(address, len, Event::WriteBack);
        }
        for (i, &heap) in FH_WRITTEN_BACK.iter().enumerate() {
            // SAFETY: title global table.
            let base: usize = unsafe { global(image + FH_BASE + size_of::<u64>() * heap) };
            if base != 0 && base == address {
                MARKS.job_wrote(i, base, address + len);
            }
        }
    }
    orig(address, len)
}

const FRAME_HEAP_BUFFERS: [[&str; 3]; 6] = [
    ["frame heap 0, buffer 0", "frame heap 0, buffer 1", "frame heap 0, buffer 2"],
    ["frame heap 1, buffer 0", "frame heap 1, buffer 1", "frame heap 1, buffer 2"],
    ["frame heap 2, buffer 0", "frame heap 2, buffer 1", "frame heap 2, buffer 2"],
    ["frame heap 3, buffer 0", "frame heap 3, buffer 1", "frame heap 3, buffer 2"],
    ["frame heap 4, buffer 0", "frame heap 4, buffer 1", "frame heap 4, buffer 2"],
    ["frame heap 5, buffer 0", "frame heap 5, buffer 1", "frame heap 5, buffer 2"],
];

extern "system" fn flipping() -> u64 {
    let flips = FLIP_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    // SAFETY: original trampoline pointer.
    let orig: extern "system" fn() -> u64 = unsafe { original(FLIP) };
    reflex::frame_built();
    if !heapfeed::on() {
        return orig();
    }
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if image != 0 {
        // SAFETY: globals of this image during frame flip.
        unsafe { flip_ranges(image) };
        if flips % FLIPS_PER_LINE == 0 {
            print_seen();
        }
    }
    orig()
}

unsafe fn flip_ranges(image: usize) {
    for (i, &heap) in FH_WRITTEN_BACK.iter().enumerate() {
        let (base, state) = unsafe {
            (
                global::<usize>(image + FH_BASE + size_of::<u64>() * heap),
                global::<u64>(image + FH_STATE + size_of::<u64>() * heap),
            )
        };
        let start = MARKS.job_end(i, base).unwrap_or(base);
        let end = base + (state as u32) as usize;
        if base != 0 && end > start {
            heapfeed::written(start, end - start, Event::Flip);
        }
    }
    let mut cards = Vec::with_capacity(FH_CARDS.len() * FH_BUFFER_SLOTS);
    for &heap in &FH_CARDS {
        unsafe {
            let count = (global::<u32>(image + FH_COUNTS + size_of::<u32>() * heap) as usize).min(FH_BUFFER_SLOTS);
            let size = global::<u32>(image + FH_SIZES + size_of::<u32>() * heap) as usize;
            for slot in 0..count {
                let buffer: usize = global(image + FH_BUFFERS + FH_BUFFER_STRIDE * heap + size_of::<u64>() * slot);
                if buffer != 0 && size != 0 {
                    cards.push((buffer, buffer + size));
                }
            }
        }
    }
    heapfeed::cards_own(&cards);

    let mut parts = Vec::with_capacity(FRAME_HEAP_BUFFERS.len() * FH_BUFFER_SLOTS + 1);
    for (heap, names) in FRAME_HEAP_BUFFERS.iter().enumerate().skip(1) {
        unsafe {
            let count = (global::<u32>(image + FH_COUNTS + size_of::<u32>() * heap) as usize).min(FH_BUFFER_SLOTS);
            let size = global::<u32>(image + FH_SIZES + size_of::<u32>() * heap) as usize;
            for (slot, &name) in names.iter().enumerate().take(count) {
                let buffer: usize = global(image + FH_BUFFERS + FH_BUFFER_STRIDE * heap + size_of::<u64>() * slot);
                if buffer != 0 && size != 0 {
                    parts.push(heapfeed::Region {
                        name,
                        from: buffer,
                        to: buffer + size,
                    });
                }
            }
        }
    }
    let (pool, bytes) = unsafe { (global::<usize>(image + FH_GPUPOOL), global::<u64>(image + FH_GPUPOOL_SIZE) as usize) };
    if pool != 0 && bytes != 0 {
        parts.push(heapfeed::Region {
            name: "the gpupool region",
            from: pool,
            to: pool + bytes,
        });
    }
    heapfeed::regions(&parts);

    let (tpool, tbytes) = unsafe { (global::<usize>(image + TP_POOL_BASE), global::<u64>(image + TP_POOL_SIZE) as usize) };
    heapfeed::transient_pool((tpool, tpool + tbytes));
    heapfeed::flipped();
}

fn print_seen() {
    let n = |i: usize| SEEN[i].load(Ordering::Relaxed);
    tracing::debug!(
        "heap events: walk_stopped={} outside={} stale_mark={} kick_below_trim={} end_phase_below_trim={} \
         async_kick_alloc={} bind_while_setting={} bind_waited={}",
        n(WALK_STOPPED),
        n(OUTSIDE),
        n(STALE_MARK),
        n(KICK_BELOW_TRIM),
        n(END_PHASE_BELOW_TRIM),
        n(ASYNC_KICK_ALLOCATED),
        n(BIND_WHILE_SETTING),
        n(BIND_WAITED),
    );
}

unsafe fn walk_freed(image: usize, batch: usize, each: impl FnMut(Option<&Pool>, usize, usize)) {
    unsafe { walk_pages(image, batch, TP_ENTRY_FREED_AT, TP_PAGE_NEXT_AT, each) };
}

unsafe fn walk_pages(
    image: usize,
    batch: usize,
    head_at: usize,
    next_at: usize,
    mut each: impl FnMut(Option<&Pool>, usize, usize),
) {
    let pool = MARKS.pool(image);
    let page = pool.map_or_else(|| unsafe { global::<u32>(image + TP_PAGE_SIZE) } as usize, |p| p.page);
    if batch == 0 || page == 0 {
        return;
    }
    let most = pool.map_or(WALK_GUARD, |p| p.marks.len());
    let (mut entries, mut pages) = (0, 0);
    unsafe {
        let mut entry: usize = load(batch + TP_BATCH_ENTRIES_AT);
        while entry != 0 {
            entries += 1;
            if entries > WALK_GUARD {
                seen(WALK_STOPPED, 1);
                return;
            }
            let mut record: usize = load(entry + head_at);
            while record != 0 {
                pages += 1;
                if pages > most {
                    seen(WALK_STOPPED, 1);
                    return;
                }
                each(pool, load(record + TP_PAGE_MEMORY_AT), page);
                record = load(record + next_at);
            }
            entry = load(entry + TP_ENTRY_NEXT_AT);
        }
    }
}

unsafe fn release_freed(image: usize, batch: usize) {
    unsafe { walk_freed(image, batch, release_page) };
}

#[derive(Clone, Copy, Default)]
struct Held {
    kept: usize,
    left: Option<(usize, usize)>,
}

static LAST_KEPT: Mutex<BTreeMap<usize, (usize, usize)>> = Mutex::new(BTreeMap::new());

unsafe fn enqueue_pages(image: usize, batch: usize, held: Held) {
    let mut freed = Vec::new();
    unsafe {
        walk_freed(image, batch, |pool, memory, page| {
            freed.push(memory);
            release_page(pool, memory, page);
        });
        walk_pages(image, batch, TP_ENTRY_TAKEN_AT, TP_PAGE_NEXT_TAKEN_AT, |_, memory, page| {
            if memory != 0 && memory != held.kept && !freed.contains(&memory) {
                heapfeed::written(memory, page, Event::TransientRetired);
            }
        });
    }
    if let Some((memory, cursor)) = held.left
        && cursor > memory
        && let Some(mark) = MARKS.pool(image).and_then(|p| p.mark(memory))
        && mark.load(Ordering::Acquire) == cursor
    {
        heapfeed::written(memory, cursor - memory, Event::TransientRetired);
    }
}

fn release_page(pool: Option<&Pool>, memory: usize, page: usize) {
    if memory == 0 {
        seen(OUTSIDE, 1);
        return;
    }
    let end = memory + page;
    let mark = match pool.and_then(|p| p.mark(memory)) {
        Some(mark) => mark.swap(0, Ordering::AcqRel),
        None => {
            seen(OUTSIDE, 1);
            0
        }
    };
    let top = match mark {
        0 => end,
        m if (memory..=end).contains(&m) => m,
        _ => {
            seen(STALE_MARK, 1);
            end
        }
    };
    if top > memory {
        heapfeed::written(memory, top - memory, Event::TransientRelease);
    }
}

#[derive(Clone, Copy)]
struct PageState {
    record: usize,
    memory: usize,
    cursor: usize,
    left: usize,
}

unsafe fn page_state(cmdbuf: usize) -> PageState {
    unsafe {
        let record: usize = load(cmdbuf + TP_PAGE_AT);
        PageState {
            record,
            memory: if record == 0 { 0 } else { load(record + TP_PAGE_MEMORY_AT) },
            cursor: load(cmdbuf + TP_CURSOR_AT),
            left: load::<u32>(cmdbuf + TP_LEFT_AT) as usize,
        }
    }
}

fn trimmed(state: PageState) -> usize {
    state.cursor - (state.cursor % TP_TRIM).min(state.left)
}

unsafe fn kept(image: usize, cmdbuf: usize) -> Option<PageState> {
    let state = unsafe { page_state(cmdbuf) };
    if state.record == 0 {
        return None;
    }
    let pool = MARKS.pool(image)?;
    let end = state.memory + pool.page;
    if state.memory == 0 || !(state.memory..=end).contains(&state.cursor) {
        seen(OUTSIDE, 1);
        return None;
    }
    let previous = match pool.mark(state.memory) {
        Some(mark) => mark.swap(state.cursor, Ordering::AcqRel),
        None => {
            seen(OUTSIDE, 1);
            0
        }
    };
    let top = match previous {
        0 => end,
        m if (state.cursor..=end).contains(&m) => m,
        _ => {
            seen(STALE_MARK, 1);
            end
        }
    };
    if top > state.cursor {
        heapfeed::written(state.cursor, top - state.cursor, Event::TransientKick);
    }
    Some(state)
}

#[derive(Clone, Copy)]
struct Keeping {
    cmdbuf: usize,
    entry: PageState,
    below_trim: usize,
}

thread_local! {
    static KEEPING: Cell<Option<Keeping>> = const { Cell::new(None) };
}

struct KeepNote(Option<Keeping>);

impl KeepNote {
    fn new(keeping: Keeping) -> Self {
        KeepNote(KEEPING.replace(Some(keeping)))
    }
}

impl Drop for KeepNote {
    fn drop(&mut self) {
        KEEPING.set(self.0);
    }
}

unsafe fn keep_note(cmdbuf: usize, below_trim: usize) -> KeepNote {
    KeepNote::new(Keeping {
        cmdbuf,
        entry: unsafe { page_state(cmdbuf) },
        below_trim,
    })
}

unsafe fn kept_at_enqueue(image: usize, keeping: Keeping) -> Held {
    let now = unsafe { kept(image, keeping.cmdbuf) };
    let mut last = LAST_KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(now) = now else {
        last.remove(&keeping.cmdbuf);
        return Held::default();
    };
    let before = last.insert(keeping.cmdbuf, (now.memory, now.cursor));
    drop(last);
    if now.record == keeping.entry.record {
        let expected = trimmed(keeping.entry);
        if now.cursor < expected {
            seen(keeping.below_trim, (expected - now.cursor) as u64);
        }
    }
    Held {
        kept: now.memory,
        left: before.filter(|b| b.0 != now.memory),
    }
}

extern "system" fn enqueueing_lists(batch: usize, b: usize, c: usize) -> u64 {
    let orig: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(ENQUEUE_LISTS) };
    if !heapfeed::on() {
        return orig(batch, b, c);
    }
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if image != 0 {
        let held = KEEPING
            .take()
            .map_or_else(Held::default, |keeping| unsafe { kept_at_enqueue(image, keeping) });
        unsafe { enqueue_pages(image, batch, held) };
    }
    orig(batch, b, c)
}

extern "system" fn enqueueing_batch(queue: usize, batch: usize, c: usize) -> u64 {
    let orig: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(ENQUEUE_BATCH) };
    if !heapfeed::on() {
        return orig(queue, batch, c);
    }
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if image != 0 {
        unsafe { release_freed(image, batch) };
    }
    orig(queue, batch, c)
}

extern "system" fn discarding(queue: usize, batch: usize) -> u64 {
    let orig: extern "system" fn(usize, usize) -> u64 = unsafe { original(DISCARD_BATCH) };
    if !heapfeed::on() {
        return orig(queue, batch);
    }
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if image != 0 {
        unsafe {
            walk_freed(image, batch, |pool, memory, _| {
                if let Some(mark) = pool.and_then(|p| p.mark(memory)) {
                    mark.store(0, Ordering::Release);
                }
            });
        }
    }
    orig(queue, batch)
}

extern "system" fn kicking(cmdbuf: usize, token: usize, ctx: usize) -> u64 {
    let orig: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(KICK) };
    if !heapfeed::on() {
        return orig(cmdbuf, token, ctx);
    }
    let _note = unsafe { keep_note(cmdbuf, KICK_BELOW_TRIM) };
    orig(cmdbuf, token, ctx)
}

extern "system" fn phase_submitting(ctx: usize) -> u64 {
    let orig: extern "system" fn(usize) -> u64 = unsafe { original(END_PHASE_SUBMIT) };
    if !heapfeed::on() {
        return orig(ctx);
    }
    let _note = unsafe {
        (load::<u8>(ctx + TP_SUBMIT_FLAG_AT) == TP_SUBMIT_FLAG)
            .then(|| keep_note(ctx + TP_CONTEXT_CMDBUF_AT, END_PHASE_BELOW_TRIM))
    };
    orig(ctx)
}

extern "system" fn kicking_async(cmdbuf: usize, token: usize, cctx: usize) -> u64 {
    let orig: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(KICK_ASYNC) };
    if !heapfeed::on() {
        return orig(cmdbuf, token, cctx);
    }
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if image == 0 {
        return orig(cmdbuf, token, cctx);
    }
    let entry = unsafe { kept(image, cmdbuf) };
    let result = orig(cmdbuf, token, cctx);
    if let Some(entry) = entry {
        let now = unsafe { page_state(cmdbuf) };
        let expected = trimmed(entry);
        if now.record == entry.record && now.cursor < expected {
            heapfeed::written(now.cursor, entry.cursor - now.cursor, Event::TransientKick);
            if let Some(mark) = MARKS.pool(image).and_then(|p| p.mark(entry.memory)) {
                mark.store(now.cursor, Ordering::Release);
            }
            seen(ASYNC_KICK_ALLOCATED, (expected - now.cursor) as u64);
        }
    }
    result
}

struct Instances {
    shader: usize,
    handles: usize,
    blocks: usize,
    slots: usize,
}

unsafe fn instances(material: usize) -> Option<Instances> {
    if material == 0 {
        return None;
    }
    unsafe {
        let p: usize = load(material);
        if p == 0 {
            return None;
        }
        let shader: usize = load(p);
        if shader == 0 {
            return None;
        }
        Some(Instances {
            shader,
            handles: load(material + MAT_HANDLES_AT),
            blocks: usize::from(load::<u8>(shader + MAT_BLOCK_COUNT_AT)),
            slots: usize::from(load::<u8>(p + MAT_TABLE_SLOTS_AT)),
        })
    }
}

fn handle(of: &Instances, i: usize) -> usize {
    of.handles + MAT_HANDLE * i
}

unsafe fn stamp(of: &Instances, i: usize) -> u64 {
    unsafe { load(handle(of, i) + MAT_STAMP_AT) }
}

unsafe fn block_written(of: &Instances, k: usize) {
    if k >= of.blocks {
        return;
    }
    unsafe {
        let sizes: usize = load(of.shader + MAT_BLOCK_SIZES_AT);
        if sizes == 0 {
            return;
        }
        let size = usize::from(load::<u16>(sizes + size_of::<u16>() * k));
        let ptr: usize = load(handle(of, k));
        if ptr != 0 && size != 0 {
            heapfeed::written(ptr, size, Event::Material);
        }
    }
}

unsafe fn table_written(of: &Instances) {
    if of.slots == 0 {
        return;
    }
    let ptr: usize = unsafe { load(handle(of, of.blocks)) };
    if ptr != 0 {
        heapfeed::written(ptr, MAT_TABLE_SLOT * of.slots, Event::Material);
    }
}

struct Setters {
    materials: Mutex<Vec<usize>>,
    done: Condvar,
}

static SETTERS: Setters = Setters {
    materials: Mutex::new(Vec::new()),
    done: Condvar::new(),
};
static SETTING: AtomicUsize = AtomicUsize::new(0);

struct Setting(usize);

impl Setting {
    fn new(material: usize) -> Self {
        let mut materials = SETTERS.materials.lock().unwrap_or_else(PoisonError::into_inner);
        materials.push(material);
        SETTING.fetch_add(1, Ordering::SeqCst);
        Setting(material)
    }
}

impl Drop for Setting {
    fn drop(&mut self) {
        let mut materials = SETTERS.materials.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = materials.iter().position(|&m| m == self.0) {
            materials.swap_remove(i);
        }
        SETTING.fetch_sub(1, Ordering::SeqCst);
        drop(materials);
        SETTERS.done.notify_all();
    }
}

fn setters_done(material: usize) {
    seen(BIND_WHILE_SETTING, 1);
    let mut materials = SETTERS.materials.lock().unwrap_or_else(PoisonError::into_inner);
    if !materials.contains(&material) {
        return;
    }
    seen(BIND_WAITED, 1);
    while materials.contains(&material) {
        materials = SETTERS.done.wait(materials).unwrap_or_else(PoisonError::into_inner);
    }
}

fn material_written(material: usize, blocks: bool, table: bool) {
    unsafe {
        let Some(of) = instances(material).filter(|of| of.handles != 0) else {
            return;
        };
        if blocks {
            for k in 0..of.blocks {
                block_written(&of, k);
            }
        }
        if table {
            table_written(&of);
        }
    }
}

extern "system" fn material_created(material: usize) -> u64 {
    let orig: extern "system" fn(usize) -> u64 = unsafe { original(MATERIAL_CREATE) };
    if !heapfeed::on() {
        return orig(material);
    }
    let result = orig(material);
    material_written(material, true, true);
    result
}

extern "system" fn material_param_set(material: usize, param: usize, source: usize, size: usize) -> u64 {
    let orig: extern "system" fn(usize, usize, usize, usize) -> u64 = unsafe { original(MATERIAL_SET_PARAM) };
    if !heapfeed::on() {
        return orig(material, param, source, size);
    }
    let _setting = Setting::new(material);
    let result = orig(material, param, source, size);
    let param = param & 0xff;
    if param != 0 {
        unsafe {
            if let Some(of) = instances(material).filter(|of| of.handles != 0) {
                let params: usize = load(of.shader + MAT_PARAMS_AT);
                if params != 0 {
                    let k = load::<u16>(params + MAT_PARAM_STRIDE * (param - 1) + MAT_PARAM_BLOCK_AT);
                    block_written(&of, usize::from(k));
                }
            }
        }
    }
    result
}

extern "system" fn material_param_copied(material: usize, param: usize, source: usize, source_param: usize) -> u64 {
    let orig: extern "system" fn(usize, usize, usize, usize) -> u64 = unsafe { original(MATERIAL_COPY_PARAM) };
    if !heapfeed::on() {
        return orig(material, param, source, source_param);
    }
    let result = orig(material, param, source, source_param);
    let param = param & 0xff;
    if param != 0 {
        unsafe {
            if let Some(of) = instances(material).filter(|of| of.handles != 0) {
                let params: usize = load(of.shader + MAT_PARAMS_AT);
                if params != 0 {
                    let record = params + MAT_PARAM_STRIDE * (param - 1);
                    if load::<u8>(record + MAT_PARAM_KIND_AT) == MAT_PARAM_CONSTANT {
                        block_written(&of, usize::from(load::<u16>(record + MAT_PARAM_BLOCK_AT)));
                    }
                }
            }
        }
    }
    result
}

extern "system" fn material_texture_set(material: usize, slot: usize) -> u64 {
    let orig: extern "system" fn(usize, usize) -> u64 = unsafe { original(MATERIAL_SET_TEXTURE) };
    if !heapfeed::on() {
        return orig(material, slot);
    }
    let setting = Setting::new(material);
    let result = orig(material, slot);
    material_written(material, false, true);
    drop(setting);
    result
}

extern "system" fn material_textures_rebuilt(material: usize) -> u64 {
    let orig: extern "system" fn(usize) -> u64 = unsafe { original(MATERIAL_REBUILD_TEXTURES) };
    if !heapfeed::on() {
        return orig(material);
    }
    let setting = Setting::new(material);
    let result = orig(material);
    material_written(material, false, true);
    drop(setting);
    result
}

extern "system" fn material_binding(material: usize, ctx: usize, descriptor: usize) -> u64 {
    let orig: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(MATERIAL_BIND) };
    if !heapfeed::on() || descriptor == 0 {
        return orig(material, ctx, descriptor);
    }
    unsafe {
        if let Some(of) = instances(material).filter(|of| of.handles != 0) {
            let root: u8 = load(descriptor + MAT_BIND_ROOT_AT);
            let view: u8 = load(descriptor + MAT_BIND_VIEW_AT);
            if (root != MAT_NO_ROOT_CONSTANT || view != 0) && of.slots != 0 && stamp(&of, of.blocks) == 0 {
                table_written(&of);
            }
            let textures = usize::from(load::<u8>(descriptor + MAT_BIND_TEXTURES_AT));
            let blocks_at = descriptor + MAT_BIND_TEXTURES_AT + 1 + textures;
            let named = usize::from(load::<u8>(blocks_at));
            for j in 0..named {
                let k = usize::from(load::<u8>(blocks_at + 1 + j));
                if k < of.blocks && stamp(&of, k) == 0 {
                    block_written(&of, k);
                }
            }
        }
    }
    let result = orig(material, ctx, descriptor);
    fence(Ordering::SeqCst);
    if SETTING.load(Ordering::Relaxed) != 0 {
        setters_done(material);
    }
    result
}

extern "system" fn record_rebuilt(set: usize) -> u64 {
    let orig: extern "system" fn(usize) -> u64 = unsafe { original(RECORD_REBUILD) };
    if !heapfeed::on() {
        return orig(set);
    }
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if image == 0 {
        return orig(set);
    }
    let writes = set != 0 && unsafe { load::<i64>(set + RP_REBUILD_AT) } < 0;
    let result = orig(set);
    if writes {
        unsafe {
            let pool: usize = global(image + RP_POOL);
            if pool != 0 {
                let records: usize = load(pool + RP_RECORDS_AT);
                let stride = load::<u32>(pool + RP_STRIDE_AT) as usize;
                let index = (result & RP_INDEX_MASK) as usize;
                if records != 0 {
                    heapfeed::written(records + index * stride, RP_RECORD, Event::RecordPool);
                }
            }
        }
    }
    result
}

extern "system" fn drawpacket_built(item: usize, model: usize, a: u64, b: u64, e: u64) -> u64 {
    let orig: extern "system" fn(usize, usize, u64, u64, u64) -> u64 = unsafe { original(DRAWPACKET_BUILD) };
    if !heapfeed::on() {
        return orig(item, model, a, b, e);
    }
    let result = orig(item, model, a, b, e);
    if item != 0 {
        let record: usize = unsafe { load(item + DRAW_RECORD_AT) };
        if record != 0 {
            heapfeed::written(record, DRAW_RECORD, Event::WriteBack);
        }
    }
    result
}

unsafe fn view_item(entity: usize, view: u32) -> usize {
    unsafe {
        let count = (load::<u32>(entity + VI_ITEM_COUNT_AT) as usize).min(VI_ITEMS_MOST);
        for i in 0..count {
            let item: usize = load(entity + VI_ITEMS_AT + size_of::<u64>() * i);
            if item == 0 {
                continue;
            }
            let key: u32 = load(item + VI_ITEM_KEY_AT);
            if key >> VI_VIEW_SHIFT == view && (key >> VI_SUB_SHIFT) & VI_SUB_MASK == 0 {
                return item;
            }
        }
    }
    0
}

unsafe fn instance_key(image: usize, object: usize, pool: usize) -> Option<u32> {
    if object == 0 {
        return Some(0x1FFFF);
    }
    unsafe {
        let descriptor: usize = global(image + VI_POOLS + size_of::<u64>() * (pool & 0x1F));
        if descriptor == 0 {
            return None;
        }
        let base: usize = load(descriptor);
        let stride = load::<u32>(descriptor + VI_POOL_STRIDE_AT) as usize;
        let generations: usize = load(descriptor + VI_POOL_GENERATIONS_AT);
        if stride == 0 || generations == 0 || object < base {
            return None;
        }
        let index = ((object - base) / stride) as u32 & 0x1FFFF;
        let generation: u32 = load(generations + size_of::<u32>() * index as usize);
        Some(index | (pool as u32 & 0x1F) << 17 | (generation << 5) & 0xFFC0_0000)
    }
}

unsafe fn map_holds(image: usize, key: u32) -> bool {
    unsafe {
        let groups_n = global::<u32>(image + VI_MAP);
        let groups: usize = global(image + VI_MAP + size_of::<u64>());
        if groups_n == 0 || groups == 0 || !groups_n.is_power_of_two() {
            return false;
        }
        let mut h = key ^ (key >> 16);
        h = h.wrapping_mul(0x85EB_CA6B);
        h ^= h >> 13;
        h = h.wrapping_mul(0xC2B2_AE35);
        h ^= h >> 16;
        let tag = (h & 0x7F) as u8;
        let mut group = (h >> 7) & (groups_n - 1);
        for _ in 0..groups_n {
            let at = groups + VI_MAP_GROUP * group as usize;
            let mut empty = false;
            for i in 0..16 {
                let control: u8 = load(at + i);
                if control == tag && load::<u32>(at + 16 + 8 * i) == key {
                    return true;
                }
                empty |= control == 0x80;
            }
            if empty {
                return false;
            }
            group = (group + 1) & (groups_n - 1);
        }
        false
    }
}

static UNHELD: AtomicU64 = AtomicU64::new(0);

unsafe fn without_unheld(vis: usize, orig: extern "system" fn(usize) -> u64) -> u64 {
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if vis == 0 || image == 0 {
        return orig(vis);
    }
    unsafe {
        let view = load::<i32>(vis + VI_VIEW_AT);
        if view < 0 {
            return orig(vis);
        }
        let list = image + VI_LISTS + VI_LIST_STRIDE * view as usize;
        let count = global::<u32>(list + VI_COUNT_AT) as usize;
        let entries: usize = global(list + VI_ENTRIES_AT);
        if entries == 0 || count == 0 || count > WALK_GUARD {
            return orig(vis);
        }
        let unheld = |i: usize| -> Option<(usize, u32, usize)> {
            let entry = entries + VI_ENTRY * i;
            let entity: usize = load(entry + VI_ENTRY_ENTITY_AT);
            if entity != 0 && load::<u8>(entity + VI_SKIP_AT) & VI_SKIP_BIT != 0 {
                return None;
            }
            let object: usize = load(entry + VI_ENTRY_OBJECT_AT);
            let pool = if object == 0 {
                0
            } else {
                load::<u8>(object + VI_POOL_AT) as usize
            };
            let key = instance_key(image, object, pool)?;
            (!map_holds(image, key)).then_some((object, key, pool))
        };
        let Some(first) = (0..count).find(|&i| unheld(i).is_some()) else {
            return orig(vis);
        };
        let words = VI_ENTRY / size_of::<u64>();
        let mut kept: Vec<u64> = Vec::with_capacity(count * words);
        let mut left = 0;
        for i in 0..count {
            let entry = entries + VI_ENTRY * i;
            if i >= first
                && let Some((object, key, pool)) = unheld(i)
            {
                left += 1;
                let n = UNHELD.fetch_add(1, Ordering::Relaxed);
                if n < 8 || n.is_power_of_two() {
                    tracing::warn!(
                        "view finish: filtered unheld entry {i}/{count} view={view} obj={object:#x} pool={pool} key={key:#010x} (case {})",
                        n + 1
                    );
                }
                continue;
            }
            kept.extend_from_slice(std::slice::from_raw_parts(entry as *const u64, words));
        }
        let entries_at = (list + VI_ENTRIES_AT) as *mut usize;
        let count_at = (list + VI_COUNT_AT) as *mut u32;
        entries_at.write_volatile(kept.as_ptr() as usize);
        count_at.write_volatile((count - left) as u32);
        let result = orig(vis);
        entries_at.write_volatile(entries);
        count_at.write_volatile(count as u32);
        result
    }
}

extern "system" fn view_finished(vis: usize) -> u64 {
    let orig: extern "system" fn(usize) -> u64 = unsafe { original(VIEW_FINISH) };
    let result = unsafe { without_unheld(vis, orig) };
    if !heapfeed::on() || vis == 0 {
        return result;
    }
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if image == 0 {
        return result;
    }
    unsafe {
        let view = load::<i32>(vis + VI_VIEW_AT);
        if view < 0 {
            return result;
        }
        let list = image + VI_LISTS + VI_LIST_STRIDE * view as usize;
        let count = global::<u32>(list + VI_COUNT_AT) as usize;
        let entries: usize = global(list + VI_ENTRIES_AT);
        if entries == 0 {
            return result;
        }
        let (mut last, mut told) = (0, 0);
        for i in 0..count.min(WALK_GUARD) {
            let entity: usize = load(entries + VI_ENTRY * i + VI_ENTRY_ENTITY_AT);
            if entity == 0 || entity == last || load::<u8>(entity + VI_SKIP_AT) & VI_SKIP_BIT != 0 {
                continue;
            }
            last = entity;
            let item = view_item(entity, view as u32);
            if item == 0 || item == told {
                continue;
            }
            told = item;
            let record: usize = load(item + DRAW_RECORD_AT);
            if record == 0 {
                continue;
            }
            let bytes = load::<u32>(record + VI_RECORD_COUNT_AT) as usize * VI_LIST_ENTRY;
            for lod in 0..VI_LODS {
                let lod_list: usize = load(item + VI_LOD_LISTS_AT + size_of::<u64>() * lod);
                if lod_list != 0 && bytes != 0 {
                    heapfeed::written(lod_list, bytes, Event::InstanceLists);
                }
            }
        }
        if count > WALK_GUARD {
            seen(WALK_STOPPED, 1);
        }
    }
    result
}

/// Installs all 17 `heap_events` detours via `.recomp` trampolines and enables `heapfeed::hooked()`.
/// Returns the number of hooks installed (17 when fully armed).
pub fn install(image_base: usize, install_fn: InstallHookFn) -> u32 {
    IMAGE_BASE.store(image_base, Ordering::Release);
    let detours: [(u32, *const c_void, usize); 17] = [
        (RVA_ENQUEUE_LISTS, enqueueing_lists as *const c_void, ENQUEUE_LISTS),
        (RVA_ENQUEUE_BATCH, enqueueing_batch as *const c_void, ENQUEUE_BATCH),
        (RVA_DISCARD_BATCH, discarding as *const c_void, DISCARD_BATCH),
        (RVA_KICK, kicking as *const c_void, KICK),
        (RVA_END_PHASE_SUBMIT, phase_submitting as *const c_void, END_PHASE_SUBMIT),
        (RVA_KICK_ASYNC, kicking_async as *const c_void, KICK_ASYNC),
        (RVA_FLIP, flipping as *const c_void, FLIP),
        (RVA_WRITEBACK, written_back as *const c_void, WRITEBACK),
        (RVA_MATERIAL_CREATE, material_created as *const c_void, MATERIAL_CREATE),
        (RVA_MATERIAL_SET_PARAM, material_param_set as *const c_void, MATERIAL_SET_PARAM),
        (RVA_MATERIAL_COPY_PARAM, material_param_copied as *const c_void, MATERIAL_COPY_PARAM),
        (RVA_MATERIAL_SET_TEXTURE, material_texture_set as *const c_void, MATERIAL_SET_TEXTURE),
        (RVA_MATERIAL_REBUILD_TEXTURES, material_textures_rebuilt as *const c_void, MATERIAL_REBUILD_TEXTURES),
        (RVA_MATERIAL_BIND, material_binding as *const c_void, MATERIAL_BIND),
        (RVA_RECORD_REBUILD, record_rebuilt as *const c_void, RECORD_REBUILD),
        (RVA_DRAWPACKET_BUILD, drawpacket_built as *const c_void, DRAWPACKET_BUILD),
        (RVA_VIEW_FINISH, view_finished as *const c_void, VIEW_FINISH),
    ];

    let mut installed = 0u32;
    for (rva, hook, row) in detours {
        let mut orig: *const c_void = std::ptr::null();
        if install_fn(rva, hook, &mut orig) != 0 && !orig.is_null() {
            ORIGINALS[row].store(orig as usize, Ordering::Release);
            installed += 1;
        } else {
            return installed;
        }
    }
    heapfeed::hooked();
    installed
}
