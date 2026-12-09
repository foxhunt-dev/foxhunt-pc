#include "yellowstone_recomp.h"

#include <algorithm>
#include <cstring>

namespace rage::scarlett {

namespace {

inline uint64_t read_u64_unaligned(const void* base, size_t offset) {
    uint64_t v = 0;
    std::memcpy(&v, static_cast<const uint8_t*>(base) + offset, sizeof(v));
    return v;
}

} // namespace

extern "C" bool yellowstone_gbuf_decode(
    const RageGpuBuffer* buf,
    YellowstoneGpuBufferInfo* out_info) {
    if (!buf || !out_info) {
        return false;
    }
    const uint16_t stride = static_cast<uint16_t>(buf->stride_packed & 0x0FFFu);
    const uint64_t byte_size = static_cast<uint64_t>(buf->count) * static_cast<uint64_t>(stride);
    out_info->cpu_memory = buf->cpu_memory;
    out_info->gpu_address = buf->gpu_address;
    out_info->byte_size = byte_size;
    out_info->count = buf->count;
    out_info->stride = stride;
    out_info->bind_flags = buf->bind_flags;
    out_info->cpu_kind = static_cast<uint8_t>(buf->mem_flags & 0x3u);
    out_info->owns_memory = static_cast<uint8_t>((buf->mem_flags >> 2) & 0x1u);
    return true;
}

extern "C" uint32_t yellowstone_frameheap_dirty_ranges(
    const uint64_t bases[6],
    const RageFrameHeapState states[6],
    uint64_t gpupool_base,
    uint64_t gpupool_size,
    YellowstoneByteSpan* out_spans,
    uint32_t max_spans) {
    if (!bases || !states || !out_spans || max_spans == 0) {
        return 0;
    }
    uint32_t written = 0;
    // RAGE writes heaps 1..3 bottom-up on CPU (R4) and flushes [base, base + bottom_cursor).
    constexpr uint32_t kWrittenBackHeaps[3] = {1u, 2u, 3u};
    for (uint32_t idx : kWrittenBackHeaps) {
        const uint64_t base = bases[idx];
        const uint64_t len = states[idx].bottom_cursor;
        if (base != 0 && len > 0 && written < max_spans) {
            out_spans[written++] = YellowstoneByteSpan{base, len};
        }
    }
    if (gpupool_base != 0 && gpupool_size > 0 && written < max_spans) {
        out_spans[written++] = YellowstoneByteSpan{gpupool_base, gpupool_size};
    }
    return written;
}

extern "C" uint32_t yellowstone_transient_walk_pages(
    const void* batch_ptr,
    uint32_t page_size,
    bool walk_taken_chain,
    YellowstoneByteSpan* out_spans,
    uint32_t max_spans) {
    if (!batch_ptr || page_size == 0 || !out_spans || max_spans == 0) {
        return 0;
    }
    constexpr uint32_t kMaxEntries = 4096u;
    constexpr uint32_t kMaxPagesPerEntry = 4096u;

    const size_t chain_off = walk_taken_chain ? kTransientEntryTakenAt : kTransientEntryFreedAt;
    const size_t next_page_off = walk_taken_chain ? kTransientPageNextTakenAt : kTransientPageNextAt;

    uint32_t written = 0;
    uint64_t entry_addr = read_u64_unaligned(batch_ptr, kTransientBatchEntriesAt);
    uint32_t entry_steps = 0;
    while (entry_addr != 0 && entry_steps < kMaxEntries && written < max_spans) {
        const auto* entry = reinterpret_cast<const void*>(static_cast<uintptr_t>(entry_addr));
        uint64_t page_addr = read_u64_unaligned(entry, chain_off);
        uint32_t page_steps = 0;
        while (page_addr != 0 && page_steps < kMaxPagesPerEntry && written < max_spans) {
            const auto* page = reinterpret_cast<const void*>(static_cast<uintptr_t>(page_addr));
            const uint64_t mem = read_u64_unaligned(page, kTransientPageMemoryAt);
            if (mem != 0) {
                out_spans[written++] = YellowstoneByteSpan{mem, static_cast<uint64_t>(page_size)};
            }
            page_addr = read_u64_unaligned(page, next_page_off);
            ++page_steps;
        }
        entry_addr = read_u64_unaligned(entry, kTransientEntryNextAt);
        ++entry_steps;
    }
    return written;
}

extern "C" uint64_t yellowstone_transient_trim_cursor(
    uint64_t cursor,
    uint32_t bytes_left,
    uint32_t trim_granule) {
    if (trim_granule == 0) {
        return cursor;
    }
    const uint64_t rem = cursor % static_cast<uint64_t>(trim_granule);
    const uint64_t drop = (std::min)(rem, static_cast<uint64_t>(bytes_left));
    return cursor - drop;
}

extern "C" uint32_t yellowstone_material_resolve_cb(
    const RageMaterialHandle* handles,
    uint32_t block_count,
    const uint16_t* block_sizes,
    uint32_t texture_table_slots,
    uint64_t min_stamp,
    YellowstoneByteSpan* out_spans,
    uint32_t max_spans) {
    if (!handles || !out_spans || max_spans == 0) {
        return 0;
    }
    uint32_t written = 0;
    if (block_sizes) {
        for (uint32_t i = 0; i < block_count && written < max_spans; ++i) {
            const RageMaterialHandle& h = handles[i];
            const uint64_t sz = block_sizes[i];
            if (h.ptr != 0 && sz > 0 && (min_stamp == 0 || h.stamp >= min_stamp)) {
                out_spans[written++] = YellowstoneByteSpan{h.ptr, sz};
            }
        }
    }
    if (texture_table_slots > 0 && written < max_spans) {
        const RageMaterialHandle& tbl = handles[block_count];
        const uint64_t tbl_bytes = static_cast<uint64_t>(texture_table_slots) * 4ULL;
        if (tbl.ptr != 0 && (min_stamp == 0 || tbl.stamp >= min_stamp)) {
            out_spans[written++] = YellowstoneByteSpan{tbl.ptr, tbl_bytes};
        }
    }
    return written;
}

} // namespace rage::scarlett
