#include "yellowstone_pc_presentation.h"

#ifdef _WIN32

namespace yellowstone::pc {

PcDescriptorAllocator::~PcDescriptorAllocator() {
    shutdown();
}

bool PcDescriptorAllocator::initialize(
    ID3D12Device* device,
    D3D12_DESCRIPTOR_HEAP_TYPE type,
    uint32_t persistent_capacity,
    uint32_t transient_per_frame,
    uint32_t frame_count,
    bool shader_visible) {
    shutdown();
    if (!device || frame_count == 0) {
        return false;
    }
    const uint32_t total = persistent_capacity + transient_per_frame * frame_count;
    if (total == 0) {
        return false;
    }

    D3D12_DESCRIPTOR_HEAP_DESC hd{};
    hd.Type = type;
    hd.NumDescriptors = total;
    hd.Flags = shader_visible ? D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE : D3D12_DESCRIPTOR_HEAP_FLAG_NONE;
    hd.NodeMask = 0;

    if (FAILED(device->CreateDescriptorHeap(&hd, IID_PPV_ARGS(&heap_)))) {
        return false;
    }

    type_ = type;
    shader_visible_ = shader_visible;
    desc_size_ = device->GetDescriptorHandleIncrementSize(type);
    persistent_cap_ = persistent_capacity;
    transient_per_frame_ = transient_per_frame;
    frame_count_ = frame_count;
    current_frame_ = 0;
    persistent_next_ = 0;
    persistent_used_ = 0;
    transient_cursor_ = 0;
    free_list_.clear();

    cpu_base_ = heap_->GetCPUDescriptorHandleForHeapStart();
    if (shader_visible_) {
        gpu_base_ = heap_->GetGPUDescriptorHandleForHeapStart();
    } else {
        gpu_base_.ptr = 0;
    }
    return true;
}

void PcDescriptorAllocator::shutdown() {
    std::lock_guard<std::mutex> lock(mutex_);
    heap_.Reset();
    free_list_.clear();
    persistent_next_ = 0;
    persistent_used_ = 0;
    transient_cursor_ = 0;
    desc_size_ = 0;
}

DescriptorHandle PcDescriptorAllocator::handle_at(uint32_t raw_index) const {
    DescriptorHandle h{};
    h.index = raw_index;
    h.cpu.ptr = cpu_base_.ptr + static_cast<SIZE_T>(raw_index) * desc_size_;
    if (shader_visible_) {
        h.gpu.ptr = gpu_base_.ptr + static_cast<UINT64>(raw_index) * desc_size_;
    } else {
        h.gpu.ptr = 0;
    }
    return h;
}

bool PcDescriptorAllocator::alloc_persistent(DescriptorHandle& out_handle) {
    out_handle = DescriptorHandle{};
    std::lock_guard<std::mutex> lock(mutex_);
    if (!heap_) return false;
    uint32_t idx = UINT32_MAX;
    if (!free_list_.empty()) {
        idx = free_list_.back();
        free_list_.pop_back();
    } else if (persistent_next_ < persistent_cap_) {
        idx = persistent_next_++;
    } else {
        return false;
    }
    ++persistent_used_;
    out_handle = handle_at(idx);
    return true;
}

void PcDescriptorAllocator::free_persistent(uint32_t index) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (index >= persistent_cap_) return;
    free_list_.push_back(index);
    if (persistent_used_ > 0) --persistent_used_;
}

bool PcDescriptorAllocator::alloc_transient_run(uint32_t count, DescriptorHandle& out_first) {
    out_first = DescriptorHandle{};
    if (count == 0) return false;
    std::lock_guard<std::mutex> lock(mutex_);
    if (!heap_ || transient_cursor_ + count > transient_per_frame_) {
        return false;
    }
    const uint32_t base = persistent_cap_ + current_frame_ * transient_per_frame_ + transient_cursor_;
    transient_cursor_ += count;
    out_first = handle_at(base);
    return true;
}

void PcDescriptorAllocator::begin_frame(uint32_t frame_index) {
    std::lock_guard<std::mutex> lock(mutex_);
    current_frame_ = frame_index % frame_count_;
    transient_cursor_ = 0;
}

bool PcDescriptorManager::initialize(ID3D12Device* device, uint32_t frame_count) {
    shutdown();
    if (!device) return false;
    // Sized generously for modern open-world PC rendering while staying within Tier 1/2/3 limits:
    // - CBV/SRV/UAV shader-visible: 65,536 persistent + 32,768/frame transient (163,840 total)
    // - RTV: 512 persistent
    // - DSV: 128 persistent
    // - Sampler shader-visible: 1024 persistent + 256/frame transient (1792 <= 2048 hardware limit!)
    if (!cbv_srv_uav_.initialize(device, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 65536u, 32768u, frame_count, true)) {
        shutdown();
        return false;
    }
    if (!rtv_.initialize(device, D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 512u, 0u, 1u, false)) {
        shutdown();
        return false;
    }
    if (!dsv_.initialize(device, D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 128u, 0u, 1u, false)) {
        shutdown();
        return false;
    }
    if (!sampler_.initialize(device, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 1024u, 256u, frame_count, true)) {
        shutdown();
        return false;
    }
    return true;
}

void PcDescriptorManager::shutdown() {
    sampler_.shutdown();
    dsv_.shutdown();
    rtv_.shutdown();
    cbv_srv_uav_.shutdown();
}

void PcDescriptorManager::begin_frame(uint32_t frame_index) {
    cbv_srv_uav_.begin_frame(frame_index);
    sampler_.begin_frame(frame_index);
}

void PcDescriptorManager::bind_to_command_list(ID3D12GraphicsCommandList* cmd) const {
    if (!cmd) return;
    ID3D12DescriptorHeap* heaps[2] = {cbv_srv_uav_.heap(), sampler_.heap()};
    cmd->SetDescriptorHeaps(2, heaps);
}

} // namespace yellowstone::pc

#endif // _WIN32
