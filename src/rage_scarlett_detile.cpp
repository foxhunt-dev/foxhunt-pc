#include "yellowstone_recomp.h"

#include <bit>
#include <cstring>

namespace rage::scarlett {

namespace {

// Interleaves the low 4 bits of `v` into even bit positions (0, 2, 4, 6).
inline uint32_t spread4(uint32_t v) {
    v &= 0xFu;
    v = (v | (v << 2)) & 0x33u;
    v = (v | (v << 1)) & 0x55u;
    return v;
}

// GFX10.3 RB+ address bits 8..15 for all thin S/D modes: y, x, y, x, y, x, y, x.
inline uint32_t macro_bits_8_to_15(uint32_t x_hi, uint32_t y_hi) {
    return (spread4(y_hi) << 8) | (spread4(x_hi) << 9);
}

inline uint32_t inner16(uint32_t x, uint32_t y, bool thin_d) {
    const uint32_t micro = !thin_d
        ? (((y & 3u) << 4) | ((x & 3u) << 6))
        : (((x & 1u) << 4) | ((y & 1u) << 5) | ((x & 2u) << 5) | ((y & 2u) << 6));
    return micro | macro_bits_8_to_15(x >> 2, y >> 2);
}

inline uint32_t inner8(uint32_t x, uint32_t y, bool thin_d) {
    const uint32_t micro = !thin_d
        ? (((x & 1u) << 3) | ((y & 3u) << 4) | ((x & 6u) << 5))
        : (((x & 1u) << 3) | ((y & 1u) << 4) | ((x & 6u) << 4) | ((y & 2u) << 6));
    return micro | macro_bits_8_to_15(x >> 3, y >> 2);
}

inline uint32_t inner4(uint32_t x, uint32_t y, bool thin_d) {
    const uint32_t micro = !thin_d
        ? (((x & 3u) << 2) | ((y & 7u) << 4) | ((x & 4u) << 5))
        : (((x & 3u) << 2) | ((y & 3u) << 4) | ((x & 4u) << 4) | ((y & 4u) << 5));
    return micro | macro_bits_8_to_15(x >> 3, y >> 3);
}

inline uint32_t inner2(uint32_t x, uint32_t y) {
    const uint32_t micro = ((x & 7u) << 1) | ((y & 7u) << 4) | ((x & 8u) << 4);
    return micro | macro_bits_8_to_15(x >> 4, y >> 3);
}

inline uint32_t inner1(uint32_t x, uint32_t y, bool thin_d) {
    const uint32_t micro = !thin_d
        ? ((x & 15u) | ((y & 15u) << 4))
        : ((x & 7u) | ((y & 2u) << 2) | ((y & 1u) << 4) | ((y & 4u) << 3)
           | ((x & 8u) << 3) | ((y & 8u) << 4));
    return micro | macro_bits_8_to_15(x >> 4, y >> 4);
}

inline bool is_thin_d(uint32_t swizzle) {
    return swizzle == YS_SWIZZLE_256B_D
        || swizzle == YS_SWIZZLE_4KB_D
        || swizzle == YS_SWIZZLE_64KB_D;
}

template <bool DETILE>
bool transform_surface_2d(
    const YellowstoneSurface2DDesc* desc,
    const uint8_t* src,
    size_t src_size,
    uint8_t* dst,
    size_t dst_size) {
    if (!desc || !src || !dst) {
        return false;
    }
    const uint32_t w = desc->width_elems;
    const uint32_t h = desc->height_elems;
    const uint32_t bpe = desc->bytes_per_elem;
    const uint32_t row_pitch = desc->linear_row_pitch;
    if (w == 0 || h == 0 || row_pitch < w * bpe) {
        return false;
    }
    uint32_t bw = 1, bh = 1, block_bytes = 0;
    if (!yellowstone_scarlett_block_dims(desc->swizzle, bpe, &bw, &bh, &block_bytes)) {
        return false;
    }

    const size_t linear_needed = static_cast<size_t>(h - 1u) * row_pitch + static_cast<size_t>(w) * bpe;
    if (DETILE ? (dst_size < linear_needed) : (src_size < linear_needed)) {
        return false;
    }

    if (desc->swizzle == YS_SWIZZLE_LINEAR) {
        const size_t tiled_pitch_bytes = static_cast<size_t>(desc->pitch_elems) * bpe;
        if (desc->pitch_elems < w) {
            return false;
        }
        const size_t tiled_needed = static_cast<size_t>(h - 1u) * tiled_pitch_bytes + static_cast<size_t>(w) * bpe;
        if (DETILE ? (src_size < tiled_needed) : (dst_size < tiled_needed)) {
            return false;
        }
        const size_t row_bytes = static_cast<size_t>(w) * bpe;
        for (uint32_t y = 0; y < h; ++y) {
            const size_t t_off = static_cast<size_t>(y) * tiled_pitch_bytes;
            const size_t l_off = static_cast<size_t>(y) * row_pitch;
            if constexpr (DETILE) {
                std::memcpy(dst + l_off, src + t_off, row_bytes);
            } else {
                std::memcpy(dst + t_off, src + l_off, row_bytes);
            }
        }
        return true;
    }

    if (desc->pitch_elems == 0 || (desc->pitch_elems % bw) != 0) {
        return false;
    }
    const uint32_t bw_log2 = static_cast<uint32_t>(std::countr_zero(bw));
    const uint32_t bh_log2 = static_cast<uint32_t>(std::countr_zero(bh));
    const uint32_t block_log2 = static_cast<uint32_t>(std::countr_zero(block_bytes));
    const uint32_t bw_mask = bw - 1u;
    const uint32_t bh_mask = bh - 1u;
    const uint32_t blocks_per_row = desc->pitch_elems >> bw_log2;
    const bool thin_d = is_thin_d(desc->swizzle);
    const size_t tiled_limit = DETILE ? src_size : dst_size;

    for (uint32_t y = 0; y < h; ++y) {
        const uint32_t sy = y + desc->tail_y;
        const uint32_t by = sy >> bh_log2;
        const uint32_t ly = sy & bh_mask;
        const uint32_t row_block_base = by * blocks_per_row;
        const size_t linear_row = static_cast<size_t>(y) * row_pitch;

        for (uint32_t x = 0; x < w; ++x) {
            const uint32_t sx = x + desc->tail_x;
            const uint32_t bx = sx >> bw_log2;
            const uint32_t lx = sx & bw_mask;
            const size_t block_off = static_cast<size_t>(row_block_base + bx) << block_log2;

            uint32_t inner = 0;
            switch (bpe) {
                case 16: inner = inner16(lx, ly, thin_d); break;
                case 8:  inner = inner8(lx, ly, thin_d); break;
                case 4:  inner = inner4(lx, ly, thin_d); break;
                case 2:  inner = inner2(lx, ly); break;
                default: inner = inner1(lx, ly, thin_d); break;
            }
            const size_t t_off = block_off + inner;
            const size_t l_off = linear_row + static_cast<size_t>(x) * bpe;
            if (t_off + bpe > tiled_limit) {
                return false;
            }
            if constexpr (DETILE) {
                std::memcpy(dst + l_off, src + t_off, bpe);
            } else {
                std::memcpy(dst + t_off, src + l_off, bpe);
            }
        }
    }
    return true;
}

} // namespace

extern "C" bool yellowstone_scarlett_block_dims(
    uint32_t swizzle,
    uint32_t bytes_per_elem,
    uint32_t* out_block_w,
    uint32_t* out_block_h,
    uint32_t* out_block_bytes) {
    if (!out_block_w || !out_block_h || !out_block_bytes) {
        return false;
    }
    if (bytes_per_elem != 1u && bytes_per_elem != 2u && bytes_per_elem != 4u
        && bytes_per_elem != 8u && bytes_per_elem != 16u) {
        return false;
    }
    if (swizzle == YS_SWIZZLE_LINEAR) {
        *out_block_w = 1u;
        *out_block_h = 1u;
        *out_block_bytes = bytes_per_elem;
        return true;
    }
    uint32_t block_bytes = 0;
    uint32_t macro_shift = 0; // log2(block_bytes / 256)
    switch (swizzle) {
        case YS_SWIZZLE_256B_S:
        case YS_SWIZZLE_256B_D:
            block_bytes = 256u;
            macro_shift = 0u;
            break;
        case YS_SWIZZLE_4KB_S:
        case YS_SWIZZLE_4KB_D:
            block_bytes = 4096u;
            macro_shift = 4u;
            break;
        case YS_SWIZZLE_64KB_S:
        case YS_SWIZZLE_64KB_D:
            block_bytes = 65536u;
            macro_shift = 8u;
            break;
        default:
            return false;
    }
    // 256B micro-tile dimensions per element size (matches GFX10.3 RB+ thin S/D):
    // 16B: 4x4, 8B: 8x4, 4B: 8x8, 2B: 16x8, 1B: 16x16.
    uint32_t micro_w = 0, micro_h = 0;
    switch (bytes_per_elem) {
        case 16u: micro_w = 4u;  micro_h = 4u;  break;
        case 8u:  micro_w = 8u;  micro_h = 4u;  break;
        case 4u:  micro_w = 8u;  micro_h = 8u;  break;
        case 2u:  micro_w = 16u; micro_h = 8u;  break;
        case 1u:  micro_w = 16u; micro_h = 16u; break;
        default:  return false;
    }
    // Macro-tile bits 8..15 alternate y, x, y, x -> half go to width, half to height.
    const uint32_t half_shift = macro_shift / 2u;
    *out_block_w = micro_w << half_shift;
    *out_block_h = micro_h << half_shift;
    *out_block_bytes = block_bytes;
    return true;
}

extern "C" bool yellowstone_detile_surface_2d(
    const YellowstoneSurface2DDesc* desc,
    const uint8_t* tiled_src,
    size_t tiled_size,
    uint8_t* linear_dst,
    size_t linear_size) {
    return transform_surface_2d<true>(desc, tiled_src, tiled_size, linear_dst, linear_size);
}

extern "C" bool yellowstone_tile_surface_2d(
    const YellowstoneSurface2DDesc* desc,
    const uint8_t* linear_src,
    size_t linear_size,
    uint8_t* tiled_dst,
    size_t tiled_size) {
    return transform_surface_2d<false>(desc, linear_src, linear_size, tiled_dst, tiled_size);
}

extern "C" uint32_t yellowstone_stream_band_from_thresholds(
    float d2,
    const float* thresholds,
    uint32_t count,
    float scale,
    uint32_t texture_drop) {
    static constexpr uint8_t kBandTable[8] = {3, 2, 1, 0, 0, 0, 0, 0};
    const float metric = d2 * scale;
    uint32_t idx = count;
    if (thresholds) {
        for (uint32_t i = 0; i < count; ++i) {
            // IEEE-754 strict `>` matches RAGE's `ucomiss` (unordered NaN is NOT above).
            if (thresholds[i] > metric) {
                idx = i;
                break;
            }
        }
    }
    const uint32_t base_band = (idx < 8u) ? uint32_t(kBandTable[idx]) : 0u;
    const uint32_t drop = (texture_drop > 2u) ? 2u : texture_drop;
    return (base_band > drop) ? (base_band - drop) : 0u;
}

} // namespace rage::scarlett
