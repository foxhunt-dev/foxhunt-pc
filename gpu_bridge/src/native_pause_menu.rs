//! Dynamic Native GTA VI Pause Menu -> Settings Integration (build `1.0.2.1`).
//!
//! Hooks three verified functions inside `game_pc_native.exe` (`1.0.2.1`):
//! 1. `CText::FindEntry` (`0x0375_80d0`): resolves custom mod label hashes (`0xF080_0001+`)
//!    to stable heap-pinned `YellowstoneTextEntry` vtable objects returning UTF-8 strings.
//! 2. `CSettingsMenu::AddSettingsCategory` (`0x023a_5790`): injects every mod-registered
//!    category immediately after GTA VI's native `Display` tab.
//! 3. `FinalizeSections` (`0x0239_e0a0`): populates sections (`GetOrCreateSection` `0x0239_e120`)
//!    and native `SpecialRowItem`-compatible `< Value >` carousel rows (`0xcfc54ad4`) using
//!    GTA VI's own UI assets, fonts, controller/mouse navigation, descriptions, and sounds.
//!
//! Zero retail `.rpf` files are modified; all categories/rows are registered dynamically
//! by mods (such as `mods\yellowstone_pc_settings.dll` and `mods\yellowstone_teleport.dll`)
//! through `YellowstoneModApi`.

use std::collections::HashMap;
use std::ffi::{CString, c_void};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

use yellowstone_mod_sdk::{MENU_PAGE_UI, ModRowGetFn, ModRowSetFn};

// --- Verified build 1.0.2.1 RVAs ---
const RVA_CTEXT_FIND_ENTRY: usize = 0x0375_80d0;
const RVA_ADD_CATEGORY: usize = 0x023a_5790;
const RVA_FINALIZE_SECTIONS: usize = 0x0239_e0a0;
const RVA_GET_OR_CREATE_SECTION: usize = 0x0239_e120;
const RVA_VEC_GROW: usize = 0x022b_e480;

// Native RowItem vtable methods & secondary vtables reused by our `SpecialRowItem` rows
const RVA_BASE_ROW_IFACE1_VT: usize = 0x061c_5df0;
const RVA_BASE_ROW_IFACE2_VT: usize = 0x061c_5e20;
const RVA_ROW_QI: usize = 0x023a_34a0;
const RVA_SPECIAL_ROW_DESC_FN: usize = 0x0238_1ea0;
const RVA_ROW_ISA: usize = 0x023a_34d0;
const RVA_ROW_GET_TYPE: usize = 0x023a_3510;
const RVA_ROW_GET_PARENT: usize = 0x023a_3530;
const RVA_ROW_FN30: usize = 0x022f_bba0;
const RVA_SET_BOUND_INT: usize = 0x023a_38e0;
const RVA_SET_BOUND_BOOL: usize = 0x0239_eee0;

// Displaced prologues (whole instructions, zero RIP-relative ops)
const PROLOGUE_CTEXT_FIND: &[u8] = &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const PROLOGUE_ADD_CAT: &[u8] = &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53];
const PROLOGUE_FINALIZE_SECS: &[u8] = &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28];

// Native GTA VI UI hashes
const CAT_DISPLAY_NATIVE: u32 = 0x8cb1_18f1;
const PAGE_HASH_DISPLAY: u32 = 0x17d8_2a47;
const PAGE_HASH_UI: u32 = 0x1b2d_32db;
const SUB_HASH_STANDARD: u32 = 0xe4df_46d5;
const WIDGET_LABEL_CAROUSEL: u32 = 0xcfc5_4ad4;
const PROP_TITLE_LABEL: u32 = 0xacec_22be;
const PROP_VALUE_LABEL: u32 = 0x8add_e3cc;
const PROP_CURRENT_INDEX: u32 = 0xf4e5_3011;
const PROP_IS_MODIFIED: u32 = 0x654f_7df1;
const PROP_IS_ENABLED: u32 = 0x769b_5cd3;

// Private non-colliding Yellowstone hash namespace
const TEXT_HASH_BASE: u32 = 0xF080_0001;
const CAT_ID_BASE: u32 = 0xF081_0001;

static BASE: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static ORIG_CTEXT_FIND: AtomicUsize = AtomicUsize::new(0);
static ORIG_ADD_CAT: AtomicUsize = AtomicUsize::new(0);
static ORIG_FINALIZE_SECS: AtomicUsize = AtomicUsize::new(0);

// ---------------------------------------------------------------------------
// Custom TextEntry Registry (`CText::FindEntry` hook)
// ---------------------------------------------------------------------------

#[repr(C)]
struct TextEntryVtable {
    vfn00_noop: unsafe extern "C" fn(*const YellowstoneTextEntry),
    vfn08_resolve: unsafe extern "C" fn(*const YellowstoneTextEntry, u32, *mut u8) -> u8,
    vfn10_flags0: unsafe extern "C" fn(*const YellowstoneTextEntry) -> u8,
    vfn18_flags1: unsafe extern "C" fn(*const YellowstoneTextEntry) -> u8,
    vfn20_extra0: unsafe extern "C" fn(*const YellowstoneTextEntry) -> u8,
    vfn28_extra1: unsafe extern "C" fn(*const YellowstoneTextEntry) -> u8,
}

#[repr(C)]
struct YellowstoneTextEntry {
    vtable: *const TextEntryVtable,
    cstr: *const u8,
}

// SAFETY: `cstr` points to leaked static NUL-terminated UTF-8 strings; `vtable` is static.
unsafe impl Send for YellowstoneTextEntry {}
unsafe impl Sync for YellowstoneTextEntry {}

unsafe extern "C" fn text_vfn00(_this: *const YellowstoneTextEntry) {}

unsafe extern "C" fn text_vfn08_resolve(
    this: *const YellowstoneTextEntry,
    _variant: u32,
    out_buf: *mut u8,
) -> u8 {
    // SAFETY: `out_buf` is GTA VI's `TextBuf` whose `+0x18` slot receives `const char*`.
    unsafe {
        if !this.is_null() && !out_buf.is_null() {
            *(out_buf.add(0x18) as *mut *const u8) = (*this).cstr;
            return 1;
        }
    }
    0
}

unsafe extern "C" fn text_vfn_zero(_this: *const YellowstoneTextEntry) -> u8 {
    0
}

static TEXT_VTABLE: TextEntryVtable = TextEntryVtable {
    vfn00_noop: text_vfn00,
    vfn08_resolve: text_vfn08_resolve,
    vfn10_flags0: text_vfn_zero,
    vfn18_flags1: text_vfn_zero,
    vfn20_extra0: text_vfn_zero,
    vfn28_extra1: text_vfn_zero,
};

// ---------------------------------------------------------------------------
// Dynamic Mod-Extensible Registry
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CategoryDef {
    id: u32,
    page_hash: u32,
    label_hash: u32,
    next_row_order: u32,
}

#[derive(Clone)]
struct RowDef {
    category_id: u32,
    section_title_hash: u32,
    section_order: u32,
    row_order: u32,
    title_hash: u32,
    desc_hash: u32,
    choice_hashes: Vec<u32>,
    get_cb: ModRowGetFn,
    set_cb: ModRowSetFn,
    user_data: usize,
}

struct Registry {
    /// Heap-boxed entries so pointers returned to `CText::FindEntry` stay valid
    /// forever even when the `Vec` reallocates as additional mods register strings.
    strings: Vec<Box<YellowstoneTextEntry>>,
    dedup: HashMap<String, u32>,
    categories: Vec<CategoryDef>,
    rows: Vec<RowDef>,
}

impl Registry {
    fn new() -> Self {
        Self {
            strings: Vec::with_capacity(512),
            dedup: HashMap::with_capacity(512),
            categories: Vec::with_capacity(8),
            rows: Vec::with_capacity(128),
        }
    }

    fn intern(&mut self, text: &str) -> u32 {
        if let Some(&hash) = self.dedup.get(text) {
            return hash;
        }
        let clean = text.replace('\0', " ");
        let cstr = CString::new(clean).unwrap_or_else(|_| CString::new("").unwrap());
        let ptr = cstr.into_raw().cast::<u8>();
        let idx = self.strings.len() as u32;
        let hash = TEXT_HASH_BASE + idx;
        self.strings.push(Box::new(YellowstoneTextEntry {
            vtable: &TEXT_VTABLE,
            cstr: ptr,
        }));
        self.dedup.insert(text.to_owned(), hash);
        hash
    }
}

static REGISTRY: OnceLock<RwLock<Registry>> = OnceLock::new();

fn registry() -> &'static RwLock<Registry> {
    REGISTRY.get_or_init(|| RwLock::new(Registry::new()))
}

/// Registers a new native GTA VI Pause Menu -> Settings category and returns its ID.
pub fn register_category(title: &str, page_style: u32) -> u32 {
    let mut reg = registry().write().unwrap_or_else(|e| e.into_inner());
    let id = CAT_ID_BASE + reg.categories.len() as u32;
    let label_hash = reg.intern(title);
    let page_hash = if page_style == MENU_PAGE_UI {
        PAGE_HASH_UI
    } else {
        PAGE_HASH_DISPLAY
    };
    reg.categories.push(CategoryDef {
        id,
        page_hash,
        label_hash,
        next_row_order: 1,
    });
    id
}

/// Registers a native `< Value >` carousel / action row inside `category_id`.
#[allow(clippy::too_many_arguments)]
pub fn register_row(
    category_id: u32,
    section_title: &str,
    section_order: u32,
    row_title: &str,
    row_desc: &str,
    choices: &[String],
    get_cb: ModRowGetFn,
    set_cb: ModRowSetFn,
    user_data: *mut c_void,
) -> bool {
    if choices.is_empty() {
        return false;
    }
    let mut reg = registry().write().unwrap_or_else(|e| e.into_inner());
    let Some(cat_idx) = reg.categories.iter().position(|c| c.id == category_id) else {
        return false;
    };
    let row_order = reg.categories[cat_idx].next_row_order;
    reg.categories[cat_idx].next_row_order = row_order.saturating_add(1);

    let section_title_hash = reg.intern(section_title);
    let title_hash = reg.intern(row_title);
    let desc_hash = reg.intern(row_desc);
    // GTA VI's `SpecialRowItem` (`0xcfc54ad4`) displays `title_label_hash` as the full row text,
    // so every choice must include `"<Setting Name>:  <Choice>"` to remain descriptive.
    let mut choice_hashes = Vec::with_capacity(choices.len());
    for ch in choices {
        let formatted = if ch.starts_with(row_title) {
            ch.clone()
        } else {
            format!("{row_title}:  {ch}")
        };
        choice_hashes.push(reg.intern(&formatted));
    }
    // GTA VI sorts sections and rows in descending order of `sort_order` / `order_id`.
    let inverted_sec_order = 1000u32.saturating_sub(section_order);
    let inverted_row_order = 1000u32.saturating_sub(row_order);
    reg.rows.push(RowDef {
        category_id,
        section_title_hash,
        section_order: inverted_sec_order,
        row_order: inverted_row_order,
        title_hash,
        desc_hash,
        choice_hashes,
        get_cb,
        set_cb,
        user_data: user_data as usize,
    });
    true
}

fn read_row_state(def: &RowDef) -> (usize, bool) {
    let mut modified: u8 = 0;
    // SAFETY: mod-provided callback registered via `YellowstoneModApi::menu_register_row`.
    let raw = unsafe { (def.get_cb)(def.user_data as *mut c_void, &mut modified) };
    let idx = (raw & 0x7FFF_FFFF) as usize;
    let is_mod = modified != 0 || (raw & 0x8000_0000) != 0;
    (idx, is_mod)
}

// ---------------------------------------------------------------------------
// Native `SpecialRowItem` ABI Struct & Virtual Tables (exact 0x80 bytes)
// ---------------------------------------------------------------------------

#[repr(C)]
struct RowMainVtable {
    vfn00_dtor: unsafe extern "C" fn(*mut YellowstoneRowItem, u32) -> *mut YellowstoneRowItem,
    vfn08_qi: usize,
    vfn10_desc: usize,
    vfn18_isa: usize,
    vfn20_get_type: usize,
    vfn28_get_parent: usize,
    vfn30_fn30: usize,
    vfn38_init: unsafe extern "C" fn(*mut YellowstoneRowItem),
    vfn40_update_vis: unsafe extern "C" fn(*mut YellowstoneRowItem) -> u8,
    vfn48_sync_from_model: unsafe extern "C" fn(*mut YellowstoneRowItem, *mut c_void),
}

#[repr(C)]
struct RowOnChangeVtable {
    vfn00_dtor_thunk: unsafe extern "C" fn(*mut u8, u32) -> *mut YellowstoneRowItem,
    vfn08_on_change: unsafe extern "C" fn(*mut u8),
}

/// Binary-compatible `SpecialRowItem` (`0x80` bytes, widget template `0xcfc54ad4`).
#[repr(C)]
struct YellowstoneRowItem {
    vtable_main: *const RowMainVtable,         // +0x00
    vtable_iface1: usize,                      // +0x08 (0x061c_5df0 -> reads +0x1c title)
    vtable_iface2: usize,                      // +0x10 (0x061c_5e20 -> reads +0x20 desc)
    order_id: u32,                             // +0x18 (sort order within section)
    title_label_hash: u32,                     // +0x1c
    desc_label_hash: u32,                      // +0x20
    extra_hash: u32,                           // +0x24
    pad28: u32,                                // +0x28
    extra2_hash: u32,                          // +0x2c
    pad30: u32,                                // +0x30
    widget_template: u32,                      // +0x34 (0xcfc54ad4 = native label carousel)
    vis_state: u8,                             // +0x38 (0 = enabled, 1 = disabled, 2 = hidden)
    is_enabled: u8,                            // +0x39 (bound to 0x769b5cd3)
    is_modified: u8,                           // +0x3a (bound to 0x654f7df1)
    pad3b: [u8; 5],                            // +0x3b..0x3f
    ui_view: usize,                            // +0x40
    row_def_id: u32,                           // +0x48 (index into REGISTRY.rows)
    pad4c: u32,                                // +0x4c
    pad50: u64,                                // +0x50
    pad58: u64,                                // +0x58
    vtable_onchange: *const RowOnChangeVtable, // +0x60 (returned by QI for 0x5a2cbc58)
    value_label_hash: u32,                     // +0x68 (bound to 0x8adde3cc)
    current_index: i32,                        // +0x6c (bound to 0xf4e53011)
    min_index: i32,                            // +0x70
    max_index: i32,                            // +0x74
    step: i32,                                 // +0x78
    pad7c: u32,                                // +0x7c
}

static ROW_MAIN_VTABLE: OnceLock<RowMainVtable> = OnceLock::new();
static ROW_ONCHANGE_VTABLE: RowOnChangeVtable = RowOnChangeVtable {
    vfn00_dtor_thunk: row_dtor_thunk,
    vfn08_on_change: row_on_change,
};

/// GTA VI's `0xD8`-byte stack-allocated `PropertyPath` passed to `vfn[+0x48]`.
#[repr(C)]
#[derive(Clone, Copy)]
struct PropertyPath {
    ptr: usize,
    len: usize,
    hashes: [u32; 48],
    count: u32,
    _pad: u32,
}

impl PropertyPath {
    unsafe fn clone_from_raw(raw: *const c_void) -> Option<Self> {
        if raw.is_null() {
            return None;
        }
        // SAFETY: GTA VI passes a valid `0xD8`-byte `PropertyPath` into `vfn[+0x48]`.
        let mut copy = unsafe { *(raw as *const PropertyPath) };
        if copy.count as usize > copy.hashes.len() {
            return None;
        }
        copy.len = copy.count as usize;
        copy.ptr = 0;
        Some(copy)
    }

    fn prepare(&mut self) -> *mut c_void {
        self.len = (self.count as usize).min(self.hashes.len());
        self.ptr = self.hashes.as_ptr() as usize;
        (self as *mut PropertyPath).cast::<c_void>()
    }
}

/// Active `YellowstoneRowItem` pointers, their owning category ID, and their cloned
/// `PropertyPath`s, cleaned up in `row_dtor`.
static LIVE_PATHS: std::sync::LazyLock<Mutex<HashMap<usize, (u32, Option<PropertyPath>)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static ACTIVE_CATEGORY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static IN_ON_CHANGE_PTR: AtomicUsize = AtomicUsize::new(0);

fn main_vtable(base: usize) -> &'static RowMainVtable {
    ROW_MAIN_VTABLE.get_or_init(|| RowMainVtable {
        vfn00_dtor: row_dtor,
        vfn08_qi: base + RVA_ROW_QI,
        vfn10_desc: base + RVA_SPECIAL_ROW_DESC_FN,
        vfn18_isa: base + RVA_ROW_ISA,
        vfn20_get_type: base + RVA_ROW_GET_TYPE,
        vfn28_get_parent: base + RVA_ROW_GET_PARENT,
        vfn30_fn30: base + RVA_ROW_FN30,
        vfn38_init: row_init,
        vfn40_update_vis: row_update_vis,
        vfn48_sync_from_model: row_sync_from_model,
    })
}

unsafe fn set_bound_int(field: *mut i32, value: i32, ui_view: *mut c_void, prop_hash: u32) {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 || ui_view.is_null() {
        return;
    }
    type FnTy = unsafe extern "C" fn(*mut i32, i32, *mut c_void, u32);
    // SAFETY: verified build 1.0.2.1 `SetBoundInt` (`0x023a_38e0`).
    unsafe {
        let f: FnTy = std::mem::transmute(base + RVA_SET_BOUND_INT);
        f(field, value, ui_view, prop_hash);
    }
}

unsafe fn set_bound_bool(field: *mut u8, value: u8, ui_view: *mut c_void, prop_hash: u32) {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 || ui_view.is_null() {
        return;
    }
    type FnTy = unsafe extern "C" fn(*mut u8, u8, *mut c_void, u32);
    // SAFETY: verified build 1.0.2.1 `SetBoundBool` (`0x0239_eee0`).
    unsafe {
        let f: FnTy = std::mem::transmute(base + RVA_SET_BOUND_BOOL);
        f(field, value, ui_view, prop_hash);
    }
}

/// Refreshes live sibling rows in the currently active category (never touching rows
/// from inactive categories or re-entering the row currently inside `row_on_change`).
pub fn refresh_live_rows(category_id: u32) {
    let active_cat = ACTIVE_CATEGORY.load(Ordering::Acquire);
    if active_cat < CAT_ID_BASE {
        return;
    }
    if category_id != 0 && category_id != active_cat {
        return;
    }
    let skip_ptr = IN_ON_CHANGE_PTR.load(Ordering::Acquire);
    let entries: Vec<(usize, PropertyPath)> = LIVE_PATHS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|(&addr, &(row_cat, maybe_path))| {
            if addr == skip_ptr || row_cat != active_cat {
                return None;
            }
            maybe_path.map(|p| (addr, p))
        })
        .collect();
    for (addr, mut path) in entries {
        let item = addr as *mut YellowstoneRowItem;
        let p_ptr = path.prepare();
        // SAFETY: all tracked pointers remain alive until removed in `row_dtor`,
        // and belong strictly to the active category's currently mounted fwui view.
        unsafe {
            row_sync_from_model(item, p_ptr);
        }
    }
}

unsafe extern "C" fn row_dtor(
    this: *mut YellowstoneRowItem,
    delete_flag: u32,
) -> *mut YellowstoneRowItem {
    if this.is_null() {
        return this;
    }
    {
        let mut live = LIVE_PATHS.lock().unwrap_or_else(|e| e.into_inner());
        live.remove(&(this as usize));
    }
    if (delete_flag & 1) != 0 {
        // SAFETY: allocated with `Box::into_raw` in `populate_custom_category`.
        unsafe {
            drop(Box::from_raw(this));
        }
    }
    this
}

unsafe extern "C" fn row_dtor_thunk(
    this_plus_60: *mut u8,
    delete_flag: u32,
) -> *mut YellowstoneRowItem {
    if this_plus_60.is_null() {
        return std::ptr::null_mut();
    }
    let this = (this_plus_60 as usize - 0x60) as *mut YellowstoneRowItem;
    // SAFETY: valid `YellowstoneRowItem` base pointer.
    unsafe { row_dtor(this, delete_flag) }
}

unsafe extern "C" fn row_init(this: *mut YellowstoneRowItem) {
    if this.is_null() {
        return;
    }
    let def = {
        let reg = registry().read().unwrap_or_else(|e| e.into_inner());
        let id = unsafe { (*this).row_def_id as usize };
        reg.rows.get(id).cloned()
    };
    let Some(def) = def else {
        return;
    };
    let (idx, modified) = read_row_state(&def);
    let max_idx = def.choice_hashes.len().saturating_sub(1);
    let clamped = idx.min(max_idx);
    let val_hash = def.choice_hashes.get(clamped).copied().unwrap_or(def.title_hash);
    // SAFETY: valid `YellowstoneRowItem` owned by section.
    unsafe {
        (*this).widget_template = WIDGET_LABEL_CAROUSEL;
        (*this).title_label_hash = val_hash;
        (*this).vis_state = 0;
        (*this).is_enabled = 1;
        (*this).is_modified = u8::from(modified);
        (*this).current_index = clamped as i32;
        (*this).min_index = 0;
        (*this).max_index = max_idx as i32;
        (*this).step = 1;
        (*this).value_label_hash = val_hash;
    }
}

unsafe extern "C" fn row_update_vis(this: *mut YellowstoneRowItem) -> u8 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: valid `YellowstoneRowItem`.
    unsafe {
        (*this).vis_state = 0;
        (*this).is_enabled = 1;
    }
    1
}

unsafe extern "C" fn row_sync_from_model(this: *mut YellowstoneRowItem, ui_view: *mut c_void) {
    if this.is_null() {
        return;
    }
    // SAFETY: valid `YellowstoneRowItem` and live stack `PropertyPath` from GTA VI's `fwui`.
    unsafe {
        let def = {
            let reg = registry().read().unwrap_or_else(|e| e.into_inner());
            reg.rows.get((*this).row_def_id as usize).cloned()
        };
        let Some(def) = def else {
            return;
        };
        if let Some(cloned) = PropertyPath::clone_from_raw(ui_view) {
            LIVE_PATHS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(this as usize, (def.category_id, Some(cloned)));
        }
        let (idx, modified) = read_row_state(&def);
        let max_idx = def.choice_hashes.len().saturating_sub(1);
        let clamped = idx.min(max_idx);
        let val_hash = def.choice_hashes.get(clamped).copied().unwrap_or(def.title_hash);

        set_bound_bool(
            &mut (*this).is_modified,
            u8::from(modified),
            ui_view,
            PROP_IS_MODIFIED,
        );
        set_bound_bool(&mut (*this).is_enabled, 1, ui_view, PROP_IS_ENABLED);
        set_bound_int(
            (&mut (*this).title_label_hash) as *mut u32 as *mut i32,
            val_hash as i32,
            ui_view,
            PROP_TITLE_LABEL,
        );
        set_bound_int(
            (&mut (*this).value_label_hash) as *mut u32 as *mut i32,
            val_hash as i32,
            ui_view,
            PROP_VALUE_LABEL,
        );
        set_bound_int(
            &mut (*this).current_index,
            clamped as i32,
            ui_view,
            PROP_CURRENT_INDEX,
        );
    }
}

unsafe extern "C" fn row_on_change(this_plus_60: *mut u8) {
    if this_plus_60.is_null() {
        return;
    }
    let this = (this_plus_60 as usize - 0x60) as *mut YellowstoneRowItem;
    let def = {
        let reg = registry().read().unwrap_or_else(|e| e.into_inner());
        let id = unsafe { (*this).row_def_id as usize };
        reg.rows.get(id).cloned()
    };
    let Some(def) = def else {
        return;
    };
    // SAFETY: called by GTA VI's `fwui` right after writing the new index to `current_index`.
    unsafe {
        let max_idx = def.choice_hashes.len().saturating_sub(1);
        let new_idx = (*this).current_index.clamp(0, max_idx as i32) as usize;
        IN_ON_CHANGE_PTR.store(this as usize, Ordering::Release);
        (def.set_cb)(def.user_data as *mut c_void, new_idx as u32);
        IN_ON_CHANGE_PTR.store(0, Ordering::Release);

        let (eff_idx, modified) = read_row_state(&def);
        let clamped = eff_idx.min(max_idx);
        let val_hash = def.choice_hashes.get(clamped).copied().unwrap_or(def.title_hash);

        let saved_path = LIVE_PATHS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(this as usize))
            .copied()
            .and_then(|(_, p)| p);

        if let Some(mut path) = saved_path {
            let path_ptr = path.prepare();
            set_bound_bool(
                &mut (*this).is_modified,
                u8::from(modified),
                path_ptr,
                PROP_IS_MODIFIED,
            );
            set_bound_int(
                (&mut (*this).title_label_hash) as *mut u32 as *mut i32,
                val_hash as i32,
                path_ptr,
                PROP_TITLE_LABEL,
            );
            set_bound_int(
                (&mut (*this).value_label_hash) as *mut u32 as *mut i32,
                val_hash as i32,
                path_ptr,
                PROP_VALUE_LABEL,
            );
            if clamped != new_idx {
                set_bound_int(
                    &mut (*this).current_index,
                    clamped as i32,
                    path_ptr,
                    PROP_CURRENT_INDEX,
                );
            }
        } else {
            (*this).title_label_hash = val_hash;
            (*this).is_modified = u8::from(modified);
            (*this).value_label_hash = val_hash;
            (*this).current_index = clamped as i32;
        }
    }
}

// ---------------------------------------------------------------------------
// Detours (`CText::FindEntry`, `AddSettingsCategory`, `FinalizeSections`)
// ---------------------------------------------------------------------------

unsafe extern "C" fn hook_ctext_find_entry(
    ctx: *mut u64,
    hash: u32,
    flags: u8,
    out_slot: *mut u8,
) -> *const c_void {
    if hash >= TEXT_HASH_BASE {
        let idx = (hash - TEXT_HASH_BASE) as usize;
        if let Ok(reg) = registry().read()
            && let Some(entry) = reg.strings.get(idx)
        {
            return (entry.as_ref() as *const YellowstoneTextEntry).cast::<c_void>();
        }
    }
    let orig_addr = ORIG_CTEXT_FIND.load(Ordering::Acquire);
    if orig_addr == 0 {
        return std::ptr::null();
    }
    type OrigFn = unsafe extern "C" fn(*mut u64, u32, u8, *mut u8) -> *const c_void;
    // SAFETY: trampoline produced by `foxhunt_loader::detour`.
    unsafe {
        let f: OrigFn = std::mem::transmute(orig_addr);
        f(ctx, hash, flags, out_slot)
    }
}

unsafe extern "C" fn hook_add_category(
    menu: *mut u8,
    cat_id: *const u32,
    page_name_hash: u32,
    title_label_hash: u32,
    sub_hash: u32,
) {
    let orig_addr = ORIG_ADD_CAT.load(Ordering::Acquire);
    if orig_addr == 0 {
        return;
    }
    type OrigFn = unsafe extern "C" fn(*mut u8, *const u32, u32, u32, u32);
    // SAFETY: trampoline produced by `foxhunt_loader::detour`.
    let orig: OrigFn = unsafe { std::mem::transmute(orig_addr) };
    unsafe {
        orig(menu, cat_id, page_name_hash, title_label_hash, sub_hash);
    }
    // Insert all mod-registered categories right after GTA VI's native `Display` tab.
    if !menu.is_null() && !cat_id.is_null() && unsafe { *cat_id } == CAT_DISPLAY_NATIVE {
        let cats: Vec<CategoryDef> = registry()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .categories
            .clone();
        for c in cats {
            let id = c.id;
            // SAFETY: invoking original `AddSettingsCategory` with our registered ID & label hash.
            unsafe {
                orig(menu, &id, c.page_hash, c.label_hash, SUB_HASH_STANDARD);
            }
        }
    }
}

#[repr(C)]
struct NativeSection {
    capacity: u32,
    count: u32,
    items: *mut *mut YellowstoneRowItem,
    label_hash: u32,
    sort_order: u32,
    has_visible: u8,
    _pad: [u8; 7],
}

unsafe extern "C" fn hook_finalize_sections(
    right_list: *mut u8,
    item_count_out: *mut i32,
) -> i32 {
    let base = BASE.load(Ordering::Relaxed);
    if base != 0 && !right_list.is_null() {
        // SAFETY: `[right_list + 0x22c]` holds the active category ID set by `PopulateCategory`.
        let active_cat = unsafe { *(right_list.add(0x22c) as *const u32) };
        ACTIVE_CATEGORY.store(active_cat, Ordering::Release);
        if active_cat >= CAT_ID_BASE {
            populate_custom_category(base, right_list, active_cat);
        }
    }
    let orig_addr = ORIG_FINALIZE_SECS.load(Ordering::Acquire);
    if orig_addr == 0 {
        return 0;
    }
    type OrigFn = unsafe extern "C" fn(*mut u8, *mut i32) -> i32;
    // SAFETY: trampoline produced by `foxhunt_loader::detour`.
    unsafe {
        let f: OrigFn = std::mem::transmute(orig_addr);
        f(right_list, item_count_out)
    }
}

fn populate_custom_category(base: usize, right_list: *mut u8, active_cat: u32) {
    type GetSecFn = unsafe extern "C" fn(*mut u8, *const [u32; 2]) -> *mut NativeSection;
    type VecGrowFn = unsafe extern "C" fn(*mut NativeSection, u32);

    let matching: Vec<(usize, RowDef)> = {
        let reg = registry().read().unwrap_or_else(|e| e.into_inner());
        reg.rows
            .iter()
            .enumerate()
            .filter(|(_, d)| d.category_id == active_cat)
            .map(|(i, d)| (i, d.clone()))
            .collect()
    };
    if matching.is_empty() {
        return;
    }

    let vtable = main_vtable(base);
    let iface1 = base + RVA_BASE_ROW_IFACE1_VT;
    let iface2 = base + RVA_BASE_ROW_IFACE2_VT;

    let mut added = 0usize;
    for (row_def_id, def) in matching {
        // SAFETY: calling verified build 1.0.2.1 `GetOrCreateSection` & `VecGrow`.
        unsafe {
            let get_sec: GetSecFn = std::mem::transmute(base + RVA_GET_OR_CREATE_SECTION);
            let key = [def.section_title_hash, def.section_order];
            let sec = get_sec(right_list, &key);
            if sec.is_null() {
                continue;
            }
            let row = Box::into_raw(Box::new(YellowstoneRowItem {
                vtable_main: vtable,
                vtable_iface1: iface1,
                vtable_iface2: iface2,
                order_id: def.row_order,
                title_label_hash: def.title_hash,
                desc_label_hash: def.desc_hash,
                extra_hash: 0,
                pad28: 0,
                extra2_hash: 0,
                pad30: 0,
                widget_template: WIDGET_LABEL_CAROUSEL,
                vis_state: 0,
                is_enabled: 1,
                is_modified: 0,
                pad3b: [0; 5],
                ui_view: 0,
                row_def_id: row_def_id as u32,
                pad4c: 0,
                pad50: 0,
                pad58: 0,
                vtable_onchange: &ROW_ONCHANGE_VTABLE,
                value_label_hash: def.choice_hashes.first().copied().unwrap_or(0),
                current_index: 0,
                min_index: 0,
                max_index: def.choice_hashes.len().saturating_sub(1) as i32,
                step: 1,
                pad7c: 0,
            }));

            row_init(row);
            row_update_vis(row);

            if (*sec).count == (*sec).capacity {
                let cur = (*sec).count;
                let grow = if cur >= 2 { cur / 2 } else { 1 };
                let vec_grow: VecGrowFn = std::mem::transmute(base + RVA_VEC_GROW);
                vec_grow(sec, cur + grow);
            }
            if !(*sec).items.is_null() {
                let idx = (*sec).count as usize;
                *(*sec).items.add(idx) = row;
                (*sec).count = (idx + 1) as u32;
                LIVE_PATHS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(row as usize, (active_cat, None));
                added += 1;
            } else {
                drop(Box::from_raw(row));
            }
        }
    }
    tracing::info!(
        category = format_args!("{active_cat:#x}"),
        rows = added,
        "native_pause_menu: populated GTA VI Settings category"
    );
}

/// Installs the 3 verified build `1.0.2.1` native Pause Menu -> Settings hooks.
///
/// # Safety
/// Must be called once after `game_pc_native.exe` is mapped at `base`.
pub unsafe fn install(base: usize) -> bool {
    if base == 0 || INSTALLED.swap(true, Ordering::AcqRel) {
        return INSTALLED.load(Ordering::Acquire);
    }
    BASE.store(base, Ordering::Release);
    let _ = registry();

    // SAFETY: build 1.0.2.1 image mapped at `base`; prologues verified byte-for-byte.
    let r1 = unsafe {
        foxhunt_loader::detour(
            base + RVA_CTEXT_FIND_ENTRY,
            PROLOGUE_CTEXT_FIND,
            &[],
            hook_ctext_find_entry as *const () as usize,
            &ORIG_CTEXT_FIND,
        )
    };
    let r2 = unsafe {
        foxhunt_loader::detour(
            base + RVA_ADD_CATEGORY,
            PROLOGUE_ADD_CAT,
            &[],
            hook_add_category as *const () as usize,
            &ORIG_ADD_CAT,
        )
    };
    let r3 = unsafe {
        foxhunt_loader::detour(
            base + RVA_FINALIZE_SECTIONS,
            PROLOGUE_FINALIZE_SECS,
            &[],
            hook_finalize_sections as *const () as usize,
            &ORIG_FINALIZE_SECS,
        )
    };

    match (r1, r2, r3) {
        (Ok(()), Ok(()), Ok(())) => {
            crate::log_msg(
                "[PAUSE-MENU] Native GTA VI Pause Menu -> Settings hooks installed (CText::FindEntry + AddSettingsCategory + FinalizeSections)",
            );
            true
        }
        (e1, e2, e3) => {
            crate::log_msg(&format!(
                "[PAUSE-MENU] Warning: one or more native Pause Menu hooks failed: ctext={e1:?} cat={e2:?} sec={e3:?}"
            ));
            false
        }
    }
}

pub fn stats() -> (usize, usize, usize) {
    let reg = registry().read().unwrap_or_else(|e| e.into_inner());
    (reg.categories.len(), reg.rows.len(), reg.strings.len())
}

const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<PropertyPath>() == 0xd8);
    assert!(offset_of!(PropertyPath, ptr) == 0x00);
    assert!(offset_of!(PropertyPath, len) == 0x08);
    assert!(offset_of!(PropertyPath, hashes) == 0x10);
    assert!(offset_of!(PropertyPath, count) == 0xd0);
    assert!(size_of::<YellowstoneRowItem>() == 0x80);
    assert!(offset_of!(YellowstoneRowItem, vtable_main) == 0x00);
    assert!(offset_of!(YellowstoneRowItem, vtable_iface1) == 0x08);
    assert!(offset_of!(YellowstoneRowItem, vtable_iface2) == 0x10);
    assert!(offset_of!(YellowstoneRowItem, order_id) == 0x18);
    assert!(offset_of!(YellowstoneRowItem, title_label_hash) == 0x1c);
    assert!(offset_of!(YellowstoneRowItem, desc_label_hash) == 0x20);
    assert!(offset_of!(YellowstoneRowItem, widget_template) == 0x34);
    assert!(offset_of!(YellowstoneRowItem, vis_state) == 0x38);
    assert!(offset_of!(YellowstoneRowItem, is_enabled) == 0x39);
    assert!(offset_of!(YellowstoneRowItem, is_modified) == 0x3a);
    assert!(offset_of!(YellowstoneRowItem, vtable_onchange) == 0x60);
    assert!(offset_of!(YellowstoneRowItem, value_label_hash) == 0x68);
    assert!(offset_of!(YellowstoneRowItem, current_index) == 0x6c);
    assert!(offset_of!(YellowstoneRowItem, min_index) == 0x70);
    assert!(offset_of!(YellowstoneRowItem, max_index) == 0x74);
    assert!(offset_of!(YellowstoneRowItem, step) == 0x78);
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn row_item_matches_native_special_row_layout() {
        assert_eq!(size_of::<PropertyPath>(), 0xd8);
        assert_eq!(offset_of!(PropertyPath, ptr), 0x00);
        assert_eq!(offset_of!(PropertyPath, len), 0x08);
        assert_eq!(offset_of!(PropertyPath, hashes), 0x10);
        assert_eq!(offset_of!(PropertyPath, count), 0xd0);
        assert_eq!(size_of::<YellowstoneRowItem>(), 0x80);
        assert_eq!(offset_of!(YellowstoneRowItem, vtable_main), 0x00);
        assert_eq!(offset_of!(YellowstoneRowItem, vtable_iface1), 0x08);
        assert_eq!(offset_of!(YellowstoneRowItem, vtable_iface2), 0x10);
        assert_eq!(offset_of!(YellowstoneRowItem, order_id), 0x18);
        assert_eq!(offset_of!(YellowstoneRowItem, title_label_hash), 0x1c);
        assert_eq!(offset_of!(YellowstoneRowItem, desc_label_hash), 0x20);
        assert_eq!(offset_of!(YellowstoneRowItem, widget_template), 0x34);
        assert_eq!(offset_of!(YellowstoneRowItem, vis_state), 0x38);
        assert_eq!(offset_of!(YellowstoneRowItem, is_enabled), 0x39);
        assert_eq!(offset_of!(YellowstoneRowItem, is_modified), 0x3a);
        assert_eq!(offset_of!(YellowstoneRowItem, vtable_onchange), 0x60);
        assert_eq!(offset_of!(YellowstoneRowItem, value_label_hash), 0x68);
        assert_eq!(offset_of!(YellowstoneRowItem, current_index), 0x6c);
        assert_eq!(offset_of!(YellowstoneRowItem, min_index), 0x70);
        assert_eq!(offset_of!(YellowstoneRowItem, max_index), 0x74);
        assert_eq!(offset_of!(YellowstoneRowItem, step), 0x78);
    }
}
