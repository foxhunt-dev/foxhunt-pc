#include "yellowstone_recomp.h"

#include <cstring>
#ifdef __AVX2__
#include <immintrin.h>
#endif

namespace rage::scarlett {

extern "C" size_t yellowstone_recomp_symbol_count(void) {
    return kKnownDetourCount;
}

extern "C" size_t yellowstone_recomp_global_count(void) {
    return kKnownGlobalCount;
}

extern "C" size_t yellowstone_recomp_patch_count(void) {
    return kBinaryPatchCount;
}

extern "C" const char* yellowstone_render_phase_name(uint32_t phase_id) {
    for (size_t i = 0; i < kRenderPhaseCount; ++i) {
        if (kRenderPhases[i].id == phase_id) {
            return kRenderPhases[i].name;
        }
    }
    return "unknown";
}

extern "C" uint32_t yellowstone_parse_desc_table_layout(
    const RageDescTableLayout* layout,
    bool persistent,
    uint32_t* out_entries,
    uint32_t max_entries,
    uint32_t* out_slot_count) {
    if (!layout || !out_entries) {
        return 0;
    }
    const uint32_t slot_count = layout->slot_count;
    if (out_slot_count) {
        *out_slot_count = slot_count;
    }
    const uint32_t runs[3][2] = {
        {0u, persistent ? uint32_t(layout->srv_persist) + layout->srv_transient : uint32_t(layout->srv_transient)},
        {1u, persistent ? uint32_t(layout->uav_persist) + layout->uav_transient : uint32_t(layout->uav_transient)},
        {2u, uint32_t(layout->cbv_count)},
    };
    uint32_t cursor = 0;
    uint32_t written = 0;
    for (int r = 0; r < 3; ++r) {
        const uint32_t cls = runs[r][0] << 16;
        const uint32_t n = runs[r][1];
        for (uint32_t i = 0; i < n; ++i) {
            const uint32_t word = layout->entries[cursor++];
            const uint32_t k = (word >> 16) & 0x3FFu;
            if (k < slot_count && written < max_entries) {
                out_entries[written++] = cls | k;
            }
        }
    }
    return written;
}

extern "C" uint64_t yellowstone_hash_desc_table_layout(
    const RageDescTableLayout* layout,
    bool persistent) {
    if (!layout) {
        return 0;
    }
    auto mix = [](uint64_t h, uint64_t v) -> uint64_t {
        h ^= v + 0x9E3779B97F4A7C15ULL + (h << 6) + (h >> 2);
        return h;
    };
    uint64_t header = uint64_t(layout->slot_count)
        | (uint64_t(layout->srv_persist) << 16)
        | (uint64_t(layout->srv_transient) << 24)
        | (uint64_t(layout->uav_persist) << 32)
        | (uint64_t(layout->uav_transient) << 40)
        | (uint64_t(layout->cbv_count) << 48)
        | (uint64_t(persistent ? 1u : 0u) << 56);
    uint64_t h = mix(0xCBF29CE484222325ULL, header);
    const uint32_t total =
        (persistent ? uint32_t(layout->srv_persist) + layout->srv_transient : uint32_t(layout->srv_transient))
        + (persistent ? uint32_t(layout->uav_persist) + layout->uav_transient : uint32_t(layout->uav_transient))
        + uint32_t(layout->cbv_count);
    for (uint32_t i = 0; i < total; ++i) {
        h = mix(h, uint64_t(layout->entries[i]));
    }
    return h;
}

extern "C" uint32_t yellowstone_extract_global_tables(
    const RageGlobalDescTable* const* table_ptrs,
    uint32_t table_count,
    YellowstoneGlobalTableEntry* out_tables,
    uint32_t max_out) {
    if (!table_ptrs || !out_tables) {
        return 0;
    }
    uint32_t written = 0;
    for (uint32_t i = 0; i < table_count && written < max_out; ++i) {
        const RageGlobalDescTable* obj = table_ptrs[i];
        if (!obj) {
            continue;
        }
        const uint64_t layout_ptr = obj->layout_tagged & ~3ULL;
        if (layout_ptr == 0 || obj->table_address == 0) {
            continue;
        }
        out_tables[written++] = YellowstoneGlobalTableEntry{
            i,
            static_cast<uint32_t>(obj->layout_tagged & 3ULL),
            layout_ptr,
            obj->table_address,
        };
    }
    return written;
}

extern "C" uint32_t yellowstone_slot_table_carry_diff(
    const uint8_t* prev_records,
    const uint8_t* cur_records,
    uint32_t entry_count,
    uint64_t* out_changed_mask) {
    if (!prev_records || !cur_records || !out_changed_mask) {
        return 0;
    }
    const uint32_t words = (entry_count + 63u) / 64u;
    std::memset(out_changed_mask, 0, static_cast<size_t>(words) * sizeof(uint64_t));

    uint32_t carried = 0;
    for (uint32_t i = 0; i < entry_count; ++i) {
        const uint8_t* a = prev_records + static_cast<size_t>(i) * 32u;
        const uint8_t* b = cur_records + static_cast<size_t>(i) * 32u;
        bool equal = false;
#ifdef __AVX2__
        const __m256i va = _mm256_loadu_si256(reinterpret_cast<const __m256i*>(a));
        const __m256i vb = _mm256_loadu_si256(reinterpret_cast<const __m256i*>(b));
        const __m256i x = _mm256_xor_si256(va, vb);
        equal = (_mm256_testz_si256(x, x) != 0);
#else
        equal = (std::memcmp(a, b, 32u) == 0);
#endif
        if (equal) {
            ++carried;
        } else {
            out_changed_mask[i >> 6] |= (1ULL << (i & 63u));
        }
    }
    return carried;
}

} // namespace rage::scarlett
