#pragma once
// Yellowstone Native PC Platform — Standalone PC Runtime (Task Queues, Local User, System Info)
// Eliminates Xbox Gaming Services / MSIX package identity requirements on bare Windows PC.

#include <cstdint>
#include <string>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>

namespace yellowstone::pc {

using PlatformLogFn = void (*)(const char* msg);

/// Sets an optional callback for logging platform queries and errors (e.g. into yellowstone_pc_boot.log).
void pc_platform_set_logger(PlatformLogFn fn);

/// Patches `LoadLibraryExA`, `LoadLibraryExW`, and `LoadLibraryW` in `host_module`'s IAT so
/// dynamic loads of `xgameruntime.dll` resolve directly to `self_module` (`yellowstone_pc.dll`).
uint32_t pc_platform_hook_host_loadlibrary(HMODULE host_module, HMODULE self_module);

/// Patches a single IAT import entry in `host_module` whose DLL name contains `dll_substr`
/// (case-insensitive) and whose imported symbol name starts with `sym_prefix`.
bool pc_platform_hook_host_import_prefix(
    HMODULE host_module,
    const char* dll_substr,
    const char* sym_prefix,
    void* replacement,
    void** out_orig);

/// Queries our native PC platform COM-style provider table (`QueryApiImpl` backend).
HRESULT pc_platform_query_api(const GUID* provider, const GUID* iid, void** out_obj);

/// Logs a title-reported runtime error (`XErrorReport` backend).
void pc_platform_error_report(HRESULT hr, const char* message);

/// Returns a COM `IGameInput`-compatible native PC input hub object (22-slot vtable).
HRESULT pc_platform_create_gameinput(void** out_obj);

/// Translates console virtual drive prefixes (`G:\` -> read-only retail root, `T:\`/`S:\` -> local PC storage).
std::wstring pc_platform_translate_path_w(const wchar_t* path);

/// Returns our native PC Win32 overlapped-I/O `IDStorageFactoryX2` object.
HRESULT pc_dstorage_get_factory(const GUID* iid, void** out_factory);

using PcDsWriteNotifyFn = void (*)(uintptr_t addr, size_t len);
using PcDsBcpackFn      = int32_t (*)(uint8_t bc_fmt, const uint8_t* src, size_t src_len, uint8_t* dst, size_t dst_len);
using PcDsZlibFn        = int32_t (*)(const uint8_t* src, size_t src_len, uint8_t* dst, size_t dst_cap, size_t* out_written);
using PcDsMipsDestFn    = void* (*)(uintptr_t addr, size_t len);
using PcDsMipsLandedFn  = void (*)(void* token, uint32_t ok);

/// Registers GPU memory write-tracking and BCPack texture decoding callbacks for DirectStorage.
void pc_dstorage_set_gpu_hooks(PcDsWriteNotifyFn write_begin, PcDsWriteNotifyFn write_end, PcDsBcpackFn bcpack_fn);

/// Registers high-speed SIMD Zlib/DEFLATE decompression callback for DirectStorage.
void pc_dstorage_set_zlib_hook(PcDsZlibFn zlib_fn);

/// Registers streamed-mip transient-buffer destination tracking callbacks for DirectStorage.
void pc_dstorage_set_mips_hooks(PcDsMipsDestFn dest_fn, PcDsMipsLandedFn landed_fn);

/// Returns true if any enqueued or executing DirectStorage read targets a byte range overlapping `[addr, addr + len)`.
bool pc_dstorage_destination_in_flight(uintptr_t addr, size_t len);

class PcRenderer;

/// Fills RAGE's virtual memory bounds from native Windows `GetSystemInfo`.
HRESULT pc_d3d12_configure_virtual_memory(void* config_ptr);

using PcResourceAllocFn = void* (__stdcall*)(size_t size, uint64_t attributes);
using PcResourceFreeFn  = void  (__stdcall*)(void* ptr, uint64_t attributes);
using PcPresentHookFn   = void  (*)(uint64_t frame_index, uint32_t planes);

/// Binds the title's XMemAlloc/XMemFree hooks for committed D3D12 resources (e.g. display back buffers).
void pc_d3d12_set_resource_allocator(PcResourceAllocFn alloc_fn, PcResourceFreeFn free_fn);

/// Binds a native PC swapchain presentation callback invoked on every `PresentX`.
void pc_d3d12_set_present_callback(PcPresentHookFn present_fn);

/// Creates/returns our 160-slot native PC D3D12 device proxy backed by `renderer`'s real `ID3D12Device5`.
HRESULT pc_d3d12_create_device(PcRenderer* renderer, void* adapter, const uint32_t* params, REFIID riid, void** out_dev);

/// Returns the detected fast L3/V-Cache/P-core affinity mask (0 if uniform/free).
uint64_t pc_platform_fast_core_mask();

/// Returns the complement background-core affinity mask (e.g. CCD1 on dual-CCD X3D
/// CPUs or E-cores on Intel hybrid CPUs) for offloading DirectStorage decompression
/// workers off the V-Cache render cluster (0 if uniform/single-cluster).
uint64_t pc_platform_bg_core_mask();

/// Detects the active PC input device for button prompts:
/// 0 = Keyboard/Mouse (no pad), 1 = Xbox/XInput, 2 = PlayStation DualSense/DS4.
uint32_t pc_platform_detected_pad_kind();

using PcPauseMenuPollFn = uint32_t (*)(uint32_t actions);
/// Registers the GPU overlay pause-menu input poller (called each input frame).
void pc_platform_set_pause_menu_poller(PcPauseMenuPollFn fn);

} // namespace yellowstone::pc

extern "C" {
/// Live-updates mouse look sensitivity (value = sens * 100, e.g. 100 = 1.0x).
void     pc_platform_set_mouse_sens(uint32_t sens_x100);
/// Flushes all local XGameSave containers to disk and writes a safety backup snapshot.
/// Returns the number of save blobs flushed.
uint32_t pc_platform_flush_saves(void);
}

#endif // _WIN32
