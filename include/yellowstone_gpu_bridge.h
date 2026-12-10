#pragma once

#include <cstddef>
#include <cstdint>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>

extern "C" {

using YsGpuAllocFn       = void*(__stdcall*)(size_t, uint64_t);
using YsGpuFreeFn        = void(__stdcall*)(void*, uint64_t);
using YsGpuLogFn         = void(*)(const char*);
using YsGpuPresentFn     = void(*)(uint64_t);
using YsGpuInstallHookFn = int32_t(*)(uint32_t rva, const void* detour_fn, const void** out_orig);
using YsGpuVirtAllocFn   = void*(__stdcall*)(void* base, size_t size, uint32_t kind, uint64_t flags, uint32_t protect);
using YsGpuDsInFlightFn  = uint8_t(*)(uintptr_t addr, size_t len);
using YsGpuHookImportFn  = int32_t(*)(const char* dll_substr, const char* sym_prefix, const void* replacement, const void** out_orig);

struct YsGpuPerfStats {
    uint64_t frame_flips;
    uint64_t writeback_calls;
    uint64_t ingame_ticks;
    uint64_t wc_alloc_calls;
    uint64_t wc_free_calls;
    uint64_t stream_band_calls;
    uint64_t pager_allocs;
    uint64_t view_slot_frees;
    uint64_t pieces_created;
    uint64_t warps_triggered;
    uint32_t bvh_hooked;
};

int32_t  ys_gpu_bridge_init(
    const char*    shader_cache_dir,
    YsGpuAllocFn   xmem_alloc,
    YsGpuFreeFn    xmem_free,
    YsGpuLogFn     log_fn,
    YsGpuPresentFn present_fn,
    uint32_t       width,
    uint32_t       height,
    uint32_t       borderless,
    uint64_t       vram_cap_bytes,
    uint32_t       texture_drop,
    uint32_t       fps_cap);

uint32_t ys_gpu_install_perf_hooks(
    uintptr_t          image_base,
    YsGpuInstallHookFn install_fn,
    YsGpuVirtAllocFn   valloc_fn,
    YsGpuDsInFlightFn  ds_in_flight_fn,
    YsGpuHookImportFn  hook_import_fn);
int32_t  ys_gpu_wcdemand_on_demand(uint32_t kind, uint64_t flags, uint32_t protect);
void     ys_gpu_wcdemand_reserved(uintptr_t base, size_t len, uint32_t protect);
void     ys_gpu_perf_stats(YsGpuPerfStats* out_stats);

HRESULT  ys_gpu_configure_virtual_memory(const void* params);
HRESULT  ys_gpu_create_device(const void* adapter, const uint32_t* params, const GUID* iid, void** out_device);
HRESULT  ys_gpu_serialize_root_signature(const void* desc, uint32_t version, void** out_blob, void** out_error);
HRESULT  ys_gpu_serialize_versioned_root_signature(const void* desc, void** out_blob, void** out_error);
HRESULT  ys_gpu_create_root_deserializer(const void* data, size_t size, const GUID* iid, void** out_deser);

void     ys_gpu_notify_region_reserved(uintptr_t base, size_t len, uint32_t kind, uint64_t flags, uint32_t protect, uint32_t title_placed);
void     ys_gpu_notify_kernel_write_begin(uintptr_t at, size_t len);
void     ys_gpu_notify_kernel_wrote(uintptr_t at, size_t len);
void*    ys_gpu_mips_destination(uintptr_t at, size_t len);
void     ys_gpu_mips_landed(void* token, uint32_t ok);
void*    ys_gpu_notify_remapping_begin(uintptr_t at, size_t len);
void     ys_gpu_notify_remapping_end(void* guard);
void     ys_gpu_notify_remapped(uintptr_t at, size_t len);
void     ys_gpu_notify_view_mapped(uintptr_t base, size_t len, uintptr_t section, uint64_t offset);
void     ys_gpu_notify_view_again(uintptr_t at, size_t len);
void     ys_gpu_save_pipeline_cache(void);
void     ys_gpu_feed_watchdog_at(uintptr_t addr);
void     ys_gpu_tablefill_filled(uint64_t table, uint64_t layout);
void     ys_gpu_tablefill_persistent(uintptr_t objects, size_t count, uintptr_t made, size_t layout_at, size_t table_at);
uint64_t ys_gpu_presented_frames(void);
uint32_t ys_gpu_subrender_expanded(void);
void     ys_gpu_set_frame_thread_mask(uint64_t affinity_mask);
uint32_t ys_gpu_install_prompt_hooks(uintptr_t image_base, size_t image_size, uint32_t (*pad_detector)(void));

int32_t  ys_gpu_decode_bcpack(uint8_t bc_fmt, const uint8_t* src, size_t src_len, uint8_t* dst, size_t dst_len);
int32_t  ys_gpu_inflate_zlib(const uint8_t* src, size_t src_len, uint8_t* dst, size_t dst_cap, size_t* out_written);
HRESULT  ys_gpu_xg_suggest_swizzle(const void* desc, uint32_t flags, uint32_t* out_layout);
HRESULT  ys_gpu_xg_create_texture_computer(const void* desc, void** out_computer);

void     ys_gpu_pause_menu_register(void (*mouse_sens_cb)(uint32_t), uint32_t (*flush_saves_cb)(void));
uint32_t ys_gpu_pause_menu_poll(uint32_t actions);
void     ys_gpu_rage_settings_on_apply(void* settings_block);
void     ys_gpu_rage_settings_on_needs_update(uintptr_t manager);
void     ys_gpu_load_mods(uintptr_t game_base);
uint32_t ys_gpu_patch_console_insns(uintptr_t host_base);
int32_t  ys_gpu_emulate_console_insn(void* exception_pointers);

} // extern "C"
#endif // _WIN32
