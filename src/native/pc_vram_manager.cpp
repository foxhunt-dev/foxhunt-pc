#include "yellowstone_pc_renderer.h"

#ifdef _WIN32

#include <algorithm>
#include <cstring>

namespace yellowstone::pc {

namespace {

constexpr uint64_t kKiB = 1024ULL;
constexpr uint64_t kMiB = 1024ULL * 1024ULL;
constexpr uint64_t kGiB = 1024ULL * 1024ULL * 1024ULL;

constexpr uint64_t kSmallTexThreshold   = 128ULL * kKiB;
constexpr uint64_t kSmallTexSlabBytes   = 16ULL * kMiB;
constexpr uint64_t kLargeTexSlabBytes   = 64ULL * kMiB;
constexpr uint64_t kRenderTargetSlab    = 64ULL * kMiB;
constexpr uint64_t kBufferSlabBytes     = 32ULL * kMiB;
constexpr uint64_t kBaseUploadChunkSize = 8ULL * kMiB;
constexpr uint32_t kUploadRingSlots     = 3u;
constexpr uint64_t kKeptAutoMinBytes    = 1536ULL * kMiB;
constexpr uint64_t kKeptAutoMaxBytes    = 3072ULL * kMiB;

inline uint64_t align_up_u64(uint64_t v, uint64_t align) {
    if (align <= 1) return v;
    return (v + align - 1ULL) & ~(align - 1ULL);
}

} // namespace

PcVramManager::~PcVramManager() {
    shutdown();
}

bool PcVramManager::initialize(PcD3D12Device* device, uint64_t user_vram_cap_bytes) {
    shutdown();
    if (!device || !device->is_initialized()) {
        return false;
    }
    device_ = device;
    user_vram_cap_bytes_ = user_vram_cap_bytes;

    // Pre-allocate 3 small (8 MiB) persistent upload ring chunks for zero-stall triple buffering.
    upload_chunks_.reserve(kUploadRingSlots);
    const auto now = std::chrono::steady_clock::now();
    for (uint32_t i = 0; i < kUploadRingSlots; ++i) {
        UploadChunk ch{};
        ch.capacity = kBaseUploadChunkSize;
        ch.last_used = now;

        D3D12_HEAP_PROPERTIES hp{};
        hp.Type = D3D12_HEAP_TYPE_UPLOAD;
        D3D12_RESOURCE_DESC rd{};
        rd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
        rd.Width = ch.capacity;
        rd.Height = 1;
        rd.DepthOrArraySize = 1;
        rd.MipLevels = 1;
        rd.Format = DXGI_FORMAT_UNKNOWN;
        rd.SampleDesc.Count = 1;
        rd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;

        if (FAILED(device_->device()->CreateCommittedResource(
                &hp, D3D12_HEAP_FLAG_NONE, &rd, D3D12_RESOURCE_STATE_GENERIC_READ,
                nullptr, IID_PPV_ARGS(&ch.buffer)))) {
            shutdown();
            return false;
        }
        D3D12_RANGE read_none{0, 0};
        void* mapped = nullptr;
        if (FAILED(ch.buffer->Map(0, &read_none, &mapped))) {
            shutdown();
            return false;
        }
        ch.cpu_base = static_cast<uint8_t*>(mapped);
        ch.gpu_base = ch.buffer->GetGPUVirtualAddress();
        upload_total_bytes_ += ch.capacity;
        upload_chunks_.push_back(std::move(ch));
    }
    active_upload_idx_ = 0;
    return true;
}

void PcVramManager::shutdown() {
    std::lock_guard<std::mutex> lock(mutex_);
    for (auto& entry : kept_lru_) {
        entry.alloc.resource.Reset();
    }
    kept_index_.clear();
    kept_lru_.clear();
    kept_bytes_ = 0;

    for (auto& ch : upload_chunks_) {
        if (ch.buffer && ch.cpu_base) {
            ch.buffer->Unmap(0, nullptr);
            ch.cpu_base = nullptr;
        }
        ch.buffer.Reset();
    }
    upload_chunks_.clear();
    upload_total_bytes_ = 0;

    slabs_.clear();
    slab_committed_bytes_ = 0;
    slab_live_bytes_ = 0;
    live_allocations_ = 0;
    device_ = nullptr;
}

VramPoolKind PcVramManager::classify_pool(const D3D12_RESOURCE_DESC& desc, uint64_t alloc_bytes) {
    if (desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER) {
        return VramPoolKind::Buffer;
    }
    if ((desc.Flags & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)) != 0) {
        return VramPoolKind::RenderTarget;
    }
    if (alloc_bytes <= kSmallTexThreshold) {
        return VramPoolKind::SmallTexture;
    }
    return VramPoolKind::LargeTexture;
}

uint64_t PcVramManager::slab_size_for_pool(VramPoolKind pool) {
    switch (pool) {
        case VramPoolKind::SmallTexture: return kSmallTexSlabBytes;
        case VramPoolKind::LargeTexture: return kLargeTexSlabBytes;
        case VramPoolKind::RenderTarget: return kRenderTargetSlab;
        case VramPoolKind::Buffer:       return kBufferSlabBytes;
    }
    return kBufferSlabBytes;
}

D3D12_HEAP_FLAGS PcVramManager::heap_flags_for_pool(VramPoolKind pool) {
    switch (pool) {
        case VramPoolKind::SmallTexture:
        case VramPoolKind::LargeTexture:
            return D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES;
        case VramPoolKind::RenderTarget:
            return D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES;
        case VramPoolKind::Buffer:
            return D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
    }
    return D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
}

uint64_t PcVramManager::compute_auto_kept_cap(uint64_t target_bytes) const {
    if (kept_cap_override_bytes_ > 0) {
        return kept_cap_override_bytes_;
    }
    if (target_bytes == 0) {
        return kKeptAutoMinBytes;
    }
    const uint64_t quarter = target_bytes / 4ULL;
    // On cards with < 6 GiB VRAM, stay proportional (quarter of budget) rather than exceeding budget.
    if (target_bytes < 6ULL * kGiB) {
        return quarter;
    }
    return std::clamp(quarter, kKeptAutoMinBytes, kKeptAutoMaxBytes);
}

bool PcVramManager::alloc_from_slab(
    VramPoolKind pool,
    uint64_t size,
    uint64_t align,
    HeapSlab*& out_slab,
    uint64_t& out_offset) {
    // First-fit search in existing slabs of the matching pool.
    for (auto& slab_ptr : slabs_) {
        HeapSlab& slab = *slab_ptr;
        if (slab.pool != pool) continue;
        for (size_t i = 0; i < slab.free_list.size(); ++i) {
            const FreeRange fr = slab.free_list[i];
            const uint64_t aligned = align_up_u64(fr.offset, align);
            const uint64_t pad = aligned - fr.offset;
            if (pad + size <= fr.size) {
                const uint64_t tail_off = aligned + size;
                const uint64_t tail_sz = (fr.offset + fr.size) - tail_off;
                slab.free_list.erase(slab.free_list.begin() + static_cast<ptrdiff_t>(i));
                if (pad > 0) {
                    slab.free_list.insert(slab.free_list.begin() + static_cast<ptrdiff_t>(i), FreeRange{fr.offset, pad});
                    ++i;
                }
                if (tail_sz > 0) {
                    slab.free_list.insert(slab.free_list.begin() + static_cast<ptrdiff_t>(i), FreeRange{tail_off, tail_sz});
                }
                slab.used_bytes += size;
                ++slab.live_count;
                slab_live_bytes_ += size;
                out_slab = &slab;
                out_offset = aligned;
                return true;
            }
        }
    }

    // Create a new D3D12_HEAP_TYPE_DEFAULT slab.
    const uint64_t slab_cap = slab_size_for_pool(pool);
    D3D12_HEAP_DESC hd{};
    hd.SizeInBytes = slab_cap;
    hd.Properties.Type = D3D12_HEAP_TYPE_DEFAULT;
    hd.Alignment = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;
    hd.Flags = heap_flags_for_pool(pool);

    Microsoft::WRL::ComPtr<ID3D12Heap> heap;
    if (FAILED(device_->device()->CreateHeap(&hd, IID_PPV_ARGS(&heap)))) {
        return false;
    }

    auto slab = std::make_unique<HeapSlab>();
    slab->id = next_slab_id_++;
    slab->pool = pool;
    slab->capacity = slab_cap;
    slab->heap = std::move(heap);
    slab->used_bytes = size;
    slab->live_count = 1;
    if (size < slab_cap) {
        slab->free_list.push_back(FreeRange{size, slab_cap - size});
    }
    slab_committed_bytes_ += slab_cap;
    slab_live_bytes_ += size;

    out_slab = slab.get();
    out_offset = 0;
    slabs_.push_back(std::move(slab));
    return true;
}

void PcVramManager::free_from_slab_locked(const VramAllocation& alloc) {
    if (alloc.dedicated) {
        if (slab_committed_bytes_ >= alloc.size) slab_committed_bytes_ -= alloc.size;
        if (slab_live_bytes_ >= alloc.size) slab_live_bytes_ -= alloc.size;
        return;
    }
    for (auto it = slabs_.begin(); it != slabs_.end(); ++it) {
        HeapSlab& slab = **it;
        if (slab.id != alloc.slab_id) continue;

        // Insert freed range sorted by offset and coalesce neighbors.
        auto pos = std::lower_bound(
            slab.free_list.begin(), slab.free_list.end(), alloc.heap_offset,
            [](const FreeRange& r, uint64_t off) { return r.offset < off; });
        pos = slab.free_list.insert(pos, FreeRange{alloc.heap_offset, alloc.size});

        if (pos + 1 != slab.free_list.end() && pos->offset + pos->size == (pos + 1)->offset) {
            pos->size += (pos + 1)->size;
            slab.free_list.erase(pos + 1);
        }
        if (pos != slab.free_list.begin() && (pos - 1)->offset + (pos - 1)->size == pos->offset) {
            (pos - 1)->size += pos->size;
            slab.free_list.erase(pos);
        }

        if (slab.used_bytes >= alloc.size) slab.used_bytes -= alloc.size;
        if (slab_live_bytes_ >= alloc.size) slab_live_bytes_ -= alloc.size;
        if (slab.live_count > 0) --slab.live_count;

        // Immediately release empty slabs back to Windows VRAM so VRAM never stays bloated.
        if (slab.live_count == 0) {
            if (slab_committed_bytes_ >= slab.capacity) slab_committed_bytes_ -= slab.capacity;
            slabs_.erase(it);
            ++slabs_reclaimed_total_;
        }
        return;
    }
}

bool PcVramManager::allocate_resource(
    const D3D12_RESOURCE_DESC& desc,
    D3D12_RESOURCE_STATES initial_state,
    const D3D12_CLEAR_VALUE* clear_value,
    VramAllocation& out_alloc) {
    out_alloc = VramAllocation{};
    if (!device_ || !device_->is_initialized()) {
        return false;
    }

    D3D12_RESOURCE_DESC req_desc = desc;
    // Force native PC GPU layout for textures (driver-optimal tiling, never console swizzle).
    if (req_desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER) {
        req_desc.Layout = D3D12_TEXTURE_LAYOUT_UNKNOWN;
    }

    const D3D12_RESOURCE_ALLOCATION_INFO info = device_->device()->GetResourceAllocationInfo(0, 1, &req_desc);
    if (info.SizeInBytes == UINT64_MAX || info.SizeInBytes == 0) {
        return false;
    }

    const VramPoolKind pool = classify_pool(req_desc, info.SizeInBytes);
    const uint64_t slab_cap = slab_size_for_pool(pool);
    const uint64_t align = std::max<uint64_t>(info.Alignment, D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT);

    std::lock_guard<std::mutex> lock(mutex_);

    // Large resources (> half a slab) get dedicated committed VRAM so they don't strand a slab.
    if (info.SizeInBytes > slab_cap / 2ULL) {
        D3D12_HEAP_PROPERTIES hp{};
        hp.Type = D3D12_HEAP_TYPE_DEFAULT;
        Microsoft::WRL::ComPtr<ID3D12Resource> res;
        if (FAILED(device_->device()->CreateCommittedResource(
                &hp, D3D12_HEAP_FLAG_NONE, &req_desc, initial_state, clear_value, IID_PPV_ARGS(&res)))) {
            return false;
        }
        out_alloc.id = next_alloc_id_++;
        out_alloc.pool = pool;
        out_alloc.slab_id = 0;
        out_alloc.heap_offset = 0;
        out_alloc.size = info.SizeInBytes;
        out_alloc.resource = std::move(res);
        out_alloc.dedicated = true;
        slab_committed_bytes_ += info.SizeInBytes;
        slab_live_bytes_ += info.SizeInBytes;
        ++live_allocations_;
        return true;
    }

    HeapSlab* slab = nullptr;
    uint64_t offset = 0;
    if (!alloc_from_slab(pool, info.SizeInBytes, align, slab, offset)) {
        return false;
    }

    Microsoft::WRL::ComPtr<ID3D12Resource> res;
    if (FAILED(device_->device()->CreatePlacedResource(
            slab->heap.Get(), offset, &req_desc, initial_state, clear_value, IID_PPV_ARGS(&res)))) {
        VramAllocation rollback{};
        rollback.slab_id = slab->id;
        rollback.heap_offset = offset;
        rollback.size = info.SizeInBytes;
        free_from_slab_locked(rollback);
        return false;
    }

    out_alloc.id = next_alloc_id_++;
    out_alloc.pool = pool;
    out_alloc.slab_id = slab->id;
    out_alloc.heap_offset = offset;
    out_alloc.size = info.SizeInBytes;
    out_alloc.resource = std::move(res);
    out_alloc.dedicated = false;
    ++live_allocations_;
    return true;
}

void PcVramManager::free_resource(VramAllocation& alloc) {
    if (alloc.id == 0) return;
    // Release D3D12Resource BEFORE freeing slab heap range so heap refcount drops cleanly.
    alloc.resource.Reset();
    std::lock_guard<std::mutex> lock(mutex_);
    free_from_slab_locked(alloc);
    if (live_allocations_ > 0) --live_allocations_;
    alloc = VramAllocation{};
}

bool PcVramManager::acquire_upload(uint64_t bytes, uint64_t alignment, UploadSlice& out_slice) {
    out_slice = UploadSlice{};
    if (!device_ || !device_->is_initialized() || bytes == 0) {
        return false;
    }
    const uint64_t align = std::max<uint64_t>(alignment, 256ULL);
    const auto now = std::chrono::steady_clock::now();

    std::lock_guard<std::mutex> lock(mutex_);
    if (!upload_chunks_.empty()) {
        UploadChunk& cur = upload_chunks_[active_upload_idx_];
        const uint64_t aligned = align_up_u64(cur.cursor, align);
        if (aligned + bytes <= cur.capacity) {
            cur.cursor = aligned + bytes;
            cur.last_used = now;
            out_slice.resource = cur.buffer.Get();
            out_slice.offset = aligned;
            out_slice.size = bytes;
            out_slice.cpu_ptr = cur.cpu_base + aligned;
            out_slice.gpu_va = cur.gpu_base + aligned;
            return true;
        }
    }

    // Overflow upload chunk (sized to fit, automatically released after 10s idle).
    const uint64_t cap = align_up_u64(std::max<uint64_t>(bytes, kBaseUploadChunkSize), 64ULL * kKiB);
    UploadChunk ch{};
    ch.capacity = cap;
    ch.cursor = bytes;
    ch.last_used = now;

    D3D12_HEAP_PROPERTIES hp{};
    hp.Type = D3D12_HEAP_TYPE_UPLOAD;
    D3D12_RESOURCE_DESC rd{};
    rd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    rd.Width = cap;
    rd.Height = 1;
    rd.DepthOrArraySize = 1;
    rd.MipLevels = 1;
    rd.Format = DXGI_FORMAT_UNKNOWN;
    rd.SampleDesc.Count = 1;
    rd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;

    if (FAILED(device_->device()->CreateCommittedResource(
            &hp, D3D12_HEAP_FLAG_NONE, &rd, D3D12_RESOURCE_STATE_GENERIC_READ,
            nullptr, IID_PPV_ARGS(&ch.buffer)))) {
        return false;
    }
    D3D12_RANGE read_none{0, 0};
    void* mapped = nullptr;
    if (FAILED(ch.buffer->Map(0, &read_none, &mapped))) {
        return false;
    }
    ch.cpu_base = static_cast<uint8_t*>(mapped);
    ch.gpu_base = ch.buffer->GetGPUVirtualAddress();
    upload_total_bytes_ += cap;

    out_slice.resource = ch.buffer.Get();
    out_slice.offset = 0;
    out_slice.size = bytes;
    out_slice.cpu_ptr = ch.cpu_base;
    out_slice.gpu_va = ch.gpu_base;

    upload_chunks_.push_back(std::move(ch));
    active_upload_idx_ = upload_chunks_.size() - 1;
    return true;
}

void PcVramManager::end_frame(uint64_t submitted_fence, uint64_t completed_fence) {
    const auto now = std::chrono::steady_clock::now();
    std::lock_guard<std::mutex> lock(mutex_);
    if (upload_chunks_.empty()) return;

    // Tag any chunk that was written this frame with `submitted_fence`.
    for (auto& ch : upload_chunks_) {
        if (ch.cursor > 0 && ch.retire_fence == 0) {
            ch.retire_fence = submitted_fence;
        }
    }

    // Recycle completed base ring chunks and shrink idle overflow chunks (> 10s unused).
    for (size_t i = upload_chunks_.size(); i > 0; --i) {
        const size_t idx = i - 1;
        auto& ch = upload_chunks_[idx];
        if (ch.retire_fence != 0 && ch.retire_fence <= completed_fence) {
            ch.cursor = 0;
            ch.retire_fence = 0;
        }
        const bool is_overflow = idx >= kUploadRingSlots;
        const bool idle_10s = (now - ch.last_used) >= std::chrono::seconds(10);
        if (is_overflow && ch.cursor == 0 && ch.retire_fence == 0 && idle_10s) {
            if (ch.buffer && ch.cpu_base) {
                ch.buffer->Unmap(0, nullptr);
            }
            if (upload_total_bytes_ >= ch.capacity) upload_total_bytes_ -= ch.capacity;
            upload_chunks_.erase(upload_chunks_.begin() + static_cast<ptrdiff_t>(idx));
        }
    }

    // Pick a clean base ring slot for the next frame.
    active_upload_idx_ = (active_upload_idx_ + 1) % std::min<size_t>(upload_chunks_.size(), kUploadRingSlots);
    for (size_t i = 0; i < std::min<size_t>(upload_chunks_.size(), kUploadRingSlots); ++i) {
        if (upload_chunks_[i].cursor == 0 && upload_chunks_[i].retire_fence == 0) {
            active_upload_idx_ = i;
            break;
        }
    }
}

void PcVramManager::park_kept_texture(KeptTextureEntry&& entry) {
    if (entry.content_hash == 0 || entry.alloc.id == 0) return;
    std::lock_guard<std::mutex> lock(mutex_);
    auto existing = kept_index_.find(entry.content_hash);
    if (existing != kept_index_.end()) {
        // Already cached: drop duplicate immediately to save VRAM.
        VramAllocation dup = std::move(entry.alloc);
        dup.resource.Reset();
        free_from_slab_locked(dup);
        if (live_allocations_ > 0) --live_allocations_;
        existing->second->last_used = entry.last_used;
        kept_lru_.splice(kept_lru_.begin(), kept_lru_, existing->second);
        return;
    }
    const uint64_t bytes = entry.alloc.size;
    kept_lru_.push_front(std::move(entry));
    kept_index_[kept_lru_.front().content_hash] = kept_lru_.begin();
    kept_bytes_ += bytes;
}

bool PcVramManager::take_kept_texture(uint64_t content_hash, KeptTextureEntry& out_entry) {
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = kept_index_.find(content_hash);
    if (it == kept_index_.end()) {
        return false;
    }
    out_entry = std::move(*it->second);
    if (kept_bytes_ >= out_entry.alloc.size) kept_bytes_ -= out_entry.alloc.size;
    kept_lru_.erase(it->second);
    kept_index_.erase(it);
    return true;
}

void PcVramManager::set_kept_cache_policy(uint64_t cap_bytes, uint64_t idle_floor_bytes) {
    std::lock_guard<std::mutex> lock(mutex_);
    kept_cap_override_bytes_ = cap_bytes;
    kept_floor_bytes_ = idle_floor_bytes;
}

uint32_t PcVramManager::trim_vram(
    std::chrono::steady_clock::time_point now,
    uint32_t max_evictions,
    std::chrono::seconds idle_expiry) {
    uint64_t os_budget = 0, os_usage = 0;
    if (device_) {
        device_->query_vram_usage(os_budget, os_usage);
    }
    const uint64_t effective_target = (user_vram_cap_bytes_ > 0 && os_budget > 0)
        ? std::min(user_vram_cap_bytes_, os_budget)
        : (user_vram_cap_bytes_ > 0 ? user_vram_cap_bytes_ : os_budget);

    std::lock_guard<std::mutex> lock(mutex_);
    const uint64_t cap = compute_auto_kept_cap(effective_target);
    uint32_t evicted = 0;

    // 1. Soft cap eviction (bounded to `max_evictions` per frame to prevent frame spikes).
    while (!kept_lru_.empty() && kept_bytes_ > cap && evicted < max_evictions) {
        KeptTextureEntry victim = std::move(kept_lru_.back());
        kept_lru_.pop_back();
        kept_index_.erase(victim.content_hash);
        if (kept_bytes_ >= victim.alloc.size) kept_bytes_ -= victim.alloc.size;
        victim.alloc.resource.Reset();
        free_from_slab_locked(victim.alloc);
        if (live_allocations_ > 0) --live_allocations_;
        ++evicted;
        ++kept_evictions_total_;
    }

    // 2. Wall-clock idle expiry down to `kept_floor_bytes_` (bounded to <= 4/frame).
    uint32_t idle_evicted = 0;
    while (!kept_lru_.empty()
           && kept_bytes_ > kept_floor_bytes_
           && idle_evicted < 4u
           && evicted < max_evictions) {
        const auto& oldest = kept_lru_.back();
        if ((now - oldest.last_used) < idle_expiry) {
            break;
        }
        KeptTextureEntry victim = std::move(kept_lru_.back());
        kept_lru_.pop_back();
        kept_index_.erase(victim.content_hash);
        if (kept_bytes_ >= victim.alloc.size) kept_bytes_ -= victim.alloc.size;
        victim.alloc.resource.Reset();
        free_from_slab_locked(victim.alloc);
        if (live_allocations_ > 0) --live_allocations_;
        ++idle_evicted;
        ++evicted;
        ++kept_evictions_total_;
    }

    return evicted;
}

PcVramTelemetry PcVramManager::telemetry() const {
    PcVramTelemetry t{};
    if (device_) {
        device_->query_vram_usage(t.os_budget_bytes, t.os_current_usage_bytes);
    }
    t.effective_target_bytes = (user_vram_cap_bytes_ > 0 && t.os_budget_bytes > 0)
        ? std::min(user_vram_cap_bytes_, t.os_budget_bytes)
        : (user_vram_cap_bytes_ > 0 ? user_vram_cap_bytes_ : t.os_budget_bytes);

    std::lock_guard<std::mutex> lock(mutex_);
    t.slab_committed_bytes = slab_committed_bytes_;
    t.slab_live_bytes = slab_live_bytes_;
    t.upload_ring_bytes = upload_total_bytes_;
    t.kept_cache_bytes = kept_bytes_;
    t.kept_cache_cap_bytes = compute_auto_kept_cap(t.effective_target_bytes);
    t.active_slabs = static_cast<uint32_t>(slabs_.size());
    t.live_allocations = live_allocations_;
    t.kept_texture_count = static_cast<uint32_t>(kept_lru_.size());
    t.slabs_reclaimed_total = slabs_reclaimed_total_;
    t.kept_evictions_total = kept_evictions_total_;
    return t;
}

} // namespace yellowstone::pc

#endif // _WIN32
