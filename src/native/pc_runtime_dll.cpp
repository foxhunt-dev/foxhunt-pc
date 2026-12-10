// Yellowstone Native PC Engine Runtime (`yellowstone_pc.dll`)
// Single unified Windows PC runtime linking directly to native PC d3d12.dll, dxgi.dll,
// user32.dll, and kernel32.dll — zero console shim DLLs.

#include "yellowstone_pc_renderer.h"
#include "yellowstone_pc_presentation.h"
#include "yellowstone_pc_bridge.h"
#include "yellowstone_pc_audio.h"
#include "yellowstone_pc_platform.h"
#include "yellowstone_gpu_bridge.h"
#include "yellowstone_rage_hooks.h"
#include "yellowstone_recomp.h"

#ifdef _WIN32
#include <intrin.h>
#include <malloc.h>
#include <psapi.h>
#include <tlhelp32.h>
#include <atomic>
#include <cmath>
#include <cstdarg>
#include <cstdio>
#include <cstring>
#include <map>
#include <memory>
#include <mutex>
#include <unordered_map>
#include <vector>

extern "C" void pc_dump_all_threads_to_log();

namespace {

using namespace yellowstone::pc;

// ---------------------------------------------------------------------------
// Native PC Boot Trace & Unhandled Exception Crash Logger
// (Writes strictly to `<exe_dir>\yellowstone_pc_boot.log`, never into retail dir)
// ---------------------------------------------------------------------------
std::mutex g_log_mutex;
FILE*      g_boot_log = nullptr;
uintptr_t  g_host_base = 0;
uintptr_t  g_self_base = 0;

void boot_log_open(const char* log_path) {
    std::lock_guard<std::mutex> lock(g_log_mutex);
    if (!g_boot_log && log_path && log_path[0]) {
        fopen_s(&g_boot_log, log_path, "wb");
    }
}

void boot_logf(const char* fmt, ...) {
    std::lock_guard<std::mutex> lock(g_log_mutex);
    if (!g_boot_log) return;
    va_list ap;
    va_start(ap, fmt);
    std::vfprintf(g_boot_log, fmt, ap);
    va_end(ap);
    std::fputc('\n', g_boot_log);
    std::fflush(g_boot_log);
}

void boot_log_close() {
    std::lock_guard<std::mutex> lock(g_log_mutex);
    if (g_boot_log) {
        std::fflush(g_boot_log);
        std::fclose(g_boot_log);
        g_boot_log = nullptr;
    }
}

uint64_t caller_rva(void* ret_addr) {
    const uintptr_t p = reinterpret_cast<uintptr_t>(ret_addr);
    if (g_host_base != 0 && p >= g_host_base && p < g_host_base + 0x10000000ULL) {
        return static_cast<uint64_t>(p - g_host_base);
    }
    return static_cast<uint64_t>(p);
}

LONG WINAPI pc_unhandled_exception_filter(EXCEPTION_POINTERS* ep) {
    if (ep && ep->ExceptionRecord && ep->ContextRecord) {
        const auto* er = ep->ExceptionRecord;
        const auto* ctx = ep->ContextRecord;
        const uint64_t rip = ctx->Rip;
        const uint64_t rva = (g_host_base && rip >= g_host_base && rip < g_host_base + 0x10000000ULL)
            ? (rip - g_host_base)
            : 0ULL;
        char mod_name[MAX_PATH] = "<unknown>";
        HMODULE fault_mod = nullptr;
        if (GetModuleHandleExA(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                reinterpret_cast<LPCSTR>(rip),
                &fault_mod) && fault_mod) {
            GetModuleFileNameA(fault_mod, mod_name, MAX_PATH);
        }
        boot_logf(
            "[CRASH] Exception=0x%08lX RIP=0x%016llX (host+0x%08llX) Mod=%s FaultAddr=0x%016llX (op=%llu)",
            er->ExceptionCode,
            static_cast<unsigned long long>(rip),
            static_cast<unsigned long long>(rva),
            mod_name,
            er->NumberParameters >= 2 ? static_cast<unsigned long long>(er->ExceptionInformation[1]) : 0ULL,
            er->NumberParameters >= 1 ? static_cast<unsigned long long>(er->ExceptionInformation[0]) : 0ULL);
        boot_logf(
            "        RAX=0x%016llX RBX=0x%016llX RCX=0x%016llX RDX=0x%016llX",
            static_cast<unsigned long long>(ctx->Rax),
            static_cast<unsigned long long>(ctx->Rbx),
            static_cast<unsigned long long>(ctx->Rcx),
            static_cast<unsigned long long>(ctx->Rdx));
        boot_logf(
            "        R8 =0x%016llX R9 =0x%016llX RSP=0x%016llX RBP=0x%016llX",
            static_cast<unsigned long long>(ctx->R8),
            static_cast<unsigned long long>(ctx->R9),
            static_cast<unsigned long long>(ctx->Rsp),
            static_cast<unsigned long long>(ctx->Rbp));
        void* frames[12] = {};
        const USHORT nframes = RtlCaptureStackBackTrace(0, 12, frames, nullptr);
        for (USHORT i = 0; i < nframes; ++i) {
            const uintptr_t p = reinterpret_cast<uintptr_t>(frames[i]);
            HMODULE fm = nullptr;
            char fn[MAX_PATH] = "<unknown>";
            uintptr_t fbase = 0;
            if (GetModuleHandleExA(
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                    reinterpret_cast<LPCSTR>(p), &fm) && fm) {
                GetModuleFileNameA(fm, fn, MAX_PATH);
                fbase = reinterpret_cast<uintptr_t>(fm);
            }
            const char* base_name = std::strrchr(fn, '\\');
            boot_logf("        #%02u %s+0x%08llX (0x%016llX)",
                      static_cast<unsigned>(i),
                      base_name ? (base_name + 1) : fn,
                      static_cast<unsigned long long>(fbase ? (p - fbase) : p),
                      static_cast<unsigned long long>(p));
        }
        pc_dump_all_threads_to_log();
    }
    return EXCEPTION_EXECUTE_HANDLER;
}

std::mutex                            g_engine_mutex;
std::unique_ptr<PcRenderer>           g_renderer;
std::unique_ptr<PcDescriptorManager>  g_descriptors;
std::unique_ptr<PcResourceBridge>     g_bridge;
std::unique_ptr<PcSwapchainPresenter> g_presenter;
std::unique_ptr<PcInputEngine>        g_input;
std::unique_ptr<PcWasapiAudio>        g_audio;
std::unique_ptr<PcHookDispatcher>     g_hooks;

PcRenderer* ensure_renderer_locked(uint64_t vram_cap_bytes = 0) {
    if (!g_renderer) {
        auto r = std::make_unique<PcRenderer>();
        PcDeviceConfig cfg{};
        const PcUserConfig ucfg = RagePcHooks::instance().config();
        cfg.vram_budget_cap_bytes = vram_cap_bytes ? vram_cap_bytes : ucfg.vram_cap_bytes;
        if (r->initialize(cfg)) {
            auto d = std::make_unique<PcDescriptorManager>();
            if (d->initialize(r->device().device(), cfg.frame_latency)) {
                auto b = std::make_unique<PcResourceBridge>();
                if (b->initialize(r.get(), d.get())) {
                    g_bridge = std::move(b);
                }
                g_descriptors = std::move(d);
            }
            RagePcHooks::instance().bind_engine(r.get(), &r->vram());
            g_renderer = std::move(r);
        }
    }
    return g_renderer.get();
}

PcInputEngine* ensure_input_locked(HWND hwnd = nullptr) {
    if (!g_input) {
        auto inp = std::make_unique<PcInputEngine>();
        inp->initialize(hwnd);
        g_input = std::move(inp);
    }
    return g_input.get();
}

// ---------------------------------------------------------------------------
// Native PC Memory Helpers (Standard Win32 VirtualAlloc / _aligned_malloc)
// ---------------------------------------------------------------------------
constexpr uint64_t kAlignShift = 24;
constexpr uint64_t kAlloc32Bit = 1ULL << 33;

struct PcPhysSection {
    HANDLE handle = nullptr;
    size_t total_pages = 0;
    ~PcPhysSection() {
        if (handle) CloseHandle(handle);
    }
};

struct PcPhysPage {
    std::shared_ptr<PcPhysSection> section;
    size_t index = 0;
};

struct PcPhysView {
    size_t                         len = 0;
    std::shared_ptr<PcPhysSection> section;
    size_t                         start_index = 0;
};

using MapViewOfFile3Fn = PVOID(WINAPI*)(
    HANDLE, HANDLE, PVOID, ULONG64, SIZE_T, ULONG, ULONG, MEM_EXTENDED_PARAMETER*, ULONG);
using UnmapViewOfFile2Fn = BOOL(WINAPI*)(HANDLE, PVOID, ULONG);

constexpr size_t kPhysPageBytes = 65536u;
constexpr size_t kPhysFramesPerPage = 16u;

std::mutex                                  g_phys_mutex;
size_t                                      g_next_phys_page = 0x100000;
std::unordered_map<size_t, PcPhysPage>      g_phys_pages;
std::map<uintptr_t, PcPhysView>             g_phys_views;
std::atomic<size_t>                         g_transferred_bytes{0};

MapViewOfFile3Fn get_map_view3() {
    static MapViewOfFile3Fn fn = []() -> MapViewOfFile3Fn {
        HMODULE kb = GetModuleHandleA("kernelbase.dll");
        return kb ? reinterpret_cast<MapViewOfFile3Fn>(GetProcAddress(kb, "MapViewOfFile3")) : nullptr;
    }();
    return fn;
}

UnmapViewOfFile2Fn get_unmap_view2() {
    static UnmapViewOfFile2Fn fn = []() -> UnmapViewOfFile2Fn {
        HMODULE kb = GetModuleHandleA("kernelbase.dll");
        return kb ? reinterpret_cast<UnmapViewOfFile2Fn>(GetProcAddress(kb, "UnmapViewOfFile2")) : nullptr;
    }();
    return fn;
}

bool phys_map_run_locked(uintptr_t base, size_t len, const std::shared_ptr<PcPhysSection>& sec, size_t start_idx) {
    MapViewOfFile3Fn fn_map3 = get_map_view3();
    if (!fn_map3 || !sec || !sec->handle || len == 0) return false;

    auto try_map = [&]() -> void* {
        return fn_map3(
            sec->handle,
            GetCurrentProcess(),
            reinterpret_cast<PVOID>(base),
            static_cast<ULONG64>(start_idx) * kPhysPageBytes,
            len,
            MEM_REPLACE_PLACEHOLDER,
            PAGE_READWRITE,
            nullptr,
            0u);
    };

    void* mapped = try_map();
    if (reinterpret_cast<uintptr_t>(mapped) != base) {
        // Split surrounding placeholder around [base, base + len) and retry.
        VirtualFree(reinterpret_cast<PVOID>(base), len, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
        mapped = try_map();
    }
    if (reinterpret_cast<uintptr_t>(mapped) != base && len > kPhysPageBytes) {
        // Range may span multiple placeholders: split edges and coalesce.
        VirtualFree(reinterpret_cast<PVOID>(base), kPhysPageBytes, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
        VirtualFree(reinterpret_cast<PVOID>(base + len - kPhysPageBytes), kPhysPageBytes, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
        VirtualFree(reinterpret_cast<PVOID>(base), len, MEM_RELEASE | MEM_COALESCE_PLACEHOLDERS);
        mapped = try_map();
    }
    if (reinterpret_cast<uintptr_t>(mapped) != base && len > kPhysPageBytes) {
        // Fall back to mapping page by page.
        const size_t pages = len / kPhysPageBytes;
        for (size_t k = 0; k < pages; ++k) {
            if (!phys_map_run_locked(base + k * kPhysPageBytes, kPhysPageBytes, sec, start_idx + k)) {
                return false;
            }
        }
        return true;
    }
    if (reinterpret_cast<uintptr_t>(mapped) != base) {
        return false;
    }
    if (!VirtualAlloc(reinterpret_cast<PVOID>(base), len, MEM_COMMIT, PAGE_READWRITE)) {
        if (UnmapViewOfFile2Fn fn_unmap2 = get_unmap_view2()) {
            fn_unmap2(GetCurrentProcess(), mapped, MEM_PRESERVE_PLACEHOLDER);
        }
        return false;
    }
    g_phys_views[base] = PcPhysView{len, sec, start_idx};
    ys_gpu_notify_remapped(base, len);
    ys_gpu_notify_view_mapped(
        base, len,
        reinterpret_cast<uintptr_t>(sec->handle),
        static_cast<uint64_t>(start_idx) * kPhysPageBytes);
    return true;
}

void phys_unmap_range_locked(uintptr_t base, size_t len) {
    UnmapViewOfFile2Fn fn_unmap2 = get_unmap_view2();
    if (!fn_unmap2 || len == 0) return;
    const uintptr_t end = base + len;

    std::vector<std::pair<uintptr_t, PcPhysView>> overlapping;
    auto it = g_phys_views.upper_bound(base);
    if (it != g_phys_views.begin()) {
        auto prev = std::prev(it);
        if (prev->first + prev->second.len > base) it = prev;
    }
    while (it != g_phys_views.end() && it->first < end) {
        overlapping.emplace_back(it->first, it->second);
        it = g_phys_views.erase(it);
    }

    for (const auto& [vbase, view] : overlapping) {
        const uintptr_t vend = vbase + view.len;
        const uintptr_t gone_lo = (vbase > base) ? vbase : base;
        const uintptr_t gone_hi = (vend < end) ? vend : end;
        if (gone_hi > gone_lo) {
            ys_gpu_notify_remapped(gone_lo, gone_hi - gone_lo);
        }
        if (vbase < base) ys_gpu_notify_view_again(vbase, base - vbase);
        if (vend > end)   ys_gpu_notify_view_again(end, vend - end);
        fn_unmap2(GetCurrentProcess(), reinterpret_cast<PVOID>(vbase), MEM_PRESERVE_PLACEHOLDER);
        // Re-map surviving prefix and/or suffix of cut views.
        if (vbase < base) {
            const size_t keep_len = base - vbase;
            phys_map_run_locked(vbase, keep_len, view.section, view.start_index);
        }
        if (vend > end) {
            const size_t skip_pages = (end - vbase) / kPhysPageBytes;
            const size_t keep_len = vend - end;
            phys_map_run_locked(end, keep_len, view.section, view.start_index + skip_pages);
        }
    }
}

// ---------------------------------------------------------------------------
// Native PC Audio DSP (2048-pt FFT + AVX2-friendly SoA Partitioned Convolution)
// ---------------------------------------------------------------------------
constexpr size_t   kDspBlockSize  = 1024;
constexpr size_t   kDspFftSize    = 2048;
constexpr size_t   kDspHalfBins   = 1024;
constexpr uint32_t kDspFftLog2    = 11;
constexpr uint32_t kDspIrSentinel = 0xFFFFACE1u;
constexpr float    kDspIfftScale  = 2.0f / static_cast<float>(kDspFftSize);

struct ComplexF {
    float re;
    float im;
};

struct FftPlan {
    uint16_t bit_rev[kDspFftSize];
    std::vector<ComplexF> fwd_twiddles;
    std::vector<ComplexF> inv_twiddles;

    FftPlan() {
        for (size_t i = 0; i < kDspFftSize; ++i) {
            uint16_t v = static_cast<uint16_t>(i);
            uint16_t r = 0;
            for (uint32_t b = 0; b < kDspFftLog2; ++b) {
                r = static_cast<uint16_t>((r << 1) | (v & 1u));
                v >>= 1;
            }
            bit_rev[i] = r;
        }
        fwd_twiddles.reserve(kDspFftSize - 1);
        inv_twiddles.reserve(kDspFftSize - 1);
        constexpr double kPi = 3.14159265358979323846;
        for (uint32_t stage = 0; stage < kDspFftLog2; ++stage) {
            const size_t half = size_t{1} << stage;
            const double len = static_cast<double>(half << 1);
            for (size_t k = 0; k < half; ++k) {
                const double angle = 2.0 * kPi * static_cast<double>(k) / len;
                const float c = static_cast<float>(std::cos(angle));
                const float s = static_cast<float>(std::sin(angle));
                fwd_twiddles.push_back(ComplexF{c, -s});
                inv_twiddles.push_back(ComplexF{c, s});
            }
        }
    }
};

const FftPlan& dsp_fft_plan() {
    static const FftPlan plan;
    return plan;
}

void dsp_fft_inplace(ComplexF* buf, bool inverse) {
    const FftPlan& plan = dsp_fft_plan();
    for (size_t i = 0; i < kDspFftSize; ++i) {
        const size_t j = plan.bit_rev[i];
        if (i < j) {
            std::swap(buf[i], buf[j]);
        }
    }
    const ComplexF* tw_all = inverse ? plan.inv_twiddles.data() : plan.fwd_twiddles.data();
    for (uint32_t stage = 0; stage < kDspFftLog2; ++stage) {
        const size_t half = size_t{1} << stage;
        const size_t step = half << 1;
        const ComplexF* tw = tw_all + (half - 1);
        for (size_t bs = 0; bs < kDspFftSize; bs += step) {
            for (size_t k = 0; k < half; ++k) {
                const size_t i0 = bs + k;
                const size_t i1 = i0 + half;
                const ComplexF u = buf[i0];
                const ComplexF w = tw[k];
                const ComplexF b = buf[i1];
                const ComplexF t{b.re * w.re - b.im * w.im, b.re * w.im + b.im * w.re};
                buf[i0] = ComplexF{u.re + t.re, u.im + t.im};
                buf[i1] = ComplexF{u.re - t.re, u.im - t.im};
            }
        }
    }
}

#pragma pack(push, 1)
struct PcDspStreamDesc {
    uint32_t     kind;
    uint32_t     options;
    uint32_t     frames;
    uint32_t     channels;
    uint32_t     ir_floats;
    const float* ir;
};
#pragma pack(pop)

struct PcDspStatus {
    volatile uint32_t submitted;
    volatile uint32_t completed;
    volatile uint32_t reserved;
    volatile HRESULT  result;
};

struct PcDspCommand {
    float        gains[2];
    const float* input;
    float*       output;
    uint64_t     reserved;
};

struct PcDspConvState {
    std::vector<float> ir_re;
    std::vector<float> ir_im;
    std::vector<float> ring_re;
    std::vector<float> ring_im;
    size_t num_partitions = 0;
    size_t ring_head = 0;
    float  acc_re[kDspHalfBins] = {};
    float  acc_im[kDspHalfBins] = {};
    ComplexF fft_buf[kDspFftSize] = {};

    static std::unique_ptr<PcDspConvState> from_desc(const PcDspStreamDesc& d) {
        if (d.kind != 1u || d.channels != 1u || d.frames != kDspBlockSize || !d.ir) {
            return nullptr;
        }
        size_t npart = static_cast<size_t>(d.ir_floats) / kDspFftSize;
        if (npart == 0) return nullptr;
        uint32_t tail_bits = 0;
        std::memcpy(&tail_bits, d.ir + (npart - 1) * kDspFftSize, sizeof(uint32_t));
        if (tail_bits == kDspIrSentinel) {
            --npart;
        }
        if (npart == 0) return nullptr;

        auto st = std::make_unique<PcDspConvState>();
        st->num_partitions = npart;
        const size_t total = npart * kDspHalfBins;
        st->ir_re.resize(total);
        st->ir_im.resize(total);
        st->ring_re.assign(total, 0.0f);
        st->ring_im.assign(total, 0.0f);
        for (size_t p = 0; p < npart; ++p) {
            const float* part = d.ir + p * kDspFftSize;
            float* dst_re = st->ir_re.data() + p * kDspHalfBins;
            float* dst_im = st->ir_im.data() + p * kDspHalfBins;
            for (size_t b = 0; b < kDspHalfBins; ++b) {
                dst_re[b] = part[2 * b];
                dst_im[b] = part[2 * b + 1];
            }
        }
        return st;
    }

    void process(const float* in, float* out, const float gains[2]) {
        for (size_t i = 0; i < kDspBlockSize; ++i) {
            fft_buf[i] = ComplexF{in[i], 0.0f};
        }
        std::memset(fft_buf + kDspBlockSize, 0, kDspBlockSize * sizeof(ComplexF));
        dsp_fft_inplace(fft_buf, false);

        float* hr_head = ring_re.data() + ring_head * kDspHalfBins;
        float* hi_head = ring_im.data() + ring_head * kDspHalfBins;
        for (size_t b = 0; b < kDspHalfBins; ++b) {
            hr_head[b] = fft_buf[b].re;
            hi_head[b] = fft_buf[b].im;
        }

        std::memset(acc_re, 0, sizeof(acc_re));
        std::memset(acc_im, 0, sizeof(acc_im));
        for (size_t k = 0; k < num_partitions; ++k) {
            const size_t slot = (ring_head + num_partitions - k) % num_partitions;
            const float* xr = ring_re.data() + slot * kDspHalfBins;
            const float* xi = ring_im.data() + slot * kDspHalfBins;
            const float* hr = ir_re.data() + k * kDspHalfBins;
            const float* hi = ir_im.data() + k * kDspHalfBins;
            for (size_t b = 0; b < kDspHalfBins; ++b) {
                const float a = xr[b], bi = xi[b], c = hr[b], d = hi[b];
                acc_re[b] += a * c - bi * d;
                acc_im[b] += a * d + bi * c;
            }
        }
        ring_head = (ring_head + 1) % num_partitions;

        for (size_t b = 0; b < kDspHalfBins; ++b) {
            fft_buf[b] = ComplexF{acc_re[b], acc_im[b]};
        }
        fft_buf[kDspHalfBins] = ComplexF{0.0f, 0.0f};
        for (size_t b = 1; b < kDspHalfBins; ++b) {
            fft_buf[kDspFftSize - b] = ComplexF{fft_buf[b].re, -fft_buf[b].im};
        }
        dsp_fft_inplace(fft_buf, true);

        const float g0 = gains[0];
        const float g_step = (gains[1] - g0) / static_cast<float>(kDspBlockSize);
        for (size_t i = 0; i < kDspBlockSize; ++i) {
            const float gain = g0 + g_step * static_cast<float>(i);
            out[i] = fft_buf[kDspBlockSize + i].re * kDspIfftScale * gain;
        }
    }
};

struct PcDspInstance {
    uint32_t max_streams = 0;
    std::atomic<uint32_t> active{0};
};

struct PcDspStream {
    PcDspInstance* dsp = nullptr;
    uint32_t       frames = 0;
    uint32_t       channels = 0;
    std::unique_ptr<PcDspStatus> status;
    std::unique_ptr<PcDspConvState> conv;
};

} // namespace

// ===========================================================================
// Public Native PC Engine C ABI (Direct PC Port Interface)
// ===========================================================================
extern "C" {

struct YsPcGpuInfo {
    char     adapter_name[128];
    uint32_t vendor_id;
    uint32_t device_id;
    uint64_t dedicated_vram_bytes;
    uint64_t os_vram_budget_bytes;
    uint64_t os_vram_usage_bytes;
    uint32_t is_discrete_gpu;
    uint32_t tearing_supported;
    uint32_t shader_model;
    uint32_t raytracing_tier;
};

struct YsPcVramStats {
    uint64_t slab_committed_bytes;
    uint64_t slab_live_bytes;
    uint64_t upload_ring_bytes;
    uint64_t kept_cache_bytes;
    uint64_t kept_cache_cap_bytes;
    uint32_t active_slabs;
    uint32_t live_allocations;
    uint32_t kept_texture_count;
    uint64_t slabs_reclaimed_total;
    uint64_t kept_evictions_total;
};

BOOL __stdcall ys_pc_engine_init(uint64_t vram_budget_cap_bytes) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    return ensure_renderer_locked(vram_budget_cap_bytes) != nullptr ? TRUE : FALSE;
}

void __stdcall ys_pc_engine_shutdown(void) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    RagePcHooks::instance().bind_engine(nullptr, nullptr);
    if (g_hooks) {
        RagePcHooks::instance().uninstall_all(*g_hooks);
        g_hooks.reset();
    }
    g_audio.reset();
    g_input.reset();
    g_presenter.reset();
    g_bridge.reset();
    g_descriptors.reset();
    g_renderer.reset();
}

BOOL __stdcall ys_pc_audio_start(uint32_t ring_capacity_frames) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    if (!g_audio) {
        g_audio = std::make_unique<PcWasapiAudio>();
    }
    return g_audio->start(ring_capacity_frames ? ring_capacity_frames : 16384u) ? TRUE : FALSE;
}

void __stdcall ys_pc_audio_stop(void) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    if (g_audio) {
        g_audio->stop();
    }
}

uint32_t __stdcall ys_pc_audio_submit_pcm(const float* interleaved_lr, uint32_t frame_count) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    if (!g_audio || !g_audio->is_running()) return 0u;
    return g_audio->submit_stereo_f32(interleaved_lr, frame_count);
}

BOOL __stdcall ys_pc_audio_stats(PcAudioStats* out_stats) {
    if (!out_stats) return FALSE;
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    if (!g_audio) {
        std::memset(out_stats, 0, sizeof(*out_stats));
        return TRUE;
    }
    *out_stats = g_audio->stats();
    return TRUE;
}

BOOL __stdcall ys_pc_bridge_stats(PcBridgeStats* out_stats) {
    if (!out_stats) return FALSE;
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    if (!g_bridge) {
        *out_stats = PcBridgeStats{};
        return TRUE;
    }
    *out_stats = g_bridge->stats();
    return TRUE;
}

BOOL __stdcall ys_pc_input_poll(PcInputSnapshot* out_snap, uint32_t user_index) {
    if (!out_snap) return FALSE;
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    PcInputEngine* inp = ensure_input_locked(g_presenter ? g_presenter->hwnd() : nullptr);
    if (!inp) return FALSE;
    inp->poll(*out_snap, user_index);
    return TRUE;
}

BOOL __stdcall ys_pc_input_set_rumble(uint32_t user_index, float left_motor, float right_motor) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    PcInputEngine* inp = ensure_input_locked(g_presenter ? g_presenter->hwnd() : nullptr);
    return (inp && inp->set_rumble(user_index, left_motor, right_motor)) ? TRUE : FALSE;
}

BOOL __stdcall ys_pc_load_config(const char* ini_path) {
    if (!ini_path || !ini_path[0]) return FALSE;
    const PcUserConfig cfg = load_pc_config_ini(ini_path);
    RagePcHooks::instance().set_config(cfg);
    return TRUE;
}

uint32_t __stdcall ys_pc_install_rage_hooks(void) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    if (!g_hooks) {
        g_hooks = std::make_unique<PcHookDispatcher>();
    }
    HMODULE host = GetModuleHandleW(nullptr);
    if (!g_hooks->discover_from_module(host)) {
        return 0u;
    }
    return RagePcHooks::instance().install_all(*g_hooks, reinterpret_cast<uintptr_t>(host));
}

BOOL __stdcall ys_pc_query_rage_hook_stats(RageHookStats* out_stats) {
    if (!out_stats) return FALSE;
    *out_stats = RagePcHooks::instance().stats();
    return TRUE;
}

BOOL __stdcall ys_pc_window_create(uint32_t width, uint32_t height, BOOL hidden, const char* title) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    PcRenderer* r = ensure_renderer_locked();
    if (!r || !g_descriptors) return FALSE;
    auto pres = std::make_unique<PcSwapchainPresenter>();
    PcSwapchainConfig cfg{};
    cfg.width = width ? width : 1280u;
    cfg.height = height ? height : 720u;
    cfg.hidden = (hidden != FALSE);
    if (title && title[0]) cfg.title = title;
    if (!pres->initialize(&r->device(), &r->vram(), g_descriptors.get(), cfg)) {
        return FALSE;
    }
    g_presenter = std::move(pres);
    return TRUE;
}

BOOL __stdcall ys_pc_present_clear_frame(float r_col, float g_col, float b_col, float a_col) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    if (!g_presenter) return FALSE;
    if (!g_presenter->pump_messages()) return FALSE;
    PcFrameContext fc{};
    if (!g_presenter->begin_frame(fc)) return FALSE;
    const float clear_color[4] = {r_col, g_col, b_col, a_col};
    fc.cmd_list->ClearRenderTargetView(fc.rtv, clear_color, 0, nullptr);
    return g_presenter->end_frame_and_present(fc) ? TRUE : FALSE;
}

uint32_t __stdcall ys_pc_discover_recomp_hooks(void) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    if (!g_hooks) {
        g_hooks = std::make_unique<PcHookDispatcher>();
    }
    if (!g_hooks->discover_from_module(nullptr)) {
        return 0u;
    }
    return static_cast<uint32_t>(g_hooks->discovered_slot_count());
}

BOOL __stdcall ys_pc_query_gpu_info(YsPcGpuInfo* out_info) {
    if (!out_info) return FALSE;
    std::memset(out_info, 0, sizeof(*out_info));
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    PcRenderer* r = ensure_renderer_locked();
    if (!r) return FALSE;
    const PcGpuCapabilities& c = r->device().caps();
    const size_t ncopy = (c.adapter_name.size() < sizeof(out_info->adapter_name) - 1)
        ? c.adapter_name.size()
        : (sizeof(out_info->adapter_name) - 1);
    std::memcpy(out_info->adapter_name, c.adapter_name.data(), ncopy);
    out_info->adapter_name[ncopy] = '\0';
    out_info->vendor_id = c.vendor_id;
    out_info->device_id = c.device_id;
    out_info->dedicated_vram_bytes = c.dedicated_vram_bytes;
    r->device().query_vram_usage(out_info->os_vram_budget_bytes, out_info->os_vram_usage_bytes);
    out_info->is_discrete_gpu = c.is_discrete_gpu ? 1u : 0u;
    out_info->tearing_supported = c.tearing_supported ? 1u : 0u;
    out_info->shader_model = c.shader_model;
    out_info->raytracing_tier = c.raytracing_tier;
    return TRUE;
}

BOOL __stdcall ys_pc_query_vram_telemetry(YsPcVramStats* out_stats) {
    if (!out_stats) return FALSE;
    std::memset(out_stats, 0, sizeof(*out_stats));
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    PcRenderer* r = ensure_renderer_locked();
    if (!r) return FALSE;
    const PcVramTelemetry t = r->vram().telemetry();
    out_stats->slab_committed_bytes = t.slab_committed_bytes;
    out_stats->slab_live_bytes = t.slab_live_bytes;
    out_stats->upload_ring_bytes = t.upload_ring_bytes;
    out_stats->kept_cache_bytes = t.kept_cache_bytes;
    out_stats->kept_cache_cap_bytes = t.kept_cache_cap_bytes;
    out_stats->active_slabs = t.active_slabs;
    out_stats->live_allocations = t.live_allocations;
    out_stats->kept_texture_count = t.kept_texture_count;
    out_stats->slabs_reclaimed_total = t.slabs_reclaimed_total;
    out_stats->kept_evictions_total = t.kept_evictions_total;
    return TRUE;
}

uint32_t __stdcall ys_pc_trim_vram(uint32_t max_evictions) {
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    PcRenderer* r = ensure_renderer_locked();
    if (!r) return 0u;
    return r->vram().trim_vram(std::chrono::steady_clock::now(), max_evictions);
}

// ===========================================================================
// Unified Native PC Entry Bindings (replaces legacy PE imports directly)
// ===========================================================================
extern "C" void* __stdcall XMemAlloc(size_t size, uint64_t attributes);
extern "C" void  __stdcall XMemFree(void* address, uint64_t attributes);

static void gpu_bridge_log_cb(const char* msg) {
    if (msg) boot_logf("%s", msg);
}

void pc_dump_all_threads_to_log() {
    const DWORD self_tid = GetCurrentThreadId();
    const DWORD pid = GetCurrentProcessId();
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
    if (snap == INVALID_HANDLE_VALUE) return;
    THREADENTRY32 te{};
    te.dwSize = sizeof(te);
    boot_logf("[THREADS] === Live Thread Snapshot (self_tid=%lu) ===", static_cast<unsigned long>(self_tid));
    if (Thread32First(snap, &te)) {
        do {
            if (te.th32OwnerProcessID != pid || te.th32ThreadID == self_tid) continue;
            HANDLE th = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, FALSE, te.th32ThreadID);
            if (!th) continue;
            if (SuspendThread(th) != static_cast<DWORD>(-1)) {
                CONTEXT ctx{};
                ctx.ContextFlags = CONTEXT_CONTROL | CONTEXT_INTEGER;
                if (GetThreadContext(th, &ctx)) {
                    auto fmt_addr = [](uintptr_t p, char* out, size_t n) {
                        HMODULE fm = nullptr;
                        char fn[MAX_PATH] = "<unknown>";
                        if (GetModuleHandleExA(
                                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                                reinterpret_cast<LPCSTR>(p), &fm) && fm) {
                            GetModuleFileNameA(fm, fn, MAX_PATH);
                            const char* bn = std::strrchr(fn, '\\');
                            std::snprintf(out, n, "%s+0x%08llX", bn ? bn + 1 : fn,
                                          static_cast<unsigned long long>(p - reinterpret_cast<uintptr_t>(fm)));
                        } else {
                            std::snprintf(out, n, "0x%016llX", static_cast<unsigned long long>(p));
                        }
                    };
                    char rip_s[128] = {};
                    fmt_addr(static_cast<uintptr_t>(ctx.Rip), rip_s, sizeof(rip_s));
                    // Scan top 64 qwords of stack for return addresses inside game_pc_native.exe or yellowstone_pc.dll
                    std::string stack_hits;
                    const uintptr_t sp = static_cast<uintptr_t>(ctx.Rsp);
                    MEMORY_BASIC_INFORMATION mbi{};
                    if (VirtualQuery(reinterpret_cast<LPCVOID>(sp), &mbi, sizeof(mbi)) != 0 && mbi.State == MEM_COMMIT) {
                        const uintptr_t limit = reinterpret_cast<uintptr_t>(mbi.BaseAddress) + mbi.RegionSize;
                        const size_t max_q = std::min<size_t>(96u, (limit - sp) / 8u);
                        int hits = 0;
                        for (size_t i = 0; i < max_q && hits < 8; ++i) {
                            const uintptr_t val = reinterpret_cast<const uintptr_t*>(sp)[i];
                            if ((g_host_base && val >= g_host_base + 0x1000 && val < g_host_base + 0x07000000ULL)
                                || (g_self_base && val >= g_self_base + 0x1000 && val < g_self_base + 0x01000000ULL)) {
                                char s[128] = {};
                                fmt_addr(val, s, sizeof(s));
                                if (!stack_hits.empty()) stack_hits += " <- ";
                                stack_hits += s;
                                ++hits;
                            }
                        }
                    }
                    if (!stack_hits.empty() || std::strstr(rip_s, "game_pc_native") || std::strstr(rip_s, "yellowstone_pc")) {
                        boot_logf("[THREADS] tid=%5lu RIP=%-32s | %s",
                                  static_cast<unsigned long>(te.th32ThreadID), rip_s, stack_hits.c_str());
                    }
                }
                ResumeThread(th);
            }
            CloseHandle(th);
        } while (Thread32Next(snap, &te));
    }
    CloseHandle(snap);
    if (g_host_base) {
        const auto* base = reinterpret_cast<const uint8_t*>(g_host_base);
        const int32_t ba0 = *reinterpret_cast<const int32_t*>(base + 0x078ACBA0u);
        const uintptr_t p190 = *reinterpret_cast<const uintptr_t*>(base + 0x078AC9C8u + 0x190u);
        int32_t cur_idx = -1;
        if (p190 >= 0x10000u && p190 < 0x0000800000000000ULL) {
            cur_idx = *reinterpret_cast<const int32_t*>(p190);
        }
        const double qpc_scale = *reinterpret_cast<const double*>(base + 0x071B6368u);
        const uint32_t t_c8 = *reinterpret_cast<const uint32_t*>(base + 0x078AC9C8u + 0x1C8u);
        const uint32_t t_d0 = *reinterpret_cast<const uint32_t*>(base + 0x078AC9C8u + 0x1D0u);
        boot_logf("[BOOT-STATE] 0x078ACBA0=%d p190=0x%llX cur_idx=%d qpc_scale=%.12g c8=%u d0=%u",
                  ba0, static_cast<unsigned long long>(p190), cur_idx, qpc_scale, t_c8, t_d0);
        for (int s = 0; s < 5; ++s) {
            const uint32_t* e = reinterpret_cast<const uint32_t*>(base + 0x078AC9C8u + static_cast<size_t>(s) * 0x50u);
            boot_logf("[BOOT-STATE] stage[%d]: +00=%u +04=%u +08=%u +0C=%u +10=%u +14=%u +18=%u +1C=%u",
                      s, e[0], e[1], e[2], e[3], e[4], e[5], e[6], e[7]);
        }
    }
    boot_logf("[THREADS] === End Snapshot ===");
}

static void gpu_bridge_present_cb(uint64_t frame_index) {
    if (frame_index == 420u && GetEnvironmentVariableA("YS_DUMP_THREADS", nullptr, 0) > 0) {
        pc_dump_all_threads_to_log();
    }
    if (frame_index == 10u || (frame_index % 300u) == 0u) {
        ys_gpu_save_pipeline_cache();
    }
    if (frame_index <= 3u || (frame_index % 60u) == 0u) {
        static LARGE_INTEGER s_qpc_freq{};
        static LARGE_INTEGER s_last_qpc{};
        static uint64_t s_last_frame = 0;
        if (s_qpc_freq.QuadPart == 0) {
            QueryPerformanceFrequency(&s_qpc_freq);
        }
        LARGE_INTEGER now_qpc{};
        QueryPerformanceCounter(&now_qpc);
        double fps = 0.0;
        double dt_ms = 0.0;
        if (s_last_qpc.QuadPart != 0 && frame_index > s_last_frame && s_qpc_freq.QuadPart > 0) {
            const double sec = static_cast<double>(now_qpc.QuadPart - s_last_qpc.QuadPart)
                             / static_cast<double>(s_qpc_freq.QuadPart);
            if (sec > 1e-6) {
                const double frames = static_cast<double>(frame_index - s_last_frame);
                fps = frames / sec;
                dt_ms = (sec * 1000.0) / frames;
            }
        }
        s_last_qpc = now_qpc;
        s_last_frame = frame_index;
        const RageHookStats st = RagePcHooks::instance().stats();
        YsGpuPerfStats gp{};
        ys_gpu_perf_stats(&gp);
        boot_logf("[LIVE-3D] PresentX frame=%llu | fps=%.1f dt=%.2fms | flips=%llu ticks=%llu phases=%llu wb=%llu wc=%llu/%llu pager=%llu pieces=%llu slots=%llu warps=%llu",
                  static_cast<unsigned long long>(frame_index),
                  fps,
                  dt_ms,
                  static_cast<unsigned long long>(gp.frame_flips),
                  static_cast<unsigned long long>(gp.ingame_ticks),
                  static_cast<unsigned long long>(st.render_phase_calls),
                  static_cast<unsigned long long>(gp.writeback_calls),
                  static_cast<unsigned long long>(gp.wc_alloc_calls),
                  static_cast<unsigned long long>(gp.wc_free_calls),
                  static_cast<unsigned long long>(gp.pager_allocs),
                  static_cast<unsigned long long>(gp.pieces_created),
                  static_cast<unsigned long long>(gp.view_slot_frees),
                  static_cast<unsigned long long>(gp.warps_triggered));
    }
}

static void ensure_gpu_bridge_initialized() {
    static std::once_flag once;
    std::call_once(once, []() {
        const PcUserConfig ucfg = RagePcHooks::instance().config();
        pc_dstorage_set_gpu_hooks(
            &ys_gpu_notify_kernel_write_begin,
            &ys_gpu_notify_kernel_wrote,
            &ys_gpu_decode_bcpack);
        pc_dstorage_set_zlib_hook(&ys_gpu_inflate_zlib);
        pc_dstorage_set_mips_hooks(
            &ys_gpu_mips_destination,
            &ys_gpu_mips_landed);
        // Portable shader cache path: prefer env FOXHUNT_SHADER_CACHE, then local D:\yellowstone\foxhunt_cache_v2
        // if present on dev machine, else portable `<dll_dir>\pc_storage\shaders`.
        std::string shader_cache_str;
        char env_cache[MAX_PATH] = {};
        if (GetEnvironmentVariableA("FOXHUNT_SHADER_CACHE", env_cache, sizeof(env_cache)) > 0 && env_cache[0] != '\0') {
            shader_cache_str = env_cache;
            boot_logf("[GPU-BRIDGE] Using FOXHUNT_SHADER_CACHE: %s", shader_cache_str.c_str());
        } else {
            const DWORD v2_attrs = GetFileAttributesA("D:\\yellowstone\\foxhunt_cache_v2\\shaders");
            if (v2_attrs != INVALID_FILE_ATTRIBUTES && (v2_attrs & FILE_ATTRIBUTE_DIRECTORY) != 0) {
                shader_cache_str = "D:\\yellowstone\\foxhunt_cache_v2\\shaders";
                boot_logf("[GPU-BRIDGE] Using full pre-compiled shader/PSO cache: D:\\yellowstone\\foxhunt_cache_v2");
            } else {
                char dll_path[MAX_PATH] = {};
                HMODULE self_mod = nullptr;
                GetModuleHandleExA(
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                    reinterpret_cast<LPCSTR>(&ensure_gpu_bridge_initialized),
                    &self_mod);
                const DWORD n = GetModuleFileNameA(self_mod, dll_path, MAX_PATH);
                std::string dir = (n > 0) ? std::string(dll_path, n) : std::string();
                const size_t slash = dir.find_last_of("\\/");
                if (slash != std::string::npos) dir.resize(slash + 1);
                shader_cache_str = dir + "pc_storage\\shaders";
                CreateDirectoryA((dir + "pc_storage").c_str(), nullptr);
                CreateDirectoryA(shader_cache_str.c_str(), nullptr);
                boot_logf("[GPU-BRIDGE] Using portable shader/PSO cache: %s", shader_cache_str.c_str());
            }
        }
        const char* shader_cache = shader_cache_str.c_str();
        ys_gpu_bridge_init(
            shader_cache,
            &XMemAlloc,
            &XMemFree,
            &gpu_bridge_log_cb,
            &gpu_bridge_present_cb,
            ucfg.output_width ? ucfg.output_width : 2560u,
            ucfg.output_height ? ucfg.output_height : 1440u,
            ucfg.borderless ? 1u : 0u,
            ucfg.vram_cap_bytes,
            ucfg.texture_drop,
            ucfg.vsync ? 0u : ucfg.fps_cap);
        ys_gpu_pause_menu_register(&pc_platform_set_mouse_sens, &pc_platform_flush_saves);
        pc_platform_set_pause_menu_poller(&ys_gpu_pause_menu_poll);
        RagePcHooks::instance().set_settings_callbacks(
            &ys_gpu_rage_settings_on_apply,
            &ys_gpu_rage_settings_on_needs_update);
        if (g_host_base != 0) {
            // Feed RAGE 1.0.2.1's 30s watchdog heartbeat (host+0x71B6338) during cold shader compilation.
            ys_gpu_feed_watchdog_at(g_host_base + 0x71B6338ULL);
            // Load native `.dll` / `.asi` mods (including `mods\yellowstone_pc_settings.dll`
            // and `mods\yellowstone_teleport.dll`) safely outside `DllMain` loader lock.
            ys_gpu_load_mods(g_host_base);
        }
    });
}

HRESULT __stdcall D3D12XboxCreateDevice(void* adapter, const uint32_t* params, REFIID riid, void** ppvDevice) {
    boot_logf("[CALL] D3D12XboxCreateDevice(adapter=%p, params=%p, ver=0x%X, out=%p) from +0x%08llX",
              adapter, static_cast<const void*>(params), params ? *params : 0u,
              static_cast<void*>(ppvDevice),
              static_cast<unsigned long long>(caller_rva(_ReturnAddress())));
    ensure_gpu_bridge_initialized();
    return ys_gpu_create_device(adapter, params, &riid, ppvDevice);
}

HRESULT __stdcall D3D12ConfigureVirtualMemoryX(void* cfg) {
    boot_logf("[CALL] D3D12ConfigureVirtualMemoryX(%p) from +0x%08llX",
              cfg, static_cast<unsigned long long>(caller_rva(_ReturnAddress())));
    ensure_gpu_bridge_initialized();
    return ys_gpu_configure_virtual_memory(cfg);
}

HRESULT __stdcall DStorageGetFactory(REFIID riid, void** ppv) {
    boot_logf("[CALL] DStorageGetFactory from +0x%08llX", static_cast<unsigned long long>(caller_rva(_ReturnAddress())));
    ensure_gpu_bridge_initialized();
    return pc_dstorage_get_factory(&riid, ppv);
}

using VirtualAlloc2Fn = PVOID(WINAPI*)(
    HANDLE, PVOID, SIZE_T, ULONG, ULONG, MEM_EXTENDED_PARAMETER*, ULONG);

// Native PC Win32 Memory Backend (uses Windows 10/11 VirtualAlloc2 for 2 MiB alignment & 40-bit GPU VA range)
void* __stdcall XMemVirtualAlloc(void* base, size_t size, uint32_t kind, uint64_t flags, uint32_t protect) {
    static std::atomic<uint32_t> log_count{0};
    static VirtualAlloc2Fn fn_va2 = []() -> VirtualAlloc2Fn {
        HMODULE kb = GetModuleHandleA("kernelbase.dll");
        return kb ? reinterpret_cast<VirtualAlloc2Fn>(GetProcAddress(kb, "VirtualAlloc2")) : nullptr;
    }();

    const uint32_t n = log_count.fetch_add(1, std::memory_order_relaxed);
    constexpr uint32_t kPages2M = 0x20000000u;
    constexpr uint32_t kPages64KBit = 0x00400000u;
    constexpr uint32_t kPages64K = kPages2M | kPages64KBit;
    constexpr uint64_t kAddr32Bit = 4ULL;

    const bool is_placeholder = ((kind & kPages64K) == kPages64K) && ((kind & MEM_COMMIT) == 0u);
    if (is_placeholder && (kind & MEM_REPLACE_PLACEHOLDER) != 0u && base != nullptr) {
        ys_gpu_notify_region_reserved(reinterpret_cast<uintptr_t>(base), size, kind, flags, protect, 1u);
        if (n < 40u) {
            boot_logf("[CALL] XMemVirtualAlloc(placeholder-split base=%p, size=0x%llX, kind=0x%X) -> %p (from +0x%08llX)",
                      base, static_cast<unsigned long long>(size), kind, base,
                      static_cast<unsigned long long>(caller_rva(_ReturnAddress())));
        }
        return base;
    }

    DWORD clean_kind = (kind & ~kPages64K) | (base ? 0u : MEM_RESERVE);
    DWORD clean_prot = (protect & 0x1FFu) ? (protect & 0x1FFu) : PAGE_NOACCESS;
    const bool on_demand = (base == nullptr) && (ys_gpu_wcdemand_on_demand(kind, flags, protect) != 0);
    if (on_demand) {
        clean_kind &= ~static_cast<DWORD>(MEM_COMMIT);
    }
    if (is_placeholder) {
        clean_kind |= MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
        clean_prot = PAGE_NOACCESS;
    }
    if (!base && (clean_kind & MEM_RESERVE_PLACEHOLDER) == 0u) {
        // Enable Win32 hardware dirty-page tracking (`MEM_WRITE_WATCH`) on non-placeholder
        // reservations so the GPU bridge only uploads modified 4 KiB pages.
        clean_kind |= MEM_WRITE_WATCH;
    }

    void* res = nullptr;
    if (!base && fn_va2) {
        MEM_ADDRESS_REQUIREMENTS req{};
        if ((flags & kAddr32Bit) != 0) {
            req.LowestStartingAddress = nullptr;
            req.HighestEndingAddress = reinterpret_cast<PVOID>(static_cast<uintptr_t>(0xFFFFFFFFULL));
        } else {
            const uint64_t field = (flags >> 12) & 7ULL;
            const uint64_t bits = (field == 0) ? 40ULL : (47ULL - field);
            req.LowestStartingAddress = reinterpret_cast<PVOID>(static_cast<uintptr_t>(1ULL << 32));
            req.HighestEndingAddress = reinterpret_cast<PVOID>(static_cast<uintptr_t>((1ULL << bits) - 1ULL));
        }
        req.Alignment = ((kind & kPages64K) == kPages2M) ? (2ULL * 1024ULL * 1024ULL) : 0ULL;

        MEM_EXTENDED_PARAMETER param{};
        param.Type = MemExtendedParameterAddressRequirements;
        param.Pointer = &req;
        res = fn_va2(GetCurrentProcess(), nullptr, size, clean_kind, clean_prot, &param, 1u);
    } else if (fn_va2) {
        res = fn_va2(GetCurrentProcess(), base, size, clean_kind, clean_prot, nullptr, 0u);
    } else {
        res = VirtualAlloc(base, size, clean_kind, clean_prot);
    }

    if (res) {
        ys_gpu_notify_region_reserved(
            reinterpret_cast<uintptr_t>(res), size, kind, flags, protect, base ? 1u : 0u);
        if (on_demand) {
            ys_gpu_wcdemand_reserved(reinterpret_cast<uintptr_t>(res), size, clean_prot);
        }
    }

    if (n < 40u) {
        boot_logf("[CALL] XMemVirtualAlloc(base=%p, size=0x%llX, kind=0x%X, flags=0x%llX, prot=0x%X) -> %p (from +0x%08llX)",
                  base, static_cast<unsigned long long>(size), kind,
                  static_cast<unsigned long long>(flags), protect, res,
                  static_cast<unsigned long long>(caller_rva(_ReturnAddress())));
    }
    return res;
}

struct XMemBasicInfo {
    MEMORY_BASIC_INFORMATION host;
    uint64_t flags;
    uint32_t tag_code;
    uint8_t  tag[4];
};

BOOL __stdcall XMemVirtualQuery(HANDLE process, const void* address, XMemBasicInfo* out) {
    if (!out) return FALSE;
    if (VirtualQueryEx(process, address, &out->host, sizeof(MEMORY_BASIC_INFORMATION)) == 0) {
        return FALSE;
    }
    out->flags = (out->host.State == MEM_COMMIT) ? 3ULL : 0ULL;
    out->tag_code = 0u;
    std::memset(out->tag, 0, sizeof(out->tag));
    return TRUE;
}

void* __stdcall XMemAllocDefault(size_t size, uint64_t attributes) {
    if ((attributes & kAlloc32Bit) != 0) {
        return XMemVirtualAlloc(nullptr, size, MEM_RESERVE | MEM_COMMIT, 3ULL | 4ULL, PAGE_READWRITE);
    }
    const size_t shift = static_cast<size_t>((attributes >> kAlignShift) & 0x1Fu);
    const size_t align = size_t{1} << (shift < 4 ? 4 : shift);
    return _aligned_malloc(size > 0 ? size : 1, align);
}

void __stdcall XMemFreeDefault(void* address, uint64_t attributes) {
    if (!address) return;
    if ((attributes & kAlloc32Bit) != 0) {
        VirtualFree(address, 0, MEM_RELEASE);
        return;
    }
    _aligned_free(address);
}

using XMemAllocHookFn = void* (__stdcall*)(size_t, uint64_t);
using XMemFreeHookFn  = void  (__stdcall*)(void*, uint64_t);

static const uintptr_t* lookup_xmem_hooks() {
    static const uintptr_t* hooks = []() -> const uintptr_t* {
        HMODULE host = GetModuleHandleW(nullptr);
        if (!host) return nullptr;
        FARPROC p = GetProcAddress(host, "__XMemAllocationHooks__");
        return reinterpret_cast<const uintptr_t*>(p);
    }();
    return hooks;
}

void* __stdcall XMemAlloc(size_t size, uint64_t attributes) {
    if (const uintptr_t* h = lookup_xmem_hooks(); h && h[0] != 0) {
        return reinterpret_cast<XMemAllocHookFn>(h[0])(size, attributes);
    }
    return XMemAllocDefault(size, attributes);
}

void __stdcall XMemFree(void* address, uint64_t attributes) {
    if (const uintptr_t* h = lookup_xmem_hooks(); h && h[1] != 0) {
        reinterpret_cast<XMemFreeHookFn>(h[1])(address, attributes);
        return;
    }
    XMemFreeDefault(address, attributes);
}

BOOL __stdcall XMemIsToolsMemAvailable(void) {
    return FALSE;
}

BOOL __stdcall XMemAllocatePhysicalPages(uint64_t flags, size_t* count, size_t* pages) {
    if (!count || !pages || *count == 0) return FALSE;
    const size_t n = *count;
    const uint64_t bytes = static_cast<uint64_t>(n) * kPhysPageBytes;
    HANDLE h = CreateFileMappingW(
        INVALID_HANDLE_VALUE,
        nullptr,
        PAGE_READWRITE | SEC_RESERVE,
        static_cast<DWORD>(bytes >> 32),
        static_cast<DWORD>(bytes & 0xFFFFFFFFULL),
        nullptr);
    if (!h) {
        boot_logf("[CALL] XMemAllocatePhysicalPages(n=%zu, flags=0x%llX) FAILED err=%lu",
                  n, static_cast<unsigned long long>(flags), GetLastError());
        *count = 0;
        return FALSE;
    }
    auto sec = std::make_shared<PcPhysSection>();
    sec->handle = h;
    sec->total_pages = n;
    std::lock_guard<std::mutex> lock(g_phys_mutex);
    const size_t first = g_next_phys_page;
    g_next_phys_page += n * kPhysFramesPerPage;
    for (size_t i = 0; i < n; ++i) {
        const size_t pnum = first + i * kPhysFramesPerPage;
        g_phys_pages[pnum] = PcPhysPage{sec, i};
        pages[i] = pnum;
    }
    static std::atomic<uint32_t> log_n{0};
    if (log_n.fetch_add(1, std::memory_order_relaxed) < 16u) {
        boot_logf("[CALL] XMemAllocatePhysicalPages(n=%zu, bytes=%llu MiB, flags=0x%llX) -> OK (first=0x%zX)",
                  n, static_cast<unsigned long long>(bytes >> 20), static_cast<unsigned long long>(flags), first);
    }
    return TRUE;
}

BOOL __stdcall XMemFreePhysicalPages(size_t n, const size_t* pages) {
    if (!pages) return FALSE;
    std::lock_guard<std::mutex> lock(g_phys_mutex);
    for (size_t i = 0; i < n; ++i) {
        g_phys_pages.erase(pages[i]);
    }
    return TRUE;
}

void* __stdcall XMemMapPhysicalPages(void* address, size_t n, const size_t* pages) {
    if (!address) return nullptr;
    if (n == 0) return address;
    const uintptr_t base = reinterpret_cast<uintptr_t>(address);
    const size_t total_len = n * kPhysPageBytes;
    void* remap_guard = ys_gpu_notify_remapping_begin(base, total_len);
    struct RemapGuardRelease {
        void* g;
        ~RemapGuardRelease() { ys_gpu_notify_remapping_end(g); }
    } guard_raii{remap_guard};
    std::lock_guard<std::mutex> lock(g_phys_mutex);
    phys_unmap_range_locked(base, total_len);
    if (!pages) return address;

    size_t i = 0;
    while (i < n) {
        auto it = g_phys_pages.find(pages[i]);
        if (it == g_phys_pages.end()) {
            boot_logf("[CALL] XMemMapPhysicalPages(%p, n=%zu) unknown page 0x%zX", address, n, pages[i]);
            return nullptr;
        }
        const auto& first = it->second;
        size_t run = 1;
        while (i + run < n) {
            auto next = g_phys_pages.find(pages[i + run]);
            if (next == g_phys_pages.end()
                || next->second.section.get() != first.section.get()
                || next->second.index != first.index + run) {
                break;
            }
            ++run;
        }
        if (!phys_map_run_locked(base + i * kPhysPageBytes, run * kPhysPageBytes, first.section, first.index)) {
            boot_logf("[CALL] XMemMapPhysicalPages(%p, run=%zu) MapViewOfFile3 FAILED err=%lu",
                      reinterpret_cast<void*>(base + i * kPhysPageBytes), run, GetLastError());
            return nullptr;
        }
        i += run;
    }
    return address;
}

BOOL __stdcall XMemMapPhysicalPagesScatter(void** addresses, size_t count, const size_t* pages) {
    if (!addresses) return FALSE;
    size_t i = 0;
    while (i < count) {
        const bool unmap = (!pages || pages[i] == 0);
        size_t run = 1;
        const uintptr_t start = reinterpret_cast<uintptr_t>(addresses[i]);
        while (i + run < count) {
            const bool next_unmap = (!pages || pages[i + run] == 0);
            if (next_unmap != unmap) break;
            if (reinterpret_cast<uintptr_t>(addresses[i + run]) != start + run * kPhysPageBytes) break;
            ++run;
        }
        if (!XMemMapPhysicalPages(addresses[i], run, unmap ? nullptr : &pages[i])) {
            return FALSE;
        }
        i += run;
    }
    return TRUE;
}

BOOL __stdcall XMemTransferMemory(void* /*dst*/, size_t bytes, uint64_t /*flags*/) {
    g_transferred_bytes.fetch_add(bytes, std::memory_order_relaxed);
    return TRUE;
}

BOOL __stdcall XMemGetWorkingSetStatistics(void* out_stats, size_t size) {
    if (!out_stats || size == 0) return FALSE;
    std::memset(out_stats, 0, size);
    PROCESS_MEMORY_COUNTERS pmc{};
    if (GetProcessMemoryInfo(GetCurrentProcess(), &pmc, sizeof(pmc)) && size >= sizeof(uint64_t) * 2) {
        auto* q = static_cast<uint64_t*>(out_stats);
        q[0] = static_cast<uint64_t>(pmc.WorkingSetSize);
        q[1] = static_cast<uint64_t>(pmc.PagefileUsage);
    }
    return TRUE;
}

// Native PC Texture Layout Computer (delegates to yellowstone_gpu_bridge / foxhunt_formats::texture)
HRESULT __stdcall XGSuggestSwizzleMode(const void* desc, uint32_t flags, uint32_t* out_layout) {
    return ys_gpu_xg_suggest_swizzle(desc, flags, out_layout);
}

HRESULT __stdcall XGCreateTextureComputer(const void* desc_ptr, void** out_computer) {
    return ys_gpu_xg_create_texture_computer(desc_ptr, out_computer);
}

// Native PC AVX2 Audio Convolution DSP
HRESULT __stdcall XDspConnectWithMaximumStreamLimit(
    void* base,
    uint32_t base_length,
    uint32_t ir_seconds,
    uint32_t max_streams,
    uint32_t max_channels,
    void** out_dsp) {
    if (!base || base_length < 0x10000u || base_length > 0x1F400000u
        || ir_seconds > 0x80u || max_streams > 0x100u || max_channels > 2u) {
        return E_INVALIDARG;
    }
    if (!out_dsp) return E_POINTER;
    auto* inst = new PcDspInstance();
    inst->max_streams = max_streams;
    *out_dsp = inst;
    return S_OK;
}

HRESULT __stdcall XDspDisconnect(void* dsp) {
    if (!dsp) return E_INVALIDARG;
    delete static_cast<PcDspInstance*>(dsp);
    return S_OK;
}

HRESULT __stdcall XDspActivate(void* dsp_ptr, const void* desc_ptr, const void** out_status, void** out_stream) {
    if (!out_status || !out_stream) return E_POINTER;
    if (!dsp_ptr || !desc_ptr) return E_INVALIDARG;
    auto* dsp = static_cast<PcDspInstance*>(dsp_ptr);
    PcDspStreamDesc desc{};
    std::memcpy(&desc, desc_ptr, sizeof(desc));
    const bool valid_conv = (desc.kind == 1u)
        && (desc.channels >= 1u && desc.channels <= 2u)
        && (desc.frames == 0x200u || desc.frames == 0x400u)
        && ((desc.options & 4u) == 0u);
    const bool valid_other = (desc.kind != 1u)
        && (desc.channels == 1u)
        && (desc.frames == 0x200u || desc.frames == 0x400u || desc.frames == 0x800u);
    if (!(valid_conv || valid_other) || (((desc.options & 10u) != 0u) && desc.channels != 2u)) {
        return E_INVALIDARG;
    }
    uint32_t cur = dsp->active.load(std::memory_order_relaxed);
    do {
        if (cur >= dsp->max_streams) return E_OUTOFMEMORY;
    } while (!dsp->active.compare_exchange_weak(cur, cur + 1u));

    auto* stream = new PcDspStream();
    stream->dsp = dsp;
    stream->frames = desc.frames;
    stream->channels = desc.channels;
    stream->status = std::make_unique<PcDspStatus>();
    stream->status->submitted = 0;
    stream->status->completed = 0;
    stream->status->reserved = 0;
    stream->status->result = S_OK;
    stream->conv = PcDspConvState::from_desc(desc);
    *out_status = stream->status.get();
    *out_stream = stream;
    return S_OK;
}

HRESULT __stdcall XDspDeactivate(void* stream_ptr) {
    if (!stream_ptr) return E_INVALIDARG;
    auto* stream = static_cast<PcDspStream*>(stream_ptr);
    stream->dsp->active.fetch_sub(1u, std::memory_order_relaxed);
    delete stream;
    return S_OK;
}

HRESULT __stdcall XDspSubmitCommand(void* stream_ptr, const void* cmd_ptr, uint32_t* out_ticket) {
    if (!stream_ptr || !cmd_ptr) return E_INVALIDARG;
    auto* stream = static_cast<PcDspStream*>(stream_ptr);
    const auto* cmd = static_cast<const PcDspCommand*>(cmd_ptr);
    if (cmd->output) {
        if (stream->conv && cmd->input) {
            stream->conv->process(cmd->input, cmd->output, cmd->gains);
        } else {
            const size_t n = static_cast<size_t>(stream->frames) * stream->channels;
            std::memset(cmd->output, 0, n * sizeof(float));
        }
    }
    const uint32_t next = stream->status->submitted + 1u;
    stream->status->submitted = next;
    stream->status->result = S_OK;
    std::atomic_thread_fence(std::memory_order_release);
    stream->status->completed = next;
    if (out_ticket) *out_ticket = next;
    return S_OK;
}

// Real Hardware Audio Decoders from statically-linked yellowstone_gpu_bridge.lib:
// - XApu (Opus decoder + pitch-ramping sample-rate converter)
// - AcpHal / Apu (APU heap + SHAPE contexts + MMCSS Pro Audio XMA2 hardware decoder thread)
extern "C" {
HRESULT ys_xapu_connect(const void* input, void* output, void** out_handle);
HRESULT ys_xapu_disconnect(void* handle);
HRESULT ys_xapu_enqueue_command(void* handle, const void* command, uint32_t* total);
HRESULT ys_xapu_dequeue_result(void* handle, void* out_result);
uint32_t ys_xapu_get_result_count(void* handle, uint32_t* total);

HRESULT ys_acp_hal_create(void** out_hal);
HRESULT ys_acp_hal_allocate_shape_contexts(void* ctx_ptr);
HRESULT ys_acp_hal_release_shape_contexts(void);
HRESULT ys_apu_create_heap(uint32_t cached, uint32_t non_cached);
HRESULT ys_apu_alloc(void** out_ptr, uint32_t* out_apu, uint32_t size, uint32_t align, uint32_t flags);
void    ys_apu_free(void* ptr);
uint32_t ys_apu_map_virtual_address(const void* va);
void*   ys_apu_map_apu_address(uint32_t apu);
bool    ys_apu_is_virtual_address_valid(const void* va, uint32_t align);
HRESULT ys_apu_heap_get_state(void* state, uint32_t flags);
}

// Native PC Audio Codec Entry Points (real Opus + pitch-ramp SRC)
HRESULT __stdcall XApuConnect(const void* input, void* output, void** out_handle) {
    return ys_xapu_connect(input, output, out_handle);
}
HRESULT __stdcall XApuDisconnect(void* handle) {
    return ys_xapu_disconnect(handle);
}
HRESULT __stdcall XApuEnqueueCommand(void* handle, const void* cmd, uint32_t* total) {
    return ys_xapu_enqueue_command(handle, cmd, total);
}
HRESULT __stdcall XApuDequeueResult(void* handle, void* res) {
    return ys_xapu_dequeue_result(handle, res);
}
uint32_t __stdcall XApuGetResultCount(void* handle, uint32_t* total) {
    return ys_xapu_get_result_count(handle, total);
}

// Native PC APU Heap & ACP HAL (real XMA2 hardware decoder thread + SHAPE contexts)
HRESULT __stdcall AcpHalCreate(void** out_hal) {
    return ys_acp_hal_create(out_hal);
}
HRESULT __stdcall AcpHalAllocateShapeContexts(void* ctx_ptr) {
    return ys_acp_hal_allocate_shape_contexts(ctx_ptr);
}
HRESULT __stdcall AcpHalReleaseShapeContexts(void) {
    return ys_acp_hal_release_shape_contexts();
}
HRESULT __stdcall ApuCreateHeap(uint32_t cached, uint32_t noncached) {
    return ys_apu_create_heap(cached, noncached);
}
HRESULT __stdcall ApuAlloc(void** out_ptr, uint32_t* out_apu, uint32_t size, uint32_t align, uint32_t flags) {
    return ys_apu_alloc(out_ptr, out_apu, size, align, flags);
}
void __stdcall ApuFree(void* ptr) {
    ys_apu_free(ptr);
}
uint32_t __stdcall ApuMapVirtualAddress(void* va) {
    return ys_apu_map_virtual_address(va);
}
void* __stdcall ApuMapApuAddress(uint32_t apu) {
    return ys_apu_map_apu_address(apu);
}
BOOL __stdcall ApuIsVirtualAddressValid(void* va, uint32_t align) {
    return ys_apu_is_virtual_address_valid(va, align) ? TRUE : FALSE;
}
HRESULT __stdcall ApuHeapGetState(void* state, uint32_t flags) {
    return ys_apu_heap_get_state(state, flags);
}

// Native PC Standalone Platform Runtime Exports (replaces dynamic xgameruntime.dll)
HRESULT __stdcall XGameRuntimeInitialize(void) {
    boot_logf("[PLAT] XGameRuntimeInitialize()");
    return S_OK;
}
void __stdcall XGameRuntimeUninitialize(void) {
    boot_logf("[PLAT] XGameRuntimeUninitialize()");
}
HRESULT __stdcall InitializeApiImpl(uint64_t ver, uint64_t build) {
    boot_logf("[PLAT] InitializeApiImpl(ver=%llu, build=%llu)",
              static_cast<unsigned long long>(ver), static_cast<unsigned long long>(build));
    return S_OK;
}
HRESULT __stdcall InitializeApiImplEx(uint64_t ver, uint64_t build, uint64_t flags) {
    boot_logf("[PLAT] InitializeApiImplEx(ver=%llu, build=%llu, flags=0x%llX)",
              static_cast<unsigned long long>(ver), static_cast<unsigned long long>(build),
              static_cast<unsigned long long>(flags));
    return S_OK;
}
HRESULT __stdcall InitializeApiImplEx2(uint64_t ver, uint64_t build, uint64_t flags, const void* opts) {
    // Enable Per-Monitor V2 DPI awareness on the main thread before RAGE creates
    // its Win32 window so GetMonitorInfoW/SetWindowPos use exact physical monitor
    // pixels on 125%-200% scaled displays (prevents taskbar overlap in fullscreen).
    static std::once_flag dpi_once;
    std::call_once(dpi_once, []() {
        using SetDpiFn = BOOL(WINAPI*)(DPI_AWARENESS_CONTEXT);
        if (HMODULE u32 = GetModuleHandleW(L"user32.dll")) {
            if (auto fn = reinterpret_cast<SetDpiFn>(GetProcAddress(u32, "SetProcessDpiAwarenessContext"))) {
                const BOOL ok = fn(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                boot_logf("[PLAT] SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2) -> %d", ok ? 1 : 0);
            }
        }
    });
    boot_logf("[PLAT] InitializeApiImplEx2(ver=%llu, build=%llu, flags=0x%llX, opts=%p)",
              static_cast<unsigned long long>(ver), static_cast<unsigned long long>(build),
              static_cast<unsigned long long>(flags), opts);
    return S_OK;
}
void __stdcall UninitializeApiImpl(void) {
    boot_logf("[PLAT] UninitializeApiImpl()");
}
HRESULT __stdcall QueryApiImpl(const GUID* provider, const GUID* iid, void** out_obj) {
    return pc_platform_query_api(provider, iid, out_obj);
}
void __stdcall XErrorReport(HRESULT hr, const char* message) {
    pc_platform_error_report(hr, message);
}

// Ordinal #1: Native PC Input Entry Point (COM IGameInput backed by Raw Input + XInput)
HRESULT __stdcall ys_pc_input_create(void** out_input) {
    if (!out_input) return E_POINTER;
    std::lock_guard<std::mutex> lock(g_engine_mutex);
    ensure_input_locked(g_presenter ? g_presenter->hwnd() : nullptr);
    return pc_platform_create_gameinput(out_input);
}

} // extern "C"

LONG WINAPI pc_vectored_exception_logger(EXCEPTION_POINTERS* ep) {
    if (ep && ep->ExceptionRecord) {
        const DWORD code = ep->ExceptionRecord->ExceptionCode;
        if (code == EXCEPTION_BREAKPOINT || code == EXCEPTION_ACCESS_VIOLATION
            || code == EXCEPTION_ILLEGAL_INSTRUCTION || code == 0xC0000374u) {
            pc_unhandled_exception_filter(ep);
        }
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

void plat_log_sink(const char* msg) {
    boot_logf("%s", msg);
}

static PcHookDispatcher* g_boot_disp = nullptr;
static HMODULE           g_boot_host = nullptr;

static int32_t recomp_install_hook_cb(uint32_t rva, const void* detour_fn, const void** out_orig) {
    if (!g_boot_disp || !detour_fn) return 0;
    void* orig = nullptr;
    const bool ok = g_boot_disp->install_hook(rva, const_cast<void*>(detour_fn), &orig);
    if (out_orig) *out_orig = orig;
    return ok ? 1 : 0;
}

static uint8_t ds_in_flight_cb(uintptr_t addr, size_t len) {
    return pc_dstorage_destination_in_flight(addr, len) ? 1u : 0u;
}

static int32_t host_hook_import_cb(
    const char* dll_substr, const char* sym_prefix, const void* replacement, const void** out_orig) {
    if (!g_boot_host || !dll_substr || !sym_prefix || !replacement) return 0;
    void* orig = nullptr;
    const bool ok = pc_platform_hook_host_import_prefix(
        g_boot_host, dll_substr, sym_prefix, const_cast<void*>(replacement), &orig);
    if (out_orig) *out_orig = orig;
    return ok ? 1 : 0;
}

extern "C" uint32_t ys_pad_detector_cb() {
    return pc_platform_detected_pad_kind();
}

BOOL WINAPI DllMain(HINSTANCE hinst, DWORD reason, LPVOID /*reserved*/) {
    if (reason == DLL_PROCESS_ATTACH) {
        // Auto-discover and bind native PC RAGE hooks ONLY when hosted by a `.recomp` PC binary
        // (`game_pc_native.exe`). Uses strictly loader-lock-safe VirtualProtect/VirtualAlloc ops.
        HMODULE host = GetModuleHandleW(nullptr);
        auto disp = std::make_unique<PcHookDispatcher>();
        if (disp->discover_from_module(host)) {
            g_host_base = reinterpret_cast<uintptr_t>(host);
            g_self_base = reinterpret_cast<uintptr_t>(hinst);
            char exe_path[MAX_PATH] = {};
            if (GetModuleFileNameA(host, exe_path, MAX_PATH) > 0) {
                std::string dir(exe_path);
                const size_t slash = dir.find_last_of("\\/");
                dir = (slash != std::string::npos) ? dir.substr(0, slash + 1) : std::string();
                boot_log_open((dir + "yellowstone_pc_boot.log").c_str());
                pc_platform_set_logger(&plat_log_sink);
                RagePcHooks::instance().set_logger(&plat_log_sink);
                boot_logf("[BOOT] yellowstone_pc.dll attached to %s (base=0x%016llX)",
                          exe_path, static_cast<unsigned long long>(g_host_base));
                RagePcHooks::instance().set_config(load_pc_config_ini((dir + "yellowstone_pc.ini").c_str()));
            }
            AddVectoredExceptionHandler(1, &pc_vectored_exception_logger);
            SetUnhandledExceptionFilter(&pc_unhandled_exception_filter);
            const uint32_t ll_hooks = pc_platform_hook_host_loadlibrary(host, hinst);
            ys_gpu_set_frame_thread_mask(pc_platform_fast_core_mask());
            // Install all 55 native GPU performance .recomp hooks + 4 DXR BVH IAT hooks first,
            // then install non-overlapping RagePcHooks.
            g_boot_disp = disp.get();
            g_boot_host = host;
            const uint32_t n_gpu_hooks = ys_gpu_install_perf_hooks(
                g_host_base, &recomp_install_hook_cb, &XMemVirtualAlloc, &ds_in_flight_cb, &host_hook_import_cb);
            g_boot_disp = nullptr;
            g_boot_host = nullptr;
            RagePcHooks::instance().set_subrender_expanded(ys_gpu_subrender_expanded() != 0);
            size_t host_img_size = 0u;
            {
                const auto* dos = reinterpret_cast<const IMAGE_DOS_HEADER*>(g_host_base);
                if (dos && dos->e_magic == IMAGE_DOS_SIGNATURE) {
                    const auto* nt = reinterpret_cast<const IMAGE_NT_HEADERS64*>(g_host_base + static_cast<uintptr_t>(dos->e_lfanew));
                    if (nt && nt->Signature == IMAGE_NT_SIGNATURE) {
                        host_img_size = nt->OptionalHeader.SizeOfImage;
                    }
                }
            }
            const uint32_t prompt_hooked = ys_gpu_install_prompt_hooks(
                g_host_base, host_img_size, &ys_pad_detector_cb);
            const uint32_t n_rage_hooks = RagePcHooks::instance().install_all(*disp, g_host_base);
            YsGpuPerfStats gp{};
            ys_gpu_perf_stats(&gp);
            boot_logf("[BOOT] Discovered %zu .recomp trampolines; installed %u GPU perf + %u RAGE hooks (%u total); DXR BVH=%u; Prompts=%u; %u LoadLibrary IAT hooks",
                      disp->discovered_slot_count(), n_gpu_hooks, n_rage_hooks, n_gpu_hooks + n_rage_hooks, gp.bvh_hooked, prompt_hooked, ll_hooks);
            boot_logf("[BOOT] Hotkeys: F10 or L1+R1+Options=Settings Menu (Live + Save&Restart) | F3=HUD | F8=Mouse-Look | F6=Waypoint Warp | F9=Spot | F11=Tour");
            g_hooks = std::move(disp);
        }
    } else if (reason == DLL_PROCESS_DETACH) {
        ys_gpu_save_pipeline_cache();
        const RageHookStats st = RagePcHooks::instance().stats();
        YsGpuPerfStats gp{};
        ys_gpu_perf_stats(&gp);
        boot_logf("[EXIT] flips=%llu ticks=%llu phases=%llu wb=%llu stream_band=%llu settings=%llu wc=%llu/%llu pager=%llu slots=%llu",
                  static_cast<unsigned long long>(gp.frame_flips),
                  static_cast<unsigned long long>(gp.ingame_ticks),
                  static_cast<unsigned long long>(st.render_phase_calls),
                  static_cast<unsigned long long>(gp.writeback_calls),
                  static_cast<unsigned long long>(gp.stream_band_calls),
                  static_cast<unsigned long long>(st.settings_applies),
                  static_cast<unsigned long long>(gp.wc_alloc_calls),
                  static_cast<unsigned long long>(gp.wc_free_calls),
                  static_cast<unsigned long long>(gp.pager_allocs),
                  static_cast<unsigned long long>(gp.view_slot_frees));
        boot_log_close();
        RagePcHooks::instance().bind_engine(nullptr, nullptr);
        if (g_hooks) {
            RagePcHooks::instance().uninstall_all(*g_hooks);
            g_hooks.reset();
        }
        g_audio.reset();
        g_input.reset();
        g_presenter.reset();
        g_bridge.reset();
        g_descriptors.reset();
        g_renderer.reset();
    }
    return TRUE;
}

#endif // _WIN32
