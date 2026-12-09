#include "yellowstone_pc_renderer.h"

#ifdef _WIN32

#include <algorithm>
#include <cstdio>

namespace yellowstone::pc {

namespace {

std::string wide_to_utf8(const wchar_t* wstr) {
    if (!wstr || !wstr[0]) return {};
    const int needed = WideCharToMultiByte(CP_UTF8, 0, wstr, -1, nullptr, 0, nullptr, nullptr);
    if (needed <= 1) return {};
    std::string out(static_cast<size_t>(needed - 1), '\0');
    WideCharToMultiByte(CP_UTF8, 0, wstr, -1, out.data(), needed, nullptr, nullptr);
    return out;
}

} // namespace

PcD3D12Device::~PcD3D12Device() {
    shutdown();
}

bool PcD3D12Device::initialize(const PcDeviceConfig& cfg) {
    shutdown();

    UINT factory_flags = 0;
    if (cfg.enable_debug_layer) {
        Microsoft::WRL::ComPtr<ID3D12Debug> debug_ctrl;
        if (SUCCEEDED(D3D12GetDebugInterface(IID_PPV_ARGS(&debug_ctrl)))) {
            debug_ctrl->EnableDebugLayer();
            factory_flags |= DXGI_CREATE_FACTORY_DEBUG;
        }
    }

    if (FAILED(CreateDXGIFactory2(factory_flags, IID_PPV_ARGS(&factory_)))) {
        return false;
    }

    // Check native PC VRR / unlocked-framerate tearing support.
    BOOL allow_tearing = FALSE;
    if (SUCCEEDED(factory_->CheckFeatureSupport(
            DXGI_FEATURE_PRESENT_ALLOW_TEARING, &allow_tearing, sizeof(allow_tearing)))) {
        caps_.tearing_supported = (allow_tearing == TRUE);
    }

    // Enumerate highest-performance native PC GPU first (discrete RTX/Radeon/Arc).
    for (UINT idx = 0;; ++idx) {
        Microsoft::WRL::ComPtr<IDXGIAdapter4> cand;
        if (factory_->EnumAdapterByGpuPreference(
                idx, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IID_PPV_ARGS(&cand)) == DXGI_ERROR_NOT_FOUND) {
            break;
        }
        DXGI_ADAPTER_DESC3 desc{};
        if (FAILED(cand->GetDesc3(&desc))) {
            continue;
        }
        if ((desc.Flags & DXGI_ADAPTER_FLAG3_SOFTWARE) != 0) {
            continue;
        }
        Microsoft::WRL::ComPtr<ID3D12Device5> dev;
        if (SUCCEEDED(D3D12CreateDevice(cand.Get(), D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&dev)))) {
            adapter_ = std::move(cand);
            device_ = std::move(dev);
            caps_.adapter_name = wide_to_utf8(desc.Description);
            caps_.vendor_id = desc.VendorId;
            caps_.device_id = desc.DeviceId;
            caps_.dedicated_vram_bytes = static_cast<uint64_t>(desc.DedicatedVideoMemory);
            caps_.shared_system_bytes = static_cast<uint64_t>(desc.SharedSystemMemory);
            caps_.is_warp_fallback = false;
            break;
        }
    }

    // Graceful WARP software fallback for headless/CI environments without a hardware GPU.
    if (!device_ && cfg.allow_warp_fallback) {
        Microsoft::WRL::ComPtr<IDXGIAdapter4> warp;
        if (SUCCEEDED(factory_->EnumWarpAdapter(IID_PPV_ARGS(&warp)))) {
            Microsoft::WRL::ComPtr<ID3D12Device5> dev;
            if (SUCCEEDED(D3D12CreateDevice(warp.Get(), D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&dev)))) {
                DXGI_ADAPTER_DESC3 desc{};
                warp->GetDesc3(&desc);
                adapter_ = std::move(warp);
                device_ = std::move(dev);
                caps_.adapter_name = wide_to_utf8(desc.Description);
                caps_.vendor_id = desc.VendorId;
                caps_.device_id = desc.DeviceId;
                caps_.dedicated_vram_bytes = static_cast<uint64_t>(desc.DedicatedVideoMemory);
                caps_.shared_system_bytes = static_cast<uint64_t>(desc.SharedSystemMemory);
                caps_.is_warp_fallback = true;
            }
        }
    }

    if (!device_) {
        shutdown();
        return false;
    }

    // Query real PC GPU architecture & feature tiers.
    D3D12_FEATURE_DATA_ARCHITECTURE1 arch{};
    arch.NodeIndex = 0;
    if (SUCCEEDED(device_->CheckFeatureSupport(D3D12_FEATURE_ARCHITECTURE1, &arch, sizeof(arch)))) {
        caps_.is_discrete_gpu = (arch.UMA == FALSE) && !caps_.is_warp_fallback;
    }

    D3D12_FEATURE_DATA_D3D12_OPTIONS opts{};
    if (SUCCEEDED(device_->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, &opts, sizeof(opts)))) {
        caps_.binding_tier = static_cast<uint32_t>(opts.ResourceBindingTier);
        caps_.tiled_tier = static_cast<uint32_t>(opts.TiledResourcesTier);
    }

    D3D12_FEATURE_DATA_D3D12_OPTIONS5 opts5{};
    if (SUCCEEDED(device_->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS5, &opts5, sizeof(opts5)))) {
        caps_.raytracing_tier = static_cast<uint32_t>(opts5.RaytracingTier);
    }

    D3D12_FEATURE_DATA_SHADER_MODEL sm{};
    sm.HighestShaderModel = D3D_SHADER_MODEL_6_8;
    if (SUCCEEDED(device_->CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, &sm, sizeof(sm)))) {
        caps_.shader_model = static_cast<uint32_t>(sm.HighestShaderModel);
    }

    // Create native PC Direct, Compute, and Copy queues.
    auto make_queue = [&](D3D12_COMMAND_LIST_TYPE type, Microsoft::WRL::ComPtr<ID3D12CommandQueue>& out) -> bool {
        D3D12_COMMAND_QUEUE_DESC qd{};
        qd.Type = type;
        qd.Priority = D3D12_COMMAND_QUEUE_PRIORITY_NORMAL;
        qd.Flags = D3D12_COMMAND_QUEUE_FLAG_NONE;
        qd.NodeMask = 0;
        return SUCCEEDED(device_->CreateCommandQueue(&qd, IID_PPV_ARGS(&out)));
    };

    if (!make_queue(D3D12_COMMAND_LIST_TYPE_DIRECT, direct_queue_)
        || !make_queue(D3D12_COMMAND_LIST_TYPE_COMPUTE, compute_queue_)
        || !make_queue(D3D12_COMMAND_LIST_TYPE_COPY, copy_queue_)) {
        shutdown();
        return false;
    }

    if (FAILED(device_->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&direct_fence_)))) {
        shutdown();
        return false;
    }
    fence_event_ = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    if (!fence_event_) {
        shutdown();
        return false;
    }
    next_fence_value_ = 1;
    return true;
}

void PcD3D12Device::shutdown() {
    if (direct_queue_ && direct_fence_ && fence_event_) {
        wait_idle();
    }
    if (fence_event_) {
        CloseHandle(fence_event_);
        fence_event_ = nullptr;
    }
    direct_fence_.Reset();
    copy_queue_.Reset();
    compute_queue_.Reset();
    direct_queue_.Reset();
    device_.Reset();
    adapter_.Reset();
    factory_.Reset();
    caps_ = PcGpuCapabilities{};
    next_fence_value_ = 1;
}

bool PcD3D12Device::query_vram_usage(uint64_t& out_budget, uint64_t& out_usage) const {
    out_budget = 0;
    out_usage = 0;
    if (!adapter_) {
        return false;
    }
    DXGI_QUERY_VIDEO_MEMORY_INFO info{};
    const DXGI_MEMORY_SEGMENT_GROUP seg = caps_.is_discrete_gpu
        ? DXGI_MEMORY_SEGMENT_GROUP_LOCAL
        : DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL;
    if (FAILED(adapter_->QueryVideoMemoryInfo(0, seg, &info))) {
        return false;
    }
    out_budget = info.Budget;
    out_usage = info.CurrentUsage;
    return true;
}

uint64_t PcD3D12Device::signal_direct_fence() {
    if (!direct_queue_ || !direct_fence_) {
        return 0;
    }
    const uint64_t val = next_fence_value_++;
    if (FAILED(direct_queue_->Signal(direct_fence_.Get(), val))) {
        return 0;
    }
    return val;
}

uint64_t PcD3D12Device::completed_direct_fence() const {
    return direct_fence_ ? direct_fence_->GetCompletedValue() : 0;
}

void PcD3D12Device::wait_for_direct_fence(uint64_t fence_value) {
    if (!direct_fence_ || !fence_event_ || fence_value == 0) {
        return;
    }
    if (direct_fence_->GetCompletedValue() >= fence_value) {
        return;
    }
    if (SUCCEEDED(direct_fence_->SetEventOnCompletion(fence_value, fence_event_))) {
        WaitForSingleObject(fence_event_, INFINITE);
    }
}

void PcD3D12Device::wait_idle() {
    const uint64_t v = signal_direct_fence();
    if (v != 0) {
        wait_for_direct_fence(v);
    }
}

bool PcD3D12Device::create_swapchain(
    HWND hwnd,
    uint32_t width,
    uint32_t height,
    DXGI_FORMAT format,
    uint32_t buffer_count,
    Microsoft::WRL::ComPtr<IDXGISwapChain4>& out_swapchain) const {
    if (!factory_ || !direct_queue_ || !hwnd || width == 0 || height == 0 || buffer_count < 2) {
        return false;
    }
    DXGI_SWAP_CHAIN_DESC1 sd{};
    sd.Width = width;
    sd.Height = height;
    sd.Format = format;
    sd.Stereo = FALSE;
    sd.SampleDesc.Count = 1;
    sd.SampleDesc.Quality = 0;
    sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    sd.BufferCount = buffer_count;
    sd.Scaling = DXGI_SCALING_STRETCH;
    sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    sd.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
    sd.Flags = caps_.tearing_supported ? DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING : 0u;

    Microsoft::WRL::ComPtr<IDXGISwapChain1> sc1;
    if (FAILED(factory_->CreateSwapChainForHwnd(
            direct_queue_.Get(), hwnd, &sd, nullptr, nullptr, &sc1))) {
        return false;
    }
    // Disable DXGI legacy Alt+Enter interception; native PC window manager owns fullscreen/borderless.
    factory_->MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
    return SUCCEEDED(sc1.As(&out_swapchain));
}

} // namespace yellowstone::pc

#endif // _WIN32
