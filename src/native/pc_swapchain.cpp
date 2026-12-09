#include "yellowstone_pc_presentation.h"

#ifdef _WIN32

#include <algorithm>

namespace yellowstone::pc {

namespace {

constexpr wchar_t kWindowClassName[] = L"YellowstoneNativePcWindowClass";

std::wstring utf8_to_wide(const std::string& s) {
    if (s.empty()) return L"Yellowstone Native PC";
    const int n = MultiByteToWideChar(CP_UTF8, 0, s.c_str(), -1, nullptr, 0);
    if (n <= 1) return L"Yellowstone Native PC";
    std::wstring out(static_cast<size_t>(n - 1), L'\0');
    MultiByteToWideChar(CP_UTF8, 0, s.c_str(), -1, out.data(), n);
    return out;
}

} // namespace

PcSwapchainPresenter::~PcSwapchainPresenter() {
    shutdown();
}

LRESULT CALLBACK PcSwapchainPresenter::wnd_proc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    auto* self = reinterpret_cast<PcSwapchainPresenter*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
    if (msg == WM_NCCREATE) {
        const auto* cs = reinterpret_cast<const CREATESTRUCTW*>(lp);
        self = static_cast<PcSwapchainPresenter*>(cs->lpCreateParams);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(self));
    }
    if (self) {
        switch (msg) {
            case WM_CLOSE:
                self->should_close_ = true;
                DestroyWindow(hwnd);
                return 0;
            case WM_DESTROY:
                self->should_close_ = true;
                self->hwnd_ = nullptr;
                return 0;
            case WM_SIZE:
                if (wp != SIZE_MINIMIZED) {
                    const uint32_t nw = LOWORD(lp);
                    const uint32_t nh = HIWORD(lp);
                    if (nw > 0 && nh > 0 && (nw != self->width_ || nh != self->height_)) {
                        self->pending_resize_ = true;
                        self->pending_w_ = nw;
                        self->pending_h_ = nh;
                    }
                }
                return 0;
            default:
                break;
        }
    }
    return DefWindowProcW(hwnd, msg, wp, lp);
}

bool PcSwapchainPresenter::create_owned_window(const PcSwapchainConfig& cfg) {
    const HINSTANCE hinst = GetModuleHandleW(nullptr);
    WNDCLASSEXW wc{};
    wc.cbSize = sizeof(wc);
    wc.style = CS_HREDRAW | CS_VREDRAW;
    wc.lpfnWndProc = &PcSwapchainPresenter::wnd_proc;
    wc.hInstance = hinst;
    wc.hCursor = LoadCursorW(nullptr, MAKEINTRESOURCEW(32512));
    wc.lpszClassName = kWindowClassName;
    RegisterClassExW(&wc);

    const DWORD style = cfg.borderless
        ? (WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS)
        : (WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_CLIPSIBLINGS);
    RECT rc{0, 0, static_cast<LONG>(cfg.width), static_cast<LONG>(cfg.height)};
    AdjustWindowRectEx(&rc, style, FALSE, 0);

    const std::wstring wtitle = utf8_to_wide(cfg.title);
    hwnd_ = CreateWindowExW(
        0,
        kWindowClassName,
        wtitle.c_str(),
        style,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        rc.right - rc.left,
        rc.bottom - rc.top,
        nullptr,
        nullptr,
        hinst,
        this);
    if (!hwnd_) {
        return false;
    }
    owns_hwnd_ = true;
    if (!cfg.hidden) {
        ShowWindow(hwnd_, SW_SHOW);
        UpdateWindow(hwnd_);
    }
    return true;
}

bool PcSwapchainPresenter::acquire_backbuffers() {
    backbuffers_.resize(buffer_count_);
    rtv_handles_.resize(buffer_count_);
    for (uint32_t i = 0; i < buffer_count_; ++i) {
        if (FAILED(swapchain_->GetBuffer(i, IID_PPV_ARGS(&backbuffers_[i])))) {
            return false;
        }
        if (!descriptors_->rtv().alloc_persistent(rtv_handles_[i])) {
            return false;
        }
        D3D12_RENDER_TARGET_VIEW_DESC rtvd{};
        rtvd.Format = format_;
        rtvd.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2D;
        device_->device()->CreateRenderTargetView(backbuffers_[i].Get(), &rtvd, rtv_handles_[i].cpu);
    }
    return true;
}

void PcSwapchainPresenter::release_backbuffers() {
    for (auto& h : rtv_handles_) {
        if (h.valid() && descriptors_) {
            descriptors_->rtv().free_persistent(h.index);
        }
    }
    rtv_handles_.clear();
    backbuffers_.clear();
}

bool PcSwapchainPresenter::initialize(
    PcD3D12Device* device,
    PcVramManager* vram,
    PcDescriptorManager* descriptors,
    const PcSwapchainConfig& cfg,
    HWND external_hwnd) {
    shutdown();
    if (!device || !device->is_initialized() || !descriptors || cfg.width == 0 || cfg.height == 0 || cfg.buffer_count < 2) {
        return false;
    }
    device_ = device;
    vram_ = vram;
    descriptors_ = descriptors;
    width_ = cfg.width;
    height_ = cfg.height;
    buffer_count_ = cfg.buffer_count;
    format_ = cfg.format;
    vsync_ = cfg.vsync;
    should_close_ = false;
    pending_resize_ = false;
    frame_cursor_ = 0;
    frames_presented_ = 0;

    if (external_hwnd) {
        hwnd_ = external_hwnd;
        owns_hwnd_ = false;
    } else if (!create_owned_window(cfg)) {
        shutdown();
        return false;
    }

    if (!device_->create_swapchain(hwnd_, width_, height_, format_, buffer_count_, swapchain_)) {
        shutdown();
        return false;
    }
    if (!acquire_backbuffers()) {
        shutdown();
        return false;
    }

    cmd_allocs_.resize(buffer_count_);
    frame_fences_.assign(buffer_count_, 0);
    for (uint32_t i = 0; i < buffer_count_; ++i) {
        if (FAILED(device_->device()->CreateCommandAllocator(
                D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&cmd_allocs_[i])))) {
            shutdown();
            return false;
        }
    }
    if (FAILED(device_->device()->CreateCommandList(
            0, D3D12_COMMAND_LIST_TYPE_DIRECT, cmd_allocs_[0].Get(), nullptr, IID_PPV_ARGS(&cmd_list_)))) {
        shutdown();
        return false;
    }
    cmd_list_->Close();
    return true;
}

void PcSwapchainPresenter::shutdown() {
    if (device_ && device_->is_initialized()) {
        device_->wait_idle();
    }
    cmd_list_.Reset();
    cmd_allocs_.clear();
    frame_fences_.clear();
    release_backbuffers();
    swapchain_.Reset();
    if (owns_hwnd_ && hwnd_) {
        DestroyWindow(hwnd_);
    }
    hwnd_ = nullptr;
    owns_hwnd_ = false;
    device_ = nullptr;
    vram_ = nullptr;
    descriptors_ = nullptr;
}

bool PcSwapchainPresenter::pump_messages() {
    MSG msg{};
    while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) {
        if (msg.message == WM_QUIT) {
            should_close_ = true;
            return false;
        }
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    if (pending_resize_ && !should_close_) {
        const uint32_t w = pending_w_;
        const uint32_t h = pending_h_;
        pending_resize_ = false;
        resize(w, h);
    }
    return !should_close_;
}

bool PcSwapchainPresenter::resize(uint32_t new_width, uint32_t new_height) {
    if (!swapchain_ || !device_ || new_width == 0 || new_height == 0) {
        return false;
    }
    device_->wait_idle();
    release_backbuffers();
    const UINT flags = device_->caps().tearing_supported ? DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING : 0u;
    if (FAILED(swapchain_->ResizeBuffers(buffer_count_, new_width, new_height, format_, flags))) {
        return false;
    }
    width_ = new_width;
    height_ = new_height;
    return acquire_backbuffers();
}

bool PcSwapchainPresenter::begin_frame(PcFrameContext& out_frame) {
    out_frame = PcFrameContext{};
    if (!swapchain_ || !device_ || !cmd_list_ || should_close_) {
        return false;
    }
    const uint32_t fi = frame_cursor_ % buffer_count_;
    if (frame_fences_[fi] != 0) {
        device_->wait_for_direct_fence(frame_fences_[fi]);
    }

    descriptors_->begin_frame(fi);
    if (FAILED(cmd_allocs_[fi]->Reset()) || FAILED(cmd_list_->Reset(cmd_allocs_[fi].Get(), nullptr))) {
        return false;
    }

    const uint32_t bb = swapchain_->GetCurrentBackBufferIndex();
    D3D12_RESOURCE_BARRIER to_rt{};
    to_rt.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    to_rt.Transition.pResource = backbuffers_[bb].Get();
    to_rt.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
    to_rt.Transition.StateBefore = D3D12_RESOURCE_STATE_PRESENT;
    to_rt.Transition.StateAfter = D3D12_RESOURCE_STATE_RENDER_TARGET;
    cmd_list_->ResourceBarrier(1, &to_rt);

    descriptors_->bind_to_command_list(cmd_list_.Get());
    cmd_list_->OMSetRenderTargets(1, &rtv_handles_[bb].cpu, FALSE, nullptr);

    D3D12_VIEWPORT vp{0.0f, 0.0f, static_cast<float>(width_), static_cast<float>(height_), 0.0f, 1.0f};
    D3D12_RECT scissor{0, 0, static_cast<LONG>(width_), static_cast<LONG>(height_)};
    cmd_list_->RSSetViewports(1, &vp);
    cmd_list_->RSSetScissorRects(1, &scissor);

    out_frame.frame_index = fi;
    out_frame.backbuffer_index = bb;
    out_frame.cmd_list = cmd_list_.Get();
    out_frame.backbuffer = backbuffers_[bb].Get();
    out_frame.rtv = rtv_handles_[bb].cpu;
    out_frame.width = width_;
    out_frame.height = height_;
    return true;
}

bool PcSwapchainPresenter::end_frame_and_present(const PcFrameContext& frame) {
    if (!swapchain_ || !device_ || !cmd_list_) {
        return false;
    }
    D3D12_RESOURCE_BARRIER to_present{};
    to_present.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    to_present.Transition.pResource = frame.backbuffer;
    to_present.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
    to_present.Transition.StateBefore = D3D12_RESOURCE_STATE_RENDER_TARGET;
    to_present.Transition.StateAfter = D3D12_RESOURCE_STATE_PRESENT;
    cmd_list_->ResourceBarrier(1, &to_present);

    if (FAILED(cmd_list_->Close())) {
        return false;
    }

    ID3D12CommandList* lists[1] = {cmd_list_.Get()};
    device_->direct_queue()->ExecuteCommandLists(1, lists);

    const UINT sync_interval = vsync_ ? 1u : 0u;
    const UINT present_flags = (!vsync_ && device_->caps().tearing_supported) ? DXGI_PRESENT_ALLOW_TEARING : 0u;
    const HRESULT hr = swapchain_->Present(sync_interval, present_flags);
    if (FAILED(hr)) {
        return false;
    }

    const uint64_t fence = device_->signal_direct_fence();
    frame_fences_[frame.frame_index] = fence;
    ++frame_cursor_;
    ++frames_presented_;

    if (vram_) {
        vram_->end_frame(fence, device_->completed_direct_fence());
        vram_->trim_vram();
    }
    return true;
}

} // namespace yellowstone::pc

#endif // _WIN32
