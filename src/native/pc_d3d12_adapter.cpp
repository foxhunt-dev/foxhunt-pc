#include "yellowstone_pc_platform.h"
#include "yellowstone_pc_renderer.h"

#ifdef _WIN32

#include <array>
#include <atomic>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <utility>
#include <vector>

namespace yellowstone::pc {

namespace {

PcRenderer* g_bound_renderer = nullptr;
PcResourceAllocFn g_res_alloc_fn = nullptr;
PcResourceFreeFn  g_res_free_fn = nullptr;
PcPresentHookFn   g_present_hook_fn = nullptr;
std::atomic<uint64_t> g_frame_token{1};
std::atomic<bool> g_newer_abi{false};
std::atomic<uint64_t> g_stat_draws{0};
std::atomic<uint64_t> g_stat_dispatches{0};
std::atomic<uint64_t> g_stat_clears{0};
std::atomic<uint64_t> g_stat_resources{0};
std::atomic<uint64_t> g_stat_psos{0};
std::atomic<uint64_t> g_stat_execs{0};

struct D3D12VirtualMemoryCfg {
    uint32_t flags;
    uint32_t page_table_pages;
    uint32_t preserved_bytes;
    uint32_t _pad;
    uint64_t lowest;
    uint64_t highest;
};
static_assert(sizeof(D3D12VirtualMemoryCfg) == 0x20);

struct PcDeviceProxy {
    const void* const*    vtable;
    uint32_t              bits;
    std::atomic<uint32_t> refs;
    uint64_t              null_cbv_gpu_va;
    uint32_t              out_of_line[16];
};
static_assert(sizeof(PcDeviceProxy) == 0x58);

PcDeviceProxy g_device_proxy{nullptr, 0u, 1u, 0ULL, {1u}};

ID3D12Device5* real_dev() {
    return (g_bound_renderer && g_bound_renderer->is_initialized())
        ? g_bound_renderer->device().device()
        : nullptr;
}

bool guid_eq(REFIID a, const GUID& b) {
    return std::memcmp(&a, &b, sizeof(GUID)) == 0;
}

HRESULT __stdcall dev_qi(PcDeviceProxy* self, REFIID riid, void** out);
ULONG __stdcall dev_addref(PcDeviceProxy* self);

// =========================================================================
// Native PC DXGI Proxy (IDXGIDevice -> IDXGIAdapter -> IDXGIOutput)
// Backed directly by our real RTX 5090 IDXGIAdapter4!
// =========================================================================

struct PcStaticComObj {
    const void* const*    vtable;
    uint32_t              bits;
    std::atomic<uint32_t> refs;
};

extern PcStaticComObj g_dxgi_device_proxy;
extern PcStaticComObj g_dxgi_adapter_proxy;
extern PcStaticComObj g_dxgi_factory_proxy;
extern PcStaticComObj g_dxgi_output_proxy;

static constexpr GUID kDxgiDeviceIids[] = {
    {0x54ec77fa, 0x1377, 0x44e6, {0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c}},
    {0x77db970f, 0x6276, 0x48ba, {0xba, 0x28, 0x07, 0x01, 0x43, 0xb4, 0x39, 0x2c}},
    {0x05008617, 0xfbfd, 0x4051, {0xa7, 0x90, 0x14, 0x48, 0x84, 0xb4, 0xf6, 0xa9}},
};
static constexpr GUID kDxgiAdapterIids[] = {
    {0x2411e7e1, 0x12ac, 0x4ccf, {0xbd, 0x14, 0x97, 0x98, 0xe8, 0x53, 0x4d, 0xc0}},
    {0x29038f61, 0x3839, 0x4626, {0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05}},
    {0x0aa1ae0a, 0xfa0e, 0x4b84, {0x86, 0x44, 0xe0, 0x5f, 0xf8, 0xe5, 0xac, 0xb5}},
};
static constexpr GUID kDxgiFactoryIids[] = {
    {0x7b7166ec, 0x21c7, 0x44ae, {0xb2, 0x1a, 0xc9, 0xae, 0x32, 0x1a, 0xe3, 0x69}},
    {0x770aae78, 0xf26f, 0x4dba, {0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87}},
    {0x50c83a1c, 0xe072, 0x4c48, {0x87, 0xb0, 0x36, 0x30, 0xfa, 0x36, 0xa6, 0xd0}},
};
static constexpr GUID kDxgiOutputIid =
    {0xae02eedb, 0xc735, 0x4690, {0x8d, 0x52, 0x5a, 0x8d, 0xc2, 0x02, 0x13, 0xaa}};

ULONG __stdcall static_com_addref(PcStaticComObj* self) {
    return self ? (self->refs.fetch_add(1, std::memory_order_relaxed) + 1u) : 1u;
}
ULONG __stdcall static_com_release(PcStaticComObj* self) {
    if (!self) return 0u;
    uint32_t cur = self->refs.load(std::memory_order_relaxed);
    while (cur > 1u && !self->refs.compare_exchange_weak(cur, cur - 1u)) {}
    return cur > 0 ? cur - 1u : 0u;
}
HRESULT __stdcall static_com_noop(PcStaticComObj*) { return S_OK; }

template <size_t Slot>
HRESULT __stdcall dxgi_missing(PcStaticComObj*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 2u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[DXGI] Unimplemented slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return E_NOTIMPL;
}

HRESULT __stdcall dxgi_dev_qi(PcStaticComObj* self, REFIID riid, void** out) {
    if (!out) return E_POINTER;
    *out = nullptr;
    for (const auto& g : kDxgiDeviceIids) {
        if (guid_eq(riid, g)) {
            static_com_addref(self);
            *out = self;
            return S_OK;
        }
    }
    return dev_qi(&g_device_proxy, riid, out);
}
HRESULT __stdcall dxgi_dev_get_parent(PcStaticComObj*, REFIID riid, void** out) {
    if (!out) return E_POINTER;
    for (const auto& g : kDxgiAdapterIids) {
        if (guid_eq(riid, g)) {
            static_com_addref(&g_dxgi_adapter_proxy);
            *out = &g_dxgi_adapter_proxy;
            return S_OK;
        }
    }
    *out = nullptr;
    return E_NOINTERFACE;
}
HRESULT __stdcall dxgi_dev_get_adapter(PcStaticComObj*, void** out) {
    if (!out) return E_POINTER;
    static_com_addref(&g_dxgi_adapter_proxy);
    *out = &g_dxgi_adapter_proxy;
    return S_OK;
}

HRESULT __stdcall dxgi_adapter_qi(PcStaticComObj* self, REFIID riid, void** out) {
    if (!out) return E_POINTER;
    for (const auto& g : kDxgiAdapterIids) {
        if (guid_eq(riid, g)) {
            static_com_addref(self);
            *out = self;
            return S_OK;
        }
    }
    *out = nullptr;
    return E_NOINTERFACE;
}
HRESULT __stdcall dxgi_adapter_get_parent(PcStaticComObj*, REFIID riid, void** out) {
    if (!out) return E_POINTER;
    for (const auto& g : kDxgiFactoryIids) {
        if (guid_eq(riid, g)) {
            static_com_addref(&g_dxgi_factory_proxy);
            *out = &g_dxgi_factory_proxy;
            return S_OK;
        }
    }
    *out = nullptr;
    return E_NOINTERFACE;
}
HRESULT __stdcall dxgi_adapter_enum_outputs(PcStaticComObj*, UINT idx, void** out) {
    if (!out) return E_POINTER;
    if (idx != 0u) {
        *out = nullptr;
        return DXGI_ERROR_NOT_FOUND;
    }
    static_com_addref(&g_dxgi_output_proxy);
    *out = &g_dxgi_output_proxy;
    return S_OK;
}
HRESULT __stdcall dxgi_adapter_get_desc(PcStaticComObj*, DXGI_ADAPTER_DESC* out) {
    if (!out) return E_INVALIDARG;
    if (g_bound_renderer && g_bound_renderer->device().adapter()) {
        return g_bound_renderer->device().adapter()->GetDesc(out);
    }
    std::memset(out, 0, sizeof(*out));
    return S_OK;
}

HRESULT __stdcall dxgi_factory_qi(PcStaticComObj* self, REFIID riid, void** out) {
    if (!out) return E_POINTER;
    for (const auto& g : kDxgiFactoryIids) {
        if (guid_eq(riid, g)) {
            static_com_addref(self);
            *out = self;
            return S_OK;
        }
    }
    *out = nullptr;
    return E_NOINTERFACE;
}
HRESULT __stdcall dxgi_factory_enum_adapters(PcStaticComObj*, UINT idx, void** out) {
    if (!out) return E_POINTER;
    if (idx != 0u) {
        *out = nullptr;
        return DXGI_ERROR_NOT_FOUND;
    }
    static_com_addref(&g_dxgi_adapter_proxy);
    *out = &g_dxgi_adapter_proxy;
    return S_OK;
}

HRESULT __stdcall dxgi_output_qi(PcStaticComObj* self, REFIID riid, void** out) {
    if (!out) return E_POINTER;
    if (guid_eq(riid, kDxgiOutputIid)) {
        static_com_addref(self);
        *out = self;
        return S_OK;
    }
    *out = nullptr;
    return E_NOINTERFACE;
}
HRESULT __stdcall dxgi_output_get_parent(PcStaticComObj*, REFIID riid, void** out) {
    return dxgi_dev_get_parent(nullptr, riid, out);
}
HRESULT __stdcall dxgi_output_get_desc(PcStaticComObj*, DXGI_OUTPUT_DESC* out) {
    if (!out) return E_INVALIDARG;
    std::memset(out, 0, sizeof(*out));
    std::memcpy(out->DeviceName, L"\\\\.\\DISPLAY1", sizeof(L"\\\\.\\DISPLAY1"));
    out->DesktopCoordinates = RECT{0, 0, GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)};
    out->AttachedToDesktop = TRUE;
    out->Rotation = DXGI_MODE_ROTATION_IDENTITY;
    return S_OK;
}
struct PcDxgiModeDesc {
    uint32_t width;
    uint32_t height;
    uint32_t refresh_num;
    uint32_t refresh_den;
    uint32_t format;
    uint32_t scanlines;
    uint32_t scaling;
    uint32_t flags;
};
HRESULT __stdcall dxgi_output_modes(PcStaticComObj*, uint32_t fmt, uint32_t, uint32_t* count, PcDxgiModeDesc* out) {
    if (!count) return E_INVALIDARG;
    if (!out) {
        *count = 1u;
        return S_OK;
    }
    if (*count < 1u) return DXGI_ERROR_MORE_DATA;
    *count = 1u;
    const int w = GetSystemMetrics(SM_CXSCREEN);
    const int h = GetSystemMetrics(SM_CYSCREEN);
    out[0] = PcDxgiModeDesc{
        w > 0 ? static_cast<uint32_t>(w) : 1920u,
        h > 0 ? static_cast<uint32_t>(h) : 1080u,
        60u, 1u, fmt, 1u, 0u, 0u
    };
    return S_OK;
}

template <size_t... Is>
constexpr auto make_dxgi_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&dxgi_missing<Is>)... };
}

const void* const* dxgi_device_vtable() {
    static const auto t = []() {
        auto v = make_dxgi_vtable(std::make_index_sequence<32>{});
        v[0] = reinterpret_cast<const void*>(&dxgi_dev_qi);
        v[1] = reinterpret_cast<const void*>(&static_com_addref);
        v[2] = reinterpret_cast<const void*>(&static_com_release);
        v[3] = reinterpret_cast<const void*>(&static_com_noop);
        v[4] = reinterpret_cast<const void*>(&static_com_noop);
        v[5] = reinterpret_cast<const void*>(&static_com_noop);
        v[6] = reinterpret_cast<const void*>(&dxgi_dev_get_parent);
        v[7] = reinterpret_cast<const void*>(&dxgi_dev_get_adapter);
        return v;
    }();
    return t.data();
}
const void* const* dxgi_adapter_vtable() {
    static const auto t = []() {
        auto v = make_dxgi_vtable(std::make_index_sequence<24>{});
        v[0] = reinterpret_cast<const void*>(&dxgi_adapter_qi);
        v[1] = reinterpret_cast<const void*>(&static_com_addref);
        v[2] = reinterpret_cast<const void*>(&static_com_release);
        v[3] = reinterpret_cast<const void*>(&static_com_noop);
        v[4] = reinterpret_cast<const void*>(&static_com_noop);
        v[5] = reinterpret_cast<const void*>(&static_com_noop);
        v[6] = reinterpret_cast<const void*>(&dxgi_adapter_get_parent);
        v[7] = reinterpret_cast<const void*>(&dxgi_adapter_enum_outputs);
        v[8] = reinterpret_cast<const void*>(&dxgi_adapter_get_desc);
        return v;
    }();
    return t.data();
}
const void* const* dxgi_factory_vtable() {
    static const auto t = []() {
        auto v = make_dxgi_vtable(std::make_index_sequence<32>{});
        v[0]  = reinterpret_cast<const void*>(&dxgi_factory_qi);
        v[1]  = reinterpret_cast<const void*>(&static_com_addref);
        v[2]  = reinterpret_cast<const void*>(&static_com_release);
        v[3]  = reinterpret_cast<const void*>(&static_com_noop);
        v[4]  = reinterpret_cast<const void*>(&static_com_noop);
        v[5]  = reinterpret_cast<const void*>(&static_com_noop);
        v[7]  = reinterpret_cast<const void*>(&dxgi_factory_enum_adapters);
        v[12] = reinterpret_cast<const void*>(&dxgi_factory_enum_adapters);
        return v;
    }();
    return t.data();
}
const void* const* dxgi_output_vtable() {
    static const auto t = []() {
        auto v = make_dxgi_vtable(std::make_index_sequence<32>{});
        v[0]  = reinterpret_cast<const void*>(&dxgi_output_qi);
        v[1]  = reinterpret_cast<const void*>(&static_com_addref);
        v[2]  = reinterpret_cast<const void*>(&static_com_release);
        v[3]  = reinterpret_cast<const void*>(&static_com_noop);
        v[4]  = reinterpret_cast<const void*>(&static_com_noop);
        v[5]  = reinterpret_cast<const void*>(&static_com_noop);
        v[6]  = reinterpret_cast<const void*>(&dxgi_output_get_parent);
        v[7]  = reinterpret_cast<const void*>(&dxgi_output_get_desc);
        v[8]  = reinterpret_cast<const void*>(&dxgi_output_modes);
        v[21] = reinterpret_cast<const void*>(&dxgi_output_modes); // 0xA8 console GetDisplayModeListX
        return v;
    }();
    return t.data();
}

PcStaticComObj g_dxgi_device_proxy{dxgi_device_vtable(), 0u, 1u};
PcStaticComObj g_dxgi_adapter_proxy{dxgi_adapter_vtable(), 0u, 1u};
PcStaticComObj g_dxgi_factory_proxy{dxgi_factory_vtable(), 0u, 1u};
PcStaticComObj g_dxgi_output_proxy{dxgi_output_vtable(), 0u, 1u};

// =========================================================================
// PcFenceProxy: wraps real RTX 5090 ID3D12Fence + console slot 0x60 GPU VA
// =========================================================================

static constexpr uint32_t kFenceMagic = 0x5953464Eu; // 'YSFN'

struct PcFenceProxy {
    const void* const*    vtable;
    uint32_t              magic;
    std::atomic<uint32_t> refs;
    std::atomic<uint64_t> shadow_value;
    D3D12_FENCE_FLAGS     flags;
    ID3D12Fence*          real;
};

template <size_t Slot>
HRESULT __stdcall fence_missing(PcFenceProxy*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 2u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] Unimplemented fence slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return E_NOTIMPL;
}

HRESULT __stdcall fence_qi(PcFenceProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall fence_addref(PcFenceProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall fence_release(PcFenceProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) {
        if (self->real) self->real->Release();
        delete self;
    }
    return r;
}
HRESULT __stdcall fence_get_priv(PcFenceProxy* self, REFGUID g, UINT* sz, void* d) {
    return self->real ? self->real->GetPrivateData(g, sz, d) : E_FAIL;
}
HRESULT __stdcall fence_set_priv(PcFenceProxy* self, REFGUID g, UINT sz, const void* d) {
    return self->real ? self->real->SetPrivateData(g, sz, d) : E_FAIL;
}
HRESULT __stdcall fence_set_priv_iface(PcFenceProxy* self, REFGUID g, const IUnknown* p) {
    return self->real ? self->real->SetPrivateDataInterface(g, p) : E_FAIL;
}
HRESULT __stdcall fence_set_name(PcFenceProxy* self, LPCWSTR n) {
    return self->real ? self->real->SetName(n) : S_OK;
}
HRESULT __stdcall fence_get_device(PcFenceProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
UINT64 __stdcall fence_completed(PcFenceProxy* self) {
    if (!self->real) return self->shadow_value.load(std::memory_order_acquire);
    const UINT64 v = self->real->GetCompletedValue();
    self->shadow_value.store(v, std::memory_order_release);
    return v;
}
HRESULT __stdcall fence_set_event(PcFenceProxy* self, UINT64 val, HANDLE ev) {
    if (!self->real) return E_FAIL;
    return self->real->SetEventOnCompletion(val, ev);
}
HRESULT __stdcall fence_signal(PcFenceProxy* self, UINT64 val) {
    self->shadow_value.store(val, std::memory_order_release);
    return self->real ? self->real->Signal(val) : S_OK;
}
D3D12_FENCE_FLAGS __stdcall fence_flags(PcFenceProxy* self) {
    return self->flags;
}
UINT64 __stdcall fence_gpu_va(PcFenceProxy* self) {
    if (self->real) {
        self->shadow_value.store(self->real->GetCompletedValue(), std::memory_order_release);
    }
    return reinterpret_cast<UINT64>(&self->shadow_value);
}

template <size_t... Is>
constexpr auto make_fence_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&fence_missing<Is>)... };
}
const void* const* fence_vtable() {
    static const auto t = []() {
        auto v = make_fence_vtable(std::make_index_sequence<24>{});
        v[0]  = reinterpret_cast<const void*>(&fence_qi);
        v[1]  = reinterpret_cast<const void*>(&fence_addref);
        v[2]  = reinterpret_cast<const void*>(&fence_release);
        v[3]  = reinterpret_cast<const void*>(&fence_get_priv);
        v[4]  = reinterpret_cast<const void*>(&fence_set_priv);
        v[5]  = reinterpret_cast<const void*>(&fence_set_priv_iface);
        v[6]  = reinterpret_cast<const void*>(&fence_set_name);
        v[7]  = reinterpret_cast<const void*>(&fence_get_device);
        v[8]  = reinterpret_cast<const void*>(&fence_completed);
        v[9]  = reinterpret_cast<const void*>(&fence_set_event);
        v[10] = reinterpret_cast<const void*>(&fence_signal);
        v[11] = reinterpret_cast<const void*>(&fence_flags);
        v[12] = reinterpret_cast<const void*>(&fence_gpu_va);
        return v;
    }();
    return t.data();
}

ID3D12Fence* unwrap_fence(void* p, PcFenceProxy** out_proxy = nullptr) {
    if (!p) return nullptr;
    auto* f = static_cast<PcFenceProxy*>(p);
    if (f->magic == kFenceMagic) {
        if (out_proxy) *out_proxy = f;
        return f->real;
    }
    if (out_proxy) *out_proxy = nullptr;
    return static_cast<ID3D12Fence*>(p);
}

// =========================================================================
// PcCommandAllocatorProxy: wraps real ID3D12CommandAllocator
// =========================================================================

static constexpr uint32_t kAllocMagic = 0x5953414Cu; // 'YSAL'

struct PcCommandAllocatorProxy {
    const void* const*      vtable;
    uint32_t                magic;
    std::atomic<uint32_t>   refs;
    D3D12_COMMAND_LIST_TYPE kind;
    ID3D12CommandAllocator* real;
};

template <size_t Slot>
HRESULT __stdcall alloc_missing(PcCommandAllocatorProxy*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 2u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] Unimplemented allocator slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return E_NOTIMPL;
}

HRESULT __stdcall alloc_qi(PcCommandAllocatorProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall alloc_addref(PcCommandAllocatorProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall alloc_release(PcCommandAllocatorProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) {
        if (self->real) self->real->Release();
        delete self;
    }
    return r;
}
HRESULT __stdcall alloc_get_priv(PcCommandAllocatorProxy* self, REFGUID g, UINT* sz, void* d) {
    return self->real ? self->real->GetPrivateData(g, sz, d) : E_FAIL;
}
HRESULT __stdcall alloc_set_priv(PcCommandAllocatorProxy* self, REFGUID g, UINT sz, const void* d) {
    return self->real ? self->real->SetPrivateData(g, sz, d) : E_FAIL;
}
HRESULT __stdcall alloc_set_priv_iface(PcCommandAllocatorProxy* self, REFGUID g, const IUnknown* p) {
    return self->real ? self->real->SetPrivateDataInterface(g, p) : E_FAIL;
}
HRESULT __stdcall alloc_set_name(PcCommandAllocatorProxy* self, LPCWSTR n) {
    return self->real ? self->real->SetName(n) : S_OK;
}
HRESULT __stdcall alloc_get_device(PcCommandAllocatorProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
HRESULT __stdcall alloc_reset(PcCommandAllocatorProxy* self) {
    return self->real ? self->real->Reset() : S_OK;
}
HRESULT __stdcall alloc_noop_ok(PcCommandAllocatorProxy*) { return S_OK; }

template <size_t... Is>
constexpr auto make_alloc_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&alloc_missing<Is>)... };
}
const void* const* allocator_vtable() {
    static const auto t = []() {
        auto v = make_alloc_vtable(std::make_index_sequence<16>{});
        v[0] = reinterpret_cast<const void*>(&alloc_qi);
        v[1] = reinterpret_cast<const void*>(&alloc_addref);
        v[2] = reinterpret_cast<const void*>(&alloc_release);
        v[3] = reinterpret_cast<const void*>(&alloc_get_priv);
        v[4] = reinterpret_cast<const void*>(&alloc_set_priv);
        v[5] = reinterpret_cast<const void*>(&alloc_set_priv_iface);
        v[6] = reinterpret_cast<const void*>(&alloc_set_name);
        v[7] = reinterpret_cast<const void*>(&alloc_get_device);
        v[8] = reinterpret_cast<const void*>(&alloc_reset);
        v[9] = reinterpret_cast<const void*>(&alloc_noop_ok);
        return v;
    }();
    return t.data();
}

ID3D12CommandAllocator* unwrap_allocator(void* p) {
    if (!p) return nullptr;
    auto* a = static_cast<PcCommandAllocatorProxy*>(p);
    return (a->magic == kAllocMagic) ? a->real : static_cast<ID3D12CommandAllocator*>(p);
}

// =========================================================================
// PcCommandListProxy: wraps real ID3D12GraphicsCommandList with exact
// console inline header (put[5] == 0) + ID3D12Device11 (+2) vtable layout!
// =========================================================================

static constexpr uint32_t kListMagic = 0x5953434Cu; // 'YSCL'

struct PcCommandListProxy {
    const void* const*          vtable;
    uint32_t                    magic;
    std::atomic<uint32_t>       refs;
    D3D12_COMMAND_LIST_TYPE     kind;
    uint32_t                    _pad0;
    // Console inline command ring header: kept all-zero so RAGE always takes out-of-line vtable calls.
    uint64_t                    put[5];
    uint32_t                    reserved[64];
    uint32_t                    graphics_root_headers[128];
    uint32_t                    compute_root_headers[128];
    uint32_t                    pipeline_shadow[8];
    uint32_t                    newer_shadow[256];
    // Our native PC state lives safely past +0x960.
    ID3D12GraphicsCommandList*  real;
    std::mutex                  upload_mu;
    std::vector<std::vector<uint8_t>> uploads;
};

template <size_t Slot>
HRESULT __stdcall list_missing(PcCommandListProxy*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 3u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] Unimplemented list slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return S_OK;
}

HRESULT __stdcall list_qi(PcCommandListProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall list_addref(PcCommandListProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall list_release(PcCommandListProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) {
        if (self->real) self->real->Release();
        delete self;
    }
    return r;
}
HRESULT __stdcall list_get_priv(PcCommandListProxy* self, REFGUID g, UINT* sz, void* d) {
    return self->real ? self->real->GetPrivateData(g, sz, d) : E_FAIL;
}
HRESULT __stdcall list_set_priv(PcCommandListProxy* self, REFGUID g, UINT sz, const void* d) {
    return self->real ? self->real->SetPrivateData(g, sz, d) : E_FAIL;
}
HRESULT __stdcall list_set_priv_iface(PcCommandListProxy* self, REFGUID g, const IUnknown* p) {
    return self->real ? self->real->SetPrivateDataInterface(g, p) : E_FAIL;
}
HRESULT __stdcall list_set_name(PcCommandListProxy* self, LPCWSTR n) {
    return self->real ? self->real->SetName(n) : S_OK;
}
HRESULT __stdcall list_get_device(PcCommandListProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
D3D12_COMMAND_LIST_TYPE __stdcall list_get_type(PcCommandListProxy* self) {
    return self->kind;
}
HRESULT __stdcall list_close(PcCommandListProxy* self) {
    return self->real ? self->real->Close() : S_OK;
}
HRESULT __stdcall list_reset(PcCommandListProxy* self, void* alloc, ID3D12PipelineState* /*pso*/) {
    {
        std::lock_guard<std::mutex> lk(self->upload_mu);
        self->uploads.clear();
    }
    return self->real ? self->real->Reset(unwrap_allocator(alloc), nullptr) : S_OK;
}
void __stdcall list_clear_state(PcCommandListProxy* self, ID3D12PipelineState*) {
    if (self->real) self->real->ClearState(nullptr);
}
void __stdcall list_draw(PcCommandListProxy*, UINT, UINT, UINT, UINT) {
    g_stat_draws.fetch_add(1, std::memory_order_relaxed);
}
void __stdcall list_draw_indexed(PcCommandListProxy*, UINT, UINT, UINT, INT, UINT) {
    g_stat_draws.fetch_add(1, std::memory_order_relaxed);
}
void __stdcall list_dispatch(PcCommandListProxy*, UINT, UINT, UINT) {
    g_stat_dispatches.fetch_add(1, std::memory_order_relaxed);
}
void __stdcall list_copy_buf(PcCommandListProxy*, void*, UINT64, void*, UINT64, UINT64) {}
void __stdcall list_copy_tex(PcCommandListProxy*, const D3D12_TEXTURE_COPY_LOCATION*, UINT, UINT, UINT,
                             const D3D12_TEXTURE_COPY_LOCATION*, const D3D12_BOX*) {}
void __stdcall list_copy_res(PcCommandListProxy*, void*, void*) {}
void __stdcall list_resolve(PcCommandListProxy*, void*, UINT, void*, UINT, DXGI_FORMAT) {}
void __stdcall list_topology(PcCommandListProxy* self, D3D12_PRIMITIVE_TOPOLOGY t) {
    if (self->real) self->real->IASetPrimitiveTopology(t);
}
void __stdcall list_viewports(PcCommandListProxy* self, UINT n, const D3D12_VIEWPORT* vp) {
    if (self->real) self->real->RSSetViewports(n, vp);
}
void __stdcall list_scissors(PcCommandListProxy* self, UINT n, const D3D12_RECT* r) {
    if (self->real) self->real->RSSetScissorRects(n, r);
}
void __stdcall list_blend_factor(PcCommandListProxy* self, const FLOAT f[4]) {
    if (self->real) self->real->OMSetBlendFactor(f);
}
void __stdcall list_stencil_ref(PcCommandListProxy* self, UINT ref) {
    if (self->real) self->real->OMSetStencilRef(ref);
}
void __stdcall list_set_pso(PcCommandListProxy*, void*) {}
void __stdcall list_barrier(PcCommandListProxy*, UINT, const D3D12_RESOURCE_BARRIER*) {}
void __stdcall list_begin_query(PcCommandListProxy*, ID3D12QueryHeap*, D3D12_QUERY_TYPE, UINT) {}
void __stdcall list_end_query(PcCommandListProxy*, ID3D12QueryHeap*, D3D12_QUERY_TYPE, UINT) {}
void __stdcall list_resolve_query(PcCommandListProxy*, ID3D12QueryHeap*, D3D12_QUERY_TYPE, UINT, UINT, void*, UINT64) {}
void __stdcall list_set_heaps(PcCommandListProxy*, UINT, void* const*) {}
void __stdcall list_set_compute_rs(PcCommandListProxy*, void*) {}
void __stdcall list_set_graphics_rs(PcCommandListProxy*, void*) {}
void __stdcall list_compute_table(PcCommandListProxy*, UINT, D3D12_GPU_DESCRIPTOR_HANDLE) {}
void __stdcall list_graphics_table(PcCommandListProxy*, UINT, D3D12_GPU_DESCRIPTOR_HANDLE) {}
void __stdcall list_compute_c32(PcCommandListProxy*, UINT, UINT, UINT) {}
void __stdcall list_graphics_c32(PcCommandListProxy*, UINT, UINT, UINT) {}
void __stdcall list_compute_c32s(PcCommandListProxy*, UINT, UINT, const void*, UINT) {}
void __stdcall list_graphics_c32s(PcCommandListProxy*, UINT, UINT, const void*, UINT) {}
void __stdcall list_compute_cbv(PcCommandListProxy*, UINT, D3D12_GPU_VIRTUAL_ADDRESS) {}
void __stdcall list_graphics_cbv(PcCommandListProxy*, UINT, D3D12_GPU_VIRTUAL_ADDRESS) {}
void __stdcall list_compute_srv(PcCommandListProxy*, UINT, D3D12_GPU_VIRTUAL_ADDRESS) {}
void __stdcall list_graphics_srv(PcCommandListProxy*, UINT, D3D12_GPU_VIRTUAL_ADDRESS) {}
void __stdcall list_compute_uav(PcCommandListProxy*, UINT, D3D12_GPU_VIRTUAL_ADDRESS) {}
void __stdcall list_graphics_uav(PcCommandListProxy*, UINT, D3D12_GPU_VIRTUAL_ADDRESS) {}
void __stdcall list_ib(PcCommandListProxy*, const D3D12_INDEX_BUFFER_VIEW*) {}
void __stdcall list_vb(PcCommandListProxy*, UINT, UINT, const D3D12_VERTEX_BUFFER_VIEW*) {}
void __stdcall list_rtvs(PcCommandListProxy*, UINT, const D3D12_CPU_DESCRIPTOR_HANDLE*, BOOL, const D3D12_CPU_DESCRIPTOR_HANDLE*) {}
void __stdcall list_clear_dsv(PcCommandListProxy*, D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_CLEAR_FLAGS, FLOAT, UINT8, UINT, const D3D12_RECT*) {
    g_stat_clears.fetch_add(1, std::memory_order_relaxed);
}
void __stdcall list_clear_rtv(PcCommandListProxy*, D3D12_CPU_DESCRIPTOR_HANDLE, const FLOAT[4], UINT, const D3D12_RECT*) {
    g_stat_clears.fetch_add(1, std::memory_order_relaxed);
}
void __stdcall list_exec_indirect(PcCommandListProxy*, void*, UINT, void*, UINT64, void*, UINT64) {}
void __stdcall list_write32(PcCommandListProxy*, uint64_t addr, uint32_t val, uint32_t, uint32_t) {
    if (addr >= 0x10000ULL) *reinterpret_cast<volatile uint32_t*>(addr) = val;
}
void __stdcall list_write64(PcCommandListProxy*, uint64_t addr, uint64_t val, uint32_t, uint32_t flags) {
    if (addr < 0x10000ULL) return;
    if (flags == 1u || flags == 2u) {
        LARGE_INTEGER qpc{};
        QueryPerformanceCounter(&qpc);
        val = static_cast<uint64_t>(qpc.QuadPart);
    }
    *reinterpret_cast<volatile uint64_t*>(addr) = val;
}
void __stdcall list_noop_void(PcCommandListProxy*) {}
HRESULT __stdcall list_noop_ok(PcCommandListProxy*) { return S_OK; }
void* __stdcall list_alloc_upload(PcCommandListProxy* self, size_t bytes, size_t align, uint64_t* out_gpu_va) {
    const size_t a = (align < 16u) ? 16u : align;
    std::vector<uint8_t> buf(bytes + a, 0u);
    const uintptr_t raw = reinterpret_cast<uintptr_t>(buf.data());
    const uintptr_t aligned = (raw + (a - 1u)) & ~(a - 1u);
    if (out_gpu_va) *out_gpu_va = static_cast<uint64_t>(aligned);
    std::lock_guard<std::mutex> lk(self->upload_mu);
    self->uploads.push_back(std::move(buf));
    return reinterpret_cast<void*>(aligned);
}

template <size_t... Is>
constexpr auto make_list_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&list_missing<Is>)... };
}

std::array<const void*, 160> build_list_vtable(bool newer) {
    auto slot = [newer](size_t s) { return (newer && s >= 59u) ? (s + 2u) : s; };
    auto v = make_list_vtable(std::make_index_sequence<160>{});
    v[0]  = reinterpret_cast<const void*>(&list_qi);
    v[1]  = reinterpret_cast<const void*>(&list_addref);
    v[2]  = reinterpret_cast<const void*>(&list_release);
    v[3]  = reinterpret_cast<const void*>(&list_get_priv);
    v[4]  = reinterpret_cast<const void*>(&list_set_priv);
    v[5]  = reinterpret_cast<const void*>(&list_set_priv_iface);
    v[6]  = reinterpret_cast<const void*>(&list_set_name);
    v[7]  = reinterpret_cast<const void*>(&list_get_device);
    v[8]  = reinterpret_cast<const void*>(&list_get_type);
    v[9]  = reinterpret_cast<const void*>(&list_close);
    v[10] = reinterpret_cast<const void*>(&list_reset);
    v[11] = reinterpret_cast<const void*>(&list_clear_state);
    v[12] = reinterpret_cast<const void*>(&list_draw);
    v[13] = reinterpret_cast<const void*>(&list_draw_indexed);
    v[14] = reinterpret_cast<const void*>(&list_dispatch);
    v[15] = reinterpret_cast<const void*>(&list_copy_buf);
    v[16] = reinterpret_cast<const void*>(&list_copy_tex);
    v[17] = reinterpret_cast<const void*>(&list_copy_res);
    v[19] = reinterpret_cast<const void*>(&list_resolve);
    v[20] = reinterpret_cast<const void*>(&list_topology);
    v[21] = reinterpret_cast<const void*>(&list_viewports);
    v[22] = reinterpret_cast<const void*>(&list_scissors);
    v[23] = reinterpret_cast<const void*>(&list_blend_factor);
    v[24] = reinterpret_cast<const void*>(&list_stencil_ref);
    v[25] = reinterpret_cast<const void*>(&list_set_pso);
    v[26] = reinterpret_cast<const void*>(&list_barrier);
    v[28] = reinterpret_cast<const void*>(&list_begin_query);
    v[29] = reinterpret_cast<const void*>(&list_end_query);
    v[30] = reinterpret_cast<const void*>(&list_resolve_query);
    v[32] = reinterpret_cast<const void*>(&list_set_heaps);
    v[33] = reinterpret_cast<const void*>(&list_set_compute_rs);
    v[34] = reinterpret_cast<const void*>(&list_set_graphics_rs);
    v[35] = reinterpret_cast<const void*>(&list_compute_table);
    v[36] = reinterpret_cast<const void*>(&list_graphics_table);
    v[37] = reinterpret_cast<const void*>(&list_compute_c32);
    v[38] = reinterpret_cast<const void*>(&list_graphics_c32);
    v[39] = reinterpret_cast<const void*>(&list_compute_c32s);
    v[40] = reinterpret_cast<const void*>(&list_graphics_c32s);
    v[41] = reinterpret_cast<const void*>(&list_compute_cbv);
    v[42] = reinterpret_cast<const void*>(&list_graphics_cbv);
    v[43] = reinterpret_cast<const void*>(&list_compute_srv);
    v[44] = reinterpret_cast<const void*>(&list_graphics_srv);
    v[45] = reinterpret_cast<const void*>(&list_compute_uav);
    v[46] = reinterpret_cast<const void*>(&list_graphics_uav);
    v[47] = reinterpret_cast<const void*>(&list_ib);
    v[48] = reinterpret_cast<const void*>(&list_vb);
    v[50] = reinterpret_cast<const void*>(&list_rtvs);
    v[51] = reinterpret_cast<const void*>(&list_clear_dsv);
    v[52] = reinterpret_cast<const void*>(&list_clear_rtv);
    // Shifted console slots (+2 on ID3D12Device11)
    v[slot(59)]  = reinterpret_cast<const void*>(&list_exec_indirect);
    v[slot(60)]  = reinterpret_cast<const void*>(&list_noop_void); // CopyMemoryX
    v[slot(68)]  = reinterpret_cast<const void*>(&list_noop_void); // OMSetDepthBounds
    v[slot(69)]  = reinterpret_cast<const void*>(&list_write32);
    v[slot(70)]  = reinterpret_cast<const void*>(&list_write64);
    v[slot(71)]  = reinterpret_cast<const void*>(&list_noop_void); // WaitValue32
    v[slot(72)]  = reinterpret_cast<const void*>(&list_noop_void); // WaitValue64
    v[slot(73)]  = reinterpret_cast<const void*>(&list_noop_void); // PixelShaderDepthOrder
    v[slot(78)]  = reinterpret_cast<const void*>(&list_dispatch);  // DispatchX
    v[slot(83)]  = reinterpret_cast<const void*>(&list_copy_tex);  // CopyTextureRegionX
    v[slot(84)]  = reinterpret_cast<const void*>(&list_copy_res);  // CopyResourceX
    v[slot(98)]  = reinterpret_cast<const void*>(&list_noop_void); // DispatchMeshX
    v[slot(99)]  = reinterpret_cast<const void*>(&list_noop_void); // DriverHint
    v[slot(124)] = reinterpret_cast<const void*>(&list_noop_void); // ShadingRate
    v[slot(127)] = reinterpret_cast<const void*>(&list_noop_void); // DispatchMesh
    v[slot(129)] = reinterpret_cast<const void*>(&list_noop_void); // 0x408 / 0x418 SyncCache
    v[slot(130)] = reinterpret_cast<const void*>(&list_noop_void); // 0x410 / 0x420 SyncWait
    v[slot(137)] = reinterpret_cast<const void*>(&list_reset);     // 0x448 / 0x458 ResetX
    if (newer) {
        v[142] = reinterpret_cast<const void*>(&list_noop_void);   // 0x470 QuadSampleMask
        v[146] = reinterpret_cast<const void*>(&list_noop_void);   // 0x490 BarrierGroups
        v[148] = reinterpret_cast<const void*>(&list_alloc_upload);// 0x4A0 AllocateUploadMemory
    }
    return v;
}

const void* const* list_vtable(bool newer) {
    static const auto old_t = build_list_vtable(false);
    static const auto new_t = build_list_vtable(true);
    return newer ? new_t.data() : old_t.data();
}

ID3D12CommandList* unwrap_list(void* p) {
    if (!p) return nullptr;
    auto* l = static_cast<PcCommandListProxy*>(p);
    return (l->magic == kListMagic) ? l->real : static_cast<ID3D12CommandList*>(p);
}

// =========================================================================
// PcCommandQueueProxy: wraps real RTX 5090 ID3D12CommandQueue + ID3D12Device11 (+2) shift
// =========================================================================

static constexpr uint32_t kQueueMagic = 0x59534351u; // 'YSCQ'

struct PcCommandQueueProxy {
    const void* const*       vtable;
    uint32_t                 magic;
    std::atomic<uint32_t>    refs;
    D3D12_COMMAND_QUEUE_DESC desc;
    ID3D12CommandQueue*      real;
};

template <size_t Slot>
HRESULT __stdcall queue_missing(PcCommandQueueProxy*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 3u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] Unimplemented queue slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return S_OK;
}

HRESULT __stdcall queue_qi(PcCommandQueueProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall queue_addref(PcCommandQueueProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall queue_release(PcCommandQueueProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) {
        if (self->real) self->real->Release();
        delete self;
    }
    return r;
}
HRESULT __stdcall queue_get_priv(PcCommandQueueProxy* self, REFGUID g, UINT* sz, void* d) {
    return self->real ? self->real->GetPrivateData(g, sz, d) : E_FAIL;
}
HRESULT __stdcall queue_set_priv(PcCommandQueueProxy* self, REFGUID g, UINT sz, const void* d) {
    return self->real ? self->real->SetPrivateData(g, sz, d) : E_FAIL;
}
HRESULT __stdcall queue_set_priv_iface(PcCommandQueueProxy* self, REFGUID g, const IUnknown* p) {
    return self->real ? self->real->SetPrivateDataInterface(g, p) : E_FAIL;
}
HRESULT __stdcall queue_set_name(PcCommandQueueProxy* self, LPCWSTR n) {
    return self->real ? self->real->SetName(n) : S_OK;
}
HRESULT __stdcall queue_get_device(PcCommandQueueProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
void __stdcall queue_execute(PcCommandQueueProxy* self, UINT count, void* const* lists) {
    if (!self->real || count == 0 || !lists) return;
    g_stat_execs.fetch_add(count, std::memory_order_relaxed);
    std::vector<ID3D12CommandList*> raw;
    raw.reserve(count);
    for (UINT i = 0; i < count; ++i) {
        if (ID3D12CommandList* l = unwrap_list(lists[i])) raw.push_back(l);
    }
    if (!raw.empty()) {
        self->real->ExecuteCommandLists(static_cast<UINT>(raw.size()), raw.data());
    }
}
void __stdcall queue_execute_x(PcCommandQueueProxy* self, UINT count, void* const* lists, uint64_t, uint32_t) {
    queue_execute(self, count, lists);
}
void __stdcall queue_marker(PcCommandQueueProxy*) {}
HRESULT __stdcall queue_signal(PcCommandQueueProxy* self, void* fence, UINT64 val) {
    PcFenceProxy* proxy = nullptr;
    ID3D12Fence* real_f = unwrap_fence(fence, &proxy);
    if (!self->real || !real_f) return S_OK;
    const HRESULT hr = self->real->Signal(real_f, val);
    if (proxy) proxy->shadow_value.store(val, std::memory_order_release);
    return hr;
}
HRESULT __stdcall queue_signal2_x(PcCommandQueueProxy* self, void* fence, UINT64 val, uint32_t) {
    return queue_signal(self, fence, val);
}
HRESULT __stdcall queue_wait(PcCommandQueueProxy* self, void* fence, UINT64 val) {
    ID3D12Fence* real_f = unwrap_fence(fence);
    return (self->real && real_f) ? self->real->Wait(real_f, val) : S_OK;
}
HRESULT __stdcall queue_ts_freq(PcCommandQueueProxy* self, UINT64* out) {
    if (!out) return E_INVALIDARG;
    if (self->real && SUCCEEDED(self->real->GetTimestampFrequency(out))) return S_OK;
    *out = 1000000000ULL;
    return S_OK;
}
D3D12_COMMAND_QUEUE_DESC* __stdcall queue_desc(PcCommandQueueProxy* self, D3D12_COMMAND_QUEUE_DESC* out) {
    if (out) *out = self->desc;
    return out;
}
HRESULT __stdcall queue_noop_ok(PcCommandQueueProxy*) { return S_OK; }
struct PcPresentPlaneParams {
    uint64_t     token;
    uint32_t     resource_count;
    uint32_t     pad;
    void* const* resources;
    const void*  source_rect;
    const void*  dest_rect;
    uint32_t     color_space;
    uint32_t     rest[7];
};
static_assert(sizeof(PcPresentPlaneParams) == 72, "PresentPlaneParams ABI size");

static bool pc_inspect_resource_dims(const void* res, uint64_t* w, uint64_t* h, uint32_t* fmt, uint64_t* nonzero_qwords);

HRESULT __stdcall queue_present_x(PcCommandQueueProxy*, UINT planes, const void* plane_params, const void*) {
    static std::atomic<uint64_t> frames{0};
    const uint64_t f = frames.fetch_add(1, std::memory_order_relaxed) + 1u;
    if (g_present_hook_fn) {
        g_present_hook_fn(f, planes);
    }
    if (f <= 3u || (f % 120u) == 0u) {
        uint64_t pw = 0, ph = 0, nz = 0;
        uint32_t pfmt = 0, cspace = 0;
        if (planes > 0 && plane_params) {
            const auto* pl = static_cast<const PcPresentPlaneParams*>(plane_params);
            cspace = pl->color_space;
            if (pl->resource_count > 0 && pl->resources && pl->resources[0]) {
                pc_inspect_resource_dims(pl->resources[0], &pw, &ph, &pfmt, &nz);
            }
        }
        char msg[260];
        std::snprintf(msg, sizeof(msg),
                      "[D3D12] PresentX frame=%llu planes=%u (%llux%llu fmt=%u cs=%u nz=%llu) | draws=%llu dispatches=%llu clears=%llu execs=%llu res=%llu psos=%llu",
                      static_cast<unsigned long long>(f), planes,
                      static_cast<unsigned long long>(pw), static_cast<unsigned long long>(ph), pfmt, cspace,
                      static_cast<unsigned long long>(nz),
                      static_cast<unsigned long long>(g_stat_draws.load(std::memory_order_relaxed)),
                      static_cast<unsigned long long>(g_stat_dispatches.load(std::memory_order_relaxed)),
                      static_cast<unsigned long long>(g_stat_clears.load(std::memory_order_relaxed)),
                      static_cast<unsigned long long>(g_stat_execs.load(std::memory_order_relaxed)),
                      static_cast<unsigned long long>(g_stat_resources.load(std::memory_order_relaxed)),
                      static_cast<unsigned long long>(g_stat_psos.load(std::memory_order_relaxed)));
        pc_platform_error_report(S_OK, msg);
    }
    return S_OK;
}

template <size_t... Is>
constexpr auto make_queue_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&queue_missing<Is>)... };
}

std::array<const void*, 40> build_queue_vtable(bool newer) {
    auto slot = [newer](size_t s) { return (newer && s >= 14u) ? (s + 2u) : s; };
    auto v = make_queue_vtable(std::make_index_sequence<40>{});
    v[0]  = reinterpret_cast<const void*>(&queue_qi);
    v[1]  = reinterpret_cast<const void*>(&queue_addref);
    v[2]  = reinterpret_cast<const void*>(&queue_release);
    v[3]  = reinterpret_cast<const void*>(&queue_get_priv);
    v[4]  = reinterpret_cast<const void*>(&queue_set_priv);
    v[5]  = reinterpret_cast<const void*>(&queue_set_priv_iface);
    v[6]  = reinterpret_cast<const void*>(&queue_set_name);
    v[7]  = reinterpret_cast<const void*>(&queue_get_device);
    v[10] = reinterpret_cast<const void*>(&queue_execute);
    v[11] = reinterpret_cast<const void*>(&queue_marker);
    v[12] = reinterpret_cast<const void*>(&queue_marker);
    v[13] = reinterpret_cast<const void*>(&queue_marker);
    v[slot(14)] = reinterpret_cast<const void*>(&queue_signal);
    v[slot(15)] = reinterpret_cast<const void*>(&queue_wait);
    v[slot(16)] = reinterpret_cast<const void*>(&queue_ts_freq);
    v[slot(21)] = reinterpret_cast<const void*>(&queue_noop_ok); // SuspendX (0xB8 newer)
    v[slot(22)] = reinterpret_cast<const void*>(&queue_noop_ok); // ResumeX (0xC0 newer)
    v[slot(26)] = reinterpret_cast<const void*>(&queue_desc);
    v[slot(29)] = reinterpret_cast<const void*>(&queue_noop_ok); // CopyPageMappingsBatchX
    v[slot(30)] = reinterpret_cast<const void*>(&queue_present_x);
    v[slot(32)] = reinterpret_cast<const void*>(&queue_signal2_x);
    v[slot(33)] = reinterpret_cast<const void*>(&queue_execute_x);
    return v;
}

const void* const* queue_vtable(bool newer) {
    static const auto old_t = build_queue_vtable(false);
    static const auto new_t = build_queue_vtable(true);
    return newer ? new_t.data() : old_t.data();
}

// =========================================================================
// PcHeapProxy, PcResourceProxy, PcDescriptorHeapProxy, PcPipelineProxy
// Lazy discrete-VRAM creation so we NEVER hoard unused VRAM at startup!
// =========================================================================

static constexpr uint32_t kHeapMagic     = 0x59534850u; // 'YSHP'
static constexpr uint32_t kResourceMagic = 0x59535253u; // 'YSRS'
static constexpr uint32_t kDescHeapMagic = 0x59534448u; // 'YSDH'
static constexpr uint32_t kPipelineMagic = 0x59535053u; // 'YSPS'
static constexpr uint32_t kRootSigMagic  = 0x59535247u; // 'YSRG'

static uint64_t align_up_u64(uint64_t v, uint64_t a) {
    return (a <= 1u) ? v : ((v + a - 1u) & ~(a - 1u));
}

static uint64_t dxgi_format_bpp_block(DXGI_FORMAT fmt, uint64_t& out_block) {
    const uint32_t f = static_cast<uint32_t>(fmt);
    out_block = 1u;
    if (f >= 1u && f <= 4u) return 16u;
    if (f >= 5u && f <= 8u) return 12u;
    if (f >= 9u && f <= 22u) return 8u;
    if ((f >= 23u && f <= 47u) || f == 67u || (f >= 87u && f <= 93u)
        || f == 116u || f == 117u || f == 189u || f == 191u) return 4u;
    if (f >= 118u && f <= 120u) return 3u;
    if ((f >= 48u && f <= 59u) || f == 68u || f == 69u || f == 85u || f == 86u || f == 115u) return 2u;
    if ((f >= 60u && f <= 65u) || f == 190u) return 1u;
    if ((f >= 70u && f <= 72u) || (f >= 79u && f <= 81u)) { out_block = 4u; return 8u; }
    if ((f >= 73u && f <= 78u) || (f >= 82u && f <= 84u) || (f >= 94u && f <= 99u)) { out_block = 4u; return 16u; }
    return 4u;
}

static D3D12_RESOURCE_ALLOCATION_INFO compute_resource_footprint(const D3D12_RESOURCE_DESC& desc) {
    const uint64_t min_align = (desc.SampleDesc.Count > 1u) ? (4ULL << 20) : 65536ULL;
    const uint64_t alignment = (desc.Alignment > min_align) ? desc.Alignment : min_align;
    if (desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER) {
        const uint64_t sz = align_up_u64(desc.Width ? desc.Width : 65536ULL, 65536ULL);
        return D3D12_RESOURCE_ALLOCATION_INFO{sz, alignment};
    }
    uint64_t block = 1u;
    const uint64_t elem = dxgi_format_bpp_block(desc.Format, block);
    const uint64_t depth0 = (desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D)
        ? (desc.DepthOrArraySize ? desc.DepthOrArraySize : 1u) : 1u;
    const uint64_t slices = (desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D)
        ? 1u : (desc.DepthOrArraySize ? desc.DepthOrArraySize : 1u);
    uint32_t mips = desc.MipLevels;
    if (mips == 0u) {
        uint64_t m = desc.Width;
        if (desc.Height > m) m = desc.Height;
        if (depth0 > m) m = depth0;
        mips = 1u;
        while (m > 1u) { m >>= 1u; ++mips; }
    }
    uint64_t chain = 0u;
    for (uint32_t mip = 0; mip < mips && mip < 16u; ++mip) {
        const uint64_t w = ((desc.Width >> mip) ? (desc.Width >> mip) : 1u);
        const uint64_t h = ((static_cast<uint64_t>(desc.Height) >> mip) ? (static_cast<uint64_t>(desc.Height) >> mip) : 1u);
        const uint64_t d = ((depth0 >> mip) ? (depth0 >> mip) : 1u);
        const uint64_t bw = (w + block - 1u) / block;
        const uint64_t bh = (h + block - 1u) / block;
        chain += bw * bh * d * elem;
    }
    const uint64_t samples = desc.SampleDesc.Count ? desc.SampleDesc.Count : 1u;
    const uint64_t total = align_up_u64(chain * slices * samples, alignment);
    return D3D12_RESOURCE_ALLOCATION_INFO{total ? total : alignment, alignment};
}

// --- PcHeapProxy ---
struct PcHeapProxy {
    const void* const*    vtable;
    uint32_t              magic;
    std::atomic<uint32_t> refs;
    D3D12_HEAP_DESC       desc;
    void*                 backing_mem;
    size_t                backing_bytes;
};

template <size_t Slot>
HRESULT __stdcall heap_missing(PcHeapProxy*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 2u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] Unimplemented heap slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return E_NOTIMPL;
}
HRESULT __stdcall heap_qi(PcHeapProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall heap_addref(PcHeapProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall heap_release(PcHeapProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) {
        if (self->backing_mem) VirtualFree(self->backing_mem, 0, MEM_RELEASE);
        delete self;
    }
    return r;
}
HRESULT __stdcall heap_noop(PcHeapProxy*) { return S_OK; }
HRESULT __stdcall heap_get_device(PcHeapProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
D3D12_HEAP_DESC* __stdcall heap_get_desc(PcHeapProxy* self, D3D12_HEAP_DESC* out) {
    if (out) *out = self->desc;
    return out;
}
template <size_t... Is>
constexpr auto make_heap_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&heap_missing<Is>)... };
}
const void* const* heap_vtable() {
    static const auto t = []() {
        auto v = make_heap_vtable(std::make_index_sequence<24>{});
        v[0] = reinterpret_cast<const void*>(&heap_qi);
        v[1] = reinterpret_cast<const void*>(&heap_addref);
        v[2] = reinterpret_cast<const void*>(&heap_release);
        v[3] = reinterpret_cast<const void*>(&heap_noop);
        v[4] = reinterpret_cast<const void*>(&heap_noop);
        v[5] = reinterpret_cast<const void*>(&heap_noop);
        v[6] = reinterpret_cast<const void*>(&heap_noop);
        v[7] = reinterpret_cast<const void*>(&heap_get_device);
        v[8] = reinterpret_cast<const void*>(&heap_get_desc);
        return v;
    }();
    return t.data();
}

// --- PcResourceProxy ---
struct PcResourceProxy {
    const void* const*    vtable;
    uint32_t              magic;
    std::atomic<uint32_t> refs;
    D3D12_RESOURCE_DESC   desc;
    D3D12_HEAP_PROPERTIES heap_props;
    D3D12_HEAP_FLAGS      heap_flags;
    uint64_t              gpu_va;
    void*                 owned_mem;
    uint64_t              xmem_attrs;
    bool                  from_xmem;
    PcHeapProxy*          placed_heap;
    ID3D12Resource*       lazy_host;
};

static bool pc_inspect_resource_dims(const void* res, uint64_t* w, uint64_t* h, uint32_t* fmt, uint64_t* nonzero_qwords) {
    if (!res) return false;
    const auto* r = static_cast<const PcResourceProxy*>(res);
    if (r->magic != kResourceMagic) return false;
    if (w) *w = r->desc.Width;
    if (h) *h = r->desc.Height;
    if (fmt) *fmt = static_cast<uint32_t>(r->desc.Format);
    if (nonzero_qwords) {
        uint64_t nz = 0u;
        const auto* p = reinterpret_cast<const uint64_t*>(static_cast<uintptr_t>(r->gpu_va));
        if (p) {
            for (size_t i = 0; i < 4096u; ++i) {
                if (p[i] != 0ULL) ++nz;
            }
        }
        *nonzero_qwords = nz;
    }
    return true;
}

static uint64_t compute_resource_xmem_attrs(const D3D12_RESOURCE_ALLOCATION_INFO& info, D3D12_HEAP_TYPE heap_kind) {
    constexpr uint64_t kGraphicsAllocator = 128ULL << 16;
    const uint64_t pages = (info.SizeInBytes >= (2ULL << 20)) ? 2ULL : 1ULL;
    const uint64_t mem_type = (heap_kind == D3D12_HEAP_TYPE_DEFAULT) ? 1ULL : 3ULL;
    uint64_t align_log2 = 0u;
    uint64_t a = info.Alignment ? info.Alignment : 65536ULL;
    while (a > 1ULL) { a >>= 1u; ++align_log2; }
    return kGraphicsAllocator | (pages << 14) | (align_log2 << 24) | (mem_type << 29);
}

template <size_t Slot>
HRESULT __stdcall res_missing(PcResourceProxy*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 2u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] Unimplemented resource slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return E_NOTIMPL;
}
HRESULT __stdcall res_qi(PcResourceProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall res_addref(PcResourceProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall res_release(PcResourceProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) {
        if (self->lazy_host) self->lazy_host->Release();
        if (self->placed_heap) heap_release(self->placed_heap);
        if (self->owned_mem) {
            if (self->from_xmem && g_res_free_fn) {
                g_res_free_fn(self->owned_mem, self->xmem_attrs);
            } else {
                VirtualFree(self->owned_mem, 0, MEM_RELEASE);
            }
        }
        delete self;
    }
    return r;
}
HRESULT __stdcall res_noop(PcResourceProxy*) { return S_OK; }
HRESULT __stdcall res_get_device(PcResourceProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
HRESULT __stdcall res_map(PcResourceProxy* self, UINT, const D3D12_RANGE*, void** out_data) {
    if (out_data) *out_data = reinterpret_cast<void*>(static_cast<uintptr_t>(self->gpu_va));
    return S_OK;
}
void __stdcall res_unmap(PcResourceProxy*, UINT, const D3D12_RANGE*) {}
D3D12_RESOURCE_DESC* __stdcall res_get_desc(PcResourceProxy* self, D3D12_RESOURCE_DESC* out) {
    if (out) *out = self->desc;
    return out;
}
D3D12_GPU_VIRTUAL_ADDRESS __stdcall res_gpu_va(PcResourceProxy* self) {
    return self->gpu_va;
}
HRESULT __stdcall res_get_heap_props(PcResourceProxy* self, D3D12_HEAP_PROPERTIES* hp, D3D12_HEAP_FLAGS* hf) {
    if (hp) *hp = self->heap_props;
    if (hf) *hf = self->heap_flags;
    return S_OK;
}
template <size_t... Is>
constexpr auto make_res_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&res_missing<Is>)... };
}
const void* const* resource_vtable() {
    static const auto t = []() {
        auto v = make_res_vtable(std::make_index_sequence<32>{});
        v[0]  = reinterpret_cast<const void*>(&res_qi);
        v[1]  = reinterpret_cast<const void*>(&res_addref);
        v[2]  = reinterpret_cast<const void*>(&res_release);
        v[3]  = reinterpret_cast<const void*>(&res_noop);
        v[4]  = reinterpret_cast<const void*>(&res_noop);
        v[5]  = reinterpret_cast<const void*>(&res_noop);
        v[6]  = reinterpret_cast<const void*>(&res_noop);
        v[7]  = reinterpret_cast<const void*>(&res_get_device);
        v[8]  = reinterpret_cast<const void*>(&res_map);
        v[9]  = reinterpret_cast<const void*>(&res_unmap);
        v[10] = reinterpret_cast<const void*>(&res_get_desc);
        v[11] = reinterpret_cast<const void*>(&res_gpu_va);
        v[14] = reinterpret_cast<const void*>(&res_get_heap_props);
        return v;
    }();
    return t.data();
}

// --- PcDescriptorHeapProxy ---
struct PcDescriptorHeapProxy {
    const void* const*         vtable;
    uint32_t                   magic;
    std::atomic<uint32_t>      refs;
    D3D12_DESCRIPTOR_HEAP_DESC desc;
    uint64_t                   start_addr;
    void*                      owned_mem;
};

static uint32_t pc_console_desc_stride(D3D12_DESCRIPTOR_HEAP_TYPE type) {
    switch (type) {
    case D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV: return 32u;
    case D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER:     return 16u;
    case D3D12_DESCRIPTOR_HEAP_TYPE_RTV:         return 128u;
    case D3D12_DESCRIPTOR_HEAP_TYPE_DSV:         return 128u;
    default:                                     return 32u;
    }
}

template <size_t Slot>
HRESULT __stdcall dheap_missing(PcDescriptorHeapProxy*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 2u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] Unimplemented desc-heap slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return E_NOTIMPL;
}
HRESULT __stdcall dheap_qi(PcDescriptorHeapProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall dheap_addref(PcDescriptorHeapProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall dheap_release(PcDescriptorHeapProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) {
        if (self->owned_mem) VirtualFree(self->owned_mem, 0, MEM_RELEASE);
        delete self;
    }
    return r;
}
HRESULT __stdcall dheap_noop(PcDescriptorHeapProxy*) { return S_OK; }
HRESULT __stdcall dheap_get_device(PcDescriptorHeapProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
D3D12_DESCRIPTOR_HEAP_DESC* __stdcall dheap_get_desc(PcDescriptorHeapProxy* self, D3D12_DESCRIPTOR_HEAP_DESC* out) {
    if (out) *out = self->desc;
    return out;
}
uint64_t __stdcall dheap_start(PcDescriptorHeapProxy* self) {
    return self->start_addr;
}
template <size_t... Is>
constexpr auto make_dheap_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&dheap_missing<Is>)... };
}
const void* const* desc_heap_vtable() {
    static const auto t = []() {
        auto v = make_dheap_vtable(std::make_index_sequence<24>{});
        v[0]  = reinterpret_cast<const void*>(&dheap_qi);
        v[1]  = reinterpret_cast<const void*>(&dheap_addref);
        v[2]  = reinterpret_cast<const void*>(&dheap_release);
        v[3]  = reinterpret_cast<const void*>(&dheap_noop);
        v[4]  = reinterpret_cast<const void*>(&dheap_noop);
        v[5]  = reinterpret_cast<const void*>(&dheap_noop);
        v[6]  = reinterpret_cast<const void*>(&dheap_noop);
        v[7]  = reinterpret_cast<const void*>(&dheap_get_device);
        v[8]  = reinterpret_cast<const void*>(&dheap_get_desc);
        v[9]  = reinterpret_cast<const void*>(&dheap_start);
        v[10] = reinterpret_cast<const void*>(&dheap_start);
        return v;
    }();
    return t.data();
}

// --- PcPipelineProxy (lazy PSO: zero startup stall across 60,000+ RAGE PSOs) ---
struct PcPipelineProxy {
    const void* const*    vtable;
    uint32_t              magic;
    std::atomic<uint32_t> refs;
    uint32_t              packet[8];
    bool                  is_compute;
};

template <size_t Slot>
HRESULT __stdcall pso_missing(PcPipelineProxy*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 2u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] Unimplemented pipeline slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return E_NOTIMPL;
}
HRESULT __stdcall pso_qi(PcPipelineProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall pso_addref(PcPipelineProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall pso_release(PcPipelineProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) delete self;
    return r;
}
HRESULT __stdcall pso_noop(PcPipelineProxy*) { return S_OK; }
HRESULT __stdcall pso_get_device(PcPipelineProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
HRESULT __stdcall pso_cached_blob(PcPipelineProxy*, void** out) {
    if (out) *out = nullptr;
    return E_NOTIMPL;
}
template <size_t... Is>
constexpr auto make_pso_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&pso_missing<Is>)... };
}
const void* const* pipeline_vtable() {
    static const auto t = []() {
        auto v = make_pso_vtable(std::make_index_sequence<16>{});
        v[0] = reinterpret_cast<const void*>(&pso_qi);
        v[1] = reinterpret_cast<const void*>(&pso_addref);
        v[2] = reinterpret_cast<const void*>(&pso_release);
        v[3] = reinterpret_cast<const void*>(&pso_noop);
        v[4] = reinterpret_cast<const void*>(&pso_noop);
        v[5] = reinterpret_cast<const void*>(&pso_noop);
        v[6] = reinterpret_cast<const void*>(&pso_noop);
        v[7] = reinterpret_cast<const void*>(&pso_get_device);
        v[8] = reinterpret_cast<const void*>(&pso_cached_blob);
        return v;
    }();
    return t.data();
}

// --- PcRootSignatureProxy (handles console root signature blobs cleanly) ---
struct PcRootSigProxy {
    const void* const*    vtable;
    uint32_t              magic;
    std::atomic<uint32_t> refs;
    ID3D12RootSignature*  real;
};
HRESULT __stdcall rs_qi(PcRootSigProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall rs_addref(PcRootSigProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall rs_release(PcRootSigProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) {
        if (self->real) self->real->Release();
        delete self;
    }
    return r;
}
HRESULT __stdcall rs_noop(PcRootSigProxy*) { return S_OK; }
HRESULT __stdcall rs_get_device(PcRootSigProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
const void* const* root_sig_vtable() {
    static const std::array<const void*, 12> v = {
        reinterpret_cast<const void*>(&rs_qi),
        reinterpret_cast<const void*>(&rs_addref),
        reinterpret_cast<const void*>(&rs_release),
        reinterpret_cast<const void*>(&rs_noop),
        reinterpret_cast<const void*>(&rs_noop),
        reinterpret_cast<const void*>(&rs_noop),
        reinterpret_cast<const void*>(&rs_noop),
        reinterpret_cast<const void*>(&rs_get_device),
        reinterpret_cast<const void*>(&rs_noop),
        reinterpret_cast<const void*>(&rs_noop),
        reinterpret_cast<const void*>(&rs_noop),
        reinterpret_cast<const void*>(&rs_noop),
    };
    return v.data();
}

// =========================================================================
// PcDeviceProxy methods
// =========================================================================

template <size_t Slot>
HRESULT __stdcall dev_missing(PcDeviceProxy*) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 3u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] Unimplemented device slot 0x%zX", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return E_NOTIMPL;
}

HRESULT __stdcall dev_qi(PcDeviceProxy* self, REFIID riid, void** out) {
    if (!out) return E_POINTER;
    *out = nullptr;
    static constexpr GUID kDevIids[] = {
        {0x189819f1, 0x1db6, 0x4b57, {0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7}}, // ID3D12Device
        {0x77acce80, 0x638e, 0x4e65, {0x88, 0x95, 0xc1, 0xf2, 0x33, 0x86, 0x86, 0x3e}}, // Device1
        {0x30baa41e, 0xb15b, 0x475c, {0xa0, 0xbb, 0x1a, 0xf5, 0xc5, 0xb6, 0x43, 0x28}}, // Device2
        {0x81dadc15, 0x2bad, 0x4392, {0x93, 0xc5, 0x10, 0x13, 0x45, 0xc4, 0xaa, 0x98}}, // Device3
        {0xe865df17, 0xa9ee, 0x46f9, {0xa4, 0x63, 0x30, 0x98, 0x31, 0x5a, 0xa2, 0xe5}}, // Device4
        {0x8b4f173b, 0x2fea, 0x4b80, {0x8f, 0x58, 0x43, 0x07, 0x19, 0x1a, 0xb9, 0x5d}}, // Device5
        {0xc70b221b, 0x40e4, 0x4a17, {0x89, 0xaf, 0x02, 0x5a, 0x07, 0x27, 0xa6, 0xdc}}, // Device6
        {0x5c014b53, 0x68a1, 0x4b9b, {0x8b, 0xd1, 0xdd, 0x60, 0x46, 0xb9, 0x35, 0x8b}}, // Device7
        {0x728f1fa2, 0xea11, 0x4a9f, {0x9b, 0x52, 0x9b, 0x42, 0xa4, 0x84, 0xd5, 0xc9}}, // Device8
        {0x5405c344, 0xd457, 0x444e, {0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee, 0x39}}, // Device11
    };
    for (size_t i = 0; i < std::size(kDevIids); ++i) {
        if (guid_eq(riid, kDevIids[i])) {
            if (i == 9u) g_newer_abi.store(true, std::memory_order_relaxed);
            self->refs.fetch_add(1, std::memory_order_relaxed);
            *out = self;
            return S_OK;
        }
    }
    for (const auto& g : kDxgiDeviceIids) {
        if (guid_eq(riid, g)) {
            static_com_addref(&g_dxgi_device_proxy);
            *out = &g_dxgi_device_proxy;
            return S_OK;
        }
    }
    if (ID3D12Device5* d = real_dev()) {
        const HRESULT hr = d->QueryInterface(riid, out);
        if (SUCCEEDED(hr)) return hr;
    }
    char msg[128];
    std::snprintf(msg, sizeof(msg), "[D3D12] Device::QueryInterface unknown %08lx-%04x-%04x",
                  riid.Data1, riid.Data2, riid.Data3);
    pc_platform_error_report(E_NOINTERFACE, msg);
    return E_NOINTERFACE;
}

ULONG __stdcall dev_addref(PcDeviceProxy* self) {
    return self ? (self->refs.fetch_add(1, std::memory_order_relaxed) + 1u) : 1u;
}
ULONG __stdcall dev_release(PcDeviceProxy* self) {
    if (!self) return 0u;
    uint32_t cur = self->refs.load(std::memory_order_relaxed);
    while (cur > 1u && !self->refs.compare_exchange_weak(cur, cur - 1u)) {}
    return cur > 0 ? cur - 1u : 0u;
}

HRESULT __stdcall dev_get_priv(PcDeviceProxy*, REFGUID guid, UINT* sz, void* data) {
    ID3D12Device5* d = real_dev();
    return d ? d->GetPrivateData(guid, sz, data) : E_FAIL;
}
HRESULT __stdcall dev_set_priv(PcDeviceProxy*, REFGUID guid, UINT sz, const void* data) {
    ID3D12Device5* d = real_dev();
    return d ? d->SetPrivateData(guid, sz, data) : E_FAIL;
}
HRESULT __stdcall dev_set_priv_iface(PcDeviceProxy*, REFGUID guid, const IUnknown* p) {
    ID3D12Device5* d = real_dev();
    return d ? d->SetPrivateDataInterface(guid, p) : E_FAIL;
}
HRESULT __stdcall dev_set_name(PcDeviceProxy*, LPCWSTR name) {
    ID3D12Device5* d = real_dev();
    return d ? d->SetName(name) : S_OK;
}
UINT __stdcall dev_node_count(PcDeviceProxy*) { return 1u; }

HRESULT __stdcall dev_create_queue(PcDeviceProxy*, const D3D12_COMMAND_QUEUE_DESC* desc, REFIID, void** out) {
    ID3D12Device5* d = real_dev();
    if (!d || !desc || !out) return E_INVALIDARG;
    D3D12_COMMAND_QUEUE_DESC clean = *desc;
    clean.NodeMask = 0;
    clean.Flags = D3D12_COMMAND_QUEUE_FLAG_NONE;
    if (clean.Type != D3D12_COMMAND_LIST_TYPE_DIRECT
        && clean.Type != D3D12_COMMAND_LIST_TYPE_COMPUTE
        && clean.Type != D3D12_COMMAND_LIST_TYPE_COPY) {
        clean.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    }
    ID3D12CommandQueue* real_q = nullptr;
    const HRESULT hr = d->CreateCommandQueue(&clean, IID_PPV_ARGS(&real_q));
    if (FAILED(hr)) return hr;
    auto* proxy = new PcCommandQueueProxy{
        queue_vtable(g_newer_abi.load(std::memory_order_relaxed)),
        kQueueMagic,
        1u,
        clean,
        real_q
    };
    *out = proxy;
    return S_OK;
}

struct PcQueueDescX {
    uint32_t kind;
    uint32_t flags;
    uint32_t engine_or_pipe;
    uint32_t queue;
};
HRESULT __stdcall dev_create_queue_x(PcDeviceProxy* self, const PcQueueDescX* x, REFIID riid, void** out) {
    if (!x) return E_INVALIDARG;
    D3D12_COMMAND_QUEUE_DESC d{};
    d.Type = static_cast<D3D12_COMMAND_LIST_TYPE>(x->kind);
    d.Flags = D3D12_COMMAND_QUEUE_FLAG_NONE;
    d.NodeMask = 0;
    return dev_create_queue(self, &d, riid, out);
}

HRESULT __stdcall dev_create_allocator(PcDeviceProxy*, D3D12_COMMAND_LIST_TYPE type, REFIID, void** out) {
    ID3D12Device5* d = real_dev();
    if (!d || !out) return E_INVALIDARG;
    if (type != D3D12_COMMAND_LIST_TYPE_DIRECT
        && type != D3D12_COMMAND_LIST_TYPE_COMPUTE
        && type != D3D12_COMMAND_LIST_TYPE_COPY
        && type != D3D12_COMMAND_LIST_TYPE_BUNDLE) {
        type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    }
    ID3D12CommandAllocator* real_a = nullptr;
    const HRESULT hr = d->CreateCommandAllocator(type, IID_PPV_ARGS(&real_a));
    if (FAILED(hr)) return hr;
    auto* proxy = new PcCommandAllocatorProxy{
        allocator_vtable(),
        kAllocMagic,
        1u,
        type,
        real_a
    };
    *out = proxy;
    return S_OK;
}

HRESULT __stdcall dev_create_list(
    PcDeviceProxy*, UINT node_mask, D3D12_COMMAND_LIST_TYPE type, void* alloc,
    ID3D12PipelineState* pso, REFIID, void** out) {
    ID3D12Device5* d = real_dev();
    if (!d || !alloc || !out) return E_INVALIDARG;
    if (type != D3D12_COMMAND_LIST_TYPE_DIRECT
        && type != D3D12_COMMAND_LIST_TYPE_COMPUTE
        && type != D3D12_COMMAND_LIST_TYPE_COPY
        && type != D3D12_COMMAND_LIST_TYPE_BUNDLE) {
        type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    }
    ID3D12CommandAllocator* real_a = unwrap_allocator(alloc);
    ID3D12GraphicsCommandList* real_l = nullptr;
    const HRESULT hr = d->CreateCommandList(node_mask, type, real_a, pso, IID_PPV_ARGS(&real_l));
    if (FAILED(hr)) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[D3D12] CreateCommandList(type=%d, alloc=%p) failed",
                      static_cast<int>(type), static_cast<void*>(real_a));
        pc_platform_error_report(hr, msg);
        return hr;
    }
    auto* proxy = new PcCommandListProxy{};
    proxy->vtable = list_vtable(g_newer_abi.load(std::memory_order_relaxed));
    proxy->magic = kListMagic;
    proxy->refs.store(1u, std::memory_order_relaxed);
    proxy->kind = type;
    proxy->real = real_l;
    *out = proxy;
    return S_OK;
}

struct PcListDescX {
    uint32_t kind;
    uint32_t flags;
    uint32_t nodes;
    uint32_t barrier_batch;
};

HRESULT __stdcall dev_create_list_x(
    PcDeviceProxy* self, const PcListDescX* desc, void* alloc,
    ID3D12PipelineState* pso, REFIID riid, void** out) {
    if (!desc) return E_INVALIDARG;
    return dev_create_list(self, desc->nodes, static_cast<D3D12_COMMAND_LIST_TYPE>(desc->kind), alloc, pso, riid, out);
}

D3D12_RESOURCE_DESC sanitize_resource_desc(const D3D12_RESOURCE_DESC& in) {
    D3D12_RESOURCE_DESC r = in;
    if (r.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER) {
        r.Layout = D3D12_TEXTURE_LAYOUT_UNKNOWN; // Always native PC GPU tiling!
    } else {
        r.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    }
    if (r.SampleDesc.Count == 0) r.SampleDesc.Count = 1;
    r.Flags = static_cast<D3D12_RESOURCE_FLAGS>(static_cast<uint32_t>(r.Flags) & 0x3Fu);
    return r;
}

D3D12_HEAP_PROPERTIES sanitize_heap_props(const D3D12_HEAP_PROPERTIES& in) {
    D3D12_HEAP_PROPERTIES h = in;
    if (h.Type == D3D12_HEAP_TYPE_CUSTOM) {
        h.Type = (h.CPUPageProperty == D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE)
            ? D3D12_HEAP_TYPE_DEFAULT
            : D3D12_HEAP_TYPE_UPLOAD;
        h.CPUPageProperty = D3D12_CPU_PAGE_PROPERTY_UNKNOWN;
        h.MemoryPoolPreference = D3D12_MEMORY_POOL_UNKNOWN;
    }
    h.CreationNodeMask = 1;
    h.VisibleNodeMask = 1;
    return h;
}

D3D12_RESOURCE_ALLOCATION_INFO* __stdcall dev_alloc_info(
    void* a1, void* a2, UINT /*visible_mask*/, UINT num_descs, const D3D12_RESOURCE_DESC* descs) {
    auto* out = (a1 == &g_device_proxy)
        ? static_cast<D3D12_RESOURCE_ALLOCATION_INFO*>(a2)
        : static_cast<D3D12_RESOURCE_ALLOCATION_INFO*>(a1);
    if (!out) return nullptr;
    if (!descs || num_descs == 0) {
        *out = D3D12_RESOURCE_ALLOCATION_INFO{0, 65536};
        return out;
    }
    D3D12_RESOURCE_ALLOCATION_INFO total{0, 65536};
    for (UINT i = 0; i < num_descs; ++i) {
        const auto one = compute_resource_footprint(descs[i]);
        const uint64_t off = align_up_u64(total.SizeInBytes, one.Alignment);
        total.SizeInBytes = off + one.SizeInBytes;
        if (one.Alignment > total.Alignment) total.Alignment = one.Alignment;
    }
    *out = total;
    return out;
}

struct PcResourceDesc1 {
    D3D12_RESOURCE_DESC desc;
    uint32_t mip_region[3];
    uint32_t _pad;
};
struct PcAllocationInfo1 {
    uint64_t offset;
    uint64_t alignment;
    uint64_t size;
};
D3D12_RESOURCE_ALLOCATION_INFO* __stdcall dev_alloc_info2(
    void* a1, void* a2, UINT /*visible_mask*/, UINT num_descs,
    const PcResourceDesc1* descs, PcAllocationInfo1* each) {
    auto* out = (a1 == &g_device_proxy)
        ? static_cast<D3D12_RESOURCE_ALLOCATION_INFO*>(a2)
        : static_cast<D3D12_RESOURCE_ALLOCATION_INFO*>(a1);
    if (!out) return nullptr;
    D3D12_RESOURCE_ALLOCATION_INFO total{0, 65536};
    if (descs) {
        for (UINT i = 0; i < num_descs; ++i) {
            const auto one = compute_resource_footprint(descs[i].desc);
            const uint64_t off = align_up_u64(total.SizeInBytes, one.Alignment);
            if (each) each[i] = PcAllocationInfo1{off, one.Alignment, one.SizeInBytes};
            total.SizeInBytes = off + one.SizeInBytes;
            if (one.Alignment > total.Alignment) total.Alignment = one.Alignment;
        }
    }
    *out = total;
    return out;
}

D3D12_HEAP_PROPERTIES* __stdcall dev_custom_heap_props(void* a1, void* a2, UINT nodes, D3D12_HEAP_TYPE kind) {
    auto* out = (a1 == &g_device_proxy)
        ? static_cast<D3D12_HEAP_PROPERTIES*>(a2)
        : static_cast<D3D12_HEAP_PROPERTIES*>(a1);
    if (out) {
        out->Type = D3D12_HEAP_TYPE_CUSTOM;
        out->CPUPageProperty = (kind == D3D12_HEAP_TYPE_DEFAULT)
            ? D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE
            : D3D12_CPU_PAGE_PROPERTY_WRITE_BACK;
        out->MemoryPoolPreference = D3D12_MEMORY_POOL_L0;
        out->CreationNodeMask = nodes ? nodes : 1u;
        out->VisibleNodeMask = nodes ? nodes : 1u;
    }
    return out;
}

HRESULT __stdcall dev_create_committed(
    PcDeviceProxy*, const D3D12_HEAP_PROPERTIES* hp, D3D12_HEAP_FLAGS hflags,
    const D3D12_RESOURCE_DESC* desc, D3D12_RESOURCE_STATES /*state*/,
    const D3D12_CLEAR_VALUE* /*clear*/, REFIID, void** out) {
    if (!hp || !desc || !out) return E_INVALIDARG;
    const auto info = compute_resource_footprint(*desc);
    const size_t alloc_sz = static_cast<size_t>(info.SizeInBytes ? info.SizeInBytes : 65536ULL);
    void* mem = nullptr;
    uint64_t attrs = 0u;
    bool from_xmem = false;
    if (g_res_alloc_fn) {
        attrs = compute_resource_xmem_attrs(info, hp->Type);
        mem = g_res_alloc_fn(alloc_sz, attrs);
        from_xmem = (mem != nullptr);
    }
    if (!mem) {
        mem = VirtualAlloc(nullptr, alloc_sz, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    }
    if (!mem) return E_OUTOFMEMORY;
    std::memset(mem, 0, alloc_sz);
    auto* proxy = new PcResourceProxy{
        resource_vtable(),
        kResourceMagic,
        1u,
        *desc,
        *hp,
        hflags,
        reinterpret_cast<uint64_t>(mem),
        mem,
        attrs,
        from_xmem,
        nullptr,
        nullptr
    };
    g_stat_resources.fetch_add(1, std::memory_order_relaxed);
    *out = proxy;
    return S_OK;
}

HRESULT __stdcall dev_create_committed3(
    PcDeviceProxy* self, const D3D12_HEAP_PROPERTIES* hp, D3D12_HEAP_FLAGS hflags,
    const D3D12_RESOURCE_DESC* desc, uint32_t /*layout*/, const D3D12_CLEAR_VALUE* clear,
    void* /*protected_session*/, uint32_t /*cast_count*/, const DXGI_FORMAT* /*casts*/,
    REFIID riid, void** out) {
    return dev_create_committed(self, hp, hflags, desc, D3D12_RESOURCE_STATE_COMMON, clear, riid, out);
}

HRESULT __stdcall dev_create_heap(PcDeviceProxy*, const D3D12_HEAP_DESC* desc, REFIID, void** out) {
    if (!desc || !out) return E_INVALIDARG;
    const size_t sz = static_cast<size_t>(desc->SizeInBytes ? desc->SizeInBytes : 65536ULL);
    void* mem = VirtualAlloc(nullptr, sz, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    if (!mem) return E_OUTOFMEMORY;
    auto* proxy = new PcHeapProxy{
        heap_vtable(),
        kHeapMagic,
        1u,
        *desc,
        mem,
        sz
    };
    *out = proxy;
    return S_OK;
}

HRESULT __stdcall dev_create_placed(
    PcDeviceProxy*, void* heap_ptr, UINT64 offset, const D3D12_RESOURCE_DESC* desc,
    D3D12_RESOURCE_STATES /*state*/, const D3D12_CLEAR_VALUE* /*clear*/, REFIID, void** out) {
    if (!heap_ptr || !desc || !out) return E_INVALIDARG;
    auto* hp = static_cast<PcHeapProxy*>(heap_ptr);
    if (hp->magic != kHeapMagic) return E_INVALIDARG;
    heap_addref(hp);
    auto* proxy = new PcResourceProxy{
        resource_vtable(),
        kResourceMagic,
        1u,
        *desc,
        hp->desc.Properties,
        hp->desc.Flags,
        reinterpret_cast<uint64_t>(hp->backing_mem) + offset,
        nullptr,
        0u,
        false,
        hp,
        nullptr
    };
    *out = proxy;
    return S_OK;
}

HRESULT __stdcall dev_create_at_address(
    PcDeviceProxy*, uint64_t address, const D3D12_RESOURCE_DESC* desc,
    uint32_t /*initial_layout*/, const D3D12_CLEAR_VALUE* /*clear*/, REFIID, void** out) {
    if (!desc || !out || address == 0u) return E_INVALIDARG;
    D3D12_HEAP_PROPERTIES default_hp{};
    default_hp.Type = D3D12_HEAP_TYPE_DEFAULT;
    default_hp.CreationNodeMask = 1;
    default_hp.VisibleNodeMask = 1;
    auto* proxy = new PcResourceProxy{
        resource_vtable(),
        kResourceMagic,
        1u,
        *desc,
        default_hp,
        D3D12_HEAP_FLAG_NONE,
        address,
        nullptr,
        0u,
        false,
        nullptr,
        nullptr
    };
    g_stat_resources.fetch_add(1, std::memory_order_relaxed);
    *out = proxy;
    return S_OK;
}

// Descriptor writes: record lightweight tagged descriptors into RAGE's CPU/GPU descriptor memory
static void write_desc_tag(D3D12_CPU_DESCRIPTOR_HANDLE h, uint32_t tag, uint64_t payload0, uint64_t payload1) {
    if (h.ptr < 0x10000ULL) return;
    auto* dst = reinterpret_cast<uint64_t*>(h.ptr);
    dst[0] = (static_cast<uint64_t>(tag) << 32) | 1ULL;
    dst[1] = payload0;
    dst[2] = payload1;
}
void __stdcall dev_create_cbv(PcDeviceProxy*, const D3D12_CONSTANT_BUFFER_VIEW_DESC* desc, D3D12_CPU_DESCRIPTOR_HANDLE h) {
    write_desc_tag(h, 0x43425631u, desc ? desc->BufferLocation : 0ULL, desc ? desc->SizeInBytes : 0ULL);
}
void __stdcall dev_create_srv(PcDeviceProxy*, void* res, const D3D12_SHADER_RESOURCE_VIEW_DESC*, D3D12_CPU_DESCRIPTOR_HANDLE h) {
    write_desc_tag(h, 0x53525631u, reinterpret_cast<uint64_t>(res), 0ULL);
}
void __stdcall dev_create_placed_srv(PcDeviceProxy*, const void* res_desc, const void* view_desc, D3D12_CPU_DESCRIPTOR_HANDLE h) {
    write_desc_tag(h, 0x50535256u, reinterpret_cast<uint64_t>(res_desc), reinterpret_cast<uint64_t>(view_desc));
}
void __stdcall dev_create_uav(PcDeviceProxy*, void* res, void* cnt, const D3D12_UNORDERED_ACCESS_VIEW_DESC*, D3D12_CPU_DESCRIPTOR_HANDLE h) {
    write_desc_tag(h, 0x55415631u, reinterpret_cast<uint64_t>(res), reinterpret_cast<uint64_t>(cnt));
}
void __stdcall dev_create_placed_uav(PcDeviceProxy*, const void* res_desc, const void* view_desc, D3D12_CPU_DESCRIPTOR_HANDLE h) {
    write_desc_tag(h, 0x50554156u, reinterpret_cast<uint64_t>(res_desc), reinterpret_cast<uint64_t>(view_desc));
}
void __stdcall dev_create_rtv(PcDeviceProxy*, void* res, const D3D12_RENDER_TARGET_VIEW_DESC*, D3D12_CPU_DESCRIPTOR_HANDLE h) {
    write_desc_tag(h, 0x52545631u, reinterpret_cast<uint64_t>(res), 0ULL);
}
void __stdcall dev_create_dsv(PcDeviceProxy*, void* res, const D3D12_DEPTH_STENCIL_VIEW_DESC*, D3D12_CPU_DESCRIPTOR_HANDLE h) {
    write_desc_tag(h, 0x44535631u, reinterpret_cast<uint64_t>(res), 0ULL);
}
void __stdcall dev_create_sampler(PcDeviceProxy*, const void*, D3D12_CPU_DESCRIPTOR_HANDLE h) {
    if (h.ptr >= 0x10000ULL) std::memset(reinterpret_cast<void*>(h.ptr), 0, 16u);
}
void __stdcall dev_copy_descs_simple(
    PcDeviceProxy*, UINT n, D3D12_CPU_DESCRIPTOR_HANDLE dst, D3D12_CPU_DESCRIPTOR_HANDLE src, D3D12_DESCRIPTOR_HEAP_TYPE type) {
    if (n == 0u || dst.ptr < 0x10000ULL || src.ptr < 0x10000ULL) return;
    const size_t bytes = static_cast<size_t>(n) * pc_console_desc_stride(type);
    std::memmove(reinterpret_cast<void*>(dst.ptr), reinterpret_cast<const void*>(src.ptr), bytes);
}
void __stdcall dev_copy_descs(
    PcDeviceProxy* self, UINT ndst, const D3D12_CPU_DESCRIPTOR_HANDLE* dsts, const UINT* dst_sizes,
    UINT nsrc, const D3D12_CPU_DESCRIPTOR_HANDLE* srcs, const UINT* src_sizes, D3D12_DESCRIPTOR_HEAP_TYPE type) {
    if (!dsts || !srcs || ndst == 0u || nsrc == 0u) return;
    const size_t stride = pc_console_desc_stride(type);
    UINT di = 0u, drem = dst_sizes ? dst_sizes[0] : 1u;
    uintptr_t dptr = dsts[0].ptr;
    for (UINT si = 0u; si < nsrc; ++si) {
        UINT srem = src_sizes ? src_sizes[si] : 1u;
        uintptr_t sptr = srcs[si].ptr;
        while (srem > 0u && di < ndst) {
            if (drem == 0u) {
                ++di;
                if (di >= ndst) break;
                drem = dst_sizes ? dst_sizes[di] : 1u;
                dptr = dsts[di].ptr;
                continue;
            }
            const UINT take = (srem < drem) ? srem : drem;
            dev_copy_descs_simple(self, take, D3D12_CPU_DESCRIPTOR_HANDLE{dptr}, D3D12_CPU_DESCRIPTOR_HANDLE{sptr}, type);
            dptr += static_cast<uintptr_t>(take) * stride;
            sptr += static_cast<uintptr_t>(take) * stride;
            drem -= take;
            srem -= take;
        }
    }
}
void __stdcall dev_copyable_footprints(
    PcDeviceProxy*, const D3D12_RESOURCE_DESC* desc, UINT first, UINT count, UINT64 base_off,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT* layouts, UINT* nrows, UINT64* row_sz, UINT64* total) {
    ID3D12Device5* d = real_dev();
    if (!d || !desc) return;
    const D3D12_RESOURCE_DESC clean = sanitize_resource_desc(*desc);
    d->GetCopyableFootprints(&clean, first, count, base_off, layouts, nrows, row_sz, total);
}

HRESULT __stdcall dev_check_feature(PcDeviceProxy*, D3D12_FEATURE feature, void* data, UINT size) {
    if (!data) return E_INVALIDARG;
    if (feature == D3D12_FEATURE_D3D12_OPTIONS && size == 64u) {
        static constexpr uint32_t kOpts[16] = {1, 1, 2, 3, 3, 1, 1, 1, 3, 40, 0, 0, 0, 0, 1, 2};
        std::memcpy(data, kOpts, sizeof(kOpts));
        return S_OK;
    }
    if (feature == D3D12_FEATURE_ARCHITECTURE && size == 16u) {
        auto* a = static_cast<uint32_t*>(data);
        if (a[0] != 0u) return E_INVALIDARG;
        a[1] = 0u; a[2] = 1u; a[3] = 1u;
        return S_OK;
    }
    if (feature == D3D12_FEATURE_FORMAT_SUPPORT && size == 12u) {
        auto* q = static_cast<uint32_t*>(data);
        q[1] = 0x7FFFFFFFu;
        q[2] = 0xFFFFu;
        return S_OK;
    }
    if (feature == D3D12_FEATURE_MULTISAMPLE_QUALITY_LEVELS && size == 16u) {
        auto* q = static_cast<uint32_t*>(data);
        q[3] = (q[1] == 1u || q[1] == 2u || q[1] == 4u || q[1] == 8u) ? 1u : 0u;
        return S_OK;
    }
    ID3D12Device5* d = real_dev();
    return d ? d->CheckFeatureSupport(feature, data, size) : E_FAIL;
}

struct PcDescHeapPlacement {
    uint64_t address;
    uint64_t size;
};
HRESULT __stdcall dev_create_desc_heap(PcDeviceProxy*, const D3D12_DESCRIPTOR_HEAP_DESC* desc, REFIID, void** out) {
    if (!desc || !out) return E_INVALIDARG;
    const uint64_t stride = pc_console_desc_stride(desc->Type);
    const uint64_t count = desc->NumDescriptors ? desc->NumDescriptors : 1u;
    const uint64_t bytes = stride * count;
    // Detect console placement extension immediately following D3D12_DESCRIPTOR_HEAP_DESC.
    PcDescHeapPlacement placement{};
    std::memcpy(&placement, desc + 1, sizeof(placement));
    uint64_t start = 0u;
    void* owned = nullptr;
    if (placement.address >= 0x10000ULL && placement.size == bytes) {
        start = placement.address;
    } else {
        owned = VirtualAlloc(nullptr, static_cast<size_t>(bytes), MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        if (!owned) return E_OUTOFMEMORY;
        start = reinterpret_cast<uint64_t>(owned);
    }
    auto* proxy = new PcDescriptorHeapProxy{
        desc_heap_vtable(),
        kDescHeapMagic,
        1u,
        *desc,
        start,
        owned
    };
    *out = proxy;
    return S_OK;
}

UINT __stdcall dev_desc_inc_size(PcDeviceProxy*, D3D12_DESCRIPTOR_HEAP_TYPE type) {
    return pc_console_desc_stride(type);
}

HRESULT __stdcall dev_create_root_sig(PcDeviceProxy*, UINT node_mask, const void* blob, SIZE_T len, REFIID, void** out) {
    if (!out) return E_INVALIDARG;
    ID3D12RootSignature* real_rs = nullptr;
    if (ID3D12Device5* d = real_dev(); d && blob && len > 0) {
        (void)d->CreateRootSignature(node_mask, blob, len, IID_PPV_ARGS(&real_rs));
    }
    auto* proxy = new PcRootSigProxy{root_sig_vtable(), kRootSigMagic, 1u, real_rs};
    *out = proxy;
    return S_OK;
}

static void log_first_shader_container(const char* kind, const void* bytecode, SIZE_T len) {
    static std::atomic<uint32_t> logged{0};
    if (!bytecode || len < 32u) return;
    if (logged.fetch_add(1u, std::memory_order_relaxed) >= 2u) return;
    const auto* b = static_cast<const uint8_t*>(bytecode);
    char fourcc[5] = {
        static_cast<char>(b[0]), static_cast<char>(b[1]),
        static_cast<char>(b[2]), static_cast<char>(b[3]), 0
    };
    uint32_t chunk_count = 0u;
    if (std::memcmp(b, "DXBC", 4) == 0 && len >= 32u) {
        std::memcpy(&chunk_count, b + 28, sizeof(uint32_t));
    }
    char chunks[64] = {};
    size_t pos = 0;
    const uint32_t max_c = (chunk_count > 8u) ? 8u : chunk_count;
    for (uint32_t i = 0; i < max_c && (32u + (i + 1u) * 4u) <= len; ++i) {
        uint32_t off = 0u;
        std::memcpy(&off, b + 32u + i * 4u, sizeof(uint32_t));
        if (off + 4u <= len && pos + 6u < sizeof(chunks)) {
            if (pos > 0) chunks[pos++] = ',';
            for (int k = 0; k < 4; ++k) {
                const uint8_t c = b[off + k];
                chunks[pos++] = (c >= 32 && c < 127) ? static_cast<char>(c) : '?';
            }
            chunks[pos] = 0;
        }
    }
    char msg[256];
    std::snprintf(
        msg, sizeof(msg),
        "[SHADER] First %s blob: magic=%.4s len=%zu chunks=%u [%s]",
        kind, fourcc, static_cast<size_t>(len), chunk_count, chunks);
    pc_platform_error_report(S_OK, msg);
}

HRESULT __stdcall dev_create_graphics_pso(PcDeviceProxy*, const void* desc, REFIID, void** out) {
    if (!out) return E_INVALIDARG;
    if (desc) {
        const auto* gd = static_cast<const D3D12_GRAPHICS_PIPELINE_STATE_DESC*>(desc);
        if (gd->VS.pShaderBytecode && gd->VS.BytecodeLength >= 32u) {
            log_first_shader_container("graphics-VS", gd->VS.pShaderBytecode, gd->VS.BytecodeLength);
        }
    }
    g_stat_psos.fetch_add(1, std::memory_order_relaxed);
    *out = new PcPipelineProxy{pipeline_vtable(), kPipelineMagic, 1u, {}, false};
    return S_OK;
}
HRESULT __stdcall dev_create_compute_pso(PcDeviceProxy*, const void* desc, REFIID, void** out) {
    if (!out) return E_INVALIDARG;
    if (desc) {
        const auto* cd = static_cast<const D3D12_COMPUTE_PIPELINE_STATE_DESC*>(desc);
        if (cd->CS.pShaderBytecode && cd->CS.BytecodeLength >= 32u) {
            log_first_shader_container("compute-CS", cd->CS.pShaderBytecode, cd->CS.BytecodeLength);
        }
    }
    g_stat_psos.fetch_add(1, std::memory_order_relaxed);
    *out = new PcPipelineProxy{pipeline_vtable(), kPipelineMagic, 1u, {}, true};
    return S_OK;
}
HRESULT __stdcall dev_create_compute_pso_x(
    PcDeviceProxy*, const void*, uint32_t, const void*, REFIID, void** out) {
    if (!out) return E_INVALIDARG;
    g_stat_psos.fetch_add(1, std::memory_order_relaxed);
    *out = new PcPipelineProxy{pipeline_vtable(), kPipelineMagic, 1u, {}, true};
    return S_OK;
}
HRESULT __stdcall dev_create_stream_pso(PcDeviceProxy*, const void* desc, REFIID, void** out) {
    if (!out) return E_INVALIDARG;
    static std::atomic<uint32_t> inspected{0};
    if (desc && inspected.load(std::memory_order_relaxed) < 2u) {
        const auto* s = static_cast<const D3D12_PIPELINE_STATE_STREAM_DESC*>(desc);
        if (s->pPipelineStateSubobjectStream && s->SizeInBytes >= 16u) {
            const auto* p = static_cast<const uint8_t*>(s->pPipelineStateSubobjectStream);
            size_t off = 0u;
            while (off + 8u <= s->SizeInBytes) {
                uint32_t type = 0u;
                std::memcpy(&type, p + off, sizeof(uint32_t));
                // Subobjects 1..5 are VS, PS, DS, HS, GS; 6 is CS (D3D12_SHADER_BYTECODE = 16 bytes after 8-byte header)
                if (type >= 1u && type <= 6u && off + 24u <= s->SizeInBytes) {
                    const void* code = nullptr;
                    SIZE_T      len  = 0u;
                    std::memcpy(&code, p + off + 8u, sizeof(void*));
                    std::memcpy(&len, p + off + 16u, sizeof(SIZE_T));
                    if (code && len >= 32u && inspected.fetch_add(1u, std::memory_order_relaxed) < 2u) {
                        log_first_shader_container(type == 6u ? "stream-CS" : "stream-VS/PS", code, len);
                    }
                    break;
                }
                break;
            }
        }
    }
    g_stat_psos.fetch_add(1, std::memory_order_relaxed);
    *out = new PcPipelineProxy{pipeline_vtable(), kPipelineMagic, 1u, {}, false};
    return S_OK;
}

HRESULT __stdcall dev_create_fence(PcDeviceProxy*, UINT64 init_val, D3D12_FENCE_FLAGS flags, REFIID, void** out) {
    ID3D12Device5* d = real_dev();
    if (!d || !out) return E_INVALIDARG;
    ID3D12Fence* real_f = nullptr;
    const HRESULT hr = d->CreateFence(init_val, flags, IID_PPV_ARGS(&real_f));
    if (FAILED(hr)) return hr;
    auto* proxy = new PcFenceProxy{
        fence_vtable(),
        kFenceMagic,
        1u,
        init_val,
        flags,
        real_f
    };
    *out = proxy;
    return S_OK;
}

// --- PcGenericChildProxy (CommandSignature / QueryHeap fallback) ---
struct PcGenericChildProxy {
    const void* const*    vtable;
    uint32_t              magic;
    std::atomic<uint32_t> refs;
    IUnknown*             real;
};
HRESULT __stdcall child_qi(PcGenericChildProxy* self, REFIID, void** out) {
    if (!out) return E_POINTER;
    self->refs.fetch_add(1, std::memory_order_relaxed);
    *out = self;
    return S_OK;
}
ULONG __stdcall child_addref(PcGenericChildProxy* self) {
    return self->refs.fetch_add(1, std::memory_order_relaxed) + 1u;
}
ULONG __stdcall child_release(PcGenericChildProxy* self) {
    const uint32_t r = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (r == 0u) {
        if (self->real) self->real->Release();
        delete self;
    }
    return r;
}
HRESULT __stdcall child_noop(PcGenericChildProxy*) { return S_OK; }
HRESULT __stdcall child_get_device(PcGenericChildProxy*, REFIID riid, void** out) {
    return dev_qi(&g_device_proxy, riid, out);
}
const void* const* generic_child_vtable() {
    static const std::array<const void*, 16> v = {
        reinterpret_cast<const void*>(&child_qi),
        reinterpret_cast<const void*>(&child_addref),
        reinterpret_cast<const void*>(&child_release),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_get_device),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
        reinterpret_cast<const void*>(&child_noop),
    };
    return v.data();
}

HRESULT __stdcall dev_create_query_heap(PcDeviceProxy*, const D3D12_QUERY_HEAP_DESC* desc, REFIID, void** out) {
    if (!desc || !out) return E_INVALIDARG;
    ID3D12QueryHeap* real_qh = nullptr;
    if (ID3D12Device5* d = real_dev()) {
        (void)d->CreateQueryHeap(desc, IID_PPV_ARGS(&real_qh));
    }
    *out = new PcGenericChildProxy{generic_child_vtable(), 0x59535148u, 1u, real_qh};
    return S_OK;
}

HRESULT __stdcall dev_create_cmd_sig(PcDeviceProxy*, const D3D12_COMMAND_SIGNATURE_DESC* desc, void* rs, REFIID, void** out) {
    if (!desc || !out) return E_INVALIDARG;
    ID3D12CommandSignature* real_cs = nullptr;
    bool pc_compat = (desc->pArgumentDescs != nullptr && desc->NumArgumentDescs > 0u);
    if (pc_compat) {
        for (UINT i = 0; i < desc->NumArgumentDescs; ++i) {
            // Standard PC indirect arg types are 0..8 (DRAW..UAV); console adds extended types >= 9.
            if (static_cast<uint32_t>(desc->pArgumentDescs[i].Type) > 8u) {
                pc_compat = false;
                break;
            }
        }
    }
    if (pc_compat) {
        if (ID3D12Device5* d = real_dev()) {
            ID3D12RootSignature* real_rs = nullptr;
            if (rs) {
                auto* p = static_cast<PcRootSigProxy*>(rs);
                real_rs = (p->magic == kRootSigMagic) ? p->real : static_cast<ID3D12RootSignature*>(rs);
            }
            if (!rs || real_rs) {
                (void)d->CreateCommandSignature(desc, real_rs, IID_PPV_ARGS(&real_cs));
            }
        }
    }
    *out = new PcGenericChildProxy{generic_child_vtable(), 0x59534353u, 1u, real_cs};
    return S_OK;
}

HRESULT __stdcall dev_ignore_ok(PcDeviceProxy*) { return S_OK; }

HRESULT __stdcall dev_set_frame_interval(PcDeviceProxy*, void*, uint32_t, uint32_t, uint32_t) { return S_OK; }
HRESULT __stdcall dev_schedule_frame(PcDeviceProxy*, uint32_t, uint64_t, uint32_t) { return S_OK; }
uint64_t __stdcall dev_wait_frame_event(PcDeviceProxy*, uint32_t, uint64_t, void*) {
    // Pace to ~60 Hz so RAGE's render thread yields CPU to archive/shader boot workers
    // instead of spinning at 2,200+ FPS.
    Sleep(16u);
    return g_frame_token.fetch_add(1, std::memory_order_relaxed);
}
HRESULT __stdcall dev_frame_stats(PcDeviceProxy*, uint32_t count, void* out_stats) {
    if (out_stats && count > 0) std::memset(out_stats, 0, static_cast<size_t>(count) * 64u);
    return S_OK;
}

HRESULT __stdcall dev_unknown_pso(PcDeviceProxy*, const void*, REFIID, void** out) {
    if (out) *out = nullptr;
    return E_NOTIMPL;
}

template <size_t... Is>
constexpr auto make_device_vtable(std::index_sequence<Is...>) {
    return std::array<const void*, sizeof...(Is)>{ reinterpret_cast<const void*>(&dev_missing<Is>)... };
}

const void* const* device_vtable() {
    static const auto table = []() {
        auto t = make_device_vtable(std::make_index_sequence<160>{});
        t[0]   = reinterpret_cast<const void*>(&dev_qi);
        t[1]   = reinterpret_cast<const void*>(&dev_addref);
        t[2]   = reinterpret_cast<const void*>(&dev_release);
        t[3]   = reinterpret_cast<const void*>(&dev_get_priv);
        t[4]   = reinterpret_cast<const void*>(&dev_set_priv);
        t[5]   = reinterpret_cast<const void*>(&dev_set_priv_iface);
        t[6]   = reinterpret_cast<const void*>(&dev_set_name);
        t[7]   = reinterpret_cast<const void*>(&dev_node_count);
        t[8]   = reinterpret_cast<const void*>(&dev_create_queue);
        t[9]   = reinterpret_cast<const void*>(&dev_create_allocator);
        t[10]  = reinterpret_cast<const void*>(&dev_create_graphics_pso);  // 0x50
        t[11]  = reinterpret_cast<const void*>(&dev_create_compute_pso);   // 0x58
        t[12]  = reinterpret_cast<const void*>(&dev_create_list);
        t[13]  = reinterpret_cast<const void*>(&dev_check_feature);
        t[14]  = reinterpret_cast<const void*>(&dev_create_desc_heap);
        t[15]  = reinterpret_cast<const void*>(&dev_desc_inc_size);
        t[16]  = reinterpret_cast<const void*>(&dev_create_root_sig);
        t[17]  = reinterpret_cast<const void*>(&dev_create_cbv);
        t[18]  = reinterpret_cast<const void*>(&dev_create_srv);
        t[19]  = reinterpret_cast<const void*>(&dev_create_uav);
        t[20]  = reinterpret_cast<const void*>(&dev_create_rtv);
        t[21]  = reinterpret_cast<const void*>(&dev_create_dsv);
        t[22]  = reinterpret_cast<const void*>(&dev_create_sampler);
        t[23]  = reinterpret_cast<const void*>(&dev_copy_descs);
        t[24]  = reinterpret_cast<const void*>(&dev_copy_descs_simple);
        t[25]  = reinterpret_cast<const void*>(&dev_alloc_info);
        t[26]  = reinterpret_cast<const void*>(&dev_custom_heap_props);
        t[27]  = reinterpret_cast<const void*>(&dev_create_committed);
        t[28]  = reinterpret_cast<const void*>(&dev_create_heap);
        t[29]  = reinterpret_cast<const void*>(&dev_create_placed);
        t[36]  = reinterpret_cast<const void*>(&dev_create_fence);
        t[38]  = reinterpret_cast<const void*>(&dev_copyable_footprints);
        t[39]  = reinterpret_cast<const void*>(&dev_create_query_heap);
        t[41]  = reinterpret_cast<const void*>(&dev_create_cmd_sig);
        t[48]  = reinterpret_cast<const void*>(&dev_create_queue_x);       // 0x180 CreateCommandQueueX
        t[57]  = reinterpret_cast<const void*>(&dev_unknown_pso);          // 0x1C8
        t[61]  = reinterpret_cast<const void*>(&dev_create_sampler);       // 0x1E8 CreateSamplerX
        t[62]  = reinterpret_cast<const void*>(&dev_create_compute_pso_x); // 0x1F0 CreateComputePipelineStateX
        t[67]  = reinterpret_cast<const void*>(&dev_unknown_pso);          // 0x218
        t[69]  = reinterpret_cast<const void*>(&dev_ignore_ok);            // 0x228 debug error filter
        t[70]  = reinterpret_cast<const void*>(&dev_create_placed_srv);    // 0x230 CreatePlacedSRV
        t[71]  = reinterpret_cast<const void*>(&dev_create_placed_uav);    // 0x238 CreatePlacedUAV
        t[73]  = reinterpret_cast<const void*>(&dev_create_list_x);        // 0x248 CreateCommandListX
        t[74]  = reinterpret_cast<const void*>(&dev_ignore_ok);            // 0x250 RegisterPagePoolX
        t[75]  = reinterpret_cast<const void*>(&dev_ignore_ok);            // 0x258 UnregisterPagePoolX
        t[76]  = reinterpret_cast<const void*>(&dev_create_committed);     // 0x260 CreateCommittedResourceX
        t[78]  = reinterpret_cast<const void*>(&dev_set_frame_interval);   // 0x270
        t[79]  = reinterpret_cast<const void*>(&dev_schedule_frame);       // 0x278
        t[80]  = reinterpret_cast<const void*>(&dev_wait_frame_event);     // 0x280
        t[81]  = reinterpret_cast<const void*>(&dev_frame_stats);          // 0x288
        t[86]  = reinterpret_cast<const void*>(&dev_create_stream_pso);    // 0x2B0 CreatePipelineState
        t[108] = reinterpret_cast<const void*>(&dev_alloc_info2);          // 0x360 GetResourceAllocationInfo2
        t[127] = reinterpret_cast<const void*>(&dev_create_committed3);    // 0x3F8 CreateCommittedResource3
        t[133] = reinterpret_cast<const void*>(&dev_create_at_address);    // 0x428 CreatePlacedResourceAtAddress
        return t;
    }();
    return table.data();
}

} // namespace

HRESULT pc_d3d12_configure_virtual_memory(void* config_ptr) {
    if (!config_ptr) return E_INVALIDARG;
    auto* cfg = static_cast<D3D12VirtualMemoryCfg*>(config_ptr);
    SYSTEM_INFO si{};
    GetSystemInfo(&si);
    cfg->lowest = reinterpret_cast<uint64_t>(si.lpMinimumApplicationAddress);
    cfg->highest = reinterpret_cast<uint64_t>(si.lpMaximumApplicationAddress);
    return S_OK;
}

void pc_d3d12_set_resource_allocator(PcResourceAllocFn alloc_fn, PcResourceFreeFn free_fn) {
    g_res_alloc_fn = alloc_fn;
    g_res_free_fn = free_fn;
}

void pc_d3d12_set_present_callback(PcPresentHookFn present_fn) {
    g_present_hook_fn = present_fn;
}

HRESULT pc_d3d12_create_device(
    PcRenderer* renderer, void* /*adapter*/, const uint32_t* params, REFIID riid, void** out_dev) {
    if (!renderer || !renderer->is_initialized() || !params) {
        return E_INVALIDARG;
    }
    g_bound_renderer = renderer;
    g_device_proxy.vtable = device_vtable();
    g_device_proxy.out_of_line[0] = 1u;
    if (!out_dev) {
        return S_FALSE;
    }
    return dev_qi(&g_device_proxy, riid, out_dev);
}

} // namespace yellowstone::pc

#endif // _WIN32
