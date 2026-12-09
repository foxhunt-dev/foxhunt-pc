#pragma once
// Yellowstone Native PC Engine — RAGE 1.0.2.1 Native PC Hook Bindings & Config

#include "yellowstone_pc_presentation.h"
#include "yellowstone_recomp.h"

#ifdef _WIN32

#include <atomic>
#include <cstdint>
#include <string>

namespace yellowstone::pc {

struct PcUserConfig {
    uint32_t output_width = 0;       // 0 = keep engine/desktop default
    uint32_t output_height = 0;
    bool     vsync = false;
    bool     borderless = true;
    uint32_t fps_cap = 120;          // 61..240 unlocks RAGE above 30/60 FPS when vsync=false
    uint64_t vram_cap_bytes = 0;     // 0 = auto from DXGI OS budget
    uint32_t texture_drop = 0;       // 0 = full detail, 1 = high (-1 mip), 2 = medium (-2 mips)
    bool     high_fps_profile = true;// Apply tuned PC high-FPS graphics/RT/VRS/LOD settings (no Frame Gen)
};

struct RageHookStats {
    uint32_t discovered_slots = 0;
    uint32_t installed_hooks = 0;
    uint64_t frame_flips = 0;
    uint64_t ingame_ticks = 0;
    uint64_t writeback_calls = 0;
    uint64_t writeback_bytes = 0;
    uint64_t render_phase_calls = 0;
    uint32_t last_render_phase_id = 0;
    uint64_t stream_band_calls = 0;
    uint64_t settings_applies = 0;
    uint64_t wc_alloc_calls = 0;
    uint64_t wc_free_calls = 0;
    bool     audio_no_output = false;
};

/// Loads optional `yellowstone_pc.ini` from `ini_path` (key=value lines); missing file keeps defaults.
PcUserConfig load_pc_config_ini(const char* ini_path);

/// Manages the native PC C++20 replacements for RAGE 1.0.2.1 functions bound through `.recomp`.
class RagePcHooks {
public:
    static RagePcHooks& instance();

    void set_config(const PcUserConfig& cfg);
    PcUserConfig config() const;

    /// Attaches native PC renderer & VRAM manager pointers for per-frame hooks (flip, phases, streaming).
    void bind_engine(PcRenderer* renderer, PcVramManager* vram);
    void set_subrender_expanded(bool expanded);
    void set_logger(void (*log_fn)(const char*));
    void set_settings_callbacks(void (*on_apply)(void*), void (*on_needs_update)(uintptr_t));

    /// Installs all verified native PC RAGE hooks using `dispatcher` (which must already have
    /// discovered `.recomp` slots from `image_base` or registered slots for testing).
    /// Returns the number of hooks successfully installed.
    uint32_t install_all(PcHookDispatcher& dispatcher, uintptr_t image_base);

    /// Removes all installed hooks from `dispatcher` and resets internal trampoline pointers.
    void uninstall_all(PcHookDispatcher& dispatcher);

    RageHookStats stats() const;
    void reset_stats();

    /// Direct access to the native PC `tex_stream_band_from_thresholds` replacement.
    static uint32_t __stdcall hook_stream_band(float d2, const float* thresholds, uint32_t n, float scale);

private:
    RagePcHooks() = default;

    static uint64_t __stdcall hook_frameheap_flip();
    static uint64_t __stdcall hook_cache_writeback(uintptr_t addr, size_t len);
    static uint64_t __stdcall hook_render_phase_invoke(uintptr_t phase_ptr);
    static uint64_t __stdcall hook_render_phases_create();
    static uint64_t __stdcall hook_settings_apply(uintptr_t mgr, uintptr_t settings, uint32_t flag);
    static uint64_t __stdcall hook_settings_needs_update(uintptr_t mgr);
    static uint64_t __stdcall hook_settings_update(uintptr_t mgr);
    static uint64_t __stdcall hook_ingame_tick(uint64_t a, uint64_t b, uint64_t c, uint64_t d);
    static uint64_t __stdcall hook_wc_heap_alloc(uint64_t allocator, uint64_t size, uint64_t align);
    static uint64_t __stdcall hook_wc_heap_free(uint64_t allocator, uint64_t at);
    static uint64_t __stdcall hook_audio_no_output(uintptr_t engine, uint8_t on);

    mutable std::mutex cfg_mutex_;
    PcUserConfig       cfg_{};

    std::atomic<PcRenderer*>    renderer_{nullptr};
    std::atomic<PcVramManager*> vram_{nullptr};
    std::atomic<uintptr_t>      image_base_{0};
    std::atomic<uint32_t>       discovered_slots_{0};
    std::atomic<uint32_t>       installed_hooks_{0};

    // Original `.recomp` trampoline function pointers
    std::atomic<void*> orig_flip_{nullptr};
    std::atomic<void*> orig_writeback_{nullptr};
    std::atomic<void*> orig_phase_invoke_{nullptr};
    std::atomic<void*> orig_phases_create_{nullptr};
    std::atomic<void*> orig_settings_apply_{nullptr};
    std::atomic<void*> orig_settings_needs_update_{nullptr};
    std::atomic<void*> orig_settings_update_{nullptr};
    std::atomic<void*> orig_ingame_tick_{nullptr};
    std::atomic<void*> orig_wc_alloc_{nullptr};
    std::atomic<void*> orig_wc_free_{nullptr};
    std::atomic<void*> orig_audio_no_output_{nullptr};

    // Live telemetry counters
    std::atomic<uint64_t> frame_flips_{0};
    std::atomic<uint64_t> ingame_ticks_{0};
    std::atomic<uint64_t> writeback_calls_{0};
    std::atomic<uint64_t> writeback_bytes_{0};
    std::atomic<uint64_t> render_phase_calls_{0};
    std::atomic<uint32_t> last_render_phase_id_{0};
    std::atomic<uint64_t> stream_band_calls_{0};
    std::atomic<uint64_t> settings_applies_{0};
    std::atomic<uint64_t> wc_alloc_calls_{0};
    std::atomic<uint64_t> wc_free_calls_{0};
    std::atomic<bool>     audio_no_output_{false};
    std::atomic<void (*)(void*)>    settings_apply_cb_{nullptr};
    std::atomic<void (*)(uintptr_t)> settings_needs_update_cb_{nullptr};
    std::atomic<bool>     subrender_expanded_{false};
    std::atomic<void (*)(const char*)> log_fn_{nullptr};
};

} // namespace yellowstone::pc

#endif // _WIN32
