#pragma once
// Yellowstone Native PC Engine — Direct3D 12 / DXGI 1.6 Renderer & Discrete-VRAM Manager
// Pure native Windows PC backend (no console UMA/emulator shims).

#include <cstddef>
#include <cstdint>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <d3d12.h>
#include <dxgi1_6.h>
#include <wrl/client.h>
#endif

#include <chrono>
#include <list>
#include <memory>
#include <mutex>
#include <string>
#include <unordered_map>
#include <vector>

namespace yellowstone::pc {

// ---------------------------------------------------------------------------
// Native PC GPU Adapter & Capability Info
// ---------------------------------------------------------------------------
struct PcGpuCapabilities {
    std::string adapter_name;
    uint32_t    vendor_id = 0;
    uint32_t    device_id = 0;
    uint64_t    dedicated_vram_bytes = 0;
    uint64_t    shared_system_bytes = 0;
    bool        is_discrete_gpu = false;
    bool        is_warp_fallback = false;
    bool        tearing_supported = false;
    uint32_t    shader_model = 0;      // e.g. 0x66 for SM 6.6
    uint32_t    raytracing_tier = 0;   // D3D12_RAYTRACING_TIER
    uint32_t    binding_tier = 0;      // D3D12_RESOURCE_BINDING_TIER
    uint32_t    tiled_tier = 0;        // D3D12_TILED_RESOURCES_TIER
};

struct PcVramTelemetry {
    uint64_t os_budget_bytes = 0;          // DXGI_QUERY_VIDEO_MEMORY_INFO::Budget
    uint64_t os_current_usage_bytes = 0;   // DXGI_QUERY_VIDEO_MEMORY_INFO::CurrentUsage
    uint64_t effective_target_bytes = 0;   // Target ceiling (respecting user cap)
    uint64_t slab_committed_bytes = 0;     // Total bytes in active D3D12 DEFAULT heaps
    uint64_t slab_live_bytes = 0;          // Bytes actively sub-allocated to live resources
    uint64_t upload_ring_bytes = 0;        // Bytes currently allocated in UPLOAD staging ring
    uint64_t kept_cache_bytes = 0;         // Idle textures held in LRU cache
    uint64_t kept_cache_cap_bytes = 0;     // Auto-computed LRU cap (clamped 1.5..3.0 GiB or proportional)
    uint32_t active_slabs = 0;
    uint32_t live_allocations = 0;
    uint32_t kept_texture_count = 0;
    uint64_t slabs_reclaimed_total = 0;
    uint64_t kept_evictions_total = 0;
};

struct PcDeviceConfig {
    bool     enable_debug_layer = false;
    bool     allow_warp_fallback = true;
    uint64_t vram_budget_cap_bytes = 0; // 0 = auto from DXGI QueryVideoMemoryInfo
    uint32_t frame_latency = 3;         // Triple-buffered upload ring & frame pacing
};

#ifdef _WIN32

// ---------------------------------------------------------------------------
// Native PC D3D12 / DXGI 1.6 Device Wrapper
// ---------------------------------------------------------------------------
class PcD3D12Device {
public:
    PcD3D12Device() = default;
    ~PcD3D12Device();

    PcD3D12Device(const PcD3D12Device&) = delete;
    PcD3D12Device& operator=(const PcD3D12Device&) = delete;

    bool initialize(const PcDeviceConfig& cfg = {});
    void shutdown();

    bool is_initialized() const { return device_ != nullptr; }
    const PcGpuCapabilities& caps() const { return caps_; }

    IDXGIFactory6*      factory() const { return factory_.Get(); }
    IDXGIAdapter4*      adapter() const { return adapter_.Get(); }
    ID3D12Device5*      device() const { return device_.Get(); }
    ID3D12CommandQueue* direct_queue() const { return direct_queue_.Get(); }
    ID3D12CommandQueue* compute_queue() const { return compute_queue_.Get(); }
    ID3D12CommandQueue* copy_queue() const { return copy_queue_.Get(); }

    /// Queries live OS-reported local discrete VRAM budget and current process usage.
    bool query_vram_usage(uint64_t& out_budget, uint64_t& out_usage) const;

    /// Signals the direct queue fence and returns the monotonically increasing fence value.
    uint64_t signal_direct_fence();
    uint64_t completed_direct_fence() const;
    void     wait_for_direct_fence(uint64_t fence_value);
    void     wait_idle();

    /// Creates a native PC flip-discard swapchain (with ALLOW_TEARING if supported) for `hwnd`.
    bool create_swapchain(
        HWND hwnd,
        uint32_t width,
        uint32_t height,
        DXGI_FORMAT format,
        uint32_t buffer_count,
        Microsoft::WRL::ComPtr<IDXGISwapChain4>& out_swapchain) const;

private:
    PcGpuCapabilities caps_{};
    Microsoft::WRL::ComPtr<IDXGIFactory6>      factory_;
    Microsoft::WRL::ComPtr<IDXGIAdapter4>      adapter_;
    Microsoft::WRL::ComPtr<ID3D12Device5>      device_;
    Microsoft::WRL::ComPtr<ID3D12CommandQueue> direct_queue_;
    Microsoft::WRL::ComPtr<ID3D12CommandQueue> compute_queue_;
    Microsoft::WRL::ComPtr<ID3D12CommandQueue> copy_queue_;
    Microsoft::WRL::ComPtr<ID3D12Fence>        direct_fence_;
    HANDLE                                     fence_event_ = nullptr;
    uint64_t                                   next_fence_value_ = 1;
};

// ---------------------------------------------------------------------------
// Native PC Discrete-VRAM Sub-Allocator & Upload Ring
// ---------------------------------------------------------------------------
enum class VramPoolKind : uint8_t {
    SmallTexture = 0, // <= 128 KiB non-RT textures -> 16 MiB slabs (minimal fragmentation/bloat)
    LargeTexture = 1, // > 128 KiB textures -> 64 MiB slabs
    RenderTarget = 2, // Render targets / Depth-Stencil -> 64 MiB slabs
    Buffer       = 3, // Vertex / Index / Constant / Structured / RT buffers -> 32 MiB slabs
};

struct VramAllocation {
    uint64_t                                id = 0;
    VramPoolKind                            pool = VramPoolKind::Buffer;
    uint32_t                                slab_id = 0;
    uint64_t                                heap_offset = 0;
    uint64_t                                size = 0;
    Microsoft::WRL::ComPtr<ID3D12Resource>  resource;
    bool                                    dedicated = false;
};

struct UploadSlice {
    ID3D12Resource* resource = nullptr;
    uint64_t        offset = 0;
    uint64_t        size = 0;
    uint8_t*        cpu_ptr = nullptr;
    uint64_t        gpu_va = 0;
};

struct KeptTextureEntry {
    uint64_t                                content_hash = 0;
    VramAllocation                          alloc;
    uint32_t                                width = 0;
    uint32_t                                height = 0;
    uint16_t                                mip_levels = 1;
    DXGI_FORMAT                             format = DXGI_FORMAT_UNKNOWN;
    std::chrono::steady_clock::time_point   last_used;
};

class PcVramManager {
public:
    PcVramManager() = default;
    ~PcVramManager();

    PcVramManager(const PcVramManager&) = delete;
    PcVramManager& operator=(const PcVramManager&) = delete;

    bool initialize(PcD3D12Device* device, uint64_t user_vram_cap_bytes = 0);
    void shutdown();

    /// Allocates a native PC `D3D12_HEAP_TYPE_DEFAULT` placed resource from tiered VRAM slabs.
    /// Automatically chooses 16 MiB small-texture slabs vs 64 MiB large/RT slabs vs 32 MiB buffer slabs.
    bool allocate_resource(
        const D3D12_RESOURCE_DESC& desc,
        D3D12_RESOURCE_STATES initial_state,
        const D3D12_CLEAR_VALUE* clear_value,
        VramAllocation& out_alloc);

    /// Frees a VRAM allocation back to its slab free-list, coalescing adjacent ranges and
    /// immediately releasing completely empty slabs back to Windows VRAM.
    void free_resource(VramAllocation& alloc);

    /// Acquires aligned staging memory from the 3-frame `D3D12_HEAP_TYPE_UPLOAD` ring.
    bool acquire_upload(uint64_t bytes, uint64_t alignment, UploadSlice& out_slice);

    /// Advances the frame upload ring, retiring completed GPU frames and shrinking idle upload buffers.
    void end_frame(uint64_t submitted_fence, uint64_t completed_fence);

    /// Kept-texture LRU cache (VRAM-disciplined: capped to clamp(budget/4, 1.5 GiB, 3 GiB),
    /// with wall-clock idle expiry down to 512 MiB floor and bounded per-frame eviction).
    void park_kept_texture(KeptTextureEntry&& entry);
    bool take_kept_texture(uint64_t content_hash, KeptTextureEntry& out_entry);

    /// Performs bounded VRAM maintenance (evicts over-cap or idle kept textures, trims idle upload ring).
    /// Returns number of kept textures evicted this call.
    uint32_t trim_vram(
        std::chrono::steady_clock::time_point now = std::chrono::steady_clock::now(),
        uint32_t max_evictions = 16,
        std::chrono::seconds idle_expiry = std::chrono::seconds(120));

    /// Configures a custom kept-cache ceiling / floor (mainly for deterministic unit testing).
    void set_kept_cache_policy(uint64_t cap_bytes, uint64_t idle_floor_bytes);

    PcVramTelemetry telemetry() const;

private:
    struct FreeRange {
        uint64_t offset;
        uint64_t size;
    };

    struct HeapSlab {
        uint32_t                           id = 0;
        VramPoolKind                       pool = VramPoolKind::Buffer;
        uint64_t                           capacity = 0;
        uint64_t                           used_bytes = 0;
        uint32_t                           live_count = 0;
        Microsoft::WRL::ComPtr<ID3D12Heap> heap;
        std::vector<FreeRange>             free_list;
    };

    struct UploadChunk {
        Microsoft::WRL::ComPtr<ID3D12Resource> buffer;
        uint8_t*                               cpu_base = nullptr;
        uint64_t                               gpu_base = 0;
        uint64_t                               capacity = 0;
        uint64_t                               cursor = 0;
        uint64_t                               retire_fence = 0;
        std::chrono::steady_clock::time_point  last_used;
    };

    static VramPoolKind classify_pool(const D3D12_RESOURCE_DESC& desc, uint64_t alloc_bytes);
    static uint64_t     slab_size_for_pool(VramPoolKind pool);
    static D3D12_HEAP_FLAGS heap_flags_for_pool(VramPoolKind pool);
    uint64_t            compute_auto_kept_cap(uint64_t target_bytes) const;

    bool alloc_from_slab(
        VramPoolKind pool,
        uint64_t size,
        uint64_t align,
        HeapSlab*& out_slab,
        uint64_t& out_offset);

    void free_from_slab_locked(const VramAllocation& alloc);

    PcD3D12Device* device_ = nullptr;
    uint64_t       user_vram_cap_bytes_ = 0;
    uint64_t       kept_cap_override_bytes_ = 0;
    uint64_t       kept_floor_bytes_ = 512ULL * 1024ULL * 1024ULL;
    uint64_t       next_alloc_id_ = 1;
    uint32_t       next_slab_id_ = 1;

    mutable std::mutex mutex_;
    std::vector<std::unique_ptr<HeapSlab>> slabs_;
    uint64_t slab_committed_bytes_ = 0;
    uint64_t slab_live_bytes_ = 0;
    uint32_t live_allocations_ = 0;
    uint64_t slabs_reclaimed_total_ = 0;

    // 3-slot upload ring + overflow chunks that automatically shrink when idle
    std::vector<UploadChunk> upload_chunks_;
    size_t                   active_upload_idx_ = 0;
    uint64_t                 upload_total_bytes_ = 0;

    // Kept-texture LRU (front = MRU, back = LRU)
    std::list<KeptTextureEntry>                                      kept_lru_;
    std::unordered_map<uint64_t, std::list<KeptTextureEntry>::iterator> kept_index_;
    uint64_t                                                         kept_bytes_ = 0;
    uint64_t                                                         kept_evictions_total_ = 0;
};

// ---------------------------------------------------------------------------
// Native PC Renderer (Native D3D12_TEXTURE_LAYOUT_UNKNOWN textures & GPU buffers)
// ---------------------------------------------------------------------------
class PcRenderer {
public:
    PcRenderer() = default;
    ~PcRenderer();

    PcRenderer(const PcRenderer&) = delete;
    PcRenderer& operator=(const PcRenderer&) = delete;

    bool initialize(const PcDeviceConfig& cfg = {});
    void shutdown();

    bool is_initialized() const { return device_.is_initialized(); }
    PcD3D12Device& device() { return device_; }
    PcVramManager& vram() { return vram_; }

    /// Creates a native PC `D3D12_TEXTURE_LAYOUT_UNKNOWN` 2D texture in discrete VRAM and
    /// uploads linear row-major pixels via `CopyTextureRegion`, transitioning to `PIXEL_SHADER_RESOURCE`.
    bool create_and_upload_texture_2d(
        uint32_t width,
        uint32_t height,
        DXGI_FORMAT format,
        const uint8_t* linear_pixels,
        uint32_t src_row_pitch,
        uint32_t row_count,
        VramAllocation& out_tex);

    /// Creates a native PC GPU buffer (`D3D12_HEAP_TYPE_DEFAULT`) and uploads initial data.
    bool create_and_upload_buffer(
        const void* data,
        uint64_t byte_size,
        D3D12_RESOURCE_STATES final_state,
        VramAllocation& out_buf);

    /// Flushes queued upload command list to the PC GPU, waits or retires fences, and trims VRAM.
    uint64_t flush_uploads(bool wait_gpu = false);

private:
    bool ensure_upload_cmd_open();

    PcD3D12Device device_;
    PcVramManager vram_;

    Microsoft::WRL::ComPtr<ID3D12CommandAllocator>    upload_alloc_;
    Microsoft::WRL::ComPtr<ID3D12GraphicsCommandList> upload_list_;
    bool                                              upload_open_ = false;
};

#endif // _WIN32

} // namespace yellowstone::pc
