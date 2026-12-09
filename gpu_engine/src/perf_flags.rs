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
