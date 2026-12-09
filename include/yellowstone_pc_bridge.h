#pragma once
// Yellowstone Native PC Engine — Discrete-VRAM Resource Bridge & Native PC Input (Raw Input + XInput)

#include "yellowstone_pc_presentation.h"
#include "yellowstone_pc_renderer.h"
#include "yellowstone_recomp.h"

#ifdef _WIN32

#include <atomic>
#include <cstdint>
#include <mutex>
#include <unordered_map>
#include <vector>

namespace yellowstone::pc {

// ---------------------------------------------------------------------------
// Native PC Discrete-VRAM Buffer & Streamed-Texture Bridge
// ---------------------------------------------------------------------------
inline constexpr uint64_t kPcTexHandleBit = 1ULL << 62;

inline constexpr bool is_pc_texture_handle(uint64_t v) {
    return (v & kPcTexHandleBit) != 0;
}

struct PcTextureCreateDesc {
    uint64_t    content_hash = 0;       // 0 = uncached/transient, non-zero = eligible for kept LRU cache
    uint32_t    width = 0;              // texels
    uint32_t    height = 0;             // texels
    DXGI_FORMAT format = DXGI_FORMAT_R8G8B8A8_UNORM;
    uint32_t    swizzle = YS_SWIZZLE_LINEAR; // YS_SWIZZLE_LINEAR for native PC assets; non-linear triggers one-time AVX2 conversion
    uint32_t    src_pitch_elems = 0;    // element/block pitch of source bytes (0 = width_elems)
    uint32_t    bytes_per_elem = 4;     // 1, 2, 4, 8, or 16 (e.g. 16 for BC7/BC3, 8 for BC1/BC4, 4 for RGBA8)
    uint32_t    block_dim = 1;          // 1 for uncompressed, 4 for BCn block-compressed formats
    uint32_t    tail_x = 0;
    uint32_t    tail_y = 0;
};

struct PcBridgeStats {
    uint32_t live_buffers = 0;
    uint32_t live_textures = 0;
    uint64_t buffer_uploads_total = 0;
    uint64_t texture_uploads_total = 0;
    uint64_t disk_detiles_total = 0;
    uint64_t kept_cache_hits_total = 0;
    uint64_t kept_cache_parks_total = 0;
};

class PcResourceBridge {
public:
    PcResourceBridge() = default;
    ~PcResourceBridge();

    PcResourceBridge(const PcResourceBridge&) = delete;
    PcResourceBridge& operator=(const PcResourceBridge&) = delete;

    bool initialize(PcRenderer* renderer, PcDescriptorManager* descriptors);
    void shutdown();

    /// Creates a discrete-VRAM PC GPU buffer (`D3D12_HEAP_TYPE_DEFAULT`) associated with `owner_key`
    /// (typically a RAGE `RageGpuBuffer*` or CPU memory address) and returns its true PC GPU virtual address.
    uint64_t create_buffer(
        uint64_t owner_key,
        const void* initial_data,
        uint64_t byte_size,
        D3D12_RESOURCE_STATES final_state = D3D12_RESOURCE_STATE_GENERIC_READ);

    /// Updates an existing discrete-VRAM buffer from CPU memory via the PC upload ring.
    bool update_buffer(uint64_t owner_key, const void* data, uint64_t byte_size);

    /// Looks up the discrete PC GPU virtual address for `owner_key` (0 if not registered).
    uint64_t lookup_buffer_gpu_va(uint64_t owner_key) const;

    /// Releases the discrete-VRAM buffer associated with `owner_key` back to `PcVramManager`.
    bool release_buffer(uint64_t owner_key);

    /// Creates or reuses (from kept LRU cache) a native PC `D3D12_TEXTURE_LAYOUT_UNKNOWN` texture
    /// in discrete VRAM, binds a shader-visible SRV, and returns an opaque 64-bit handle (`bit 62` set).
    uint64_t acquire_texture_2d(
        const PcTextureCreateDesc& desc,
        const uint8_t* src_bytes,
        size_t src_size,
        DescriptorHandle* out_srv = nullptr);

    /// Looks up the shader-visible SRV for a live native PC texture handle.
    bool lookup_texture_srv(uint64_t handle, DescriptorHandle& out_srv) const;

    /// Releases a texture handle: if `content_hash != 0`, parks its VRAM allocation in the
    /// VRAM-disciplined kept-texture LRU cache; otherwise frees its VRAM slab range immediately.
    bool release_texture(uint64_t handle);

    PcBridgeStats stats() const;

private:
    struct BufferRecord {
        VramAllocation        alloc;
        uint64_t              gpu_va = 0;
        uint64_t              byte_size = 0;
        D3D12_RESOURCE_STATES state = D3D12_RESOURCE_STATE_GENERIC_READ;
    };

    struct TextureRecord {
        bool             in_use = false;
        uint16_t         generation = 1;
        uint64_t         content_hash = 0;
        uint32_t         width = 0;
        uint32_t         height = 0;
        DXGI_FORMAT      format = DXGI_FORMAT_UNKNOWN;
        VramAllocation   alloc;
        DescriptorHandle srv;
    };

    uint64_t make_handle(uint32_t index, uint16_t gen) const {
        return kPcTexHandleBit | (static_cast<uint64_t>(gen) << 24) | static_cast<uint64_t>(index & 0xFFFFFFu);
    }

    PcRenderer*          renderer_ = nullptr;
    PcDescriptorManager* descriptors_ = nullptr;

    mutable std::mutex                         mutex_;
    std::unordered_map<uint64_t, BufferRecord> buffers_;
    std::vector<TextureRecord>                 tex_slots_;
    std::vector<uint32_t>                      tex_free_list_;

    std::atomic<uint32_t> live_textures_{0};
    std::atomic<uint64_t> buffer_uploads_total_{0};
    std::atomic<uint64_t> texture_uploads_total_{0};
    std::atomic<uint64_t> disk_detiles_total_{0};
    std::atomic<uint64_t> kept_cache_hits_total_{0};
    std::atomic<uint64_t> kept_cache_parks_total_{0};
};

// ---------------------------------------------------------------------------
// Native PC Input Engine — Raw Input (Mouse + Keyboard) + XInput Gamepad
// ---------------------------------------------------------------------------
enum class PcActiveInputDevice : uint32_t {
    KeyboardMouse = 0,
    Gamepad       = 1,
};

struct PcInputSnapshot {
    uint32_t active_device;    // PcActiveInputDevice
    uint32_t gamepad_connected;
    uint32_t gamepad_buttons;  // XINPUT_GAMEPAD_* bitmask
    float    left_stick_x;     // [-1, 1] after deadzone
    float    left_stick_y;
    float    right_stick_x;
    float    right_stick_y;
    float    left_trigger;     // [0, 1]
    float    right_trigger;    // [0, 1]
    float    mouse_dx;         // accumulated raw mouse delta since last poll (scaled by sensitivity)
    float    mouse_dy;
    float    mouse_wheel;
    uint32_t mouse_buttons;    // bit 0=LMB, 1=RMB, 2=MMB, 3=X1, 4=X2
    uint64_t key_mask_lo;      // VK 0..63
    uint64_t key_mask_hi;      // VK 64..127
};

class PcInputEngine {
public:
    PcInputEngine() = default;
    ~PcInputEngine();

    PcInputEngine(const PcInputEngine&) = delete;
    PcInputEngine& operator=(const PcInputEngine&) = delete;

    /// Initializes native PC XInput (`xinput1_4.dll` / `xinput9_1_0.dll`) and optionally registers
    /// Win32 Raw Input (`RIDEV_INPUTSINK`) for mouse & keyboard on `hwnd`.
    bool initialize(HWND hwnd = nullptr);
    void shutdown();

    /// Feeds a `WM_INPUT` LPARAM directly from a Win32 window proc into Raw Input state.
    bool process_raw_input(LPARAM lparam);

    /// Direct injection helpers (for Win32 message fallback & deterministic testing).
    void on_key_event(uint32_t vk_code, bool down);
    void on_mouse_delta(int32_t dx, int32_t dy, int32_t wheel_delta);
    void on_mouse_button(uint32_t button_bit, bool down);

    void set_mouse_sensitivity(float sens);
    float mouse_sensitivity() const;

    /// Polls connected XInput gamepad(s) + latches/resets accumulated raw mouse delta into `out`.
    void poll(PcInputSnapshot& out, uint32_t user_index = 0);

    /// Drives native PC XInput controller vibration (`left`, `right` in `[0.0, 1.0]`).
    bool set_rumble(uint32_t user_index, float left_motor, float right_motor);

private:
    HMODULE xinput_dll_ = nullptr;
    void*   xinput_get_state_ = nullptr;
    void*   xinput_set_state_ = nullptr;

    mutable std::mutex mutex_;
    PcActiveInputDevice active_device_ = PcActiveInputDevice::KeyboardMouse;
    float    mouse_sensitivity_ = 1.0f;
    float    accum_mouse_dx_ = 0.0f;
    float    accum_mouse_dy_ = 0.0f;
    float    accum_wheel_ = 0.0f;
    uint32_t mouse_buttons_ = 0;
    uint64_t key_mask_lo_ = 0;
    uint64_t key_mask_hi_ = 0;
};

} // namespace yellowstone::pc

#endif // _WIN32
