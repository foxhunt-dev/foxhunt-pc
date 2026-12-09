#pragma once
// Yellowstone Recomp — Public C ABI & C++20 interface for lifted native PC
// replacements of Xbox Series X (Scarlett) RAGE 1.0.2.1 subsystems.

#include "rage_scarlett_abi.h"

#ifdef __cplusplus
extern "C" {
#endif

// ---------------------------------------------------------------------------
// Catalog introspection
// ---------------------------------------------------------------------------
size_t yellowstone_recomp_symbol_count(void);
size_t yellowstone_recomp_global_count(void);
size_t yellowstone_recomp_patch_count(void);
const char* yellowstone_render_phase_name(uint32_t phase_id);

// ---------------------------------------------------------------------------
// Subsystem #1: Descriptor Table Lifting (rage_desc_tables.cpp)
// ---------------------------------------------------------------------------
struct YellowstoneGlobalTableEntry {
    uint32_t index;
    uint32_t root_table_index; // low 2 bits of layout_tagged
    uint64_t layout_ptr;       // layout_tagged & ~3ULL
    uint64_t table_address;
};

/// Decodes `RageDescTableLayout` SRV/UAV/CBV entry runs into `(class_id << 16) | slot_index`.
/// `class_id`: 0 = SRV, 1 = UAV, 2 = CBV.
uint32_t yellowstone_parse_desc_table_layout(
    const rage::scarlett::RageDescTableLayout* layout,
    bool persistent,
    uint32_t* out_entries,
    uint32_t max_entries,
    uint32_t* out_slot_count);

/// Fast 64-bit structural fingerprint of a `RageDescTableLayout` (header + active entries).
uint64_t yellowstone_hash_desc_table_layout(
    const rage::scarlett::RageDescTableLayout* layout,
    bool persistent);

/// Extracts non-null persistent global descriptor tables from RAGE's `g_desc_global_tables`.
uint32_t yellowstone_extract_global_tables(
    const rage::scarlett::RageGlobalDescTable* const* table_ptrs,
    uint32_t table_count,
    YellowstoneGlobalTableEntry* out_tables,
    uint32_t max_out);

/// Compares `entry_count` 32-byte descriptor records at `cur_records` against `prev_records`.
/// Sets bit `i` in `out_changed_mask` (u64 bitset) where the 32 bytes differ.
/// Returns the number of entries that matched (can be carried forward without re-mirroring).
uint32_t yellowstone_slot_table_carry_diff(
    const uint8_t* prev_records,
    const uint8_t* cur_records,
    uint32_t entry_count,
    uint64_t* out_changed_mask);

// ---------------------------------------------------------------------------
// Subsystem #2: UMA Heaps, Frame Heaps, Transient Pages & Materials (rage_uma_heaps.cpp)
// ---------------------------------------------------------------------------
struct YellowstoneGpuBufferInfo {
    uint64_t cpu_memory;
    uint64_t gpu_address;
    uint64_t byte_size;
    uint32_t count;
    uint16_t stride;
    uint16_t bind_flags;
    uint8_t  cpu_kind;
    uint8_t  owns_memory;
};

struct YellowstoneByteSpan {
    uint64_t address;
    uint64_t length;
};

bool yellowstone_gbuf_decode(
    const rage::scarlett::RageGpuBuffer* buf,
    YellowstoneGpuBufferInfo* out_info);

/// Computes exact CPU-written dirty spans from RAGE's frame heaps (1..3) and `gpupool`.
uint32_t yellowstone_frameheap_dirty_ranges(
    const uint64_t bases[6],
    const rage::scarlett::RageFrameHeapState states[6],
    uint64_t gpupool_base,
    uint64_t gpupool_size,
    YellowstoneByteSpan* out_spans,
    uint32_t max_spans);

/// Walks a RAGE transient submit batch (`batch -> entry -> freed or taken page chain`)
/// and writes unique page spans `[page_memory, page_size)` into `out_spans`.
uint32_t yellowstone_transient_walk_pages(
    const void* batch_ptr,
    uint32_t page_size,
    bool walk_taken_chain,
    YellowstoneByteSpan* out_spans,
    uint32_t max_spans);

/// Exact RAGE keep-enqueue cursor trim: lowers `cursor` by `min(cursor % trim, left)`.
uint64_t yellowstone_transient_trim_cursor(
    uint64_t cursor,
    uint32_t bytes_left,
    uint32_t trim_granule);

/// Resolves a RAGE material's constant-buffer handles (`H[0..block_count]`) and optional
/// texture-index table (`H[block_count]`), emitting spans for handles whose `stamp`
/// differs from `min_stamp` (pass `0` to collect all non-null handles).
uint32_t yellowstone_material_resolve_cb(
    const rage::scarlett::RageMaterialHandle* handles,
    uint32_t block_count,
    const uint16_t* block_sizes,
    uint32_t texture_table_slots,
    uint64_t min_stamp,
    YellowstoneByteSpan* out_spans,
    uint32_t max_spans);

// ---------------------------------------------------------------------------
// Subsystem #3: Scarlett GFX10.3 Texture Detiler & Stream Band (rage_scarlett_detile.cpp)
// ---------------------------------------------------------------------------
enum YellowstoneSwizzle : uint32_t {
    YS_SWIZZLE_LINEAR   = 0,
    YS_SWIZZLE_256B_S   = 1,
    YS_SWIZZLE_256B_D   = 2,
    YS_SWIZZLE_4KB_S    = 3,
    YS_SWIZZLE_4KB_D    = 4,
    YS_SWIZZLE_64KB_S   = 5,
    YS_SWIZZLE_64KB_D   = 6,
};

struct YellowstoneSurface2DDesc {
    uint32_t width_elems;   // texels (or BC blocks)
    uint32_t height_elems;  // texels (or BC blocks)
    uint32_t pitch_elems;   // tiled pitch in elements (must be multiple of block_w for tiled)
    uint32_t bytes_per_elem;// 1, 2, 4, 8, or 16
    uint32_t swizzle;       // YellowstoneSwizzle
    uint32_t tail_x;        // mip-tail X offset in elements (0 if not in mip tail)
    uint32_t tail_y;        // mip-tail Y offset in elements (0 if not in mip tail)
    uint32_t linear_row_pitch; // destination/source linear row pitch in bytes
};

bool yellowstone_scarlett_block_dims(
    uint32_t swizzle,
    uint32_t bytes_per_elem,
    uint32_t* out_block_w,
    uint32_t* out_block_h,
    uint32_t* out_block_bytes);

/// Detiles one 2D Scarlett GFX10.3 surface slice into linear row-major memory.
bool yellowstone_detile_surface_2d(
    const YellowstoneSurface2DDesc* desc,
    const uint8_t* tiled_src,
    size_t tiled_size,
    uint8_t* linear_dst,
    size_t linear_size);

/// Inverse of `yellowstone_detile_surface_2d`: tiles linear row-major memory into Scarlett swizzle.
bool yellowstone_tile_surface_2d(
    const YellowstoneSurface2DDesc* desc,
    const uint8_t* linear_src,
    size_t linear_size,
    uint8_t* tiled_dst,
    size_t tiled_size);

/// Exact native C++20 replacement for RAGE `tex_stream_band_from_thresholds` (0x04F50520),
/// with optional PC `texture_drop` (0..2) reduction.
uint32_t yellowstone_stream_band_from_thresholds(
    float d2,
    const float* thresholds,
    uint32_t count,
    float scale,
    uint32_t texture_drop);

// ---------------------------------------------------------------------------
// Subsystem #4: Surgical Binary Patcher & RIP-Relative Relocator (rage_pe_patcher.cpp)
// ---------------------------------------------------------------------------
/// Verifies all `kBinaryPatchCount` patch sites against an in-memory image of `image_size` bytes.
/// Returns the number of mismatched or out-of-bounds patch sites (0 = all valid).
uint32_t yellowstone_verify_image_patches(
    const uint8_t* image_base,
    size_t image_size);

/// Applies all `kBinaryPatchCount` binary patches to `image_base` atomically (verifies first).
/// Returns number of patches applied, or 0 if verification failed (leaving image untouched).
uint32_t yellowstone_apply_image_patches(
    uint8_t* image_base,
    size_t image_size);

/// Verifies all `kKnownDetourCount` detour entry prologues against an in-memory image.
/// Returns mismatch count (0 = 100% verified).
uint32_t yellowstone_verify_detour_prologues(
    const uint8_t* image_base,
    size_t image_size);

/// Copies a displaced x86-64 function prologue from `orig_va` to `trampoline_va` and fixes up
/// every `rip_relative` 32-bit displacement. Returns false if any displacement overflows `int32_t`.
bool yellowstone_relocate_prologue(
    const uint8_t* entry_bytes,
    uint8_t entry_len,
    const uint8_t* rip_rel_offsets,
    uint8_t rip_rel_count,
    uint64_t orig_va,
    uint64_t trampoline_va,
    uint8_t* out_trampoline);

// ---------------------------------------------------------------------------
// Subsystem #5: PE32+ Import Analyzer & Offline Rewriter (rage_pe_imports.cpp / rage_pe_rewriter.cpp)
// ---------------------------------------------------------------------------
enum YellowstoneDllClass : uint32_t {
    YS_DLL_NATIVE_WIN32      = 0,
    YS_DLL_CONSOLE_SHIM      = 1,
    YS_DLL_TITLE_BUNDLED     = 2,
    YS_DLL_NATIVE_PC_RUNTIME = 3,
};

struct YellowstoneImportSummary {
    uint32_t total_dlls;
    uint32_t native_win32_dlls;
    uint32_t console_shim_dlls;
    uint32_t title_bundled_dlls;
    uint32_t native_pc_runtime_dlls;
    uint32_t total_imports;
    uint32_t native_win32_imports;
    uint32_t console_shim_imports;
    uint32_t title_bundled_imports;
    uint32_t native_pc_runtime_imports;
};

#pragma pack(push, 1)
struct YellowstoneRecompHeader {
    char     magic[4];            // "YSRC"
    uint32_t version;             // 2
    uint32_t detour_count;        // kKnownDetourCount (89)
    uint32_t patch_count;         // kBinaryPatchCount (20)
    uint32_t trampoline_table_rva;// RVA of 32-byte aligned executable trampoline slots
    uint32_t trampoline_stride;   // 32 bytes per trampoline slot
    uint32_t metadata_table_rva;  // RVA of YellowstoneTrampolineSlot[detour_count]
    uint32_t rebound_descriptors; // Number of legacy console import descriptors unified onto yellowstone_pc.dll
};
static_assert(sizeof(YellowstoneRecompHeader) == 32);

struct YellowstoneTrampolineSlot {
    uint32_t orig_rva;
    uint32_t trampoline_rva;
    uint8_t  entry_len;
    uint8_t  rip_rel_count;
    uint16_t reserved;
    uint32_t return_rva;          // orig_rva + entry_len
};
static_assert(sizeof(YellowstoneTrampolineSlot) == 16);
#pragma pack(pop)

struct YellowstoneRewriteStats {
    uint32_t patches_applied;
    uint32_t trampolines_emitted;
    uint32_t rebound_descriptors;
    uint32_t recomp_section_rva;
    uint32_t recomp_section_size;
    uint32_t pe_checksum;
    uint64_t output_file_size;
};

/// Classifies an imported DLL name into NativeWin32, ConsoleShim, or TitleBundled.
uint32_t yellowstone_classify_import_dll(const char* dll_name);

/// Parses `IMAGE_DIRECTORY_ENTRY_IMPORT` of a PE32+ executable on disk (read-only),
/// computes summary counts, and optionally writes a JSON manifest to `out_json_path`.
bool yellowstone_analyze_pe_imports(
    const char* exe_path,
    const char* out_json_path,
    YellowstoneImportSummary* out_summary);

/// Reads a retail PE32+ executable (strictly read-only), bakes all verified binary
/// patches into `.text`, appends an executable `.recomp` section with `YellowstoneRecompHeader`
/// + 89 pre-relocated x86-64 trampolines, recomputes the PE checksum, and writes `out_exe_path`.
bool yellowstone_rewrite_pe_offline(
    const char* in_exe_path,
    const char* out_exe_path,
    YellowstoneRewriteStats* out_stats);

/// Verifies an already-rewritten PC PE32+ executable produced by `yellowstone_rewrite_pe_offline`
/// (checks PE32+ headers, `.recomp` section, `YSRC` header, all 20 baked patches, all 89
/// trampolines + JMP rel32 return targets, and PE checksum). Returns 0 on 100% pass.
uint32_t yellowstone_verify_rewritten_pe(
    const char* recomp_exe_path,
    YellowstoneRecompHeader* out_header);

/// Rebinds all legacy Xbox console DLL imports inside an auxiliary PE32+ DLL (e.g.
/// `XboxBvhBuilder.dll`, `Bink2Scarlett.dll`) to `yellowstone_pc.dll` without modifying
/// the read-only input file. Writes the cleaned PC DLL to `out_dll_path`.
bool yellowstone_rebind_pe_dll_offline(
    const char* in_dll_path,
    const char* out_dll_path,
    uint32_t* out_rebound_count);

#ifdef __cplusplus
} // extern "C"
#endif
