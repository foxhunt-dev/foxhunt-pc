#pragma once
// Yellowstone Native PC Engine — Descriptor Heaps, Swapchain Presentation & .recomp Hook Dispatcher

#include "yellowstone_pc_renderer.h"
#include "yellowstone_recomp.h"

#ifdef _WIN32

#include <atomic>
#include <cstdint>
#include <functional>
#include <mutex>
#include <string>
#include <unordered_map>
#include <vector>

namespace yellowstone::pc {

// ---------------------------------------------------------------------------
// Native PC Descriptor Heap Manager (CBV/SRV/UAV + RTV + DSV + Sampler)
// ---------------------------------------------------------------------------
struct DescriptorHandle {
    uint32_t                    index = UINT32_MAX;
    D3D12_CPU_DESCRIPTOR_HANDLE cpu{};
    D3D12_GPU_DESCRIPTOR_HANDLE gpu{};
    bool valid() const { return index != UINT32_MAX; }
};

class PcDescriptorAllocator {
public:
    PcDescriptorAllocator() = default;
    ~PcDescriptorAllocator();

    bool initialize(
        ID3D12Device* device,
        D3D12_DESCRIPTOR_HEAP_TYPE type,
        uint32_t persistent_capacity,
        uint32_t transient_per_frame,
        uint32_t frame_count,
        bool shader_visible);

    void shutdown();

    /// Allocates a persistent descriptor slot (reused via free-list on free).
    bool alloc_persistent(DescriptorHandle& out_handle);
    void free_persistent(uint32_t index);

    /// Allocates a contiguous run of `count` descriptors from the current frame's transient ring.
    bool alloc_transient_run(uint32_t count, DescriptorHandle& out_first);

    /// Advances to `frame_index` (`0..frame_count-1`) and resets that frame's transient cursor.
    void begin_frame(uint32_t frame_index);

    ID3D12DescriptorHeap* heap() const { return heap_.Get(); }
    uint32_t descriptor_size() const { return desc_size_; }
    uint32_t persistent_used() const { return persistent_used_; }
    uint32_t transient_used_current() const { return transient_cursor_; }

private:
    DescriptorHandle handle_at(uint32_t raw_index) const;

    Microsoft::WRL::ComPtr<ID3D12DescriptorHeap> heap_;
    D3D12_DESCRIPTOR_HEAP_TYPE type_ = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    bool                       shader_visible_ = false;
    uint32_t                   desc_size_ = 0;
    uint32_t                   persistent_cap_ = 0;
    uint32_t                   transient_per_frame_ = 0;
    uint32_t                   frame_count_ = 3;
    uint32_t                   current_frame_ = 0;
    uint32_t                   persistent_next_ = 0;
    uint32_t                   persistent_used_ = 0;
    uint32_t                   transient_cursor_ = 0;
    D3D12_CPU_DESCRIPTOR_HANDLE cpu_base_{};
    D3D12_GPU_DESCRIPTOR_HANDLE gpu_base_{};
    std::vector<uint32_t>      free_list_;
    mutable std::mutex         mutex_;
};

class PcDescriptorManager {
public:
    bool initialize(ID3D12Device* device, uint32_t frame_count = 3);
    void shutdown();
    void begin_frame(uint32_t frame_index);

    PcDescriptorAllocator& cbv_srv_uav() { return cbv_srv_uav_; }
    PcDescriptorAllocator& rtv() { return rtv_; }
    PcDescriptorAllocator& dsv() { return dsv_; }
    PcDescriptorAllocator& sampler() { return sampler_; }

    /// Binds shader-visible CBV/SRV/UAV + Sampler descriptor heaps to a native command list.
    void bind_to_command_list(ID3D12GraphicsCommandList* cmd) const;

private:
    PcDescriptorAllocator cbv_srv_uav_;
    PcDescriptorAllocator rtv_;
    PcDescriptorAllocator dsv_;
    PcDescriptorAllocator sampler_;
};

// ---------------------------------------------------------------------------
// Native PC Window + DXGI 1.6 Flip-Discard Swapchain Presentation Engine
// ---------------------------------------------------------------------------
struct PcSwapchainConfig {
    uint32_t    width = 1920;
    uint32_t    height = 1080;
    uint32_t    buffer_count = 3;
    DXGI_FORMAT format = DXGI_FORMAT_R8G8B8A8_UNORM;
    bool        vsync = false;
    bool        borderless = false;
    bool        hidden = false; // Useful for automated GPU testing
    std::string title = "Yellowstone Native PC";
};

struct PcFrameContext {
    uint32_t                    frame_index = 0;
    uint32_t                    backbuffer_index = 0;
    ID3D12GraphicsCommandList*  cmd_list = nullptr;
    ID3D12Resource*             backbuffer = nullptr;
    D3D12_CPU_DESCRIPTOR_HANDLE rtv{};
    uint32_t                    width = 0;
    uint32_t                    height = 0;
};

class PcSwapchainPresenter {
public:
    PcSwapchainPresenter() = default;
    ~PcSwapchainPresenter();

    PcSwapchainPresenter(const PcSwapchainPresenter&) = delete;
    PcSwapchainPresenter& operator=(const PcSwapchainPresenter&) = delete;

    bool initialize(
        PcD3D12Device* device,
        PcVramManager* vram,
        PcDescriptorManager* descriptors,
        const PcSwapchainConfig& cfg = {},
        HWND external_hwnd = nullptr);

    void shutdown();

    /// Pumps Win32 window messages; returns false if WM_QUIT / window closed.
    bool pump_messages();

    /// Resizes swapchain backbuffers cleanly (waits GPU idle first).
    bool resize(uint32_t new_width, uint32_t new_height);

    /// Begins a native PC frame: waits for the in-flight slot fence, resets allocator/cmd list,
    /// transitions backbuffer `PRESENT -> RENDER_TARGET`, and binds descriptor heaps.
    bool begin_frame(PcFrameContext& out_frame);

    /// Transitions backbuffer `RENDER_TARGET -> PRESENT`, executes command list, presents via
    /// DXGI (`DXGI_PRESENT_ALLOW_TEARING` when VSync is off and tearing is supported), and trims VRAM.
    bool end_frame_and_present(const PcFrameContext& frame);

    HWND     hwnd() const { return hwnd_; }
    uint32_t width() const { return width_; }
    uint32_t height() const { return height_; }
    uint64_t frames_presented() const { return frames_presented_; }
    bool     should_close() const { return should_close_; }

private:
    bool create_owned_window(const PcSwapchainConfig& cfg);
    bool acquire_backbuffers();
    void release_backbuffers();

    static LRESULT CALLBACK wnd_proc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp);

    PcD3D12Device*       device_ = nullptr;
    PcVramManager*       vram_ = nullptr;
    PcDescriptorManager* descriptors_ = nullptr;

    HWND                 hwnd_ = nullptr;
    bool                 owns_hwnd_ = false;
    bool                 should_close_ = false;
    bool                 pending_resize_ = false;
    uint32_t             pending_w_ = 0;
    uint32_t             pending_h_ = 0;

    uint32_t             width_ = 0;
    uint32_t             height_ = 0;
    uint32_t             buffer_count_ = 3;
    DXGI_FORMAT          format_ = DXGI_FORMAT_R8G8B8A8_UNORM;
    bool                 vsync_ = false;
    uint32_t             frame_cursor_ = 0;
    uint64_t             frames_presented_ = 0;

    Microsoft::WRL::ComPtr<IDXGISwapChain4>           swapchain_;
    std::vector<Microsoft::WRL::ComPtr<ID3D12Resource>> backbuffers_;
    std::vector<DescriptorHandle>                      rtv_handles_;
    std::vector<Microsoft::WRL::ComPtr<ID3D12CommandAllocator>> cmd_allocs_;
    std::vector<uint64_t>                              frame_fences_;
    Microsoft::WRL::ComPtr<ID3D12GraphicsCommandList>  cmd_list_;
};

// ---------------------------------------------------------------------------
// In-Process `.recomp` Native PC Hook Dispatcher
// ---------------------------------------------------------------------------
struct InstalledHook {
    uint32_t orig_rva = 0;
    uint8_t* target_addr = nullptr;
    void*    trampoline_addr = nullptr;
    void*    detour_addr = nullptr;
    uint8_t  saved_len = 0;
    uint8_t  saved_bytes[16] = {};
    bool     active = false;
};

class PcHookDispatcher {
public:
    PcHookDispatcher() = default;
    ~PcHookDispatcher();

    /// Scans `module_base` (defaults to current host executable) for the `.recomp` section's
    /// `YSRC` v2 header and loads all 89 pre-relocated trampoline slots.
    bool discover_from_module(HMODULE module = nullptr);

    /// Registers an explicit trampoline slot (for standalone or synthetic in-memory testing).
    bool register_slot(uint32_t orig_rva, uint8_t* target_addr, void* trampoline_addr, uint8_t entry_len);

    /// Atomically patches `target_addr` (via `VirtualProtect` + `FlushInstructionCache`) to jump
    /// directly to `detour_fn`. Writes the callable original-function trampoline into `out_orig`.
    bool install_hook(uint32_t orig_rva, void* detour_fn, void** out_orig);

    /// Restores original prologue bytes for `orig_rva`.
    bool remove_hook(uint32_t orig_rva);
    void remove_all();

    size_t discovered_slot_count() const { return slots_.size(); }
    size_t installed_hook_count() const;
    const YellowstoneRecompHeader& header() const { return header_; }

private:
    struct SlotRecord {
        uint8_t* target = nullptr;
        void*    trampoline = nullptr;
        uint8_t  entry_len = 0;
    };

    uint8_t*                               module_base_ = nullptr;
    YellowstoneRecompHeader                header_{};
    std::unordered_map<uint32_t, SlotRecord>    slots_;
    std::unordered_map<uint32_t, InstalledHook> hooks_;
    mutable std::mutex                     mutex_;
};

} // namespace yellowstone::pc

#endif // _WIN32
