//! Batched GPU Compute Scarlett (GFX10.3 / RDNA2) texture detiling for Foxhunt.
//!
//! Routes **all** supported tiled streamed textures (`1/2/4/8/16 B` elements across
//! `SW_256B_S/D`, `SW_4KB_S/D`, `SW_64KB_S/D`, including small textures & mip tails)
//! into a single multi-texture GPU compute dispatch (`main_batch`) per upload arena
//! in `mips_send`, collapsing tens of thousands of per-mip dispatches into ~1 dispatch
//! per submission with zero warp divergence. Only `LINEAR` (already row-major memcpy),
//! thick 3D, MSAA, and CPU-readback handles remain on CPU.
//!
//! Controlled by:
//! - `FOXHUNT_GPU_DETILE` (`1` = GPU detiling [default], `0` = CPU only)
//! - `FOXHUNT_GPU_DETILE_MIN_KB` (optional minimum linear bytes for GPU; default `0` KiB)

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use foxhunt_formats::texture::{Dimension, Layout, Swizzle};
use windows::Win32::Graphics::Direct3D12::*;

use crate::host::Host;
use crate::hostmem::Pool;

/// Whether hybrid GPU compute Scarlett detiling is enabled (`FOXHUNT_GPU_DETILE`;
/// on by default, `0` reverts to CPU-only detiling).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("FOXHUNT_GPU_DETILE")
            .map(|v| !matches!(v.trim(), "0" | "false" | "off"))
            .unwrap_or(true)
    })
}

/// Minimum linear output bytes required before a streamed tiled texture is routed
/// to GPU compute detiling (`FOXHUNT_GPU_DETILE_MIN_KB`, default `0` KiB now that
/// `main_batch` packs all textures and mips into a single dispatch per arena).
pub(crate) fn min_bytes() -> u64 {
    static MIN: OnceLock<u64> = OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("FOXHUNT_GPU_DETILE_MIN_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|kb| kb << 10)
            .unwrap_or(0)
    })
}

/// Telemetry:
/// `[0]` gpu_textures, `[1]` gpu_raw_bytes, `[2]` gpu_dispatches,
/// `[3]` gpu_batches, `[4]` cpu_hybrid_textures, `[5]` cpu_hybrid_bytes.
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Live `(textures_detiled_on_gpu, raw_bytes_detiled_on_gpu)` for the Foxhunt HUD.
pub(crate) fn stats() -> (u64, u64) {
    (STATS[0].load(Relaxed), STATS[1].load(Relaxed))
}

/// Records a texture intentionally kept on CPU by the hybrid policy.
pub(crate) fn note_cpu_hybrid(linear_bytes: u64) {
    STATS[4].fetch_add(1, Relaxed);
    STATS[5].fetch_add(linear_bytes, Relaxed);
}

pub(crate) fn note_batch(textures: u64, raw_bytes: u64, dispatches: u64) {
    let prev = STATS[0].fetch_add(textures, Relaxed);
    let total = prev + textures;
    let bytes = STATS[1].fetch_add(raw_bytes, Relaxed) + raw_bytes;
    let disp = STATS[2].fetch_add(dispatches, Relaxed) + dispatches;
    let batches = STATS[3].fetch_add(1, Relaxed) + 1;
    if prev == 0 || (prev / 1500) < (total / 1500) {
        let cpu_tex = STATS[4].load(Relaxed);
        let cpu_mb = STATS[5].load(Relaxed) >> 20;
        tracing::info!(
            gpu_textures = total,
            gpu_mb = bytes >> 20,
            gpu_batches = batches,
            avg_tex_per_batch = format_args!("{:.1}", total as f64 / batches.max(1) as f64),
            dispatches = disp,
            cpu_small_textures = cpu_tex,
            cpu_small_mb = cpu_mb,
            "Batched GPU Scarlett detiler stats"
        );
    }
}

/// Whether `layout` is mathematically supported by the GPU compute detiler
/// (used by both the hybrid router and the bit-exact unit test).
pub(crate) fn supports(layout: &Layout) -> bool {
    let d = &layout.desc;
    if !layout.addressable() || layout.thick || d.samples != 1 {
        return false;
    }
    matches!(
        d.swizzle,
        Swizzle::LINEAR
            | Swizzle::SW_256B_S
            | Swizzle::SW_256B_D
            | Swizzle::SW_4KB_S
            | Swizzle::SW_4KB_D
            | Swizzle::SW_64KB_S
            | Swizzle::SW_64KB_D
    ) && matches!(d.element_bytes, 1 | 2 | 4 | 8 | 16)
}

/// Routing decision: returns `true` for every supported **tiled** texture
/// (`1/2/4/8/16 B` elements, `SW_256B/4KB/64KB S/D`, linear size `>= min_bytes()`).
/// Only `LINEAR` (already row-major memcpy) and unsupported layouts (thick 3D / MSAA)
/// stay on CPU.
pub(crate) fn should_use_gpu(layout: &Layout, linear_bytes: u64) -> bool {
    if !supports(layout) {
        return false;
    }
    let d = &layout.desc;
    d.swizzle != Swizzle::LINEAR && linear_bytes >= min_bytes()
}

/// One slice's GPU detile job: its (possibly relocated) console layout and the
/// subresources to detile into linear footprints starting at offset 0 of `dst`.
pub(crate) struct SubJob {
    pub(crate) layout: Layout,
    /// `(mip_in_layout, slice_in_layout, dst_subresource, footprint_from_0, rows)`.
    pub(crate) parts: Vec<(u32, u32, u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32)>,
}

/// Fast GFX10.3 RB+ micro/macro-tile compute detiler (`cs_5_1`) with:
/// - Zero integer division (`BlockWLog2`/`BlockHLog2` bit-shifts)
/// - Fast SWAR Morton `Spread4` interleave for macro-tile address bits `8..15`
///   (identical alternating `y, x, y, x, y, x, y, x` across all thin S/D formats)
/// - Dedicated zero-branch entry points (`main_bpe16`, `main_bpe8`, `main_bpe4`)
///   plus a generic fallback (`main_generic`) for 1B/2B/LINEAR.
const DETILE_HLSL: &str = r#"
#define RS "RootFlags(0), RootConstants(num32BitConstants=14, b0), SRV(t0), UAV(u0)"

cbuffer Params : register(b0) {
    uint WidthElems;
    uint HeightElems;
    uint DstRowPitch;
    uint BytesPerElem;
    uint BlockWLog2;    // log2(block[0]) for tiled; unused for linear
    uint BlockHLog2;    // log2(block[1]) for tiled; unused for linear
    uint BlockLog2;     // log2(block_bytes): 8, 12, or 16
    uint BlocksPerRow;  // tiled: m.pitch >> BlockWLog2; linear: m.pitch
    uint TailX;
    uint TailY;
    uint Kind;          // 0 = Thin S, 1 = Thin D, 2 = Linear
    uint SrcBaseOffset; // byte offset inside texture's raw tiled buffer
    uint DstBaseOffset; // byte offset inside texture's linear staging buffer
    uint SrcLimitBytes; // size of raw tiled buffer in bytes
};

ByteAddressBuffer   g_Src : register(t0);
RWByteAddressBuffer g_Dst : register(u0);

// Interleaves the low 4 bits of `v` into even bit positions (0, 2, 4, 6).
uint Spread4(uint v) {
    v &= 0xFu;
    v = (v | (v << 2)) & 0x33u;
    v = (v | (v << 1)) & 0x55u;
    return v;
}

// Address bits 8..15 for all thin GFX10.3 S/D modes: y, x, y, x, y, x, y, x.
uint MacroBits8To15(uint x_hi, uint y_hi) {
    return (Spread4(y_hi) << 8) | (Spread4(x_hi) << 9);
}

// 16-byte elements (BC7, BC3, BC6H, RGBA32F): micro-tile is 4x4 (x0..1, y0..1).
uint Inner16(uint x, uint y, uint kind) {
    uint micro = (kind == 0u)
        // Thin S: y0@4, y1@5, x0@6, x1@7
        ? (((y & 3u) << 4) | ((x & 3u) << 6))
        // Thin D: x0@4, y0@5, x1@6, y1@7
        : (((x & 1u) << 4) | ((y & 1u) << 5) | ((x & 2u) << 5) | ((y & 2u) << 6));
    return micro | MacroBits8To15(x >> 2, y >> 2);
}

// 8-byte elements (BC1, BC4, RGBA16F): micro-tile is 8x4 (x0..2, y0..1).
uint Inner8(uint x, uint y, uint kind) {
    uint micro = (kind == 0u)
        // Thin S: x0@3, y0@4, y1@5, x1@6, x2@7
        ? (((x & 1u) << 3) | ((y & 3u) << 4) | ((x & 6u) << 5))
        // Thin D: x0@3, y0@4, x1@5, x2@6, y1@7
        : (((x & 1u) << 3) | ((y & 1u) << 4) | ((x & 6u) << 4) | ((y & 2u) << 6));
    return micro | MacroBits8To15(x >> 3, y >> 2);
}

// 4-byte elements (RGBA8, R32F, RG16F): micro-tile is 8x8 (x0..2, y0..2).
uint Inner4(uint x, uint y, uint kind) {
    uint micro = (kind == 0u)
        // Thin S: x0@2, x1@3, y0@4, y1@5, y2@6, x2@7
        ? (((x & 3u) << 2) | ((y & 7u) << 4) | ((x & 4u) << 5))
        // Thin D: x0@2, x1@3, y0@4, y1@5, x2@6, y2@7
        : (((x & 3u) << 2) | ((y & 3u) << 4) | ((x & 4u) << 4) | ((y & 4u) << 5));
    return micro | MacroBits8To15(x >> 3, y >> 3);
}

// 2-byte elements: micro-tile is 16x8 (x0..3, y0..2). Thin S and Thin D match.
uint Inner2(uint x, uint y) {
    uint micro = ((x & 7u) << 1) | ((y & 7u) << 4) | ((x & 8u) << 4);
    return micro | MacroBits8To15(x >> 4, y >> 3);
}

// 1-byte elements: micro-tile is 16x16 (x0..3, y0..3).
uint Inner1(uint x, uint y, uint kind) {
    uint micro = (kind == 0u)
        // Thin S: x0..3@0..3, y0..3@4..7
        ? ((x & 15u) | ((y & 15u) << 4))
        // Thin D: x0..2@0..2, y1@3, y0@4, y2@5, x3@6, y3@7
        : ((x & 7u) | ((y & 2u) << 2) | ((y & 1u) << 4) | ((y & 4u) << 3)
           | ((x & 8u) << 3) | ((y & 8u) << 4));
    return micro | MacroBits8To15(x >> 4, y >> 4);
}

uint TiledBase(uint sx, uint sy, out uint lx, out uint ly) {
    uint bx = sx >> BlockWLog2;
    uint by = sy >> BlockHLog2;
    lx = sx & ((1u << BlockWLog2) - 1u);
    ly = sy & ((1u << BlockHLog2) - 1u);
    return SrcBaseOffset + ((by * BlocksPerRow + bx) << BlockLog2);
}

// --- Specialized zero-branch fast paths for 16B / 8B / 4B tiled textures ---

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main_bpe16(uint3 dtid : SV_DispatchThreadID) {
    uint x = dtid.x;
    uint y = dtid.y;
    if (x >= WidthElems || y >= HeightElems) return;

    uint lx, ly;
    uint base = TiledBase(x + TailX, y + TailY, lx, ly);
    uint s = base + Inner16(lx, ly, Kind);
    uint d = DstBaseOffset + y * DstRowPitch + (x << 4);
    uint4 v = uint4(0, 0, 0, 0);
    [branch] if (s + 16u <= SrcLimitBytes) { v = g_Src.Load4(s); }
    g_Dst.Store4(d, v);
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main_bpe8(uint3 dtid : SV_DispatchThreadID) {
    uint x = dtid.x;
    uint y = dtid.y;
    if (x >= WidthElems || y >= HeightElems) return;

    uint lx, ly;
    uint base = TiledBase(x + TailX, y + TailY, lx, ly);
    uint s = base + Inner8(lx, ly, Kind);
    uint d = DstBaseOffset + y * DstRowPitch + (x << 3);
    uint2 v = uint2(0, 0);
    [branch] if (s + 8u <= SrcLimitBytes) { v = g_Src.Load2(s); }
    g_Dst.Store2(d, v);
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main_bpe4(uint3 dtid : SV_DispatchThreadID) {
    uint x = dtid.x;
    uint y = dtid.y;
    if (x >= WidthElems || y >= HeightElems) return;

    uint lx, ly;
    uint base = TiledBase(x + TailX, y + TailY, lx, ly);
    uint s = base + Inner4(lx, ly, Kind);
    uint d = DstBaseOffset + y * DstRowPitch + (x << 2);
    uint v = 0u;
    [branch] if (s + 4u <= SrcLimitBytes) { v = g_Src.Load(s); }
    g_Dst.Store(d, v);
}

// --- Generic fallback (1B, 2B, LINEAR, or any supported format) ---

uint SrcOffsetGeneric(uint x, uint y) {
    if (Kind == 2u) {
        return SrcBaseOffset + (y * BlocksPerRow + x) * BytesPerElem;
    }
    uint lx, ly;
    uint base = TiledBase(x + TailX, y + TailY, lx, ly);
    uint inner;
    if (BytesPerElem == 16u)      inner = Inner16(lx, ly, Kind);
    else if (BytesPerElem == 8u)  inner = Inner8(lx, ly, Kind);
    else if (BytesPerElem == 4u)  inner = Inner4(lx, ly, Kind);
    else if (BytesPerElem == 2u)  inner = Inner2(lx, ly);
    else                          inner = Inner1(lx, ly, Kind);
    return base + inner;
}

uint ReadU8(uint off) {
    if (off >= SrcLimitBytes) return 0u;
    uint w = g_Src.Load(off & ~3u);
    return (w >> ((off & 3u) * 8u)) & 0xFFu;
}

uint ReadU16(uint off) {
    if (off + 2u > SrcLimitBytes) return 0u;
    uint w = g_Src.Load(off & ~3u);
    return (w >> ((off & 3u) * 8u)) & 0xFFFFu;
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main_generic(uint3 dtid : SV_DispatchThreadID) {
    uint y = dtid.y;
    if (y >= HeightElems) return;

    if (BytesPerElem == 16u) {
        uint x = dtid.x;
        if (x >= WidthElems) return;
        uint s = SrcOffsetGeneric(x, y);
        uint d = DstBaseOffset + y * DstRowPitch + (x << 4);
        uint4 v = uint4(0, 0, 0, 0);
        [branch] if (s + 16u <= SrcLimitBytes) { v = g_Src.Load4(s); }
        g_Dst.Store4(d, v);
    } else if (BytesPerElem == 8u) {
        uint x = dtid.x;
        if (x >= WidthElems) return;
        uint s = SrcOffsetGeneric(x, y);
        uint d = DstBaseOffset + y * DstRowPitch + (x << 3);
        uint2 v = uint2(0, 0);
        [branch] if (s + 8u <= SrcLimitBytes) { v = g_Src.Load2(s); }
        g_Dst.Store2(d, v);
    } else if (BytesPerElem == 4u) {
        uint x = dtid.x;
        if (x >= WidthElems) return;
        uint s = SrcOffsetGeneric(x, y);
        uint d = DstBaseOffset + y * DstRowPitch + (x << 2);
        uint v = 0u;
        [branch] if (s + 4u <= SrcLimitBytes) { v = g_Src.Load(s); }
        g_Dst.Store(d, v);
    } else if (BytesPerElem == 2u) {
        uint x0 = dtid.x * 2u;
        if (x0 >= WidthElems) return;
        uint v0 = ReadU16(SrcOffsetGeneric(x0, y));
        uint v1 = 0u;
        [branch] if (x0 + 1u < WidthElems) { v1 = ReadU16(SrcOffsetGeneric(x0 + 1u, y)); }
        uint d = DstBaseOffset + y * DstRowPitch + (dtid.x << 2);
        g_Dst.Store(d, v0 | (v1 << 16));
    } else {
        uint x0 = dtid.x * 4u;
        if (x0 >= WidthElems) return;
        uint b0 = ReadU8(SrcOffsetGeneric(x0, y));
        uint b1 = 0u;
        uint b2 = 0u;
        uint b3 = 0u;
        [branch] if (x0 + 1u < WidthElems) { b1 = ReadU8(SrcOffsetGeneric(x0 + 1u, y)); }
        [branch] if (x0 + 2u < WidthElems) { b2 = ReadU8(SrcOffsetGeneric(x0 + 2u, y)); }
        [branch] if (x0 + 3u < WidthElems) { b3 = ReadU8(SrcOffsetGeneric(x0 + 3u, y)); }
        uint d = DstBaseOffset + y * DstRowPitch + (dtid.x << 2);
        g_Dst.Store(d, b0 | (b1 << 8) | (b2 << 16) | (b3 << 24));
    }
}
"#;

/// Separate HLSL module for the single-dispatch multi-texture batched detiler (`cs_5_1`).
/// Uses `ByteAddressBuffer g_Jobs` (raw 4x `Load4` at `idx << 6`) instead of `StructuredBuffer`
/// for maximum Root-SRV compatibility across NVIDIA/AMD drivers, enforces strict `SrcLimitBytes`
/// and `DstLimitBytes` bounds on every read/write, and bounds the binary search to 20 iterations.
const BATCH_HLSL: &str = r#"
#define RS_BATCH "RootFlags(0), RootConstants(num32BitConstants=3, b0), SRV(t0), SRV(t1), UAV(u0)"

cbuffer BatchParams : register(b0) {
    uint JobCount;
    uint GroupBase;
    uint DstLimitBytes;
};

ByteAddressBuffer   g_Src  : register(t0);
ByteAddressBuffer   g_Jobs : register(t1);
RWByteAddressBuffer g_Dst  : register(u0);

uint Spread4(uint v) {
    v &= 0xFu;
    v = (v | (v << 2)) & 0x33u;
    v = (v | (v << 1)) & 0x55u;
    return v;
}

uint MacroBits8To15(uint x_hi, uint y_hi) {
    return (Spread4(y_hi) << 8) | (Spread4(x_hi) << 9);
}

uint Inner16(uint x, uint y, uint kind) {
    uint micro = (kind == 0u)
        ? (((y & 3u) << 4) | ((x & 3u) << 6))
        : (((x & 1u) << 4) | ((y & 1u) << 5) | ((x & 2u) << 5) | ((y & 2u) << 6));
    return micro | MacroBits8To15(x >> 2, y >> 2);
}

uint Inner8(uint x, uint y, uint kind) {
    uint micro = (kind == 0u)
        ? (((x & 1u) << 3) | ((y & 3u) << 4) | ((x & 6u) << 5))
        : (((x & 1u) << 3) | ((y & 1u) << 4) | ((x & 6u) << 4) | ((y & 2u) << 6));
    return micro | MacroBits8To15(x >> 3, y >> 2);
}

uint Inner4(uint x, uint y, uint kind) {
    uint micro = (kind == 0u)
        ? (((x & 3u) << 2) | ((y & 7u) << 4) | ((x & 4u) << 5))
        : (((x & 3u) << 2) | ((y & 3u) << 4) | ((x & 4u) << 4) | ((y & 4u) << 5));
    return micro | MacroBits8To15(x >> 3, y >> 3);
}

uint Inner2(uint x, uint y) {
    uint micro = ((x & 7u) << 1) | ((y & 7u) << 4) | ((x & 8u) << 4);
    return micro | MacroBits8To15(x >> 4, y >> 3);
}

uint Inner1(uint x, uint y, uint kind) {
    uint micro = (kind == 0u)
        ? ((x & 15u) | ((y & 15u) << 4))
        : ((x & 7u) | ((y & 2u) << 2) | ((y & 1u) << 4) | ((y & 4u) << 3)
           | ((x & 8u) << 3) | ((y & 8u) << 4));
    return micro | MacroBits8To15(x >> 4, y >> 4);
}

struct DetileJob {
    uint WidthElems;
    uint HeightElems;
    uint DstRowPitch;
    uint BytesPerElem;
    uint BlockWLog2;
    uint BlockHLog2;
    uint BlockLog2;
    uint BlocksPerRow;
    uint TailX;
    uint TailY;
    uint Kind;
    uint SrcBaseOffset;
    uint DstBaseOffset;
    uint SrcLimitBytes;
    uint GroupsX;
    uint GroupEnd;
};

uint LoadJobGroupEnd(uint idx) {
    return g_Jobs.Load((idx << 6) + 60u);
}

DetileJob LoadJob(uint idx) {
    uint off = idx << 6;
    uint4 w0 = g_Jobs.Load4(off);
    uint4 w1 = g_Jobs.Load4(off + 16u);
    uint4 w2 = g_Jobs.Load4(off + 32u);
    uint4 w3 = g_Jobs.Load4(off + 48u);
    DetileJob j;
    j.WidthElems    = w0.x;
    j.HeightElems   = w0.y;
    j.DstRowPitch   = w0.z;
    j.BytesPerElem  = w0.w;
    j.BlockWLog2    = w1.x;
    j.BlockHLog2    = w1.y;
    j.BlockLog2     = w1.z;
    j.BlocksPerRow  = w1.w;
    j.TailX         = w2.x;
    j.TailY         = w2.y;
    j.Kind          = w2.z;
    j.SrcBaseOffset = w2.w;
    j.DstBaseOffset = w3.x;
    j.SrcLimitBytes = w3.y;
    j.GroupsX       = w3.z;
    j.GroupEnd      = w3.w;
    return j;
}

uint JobSrcOffset(DetileJob j, uint x, uint y) {
    if (j.Kind == 2u) {
        return j.SrcBaseOffset + (y * j.BlocksPerRow + x) * j.BytesPerElem;
    }
    uint sx = x + j.TailX;
    uint sy = y + j.TailY;
    uint bx = sx >> j.BlockWLog2;
    uint by = sy >> j.BlockHLog2;
    uint lx = sx & ((1u << j.BlockWLog2) - 1u);
    uint ly = sy & ((1u << j.BlockHLog2) - 1u);
    uint base = j.SrcBaseOffset + ((by * j.BlocksPerRow + bx) << j.BlockLog2);
    uint inner;
    if (j.BytesPerElem == 16u)      inner = Inner16(lx, ly, j.Kind);
    else if (j.BytesPerElem == 8u)  inner = Inner8(lx, ly, j.Kind);
    else if (j.BytesPerElem == 4u)  inner = Inner4(lx, ly, j.Kind);
    else if (j.BytesPerElem == 2u)  inner = Inner2(lx, ly);
    else                            inner = Inner1(lx, ly, j.Kind);
    return base + inner;
}

uint JobReadU8(uint off, uint limit) {
    if (off >= limit) return 0u;
    uint w = g_Src.Load(off & ~3u);
    return (w >> ((off & 3u) * 8u)) & 0xFFu;
}

uint JobReadU16(uint off, uint limit) {
    if (off + 2u > limit) return 0u;
    uint w = g_Src.Load(off & ~3u);
    return (w >> ((off & 3u) * 8u)) & 0xFFFFu;
}

[RootSignature(RS_BATCH)]
[numthreads(8, 8, 1)]
void main_batch(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID) {
    uint g = GroupBase + gid.x;
    uint lo = 0u;
    uint hi = JobCount;
    for (uint step = 0u; step < 20u && lo < hi; ++step) {
        uint mid = (lo + hi) >> 1;
        if (LoadJobGroupEnd(mid) <= g) {
            lo = mid + 1u;
        } else {
            hi = mid;
        }
    }
    if (lo >= JobCount) return;

    // IMPORTANT: Never use HLSL ternary `?:` with a Root-SRV load (`LoadJobGroupEnd(lo - 1u)`):
    // `fxc` evaluates both arms of `?:` unconditionally, so `lo == 0` would execute
    // `g_Jobs.Load(0xFFFFFFFC)` and trigger a GPU page fault (Root SRVs have no HW bounds check).
    uint start = 0u;
    [branch] if (lo > 0u) {
        start = LoadJobGroupEnd(lo - 1u);
    }
    uint local_group = g - start;

    DetileJob j = LoadJob(lo);
    if (j.GroupsX == 0u) return;
    uint tile_y = local_group / j.GroupsX;
    uint tile_x = local_group - tile_y * j.GroupsX;
    uint y = (tile_y << 3) + gtid.y;
    if (y >= j.HeightElems) return;

    if (j.BytesPerElem == 16u) {
        uint x = (tile_x << 3) + gtid.x;
        if (x >= j.WidthElems) return;
        uint s = JobSrcOffset(j, x, y);
        uint d = j.DstBaseOffset + y * j.DstRowPitch + (x << 4);
        [branch] if (d + 16u <= DstLimitBytes) {
            uint4 v = uint4(0, 0, 0, 0);
            [branch] if (s + 16u <= j.SrcLimitBytes) { v = g_Src.Load4(s); }
            g_Dst.Store4(d, v);
        }
    } else if (j.BytesPerElem == 8u) {
        uint x = (tile_x << 3) + gtid.x;
        if (x >= j.WidthElems) return;
        uint s = JobSrcOffset(j, x, y);
        uint d = j.DstBaseOffset + y * j.DstRowPitch + (x << 3);
        [branch] if (d + 8u <= DstLimitBytes) {
            uint2 v = uint2(0, 0);
            [branch] if (s + 8u <= j.SrcLimitBytes) { v = g_Src.Load2(s); }
            g_Dst.Store2(d, v);
        }
    } else if (j.BytesPerElem == 4u) {
        uint x = (tile_x << 3) + gtid.x;
        if (x >= j.WidthElems) return;
        uint s = JobSrcOffset(j, x, y);
        uint d = j.DstBaseOffset + y * j.DstRowPitch + (x << 2);
        [branch] if (d + 4u <= DstLimitBytes) {
            uint v = 0u;
            [branch] if (s + 4u <= j.SrcLimitBytes) { v = g_Src.Load(s); }
            g_Dst.Store(d, v);
        }
    } else if (j.BytesPerElem == 2u) {
        uint tx = (tile_x << 3) + gtid.x;
        uint x0 = tx << 1;
        if (x0 >= j.WidthElems) return;
        uint d = j.DstBaseOffset + y * j.DstRowPitch + (tx << 2);
        [branch] if (d + 4u <= DstLimitBytes) {
            uint v0 = JobReadU16(JobSrcOffset(j, x0, y), j.SrcLimitBytes);
            uint v1 = 0u;
            [branch] if (x0 + 1u < j.WidthElems) { v1 = JobReadU16(JobSrcOffset(j, x0 + 1u, y), j.SrcLimitBytes); }
            g_Dst.Store(d, v0 | (v1 << 16));
        }
    } else {
        uint tx = (tile_x << 3) + gtid.x;
        uint x0 = tx << 2;
        if (x0 >= j.WidthElems) return;
        uint d = j.DstBaseOffset + y * j.DstRowPitch + (tx << 2);
        [branch] if (d + 4u <= DstLimitBytes) {
            uint b0 = JobReadU8(JobSrcOffset(j, x0, y), j.SrcLimitBytes);
            uint b1 = 0u;
            uint b2 = 0u;
            uint b3 = 0u;
            [branch] if (x0 + 1u < j.WidthElems) { b1 = JobReadU8(JobSrcOffset(j, x0 + 1u, y), j.SrcLimitBytes); }
            [branch] if (x0 + 2u < j.WidthElems) { b2 = JobReadU8(JobSrcOffset(j, x0 + 2u, y), j.SrcLimitBytes); }
            [branch] if (x0 + 3u < j.WidthElems) { b3 = JobReadU8(JobSrcOffset(j, x0 + 3u, y), j.SrcLimitBytes); }
            g_Dst.Store(d, b0 | (b1 << 8) | (b2 << 16) | (b3 << 24));
        }
    }
}
"#;

/// Packed 64-byte job descriptor uploaded to `g_Jobs` for [`Pass::pso_batch`].
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct BatchJob {
    pub(crate) width_elems: u32,
    pub(crate) height_elems: u32,
    pub(crate) dst_row_pitch: u32,
    pub(crate) bytes_per_elem: u32,
    pub(crate) block_w_log2: u32,
    pub(crate) block_h_log2: u32,
    pub(crate) block_log2: u32,
    pub(crate) blocks_per_row: u32,
    pub(crate) tail_x: u32,
    pub(crate) tail_y: u32,
    pub(crate) kind: u32,
    pub(crate) src_base_offset: u32,
    pub(crate) dst_base_offset: u32,
    pub(crate) src_limit_bytes: u32,
    pub(crate) groups_x: u32,
    pub(crate) group_end: u32,
}

const _: () = assert!(std::mem::size_of::<BatchJob>() == 64);

pub(crate) struct Pass {
    pub(crate) root: ID3D12RootSignature,
    pub(crate) pso_bpe16: ID3D12PipelineState,
    pub(crate) pso_bpe8: ID3D12PipelineState,
    pub(crate) pso_bpe4: ID3D12PipelineState,
    pub(crate) pso_generic: ID3D12PipelineState,
    pub(crate) batch_root: ID3D12RootSignature,
    pub(crate) pso_batch: ID3D12PipelineState,
}

impl Pass {
    /// Selects the specialized PSO ID and pipeline object for `(kind, bpe)`.
    /// Returns `(pso_key, &ID3D12PipelineState)`.
    #[inline]
    pub(crate) fn select(&self, kind: u32, bpe: u32) -> (u8, &ID3D12PipelineState) {
        if kind != 2 {
            match bpe {
                16 => return (1, &self.pso_bpe16),
                8 => return (2, &self.pso_bpe8),
                4 => return (3, &self.pso_bpe4),
                _ => {}
            }
        }
        (4, &self.pso_generic)
    }
}

// SAFETY: D3D12 root signatures and PSOs are immutable and free-threaded.
unsafe impl Send for Pass {}
unsafe impl Sync for Pass {}

fn compile_pso(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    entry: windows::core::PCSTR,
) -> Option<ID3D12PipelineState> {
    let code = crate::host::compile(DETILE_HLSL, entry, windows::core::s!("cs_5_1"))
        .map_err(|e| {
            tracing::warn!(error = %e, "failed to compile Scarlett GPU compute detiler shader");
            e
        })
        .ok()?;
    // SAFETY: `code` lives through `CreateComputePipelineState`.
    unsafe {
        device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
            .ok()
    }
}

/// Compiles and caches the specialized Scarlett GPU compute detile PSOs once per host device.
pub(crate) fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let code16 = crate::host::compile(
            DETILE_HLSL,
            windows::core::s!("main_bpe16"),
            windows::core::s!("cs_5_1"),
        )
        .map_err(|e| {
            tracing::warn!(error = %e, "failed to compile Scarlett GPU compute detiler");
            e
        })
        .ok()?;
        // SAFETY: `code16` lives through root signature and PSO creation.
        let (root, pso_bpe16) = unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code16).ok()?;
            let pso_bpe16: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code16.as_ptr().cast(),
                        BytecodeLength: code16.len(),
                    },
                    ..Default::default()
                })
                .ok()?;
            (root, pso_bpe16)
        };
        let pso_bpe8 = compile_pso(&host.device, &root, windows::core::s!("main_bpe8"))?;
        let pso_bpe4 = compile_pso(&host.device, &root, windows::core::s!("main_bpe4"))?;
        let pso_generic = compile_pso(&host.device, &root, windows::core::s!("main_generic"))?;
        let batch_code = crate::host::compile(
            BATCH_HLSL,
            windows::core::s!("main_batch"),
            windows::core::s!("cs_5_1"),
        )
        .map_err(|e| {
            tracing::warn!(error = %e, "failed to compile batched Scarlett GPU compute detiler");
            e
        })
        .ok()?;
        // SAFETY: `batch_code` lives through root signature and PSO creation.
        let (batch_root, pso_batch) = unsafe {
            let batch_root: ID3D12RootSignature = host.device.CreateRootSignature(0, &batch_code).ok()?;
            let pso_batch: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&batch_root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: batch_code.as_ptr().cast(),
                        BytecodeLength: batch_code.len(),
                    },
                    ..Default::default()
                })
                .ok()?;
            (batch_root, pso_batch)
        };
        tracing::info!(
            min_kb = min_bytes() >> 10,
            "Batched Scarlett GPU compute detiler PSOs compiled (single-dispatch main_batch + specialized)"
        );
        Some(Pass { root, pso_bpe16, pso_bpe8, pso_bpe4, pso_generic, batch_root, pso_batch })
    })
    .as_ref()
}

struct DstScratch {
    res: ID3D12Resource,
    gpu: u64,
    cap: usize,
    /// `crate::host::now_ms()` timestamp of the last batch that used this slot.
    last_used_ms: u64,
}

// SAFETY: D3D12 resources are free-threaded; accessed only while recording serialized graphics queue lists.
unsafe impl Send for DstScratch {}

/// 3-slot triple-buffered `DEFAULT` UAV scratch ring matching frames in flight so
/// consecutive batches never contend on the same staging slot. Every slot is created
/// in `D3D12_RESOURCE_STATE_UNORDERED_ACCESS` and transitioned back from `COPY_SOURCE`
/// to `UNORDERED_ACCESS` immediately after its `CopyTextureRegion`s in the same
/// command list — because `UNORDERED_ACCESS` is a write state, it never suffers
/// D3D12 `COPY_SOURCE -> COMMON` implicit state decay across `ExecuteCommandLists`.
const DST_RING_SLOTS: usize = 3;

struct DstRing {
    slots: [Option<DstScratch>; DST_RING_SLOTS],
    next: usize,
}

static DST_RING: Mutex<DstRing> = Mutex::new(DstRing { slots: [None, None, None], next: 0 });

fn make_uav(device: &ID3D12Device, size: usize, slot: usize) -> windows::core::Result<(ID3D12Resource, u64)> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size as u64,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut res: Option<ID3D12Resource> = None;
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            None,
            &mut res,
        )?;
        let res = res.unwrap();
        crate::hostmem::committed(Pool::Streamed, &heap, &res);
        crate::host::name(&res, || format!("foxhunt: gpu detile linear scratch #{slot}"));
        let gpu = res.GetGPUVirtualAddress();
        Ok((res, gpu))
    }
}

/// Acquired scratch slot for one batched GPU detile pass.
/// Always enters and exits each chunk in `D3D12_RESOURCE_STATE_UNORDERED_ACCESS`.
pub(crate) struct ScratchLease {
    pub(crate) res: ID3D12Resource,
    pub(crate) gpu: u64,
    pub(crate) cap: usize,
    pub(crate) old: Option<ID3D12Resource>,
}

/// Acquires the next slot from the 3-slot `DEFAULT` UAV scratch ring with at least
/// `need_bytes` capacity. Every returned buffer is guaranteed to be in
/// `D3D12_RESOURCE_STATE_UNORDERED_ACCESS` (callers must transition `UAV -> COPY_SOURCE`
/// before `CopyTextureRegion` and `COPY_SOURCE -> UAV` immediately after in the same list).
pub(crate) fn acquire_scratch(host: &Host, need_bytes: usize) -> Option<ScratchLease> {
    let now = crate::host::now_ms();
    let mut ring = DST_RING.lock().unwrap_or_else(|e| e.into_inner());
    let slot_idx = ring.next;
    ring.next = (ring.next + 1) % DST_RING_SLOTS;

    let need = need_bytes.next_multiple_of(512).max(4 << 20);
    if let Some(s) = ring.slots[slot_idx].as_mut()
        && s.cap >= need
    {
        s.last_used_ms = now;
        return Some(ScratchLease {
            res: s.res.clone(),
            gpu: s.gpu,
            cap: s.cap,
            old: None,
        });
    }

    let cap = need.next_power_of_two().max(4 << 20);
    let (res, gpu) = match make_uav(&host.device, cap, slot_idx) {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(
                error = %e,
                cap_mb = cap >> 20,
                need_mb = need >> 20,
                slot = slot_idx,
                "gpu_detile: failed to create DEFAULT UAV scratch buffer"
            );
            return None;
        }
    };
    let old = ring.slots[slot_idx]
        .replace(DstScratch { res: res.clone(), gpu, cap, last_used_ms: now })
        .map(|o| o.res);
    Some(ScratchLease { res, gpu, cap, old })
}

/// Retires oversized (> 8 MiB) GPU detile UAV scratch slots after 15 seconds
/// without use so burst streaming peaks do not pin 64–128 MiB of `DEFAULT` VRAM
/// permanently. Retired through `host::retire_release` so any in-flight GPU copy
/// finishes before COM Release.
pub(crate) fn trim_idle() {
    const KEEP_MAX: usize = 4 << 20;
    const IDLE_MS: u64 = 10_000;
    let now = crate::host::now_ms();
    let mut retired = Vec::new();
    {
        let mut ring = DST_RING.lock().unwrap_or_else(|e| e.into_inner());
        for slot in &mut ring.slots {
            if slot
                .as_ref()
                .is_some_and(|s| s.cap > KEEP_MAX && now.saturating_sub(s.last_used_ms) >= IDLE_MS)
                && let Some(s) = slot.take()
            {
                retired.push((s.cap, s.res));
            }
        }
    }
    if !retired.is_empty() {
        let mb: usize = retired.iter().map(|(c, _)| *c).sum::<usize>() >> 20;
        tracing::debug!(slots = retired.len(), mb, "gpu_detile: retired idle oversized UAV scratch");
        for (cap, res) in retired {
            crate::host::retire_release(cap, res);
        }
    }
}

/// Total linear bytes needed in `dst` for a slice of `SubJob`s.
pub(crate) fn jobs_dst_bytes(jobs: &[SubJob]) -> usize {
    let end = jobs
        .iter()
        .flat_map(|j| j.parts.iter())
        .map(|&(_, _, _, fp, rows)| {
            fp.Offset as usize
                + fp.Footprint.RowPitch as usize * rows as usize * fp.Footprint.Depth.max(1) as usize
        })
        .max()
        .unwrap_or(0);
    end.next_multiple_of(512).max(512)
}

/// Records compute detile dispatches for every subresource in `job` on `list`,
/// switching PSO only when the specialized variant (`16B` / `8B` / `4B` / `generic`)
/// differs from `*bound_pso`. Returns the number of `Dispatch` calls emitted.
///
/// # Safety
/// `list` must be an open `DIRECT` or `COMPUTE` command list with `pass.root` already
/// bound, and `raw_gpu_va` / `dst_gpu_va` must point to valid GPU buffers covering
/// `raw_len` / `dst_total_bytes` (aligned to 4 bytes).
pub(crate) unsafe fn record_subjob(
    list: &ID3D12GraphicsCommandList,
    pass: &Pass,
    bound_pso: &mut u8,
    raw_gpu_va: u64,
    dst_gpu_va: u64,
    raw_len: usize,
    job: &SubJob,
) -> u64 {
    let layout = &job.layout;
    let d = &layout.desc;
    let bpe = d.element_bytes;
    let kind: u32 = if d.swizzle == Swizzle::LINEAR {
        2
    } else if matches!(
        d.swizzle,
        Swizzle::SW_256B_D | Swizzle::SW_4KB_D | Swizzle::SW_64KB_D
    ) {
        1
    } else {
        0
    };
    let [bw, bh, _] = layout.block;
    let (bw_log2, bh_log2, block_log2) = if kind == 2 {
        (0, 0, 0)
    } else {
        (bw.trailing_zeros(), bh.trailing_zeros(), layout.alignment.trailing_zeros())
    };
    let tex3d = d.dimension == Dimension::Tex3d;

    let (pso_key, pso) = pass.select(kind, bpe);
    unsafe {
        if *bound_pso != pso_key {
            list.SetPipelineState(pso);
            *bound_pso = pso_key;
        }
        list.SetComputeRootShaderResourceView(1, raw_gpu_va);
        list.SetComputeRootUnorderedAccessView(2, dst_gpu_va);
    }

    let mut dispatches = 0u64;
    for &(mip_idx, slice_idx, _dst_sub, fp, r) in &job.parts {
        let Some(m) = layout.mips.get(mip_idx as usize) else {
            continue;
        };
        let dst_row_pitch = fp.Footprint.RowPitch;
        let depth_pitch = dst_row_pitch * r;
        let depth = if tex3d { m.depth } else { 1 };
        let (tail_x, tail_y) = m.tail.map_or((0u32, 0u32), |t| (t.x, t.y));
        let blocks_per_row = if kind == 2 { m.pitch } else { m.pitch >> bw_log2 };
        let threads_x = match bpe {
            1 => m.width.div_ceil(4),
            2 => m.width.div_ceil(2),
            _ => m.width,
        };
        let gx = threads_x.div_ceil(8);
        let gy = m.height.div_ceil(8);
        if gx == 0 || gy == 0 {
            continue;
        }
        for z in 0..depth {
            let s_idx = if tex3d { z } else { slice_idx };
            let src_base = (u64::from(s_idx) * layout.slice_size + m.offset) as u32;
            let dst_base = (fp.Offset + u64::from(z) * u64::from(depth_pitch)) as u32;
            let params: [u32; 14] = [
                m.width,
                m.height,
                dst_row_pitch,
                bpe,
                bw_log2,
                bh_log2,
                block_log2,
                blocks_per_row,
                tail_x,
                tail_y,
                kind,
                src_base,
                dst_base,
                raw_len as u32,
            ];
            unsafe {
                list.SetComputeRoot32BitConstants(0, 14, params.as_ptr().cast(), 0);
                list.Dispatch(gx, gy, 1);
            }
            dispatches += 1;
        }
    }
    dispatches
}

/// Appends [`BatchJob`] entries for every subresource in `job` (reading from
/// `raw_offset..raw_offset + raw_len` in a shared upload arena and writing into
/// `dst_base_off..` in the linear scratch buffer). Returns `false` if any byte
/// offset exceeds `u32::MAX` (caller falls back to [`record_subjob`]).
pub(crate) fn push_batch_jobs(
    out: &mut Vec<BatchJob>,
    total_groups: &mut u32,
    raw_offset: u64,
    raw_len: usize,
    dst_base_off: usize,
    job: &SubJob,
) -> bool {
    let Some(raw_end) = raw_offset.checked_add(raw_len as u64).and_then(|e| u32::try_from(e).ok()) else {
        return false;
    };
    let layout = &job.layout;
    let d = &layout.desc;
    let bpe = d.element_bytes;
    let kind: u32 = if d.swizzle == Swizzle::LINEAR {
        2
    } else if matches!(
        d.swizzle,
        Swizzle::SW_256B_D | Swizzle::SW_4KB_D | Swizzle::SW_64KB_D
    ) {
        1
    } else {
        0
    };
    let [bw, bh, _] = layout.block;
    let (bw_log2, bh_log2, block_log2) = if kind == 2 {
        (0, 0, 0)
    } else {
        (bw.trailing_zeros(), bh.trailing_zeros(), layout.alignment.trailing_zeros())
    };
    let tex3d = d.dimension == Dimension::Tex3d;

    for &(mip_idx, slice_idx, _dst_sub, fp, r) in &job.parts {
        let Some(m) = layout.mips.get(mip_idx as usize) else {
            continue;
        };
        let dst_row_pitch = fp.Footprint.RowPitch;
        let depth_pitch = dst_row_pitch * r;
        let depth = if tex3d { m.depth } else { 1 };
        let (tail_x, tail_y) = m.tail.map_or((0u32, 0u32), |t| (t.x, t.y));
        let blocks_per_row = if kind == 2 { m.pitch } else { m.pitch >> bw_log2 };
        let threads_x = match bpe {
            1 => m.width.div_ceil(4),
            2 => m.width.div_ceil(2),
            _ => m.width,
        };
        let gx = threads_x.div_ceil(8);
        let gy = m.height.div_ceil(8);
        let Some(groups) = gx.checked_mul(gy) else {
            return false;
        };
        if groups == 0 {
            continue;
        }
        for z in 0..depth {
            let s_idx = if tex3d { z } else { slice_idx };
            let Some(src_base) = raw_offset
                .checked_add(u64::from(s_idx) * layout.slice_size + m.offset)
                .and_then(|v| u32::try_from(v).ok())
            else {
                return false;
            };
            let Some(dst_base) = (dst_base_off as u64)
                .checked_add(fp.Offset + u64::from(z) * u64::from(depth_pitch))
                .and_then(|v| u32::try_from(v).ok())
            else {
                return false;
            };
            let Some(next_total) = total_groups.checked_add(groups) else {
                return false;
            };
            *total_groups = next_total;
            out.push(BatchJob {
                width_elems: m.width,
                height_elems: m.height,
                dst_row_pitch,
                bytes_per_elem: bpe,
                block_w_log2: bw_log2,
                block_h_log2: bh_log2,
                block_log2,
                blocks_per_row,
                tail_x,
                tail_y,
                kind,
                src_base_offset: src_base,
                dst_base_offset: dst_base,
                src_limit_bytes: raw_end,
                groups_x: gx,
                group_end: next_total,
            });
        }
    }
    true
}

/// Emits one batched `main_batch` compute dispatch (or multiple 65,535-group chunks
/// if `total_groups > 65,535`) covering all `jobs` that share `raw_arena_gpu_va`.
/// Returns the number of `Dispatch` calls emitted.
///
/// # Safety
/// `list` must be open; `raw_arena_gpu_va`, `jobs_gpu_va`, and `dst_scratch_gpu_va`
/// must point to live GPU buffers valid for the duration of the command list.
pub(crate) unsafe fn record_batch(
    list: &ID3D12GraphicsCommandList,
    pass: &Pass,
    raw_arena_gpu_va: u64,
    jobs_gpu_va: u64,
    dst_scratch_gpu_va: u64,
    dst_limit_bytes: u32,
    job_count: u32,
    total_groups: u32,
) -> u64 {
    if job_count == 0 || total_groups == 0 || dst_limit_bytes == 0 {
        return 0;
    }
    const MAX_GROUPS_X: u32 = 65_535;
    unsafe {
        list.SetComputeRootSignature(&pass.batch_root);
        list.SetPipelineState(&pass.pso_batch);
        list.SetComputeRootShaderResourceView(1, raw_arena_gpu_va);
        list.SetComputeRootShaderResourceView(2, jobs_gpu_va);
        list.SetComputeRootUnorderedAccessView(3, dst_scratch_gpu_va);
    }
    let mut dispatches = 0u64;
    let mut base = 0u32;
    while base < total_groups {
        let count = (total_groups - base).min(MAX_GROUPS_X);
        let root_consts = [job_count, base, dst_limit_bytes];
        unsafe {
            list.SetComputeRoot32BitConstants(0, 3, root_consts.as_ptr().cast(), 0);
            list.Dispatch(count, 1, 1);
        }
        base += count;
        dispatches += 1;
    }
    dispatches
}

#[cfg(test)]
mod tests {
    use super::*;
    use foxhunt_formats::texture::{Desc, Dimension, Layout, Swizzle};
    use windows::core::Interface;

    #[test]
    fn hybrid_routing_splits_small_linear_and_large_tiled() {
        // Large and small tiled BC7 -> GPU (batched single-dispatch covers all tiled sizes)
        let bc7_large = Layout::new(&Desc {
            dimension: Dimension::Tex2d,
            width: 1024,
            height: 1024,
            depth: 1,
            mips: 11,
            element_bytes: 16,
            block: 4,
            samples: 1,
            swizzle: Swizzle::SW_64KB_S,
        })
        .unwrap();
        assert!(should_use_gpu(&bc7_large, 1 << 20));
        assert!(should_use_gpu(&bc7_large, 16 << 10));

        // 1B tiled format (R8) -> GPU now that `main_batch` eliminates dispatch overhead
        let r8 = Layout::new(&Desc {
            dimension: Dimension::Tex2d,
            width: 512,
            height: 512,
            depth: 1,
            mips: 1,
            element_bytes: 1,
            block: 1,
            samples: 1,
            swizzle: Swizzle::SW_64KB_S,
        })
        .unwrap();
        assert!(supports(&r8));
        assert!(should_use_gpu(&r8, 256 << 10));

        // Linear -> CPU (already row-major memcpy, zero detiling needed)
        let lin = Layout::new(&Desc {
            dimension: Dimension::Tex2d,
            width: 512,
            height: 512,
            depth: 1,
            mips: 1,
            element_bytes: 4,
            block: 1,
            samples: 1,
            swizzle: Swizzle::LINEAR,
        })
        .unwrap();
        assert!(supports(&lin));
        assert!(!should_use_gpu(&lin, 1 << 20));
    }

    #[test]
    fn gpu_detile_matches_foxhunt_formats_bit_exact() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let pass = pass(host).expect("GPU detile PSOs must compile");
        let device = &host.device;

        let queue: ID3D12CommandQueue = unsafe {
            device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap()
        };
        let alloc: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap() };
        let list: ID3D12GraphicsCommandList = unsafe {
            device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                .unwrap()
        };
        unsafe { list.Close().unwrap() };
        let fence: ID3D12Fence =
            unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap() };
        let mut fence_val = 0u64;

        let (raw_buf, raw_ptr) = host.upload_buffer(Pool::Diagnostics, 8 << 20).unwrap();
        let raw_gpu = unsafe { raw_buf.GetGPUVirtualAddress() };
        let (dst_buf, dst_gpu) = make_uav(device, 8 << 20, 99).unwrap();
        let rb_cap = 8 << 20;
        let readback: ID3D12Resource = unsafe {
            let mut r = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_READBACK,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: rb_cap as u64,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut r,
                )
                .unwrap();
            r.unwrap()
        };

        let cases: &[(Dimension, u32, u32, u32, u32, u32, u32, Swizzle)] = &[
            (Dimension::Tex2d, 512, 512, 1, 10, 16, 4, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, 512, 512, 1, 10, 8, 4, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, 256, 256, 1, 9, 16, 4, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, 256, 256, 1, 9, 8, 4, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, 192, 130, 1, 8, 4, 1, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, 133, 97, 1, 7, 2, 1, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, 131, 99, 1, 7, 1, 1, Swizzle::SW_64KB_S),
            (Dimension::Tex2d, 512, 512, 1, 10, 16, 4, Swizzle::SW_64KB_D),
            (Dimension::Tex2d, 512, 512, 1, 10, 8, 4, Swizzle::SW_64KB_D),
            (Dimension::Tex2d, 256, 256, 1, 9, 16, 4, Swizzle::SW_64KB_D),
            (Dimension::Tex2d, 256, 256, 1, 9, 8, 4, Swizzle::SW_64KB_D),
            (Dimension::Tex2d, 135, 111, 1, 7, 4, 1, Swizzle::SW_64KB_D),
            (Dimension::Tex2d, 129, 85, 1, 6, 2, 1, Swizzle::SW_64KB_D),
            (Dimension::Tex2d, 137, 73, 1, 6, 1, 1, Swizzle::SW_64KB_D),
            (Dimension::Tex2d, 128, 128, 2, 8, 16, 4, Swizzle::SW_4KB_S),
            (Dimension::Tex2d, 128, 128, 2, 8, 8, 4, Swizzle::SW_4KB_S),
            (Dimension::Tex2d, 128, 96, 2, 7, 4, 1, Swizzle::SW_4KB_D),
            (Dimension::Tex2d, 64, 64, 1, 5, 16, 4, Swizzle::SW_256B_S),
            (Dimension::Tex2d, 64, 64, 1, 5, 8, 4, Swizzle::SW_256B_D),
            (Dimension::Tex2d, 64, 48, 1, 5, 1, 1, Swizzle::SW_256B_D),
            (Dimension::Tex2d, 117, 63, 2, 4, 4, 1, Swizzle::LINEAR),
            (Dimension::Tex2d, 115, 61, 1, 1, 1, 1, Swizzle::LINEAR),
            (Dimension::Tex3d, 32, 24, 8, 4, 4, 1, Swizzle::LINEAR),
        ];

        for &(dim, w, h, d, mips, bpe, block, swizzle) in cases {
            let desc = Desc {
                dimension: dim,
                width: w,
                height: h,
                depth: d,
                mips,
                element_bytes: bpe,
                block,
                samples: 1,
                swizzle,
            };
            let layout = Layout::new(&desc).unwrap();
            assert!(supports(&layout), "expected GPU support for {desc:?}");

            let raw_len = layout.size as usize;
            let mut tiled = vec![0u8; raw_len];
            for (i, b) in tiled.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(2654435761) >> 24) ^ (i & 0xFF)) as u8;
            }

            let slices = if dim == Dimension::Tex3d { 1 } else { layout.slices };
            let mut parts = Vec::new();
            let mut offset = 0u64;
            for slice in 0..slices {
                for (mip, m) in layout.mips.iter().enumerate() {
                    let row_pitch = (m.width * bpe).next_multiple_of(256);
                    let depth = if dim == Dimension::Tex3d { m.depth } else { 1 };
                    let fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: offset,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: Default::default(),
                            Width: m.width * block,
                            Height: m.height * block,
                            Depth: depth,
                            RowPitch: row_pitch,
                        },
                    };
                    parts.push((mip as u32, slice, slice * mips + mip as u32, fp, m.height));
                    offset = (offset + u64::from(row_pitch) * u64::from(m.height) * u64::from(depth))
                        .next_multiple_of(512);
                }
            }
            let job = SubJob { layout: layout.clone(), parts };
            let dst_len = jobs_dst_bytes(std::slice::from_ref(&job));

            unsafe {
                std::ptr::copy_nonoverlapping(tiled.as_ptr(), raw_ptr, raw_len);
                alloc.Reset().unwrap();
                list.Reset(&alloc, None).unwrap();
                list.SetComputeRootSignature(&pass.root);
                let mut bound_pso = 0u8;
                let disp = record_subjob(&list, pass, &mut bound_pso, raw_gpu, dst_gpu, raw_len, &job);
                assert!(disp > 0);
                let to_src = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::transmute_copy(&dst_buf),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                        }),
                    },
                };
                list.ResourceBarrier(&[to_src]);
                list.CopyBufferRegion(&readback, 0, &dst_buf, 0, dst_len as u64);
                let back_uav = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::transmute_copy(&dst_buf),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                            StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        }),
                    },
                };
                list.ResourceBarrier(&[back_uav]);
                list.Close().unwrap();
                fence_val += 1;
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                queue.Signal(&fence, fence_val).unwrap();
                fence
                    .SetEventOnCompletion(fence_val, windows::Win32::Foundation::HANDLE::default())
                    .unwrap();
            }

            let mut ptr = std::ptr::null_mut();
            unsafe {
                readback
                    .Map(0, Some(&D3D12_RANGE { Begin: 0, End: dst_len }), Some(&mut ptr))
                    .unwrap();
            }
            let gpu_out = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), dst_len) };

            for &(mip, slice, _, fp, r) in &job.parts {
                let pitch = fp.Footprint.RowPitch as usize;
                let depth = fp.Footprint.Depth as usize;
                let plane = pitch * r as usize;
                let sub_len = plane * depth;
                let mut cpu = vec![0u8; sub_len];
                layout.detile(&tiled, mip, slice, &mut cpu, pitch, plane).unwrap();
                let gpu_sub = &gpu_out[fp.Offset as usize..fp.Offset as usize + sub_len];
                let m = &layout.mips[mip as usize];
                let row_bytes = m.width as usize * bpe as usize;
                for z in 0..depth {
                    for y in 0..m.height as usize {
                        let off = z * plane + y * pitch;
                        assert_eq!(
                            &gpu_sub[off..off + row_bytes],
                            &cpu[off..off + row_bytes],
                            "MISMATCH on {desc:?} mip={mip} slice={slice} z={z} y={y}"
                        );
                    }
                }
            }

            unsafe {
                readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            }
        }
    }

    #[test]
    fn gpu_detile_batch_matches_foxhunt_formats_bit_exact() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let pass = pass(host).expect("GPU detile PSOs must compile");
        let device = &host.device;
        let queue: ID3D12CommandQueue = unsafe {
            device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap()
        };

        // Pack 6 diverse tiled textures (1B, 2B, 4B, 8B, 16B; small & mip-tailed; S & D)
        // into ONE shared raw arena and ONE single `main_batch` Dispatch call.
        let cases = [
            Desc { dimension: Dimension::Tex2d, width: 64, height: 64, depth: 1, mips: 5, element_bytes: 16, block: 4, samples: 1, swizzle: Swizzle::SW_64KB_S },
            Desc { dimension: Dimension::Tex2d, width: 48, height: 32, depth: 1, mips: 4, element_bytes: 8, block: 4, samples: 1, swizzle: Swizzle::SW_4KB_D },
            Desc { dimension: Dimension::Tex2d, width: 32, height: 32, depth: 1, mips: 4, element_bytes: 4, block: 1, samples: 1, swizzle: Swizzle::SW_64KB_D },
            Desc { dimension: Dimension::Tex2d, width: 33, height: 19, depth: 1, mips: 3, element_bytes: 2, block: 1, samples: 1, swizzle: Swizzle::SW_256B_S },
            Desc { dimension: Dimension::Tex2d, width: 37, height: 23, depth: 1, mips: 3, element_bytes: 1, block: 1, samples: 1, swizzle: Swizzle::SW_4KB_S },
            Desc { dimension: Dimension::Tex2d, width: 17, height: 13, depth: 1, mips: 2, element_bytes: 1, block: 1, samples: 1, swizzle: Swizzle::SW_256B_D },
        ];

        let mut arena_bytes = Vec::<u8>::new();
        let mut batch_jobs = Vec::<BatchJob>::new();
        let mut total_groups = 0u32;
        let mut dst_cursor = 0usize;
        struct Expected {
            layout: Layout,
            tiled_range: (usize, usize),
            dst_base: usize,
            job: SubJob,
        }
        let mut expected = Vec::new();
        let mut seed = 0xCAFE_BABEu32;

        for desc in cases {
            let layout = Layout::new(&desc).unwrap();
            let raw_start = arena_bytes.len().next_multiple_of(16);
            arena_bytes.resize(raw_start, 0);
            let raw_len = layout.size as usize;
            let raw_aligned = raw_len.next_multiple_of(16);
            for _ in 0..raw_len {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                arena_bytes.push((seed >> 24) as u8);
            }
            arena_bytes.resize(raw_start + raw_aligned, 0);

            let mut parts = Vec::new();
            let mut local_off = 0u64;
            for mip in 0..desc.mips {
                let m = &layout.mips[mip as usize];
                let row_pitch = (m.width * desc.element_bytes).next_multiple_of(256);
                let fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: local_off,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
                        Width: m.width,
                        Height: m.height,
                        Depth: 1,
                        RowPitch: row_pitch,
                    },
                };
                local_off = (local_off + u64::from(row_pitch) * u64::from(m.height)).next_multiple_of(512);
                parts.push((mip, 0u32, mip, fp, m.height));
            }
            let job = SubJob { layout: layout.clone(), parts };
            assert!(push_batch_jobs(
                &mut batch_jobs,
                &mut total_groups,
                raw_start as u64,
                raw_len,
                dst_cursor,
                &job,
            ));
            expected.push(Expected { layout, tiled_range: (raw_start, raw_start + raw_len), dst_base: dst_cursor, job });
            dst_cursor = (dst_cursor + local_off as usize).next_multiple_of(512);
        }
        assert!(batch_jobs.len() > 10 && total_groups > 0);

        let mk_buf = |heap_type, size: usize, state, flags| -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES { Type: heap_type, ..Default::default() };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: size.max(256) as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            };
            let mut res: Option<ID3D12Resource> = None;
            unsafe {
                device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res).unwrap();
            }
            res.unwrap()
        };

        // Place BOTH raw tiled data AND batch jobs in the SAME persistently-mapped upload arena
        // with a non-zero 512-byte-aligned `jobs_at` offset (mirroring `texevents::upload_memory`).
        let jobs_at = arena_bytes.len().next_multiple_of(512);
        let jobs_bytes = batch_jobs.len() * std::mem::size_of::<BatchJob>();
        let arena_total = (jobs_at + jobs_bytes).next_multiple_of(512);
        let raw_buf = mk_buf(D3D12_HEAP_TYPE_UPLOAD, arena_total, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_FLAG_NONE);
        let dst_buf = mk_buf(D3D12_HEAP_TYPE_DEFAULT, dst_cursor, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
        let readback = mk_buf(D3D12_HEAP_TYPE_READBACK, dst_cursor, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_NONE);

        unsafe {
            let mut p = std::ptr::null_mut();
            raw_buf.Map(0, None, Some(&mut p)).unwrap();
            std::ptr::copy_nonoverlapping(arena_bytes.as_ptr(), p.cast::<u8>(), arena_bytes.len());
            std::ptr::copy_nonoverlapping(
                batch_jobs.as_ptr().cast::<u8>(),
                p.cast::<u8>().add(jobs_at),
                jobs_bytes,
            );

            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();

            let dispatches = record_batch(
                &list,
                pass,
                raw_buf.GetGPUVirtualAddress(),
                raw_buf.GetGPUVirtualAddress() + jobs_at as u64,
                dst_buf.GetGPUVirtualAddress(),
                dst_cursor as u32,
                batch_jobs.len() as u32,
                total_groups,
            );
            assert_eq!(dispatches, 1, "all 6 mixed-format multi-mip textures must fit in 1 Dispatch");

            let to_src = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(&dst_buf),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
            };
            list.ResourceBarrier(&[to_src]);
            list.CopyBufferRegion(&readback, 0, &dst_buf, 0, dst_cursor as u64);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();

            let mut out_ptr = std::ptr::null_mut();
            readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: dst_cursor }), Some(&mut out_ptr)).unwrap();
            let gpu_out = std::slice::from_raw_parts(out_ptr.cast::<u8>(), dst_cursor);

            for e in &expected {
                let tiled = &arena_bytes[e.tiled_range.0..e.tiled_range.1];
                let bpe = e.layout.desc.element_bytes as usize;
                for &(mip, slice, _, fp, r) in &e.job.parts {
                    let pitch = fp.Footprint.RowPitch as usize;
                    let sub_len = pitch * r as usize;
                    let mut cpu = vec![0u8; sub_len];
                    e.layout.detile(tiled, mip, slice, &mut cpu, pitch, sub_len).unwrap();
                    let gpu_sub = &gpu_out[e.dst_base + fp.Offset as usize..e.dst_base + fp.Offset as usize + sub_len];
                    let m = &e.layout.mips[mip as usize];
                    let row_bytes = m.width as usize * bpe;
                    for y in 0..m.height as usize {
                        let off = y * pitch;
                        assert_eq!(
                            &gpu_sub[off..off + row_bytes],
                            &cpu[off..off + row_bytes],
                            "BATCH MISMATCH on {:?} mip={mip} y={y}",
                            e.layout.desc
                        );
                    }
                }
            }
            readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        }
    }

    #[test]
    fn gpu_detile_batch_covers_relocated_arrays_npot_and_multi_dispatch() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let pass = pass(host).expect("GPU detile PSOs must compile");
        let device = &host.device;
        let queue: ID3D12CommandQueue = unsafe {
            device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap()
        };

        // Cover: cubemaps/arrays (slices > 1), relocated partial-mip slices (offset != 0),
        // extreme aspect ratios (1024x64, 64x1024), NPOT BC & uncompressed, all thin swizzles
        // and element sizes (1/2/4/8/16B), plus a large 4096x2048 BC7 texture forcing >65535 groups
        // if combined (testing GroupBase > 0 multi-dispatch chunking).
        let full_cases = [
            // Cubemap BC7 SW_64KB_S (6 slices, 9 mips -> tail + non-tail across 6 slices)
            Desc { dimension: Dimension::Tex2d, width: 256, height: 256, depth: 6, mips: 9, element_bytes: 16, block: 4, samples: 1, swizzle: Swizzle::SW_64KB_S },
            // Array BC1 SW_4KB_D (4 slices, 7 mips)
            Desc { dimension: Dimension::Tex2d, width: 128, height: 96, depth: 4, mips: 7, element_bytes: 8, block: 4, samples: 1, swizzle: Swizzle::SW_4KB_D },
            // Extreme aspect ratios with mip tails
            Desc { dimension: Dimension::Tex2d, width: 1024, height: 64, depth: 1, mips: 11, element_bytes: 16, block: 4, samples: 1, swizzle: Swizzle::SW_64KB_S },
            Desc { dimension: Dimension::Tex2d, width: 64, height: 1024, depth: 1, mips: 11, element_bytes: 8, block: 4, samples: 1, swizzle: Swizzle::SW_64KB_D },
            // NPOT BC7 & RGBA8 & R16 & R8
            Desc { dimension: Dimension::Tex2d, width: 300, height: 180, depth: 1, mips: 9, element_bytes: 16, block: 4, samples: 1, swizzle: Swizzle::SW_64KB_S },
            Desc { dimension: Dimension::Tex2d, width: 193, height: 127, depth: 2, mips: 8, element_bytes: 4, block: 1, samples: 1, swizzle: Swizzle::SW_64KB_D },
            Desc { dimension: Dimension::Tex2d, width: 149, height: 83, depth: 2, mips: 8, element_bytes: 2, block: 1, samples: 1, swizzle: Swizzle::SW_4KB_S },
            Desc { dimension: Dimension::Tex2d, width: 151, height: 79, depth: 2, mips: 8, element_bytes: 1, block: 1, samples: 1, swizzle: Swizzle::SW_4KB_D },
            // 1D texture
            Desc { dimension: Dimension::Tex1d, width: 513, height: 1, depth: 2, mips: 10, element_bytes: 4, block: 1, samples: 1, swizzle: Swizzle::SW_4KB_S },
            // 2048x2048 RGBA8 (256x256 = 65536 groups for mip 0 alone -> forces GroupBase > 0 second Dispatch!)
            Desc { dimension: Dimension::Tex2d, width: 2048, height: 2048, depth: 1, mips: 1, element_bytes: 4, block: 1, samples: 1, swizzle: Swizzle::SW_64KB_S },
        ];

        let mut arena_bytes = Vec::<u8>::new();
        let mut batch_jobs = Vec::<BatchJob>::new();
        let mut total_groups = 0u32;
        let mut dst_cursor = 0usize;
        struct Expected {
            layout: Layout,
            tiled_range: (usize, usize),
            dst_base: usize,
            job: SubJob,
        }
        let mut expected = Vec::new();
        let mut seed = 0x1357_9BDFu32;

        // Add full multi-slice cases
        for desc in full_cases {
            let layout = Layout::new(&desc).unwrap();
            assert!(supports(&layout), "expected GPU support for {desc:?}");
            let raw_start = arena_bytes.len().next_multiple_of(512);
            arena_bytes.resize(raw_start, 0);
            let raw_len = layout.size as usize;
            let raw_aligned = raw_len.next_multiple_of(16);
            arena_bytes.reserve(raw_aligned);
            for _ in 0..raw_len {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                arena_bytes.push((seed >> 24) as u8);
            }
            arena_bytes.resize(raw_start + raw_aligned, 0);

            let mut parts = Vec::new();
            let mut local_off = 0u64;
            for slice in 0..layout.slices {
                for mip in 0..desc.mips {
                    let m = &layout.mips[mip as usize];
                    let row_pitch = (m.width * desc.element_bytes).next_multiple_of(256);
                    let fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: local_off,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
                            Width: m.width * desc.block,
                            Height: m.height * desc.block,
                            Depth: 1,
                            RowPitch: row_pitch,
                        },
                    };
                    local_off = (local_off + u64::from(row_pitch) * u64::from(m.height)).next_multiple_of(512);
                    parts.push((mip, slice, slice * desc.mips + mip, fp, m.height));
                }
            }
            let job = SubJob { layout: layout.clone(), parts };
            assert!(push_batch_jobs(&mut batch_jobs, &mut total_groups, raw_start as u64, raw_len, dst_cursor, &job));
            expected.push(Expected { layout, tiled_range: (raw_start, raw_start + raw_len), dst_base: dst_cursor, job });
            dst_cursor = (dst_cursor + local_off as usize).next_multiple_of(512);
        }

        // Add a relocated partial-mip case (mip 0 only of a 512x512 BC7 cubemap slice 3, matching mips.rs::relocated)
        {
            let desc = Desc { dimension: Dimension::Tex2d, width: 512, height: 512, depth: 6, mips: 10, element_bytes: 16, block: 4, samples: 1, swizzle: Swizzle::SW_64KB_S };
            let layout = Layout::new(&desc).unwrap();
            let slice = 3u32;
            let mip = 0u32;
            let m = &layout.mips[mip as usize];
            let m_len = u64::from(m.pitch) * u64::from(m.rows) * u64::from(desc.element_bytes);
            let mut r = layout.clone();
            r.slices = 1;
            r.slice_size = m_len;
            r.size = m_len;
            for (lvl, rm) in r.mips.iter_mut().enumerate() {
                rm.offset = if lvl == 0 { 0 } else { 0 };
            }
            let raw_start = arena_bytes.len().next_multiple_of(512);
            arena_bytes.resize(raw_start, 0);
            let raw_len = m_len as usize;
            let raw_aligned = raw_len.next_multiple_of(16);
            for _ in 0..raw_len {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                arena_bytes.push((seed >> 24) as u8);
            }
            arena_bytes.resize(raw_start + raw_aligned, 0);
            let row_pitch = (m.width * desc.element_bytes).next_multiple_of(256);
            let fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
                    Width: m.width * desc.block,
                    Height: m.height * desc.block,
                    Depth: 1,
                    RowPitch: row_pitch,
                },
            };
            let local_off = (u64::from(row_pitch) * u64::from(m.height)).next_multiple_of(512);
            let job = SubJob { layout: r.clone(), parts: vec![(0, 0, slice * desc.mips, fp, m.height)] };
            assert!(push_batch_jobs(&mut batch_jobs, &mut total_groups, raw_start as u64, raw_len, dst_cursor, &job));
            expected.push(Expected { layout: r, tiled_range: (raw_start, raw_start + raw_len), dst_base: dst_cursor, job });
            dst_cursor = (dst_cursor + local_off as usize).next_multiple_of(512);
        }

        assert!(total_groups > 65_535, "must exercise multi-dispatch GroupBase > 0 (got {total_groups})");

        let mk_buf = |heap_type, size: usize, state, flags| -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES { Type: heap_type, ..Default::default() };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: size.max(256) as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            };
            let mut res: Option<ID3D12Resource> = None;
            unsafe {
                device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res).unwrap();
            }
            res.unwrap()
        };

        let jobs_at = arena_bytes.len().next_multiple_of(512);
        let jobs_bytes = batch_jobs.len() * std::mem::size_of::<BatchJob>();
        let arena_total = (jobs_at + jobs_bytes).next_multiple_of(512);
        let raw_buf = mk_buf(D3D12_HEAP_TYPE_UPLOAD, arena_total, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_FLAG_NONE);
        let dst_buf = mk_buf(D3D12_HEAP_TYPE_DEFAULT, dst_cursor, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
        let readback = mk_buf(D3D12_HEAP_TYPE_READBACK, dst_cursor, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_NONE);

        unsafe {
            let mut p = std::ptr::null_mut();
            raw_buf.Map(0, None, Some(&mut p)).unwrap();
            std::ptr::copy_nonoverlapping(arena_bytes.as_ptr(), p.cast::<u8>(), arena_bytes.len());
            std::ptr::copy_nonoverlapping(
                batch_jobs.as_ptr().cast::<u8>(),
                p.cast::<u8>().add(jobs_at),
                jobs_bytes,
            );

            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();

            let dispatches = record_batch(
                &list,
                pass,
                raw_buf.GetGPUVirtualAddress(),
                raw_buf.GetGPUVirtualAddress() + jobs_at as u64,
                dst_buf.GetGPUVirtualAddress(),
                dst_cursor as u32,
                batch_jobs.len() as u32,
                total_groups,
            );
            assert!(dispatches >= 2, "expected >= 2 dispatches for total_groups={total_groups}");

            let to_src = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(&dst_buf),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
            };
            list.ResourceBarrier(&[to_src]);
            list.CopyBufferRegion(&readback, 0, &dst_buf, 0, dst_cursor as u64);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).unwrap();

            let mut out_ptr = std::ptr::null_mut();
            readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: dst_cursor }), Some(&mut out_ptr)).unwrap();
            let gpu_out = std::slice::from_raw_parts(out_ptr.cast::<u8>(), dst_cursor);

            for e in &expected {
                let tiled = &arena_bytes[e.tiled_range.0..e.tiled_range.1];
                let bpe = e.layout.desc.element_bytes as usize;
                for &(mip, slice, _, fp, r) in &e.job.parts {
                    let pitch = fp.Footprint.RowPitch as usize;
                    let sub_len = pitch * r as usize;
                    let mut cpu = vec![0u8; sub_len];
                    e.layout.detile(tiled, mip, slice, &mut cpu, pitch, sub_len).unwrap();
                    let gpu_sub = &gpu_out[e.dst_base + fp.Offset as usize..e.dst_base + fp.Offset as usize + sub_len];
                    let m = &e.layout.mips[mip as usize];
                    let row_bytes = m.width as usize * bpe;
                    for y in 0..m.height as usize {
                        let off = y * pitch;
                        assert_eq!(
                            &gpu_sub[off..off + row_bytes],
                            &cpu[off..off + row_bytes],
                            "BATCH EDGE MISMATCH on {:?} mip={mip} slice={slice} y={y}",
                            e.layout.desc
                        );
                    }
                }
            }
            readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        }
    }
}
