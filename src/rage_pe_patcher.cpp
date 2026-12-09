#include "yellowstone_recomp.h"

#include <cstring>
#include <limits>

namespace rage::scarlett {

extern "C" uint32_t yellowstone_verify_image_patches(
    const uint8_t* image_base,
    size_t image_size) {
    if (!image_base) {
        return static_cast<uint32_t>(kBinaryPatchCount);
    }
    uint32_t mismatches = 0;
    for (size_t i = 0; i < kBinaryPatchCount; ++i) {
        const BinaryPatch& p = kBinaryPatches[i];
        if (p.rva + p.len > image_size) {
            ++mismatches;
            continue;
        }
        if (std::memcmp(image_base + p.rva, p.old_bytes, p.len) != 0) {
            ++mismatches;
        }
    }
    return mismatches;
}

extern "C" uint32_t yellowstone_apply_image_patches(
    uint8_t* image_base,
    size_t image_size) {
    if (!image_base || yellowstone_verify_image_patches(image_base, image_size) != 0) {
        return 0;
    }
    for (size_t i = 0; i < kBinaryPatchCount; ++i) {
        const BinaryPatch& p = kBinaryPatches[i];
        std::memcpy(image_base + p.rva, p.new_bytes, p.len);
    }
    return static_cast<uint32_t>(kBinaryPatchCount);
}

extern "C" uint32_t yellowstone_verify_detour_prologues(
    const uint8_t* image_base,
    size_t image_size) {
    if (!image_base) {
        return static_cast<uint32_t>(kKnownDetourCount);
    }
    uint32_t mismatches = 0;
    for (size_t i = 0; i < kKnownDetourCount; ++i) {
        const DetourSymbol& d = kKnownDetours[i];
        if (d.rva + d.entry_len > image_size) {
            ++mismatches;
            continue;
        }
        if (std::memcmp(image_base + d.rva, d.entry, d.entry_len) != 0) {
            ++mismatches;
        }
    }
    return mismatches;
}

extern "C" bool yellowstone_relocate_prologue(
    const uint8_t* entry_bytes,
    uint8_t entry_len,
    const uint8_t* rip_rel_offsets,
    uint8_t rip_rel_count,
    uint64_t orig_va,
    uint64_t trampoline_va,
    uint8_t* out_trampoline) {
    if (!entry_bytes || !out_trampoline || entry_len == 0) {
        return false;
    }
    std::memcpy(out_trampoline, entry_bytes, entry_len);
    for (uint8_t i = 0; i < rip_rel_count; ++i) {
        if (!rip_rel_offsets) {
            return false;
        }
        const uint8_t disp_off = rip_rel_offsets[i];
        if (static_cast<uint32_t>(disp_off) + 4u > entry_len) {
            return false;
        }
        int32_t old_disp = 0;
        std::memcpy(&old_disp, out_trampoline + disp_off, sizeof(old_disp));
        // x86-64 RIP-relative target is computed relative to the end of the 4-byte displacement
        // (or end of instruction if an imm8 follows, which adds the same constant delta on both
        // sides and cancels out in `orig_va + old_disp - trampoline_va`).
        const int64_t delta = static_cast<int64_t>(orig_va) - static_cast<int64_t>(trampoline_va);
        const int64_t new_disp = static_cast<int64_t>(old_disp) + delta;
        if (new_disp < (std::numeric_limits<int32_t>::min)()
            || new_disp > (std::numeric_limits<int32_t>::max)()) {
            return false;
        }
        const int32_t narrowed = static_cast<int32_t>(new_disp);
        std::memcpy(out_trampoline + disp_off, &narrowed, sizeof(narrowed));
    }
    return true;
}

} // namespace rage::scarlett
