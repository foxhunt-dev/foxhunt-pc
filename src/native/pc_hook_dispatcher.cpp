#include "yellowstone_pc_presentation.h"

#ifdef _WIN32

#include <cstring>
#include <limits>

namespace yellowstone::pc {

namespace {

constexpr size_t kRelayStubSize = 16u;
constexpr size_t kRelayPageSize = 4096u;

struct RelayPool {
    uint8_t* page = nullptr;
    size_t   used = 0;

    ~RelayPool() {
        if (page) {
            VirtualFree(page, 0, MEM_RELEASE);
            page = nullptr;
        }
    }

    uint8_t* alloc_near(uint8_t* target) {
        if (page && used + kRelayStubSize <= kRelayPageSize) {
            const int64_t diff = static_cast<int64_t>(reinterpret_cast<uintptr_t>(page + used))
                               - static_cast<int64_t>(reinterpret_cast<uintptr_t>(target) + 5);
            if (diff >= (std::numeric_limits<int32_t>::min)() && diff <= (std::numeric_limits<int32_t>::max)()) {
                uint8_t* p = page + used;
                used += kRelayStubSize;
                return p;
            }
        }
        // Probe near target (±1.5 GiB in 64 KiB steps) so a 5-byte E9 rel32 always reaches the relay.
        const uintptr_t base = reinterpret_cast<uintptr_t>(target) & ~uintptr_t{0xFFFF};
        for (int64_t step = 1; step < 24576; ++step) {
            const uintptr_t offsets[2] = {
                base + static_cast<uintptr_t>(step) * 0x10000u,
                (base > static_cast<uintptr_t>(step) * 0x10000u)
                    ? (base - static_cast<uintptr_t>(step) * 0x10000u)
                    : 0u
            };
            for (uintptr_t cand : offsets) {
                if (cand < 0x10000u) continue;
                void* mem = VirtualAlloc(
                    reinterpret_cast<void*>(cand),
                    kRelayPageSize,
                    MEM_RESERVE | MEM_COMMIT,
                    PAGE_EXECUTE_READWRITE);
                if (mem) {
                    page = static_cast<uint8_t*>(mem);
                    used = kRelayStubSize;
                    return page;
                }
            }
        }
        return nullptr;
    }
};

RelayPool& relay_pool() {
    static RelayPool pool;
    return pool;
}

bool fits_rel32(const uint8_t* src_next, const void* dst, int32_t& out_rel) {
    const int64_t diff = static_cast<int64_t>(reinterpret_cast<uintptr_t>(dst))
                       - static_cast<int64_t>(reinterpret_cast<uintptr_t>(src_next));
    if (diff < (std::numeric_limits<int32_t>::min)() || diff > (std::numeric_limits<int32_t>::max)()) {
        return false;
    }
    out_rel = static_cast<int32_t>(diff);
    return true;
}

} // namespace

PcHookDispatcher::~PcHookDispatcher() {
    remove_all();
}

bool PcHookDispatcher::discover_from_module(HMODULE module) {
    std::lock_guard<std::mutex> lock(mutex_);
    slots_.clear();
    header_ = YellowstoneRecompHeader{};

    HMODULE hmod = module ? module : GetModuleHandleW(nullptr);
    if (!hmod) return false;

    auto* base = reinterpret_cast<uint8_t*>(hmod);
    const auto* dos = reinterpret_cast<const IMAGE_DOS_HEADER*>(base);
    if (dos->e_magic != IMAGE_DOS_SIGNATURE) return false;

    const auto* nt = reinterpret_cast<const IMAGE_NT_HEADERS64*>(base + dos->e_lfanew);
    if (nt->Signature != IMAGE_NT_SIGNATURE || nt->OptionalHeader.Magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC) {
        return false;
    }

    const IMAGE_SECTION_HEADER* secs = IMAGE_FIRST_SECTION(nt);
    const IMAGE_SECTION_HEADER* recomp = nullptr;
    for (WORD i = 0; i < nt->FileHeader.NumberOfSections; ++i) {
        if (std::memcmp(secs[i].Name, ".recomp", 7) == 0) {
            recomp = &secs[i];
            break;
        }
    }
    if (!recomp) {
        return false;
    }

    const uint8_t* sec_ptr = base + recomp->VirtualAddress;
    YellowstoneRecompHeader hdr{};
    std::memcpy(&hdr, sec_ptr, sizeof(hdr));
    if (std::memcmp(hdr.magic, "YSRC", 4) != 0 || hdr.version < 1u || hdr.detour_count == 0) {
        return false;
    }

    module_base_ = base;
    header_ = hdr;

    const auto* meta_table = reinterpret_cast<const YellowstoneTrampolineSlot*>(base + hdr.metadata_table_rva);
    for (uint32_t i = 0; i < hdr.detour_count; ++i) {
        const YellowstoneTrampolineSlot& s = meta_table[i];
        SlotRecord rec{};
        rec.target = base + s.orig_rva;
        rec.trampoline = base + s.trampoline_rva;
        rec.entry_len = s.entry_len;
        slots_[s.orig_rva] = rec;
    }
    return true;
}

bool PcHookDispatcher::register_slot(
    uint32_t orig_rva,
    uint8_t* target_addr,
    void* trampoline_addr,
    uint8_t entry_len) {
    if (!target_addr || !trampoline_addr || entry_len < 5u || entry_len > 16u) {
        return false;
    }
    std::lock_guard<std::mutex> lock(mutex_);
    slots_[orig_rva] = SlotRecord{target_addr, trampoline_addr, entry_len};
    return true;
}

bool PcHookDispatcher::install_hook(uint32_t orig_rva, void* detour_fn, void** out_orig) {
    if (!detour_fn) return false;
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = slots_.find(orig_rva);
    if (it == slots_.end()) {
        return false;
    }
    if (hooks_.find(orig_rva) != hooks_.end()) {
        return false; // Already hooked
    }

    const SlotRecord& slot = it->second;
    if (slot.entry_len < 5u || slot.entry_len > 16u) {
        return false;
    }

    void* jump_target = detour_fn;
    int32_t rel = 0;
    if (!fits_rel32(slot.target + 5, jump_target, rel)) {
        // Allocate a near 14-byte indirect absolute jump relay (`FF 25 00 00 00 00 <addr64>`)
        uint8_t* relay = relay_pool().alloc_near(slot.target);
        if (!relay || !fits_rel32(slot.target + 5, relay, rel)) {
            return false;
        }
        relay[0] = 0xFFu;
        relay[1] = 0x25u;
        const uint32_t zero = 0u;
        std::memcpy(relay + 2, &zero, 4);
        const uint64_t addr64 = reinterpret_cast<uintptr_t>(detour_fn);
        std::memcpy(relay + 6, &addr64, 8);
        FlushInstructionCache(GetCurrentProcess(), relay, kRelayStubSize);
        jump_target = relay;
    }

    InstalledHook rec{};
    rec.orig_rva = orig_rva;
    rec.target_addr = slot.target;
    rec.trampoline_addr = slot.trampoline;
    rec.detour_addr = detour_fn;
    rec.saved_len = slot.entry_len;
    std::memcpy(rec.saved_bytes, slot.target, slot.entry_len);

    DWORD old_prot = 0;
    if (!VirtualProtect(slot.target, slot.entry_len, PAGE_EXECUTE_READWRITE, &old_prot)) {
        return false;
    }

    uint8_t patch[16] = {};
    std::memset(patch, 0x90, slot.entry_len); // NOP-pad beyond the 5-byte JMP rel32
    patch[0] = 0xE9u;
    std::memcpy(patch + 1, &rel, 4);
    std::memcpy(slot.target, patch, slot.entry_len);

    DWORD unused_prot = 0;
    VirtualProtect(slot.target, slot.entry_len, old_prot, &unused_prot);
    FlushInstructionCache(GetCurrentProcess(), slot.target, slot.entry_len);

    rec.active = true;
    hooks_[orig_rva] = rec;
    if (out_orig) {
        *out_orig = slot.trampoline;
    }
    return true;
}

bool PcHookDispatcher::remove_hook(uint32_t orig_rva) {
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = hooks_.find(orig_rva);
    if (it == hooks_.end()) {
        return false;
    }
    const InstalledHook& rec = it->second;
    DWORD old_prot = 0;
    if (VirtualProtect(rec.target_addr, rec.saved_len, PAGE_EXECUTE_READWRITE, &old_prot)) {
        std::memcpy(rec.target_addr, rec.saved_bytes, rec.saved_len);
        DWORD unused_prot = 0;
        VirtualProtect(rec.target_addr, rec.saved_len, old_prot, &unused_prot);
        FlushInstructionCache(GetCurrentProcess(), rec.target_addr, rec.saved_len);
    }
    hooks_.erase(it);
    return true;
}

void PcHookDispatcher::remove_all() {
    std::lock_guard<std::mutex> lock(mutex_);
    for (const auto& [rva, rec] : hooks_) {
        DWORD old_prot = 0;
        if (VirtualProtect(rec.target_addr, rec.saved_len, PAGE_EXECUTE_READWRITE, &old_prot)) {
            std::memcpy(rec.target_addr, rec.saved_bytes, rec.saved_len);
            DWORD unused_prot = 0;
            VirtualProtect(rec.target_addr, rec.saved_len, old_prot, &unused_prot);
            FlushInstructionCache(GetCurrentProcess(), rec.target_addr, rec.saved_len);
        }
    }
    hooks_.clear();
}

size_t PcHookDispatcher::installed_hook_count() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return hooks_.size();
}

} // namespace yellowstone::pc

#endif // _WIN32
