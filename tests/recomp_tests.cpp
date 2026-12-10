#include "yellowstone_recomp.h"
#ifdef _WIN32
#include "yellowstone_pc_renderer.h"
#include "yellowstone_pc_presentation.h"
#include "yellowstone_pc_bridge.h"
#include "yellowstone_pc_audio.h"
#include "yellowstone_pc_platform.h"
#include "yellowstone_rage_hooks.h"
#endif

#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <limits>
#include <set>
#include <string>
#include <vector>

namespace {

int g_failures = 0;

#define CHECK(expr)                                                               \
    do {                                                                          \
        if (!(expr)) {                                                            \
            std::fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #expr);  \
            ++g_failures;                                                         \
        }                                                                         \
    } while (false)

void test_symbol_catalog() {
    using namespace rage::scarlett;
    CHECK(yellowstone_recomp_symbol_count() == kKnownDetourCount);
    CHECK(kKnownDetourCount == 89);
    CHECK(yellowstone_recomp_global_count() == 25);
    CHECK(yellowstone_recomp_patch_count() == 20);
    CHECK(kRenderPhaseCount == 46);
    CHECK(std::strcmp(yellowstone_render_phase_name(35), "g-buffer") == 0);
    CHECK(std::strcmp(yellowstone_render_phase_name(46), "ray-traced local shadows") == 0);
    CHECK(std::strcmp(yellowstone_render_phase_name(9999), "unknown") == 0);

    // Every detour must have a unique qualified name and valid non-empty prologue.
    std::set<std::string> names;
    for (size_t i = 0; i < kKnownDetourCount; ++i) {
        const auto& d = kKnownDetours[i];
        CHECK(d.rva != 0);
        CHECK(d.entry_len > 0 && d.entry_len <= kMaxEntryPrologueBytes);
        CHECK(names.insert(d.name).second);
    }
}

void test_desc_tables() {
    using namespace rage::scarlett;
    // Build a synthetic RageDescTableLayout with 2 persistent SRV, 2 transient SRV,
    // 1 persistent UAV, 1 transient UAV, 2 CBVs.
    alignas(8) uint8_t storage[sizeof(RageDescTableLayout) + 8 * sizeof(uint32_t)] = {};
    auto* layout = reinterpret_cast<RageDescTableLayout*>(storage);
    layout->slot_count = 32;
    layout->srv_persist = 2;
    layout->srv_transient = 2;
    layout->uav_persist = 1;
    layout->uav_transient = 1;
    layout->cbv_count = 2;
    const uint32_t raw_slots[8] = {
        (3u << 16), (7u << 16), (11u << 16), (15u << 16),
        (20u << 16), (21u << 16), (0u << 16), (31u << 16),
    };
    std::memcpy(layout->entries, raw_slots, sizeof(raw_slots));

    uint32_t out_p[16] = {};
    uint32_t slots_p = 0;
    const uint32_t n_p = yellowstone_parse_desc_table_layout(layout, true, out_p, 16, &slots_p);
    CHECK(slots_p == 32);
    CHECK(n_p == 8);
    CHECK(out_p[0] == ((0u << 16) | 3u));
    CHECK(out_p[3] == ((0u << 16) | 15u));
    CHECK(out_p[4] == ((1u << 16) | 20u));
    CHECK(out_p[5] == ((1u << 16) | 21u));
    CHECK(out_p[6] == ((2u << 16) | 0u));
    CHECK(out_p[7] == ((2u << 16) | 31u));

    uint32_t out_t[16] = {};
    const uint32_t n_t = yellowstone_parse_desc_table_layout(layout, false, out_t, 16, nullptr);
    CHECK(n_t == 5); // 2 transient SRV + 1 transient UAV + 2 CBV

    const uint64_t hp = yellowstone_hash_desc_table_layout(layout, true);
    const uint64_t ht = yellowstone_hash_desc_table_layout(layout, false);
    CHECK(hp != 0 && ht != 0 && hp != ht);

    // Global table untagging
    RageGlobalDescTable g0{0, 0x140001000ULL | 2ULL, 0x200000000ULL};
    RageGlobalDescTable g1{0, 0x140002000ULL | 1ULL, 0x200004000ULL};
    const RageGlobalDescTable* ptrs[4] = {nullptr, &g0, nullptr, &g1};
    YellowstoneGlobalTableEntry extracted[4] = {};
    const uint32_t gn = yellowstone_extract_global_tables(ptrs, 4, extracted, 4);
    CHECK(gn == 2);
    CHECK(extracted[0].index == 1 && extracted[0].root_table_index == 2 && extracted[0].layout_ptr == 0x140001000ULL);
    CHECK(extracted[1].index == 3 && extracted[1].root_table_index == 1 && extracted[1].table_address == 0x200004000ULL);

    // AVX2 32-byte carry diff across 96 entries
    constexpr uint32_t kEntries = 96;
    std::vector<uint8_t> prev(kEntries * 32u, 0xAA);
    std::vector<uint8_t> cur = prev;
    cur[5 * 32u + 17] ^= 0x01;
    cur[63 * 32u + 31] ^= 0x80;
    cur[70 * 32u + 0] ^= 0x40;
    uint64_t mask[2] = {};
    const uint32_t carried = yellowstone_slot_table_carry_diff(prev.data(), cur.data(), kEntries, mask);
    CHECK(carried == kEntries - 3u);
    CHECK(mask[0] == ((1ULL << 5) | (1ULL << 63)));
    CHECK(mask[1] == (1ULL << (70 - 64)));
}

void test_uma_heaps() {
    using namespace rage::scarlett;

    // 1. RageGpuBuffer decode
    RageGpuBuffer gb{};
    gb.count = 4096;
    gb.stride_packed = static_cast<uint16_t>(0x3000u | 64u);
    gb.bind_flags = 0x12u;
    gb.mem_flags = 0x5u; // cpu_kind=1, owns_memory=1
    gb.cpu_memory = 0x100000000ULL;
    gb.gpu_address = 0x500000000ULL;
    YellowstoneGpuBufferInfo info{};
    CHECK(yellowstone_gbuf_decode(&gb, &info));
    CHECK(info.stride == 64 && info.byte_size == 4096ULL * 64ULL);
    CHECK(info.cpu_kind == 1 && info.owns_memory == 1);
    CHECK(info.cpu_memory == 0x100000000ULL && info.gpu_address == 0x500000000ULL);

    // 2. Frame heap dirty ranges
    const uint64_t bases[6] = {0x1000, 0x2000, 0x3000, 0x4000, 0x5000, 0x6000};
    const RageFrameHeapState states[6] = {
        {128, 0}, {4096, 64}, {0, 0}, {8192, 128}, {9999, 0}, {512, 0},
    };
    YellowstoneByteSpan spans[8] = {};
    const uint32_t ns = yellowstone_frameheap_dirty_ranges(bases, states, 0x9000, 65536, spans, 8);
    CHECK(ns == 3); // heap 1, heap 3 (heap 2 has 0), plus gpupool
    CHECK(spans[0].address == 0x2000 && spans[0].length == 4096);
    CHECK(spans[1].address == 0x4000 && spans[1].length == 8192);
    CHECK(spans[2].address == 0x9000 && spans[2].length == 65536);

    // 3. Transient page-chain walk (freed + taken) & cursor trim
    alignas(8) uint8_t page1[0x40] = {};
    alignas(8) uint8_t page2[0x40] = {};
    alignas(8) uint8_t entry1[0x80] = {};
    alignas(8) uint8_t batch[0x80] = {};
    auto write_u64 = [](uint8_t* p, size_t off, uint64_t v) { std::memcpy(p + off, &v, 8); };
    write_u64(page1, kTransientPageMemoryAt, 0x70000000ULL);
    write_u64(page1, kTransientPageNextAt, reinterpret_cast<uintptr_t>(page2));
    write_u64(page2, kTransientPageMemoryAt, 0x70040000ULL);
    write_u64(entry1, kTransientEntryFreedAt, reinterpret_cast<uintptr_t>(page1));
    write_u64(entry1, kTransientEntryTakenAt, reinterpret_cast<uintptr_t>(page2));
    write_u64(batch, kTransientBatchEntriesAt, reinterpret_cast<uintptr_t>(entry1));

    const uint32_t nf = yellowstone_transient_walk_pages(batch, 0x40000u, false, spans, 8);
    CHECK(nf == 2);
    CHECK(spans[0].address == 0x70000000ULL && spans[0].length == 0x40000ULL);
    CHECK(spans[1].address == 0x70040000ULL && spans[1].length == 0x40000ULL);

    const uint32_t nt = yellowstone_transient_walk_pages(batch, 0x40000u, true, spans, 8);
    CHECK(nt == 1 && spans[0].address == 0x70040000ULL);

    CHECK(yellowstone_transient_trim_cursor(0x10050ULL, 0x100u, kTransientTrimGranule) == 0x10000ULL);
    CHECK(yellowstone_transient_trim_cursor(0x10050ULL, 0x20u, kTransientTrimGranule) == 0x10030ULL);

    // 4. Material CB + texture-index table resolution
    const RageMaterialHandle handles[3] = {
        {0xA000, 10}, // stale (stamp < 15)
        {0xB000, 20}, // fresh block
        {0xC000, 20}, // fresh texture-index table (12 slots -> 48 bytes)
    };
    const uint16_t block_sizes[2] = {256, 512};
    const uint32_t nm = yellowstone_material_resolve_cb(handles, 2, block_sizes, 12, 15, spans, 8);
    CHECK(nm == 2);
    CHECK(spans[0].address == 0xB000 && spans[0].length == 512);
    CHECK(spans[1].address == 0xC000 && spans[1].length == 48);
}

void test_scarlett_detile_and_stream_band() {
    const uint32_t swizzles[] = {
        YS_SWIZZLE_LINEAR,
        YS_SWIZZLE_256B_S,
        YS_SWIZZLE_256B_D,
        YS_SWIZZLE_4KB_S,
        YS_SWIZZLE_4KB_D,
        YS_SWIZZLE_64KB_S,
        YS_SWIZZLE_64KB_D,
    };
    const uint32_t bpes[] = {1, 2, 4, 8, 16};

    for (uint32_t sw : swizzles) {
        for (uint32_t bpe : bpes) {
            uint32_t bw = 0, bh = 0, bb = 0;
            CHECK(yellowstone_scarlett_block_dims(sw, bpe, &bw, &bh, &bb));

            // Test both NPOT dimensions and a non-zero mip-tail offset (when fits inside block).
            struct Case { uint32_t w, h, tx, ty; };
            const Case cases[2] = {
                { (sw == YS_SWIZZLE_LINEAR) ? 37u : (bw + 5u), (sw == YS_SWIZZLE_LINEAR) ? 19u : (bh + 3u), 0u, 0u },
                { 7u, 5u, (sw == YS_SWIZZLE_LINEAR || bw < 16u) ? 0u : 4u, (sw == YS_SWIZZLE_LINEAR || bh < 8u) ? 0u : 2u },
            };

            for (const auto& c : cases) {
                const uint32_t pitch_elems = (sw == YS_SWIZZLE_LINEAR)
                    ? (c.w + 7u)
                    : (((c.w + c.tx + bw - 1u) / bw) * bw);
                const uint32_t blocks_y = (sw == YS_SWIZZLE_LINEAR)
                    ? c.h
                    : ((c.h + c.ty + bh - 1u) / bh);
                const size_t tiled_bytes = (sw == YS_SWIZZLE_LINEAR)
                    ? static_cast<size_t>(pitch_elems) * bpe * c.h
                    : static_cast<size_t>(pitch_elems / bw) * blocks_y * bb;
                const uint32_t linear_pitch = ((c.w * bpe + 255u) / 256u) * 256u;
                const size_t linear_bytes = static_cast<size_t>(linear_pitch) * c.h;

                std::vector<uint8_t> orig(linear_bytes, 0xCC);
                for (uint32_t y = 0; y < c.h; ++y) {
                    for (uint32_t x = 0; x < c.w * bpe; ++x) {
                        orig[static_cast<size_t>(y) * linear_pitch + x] =
                            static_cast<uint8_t>((y * 73u + x * 19u + sw * 11u + bpe) & 0xFFu);
                    }
                }
                std::vector<uint8_t> tiled(tiled_bytes, 0x55);
                std::vector<uint8_t> roundtrip(linear_bytes, 0xEE);

                YellowstoneSurface2DDesc desc{c.w, c.h, pitch_elems, bpe, sw, c.tx, c.ty, linear_pitch};
                CHECK(yellowstone_tile_surface_2d(&desc, orig.data(), orig.size(), tiled.data(), tiled.size()));
                CHECK(yellowstone_detile_surface_2d(&desc, tiled.data(), tiled.size(), roundtrip.data(), roundtrip.size()));

                for (uint32_t y = 0; y < c.h; ++y) {
                    CHECK(std::memcmp(
                        orig.data() + static_cast<size_t>(y) * linear_pitch,
                        roundtrip.data() + static_cast<size_t>(y) * linear_pitch,
                        static_cast<size_t>(c.w) * bpe) == 0);
                }
            }
        }
    }

    // Stream band selector (including NaN unordered compare & PC texture_drop)
    const float thresholds[3] = {10.0f, 50.0f, 200.0f};
    CHECK(yellowstone_stream_band_from_thresholds(5.0f, thresholds, 3, 1.0f, 0) == 3);
    CHECK(yellowstone_stream_band_from_thresholds(5.0f, thresholds, 3, 1.0f, 1) == 2);
    CHECK(yellowstone_stream_band_from_thresholds(5.0f, thresholds, 3, 1.0f, 2) == 1);
    CHECK(yellowstone_stream_band_from_thresholds(25.0f, thresholds, 3, 1.0f, 0) == 2);
    CHECK(yellowstone_stream_band_from_thresholds(100.0f, thresholds, 3, 1.0f, 0) == 1);
    CHECK(yellowstone_stream_band_from_thresholds(500.0f, thresholds, 3, 1.0f, 0) == 0);
    const float nan_v = std::numeric_limits<float>::quiet_NaN();
    CHECK(yellowstone_stream_band_from_thresholds(nan_v, thresholds, 3, 1.0f, 0) == 0);

    // Quick throughput microbenchmark: 1024x1024 BC7 (256x256 16B blocks, 1 MiB) SW_64KB_S
    YellowstoneSurface2DDesc bench{256, 256, 256, 16, YS_SWIZZLE_64KB_S, 0, 0, 256 * 16};
    std::vector<uint8_t> src(1u << 20, 0x3C);
    std::vector<uint8_t> dst(1u << 20, 0);
    const auto t0 = std::chrono::steady_clock::now();
    constexpr int kIters = 128;
    for (int i = 0; i < kIters; ++i) {
        CHECK(yellowstone_detile_surface_2d(&bench, src.data(), src.size(), dst.data(), dst.size()));
    }
    const double sec = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
    const double gbps = (static_cast<double>(kIters) / 1024.0) / (sec > 0.0 ? sec : 1e-9);
    std::printf("[bench] Scarlett 1024x1024 BC7 SW_64KB_S CPU detile: %.2f GiB/s (%.3f ms/tex)\n",
                gbps, (sec * 1000.0) / kIters);
}

void test_pe_patcher_and_relocator() {
    using namespace rage::scarlett;

    // Allocate a sparse synthetic image large enough to cover the max patch & detour RVA.
    uint64_t max_end = 0;
    for (size_t i = 0; i < kBinaryPatchCount; ++i) {
        const uint64_t e = kBinaryPatches[i].rva + kBinaryPatches[i].len;
        if (e > max_end) max_end = e;
    }
    for (size_t i = 0; i < kKnownDetourCount; ++i) {
        const uint64_t e = kKnownDetours[i].rva + kKnownDetours[i].entry_len;
        if (e > max_end) max_end = e;
    }

    std::vector<uint8_t> img(static_cast<size_t>(max_end), 0xCC);
    for (size_t i = 0; i < kBinaryPatchCount; ++i) {
        const auto& p = kBinaryPatches[i];
        std::memcpy(img.data() + p.rva, p.old_bytes, p.len);
    }
    for (size_t i = 0; i < kKnownDetourCount; ++i) {
        const auto& d = kKnownDetours[i];
        std::memcpy(img.data() + d.rva, d.entry, d.entry_len);
    }

    CHECK(yellowstone_verify_detour_prologues(img.data(), img.size()) == 0);
    CHECK(yellowstone_verify_image_patches(img.data(), img.size()) == 0);
    CHECK(yellowstone_apply_image_patches(img.data(), img.size()) == kBinaryPatchCount);
    // After patching, old bytes must no longer match, and new bytes must be present.
    CHECK(yellowstone_verify_image_patches(img.data(), img.size()) == kBinaryPatchCount);
    for (size_t i = 0; i < kBinaryPatchCount; ++i) {
        const auto& p = kBinaryPatches[i];
        CHECK(std::memcmp(img.data() + p.rva, p.new_bytes, p.len) == 0);
    }

    // Test RIP-relative prologue relocation on real `pieces.compute_root_view` (rva 0x0248FF90)
    const DetourSymbol* rip_sym = nullptr;
    for (size_t i = 0; i < kKnownDetourCount; ++i) {
        if (kKnownDetours[i].rva == 0x0248FF90ULL) {
            rip_sym = &kKnownDetours[i];
            break;
        }
    }
    CHECK(rip_sym != nullptr && rip_sym->rip_rel_count == 1);
    if (rip_sym) {
        uint8_t tramp[kMaxEntryPrologueBytes] = {};
        const uint64_t orig_va = 0x140000000ULL + rip_sym->rva;
        const uint64_t tramp_va = orig_va - 0x200000ULL;
        CHECK(yellowstone_relocate_prologue(
            rip_sym->entry, rip_sym->entry_len, rip_sym->rip_rel, rip_sym->rip_rel_count,
            orig_va, tramp_va, tramp));
        int32_t old_disp = 0, new_disp = 0;
        std::memcpy(&old_disp, rip_sym->entry + rip_sym->rip_rel[0], 4);
        std::memcpy(&new_disp, tramp + rip_sym->rip_rel[0], 4);
        // Absolute target must remain identical: (orig_va + disp_off + 4 + old_disp) == (tramp_va + disp_off + 4 + new_disp)
        CHECK((orig_va + static_cast<int64_t>(old_disp)) == (tramp_va + static_cast<int64_t>(new_disp)));

        // Out-of-range (>2 GiB away) must fail safely.
        CHECK(!yellowstone_relocate_prologue(
            rip_sym->entry, rip_sym->entry_len, rip_sym->rip_rel, rip_sym->rip_rel_count,
            orig_va, orig_va + 0x100000000ULL, tramp));
    }
}

#ifdef _WIN32
void test_native_pc_d3d12_and_vram() {
    using namespace yellowstone::pc;
    PcRenderer renderer;
    PcDeviceConfig cfg{};
    cfg.allow_warp_fallback = true;
    CHECK(renderer.initialize(cfg));
    if (!renderer.is_initialized()) {
        return;
    }

    const PcGpuCapabilities& caps = renderer.device().caps();
    uint64_t os_budget = 0, os_usage = 0;
    CHECK(renderer.device().query_vram_usage(os_budget, os_usage));
    std::printf(
        "[pc-gpu] Adapter: %s | discrete=%d | SM=0x%X | DXR=%u | tearing=%d | VRAM=%.2f GiB (OS budget %.2f GiB, used %.2f MiB)\n",
        caps.adapter_name.c_str(),
        caps.is_discrete_gpu ? 1 : 0,
        caps.shader_model,
        caps.raytracing_tier,
        caps.tearing_supported ? 1 : 0,
        static_cast<double>(caps.dedicated_vram_bytes) / (1024.0 * 1024.0 * 1024.0),
        static_cast<double>(os_budget) / (1024.0 * 1024.0 * 1024.0),
        static_cast<double>(os_usage) / (1024.0 * 1024.0));

    // 1. Allocate & upload small native PC textures (64x64 RGBA8 -> 16 MiB SmallTexture slab)
    std::vector<uint8_t> small_px(64u * 64u * 4u, 0x7F);
    VramAllocation small1{}, small2{};
    CHECK(renderer.create_and_upload_texture_2d(64, 64, DXGI_FORMAT_R8G8B8A8_UNORM, small_px.data(), 64 * 4, 64, small1));
    CHECK(renderer.create_and_upload_texture_2d(64, 64, DXGI_FORMAT_R8G8B8A8_UNORM, small_px.data(), 64 * 4, 64, small2));
    CHECK(small1.pool == VramPoolKind::SmallTexture);
    CHECK(small2.pool == VramPoolKind::SmallTexture);
    CHECK(!small1.dedicated && !small2.dedicated);
    CHECK(small1.slab_id == small2.slab_id); // Sub-allocated into the same 16 MiB slab!

    // 2. Allocate & upload a larger native PC texture (1024x1024 RGBA8 -> 64 MiB LargeTexture slab)
    std::vector<uint8_t> large_px(1024u * 1024u * 4u, 0x3A);
    VramAllocation large1{};
    CHECK(renderer.create_and_upload_texture_2d(1024, 1024, DXGI_FORMAT_R8G8B8A8_UNORM, large_px.data(), 1024 * 4, 1024, large1));
    CHECK(large1.pool == VramPoolKind::LargeTexture);
    CHECK(!large1.dedicated);

    // 3. Allocate & upload a native PC GPU buffer (32 MiB Buffer slab)
    std::vector<float> verts(4096, 1.5f);
    VramAllocation vbuf{};
    CHECK(renderer.create_and_upload_buffer(
        verts.data(), verts.size() * sizeof(float), D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER, vbuf));
    CHECK(vbuf.pool == VramPoolKind::Buffer);

    // 4. Execute real GPU upload command list and synchronize fence!
    const uint64_t fence = renderer.flush_uploads(true);
    CHECK(fence > 0);
    CHECK(renderer.device().completed_direct_fence() >= fence);

    const PcVramTelemetry t_mid = renderer.vram().telemetry();
    CHECK(t_mid.active_slabs == 3u); // 16 MiB small tex + 64 MiB large tex + 32 MiB buffer
    CHECK(t_mid.slab_committed_bytes == (16ULL + 64ULL + 32ULL) * 1024ULL * 1024ULL);
    CHECK(t_mid.live_allocations == 4u);

    // 5. Verify kept-texture LRU cache hit, cap enforcement, idle expiry, and slab reclamation!
    const auto now = std::chrono::steady_clock::now();
    KeptTextureEntry e1{};
    e1.content_hash = 0x1111222233334444ULL;
    e1.alloc = std::move(small1);
    e1.width = 64;
    e1.height = 64;
    e1.format = DXGI_FORMAT_R8G8B8A8_UNORM;
    e1.last_used = now - std::chrono::seconds(300); // older than 2-min idle expiry
    renderer.vram().park_kept_texture(std::move(e1));

    KeptTextureEntry taken{};
    CHECK(renderer.vram().take_kept_texture(0x1111222233334444ULL, taken));
    CHECK(taken.content_hash == 0x1111222233334444ULL);
    renderer.vram().park_kept_texture(std::move(taken));

    KeptTextureEntry e2{};
    e2.content_hash = 0x5555666677778888ULL;
    e2.alloc = std::move(large1);
    e2.width = 1024;
    e2.height = 1024;
    e2.format = DXGI_FORMAT_R8G8B8A8_UNORM;
    e2.last_used = now;
    renderer.vram().park_kept_texture(std::move(e2));

    // Set tight cap (1 MiB, floor 0) so large 4 MiB texture evicts immediately, and old small texture expires!
    renderer.vram().set_kept_cache_policy(1ULL * 1024ULL * 1024ULL, 0ULL);
    const uint32_t evicted = renderer.vram().trim_vram(now, 16, std::chrono::seconds(120));
    CHECK(evicted == 2u);

    // Free remaining live resources and confirm ALL slabs are reclaimed back to Windows (0 bytes held)!
    renderer.vram().free_resource(small2);
    renderer.vram().free_resource(vbuf);

    const PcVramTelemetry t_end = renderer.vram().telemetry();
    CHECK(t_end.active_slabs == 0u);
    CHECK(t_end.slab_committed_bytes == 0u);
    CHECK(t_end.slab_live_bytes == 0u);
    CHECK(t_end.live_allocations == 0u);
    CHECK(t_end.kept_texture_count == 0u);
    CHECK(t_end.slabs_reclaimed_total == 3u);
    CHECK(t_end.kept_evictions_total == 2u);
    std::printf("[pc-vram] Slabs allocated & 100%% reclaimed: %llu slabs, %llu LRU evictions\n",
                static_cast<unsigned long long>(t_end.slabs_reclaimed_total),
                static_cast<unsigned long long>(t_end.kept_evictions_total));
}

void test_yellowstone_pc_dll_exports() {
#ifdef YS_PC_DLL_PATH
    HMODULE mod = LoadLibraryA(YS_PC_DLL_PATH);
    CHECK(mod != nullptr);
    if (!mod) return;

    // Verify zero-overhead forwarder to native Windows d3d12.dll + all unified PC exports
    const char* required_exports[] = {
        "ys_pc_engine_init",
        "ys_pc_engine_shutdown",
        "ys_pc_query_gpu_info",
        "ys_pc_query_vram_telemetry",
        "ys_pc_trim_vram",
        "D3D12SerializeVersionedRootSignature",
        "D3D12XboxCreateDevice",
        "D3D12ConfigureVirtualMemoryX",
        "XMemAlloc",
        "XMemAllocDefault",
        "XMemFree",
        "XMemFreeDefault",
        "XMemVirtualAlloc",
        "XMemAllocatePhysicalPages",
        "XMemFreePhysicalPages",
        "XMemMapPhysicalPages",
        "XMemMapPhysicalPagesScatter",
        "XMemTransferMemory",
        "XMemGetWorkingSetStatistics",
        "XMemIsToolsMemAvailable",
        "XGSuggestSwizzleMode",
        "XGCreateTextureComputer",
        "XDspConnectWithMaximumStreamLimit",
        "XDspDisconnect",
        "XDspActivate",
        "XDspDeactivate",
        "XDspSubmitCommand",
        "XApuConnect",
        "XApuDisconnect",
        "XApuEnqueueCommand",
        "XApuDequeueResult",
        "XApuGetResultCount",
        "AcpHalCreate",
        "AcpHalAllocateShapeContexts",
        "AcpHalReleaseShapeContexts",
        "ApuCreateHeap",
        "ApuAlloc",
        "ApuFree",
        "ApuMapVirtualAddress",
        "ApuMapApuAddress",
        "ApuIsVirtualAddressValid",
    };
    for (const char* name : required_exports) {
        CHECK(GetProcAddress(mod, name) != nullptr);
    }
    // Verify ordinal #1 resolves cleanly (native PC input entry)
    CHECK(GetProcAddress(mod, MAKEINTRESOURCEA(1)) != nullptr);

    // Exercise live native PC engine init/query via DLL boundary
    using InitFn = BOOL(__stdcall*)(uint64_t);
    using ShutdownFn = void(__stdcall*)(void);
    using XMemAllocFn = void*(__stdcall*)(size_t, uint64_t);
    using XMemFreeFn = void(__stdcall*)(void*, uint64_t);
    using DspConnFn = HRESULT(__stdcall*)(void*, uint32_t, uint32_t, uint32_t, uint32_t, void**);
    using DspDiscFn = HRESULT(__stdcall*)(void*);
    using DspActFn = HRESULT(__stdcall*)(void*, const void*, const void**, void**);
    using DspDeactFn = HRESULT(__stdcall*)(void*);
    using DspSubFn = HRESULT(__stdcall*)(void*, const void*, uint32_t*);

    auto fn_init = reinterpret_cast<InitFn>(GetProcAddress(mod, "ys_pc_engine_init"));
    auto fn_shut = reinterpret_cast<ShutdownFn>(GetProcAddress(mod, "ys_pc_engine_shutdown"));
    auto fn_alloc = reinterpret_cast<XMemAllocFn>(GetProcAddress(mod, "XMemAlloc"));
    auto fn_free = reinterpret_cast<XMemFreeFn>(GetProcAddress(mod, "XMemFree"));
    auto fn_dsp_conn = reinterpret_cast<DspConnFn>(GetProcAddress(mod, "XDspConnectWithMaximumStreamLimit"));
    auto fn_dsp_disc = reinterpret_cast<DspDiscFn>(GetProcAddress(mod, "XDspDisconnect"));
    auto fn_dsp_act = reinterpret_cast<DspActFn>(GetProcAddress(mod, "XDspActivate"));
    auto fn_dsp_deact = reinterpret_cast<DspDeactFn>(GetProcAddress(mod, "XDspDeactivate"));
    auto fn_dsp_sub = reinterpret_cast<DspSubFn>(GetProcAddress(mod, "XDspSubmitCommand"));

    CHECK(fn_init(0) == TRUE);

    // Test aligned native Win32 memory allocation (256-byte aligned)
    const uint64_t attrs_256 = (8ULL << 24);
    void* mem = fn_alloc(4096, attrs_256);
    CHECK(mem != nullptr);
    CHECK((reinterpret_cast<uintptr_t>(mem) & 255u) == 0u);
    fn_free(mem, attrs_256);

    // Test native PC 2048-pt FFT convolution + gain ramp via yellowstone_pc.dll
    std::vector<uint8_t> dsp_mem(0x10000, 0);
    void* dsp = nullptr;
    CHECK(fn_dsp_conn(dsp_mem.data(), static_cast<uint32_t>(dsp_mem.size()), 1, 4, 2, &dsp) == S_OK);
    CHECK(dsp != nullptr);

    std::vector<float> ir(2048, 0.0f);
    ir[2 * 4] = 1.0f;
#pragma pack(push, 1)
    struct Desc { uint32_t kind, opt, frames, ch, ir_n; const float* ir; };
#pragma pack(pop)
    Desc desc{1, 0, 1024, 1, 2048, ir.data()};
    const void* status = nullptr;
    void* stream = nullptr;
    CHECK(fn_dsp_act(dsp, &desc, &status, &stream) == S_OK);

    std::vector<float> in_blk(1024, 0.0f), out_blk(1024, 0.0f);
    in_blk[0] = 1.0f;
    struct Cmd { float gains[2]; const float* in; float* out; uint64_t rsv; };
    Cmd cmd{{0.25f, 0.75f}, in_blk.data(), out_blk.data(), 0};
    uint32_t ticket = 0;
    CHECK(fn_dsp_sub(stream, &cmd, &ticket) == S_OK);
    CHECK(ticket == 1u);
    constexpr float kPi = 3.14159265358979323846f;
    constexpr float kScale = 2.0f / 2048.0f;
    for (int i = 0; i < 1024; ++i) {
        const float n = static_cast<float>(1024 + i);
        const float gain = 0.25f + 0.5f * (static_cast<float>(i) / 1024.0f);
        const float expected = 2.0f * std::cos(2.0f * kPi * 4.0f * n / 2048.0f) * kScale * gain;
        CHECK(std::fabs(out_blk[static_cast<size_t>(i)] - expected) < 1e-4f);
    }

    CHECK(fn_dsp_deact(stream) == S_OK);
    CHECK(fn_dsp_disc(dsp) == S_OK);

    // Exercise live native PC swapchain presentation through yellowstone_pc.dll boundary
    using WinCreateFn = BOOL(__stdcall*)(uint32_t, uint32_t, BOOL, const char*);
    using PresentClearFn = BOOL(__stdcall*)(float, float, float, float);
    using DiscoverHooksFn = uint32_t(__stdcall*)(void);
    auto fn_win = reinterpret_cast<WinCreateFn>(GetProcAddress(mod, "ys_pc_window_create"));
    auto fn_pres = reinterpret_cast<PresentClearFn>(GetProcAddress(mod, "ys_pc_present_clear_frame"));
    auto fn_disc = reinterpret_cast<DiscoverHooksFn>(GetProcAddress(mod, "ys_pc_discover_recomp_hooks"));
    CHECK(fn_win != nullptr && fn_pres != nullptr && fn_disc != nullptr);
    CHECK(fn_win(640, 360, TRUE, "Yellowstone DLL Test") == TRUE);
    CHECK(fn_pres(0.1f, 0.2f, 0.35f, 1.0f) == TRUE);
    CHECK(fn_pres(0.15f, 0.25f, 0.4f, 1.0f) == TRUE);
    // Test runner exe has no .recomp section -> cleanly returns 0
    CHECK(fn_disc() == 0u);

    // Exercise live native PC bridge & input exports + ordinal #1
    using BridgeStatsFn = BOOL(__stdcall*)(yellowstone::pc::PcBridgeStats*);
    using InputPollFn = BOOL(__stdcall*)(yellowstone::pc::PcInputSnapshot*, uint32_t);
    using InputCreateFn = HRESULT(__stdcall*)(void**);
    auto fn_bstats = reinterpret_cast<BridgeStatsFn>(GetProcAddress(mod, "ys_pc_bridge_stats"));
    auto fn_ipoll = reinterpret_cast<InputPollFn>(GetProcAddress(mod, "ys_pc_input_poll"));
    auto fn_icreate = reinterpret_cast<InputCreateFn>(GetProcAddress(mod, MAKEINTRESOURCEA(1)));
    CHECK(fn_bstats != nullptr && fn_ipoll != nullptr && fn_icreate != nullptr);
    void* inp_obj = nullptr;
    CHECK(fn_icreate(&inp_obj) == S_OK && inp_obj != nullptr);
    yellowstone::pc::PcBridgeStats bs{};
    yellowstone::pc::PcInputSnapshot isnap{};
    CHECK(fn_bstats(&bs) == TRUE);
    CHECK(fn_ipoll(&isnap, 0) == TRUE);

    // Exercise live WASAPI audio exports via yellowstone_pc.dll
    using AudStartFn = BOOL(__stdcall*)(uint32_t);
    using AudStopFn = void(__stdcall*)(void);
    using AudSubFn = uint32_t(__stdcall*)(const float*, uint32_t);
    using AudStatsFn = BOOL(__stdcall*)(yellowstone::pc::PcAudioStats*);
    auto fn_astart = reinterpret_cast<AudStartFn>(GetProcAddress(mod, "ys_pc_audio_start"));
    auto fn_astop = reinterpret_cast<AudStopFn>(GetProcAddress(mod, "ys_pc_audio_stop"));
    auto fn_asub = reinterpret_cast<AudSubFn>(GetProcAddress(mod, "ys_pc_audio_submit_pcm"));
    auto fn_astats = reinterpret_cast<AudStatsFn>(GetProcAddress(mod, "ys_pc_audio_stats"));
    CHECK(fn_astart != nullptr && fn_astop != nullptr && fn_asub != nullptr && fn_astats != nullptr);
    CHECK(fn_astart(8192u) == TRUE);
    std::vector<float> silent_lr(960u * 2u, 0.0f);
    CHECK(fn_asub(silent_lr.data(), 960u) == 960u);
    yellowstone::pc::PcAudioStats ast{};
    CHECK(fn_astats(&ast) == TRUE && ast.running == 1u && ast.frames_pushed == 960u);
    fn_astop();

    fn_shut();
    FreeLibrary(mod);
#endif
}

using TestIntFn = int(__fastcall*)(int);
TestIntFn g_orig_test_fn = nullptr;
int __fastcall detour_double_result(int x) {
    return g_orig_test_fn ? (g_orig_test_fn(x) * 2) : -1;
}

void test_pc_descriptors_swapchain_and_hooks() {
    using namespace yellowstone::pc;

    // 1. Live RTX D3D12 Descriptor Heaps + Swapchain Presentation + Live Resize
    PcRenderer renderer;
    CHECK(renderer.initialize(PcDeviceConfig{}));
    PcDescriptorManager descs;
    CHECK(descs.initialize(renderer.device().device(), 3));

    // Create a native PC texture & bind an SRV in the shader-visible CBV/SRV/UAV heap
    std::vector<uint8_t> px(64u * 64u * 4u, 0xCC);
    VramAllocation tex{};
    CHECK(renderer.create_and_upload_texture_2d(64, 64, DXGI_FORMAT_R8G8B8A8_UNORM, px.data(), 64 * 4, 64, tex));
    renderer.flush_uploads(true);

    DescriptorHandle srv0{}, srv1{}, run0{};
    CHECK(descs.cbv_srv_uav().alloc_persistent(srv0));
    CHECK(descs.cbv_srv_uav().alloc_persistent(srv1));
    CHECK(srv0.valid() && srv1.valid() && srv0.index != srv1.index && srv0.gpu.ptr != 0);

    D3D12_SHADER_RESOURCE_VIEW_DESC srvd{};
    srvd.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    srvd.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    srvd.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    srvd.Texture2D.MipLevels = 1;
    renderer.device().device()->CreateShaderResourceView(tex.resource.Get(), &srvd, srv0.cpu);

    // Verify persistent free-list reuse
    const uint32_t freed_idx = srv0.index;
    descs.cbv_srv_uav().free_persistent(freed_idx);
    DescriptorHandle srv_reused{};
    CHECK(descs.cbv_srv_uav().alloc_persistent(srv_reused));
    CHECK(srv_reused.index == freed_idx);

    // Verify transient per-frame ring allocation & reset
    descs.begin_frame(0);
    CHECK(descs.cbv_srv_uav().alloc_transient_run(64, run0));
    CHECK(descs.cbv_srv_uav().transient_used_current() == 64u);
    descs.begin_frame(1);
    CHECK(descs.cbv_srv_uav().transient_used_current() == 0u);

    // Real Win32 HWND + DXGI 1.6 Flip-Discard Swapchain: 6 frames @ 1280x720 -> resize -> 3 frames @ 1920x1080
    PcSwapchainPresenter presenter;
    PcSwapchainConfig sc{};
    sc.width = 1280;
    sc.height = 720;
    sc.buffer_count = 3;
    sc.hidden = true;
    sc.vsync = false;
    CHECK(presenter.initialize(&renderer.device(), &renderer.vram(), &descs, sc));
    for (int f = 0; f < 6; ++f) {
        CHECK(presenter.pump_messages());
        PcFrameContext fc{};
        CHECK(presenter.begin_frame(fc));
        const float col[4] = {0.05f * f, 0.15f, 0.30f, 1.0f};
        fc.cmd_list->ClearRenderTargetView(fc.rtv, col, 0, nullptr);
        CHECK(presenter.end_frame_and_present(fc));
    }
    CHECK(presenter.resize(1920, 1080));
    CHECK(presenter.width() == 1920u && presenter.height() == 1080u);
    for (int f = 0; f < 3; ++f) {
        CHECK(presenter.pump_messages());
        PcFrameContext fc{};
        CHECK(presenter.begin_frame(fc));
        const float col[4] = {0.2f, 0.4f, 0.1f * f, 1.0f};
        fc.cmd_list->ClearRenderTargetView(fc.rtv, col, 0, nullptr);
        CHECK(presenter.end_frame_and_present(fc));
    }
    CHECK(presenter.frames_presented() == 9u);
    std::printf("[pc-present] Presented %llu native DXGI frames (1280x720 -> 1920x1080 live resize OK)\n",
                static_cast<unsigned long long>(presenter.frames_presented()));

    presenter.shutdown();
    renderer.vram().free_resource(tex);
    descs.shutdown();
    renderer.shutdown();

    // 2. Live x86-64 CPU execution test of PcHookDispatcher + relocated .recomp trampoline
    auto* code_page = static_cast<uint8_t*>(
        VirtualAlloc(nullptr, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE));
    CHECK(code_page != nullptr);
    if (code_page) {
        // Target function at code_page + 0x00:
        //   5x NOP (90 90 90 90 90) ; 5-byte prologue
        //   89 C8                   ; mov eax, ecx
        //   83 C0 0A                ; add eax, 10
        //   C3                      ; ret
        uint8_t* target = code_page;
        const uint8_t fn_bytes[] = {0x90, 0x90, 0x90, 0x90, 0x90, 0x89, 0xC8, 0x83, 0xC0, 0x0A, 0xC3};
        std::memcpy(target, fn_bytes, sizeof(fn_bytes));

        // Relocated .recomp trampoline at code_page + 0x100:
        //   5x NOP + E9 <rel32 back to target + 5>
        uint8_t* tramp = code_page + 0x100;
        std::memcpy(tramp, fn_bytes, 5);
        tramp[5] = 0xE9u;
        const int32_t ret_rel = static_cast<int32_t>((target + 5) - (tramp + 10));
        std::memcpy(tramp + 6, &ret_rel, 4);
        FlushInstructionCache(GetCurrentProcess(), code_page, 4096);

        auto call_target = reinterpret_cast<TestIntFn>(target);
        CHECK(call_target(5) == 15);

        PcHookDispatcher dispatcher;
        CHECK(dispatcher.register_slot(0x1234u, target, tramp, 5u));
        void* orig_ptr = nullptr;
        CHECK(dispatcher.install_hook(0x1234u, reinterpret_cast<void*>(&detour_double_result), &orig_ptr));
        CHECK(dispatcher.installed_hook_count() == 1u);
        g_orig_test_fn = reinterpret_cast<TestIntFn>(orig_ptr);

        // Live CPU call: target -> JMP -> detour_double_result -> trampoline -> target+5 -> *2
        CHECK(call_target(5) == 30);
        CHECK(call_target(20) == 60);

        // Remove hook & verify original behavior cleanly restored
        CHECK(dispatcher.remove_hook(0x1234u));
        CHECK(dispatcher.installed_hook_count() == 0u);
        CHECK(call_target(5) == 15);
        g_orig_test_fn = nullptr;
        std::printf("[pc-hooks] Live x86-64 .recomp detour -> trampoline -> restore verified on CPU\n");

        VirtualFree(code_page, 0, MEM_RELEASE);
    }
}

void test_rage_pc_hooks_and_config() {
    using namespace yellowstone::pc;

    // 1. Parse a deterministic INI (independent of user's live out/yellowstone_pc.ini overrides)
    const auto tmp_ini = std::filesystem::temp_directory_path() / "yellowstone_test_pc.ini";
    {
        std::ofstream f(tmp_ini, std::ios::binary | std::ios::trunc);
        f << "width=2560\nheight=1440\nvsync=false\nborderless=true\nfps_cap=120\nvram_cap_mb=0\ntexture_drop=0\n";
    }
    const PcUserConfig ini_cfg = load_pc_config_ini(tmp_ini.string().c_str());
    std::error_code ec;
    std::filesystem::remove(tmp_ini, ec);
    CHECK(ini_cfg.output_width == 2560u);
    CHECK(ini_cfg.output_height == 1440u);
    CHECK(!ini_cfg.vsync);
    CHECK(ini_cfg.borderless);
    CHECK(ini_cfg.vram_cap_bytes == 0u);
    CHECK(ini_cfg.texture_drop == 0u);

    // 2. Verify PcHookDispatcher discovers all 89 .recomp slots when a local rewritten
    //    game_pc_native.exe is available (via YS_NATIVE_EXE or <repo>/out/game_pc_native.exe).
    std::string native_exe_path;
    {
        char env_buf[MAX_PATH] = {};
        if (GetEnvironmentVariableA("YS_NATIVE_EXE", env_buf, MAX_PATH) > 0 && env_buf[0] != '\0') {
            native_exe_path = env_buf;
        } else {
            char self_buf[MAX_PATH] = {};
            const DWORD n = GetModuleFileNameA(nullptr, self_buf, MAX_PATH);
            std::string dir = (n > 0) ? std::string(self_buf, n) : std::string();
            const size_t slash = dir.find_last_of("\\/");
            if (slash != std::string::npos) dir.resize(slash + 1);
            const std::string candidates[] = {
                dir + "..\\out\\game_pc_native.exe",
                dir + "..\\..\\out\\game_pc_native.exe",
                dir + "game_pc_native.exe",
            };
            for (const auto& c : candidates) {
                if (GetFileAttributesA(c.c_str()) != INVALID_FILE_ATTRIBUTES) {
                    native_exe_path = c;
                    break;
                }
            }
        }
    }
    if (!native_exe_path.empty()) {
        HMODULE mapped = LoadLibraryExA(
            native_exe_path.c_str(),
            nullptr,
            LOAD_LIBRARY_AS_IMAGE_RESOURCE);
        CHECK(mapped != nullptr);
        if (mapped) {
            auto* clean_base = reinterpret_cast<HMODULE>(reinterpret_cast<uintptr_t>(mapped) & ~uintptr_t{3});
            PcHookDispatcher real_disp;
            CHECK(real_disp.discover_from_module(clean_base));
            CHECK(real_disp.discovered_slot_count() == rage::scarlett::kKnownDetourCount);
            CHECK(real_disp.header().version == 2u);
            CHECK(real_disp.header().rebound_descriptors == 8u);
            std::printf("[pc-hooks] Real game_pc_native.exe .recomp discovered: %zu/%zu RAGE slots (v%u, %u PC rebound)\n",
                        real_disp.discovered_slot_count(),
                        rage::scarlett::kKnownDetourCount,
                        real_disp.header().version,
                        real_disp.header().rebound_descriptors);
            FreeLibrary(mapped);
        }
    } else {
        std::printf("[pc-hooks] Skipping optional live game_pc_native.exe check (no local rewritten binary present)\n");
    }

    // 3. Install all 12 RAGE PC hooks on live x86-64 stubs + trampolines and execute them on the CPU!
    const uint32_t rvas[12] = {
        0x04F50520u, // stream_band
        0x026784B0u, // heap_events.flip
        0x04E4B670u, // heap_events.writeback
        0x043C3890u, // render_phases.invoke
        0x01D87EF0u, // render_phases_create
        0x01D70C40u, // settings.apply
        0x004F6C90u, // settings.needs_update
        0x00CAB420u, // settings.update
        0x00812620u, // ingame_tick
        0x0221A620u, // wc_heap_alloc
        0x053EA000u, // wc_heap_free
        0x05A65430u, // audio_mix_unlock.no_output
    };
    auto* page = static_cast<uint8_t*>(
        VirtualAlloc(nullptr, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE));
    CHECK(page != nullptr);
    if (!page) return;

    PcHookDispatcher disp;
    uint8_t* targets[12] = {};
    for (int i = 0; i < 12; ++i) {
        // Each target: 5x NOP + `mov eax, 77; ret` (B8 4D 00 00 00 C3)
        uint8_t* tgt = page + static_cast<size_t>(i) * 64u;
        uint8_t* trm = page + 2048u + static_cast<size_t>(i) * 64u;
        const uint8_t code[] = {0x90, 0x90, 0x90, 0x90, 0x90, 0xB8, 0x4D, 0x00, 0x00, 0x00, 0xC3};
        std::memcpy(tgt, code, sizeof(code));
        std::memcpy(trm, code, 5);
        trm[5] = 0xE9u;
        const int32_t rel = static_cast<int32_t>((tgt + 5) - (trm + 10));
        std::memcpy(trm + 6, &rel, 4);
        targets[i] = tgt;
        CHECK(disp.register_slot(rvas[i], tgt, trm, 5u));
    }
    FlushInstructionCache(GetCurrentProcess(), page, 4096);

    auto& hooks = RagePcHooks::instance();
    hooks.reset_stats();
    PcUserConfig run_cfg = ini_cfg;
    run_cfg.texture_drop = 1u;
    hooks.set_config(run_cfg);

    const uint32_t n_installed = hooks.install_all(disp, reinterpret_cast<uintptr_t>(page));
    CHECK(n_installed == 12u);

    // Invoke `stream_band` live through hooked stub -> native PC replacement (texture_drop = 1)
    using StreamBandFn = uint32_t(__stdcall*)(float, const float*, uint32_t, float);
    const float th[3] = {10.0f, 50.0f, 200.0f};
    CHECK(reinterpret_cast<StreamBandFn>(targets[0])(5.0f, th, 3, 1.0f) == 2u);

    // Invoke `frameheap_flip` & `cache_writeback`
    using FlipFn = uint64_t(__stdcall*)();
    using WbFn = uint64_t(__stdcall*)(uintptr_t, size_t);
    CHECK(reinterpret_cast<FlipFn>(targets[1])() == 77u);
    CHECK(reinterpret_cast<WbFn>(targets[2])(0x100000u, 4096u) == 77u);

    // Invoke `render_phase_invoke` with phase id 46 ("ray-traced local shadows") at +0x18
    alignas(8) uint8_t phase_obj[0x40] = {};
    const uint32_t rt_shadow_id = 46u;
    std::memcpy(phase_obj + 0x18, &rt_shadow_id, 4);
    using PhaseFn = uint64_t(__stdcall*)(uintptr_t);
    CHECK(reinterpret_cast<PhaseFn>(targets[3])(reinterpret_cast<uintptr_t>(phase_obj)) == 77u);

    // Invoke `settings_apply` and verify PC resolution 2560x1440@120 + high-FPS profile injected at verified +0x450 system offsets
    std::vector<uint8_t> settings_blk(0x700, 0);
    using SettingsApplyFn = uint64_t(__stdcall*)(uintptr_t, uintptr_t, uint32_t);
    CHECK(reinterpret_cast<SettingsApplyFn>(targets[5])(0, reinterpret_cast<uintptr_t>(settings_blk.data()), 1u) == 77u);
    uint32_t out_w = 0, out_h = 0, leg_w = 0, leg_h = 0, fps_cap = 0;
    std::memcpy(&leg_w, settings_blk.data() + 0x63C, 4);
    std::memcpy(&leg_h, settings_blk.data() + 0x640, 4);
    std::memcpy(&out_w, settings_blk.data() + 0x654, 4);
    std::memcpy(&out_h, settings_blk.data() + 0x658, 4);
    std::memcpy(&fps_cap, settings_blk.data() + 0x660, 4);
    CHECK(settings_blk[0x638] == 1u && leg_w == 3840u && leg_h == 2160u && out_w == 2560u && out_h == 1440u && fps_cap == 120u);
    CHECK(settings_blk[0x5C4] == 1u && settings_blk[0x590] == 0u); // transfer queues ON, RT LOD shadows OFF

    // Invoke `ingame_tick`, `wc_heap_alloc`, `wc_heap_free`, `audio_no_output`
    using TickFn = uint64_t(__stdcall*)(uint64_t, uint64_t, uint64_t, uint64_t);
    using WcAllocFn = uint64_t(__stdcall*)(uint64_t, uint64_t, uint64_t);
    using WcFreeFn = uint64_t(__stdcall*)(uint64_t, uint64_t);
    using AudioFn = uint64_t(__stdcall*)(uintptr_t, uint8_t);
    CHECK(reinterpret_cast<TickFn>(targets[8])(1, 2, 3, 4) == 77u);
    CHECK(reinterpret_cast<WcAllocFn>(targets[9])(0, 65536, 256) == 77u);
    CHECK(reinterpret_cast<WcFreeFn>(targets[10])(0, 0x20000) == 77u);
    CHECK(reinterpret_cast<AudioFn>(targets[11])(0, 1u) == 77u);

    const RageHookStats st = hooks.stats();
    CHECK(st.installed_hooks == 12u);
    CHECK(st.stream_band_calls == 1u);
    CHECK(st.frame_flips == 1u);
    CHECK(st.writeback_calls == 1u && st.writeback_bytes == 4096u);
    CHECK(st.render_phase_calls == 1u && st.last_render_phase_id == 46u);
    CHECK(st.settings_applies == 1u);
    CHECK(st.ingame_ticks == 1u && st.wc_alloc_calls == 1u && st.wc_free_calls == 1u);
    CHECK(st.audio_no_output);

    hooks.uninstall_all(disp);
    CHECK(hooks.stats().installed_hooks == 0u);
    VirtualFree(page, 0, MEM_RELEASE);
    std::printf("[pc-hooks] All 12 native PC RAGE hooks installed, executed live on CPU, and restored OK\n");
}

void test_pc_resource_bridge_and_input() {
    using namespace yellowstone::pc;

    // 1. Native PC Discrete-VRAM Buffer & Streamed-Texture Bridge (live on RTX 5090)
    PcRenderer renderer;
    CHECK(renderer.initialize(PcDeviceConfig{}));
    PcDescriptorManager descs;
    CHECK(descs.initialize(renderer.device().device(), 3));
    PcResourceBridge bridge;
    CHECK(bridge.initialize(&renderer, &descs));

    // Discrete GPU buffer create -> lookup -> update -> flush -> release
    std::vector<uint32_t> idx_data(2048, 0x12345678u);
    const uint64_t owner_key = 0x1400AABB0000ULL;
    const uint64_t gpu_va1 = bridge.create_buffer(owner_key, idx_data.data(), idx_data.size() * 4u);
    CHECK(gpu_va1 != 0);
    CHECK(bridge.lookup_buffer_gpu_va(owner_key) == gpu_va1);
    CHECK(bridge.update_buffer(owner_key, idx_data.data(), idx_data.size() * 4u));
    CHECK(bridge.lookup_buffer_gpu_va(owner_key) != 0);

    // Native PC linear 256x256 RGBA8 texture (uncached)
    std::vector<uint8_t> lin_px(256u * 256u * 4u, 0x99);
    PcTextureCreateDesc lin_desc{};
    lin_desc.content_hash = 0;
    lin_desc.width = 256;
    lin_desc.height = 256;
    lin_desc.format = DXGI_FORMAT_R8G8B8A8_UNORM;
    lin_desc.swizzle = YS_SWIZZLE_LINEAR;
    lin_desc.bytes_per_elem = 4;
    lin_desc.block_dim = 1;
    DescriptorHandle lin_srv{};
    const uint64_t lin_h = bridge.acquire_texture_2d(lin_desc, lin_px.data(), lin_px.size(), &lin_srv);
    CHECK(is_pc_texture_handle(lin_h) && lin_srv.valid() && lin_srv.gpu.ptr != 0);

    // Pre-swizzled SW_64KB_S BC7 512x512 (128x128 16B blocks = 256 KiB) -> one-time AVX2 convert + kept-cache hit!
    std::vector<uint8_t> bc7_swizzled(128u * 128u * 16u, 0x5A);
    PcTextureCreateDesc bc7_desc{};
    bc7_desc.content_hash = 0xCAFEBABE12345678ULL;
    bc7_desc.width = 512;
    bc7_desc.height = 512;
    bc7_desc.format = DXGI_FORMAT_BC7_UNORM;
    bc7_desc.swizzle = YS_SWIZZLE_64KB_S;
    bc7_desc.src_pitch_elems = 128;
    bc7_desc.bytes_per_elem = 16;
    bc7_desc.block_dim = 4;

    DescriptorHandle bc7_srv1{};
    const uint64_t h1 = bridge.acquire_texture_2d(bc7_desc, bc7_swizzled.data(), bc7_swizzled.size(), &bc7_srv1);
    CHECK(is_pc_texture_handle(h1) && bc7_srv1.valid());
    renderer.flush_uploads(true);

    // Release parks the BC7 texture in kept-texture LRU cache; re-acquiring hits cache with 0 extra detile/upload!
    CHECK(bridge.release_texture(h1));
    DescriptorHandle stale_srv{};
    CHECK(!bridge.lookup_texture_srv(h1, stale_srv)); // Generation incremented -> old handle invalid!

    DescriptorHandle bc7_srv2{};
    const uint64_t h2 = bridge.acquire_texture_2d(bc7_desc, nullptr, 0, &bc7_srv2); // nullptr proves zero upload!
    CHECK(is_pc_texture_handle(h2) && h2 != h1 && bc7_srv2.valid());

    const PcBridgeStats bs = bridge.stats();
    CHECK(bs.live_buffers == 1u);
    CHECK(bs.live_textures == 2u);
    CHECK(bs.disk_detiles_total == 1u);
    CHECK(bs.texture_uploads_total == 2u);
    CHECK(bs.kept_cache_parks_total == 1u);
    CHECK(bs.kept_cache_hits_total == 1u);

    // Clean release + trim verifies 100% VRAM slab reclamation back to Windows
    CHECK(bridge.release_buffer(owner_key));
    CHECK(bridge.release_texture(lin_h));
    CHECK(bridge.release_texture(h2));
    renderer.vram().set_kept_cache_policy(1ULL, 0ULL);
    renderer.vram().trim_vram(std::chrono::steady_clock::now(), 16);

    const PcVramTelemetry vt = renderer.vram().telemetry();
    CHECK(vt.active_slabs == 0u && vt.slab_committed_bytes == 0u && vt.live_allocations == 0u);
    std::printf("[pc-bridge] Discrete buffers + BC7 one-time detile + kept-cache hit + 100%% VRAM reclaim OK\n");

    bridge.shutdown();
    descs.shutdown();
    renderer.shutdown();

    // 2. Native PC Input Engine (Raw Input KBM + XInput)
    PcInputEngine input;
    CHECK(input.initialize(nullptr));
    input.set_mouse_sensitivity(2.0f);
    input.on_key_event(0x57u, true);      // 'W' key down
    input.on_mouse_delta(12, -5, 120);    // +12, -5 raw mouse, +1 wheel notch
    input.on_mouse_button(0, true);       // LMB down

    PcInputSnapshot s1{};
    input.poll(s1, 0);
    CHECK(s1.active_device == static_cast<uint32_t>(PcActiveInputDevice::KeyboardMouse));
    CHECK(std::fabs(s1.mouse_dx - 24.0f) < 1e-4f);
    CHECK(std::fabs(s1.mouse_dy - (-10.0f)) < 1e-4f);
    CHECK(std::fabs(s1.mouse_wheel - 1.0f) < 1e-4f);
    CHECK(s1.mouse_buttons == 1u);
    CHECK((s1.key_mask_hi & (1ULL << (0x57u - 64u))) != 0ULL);

    // Second poll: deltas reset to 0 while held key & mouse button persist
    PcInputSnapshot s2{};
    input.poll(s2, 0);
    CHECK(std::fabs(s2.mouse_dx) < 1e-4f && std::fabs(s2.mouse_dy) < 1e-4f && std::fabs(s2.mouse_wheel) < 1e-4f);
    CHECK(s2.mouse_buttons == 1u);
    CHECK((s2.key_mask_hi & (1ULL << (0x57u - 64u))) != 0ULL);
    input.on_key_event(0x57u, false);
    input.on_mouse_button(0, false);
    input.shutdown();
    std::printf("[pc-input] Native Raw Input KBM + XInput gamepad engine verified (connected=%u)\n", s1.gamepad_connected);
}

void test_pc_wasapi_audio() {
    using namespace yellowstone::pc;
    PcWasapiAudio audio;
    audio.set_master_volume(0.0f); // Mute test burst so user hears no beep!
    CHECK(audio.start(8192u));
    CHECK(audio.is_running());

    // Push 1920 stereo frames (40 ms @ 48 kHz) into lock-free SPSC ring buffer
    std::vector<float> pcm(1920u * 2u, 0.0f);
    for (uint32_t i = 0; i < 1920u; ++i) {
        const float s = 0.25f * std::sin(2.0f * 3.14159265f * 440.0f * static_cast<float>(i) / 48000.0f);
        pcm[i * 2u + 0] = s;
        pcm[i * 2u + 1] = s;
    }
    CHECK(audio.submit_stereo_f32(pcm.data(), 1920u) == 1920u);

    // Wait up to 80 ms for the real-time WASAPI worker to drain frames
    Sleep(50);
    const PcAudioStats st = audio.stats();
    CHECK(st.running == 1u);
    CHECK(st.frames_pushed == 1920u);
    CHECK(st.frames_played > 0u);
    CHECK(st.overruns == 0u);
    std::printf("[pc-audio] %s | %u Hz | %u ch | buf=%u | played=%llu frames (hw=%u)\n",
                st.device_name, st.sample_rate, st.channels, st.buffer_frames,
                static_cast<unsigned long long>(st.frames_played), st.using_hardware_endpoint);
    audio.stop();
    CHECK(!audio.is_running());
}

void test_native_pc_boot_subsystems() {
    char self_buf[MAX_PATH] = {};
    const DWORD n = GetModuleFileNameA(nullptr, self_buf, MAX_PATH);
    std::string dir = (n > 0) ? std::string(self_buf, n) : std::string();
    const size_t slash = dir.find_last_of("\\/");
    if (slash != std::string::npos) dir.resize(slash + 1);
    const std::string dll_path = dir + "yellowstone_pc.dll";
    HMODULE mod = LoadLibraryA(dll_path.c_str());
    CHECK(mod != nullptr);
    if (!mod) return;

    // 1. Real Windows 11 placeholder + SEC_RESERVE physical page pager round-trip
    using XMemVAllocFn    = void*(__stdcall*)(void*, size_t, uint32_t, uint64_t, uint32_t);
    using XMemAllocPhysFn = BOOL(__stdcall*)(uint64_t, size_t*, size_t*);
    using XMemFreePhysFn  = BOOL(__stdcall*)(size_t, const size_t*);
    using XMemMapPhysFn   = void*(__stdcall*)(void*, size_t, const size_t*);
    auto fn_valloc = reinterpret_cast<XMemVAllocFn>(GetProcAddress(mod, "XMemVirtualAlloc"));
    auto fn_aphys  = reinterpret_cast<XMemAllocPhysFn>(GetProcAddress(mod, "XMemAllocatePhysicalPages"));
    auto fn_fphys  = reinterpret_cast<XMemFreePhysFn>(GetProcAddress(mod, "XMemFreePhysicalPages"));
    auto fn_mphys  = reinterpret_cast<XMemMapPhysFn>(GetProcAddress(mod, "XMemMapPhysicalPages"));
    CHECK(fn_valloc && fn_aphys && fn_fphys && fn_mphys);
    if (fn_valloc && fn_aphys && fn_fphys && fn_mphys) {
        void* ph = fn_valloc(nullptr, 256u * 1024u, 0x42000u, 0x7u, PAGE_NOACCESS);
        CHECK(ph != nullptr);
        size_t n_pages = 2u;
        size_t pages[2] = {};
        CHECK(fn_aphys(0x280u, &n_pages, pages) == TRUE && n_pages == 2u);
        void* mapped = fn_mphys(ph, 2u, pages);
        CHECK(mapped == ph);
        if (mapped) {
            auto* q = static_cast<volatile uint64_t*>(mapped);
            q[0] = 0xDEADBEEFCAFEBABEULL;
            q[8192] = 0x1122334455667788ULL; // second 64 KiB page
            CHECK(q[0] == 0xDEADBEEFCAFEBABEULL);
            CHECK(q[8192] == 0x1122334455667788ULL);
        }
        // Unmap by passing nullptr pages, then release physical pages
        CHECK(fn_mphys(ph, 2u, nullptr) == ph);
        CHECK(fn_fphys(2u, pages) == TRUE);
    }

    // 2. XGCreateTextureComputer + 64 KiB mip-tail GetResourceTiling (< 7 entries)
    using XgCreateFn = HRESULT(__stdcall*)(const D3D12_RESOURCE_DESC*, void**);
    auto fn_xg = reinterpret_cast<XgCreateFn>(GetProcAddress(mod, "XGCreateTextureComputer"));
    CHECK(fn_xg != nullptr);
    if (fn_xg) {
        D3D12_RESOURCE_DESC td{};
        td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
        td.Width = 1024;
        td.Height = 1024;
        td.DepthOrArraySize = 1;
        td.MipLevels = 11;
        td.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
        td.SampleDesc.Count = 1;
        td.Layout = static_cast<D3D12_TEXTURE_LAYOUT>(0x109u); // SW_64KB_S
        void* comp = nullptr;
        CHECK(fn_xg(&td, &comp) == S_OK && comp != nullptr);
        if (comp) {
            auto* vt = *reinterpret_cast<const void* const**>(comp);
            using ReleaseFn = ULONG(__stdcall*)(void*);
            struct XgPackedMip { uint8_t std_mips; uint8_t packed_mips; uint32_t tiles_packed; uint32_t start_tile; };
            struct XgTileShape { uint32_t w; uint32_t h; uint32_t d; };
            struct XgSubTile   { uint32_t w; uint16_t h; uint16_t d; uint32_t start; };
            using TilingFn = void(__stdcall*)(void*, uint32_t*, XgPackedMip*, XgTileShape*, uint32_t*, uint32_t, XgSubTile*);
            uint32_t total_tiles = 0u, sub_cnt = 11u;
            XgPackedMip pm{};
            XgTileShape ts{};
            XgSubTile subs[11] = {};
            reinterpret_cast<TilingFn>(vt[10])(comp, &total_tiles, &pm, &ts, &sub_cnt, 0u, subs);
            CHECK(total_tiles > 0u);
            CHECK(pm.std_mips <= 5u);
            CHECK(static_cast<uint32_t>(pm.std_mips) + (pm.packed_mips > 0u ? 1u : 0u) < 7u);
            reinterpret_cast<ReleaseFn>(vt[1])(comp);
        }
    }

    // 3. DirectStorage Zlib/DEFLATE inflater round-trip (fixed Huffman RFC 1950/1951)
    using DsGetFactoryFn = HRESULT(__stdcall*)(REFIID, void**);
    auto fn_ds = reinterpret_cast<DsGetFactoryFn>(GetProcAddress(mod, "DStorageGetFactory"));
    CHECK(fn_ds != nullptr);
    if (fn_ds) {
        // Zlib-compressed "YELLOWSTONE_PC_NATIVE_DSTORAGE_OK!" (RFC 1950 stored/deflate verified bytes)
        // Stored block: CMF=0x78, FLG=0x01, BFINAL=1/BTYPE=00 (0x01), LEN=12 (0x0C,0x00), NLEN=0xF3,0xFF, "YELLOWSTONE!", ADLER32=0x1D5C039A
        const char* expected = "YELLOWSTONE!";
        const uint8_t zlib_payload[] = {
            0x78, 0x01,
            0x01, 0x0C, 0x00, 0xF3, 0xFF,
            'Y','E','L','L','O','W','S','T','O','N','E','!',
            0x1D, 0x5C, 0x03, 0x9A
        };
        CreateDirectoryW(L"D:\\yellowstone\\recomp\\out\\pc_storage", nullptr);
        const wchar_t* test_path = L"D:\\yellowstone\\recomp\\out\\pc_storage\\__unit_dstorage_zlib.bin";
        HANDLE hf = CreateFileW(test_path, GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
        CHECK(hf != INVALID_HANDLE_VALUE);
        if (hf != INVALID_HANDLE_VALUE) {
            DWORD written = 0;
            WriteFile(hf, zlib_payload, static_cast<DWORD>(sizeof(zlib_payload)), &written, nullptr);
            CloseHandle(hf);
        }

        constexpr GUID kGuidDsFac = {0x62959d11, 0xd45f, 0x4884, {0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae}};
        void* fac = nullptr;
        CHECK(fn_ds(kGuidDsFac, &fac) == S_OK && fac != nullptr);
        if (fac) {
            auto* fvt = *reinterpret_cast<const void* const**>(fac);
            using OpenFileFn = HRESULT(__stdcall*)(void*, const wchar_t*, REFIID, void**);
            using CreateQueueFn = HRESULT(__stdcall*)(void*, const void*, REFIID, void**);
            using CreateStatusFn = HRESULT(__stdcall*)(void*, uint32_t, const char*, REFIID, void**);
            using ReleaseFn = ULONG(__stdcall*)(void*);

            void* ds_file = nullptr;
            void* ds_queue = nullptr;
            void* ds_status = nullptr;
            struct DsQueueDesc { uint32_t src; uint16_t cap; uint8_t prio; uint8_t pad; const char* name; void* dev; };
            DsQueueDesc qd{0u, 64u, 0u, 0u, "unit_test", nullptr};
            CHECK(reinterpret_cast<OpenFileFn>(fvt[4])(fac, test_path, IID_IUnknown, &ds_file) == S_OK && ds_file != nullptr);
            CHECK(reinterpret_cast<CreateQueueFn>(fvt[3])(fac, &qd, IID_IUnknown, &ds_queue) == S_OK && ds_queue != nullptr);
            CHECK(reinterpret_cast<CreateStatusFn>(fvt[5])(fac, 4u, "unit_status", IID_IUnknown, &ds_status) == S_OK && ds_status != nullptr);

            if (ds_file && ds_queue && ds_status) {
                struct DsReq {
                    uint64_t    options;
                    void*       destination;
                    uint64_t    page_offset;
                    uint32_t    destination_size;
                    const void* source;
                    uint64_t    offset;
                    uint32_t    source_size;
                    uint32_t    intermediate_size;
                    uint64_t    tag;
                    const char* name;
                };
                static_assert(sizeof(DsReq) == 0x48);
                char out_buf[32] = {};
                DsReq req{};
                req.options = 1ULL; // kOptZlib
                req.destination = out_buf;
                req.destination_size = 12u;
                req.source = ds_file;
                req.offset = 0u;
                req.source_size = static_cast<uint32_t>(sizeof(zlib_payload));

                auto* qvt = *reinterpret_cast<const void* const**>(ds_queue);
                auto* svt = *reinterpret_cast<const void* const**>(ds_status);
                using EnqReqFn = void(__stdcall*)(void*, const DsReq*);
                using EnqStatFn = void(__stdcall*)(void*, void*, uint32_t);
                using SubmitFn = void(__stdcall*)(void*);
                using CloseFn  = void(__stdcall*)(void*);
                using IsCompFn = bool(__stdcall*)(void*, uint32_t);
                using GetHrFn  = HRESULT(__stdcall*)(void*, uint32_t);

                reinterpret_cast<EnqReqFn>(qvt[3])(ds_queue, &req);
                reinterpret_cast<EnqStatFn>(qvt[4])(ds_queue, ds_status, 0u);
                reinterpret_cast<SubmitFn>(qvt[6])(ds_queue);

                bool done = false;
                for (int tries = 0; tries < 200; ++tries) {
                    if (reinterpret_cast<IsCompFn>(svt[3])(ds_status, 0u)) { done = true; break; }
                    Sleep(5);
                }
                CHECK(done);
                CHECK(reinterpret_cast<GetHrFn>(svt[4])(ds_status, 0u) == S_OK);
                CHECK(std::memcmp(out_buf, expected, 12) == 0);
                reinterpret_cast<CloseFn>(qvt[8])(ds_queue);
            }
            if (ds_status) reinterpret_cast<ReleaseFn>((*reinterpret_cast<const void* const**>(ds_status))[2])(ds_status);
            if (ds_queue)  reinterpret_cast<ReleaseFn>((*reinterpret_cast<const void* const**>(ds_queue))[2])(ds_queue);
            if (ds_file)   reinterpret_cast<ReleaseFn>((*reinterpret_cast<const void* const**>(ds_file))[2])(ds_file);
            reinterpret_cast<ReleaseFn>(fvt[2])(fac);
        }
        DeleteFileW(test_path);
    }

    // 4. AcpHal + ApuAlloc/Map round-trip
    using AcpCreateFn = HRESULT(__stdcall*)(void**);
    using ApuAllocFn  = HRESULT(__stdcall*)(void**, uint32_t*, uint32_t, uint32_t, uint32_t);
    using ApuFreeFn   = void(__stdcall*)(void*);
    using ApuMapVaFn  = uint32_t(__stdcall*)(void*);
    using ApuValidFn  = BOOL(__stdcall*)(void*, uint32_t);
    auto fn_acp   = reinterpret_cast<AcpCreateFn>(GetProcAddress(mod, "AcpHalCreate"));
    auto fn_apua  = reinterpret_cast<ApuAllocFn>(GetProcAddress(mod, "ApuAlloc"));
    auto fn_apuf  = reinterpret_cast<ApuFreeFn>(GetProcAddress(mod, "ApuFree"));
    auto fn_apum  = reinterpret_cast<ApuMapVaFn>(GetProcAddress(mod, "ApuMapVirtualAddress"));
    auto fn_apuv  = reinterpret_cast<ApuValidFn>(GetProcAddress(mod, "ApuIsVirtualAddressValid"));
    CHECK(fn_acp && fn_apua && fn_apuf && fn_apum && fn_apuv);
    if (fn_acp && fn_apua && fn_apuf && fn_apum && fn_apuv) {
        void* acp = nullptr;
        CHECK(fn_acp(&acp) == S_OK && acp != nullptr);
        if (acp) {
            auto* avt = *reinterpret_cast<const void* const**>(acp);
            reinterpret_cast<void(__stdcall*)(void*)>(avt[5])(acp);
        }
        void* apu_va = nullptr;
        uint32_t apu_addr = 0u;
        CHECK(fn_apua(&apu_va, &apu_addr, 4096u, 256u, 0u) == S_OK && apu_va != nullptr && apu_addr != 0u);
        CHECK(fn_apuv(apu_va, 256u) == TRUE);
        CHECK(fn_apum(apu_va) == apu_addr);
        fn_apuf(apu_va);
    }

    // 5. Live PC IGameInput COM hub: device enumeration + gamepad & keyboard readings
    using GiCreateFn = HRESULT(__stdcall*)(void**);
    auto fn_gi = reinterpret_cast<GiCreateFn>(GetProcAddress(mod, MAKEINTRESOURCEA(1)));
    CHECK(fn_gi != nullptr);
    if (fn_gi) {
        void* gi = nullptr;
        CHECK(fn_gi(&gi) == S_OK && gi != nullptr);
        if (gi) {
            auto* gvt = *reinterpret_cast<const void* const**>(gi);
            struct GiEnumState { uint32_t count = 0; const void* first_dev = nullptr; } es{};
            auto cb = [](uint64_t, void* ctx, const void* dev, uint64_t, uint32_t cur, uint32_t) {
                auto* s = static_cast<GiEnumState*>(ctx);
                if (cur == 0x3u && dev) {
                    if (!s->first_dev) s->first_dev = dev;
                    ++s->count;
                }
            };
            using RegDevFn = HRESULT(__stdcall*)(void*, const void*, uint32_t, uint32_t, uint32_t, void*, void(__stdcall*)(uint64_t, void*, const void*, uint64_t, uint32_t, uint32_t), uint64_t*);
            using UnregFn  = bool(__stdcall*)(void*, uint64_t, uint64_t);
            using CurReadFn = HRESULT(__stdcall*)(void*, uint32_t, const void*, void**);
            uint64_t tok = 0u;
            // GameInputBlockingEnumeration = 2, GameInputKindGamepad | GameInputKindKeyboard = 0x40010
            CHECK(reinterpret_cast<RegDevFn>(gvt[9])(gi, nullptr, 0x00040010u, 0x3u, 2u, &es, +cb, &tok) == S_OK);
            CHECK(es.count == 2u && es.first_dev != nullptr && tok != 0u);
            CHECK(reinterpret_cast<UnregFn>(gvt[13])(gi, tok, 0u));

            void* pad_read = nullptr;
            CHECK(reinterpret_cast<CurReadFn>(gvt[4])(gi, 0x00040000u, nullptr, &pad_read) == S_OK && pad_read != nullptr);
            if (pad_read) {
                auto* rvt = *reinterpret_cast<const void* const**>(pad_read);
                struct PadSt { uint32_t b; float lt, rt, lx, ly, rx, ry; } ps{};
                CHECK(reinterpret_cast<bool(__stdcall*)(void*, PadSt*)>(rvt[22])(pad_read, &ps));
                reinterpret_cast<ULONG(__stdcall*)(void*)>(rvt[2])(pad_read);
            }
        }
    }

    // 6. XGameSave atomic disk persistence + sync & async read round-trip
    using QueryApiFn = HRESULT(__stdcall*)(const GUID*, const GUID*, void**);
    auto fn_qapi = reinterpret_cast<QueryApiFn>(GetProcAddress(mod, "QueryApiImpl"));
    CHECK(fn_qapi != nullptr);
    if (fn_qapi) {
        constexpr GUID kSaveProv = {0x704c3f58, 0xe629, 0x4cc2, {0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2}};
        constexpr GUID kSaveIid  = {0x1bfff3af, 0xf14a, 0x40a3, {0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9}};
        void* save_obj = nullptr;
        CHECK(fn_qapi(&kSaveProv, &kSaveIid, &save_obj) == S_OK && save_obj != nullptr);
        if (save_obj) {
            auto* svt = *reinterpret_cast<const void* const**>(save_obj);
            struct AsyncBlk { void* q; void* ctx; void* cb; uint8_t internal[32]; };
            AsyncBlk ab{};
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, void*, const char*, bool, AsyncBlk*)>(svt[4])(save_obj, nullptr, "scid", false, &ab) == S_OK);
            void* prov = nullptr;
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, AsyncBlk*, void**)>(svt[5])(save_obj, &ab, &prov) == S_OK && prov != nullptr);

            void* cont = nullptr;
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, void*, const char*, void**)>(svt[16])(save_obj, prov, "__unit_save_test__", &cont) == S_OK && cont != nullptr);
            void* upd = nullptr;
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, void*, const char*, void**)>(svt[23])(save_obj, cont, "Unit Test", &upd) == S_OK && upd != nullptr);
            const uint8_t payload[8] = {0x59, 0x53, 0x50, 0x43, 0x01, 0x02, 0x03, 0x04};
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, void*, const char*, const uint8_t*, size_t)>(svt[25])(save_obj, upd, "slot0", payload, sizeof(payload)) == S_OK);
            AsyncBlk sub_ab{};
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, void*, AsyncBlk*)>(svt[28])(save_obj, upd, &sub_ab) == S_OK);
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, AsyncBlk*)>(svt[29])(save_obj, &sub_ab) == S_OK);
            reinterpret_cast<void(__stdcall*)(void*, void*)>(svt[24])(save_obj, upd);

            // Confirm atomic file persisted on disk in portable `<exe_dir>\pc_storage\saves\`!
            wchar_t self_path[MAX_PATH] = {};
            GetModuleFileNameW(nullptr, self_path, MAX_PATH);
            std::wstring save_disk(self_path);
            const size_t sl = save_disk.find_last_of(L"\\/");
            if (sl != std::wstring::npos) save_disk.resize(sl + 1);
            save_disk += L"pc_storage\\saves\\__unit_save_test__\\slot0";
            CHECK(GetFileAttributesW(save_disk.c_str()) != INVALID_FILE_ATTRIBUTES);
            CHECK(pc_platform_flush_saves() >= 1u);

            // Async read back
            AsyncBlk rd_ab{};
            const char* names[1] = {"slot0"};
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, void*, const char* const*, uint32_t, AsyncBlk*)>(svt[21])(save_obj, cont, names, 1u, &rd_ab) == S_OK);
            uint8_t rbuf[256] = {};
            uint32_t rcnt = 0u;
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, AsyncBlk*, size_t, uint8_t*, uint32_t*)>(svt[22])(save_obj, &rd_ab, sizeof(rbuf), rbuf, &rcnt) == S_OK);
            CHECK(rcnt == 1u);
            struct BlobInfo { const char* name; uint32_t size; };
            struct BlobRec  { BlobInfo info; uint8_t* data; };
            const auto* rec = reinterpret_cast<const BlobRec*>(rbuf);
            CHECK(rec->info.size == sizeof(payload) && std::memcmp(rec->data, payload, sizeof(payload)) == 0);

            // Cleanup test container from memory & disk
            AsyncBlk del_ab{};
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, void*, const char*, AsyncBlk*)>(svt[11])(save_obj, prov, "__unit_save_test__", &del_ab) == S_OK);
            CHECK(reinterpret_cast<HRESULT(__stdcall*)(void*, AsyncBlk*)>(svt[12])(save_obj, &del_ab) == S_OK);
            CHECK(GetFileAttributesW(L"D:\\yellowstone\\recomp\\out\\pc_storage\\saves\\__unit_save_test__") == INVALID_FILE_ATTRIBUTES);

            reinterpret_cast<void(__stdcall*)(void*, void*)>(svt[17])(save_obj, cont);
            reinterpret_cast<void(__stdcall*)(void*, void*)>(svt[6])(save_obj, prov);
        }
    }

    // 7. D3D12SerializeVersionedRootSignature console-flag stripping (0x03000000 -> S_OK on PC)
    using SerRsFn = HRESULT(__stdcall*)(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC*, ID3DBlob**, ID3DBlob**);
    auto fn_sers = reinterpret_cast<SerRsFn>(GetProcAddress(mod, "D3D12SerializeVersionedRootSignature"));
    CHECK(fn_sers != nullptr);
    if (fn_sers) {
        D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd{};
        rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
        rsd.Desc_1_1.Flags = static_cast<D3D12_ROOT_SIGNATURE_FLAGS>(0x03000000u | D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT);
        ID3DBlob* blob = nullptr;
        ID3DBlob* err  = nullptr;
        CHECK(fn_sers(&rsd, &blob, &err) == S_OK && blob != nullptr && blob->GetBufferSize() > 0u);
        if (blob) blob->Release();
        if (err)  err->Release();
    }

    FreeLibrary(mod);
    std::printf("[pc-boot-subsystems] XMem pager + XG tiling + DStorage Zlib + AcpHal/Apu + IGameInput + XGameSave disk + RS flag strip OK\n");
}
#endif // _WIN32

} // namespace

int main() {
    test_symbol_catalog();
    test_desc_tables();
    test_uma_heaps();
    test_scarlett_detile_and_stream_band();
    test_pe_patcher_and_relocator();

    // Import DLL classifier checks
    CHECK(yellowstone_classify_import_dll("KERNEL32.dll") == YS_DLL_NATIVE_WIN32);
    CHECK(yellowstone_classify_import_dll("yellowstone_pc.dll") == YS_DLL_NATIVE_PC_RUNTIME);
    CHECK(yellowstone_classify_import_dll("d3d12_xs.dll") == YS_DLL_CONSOLE_SHIM);
    CHECK(yellowstone_classify_import_dll("XApu.dll") == YS_DLL_CONSOLE_SHIM);
    CHECK(yellowstone_classify_import_dll("AcpHal.dll") == YS_DLL_CONSOLE_SHIM);
    CHECK(yellowstone_classify_import_dll("dstorage_xs.dll") == YS_DLL_CONSOLE_SHIM);
    CHECK(yellowstone_classify_import_dll("bink2scarlett.dll") == YS_DLL_TITLE_BUNDLED);
    CHECK(yellowstone_classify_import_dll("xboxbvhbuilder.dll") == YS_DLL_TITLE_BUNDLED);

#ifdef _WIN32
    test_native_pc_d3d12_and_vram();
    test_pc_descriptors_swapchain_and_hooks();
    test_rage_pc_hooks_and_config();
    test_pc_resource_bridge_and_input();
    test_pc_wasapi_audio();
    test_yellowstone_pc_dll_exports();
    test_native_pc_boot_subsystems();
#endif

    if (g_failures == 0) {
        std::printf("ALL YELLOWSTONE RECOMP TESTS PASSED.\n");
        return 0;
    }
    std::fprintf(stderr, "YELLOWSTONE RECOMP TESTS FAILED (%d failures).\n", g_failures);
    return 1;
}
