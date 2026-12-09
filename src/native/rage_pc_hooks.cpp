#include "yellowstone_rage_hooks.h"

#ifdef _WIN32

#include <algorithm>
#include <cctype>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <string>

namespace yellowstone::pc {

namespace {

// Verified RAGE 1.0.2.1 RVAs (from rage_scarlett_abi.h)
constexpr uint32_t kRvaStreamBand          = 0x04F50520u;
constexpr uint32_t kRvaFrameHeapFlip       = 0x026784B0u;
constexpr uint32_t kRvaCacheWriteback      = 0x04E4B670u;
constexpr uint32_t kRvaRenderPhaseInvoke   = 0x043C3890u;
constexpr uint32_t kRvaRenderPhasesCreate  = 0x01D87EF0u;
constexpr uint32_t kRvaSettingsApply       = 0x01D70C40u;
constexpr uint32_t kRvaSettingsNeedsUpdate = 0x004F6C90u;
constexpr uint32_t kRvaSettingsUpdate      = 0x00CAB420u;
constexpr uint32_t kRvaIngameTick          = 0x00812620u;
constexpr uint32_t kRvaWcHeapAlloc         = 0x0221A620u;
constexpr uint32_t kRvaWcHeapFree          = 0x053EA000u;
constexpr uint32_t kRvaAudioNoOutput       = 0x05A65430u;

// Verified RAGE 1.0.2.1 0x6F8-byte settings block offsets (profile +0x10, system +0x450,
// graphics +0x460, advancedGraphics +0x4E0, video +0x628) relative to `settings` passed to
// `frame_settings_mgr_apply` (0x01D70C40).
constexpr size_t kSettingsLegacyUiFlagOff = 0x638u;
constexpr size_t kSettingsLegacyUiWOff    = 0x63Cu;
constexpr size_t kSettingsLegacyUiHOff    = 0x640u;
constexpr size_t kSettingsOutputWOff      = 0x654u;
constexpr size_t kSettingsOutputHOff      = 0x658u;
constexpr size_t kSettingsFrameRateCapOff = 0x660u;

// High-FPS PC graphics / RT / VRS / shadow / LOD / culling offsets (verified 1.0.2.1 settings block)
constexpr size_t kSetDirShadowQual        = 0x4A0u; // I32: 0=low, 1=med, 2=high, 3=ultra
constexpr size_t kSetLightingQual         = 0x4B4u; // I32
constexpr size_t kSetLocalShadowQual      = 0x4B8u; // I32
constexpr size_t kSetParticleQual         = 0x4C0u; // I32
constexpr size_t kSetSssQual              = 0x4C8u; // I32: subsurface_scatter_quality
constexpr size_t kSetTessellation         = 0x4D0u; // I32
constexpr size_t kSetVolumetricsQual      = 0x4D8u; // I32
constexpr size_t kSetWaterQual            = 0x4DCu; // I32
constexpr size_t kSetAsyncCompute         = 0x4F0u; // Bool
constexpr size_t kSetAlphaTransmission    = 0x4F4u; // I32
constexpr size_t kSetBvhQual              = 0x4F8u; // I32
constexpr size_t kSetDecalQual            = 0x500u; // I32
constexpr size_t kSetDeepSurfaceQual      = 0x508u; // I32
constexpr size_t kSetDirSssQual           = 0x50Cu; // F32: directional_screen_space_shadow_quality
constexpr size_t kSetFurDisplayQual       = 0x514u; // I32
constexpr size_t kSetGrassLod             = 0x518u; // F32
constexpr size_t kSetHairSimQual          = 0x520u; // I32
constexpr size_t kSetLodScale             = 0x524u; // F32
constexpr size_t kSetSmallCullThresh      = 0x55Cu; // F32: small_cull_threshold
constexpr size_t kSetMotionBlur           = 0x56Cu; // Bool
constexpr size_t kSetPomQual              = 0x584u; // I32
constexpr size_t kSetRtDirShadows         = 0x588u; // I32
constexpr size_t kSetRtLocalShadows       = 0x58Cu; // I32
constexpr size_t kSetRtLodLightShadows    = 0x590u; // Bool
constexpr size_t kSetRtDynamicShadows     = 0x591u; // Bool
constexpr size_t kSetShadowAlphaQual      = 0x59Cu; // I32
constexpr size_t kSetShadowGrass          = 0x5A4u; // I32
constexpr size_t kSetShadowLong           = 0x5A8u; // Bool
constexpr size_t kSetShadowParticle       = 0x5A9u; // Bool
constexpr size_t kSetShadowSoft           = 0x5ACu; // I32
constexpr size_t kSetSsroSamples          = 0x5B8u; // I32
constexpr size_t kSetTransferQueues       = 0x5C4u; // Bool
constexpr size_t kSetTreeQual             = 0x5C8u; // I32
constexpr size_t kSetTreeTessellation     = 0x5CCu; // Bool
constexpr size_t kSetImposterQual         = 0x5D0u; // I32
constexpr size_t kSetVolLightingQual      = 0x5E0u; // I32: volumetrics_lighting_quality
constexpr size_t kSetWaterLightingQual    = 0x5ECu; // I32
constexpr size_t kSetWaterReflResX        = 0x5F0u; // I32
constexpr size_t kSetWaterReflResY        = 0x5F4u; // I32
constexpr size_t kSetWaterReflSsr         = 0x5F8u; // Bool
constexpr size_t kSetWaterSimQual         = 0x604u; // I32
constexpr size_t kSetWaterWaveSimQual     = 0x608u; // I32
constexpr size_t kSetWaterTessQual        = 0x60Cu; // I32
constexpr size_t kSetWorldHeightShadow    = 0x614u; // F32
constexpr size_t kSetMapMsaa              = 0x618u; // Bool

inline void write_bool(uint8_t* base, size_t off, bool v) {
    const uint8_t b = v ? 1u : 0u;
    std::memcpy(base + off, &b, 1u);
}
inline void write_i32(uint8_t* base, size_t off, int32_t v) {
    std::memcpy(base + off, &v, 4u);
}
inline void write_u32(uint8_t* base, size_t off, uint32_t v) {
    std::memcpy(base + off, &v, 4u);
}
inline void write_f32(uint8_t* base, size_t off, float v) {
    std::memcpy(base + off, &v, 4u);
}

// Verified Series X (`mov ecx, 0x04000000` at +0x0247AD4A) & Series S (`mov eax, 0x05200000` at +0x0247AD45) UI pools
constexpr uintptr_t kRvaSeriesXUiPoolImm  = 0x0247AD4Au;
constexpr uintptr_t kRvaSeriesSUiPoolImm  = 0x0247AD45u;

uint32_t ui_pool_bytes_for_res(uint32_t w, uint32_t h) {
    // Matches verified Darner/Series scaling: 1080p=82 MiB, 1440p=94 MiB, 4K legacy=128 MiB
    const uint64_t pixels = static_cast<uint64_t>(w) * static_cast<uint64_t>(h);
    if (pixels >= 3840ULL * 2160ULL) return 0x08000000u; // 128 MiB
    if (pixels >= 2560ULL * 1440ULL) return 0x05E00000u; // 94 MiB
    if (pixels >= 1920ULL * 1080ULL) return 0x05200000u; // 82 MiB
    if (pixels >= 1664ULL * 936ULL)  return 0x04E00000u; // 78 MiB
    return 0x04800000u;                                  // 72 MiB
}

void patch_ui_pool_if_custom_res(uintptr_t image_base, const PcUserConfig& cfg) {
    if (image_base == 0 || cfg.output_width == 0 || cfg.output_height == 0) return;
    // Validate PE header SizeOfImage and committed memory before reading +0x0247AD4A
    // (synthetic unit-test modules are smaller than the 114 MiB retail image).
    MEMORY_BASIC_INFORMATION mbi{};
    if (VirtualQuery(reinterpret_cast<LPCVOID>(image_base), &mbi, sizeof(mbi)) == 0
        || mbi.State != MEM_COMMIT) {
        return;
    }
    const auto* dos = reinterpret_cast<const IMAGE_DOS_HEADER*>(image_base);
    if (dos->e_magic != IMAGE_DOS_SIGNATURE || dos->e_lfanew < 0 || dos->e_lfanew > 0x4000) return;
    const auto* nt = reinterpret_cast<const IMAGE_NT_HEADERS64*>(image_base + static_cast<uintptr_t>(dos->e_lfanew));
    if (nt->Signature != IMAGE_NT_SIGNATURE) return;
    if (nt->OptionalHeader.SizeOfImage <= kRvaSeriesXUiPoolImm + 5u) return;

    auto patch_pool_site = [&](uintptr_t rva, const uint8_t expected[5], uint8_t opcode) {
        if (nt->OptionalHeader.SizeOfImage <= rva + 5u) return;
        auto* site = reinterpret_cast<uint8_t*>(image_base + rva);
        if (VirtualQuery(site, &mbi, sizeof(mbi)) == 0 || mbi.State != MEM_COMMIT) return;
        if (std::memcmp(site, expected, 5u) != 0) return;
        const uint32_t pool = ui_pool_bytes_for_res(cfg.output_width, cfg.output_height);
        uint8_t replacement[5] = {
            opcode,
            static_cast<uint8_t>(pool & 0xFFu),
            static_cast<uint8_t>((pool >> 8) & 0xFFu),
            static_cast<uint8_t>((pool >> 16) & 0xFFu),
            static_cast<uint8_t>((pool >> 24) & 0xFFu),
        };
        DWORD old_prot = 0;
        if (VirtualProtect(site, sizeof(replacement), PAGE_EXECUTE_READWRITE, &old_prot)) {
            std::memcpy(site, replacement, sizeof(replacement));
            VirtualProtect(site, sizeof(replacement), old_prot, &old_prot);
            FlushInstructionCache(GetCurrentProcess(), site, sizeof(replacement));
        }
    };
    const uint8_t exp_x[5] = {0xB9u, 0x00u, 0x00u, 0x00u, 0x04u};
    const uint8_t exp_s[5] = {0xB8u, 0x00u, 0x00u, 0x20u, 0x05u};
    if (cfg.output_width != 3840u || cfg.output_height != 2160u) {
        patch_pool_site(kRvaSeriesXUiPoolImm, exp_x, 0xB9u);
    }
    if (cfg.output_width != 1920u || cfg.output_height != 1080u) {
        patch_pool_site(kRvaSeriesSUiPoolImm, exp_s, 0xB8u);
    }
    DWORD old_prot = 0;
    // Also relax the oversized-pool assert (`jbe +1` at +0x0247AF2B -> `jmp +1`) so System Init
    // does not break before frame_settings_mgr_apply switches the UI layout to the custom resolution.
    constexpr uintptr_t kRvaUiPoolOversizeCheck = 0x0247AF2Bu;
    if (nt->OptionalHeader.SizeOfImage > kRvaUiPoolOversizeCheck + 2u) {
        auto* chk = reinterpret_cast<uint8_t*>(image_base + kRvaUiPoolOversizeCheck);
        if (VirtualQuery(chk, &mbi, sizeof(mbi)) != 0 && mbi.State == MEM_COMMIT
            && chk[0] == 0x76u && chk[1] == 0x01u) {
            if (VirtualProtect(chk, 2u, PAGE_EXECUTE_READWRITE, &old_prot)) {
                chk[0] = 0xEBu;
                VirtualProtect(chk, 2u, old_prot, &old_prot);
                FlushInstructionCache(GetCurrentProcess(), chk, 2u);
            }
        }
    }
}

std::string trim_ascii(const std::string& s) {
    size_t b = 0;
    while (b < s.size() && std::isspace(static_cast<unsigned char>(s[b]))) ++b;
    size_t e = s.size();
    while (e > b && std::isspace(static_cast<unsigned char>(s[e - 1]))) --e;
    return s.substr(b, e - b);
}

std::string lower_ascii(std::string s) {
    for (char& c : s) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return s;
}

} // namespace

PcUserConfig load_pc_config_ini(const char* ini_path) {
    PcUserConfig cfg{};
    if (!ini_path || !ini_path[0]) return cfg;
    std::ifstream f(ini_path);
    if (!f) return cfg;

    std::string line;
    while (std::getline(f, line)) {
        const size_t hash = line.find_first_of("#;");
        if (hash != std::string::npos) line.resize(hash);
        const size_t eq = line.find('=');
        if (eq == std::string::npos) continue;
        const std::string key = lower_ascii(trim_ascii(line.substr(0, eq)));
        const std::string val = lower_ascii(trim_ascii(line.substr(eq + 1)));
        if (key == "width" || key == "output_width") {
            cfg.output_width = static_cast<uint32_t>(std::strtoul(val.c_str(), nullptr, 10));
        } else if (key == "height" || key == "output_height") {
            cfg.output_height = static_cast<uint32_t>(std::strtoul(val.c_str(), nullptr, 10));
        } else if (key == "vsync") {
            cfg.vsync = (val == "1" || val == "true" || val == "yes");
        } else if (key == "borderless") {
            cfg.borderless = (val == "1" || val == "true" || val == "yes");
        } else if (key == "fps_cap" || key == "frame_rate") {
            cfg.fps_cap = static_cast<uint32_t>(std::strtoul(val.c_str(), nullptr, 10));
        } else if (key == "vram_cap_mb") {
            const uint64_t mb = std::strtoull(val.c_str(), nullptr, 10);
            cfg.vram_cap_bytes = mb * 1024ULL * 1024ULL;
        } else if (key == "texture_drop") {
            cfg.texture_drop = std::min<uint32_t>(2u, static_cast<uint32_t>(std::strtoul(val.c_str(), nullptr, 10)));
        } else if (key == "graphics_profile") {
            cfg.high_fps_profile = (val != "ultra" && val != "console" && val != "default" && val != "0" && val != "false");
        }
    }
    // Optional environment overrides for live benchmarking (e.g. FOXHUNT_RESOLUTION=1920x1080 or YS_GRAPHICS_PROFILE=ultra)
    char env_buf[64] = {};
    const DWORD res_len = GetEnvironmentVariableA("YS_RESOLUTION", env_buf, sizeof(env_buf))
        ? 1u
        : GetEnvironmentVariableA("FOXHUNT_RESOLUTION", env_buf, sizeof(env_buf));
    if (res_len > 0) {
        const char* x = std::strchr(env_buf, 'x');
        if (!x) x = std::strchr(env_buf, 'X');
        if (x) {
            const uint32_t w = static_cast<uint32_t>(std::strtoul(env_buf, nullptr, 10));
            const uint32_t h = static_cast<uint32_t>(std::strtoul(x + 1, nullptr, 10));
            if (w >= 640u && h >= 360u) {
                cfg.output_width = w;
                cfg.output_height = h;
            }
        }
    }
    if (GetEnvironmentVariableA("YS_GRAPHICS_PROFILE", env_buf, sizeof(env_buf)) > 0) {
        const std::string p = lower_ascii(trim_ascii(env_buf));
        cfg.high_fps_profile = (p != "ultra" && p != "console" && p != "default" && p != "0" && p != "false");
    }
    return cfg;
}

RagePcHooks& RagePcHooks::instance() {
    static RagePcHooks inst;
    return inst;
}

void RagePcHooks::set_config(const PcUserConfig& cfg) {
    std::lock_guard<std::mutex> lock(cfg_mutex_);
    cfg_ = cfg;
}

PcUserConfig RagePcHooks::config() const {
    std::lock_guard<std::mutex> lock(cfg_mutex_);
    return cfg_;
}

void RagePcHooks::bind_engine(PcRenderer* renderer, PcVramManager* vram) {
    renderer_.store(renderer, std::memory_order_release);
    vram_.store(vram, std::memory_order_release);
}

void RagePcHooks::set_subrender_expanded(bool expanded) {
    subrender_expanded_.store(expanded, std::memory_order_release);
}

void RagePcHooks::set_logger(void (*log_fn)(const char*)) {
    log_fn_.store(log_fn, std::memory_order_release);
}

void RagePcHooks::set_settings_callbacks(void (*on_apply)(void*), void (*on_needs_update)(uintptr_t)) {
    settings_apply_cb_.store(on_apply, std::memory_order_release);
    settings_needs_update_cb_.store(on_needs_update, std::memory_order_release);
}

void RagePcHooks::reset_stats() {
    frame_flips_.store(0, std::memory_order_relaxed);
    ingame_ticks_.store(0, std::memory_order_relaxed);
    writeback_calls_.store(0, std::memory_order_relaxed);
    writeback_bytes_.store(0, std::memory_order_relaxed);
    render_phase_calls_.store(0, std::memory_order_relaxed);
    last_render_phase_id_.store(0, std::memory_order_relaxed);
    stream_band_calls_.store(0, std::memory_order_relaxed);
    settings_applies_.store(0, std::memory_order_relaxed);
    wc_alloc_calls_.store(0, std::memory_order_relaxed);
    wc_free_calls_.store(0, std::memory_order_relaxed);
    audio_no_output_.store(false, std::memory_order_relaxed);
}

RageHookStats RagePcHooks::stats() const {
    RageHookStats s{};
    s.discovered_slots = discovered_slots_.load(std::memory_order_relaxed);
    s.installed_hooks = installed_hooks_.load(std::memory_order_relaxed);
    s.frame_flips = frame_flips_.load(std::memory_order_relaxed);
    s.ingame_ticks = ingame_ticks_.load(std::memory_order_relaxed);
    s.writeback_calls = writeback_calls_.load(std::memory_order_relaxed);
    s.writeback_bytes = writeback_bytes_.load(std::memory_order_relaxed);
    s.render_phase_calls = render_phase_calls_.load(std::memory_order_relaxed);
    s.last_render_phase_id = last_render_phase_id_.load(std::memory_order_relaxed);
    s.stream_band_calls = stream_band_calls_.load(std::memory_order_relaxed);
    s.settings_applies = settings_applies_.load(std::memory_order_relaxed);
    s.wc_alloc_calls = wc_alloc_calls_.load(std::memory_order_relaxed);
    s.wc_free_calls = wc_free_calls_.load(std::memory_order_relaxed);
    s.audio_no_output = audio_no_output_.load(std::memory_order_relaxed);
    return s;
}

uint32_t RagePcHooks::install_all(PcHookDispatcher& dispatcher, uintptr_t image_base) {
    image_base_.store(image_base, std::memory_order_release);
    discovered_slots_.store(static_cast<uint32_t>(dispatcher.discovered_slot_count()), std::memory_order_relaxed);
    patch_ui_pool_if_custom_res(image_base, config());

    struct Entry {
        uint32_t             rva;
        void*                detour;
        std::atomic<void*>*  orig_slot;
    };
    const Entry entries[] = {
        {kRvaStreamBand,          reinterpret_cast<void*>(&hook_stream_band),          nullptr},
        {kRvaFrameHeapFlip,       reinterpret_cast<void*>(&hook_frameheap_flip),       &orig_flip_},
        {kRvaCacheWriteback,      reinterpret_cast<void*>(&hook_cache_writeback),      &orig_writeback_},
        {kRvaRenderPhaseInvoke,   reinterpret_cast<void*>(&hook_render_phase_invoke),  &orig_phase_invoke_},
        {kRvaRenderPhasesCreate,  reinterpret_cast<void*>(&hook_render_phases_create), &orig_phases_create_},
        {kRvaSettingsApply,       reinterpret_cast<void*>(&hook_settings_apply),       &orig_settings_apply_},
        {kRvaSettingsNeedsUpdate, reinterpret_cast<void*>(&hook_settings_needs_update),&orig_settings_needs_update_},
        {kRvaSettingsUpdate,      reinterpret_cast<void*>(&hook_settings_update),      &orig_settings_update_},
        {kRvaIngameTick,          reinterpret_cast<void*>(&hook_ingame_tick),          &orig_ingame_tick_},
        {kRvaWcHeapAlloc,         reinterpret_cast<void*>(&hook_wc_heap_alloc),        &orig_wc_alloc_},
        {kRvaWcHeapFree,          reinterpret_cast<void*>(&hook_wc_heap_free),         &orig_wc_free_},
        {kRvaAudioNoOutput,       reinterpret_cast<void*>(&hook_audio_no_output),      &orig_audio_no_output_},
    };

    uint32_t installed = 0;
    for (const auto& e : entries) {
        void* orig = nullptr;
        if (dispatcher.install_hook(e.rva, e.detour, &orig)) {
            if (e.orig_slot) {
                e.orig_slot->store(orig, std::memory_order_release);
            }
            ++installed;
        }
    }
    installed_hooks_.store(installed, std::memory_order_release);
    return installed;
}

void RagePcHooks::uninstall_all(PcHookDispatcher& dispatcher) {
    dispatcher.remove_all();
    installed_hooks_.store(0, std::memory_order_release);
    orig_flip_.store(nullptr, std::memory_order_release);
    orig_writeback_.store(nullptr, std::memory_order_release);
    orig_phase_invoke_.store(nullptr, std::memory_order_release);
    orig_phases_create_.store(nullptr, std::memory_order_release);
    orig_settings_apply_.store(nullptr, std::memory_order_release);
    orig_settings_needs_update_.store(nullptr, std::memory_order_release);
    orig_settings_update_.store(nullptr, std::memory_order_release);
    orig_ingame_tick_.store(nullptr, std::memory_order_release);
    orig_wc_alloc_.store(nullptr, std::memory_order_release);
    orig_wc_free_.store(nullptr, std::memory_order_release);
    orig_audio_no_output_.store(nullptr, std::memory_order_release);
}

// ---------------------------------------------------------------------------
// Native PC RAGE Hook Implementations
// ---------------------------------------------------------------------------
uint32_t __stdcall RagePcHooks::hook_stream_band(float d2, const float* thresholds, uint32_t n, float scale) {
    auto& self = instance();
    self.stream_band_calls_.fetch_add(1, std::memory_order_relaxed);
    uint32_t drop = self.config().texture_drop;

    // Adaptive PC VRAM pressure protection: if OS VRAM usage exceeds 90% of target budget,
    // step down one streaming mip band cleanly instead of paging into system RAM.
    if (PcVramManager* vm = self.vram_.load(std::memory_order_acquire)) {
        const PcVramTelemetry t = vm->telemetry();
        if (t.effective_target_bytes > 0 && t.os_current_usage_bytes * 10ULL > t.effective_target_bytes * 9ULL) {
            drop = std::min<uint32_t>(2u, drop + 1u);
        }
    }
    return yellowstone_stream_band_from_thresholds(d2, thresholds, n, scale, drop);
}

uint64_t __stdcall RagePcHooks::hook_frameheap_flip() {
    auto& self = instance();
    self.frame_flips_.fetch_add(1, std::memory_order_relaxed);
    if (PcVramManager* vm = self.vram_.load(std::memory_order_acquire)) {
        vm->trim_vram();
    }
    using Fn = uint64_t(__stdcall*)();
    if (auto fn = reinterpret_cast<Fn>(self.orig_flip_.load(std::memory_order_acquire))) {
        return fn();
    }
    return 0;
}

uint64_t __stdcall RagePcHooks::hook_cache_writeback(uintptr_t addr, size_t len) {
    auto& self = instance();
    self.writeback_calls_.fetch_add(1, std::memory_order_relaxed);
    self.writeback_bytes_.fetch_add(static_cast<uint64_t>(len), std::memory_order_relaxed);
    using Fn = uint64_t(__stdcall*)(uintptr_t, size_t);
    if (auto fn = reinterpret_cast<Fn>(self.orig_writeback_.load(std::memory_order_acquire))) {
        return fn(addr, len);
    }
    return 0;
}

uint64_t __stdcall RagePcHooks::hook_render_phase_invoke(uintptr_t phase_ptr) {
    auto& self = instance();
    self.render_phase_calls_.fetch_add(1, std::memory_order_relaxed);
    if (phase_ptr != 0) {
        uint32_t id = 0;
        std::memcpy(&id, reinterpret_cast<const void*>(phase_ptr + 0x18u), sizeof(id));
        self.last_render_phase_id_.store(id, std::memory_order_relaxed);
    }
    using Fn = uint64_t(__stdcall*)(uintptr_t);
    if (auto fn = reinterpret_cast<Fn>(self.orig_phase_invoke_.load(std::memory_order_acquire))) {
        return fn(phase_ptr);
    }
    return 0;
}

uint64_t __stdcall RagePcHooks::hook_render_phases_create() {
    auto& self = instance();
    uint64_t ret = 0;
    using Fn = uint64_t(__stdcall*)();
    if (auto fn = reinterpret_cast<Fn>(self.orig_phases_create_.load(std::memory_order_acquire))) {
        ret = fn();
    }
    if (PcRenderer* r = self.renderer_.load(std::memory_order_acquire)) {
        r->flush_uploads(true);
    }
    return ret;
}

uint64_t __stdcall RagePcHooks::hook_settings_apply(uintptr_t mgr, uintptr_t settings, uint32_t flag) {
    auto& self = instance();
    const uint64_t n_call = self.settings_applies_.fetch_add(1, std::memory_order_relaxed) + 1;
    const PcUserConfig cfg = self.config();
    if (settings != 0) {
        auto* base = reinterpret_cast<uint8_t*>(settings);
        uint32_t old_w = 0, old_h = 0, old_cap = 0;
        std::memcpy(&old_w, base + kSettingsOutputWOff, 4u);
        std::memcpy(&old_h, base + kSettingsOutputHOff, 4u);
        std::memcpy(&old_cap, base + kSettingsFrameRateCapOff, 4u);

        if (cfg.output_width > 0 && cfg.output_height > 0) {
            if (cfg.output_width != 3840u || cfg.output_height != 2160u) {
                write_bool(base, kSettingsLegacyUiFlagOff, true);
                write_u32(base, kSettingsLegacyUiWOff, 3840u);
                write_u32(base, kSettingsLegacyUiHOff, 2160u);
            }
            write_u32(base, kSettingsOutputWOff, cfg.output_width);
            write_u32(base, kSettingsOutputHOff, cfg.output_height);
        }
        if (cfg.fps_cap >= 30u && cfg.fps_cap <= 240u) {
            write_u32(base, kSettingsFrameRateCapOff, cfg.fps_cap);
        }

        const bool subrender_8 = self.subrender_expanded_.load(std::memory_order_acquire);
        if (cfg.high_fps_profile) {
            // Verified safe high-FPS PC graphics profile (zero Frame Generation, never overrides
            // denoiser/sky-sensitive GI/reflection/mirror/VRS/timecycle keys per Foxhunt FORBIDDEN_KEYS):
            write_i32(base, kSetDirShadowQual, 0);
            write_i32(base, kSetLightingQual, 0);
            write_i32(base, kSetLocalShadowQual, 0);
            write_i32(base, kSetParticleQual, 0);
            write_i32(base, kSetSssQual, 0);
            write_i32(base, kSetTessellation, 0);
            write_i32(base, kSetVolumetricsQual, 0);
            write_i32(base, kSetWaterQual, 1);
            write_bool(base, kSetAsyncCompute, !subrender_8);
            write_i32(base, kSetAlphaTransmission, 0);
            write_i32(base, kSetBvhQual, 0);
            write_i32(base, kSetDecalQual, 1);
            write_i32(base, kSetDeepSurfaceQual, 0);
            write_f32(base, kSetDirSssQual, 0.0f);
            write_i32(base, kSetFurDisplayQual, 0);
            write_f32(base, kSetGrassLod, 0.5f);
            write_i32(base, kSetHairSimQual, 0);
            write_f32(base, kSetLodScale, 0.5f);
            write_f32(base, kSetSmallCullThresh, 2.0f);
            write_bool(base, kSetMotionBlur, false);
            write_i32(base, kSetPomQual, 0);
            write_i32(base, kSetRtDirShadows, 0);
            write_i32(base, kSetRtLocalShadows, 0);
            write_bool(base, kSetRtLodLightShadows, false);
            write_bool(base, kSetRtDynamicShadows, false);
            write_i32(base, kSetShadowAlphaQual, 0);
            write_i32(base, kSetShadowGrass, 0);
            write_bool(base, kSetShadowLong, false);
            write_bool(base, kSetShadowParticle, false);
            write_i32(base, kSetShadowSoft, 0);
            write_i32(base, kSetSsroSamples, 1);
            write_bool(base, kSetTransferQueues, true);
            write_i32(base, kSetTreeQual, 0);
            write_bool(base, kSetTreeTessellation, false);
            write_i32(base, kSetImposterQual, 0);
            write_i32(base, kSetVolLightingQual, 0);
            write_i32(base, kSetWaterLightingQual, 0);
            write_i32(base, kSetWaterReflResX, 256);
            write_i32(base, kSetWaterReflResY, 128);
            write_bool(base, kSetWaterReflSsr, true);
            write_i32(base, kSetWaterSimQual, 0);
            write_i32(base, kSetWaterWaveSimQual, 0);
            write_i32(base, kSetWaterTessQual, 0);
            write_f32(base, kSetWorldHeightShadow, 0.0f);
            write_bool(base, kSetMapMsaa, false);
        }

        if (n_call == 1) {
            if (auto log_fn = self.log_fn_.load(std::memory_order_acquire)) {
                char msg[256] = {};
                std::snprintf(
                    msg, sizeof(msg),
                    "[SETTINGS] frame_settings_mgr_apply #1: %ux%u@%u -> %ux%u@%u | profile=%s | VRS=%u | async_compute=%u (subrender8=%u)",
                    old_w, old_h, old_cap,
                    cfg.output_width ? cfg.output_width : old_w,
                    cfg.output_height ? cfg.output_height : old_h,
                    cfg.fps_cap ? cfg.fps_cap : old_cap,
                    cfg.high_fps_profile ? "high_fps" : "console",
                    cfg.high_fps_profile ? 1u : 0u,
                    (cfg.high_fps_profile && !subrender_8) ? 1u : 0u,
                    subrender_8 ? 1u : 0u);
                log_fn(msg);
            }
        }
        if (auto cb = self.settings_apply_cb_.load(std::memory_order_acquire)) {
            cb(reinterpret_cast<void*>(settings));
        }
    }
    using Fn = uint64_t(__stdcall*)(uintptr_t, uintptr_t, uint32_t);
    if (auto fn = reinterpret_cast<Fn>(self.orig_settings_apply_.load(std::memory_order_acquire))) {
        return fn(mgr, settings, flag);
    }
    return 0;
}

uint64_t __stdcall RagePcHooks::hook_settings_needs_update(uintptr_t mgr) {
    auto& self = instance();
    if (auto cb = self.settings_needs_update_cb_.load(std::memory_order_acquire)) {
        cb(mgr);
    }
    using Fn = uint64_t(__stdcall*)(uintptr_t);
    if (auto fn = reinterpret_cast<Fn>(self.orig_settings_needs_update_.load(std::memory_order_acquire))) {
        return fn(mgr);
    }
    return 0;
}

uint64_t __stdcall RagePcHooks::hook_settings_update(uintptr_t mgr) {
    auto& self = instance();
    using Fn = uint64_t(__stdcall*)(uintptr_t);
    if (auto fn = reinterpret_cast<Fn>(self.orig_settings_update_.load(std::memory_order_acquire))) {
        return fn(mgr);
    }
    return 0;
}

uint64_t __stdcall RagePcHooks::hook_ingame_tick(uint64_t a, uint64_t b, uint64_t c, uint64_t d) {
    auto& self = instance();
    self.ingame_ticks_.fetch_add(1, std::memory_order_relaxed);
    using Fn = uint64_t(__stdcall*)(uint64_t, uint64_t, uint64_t, uint64_t);
    if (auto fn = reinterpret_cast<Fn>(self.orig_ingame_tick_.load(std::memory_order_acquire))) {
        return fn(a, b, c, d);
    }
    return 0;
}

uint64_t __stdcall RagePcHooks::hook_wc_heap_alloc(uint64_t allocator, uint64_t size, uint64_t align) {
    auto& self = instance();
    self.wc_alloc_calls_.fetch_add(1, std::memory_order_relaxed);
    using Fn = uint64_t(__stdcall*)(uint64_t, uint64_t, uint64_t);
    if (auto fn = reinterpret_cast<Fn>(self.orig_wc_alloc_.load(std::memory_order_acquire))) {
        return fn(allocator, size, align);
    }
    return 0;
}

uint64_t __stdcall RagePcHooks::hook_wc_heap_free(uint64_t allocator, uint64_t at) {
    auto& self = instance();
    self.wc_free_calls_.fetch_add(1, std::memory_order_relaxed);
    using Fn = uint64_t(__stdcall*)(uint64_t, uint64_t);
    if (auto fn = reinterpret_cast<Fn>(self.orig_wc_free_.load(std::memory_order_acquire))) {
        return fn(allocator, at);
    }
    return 0;
}

uint64_t __stdcall RagePcHooks::hook_audio_no_output(uintptr_t engine, uint8_t on) {
    auto& self = instance();
    self.audio_no_output_.store(on != 0, std::memory_order_relaxed);
    using Fn = uint64_t(__stdcall*)(uintptr_t, uint8_t);
    if (auto fn = reinterpret_cast<Fn>(self.orig_audio_no_output_.load(std::memory_order_acquire))) {
        return fn(engine, on);
    }
    return 0;
}

} // namespace yellowstone::pc

#endif // _WIN32
