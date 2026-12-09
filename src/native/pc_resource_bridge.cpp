#include "yellowstone_pc_bridge.h"

#ifdef _WIN32

#include <algorithm>
#include <cstring>

namespace yellowstone::pc {

namespace {

inline uint32_t align_up_u32(uint32_t v, uint32_t align) {
    return (align <= 1u) ? v : ((v + align - 1u) & ~(align - 1u));
}

} // namespace

PcResourceBridge::~PcResourceBridge() {
    shutdown();
}

bool PcResourceBridge::initialize(PcRenderer* renderer, PcDescriptorManager* descriptors) {
    shutdown();
    if (!renderer || !renderer->is_initialized() || !descriptors) {
        return false;
    }
    renderer_ = renderer;
    descriptors_ = descriptors;
    return true;
}

void PcResourceBridge::shutdown() {
    std::lock_guard<std::mutex> lock(mutex_);
    if (renderer_ && renderer_->is_initialized()) {
        renderer_->device().wait_idle();
    }
    for (auto& [key, rec] : buffers_) {
        if (renderer_) {
            renderer_->vram().free_resource(rec.alloc);
        }
    }
    buffers_.clear();

    for (auto& slot : tex_slots_) {
        if (slot.in_use) {
            if (descriptors_ && slot.srv.valid()) {
                descriptors_->cbv_srv_uav().free_persistent(slot.srv.index);
            }
            if (renderer_) {
                renderer_->vram().free_resource(slot.alloc);
            }
            slot.in_use = false;
        }
    }
    tex_slots_.clear();
    tex_free_list_.clear();
    live_textures_.store(0, std::memory_order_relaxed);
    renderer_ = nullptr;
    descriptors_ = nullptr;
}

uint64_t PcResourceBridge::create_buffer(
    uint64_t owner_key,
    const void* initial_data,
    uint64_t byte_size,
    D3D12_RESOURCE_STATES final_state) {
    if (!renderer_ || !renderer_->is_initialized() || owner_key == 0 || byte_size == 0) {
        return 0;
    }

    VramAllocation alloc{};
    if (initial_data) {
        if (!renderer_->create_and_upload_buffer(initial_data, byte_size, final_state, alloc)) {
            return 0;
        }
        buffer_uploads_total_.fetch_add(1, std::memory_order_relaxed);
    } else {
        D3D12_RESOURCE_DESC rd{};
        rd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
        rd.Width = byte_size;
        rd.Height = 1;
        rd.DepthOrArraySize = 1;
        rd.MipLevels = 1;
        rd.Format = DXGI_FORMAT_UNKNOWN;
        rd.SampleDesc.Count = 1;
        rd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
        if (!renderer_->vram().allocate_resource(rd, final_state, nullptr, alloc)) {
            return 0;
        }
    }

    const uint64_t gpu_va = alloc.resource->GetGPUVirtualAddress();
    std::lock_guard<std::mutex> lock(mutex_);
    auto existing = buffers_.find(owner_key);
    if (existing != buffers_.end()) {
        renderer_->vram().free_resource(existing->second.alloc);
    }
    BufferRecord rec{};
    rec.alloc = std::move(alloc);
    rec.gpu_va = gpu_va;
    rec.byte_size = byte_size;
    rec.state = final_state;
    buffers_[owner_key] = std::move(rec);
    return gpu_va;
}

bool PcResourceBridge::update_buffer(uint64_t owner_key, const void* data, uint64_t byte_size) {
    if (!renderer_ || !renderer_->is_initialized() || !data || byte_size == 0) {
        return false;
    }
    // Re-create & upload cleanly into discrete VRAM so GPU never races with an in-flight draw.
    return create_buffer(owner_key, data, byte_size, D3D12_RESOURCE_STATE_GENERIC_READ) != 0;
}

uint64_t PcResourceBridge::lookup_buffer_gpu_va(uint64_t owner_key) const {
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = buffers_.find(owner_key);
    return (it != buffers_.end()) ? it->second.gpu_va : 0ULL;
}

bool PcResourceBridge::release_buffer(uint64_t owner_key) {
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = buffers_.find(owner_key);
    if (it == buffers_.end()) {
        return false;
    }
    if (renderer_) {
        renderer_->vram().free_resource(it->second.alloc);
    }
    buffers_.erase(it);
    return true;
}

uint64_t PcResourceBridge::acquire_texture_2d(
    const PcTextureCreateDesc& desc,
    const uint8_t* src_bytes,
    size_t src_size,
    DescriptorHandle* out_srv) {
    if (out_srv) *out_srv = DescriptorHandle{};
    if (!renderer_ || !renderer_->is_initialized() || !descriptors_
        || desc.width == 0 || desc.height == 0 || desc.bytes_per_elem == 0 || desc.block_dim == 0) {
        return 0;
    }

    VramAllocation tex_alloc{};
    bool cache_hit = false;

    // 1. Check VRAM-disciplined kept-texture LRU cache first (zero conversion / zero upload / zero extra VRAM!)
    if (desc.content_hash != 0) {
        KeptTextureEntry kept{};
        if (renderer_->vram().take_kept_texture(desc.content_hash, kept)) {
            if (kept.width == desc.width && kept.height == desc.height && kept.format == desc.format) {
                tex_alloc = std::move(kept.alloc);
                cache_hit = true;
                kept_cache_hits_total_.fetch_add(1, std::memory_order_relaxed);
            } else {
                renderer_->vram().free_resource(kept.alloc);
            }
        }
    }

    // 2. Cache miss: upload into a pure native PC `D3D12_TEXTURE_LAYOUT_UNKNOWN` GPU texture.
    if (!cache_hit) {
        if (!src_bytes || src_size == 0) {
            return 0;
        }
        const uint32_t w_elems = (desc.width + desc.block_dim - 1u) / desc.block_dim;
        const uint32_t h_elems = (desc.height + desc.block_dim - 1u) / desc.block_dim;
        const uint32_t src_pitch = (desc.src_pitch_elems != 0) ? desc.src_pitch_elems : w_elems;

        if (desc.swizzle == YS_SWIZZLE_LINEAR) {
            const uint32_t row_bytes = src_pitch * desc.bytes_per_elem;
            if (static_cast<size_t>(row_bytes) * h_elems > src_size) {
                return 0;
            }
            if (!renderer_->create_and_upload_texture_2d(
                    desc.width, desc.height, desc.format, src_bytes, row_bytes, h_elems, tex_alloc)) {
                return 0;
            }
        } else {
            // One-time AVX2 conversion from pre-swizzled retail archive bytes into native PC linear upload.
            const uint32_t linear_row_pitch = align_up_u32(w_elems * desc.bytes_per_elem, 256u);
            const size_t linear_bytes = static_cast<size_t>(linear_row_pitch) * h_elems;
            thread_local std::vector<uint8_t> scratch;
            if (scratch.size() < linear_bytes) {
                scratch.resize(linear_bytes);
            }
            YellowstoneSurface2DDesc sdesc{};
            sdesc.width_elems = w_elems;
            sdesc.height_elems = h_elems;
            sdesc.pitch_elems = src_pitch;
            sdesc.bytes_per_elem = desc.bytes_per_elem;
            sdesc.swizzle = desc.swizzle;
            sdesc.tail_x = desc.tail_x;
            sdesc.tail_y = desc.tail_y;
            sdesc.linear_row_pitch = linear_row_pitch;
            if (!yellowstone_detile_surface_2d(&sdesc, src_bytes, src_size, scratch.data(), linear_bytes)) {
                return 0;
            }
            disk_detiles_total_.fetch_add(1, std::memory_order_relaxed);
            if (!renderer_->create_and_upload_texture_2d(
                    desc.width, desc.height, desc.format, scratch.data(), linear_row_pitch, h_elems, tex_alloc)) {
                return 0;
            }
        }
        texture_uploads_total_.fetch_add(1, std::memory_order_relaxed);
    }

    // 3. Allocate shader-visible SRV in native PC descriptor heap.
    DescriptorHandle srv{};
    if (!descriptors_->cbv_srv_uav().alloc_persistent(srv)) {
        renderer_->vram().free_resource(tex_alloc);
        return 0;
    }
    D3D12_SHADER_RESOURCE_VIEW_DESC srvd{};
    srvd.Format = desc.format;
    srvd.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    srvd.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    srvd.Texture2D.MipLevels = 1;
    renderer_->device().device()->CreateShaderResourceView(tex_alloc.resource.Get(), &srvd, srv.cpu);

    // 4. Register handle slot.
    std::lock_guard<std::mutex> lock(mutex_);
    uint32_t slot_idx = 0;
    if (!tex_free_list_.empty()) {
        slot_idx = tex_free_list_.back();
        tex_free_list_.pop_back();
    } else {
        slot_idx = static_cast<uint32_t>(tex_slots_.size());
        tex_slots_.emplace_back();
    }
    TextureRecord& slot = tex_slots_[slot_idx];
    slot.in_use = true;
    slot.content_hash = desc.content_hash;
    slot.width = desc.width;
    slot.height = desc.height;
    slot.format = desc.format;
    slot.alloc = std::move(tex_alloc);
    slot.srv = srv;

    live_textures_.fetch_add(1, std::memory_order_relaxed);
    if (out_srv) *out_srv = srv;
    return make_handle(slot_idx, slot.generation);
}

bool PcResourceBridge::lookup_texture_srv(uint64_t handle, DescriptorHandle& out_srv) const {
    out_srv = DescriptorHandle{};
    if (!is_pc_texture_handle(handle)) return false;
    const uint32_t idx = static_cast<uint32_t>(handle & 0xFFFFFFu);
    const uint16_t gen = static_cast<uint16_t>((handle >> 24) & 0xFFFFu);
    std::lock_guard<std::mutex> lock(mutex_);
    if (idx >= tex_slots_.size()) return false;
    const TextureRecord& slot = tex_slots_[idx];
    if (!slot.in_use || slot.generation != gen) return false;
    out_srv = slot.srv;
    return true;
}

bool PcResourceBridge::release_texture(uint64_t handle) {
    if (!is_pc_texture_handle(handle)) return false;
    const uint32_t idx = static_cast<uint32_t>(handle & 0xFFFFFFu);
    const uint16_t gen = static_cast<uint16_t>((handle >> 24) & 0xFFFFu);

    VramAllocation alloc_to_handle{};
    DescriptorHandle srv_to_free{};
    uint64_t hash = 0;
    uint32_t w = 0, h = 0;
    DXGI_FORMAT fmt = DXGI_FORMAT_UNKNOWN;

    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (idx >= tex_slots_.size()) return false;
        TextureRecord& slot = tex_slots_[idx];
        if (!slot.in_use || slot.generation != gen) return false;
        alloc_to_handle = std::move(slot.alloc);
        srv_to_free = slot.srv;
        hash = slot.content_hash;
        w = slot.width;
        h = slot.height;
        fmt = slot.format;
        slot.in_use = false;
        slot.srv = DescriptorHandle{};
        slot.generation = static_cast<uint16_t>(slot.generation + 1u);
        if (slot.generation == 0) slot.generation = 1u;
        tex_free_list_.push_back(idx);
    }

    if (descriptors_ && srv_to_free.valid()) {
        descriptors_->cbv_srv_uav().free_persistent(srv_to_free.index);
    }
    if (renderer_) {
        if (hash != 0) {
            KeptTextureEntry entry{};
            entry.content_hash = hash;
            entry.alloc = std::move(alloc_to_handle);
            entry.width = w;
            entry.height = h;
            entry.mip_levels = 1;
            entry.format = fmt;
            entry.last_used = std::chrono::steady_clock::now();
            renderer_->vram().park_kept_texture(std::move(entry));
            kept_cache_parks_total_.fetch_add(1, std::memory_order_relaxed);
        } else {
            renderer_->vram().free_resource(alloc_to_handle);
        }
    }
    live_textures_.fetch_sub(1, std::memory_order_relaxed);
    return true;
}

PcBridgeStats PcResourceBridge::stats() const {
    PcBridgeStats s{};
    {
        std::lock_guard<std::mutex> lock(mutex_);
        s.live_buffers = static_cast<uint32_t>(buffers_.size());
    }
    s.live_textures = live_textures_.load(std::memory_order_relaxed);
    s.buffer_uploads_total = buffer_uploads_total_.load(std::memory_order_relaxed);
    s.texture_uploads_total = texture_uploads_total_.load(std::memory_order_relaxed);
    s.disk_detiles_total = disk_detiles_total_.load(std::memory_order_relaxed);
    s.kept_cache_hits_total = kept_cache_hits_total_.load(std::memory_order_relaxed);
    s.kept_cache_parks_total = kept_cache_parks_total_.load(std::memory_order_relaxed);
    return s;
}

} // namespace yellowstone::pc

#endif // _WIN32
