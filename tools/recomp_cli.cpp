#include "yellowstone_recomp.h"

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <map>
#include <string>
#include <vector>

namespace {

struct PeSection {
    char     name[9];
    uint32_t vsize;
    uint32_t vaddr;
    uint32_t raw_size;
    uint32_t raw_ptr;
};

template <typename T>
T read_le(const uint8_t* p) {
    T v{};
    std::memcpy(&v, p, sizeof(T));
    return v;
}

bool parse_sections(std::ifstream& f, std::vector<PeSection>& out) {
    uint8_t dos[64] = {};
    f.seekg(0);
    if (!f.read(reinterpret_cast<char*>(dos), sizeof(dos)) || dos[0] != 'M' || dos[1] != 'Z') {
        return false;
    }
    const uint32_t pe_off = read_le<uint32_t>(dos + 0x3C);
    uint8_t pe[24] = {};
    f.seekg(pe_off);
    if (!f.read(reinterpret_cast<char*>(pe), sizeof(pe))
        || std::memcmp(pe, "PE\0\0", 4) != 0) {
        return false;
    }
    const uint16_t num_sections = read_le<uint16_t>(pe + 6);
    const uint16_t opt_size = read_le<uint16_t>(pe + 20);
    f.seekg(static_cast<std::streamoff>(pe_off) + 24 + opt_size);
    out.clear();
    out.reserve(num_sections);
    for (uint16_t i = 0; i < num_sections; ++i) {
        uint8_t hdr[40] = {};
        if (!f.read(reinterpret_cast<char*>(hdr), sizeof(hdr))) {
            return false;
        }
        PeSection s{};
        std::memcpy(s.name, hdr, 8);
        s.name[8] = '\0';
        s.vsize = read_le<uint32_t>(hdr + 8);
        s.vaddr = read_le<uint32_t>(hdr + 12);
        s.raw_size = read_le<uint32_t>(hdr + 16);
        s.raw_ptr = read_le<uint32_t>(hdr + 20);
        out.push_back(s);
    }
    return true;
}

bool rva_to_offset(const std::vector<PeSection>& sections, uint64_t rva, uint64_t& out_off) {
    for (const auto& s : sections) {
        const uint64_t span = (s.vsize > s.raw_size) ? s.vsize : s.raw_size;
        if (rva >= s.vaddr && rva < static_cast<uint64_t>(s.vaddr) + span) {
            const uint64_t rel = rva - s.vaddr;
            if (rel < s.raw_size) {
                out_off = static_cast<uint64_t>(s.raw_ptr) + rel;
                return true;
            }
        }
    }
    return false;
}

int cmd_verify(const char* exe_path) {
    using namespace rage::scarlett;
    std::printf("Yellowstone Recomp CLI — Target: %s (build %s)\n", kTargetExe, kTargetBuild);
    std::printf("Catalog: %zu detours, %zu globals, %zu binary patches, %zu render phases\n",
                kKnownDetourCount, kKnownGlobalCount, kBinaryPatchCount, kRenderPhaseCount);

    std::ifstream f(exe_path, std::ios::binary);
    if (!f) {
        std::fprintf(stderr, "ERROR: Cannot open %s (read-only)\n", exe_path);
        return 2;
    }

    std::vector<PeSection> sections;
    if (!parse_sections(f, sections)) {
        std::fprintf(stderr, "ERROR: Invalid PE32+ header in %s\n", exe_path);
        return 2;
    }
    std::printf("PE32+ sections (%zu):", sections.size());
    for (const auto& s : sections) {
        std::printf(" %s@0x%X", s.name, s.vaddr);
    }
    std::printf("\n");

    std::map<std::string, uint32_t> by_sub;
    uint32_t detour_mismatches = 0;
    for (size_t i = 0; i < kKnownDetourCount; ++i) {
        const auto& d = kKnownDetours[i];
        by_sub[d.subsystem]++;
        uint64_t off = 0;
        uint8_t buf[kMaxEntryPrologueBytes] = {};
        if (!rva_to_offset(sections, d.rva, off)
            || !f.seekg(static_cast<std::streamoff>(off))
            || !f.read(reinterpret_cast<char*>(buf), d.entry_len)
            || std::memcmp(buf, d.entry, d.entry_len) != 0) {
            std::fprintf(stderr, "MISMATCH detour %s @ 0x%08llX\n", d.name, static_cast<unsigned long long>(d.rva));
            ++detour_mismatches;
        }
    }

    uint32_t patch_mismatches = 0;
    for (size_t i = 0; i < kBinaryPatchCount; ++i) {
        const auto& p = kBinaryPatches[i];
        uint64_t off = 0;
        uint8_t buf[kMaxPatchBytes] = {};
        if (!rva_to_offset(sections, p.rva, off)
            || !f.seekg(static_cast<std::streamoff>(off))
            || !f.read(reinterpret_cast<char*>(buf), p.len)
            || std::memcmp(buf, p.old_bytes, p.len) != 0) {
            std::fprintf(stderr, "MISMATCH patch %s @ 0x%08llX\n", p.name, static_cast<unsigned long long>(p.rva));
            ++patch_mismatches;
        }
    }

    std::printf("Subsystem detour coverage:\n");
    for (const auto& [sub, cnt] : by_sub) {
        std::printf("  %-20s : %u detours\n", sub.c_str(), cnt);
    }
    std::printf("Native PE verification: %zu detours (%u mismatches), %zu patches (%u mismatches) -> %s\n",
                kKnownDetourCount, detour_mismatches,
                kBinaryPatchCount, patch_mismatches,
                (detour_mismatches == 0 && patch_mismatches == 0) ? "100% VERIFIED" : "FAILED");

    return (detour_mismatches == 0 && patch_mismatches == 0) ? 0 : 1;
}

int cmd_imports(const char* exe_path, const char* out_json) {
    YellowstoneImportSummary s{};
    if (!yellowstone_analyze_pe_imports(exe_path, out_json, &s)) {
        std::fprintf(stderr, "ERROR: Failed to analyze imports of %s\n", exe_path);
        return 1;
    }
    std::printf("PE32+ Import Analysis (%s):\n", exe_path);
    std::printf("  Total DLLs       : %u (%u total imports)\n", s.total_dlls, s.total_imports);
    std::printf("  Native Win32     : %u DLLs (%u imports — direct Windows host pass-through)\n",
                s.native_win32_dlls, s.native_win32_imports);
    std::printf("  Native PC Engine : %u descriptors (%u imports — unified yellowstone_pc.dll)\n",
                s.native_pc_runtime_dlls, s.native_pc_runtime_imports);
    std::printf("  Console DLLs     : %u DLLs (%u imports — legacy console)\n",
                s.console_shim_dlls, s.console_shim_imports);
    std::printf("  Title-Bundled    : %u DLLs (%u imports — ships with title)\n",
                s.title_bundled_dlls, s.title_bundled_imports);
    if (out_json && out_json[0] != '\0') {
        std::printf("  Manifest JSON    : %s\n", out_json);
    }
    return 0;
}

int cmd_rewrite(const char* in_exe, const char* out_exe) {
    YellowstoneRewriteStats st{};
    if (!yellowstone_rewrite_pe_offline(in_exe, out_exe, &st)) {
        std::fprintf(stderr, "ERROR: Offline PE rewrite failed (%s -> %s)\n", in_exe, out_exe);
        return 1;
    }
    YellowstoneRecompHeader hdr{};
    const uint32_t errs = yellowstone_verify_rewritten_pe(out_exe, &hdr);
    std::printf("Native PC PE32+ Port COMPLETE -> %s\n", out_exe);
    std::printf("  Baked PC patches    : %u\n", st.patches_applied);
    std::printf("  RAGE trampolines    : %u (stride %u B @ RVA 0x%08X)\n",
                st.trampolines_emitted, hdr.trampoline_stride, hdr.trampoline_table_rva);
    std::printf("  Console DLLs purged : %u descriptors unified -> yellowstone_pc.dll\n",
                st.rebound_descriptors);
    std::printf("  Appended .recomp    : RVA 0x%08X, raw size %u B\n",
                st.recomp_section_rva, st.recomp_section_size);
    std::printf("  Output file size    : %.2f MiB (PE CheckSum 0x%08X)\n",
                static_cast<double>(st.output_file_size) / (1024.0 * 1024.0), st.pe_checksum);
    std::printf("  Post-rewrite verify : %u errors (%s)\n", errs, errs == 0 ? "100% VERIFIED" : "FAILED");
    return errs == 0 ? 0 : 1;
}

} // namespace

int main(int argc, char** argv) {
    std::string default_exe_str = "game_scarlett_master.exe";
    char* env_dir = nullptr;
    size_t env_len = 0;
    if (_dupenv_s(&env_dir, &env_len, "YS_GAME_DIR") == 0 && env_dir != nullptr) {
        if (env_dir[0] != '\0') {
            default_exe_str = std::string(env_dir) + "\\game_scarlett_master.exe";
        }
        std::free(env_dir);
    }
    const char* default_exe = default_exe_str.c_str();
    if (argc >= 2 && std::strcmp(argv[1], "--imports") == 0) {
        const char* exe = (argc >= 3) ? argv[2] : default_exe;
        const char* out = (argc >= 4) ? argv[3] : "";
        return cmd_imports(exe, out);
    }
    if (argc >= 2 && (std::strcmp(argv[1], "--rewrite") == 0 || std::strcmp(argv[1], "--port-pc") == 0)) {
        const char* in_exe = (argc >= 3) ? argv[2] : default_exe;
        const char* out_exe = (argc >= 4) ? argv[3] : "game_pc_native.exe";
        return cmd_rewrite(in_exe, out_exe);
    }
    if (argc >= 4 && std::strcmp(argv[1], "--rebind-dll") == 0) {
        uint32_t rebound = 0;
        if (!yellowstone_rebind_pe_dll_offline(argv[2], argv[3], &rebound)) {
            std::fprintf(stderr, "ERROR: Failed to rebind DLL %s -> %s\n", argv[2], argv[3]);
            return 1;
        }
        std::printf("Rebound PE32+ DLL %s -> %s (%u console descriptors unified -> yellowstone_pc.dll)\n",
                    argv[2], argv[3], rebound);
        return 0;
    }
    if (argc >= 3 && std::strcmp(argv[1], "--verify-recomp") == 0) {
        YellowstoneRecompHeader hdr{};
        const uint32_t errs = yellowstone_verify_rewritten_pe(argv[2], &hdr);
        std::printf("Native PC PE verify (%s): magic=%.4s v%u detours=%u patches=%u pc_rebound=%u errors=%u\n",
                    argv[2], hdr.magic, hdr.version, hdr.detour_count, hdr.patch_count, hdr.rebound_descriptors, errs);
        return errs == 0 ? 0 : 1;
    }
    const char* exe = (argc >= 2) ? argv[1] : default_exe;
    return cmd_verify(exe);
}
