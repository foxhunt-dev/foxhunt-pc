//! Feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; can be overridden via environment
//! variable at startup or hot-swapped live at runtime from the Pause Menu.

use std::sync::atomic::{AtomicU8, Ordering};

const UNSET: u8 = 0;
const OFF: u8 = 1;
const ON: u8 = 2;

#[inline]
fn load_flag(cell: &AtomicU8, var: &str, label: &str) -> bool {
    let v = cell.load(Ordering::Relaxed);
    if v != UNSET {
        return v == ON;
    }
    let on = std::env::var_os(var)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"));
    let encoded = if on { ON } else { OFF };
    let _ = cell.compare_exchange(UNSET, encoded, Ordering::AcqRel, Ordering::Relaxed);
    tracing::info!(on, "perf: {label} ({var})");
    cell.load(Ordering::Relaxed) == ON
}

#[inline]
fn store_flag(cell: &AtomicU8, on: bool) {
    cell.store(if on { ON } else { OFF }, Ordering::Release);
}

static FAST_HEAP_TABLES: AtomicU8 = AtomicU8::new(UNSET);
static OPT_COPY_BATCH: AtomicU8 = AtomicU8::new(UNSET);
static OPT_COPY_SCATTER: AtomicU8 = AtomicU8::new(UNSET);
static OPT_VIEW_MIRROR: AtomicU8 = AtomicU8::new(UNSET);
static OPT_LIST_REUSE: AtomicU8 = AtomicU8::new(UNSET);
static OPT_RELEASE_HELD: AtomicU8 = AtomicU8::new(UNSET);
static OPT_DEFERRED_MERGE: AtomicU8 = AtomicU8::new(UNSET);
static OPT_PARALLEL_REPLAY: AtomicU8 = AtomicU8::new(UNSET);
static OPT_REPLAY_BG: AtomicU8 = AtomicU8::new(UNSET);

#[inline]
pub fn fast_heap_tables() -> bool {
    load_flag(&FAST_HEAP_TABLES, "FOXHUNT_FAST_HEAP_TABLES", "fast heap table cache")
}

pub fn set_fast_heap_tables(on: bool) {
    store_flag(&FAST_HEAP_TABLES, on);
}

#[inline]
pub fn opt_copy_batch() -> bool {
    load_flag(&OPT_COPY_BATCH, "FOXHUNT_OPT_COPY_BATCH", "copy-upload batching & coalescing")
}

pub fn set_opt_copy_batch(on: bool) {
    store_flag(&OPT_COPY_BATCH, on);
}

#[inline]
pub fn opt_copy_scatter() -> bool {
    load_flag(
        &OPT_COPY_SCATTER,
        "FOXHUNT_OPT_COPY_SCATTER",
        "GPU compute scatter-copy for fed heap uploads",
    )
}

pub fn set_opt_copy_scatter(on: bool) {
    store_flag(&OPT_COPY_SCATTER, on);
}

#[inline]
pub fn opt_view_mirror() -> bool {
    load_flag(&OPT_VIEW_MIRROR, "FOXHUNT_OPT_VIEW_MIRROR", "descriptor view mirror fast path")
}

pub fn set_opt_view_mirror(on: bool) {
    store_flag(&OPT_VIEW_MIRROR, on);
}

#[inline]
pub fn opt_list_reuse() -> bool {
    load_flag(&OPT_LIST_REUSE, "FOXHUNT_OPT_LIST_REUSE", "command-list reset/recycle fast path")
}

pub fn set_opt_list_reuse(on: bool) {
    store_flag(&OPT_LIST_REUSE, on);
}

#[inline]
pub fn opt_release_held() -> bool {
    load_flag(
        &OPT_RELEASE_HELD,
        "FOXHUNT_OPT_RELEASE_HELD",
        "non-blocking release_held + bounded COM reaper",
    )
}

pub fn set_opt_release_held(on: bool) {
    store_flag(&OPT_RELEASE_HELD, on);
}

#[inline]
pub fn opt_deferred_merge() -> bool {
    load_flag(
        &OPT_DEFERRED_MERGE,
        "FOXHUNT_DEFERRED_MERGE",
        "hybrid deferred command-stream replay & list merging",
    )
}

pub fn set_opt_deferred_merge(on: bool) {
    store_flag(&OPT_DEFERRED_MERGE, on);
}

#[inline]
pub fn opt_parallel_replay() -> bool {
    load_flag(
        &OPT_PARALLEL_REPLAY,
        "FOXHUNT_PARALLEL_REPLAY",
        "parallel multi-threaded deferred command-stream replay",
    )
}

/// Opt-in: pin parallel `CmdStream` replay workers onto the complement CPU cluster
/// (e.g. CCD1 on dual-CCD X3D CPUs) (`FOXHUNT_REPLAY_BG=1`, default **OFF**).
/// Default keeps replay workers pinned to the frame cluster (CCD0 3D V-Cache)
/// because RAGE's 8 render workers write `CmdStream` arenas hot in CCD0 L3.
#[inline]
pub fn opt_replay_bg() -> bool {
    let v = OPT_REPLAY_BG.load(Ordering::Relaxed);
    if v != UNSET {
        return v == ON;
    }
    let on = std::env::var_os("FOXHUNT_REPLAY_BG")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true"));
    let encoded = if on { ON } else { OFF };
    let _ = OPT_REPLAY_BG.compare_exchange(UNSET, encoded, Ordering::AcqRel, Ordering::Relaxed);
    tracing::info!(on, "perf: isolate CmdStream replay workers on complement cluster (FOXHUNT_REPLAY_BG)");
    OPT_REPLAY_BG.load(Ordering::Relaxed) == ON
}

/// Target op count per parallel replay chunk (`FOXHUNT_REPLAY_CHUNK_OPS`, default `1200`).
#[inline]
pub fn replay_chunk_ops() -> usize {
    static CHUNK_OPS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CHUNK_OPS.get_or_init(|| {
        let val = std::env::var("FOXHUNT_REPLAY_CHUNK_OPS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(1200);
        tracing::info!(
            chunk_ops = val,
            "perf: parallel replay chunk target ops (FOXHUNT_REPLAY_CHUNK_OPS)"
        );
        val
    })
}

/// Maximum number of recorded ops in a deferred `CmdStream` before the
/// `HostList` auto-materializes to Direct Mode on the title worker thread
/// (`FOXHUNT_DEFERRED_MAX_OPS`; default `0` = unlimited when parallel replay is
/// active, or `256` when parallel replay is disabled).
#[inline]
pub fn deferred_max_ops() -> usize {
    static MAX_OPS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MAX_OPS.get_or_init(|| {
        let default_val = if opt_parallel_replay() { 0 } else { 256 };
        let val = std::env::var("FOXHUNT_DEFERRED_MAX_OPS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(default_val);
        tracing::info!(
            max_ops = val,
            "perf: deferred merge auto-materialize threshold (FOXHUNT_DEFERRED_MAX_OPS)"
        );
        val
    })
}
