#include "yellowstone_recomp.h"

#include <algorithm>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <limits>
#include <string>
#include <vector>

namespace rage::scarlett {

namespace {

constexpr uint32_t kTrampolineStride = 32u;
constexpr uint32_t kScnCntCode       = 0x00000020u;
constexpr uint32_t kScnCntInitData   = 0x00000040u;
constexpr uint32_t kScnMemExecute    = 0x20000000u;
constexpr uint32_t kScnMemRead       = 0x40000000u;
constexpr const char kNativePcRuntimeDll[] = "yellowstone_pc.dll";
constexpr uint32_t kAgilitySdkVersion      = 620u;
constexpr const char kAgilitySdkPath[]     = ".\\D3D12\\";
constexpr const char kExportModuleName[]   = "game_pc_native.exe";

struct PeSection {
    char     name[9];
    uint32_t vsize;
    uint32_t vaddr;
    uint32_t raw_size;
    uint32_t raw_ptr;
    uint32_t characteristics;
};

template <typename T>
T read_le(const uint8_t* p) {
    T v{};
    std::memcpy(&v, p, sizeof(T));
    return v;
}

template <typename T>
void write_le(uint8_t* p, T v) {
    std::memcpy(p, &v, sizeof(T));
}

inline uint32_t align_up(uint32_t val, uint32_t align) {
    return (align == 0) ? val : ((val + align - 1u) & ~(align - 1u));
}

struct ParsedPe {
    uint32_t pe_off;
    uint16_t num_sections;
    uint16_t opt_size;
    uint32_t section_align;
    uint32_t file_align;
    uint32_t size_of_image;
    uint32_t size_of_headers;
    uint32_t checksum_off; // file offset of OptionalHeader.CheckSum
    uint32_t export_rva;
    uint32_t export_size;
    uint32_t import_rva;
    uint32_t import_size;
    uint32_t reloc_rva;
    uint32_t reloc_size;
    uint64_t image_base;
    uint32_t section_table_off;
    std::vector<PeSection> sections;
};

bool parse_pe(const std::vector<uint8_t>& buf, ParsedPe& out) {
    if (buf.size() < 0x100 || buf[0] != 'M' || buf[1] != 'Z') {
        return false;
    }
    const uint32_t pe_off = read_le<uint32_t>(buf.data() + 0x3C);
    if (static_cast<uint64_t>(pe_off) + 24u > buf.size()
        || std::memcmp(buf.data() + pe_off, "PE\0\0", 4) != 0) {
        return false;
    }
    const uint16_t num_sections = read_le<uint16_t>(buf.data() + pe_off + 6);
    const uint16_t opt_size = read_le<uint16_t>(buf.data() + pe_off + 20);
    const uint32_t opt_off = pe_off + 24u;
    if (opt_size < 0x70 || static_cast<uint64_t>(opt_off) + opt_size > buf.size()) {
        return false;
    }
    if (read_le<uint16_t>(buf.data() + opt_off) != 0x020Bu) {
        return false; // Must be PE32+
    }
    out.pe_off = pe_off;
    out.num_sections = num_sections;
    out.opt_size = opt_size;
    out.image_base = read_le<uint64_t>(buf.data() + opt_off + 24);
    out.section_align = read_le<uint32_t>(buf.data() + opt_off + 32);
    out.file_align = read_le<uint32_t>(buf.data() + opt_off + 36);
    out.size_of_image = read_le<uint32_t>(buf.data() + opt_off + 56);
    out.size_of_headers = read_le<uint32_t>(buf.data() + opt_off + 60);
    out.checksum_off = opt_off + 64u;
    out.export_rva = (opt_size >= 120u) ? read_le<uint32_t>(buf.data() + opt_off + 112) : 0u;
    out.export_size = (opt_size >= 120u) ? read_le<uint32_t>(buf.data() + opt_off + 116) : 0u;
    out.import_rva = (opt_size >= 128u) ? read_le<uint32_t>(buf.data() + opt_off + 120) : 0u;
    out.import_size = (opt_size >= 128u) ? read_le<uint32_t>(buf.data() + opt_off + 124) : 0u;
    out.reloc_rva = (opt_size >= 160u) ? read_le<uint32_t>(buf.data() + opt_off + 152) : 0u;
    out.reloc_size = (opt_size >= 160u) ? read_le<uint32_t>(buf.data() + opt_off + 156) : 0u;
    out.section_table_off = opt_off + opt_size;
    if (static_cast<uint64_t>(out.section_table_off) + static_cast<uint64_t>(num_sections) * 40u > buf.size()) {
        return false;
    }
    out.sections.clear();
    out.sections.reserve(num_sections);
    for (uint16_t i = 0; i < num_sections; ++i) {
        const uint8_t* h = buf.data() + out.section_table_off + static_cast<size_t>(i) * 40u;
        PeSection s{};
        std::memcpy(s.name, h, 8);
        s.name[8] = '\0';
        s.vsize = read_le<uint32_t>(h + 8);
        s.vaddr = read_le<uint32_t>(h + 12);
        s.raw_size = read_le<uint32_t>(h + 16);
        s.raw_ptr = read_le<uint32_t>(h + 20);
        s.characteristics = read_le<uint32_t>(h + 36);
        out.sections.push_back(s);
    }
    return true;
}

bool rva_to_file_off(const ParsedPe& pe, uint64_t rva, size_t len, uint64_t& out_off) {
    for (const auto& s : pe.sections) {
        const uint64_t span = (s.vsize > s.raw_size) ? s.vsize : s.raw_size;
        if (rva >= s.vaddr && rva + len <= static_cast<uint64_t>(s.vaddr) + span) {
            const uint64_t rel = rva - s.vaddr;
            if (rel + len <= s.raw_size) {
                out_off = static_cast<uint64_t>(s.raw_ptr) + rel;
                return true;
            }
        }
    }
    return false;
}

/// Standard Windows PE32+ CheckSumMappedFile algorithm (16-bit one's complement fold + file size).
uint32_t compute_pe_checksum(const std::vector<uint8_t>& buf, uint32_t checksum_off) {
    uint64_t sum = 0;
    const size_t n = buf.size();
    for (size_t i = 0; i + 1 < n; i += 2) {
        if (i == checksum_off || i == checksum_off + 2u) {
            continue;
        }
        const uint16_t word = static_cast<uint16_t>(buf[i] | (static_cast<uint16_t>(buf[i + 1]) << 8));
        sum += word;
        sum = (sum & 0xFFFFu) + (sum >> 16);
    }
    if ((n & 1u) != 0) {
        sum += buf[n - 1];
        sum = (sum & 0xFFFFu) + (sum >> 16);
    }
    sum = (sum & 0xFFFFu) + (sum >> 16);
    return static_cast<uint32_t>((sum & 0xFFFFu) + static_cast<uint64_t>(n));
}

} // namespace

extern "C" bool yellowstone_rewrite_pe_offline(
    const char* in_exe_path,
    const char* out_exe_path,
    YellowstoneRewriteStats* out_stats) {
    if (!in_exe_path || !out_exe_path) {
        return false;
    }
    // Strictly read-only input!
    std::ifstream in(in_exe_path, std::ios::binary | std::ios::ate);
    if (!in) {
        return false;
    }
    const std::streamsize fsize = in.tellg();
    if (fsize <= 0) {
        return false;
    }
    std::vector<uint8_t> buf(static_cast<size_t>(fsize));
    in.seekg(0);
    if (!in.read(reinterpret_cast<char*>(buf.data()), fsize)) {
        return false;
    }
    in.close();

    ParsedPe pe{};
    if (!parse_pe(buf, pe)) {
        return false;
    }

    // Verify room for one additional 40-byte IMAGE_SECTION_HEADER before SizeOfHeaders.
    const uint32_t new_hdr_off = pe.section_table_off + static_cast<uint32_t>(pe.num_sections) * 40u;
    if (new_hdr_off + 40u > pe.size_of_headers) {
        return false;
    }

    // 1. Verify all 89 detour prologues & 20 binary patches BEFORE modifying a single byte.
    for (size_t i = 0; i < kKnownDetourCount; ++i) {
        const auto& d = kKnownDetours[i];
        uint64_t off = 0;
        if (!rva_to_file_off(pe, d.rva, d.entry_len, off)
            || std::memcmp(buf.data() + off, d.entry, d.entry_len) != 0) {
            return false;
        }
    }
    for (size_t i = 0; i < kBinaryPatchCount; ++i) {
        const auto& p = kBinaryPatches[i];
        uint64_t off = 0;
        if (!rva_to_file_off(pe, p.rva, p.len, off)
            || std::memcmp(buf.data() + off, p.old_bytes, p.len) != 0) {
            return false;
        }
    }

    // 2. Bake all 20 verified surgical PC patches statically into `.text`.
    for (size_t i = 0; i < kBinaryPatchCount; ++i) {
        const auto& p = kBinaryPatches[i];
        uint64_t off = 0;
        if (!rva_to_file_off(pe, p.rva, p.len, off)) {
            return false;
        }
        std::memcpy(buf.data() + off, p.new_bytes, p.len);
    }

    // 3. Collect any existing named PE exports (e.g. `__XMemAllocationHooks__`)
    //    so we preserve them alongside our D3D12 Agility SDK exports
    //    (`D3D12SDKVersion = 620`, `D3D12SDKPath = ".\\D3D12\\"`).
    struct ExportEntry {
        std::string name;
        uint32_t    rva;
    };
    std::vector<ExportEntry> exports;
    if (pe.export_rva != 0 && pe.export_size >= 40u) {
        uint64_t exp_off = 0;
        if (rva_to_file_off(pe, pe.export_rva, 40u, exp_off)) {
            const uint32_t nfuncs = read_le<uint32_t>(buf.data() + exp_off + 20u);
            const uint32_t nnames = read_le<uint32_t>(buf.data() + exp_off + 24u);
            const uint32_t af_rva = read_le<uint32_t>(buf.data() + exp_off + 28u);
            const uint32_t an_rva = read_le<uint32_t>(buf.data() + exp_off + 32u);
            const uint32_t ao_rva = read_le<uint32_t>(buf.data() + exp_off + 36u);
            uint64_t af_off = 0, an_off = 0, ao_off = 0;
            if (nnames > 0 && nnames <= 4096u
                && rva_to_file_off(pe, af_rva, static_cast<size_t>(nfuncs) * 4u, af_off)
                && rva_to_file_off(pe, an_rva, static_cast<size_t>(nnames) * 4u, an_off)
                && rva_to_file_off(pe, ao_rva, static_cast<size_t>(nnames) * 2u, ao_off)) {
                for (uint32_t i = 0; i < nnames; ++i) {
                    const uint32_t nrva = read_le<uint32_t>(buf.data() + an_off + i * 4u);
                    const uint16_t ord_idx = read_le<uint16_t>(buf.data() + ao_off + i * 2u);
                    if (ord_idx >= nfuncs) continue;
                    const uint32_t frva = read_le<uint32_t>(buf.data() + af_off + static_cast<size_t>(ord_idx) * 4u);
                    uint64_t name_off = 0;
                    if (!rva_to_file_off(pe, nrva, 1u, name_off)) continue;
                    std::string nm;
                    for (size_t k = 0; k < 256u && name_off + k < buf.size(); ++k) {
                        const char ch = static_cast<char>(buf[name_off + k]);
                        if (ch == '\0') break;
                        nm.push_back(ch);
                    }
                    if (!nm.empty() && nm != "D3D12SDKVersion" && nm != "D3D12SDKPath") {
                        exports.push_back({std::move(nm), frva});
                    }
                }
            }
        }
    }

    // 3a. Lay out the appended `.recomp` executable/data section:
    //    [0x00 .. 0x20)                  : YellowstoneRecompHeader (v2)
    //    [0x20 .. 0x20 + 89*32)          : 89 executable 32-byte x86-64 RAGE replacement trampolines
    //    [meta .. meta + 89*16)          : 89 YellowstoneTrampolineSlot descriptors
    //    [str  .. str  + sizeof(dll)]    : null-terminated "yellowstone_pc.dll" for unified PC import binding
    //    [agility data]                  : D3D12SDKVersion (u32=620), D3D12SDKPath (const char* -> ".\\D3D12\\")
    //    [export dir]                    : PE32+ IMAGE_EXPORT_DIRECTORY (sorted ASCII names)
    const uint32_t recomp_rva = align_up(pe.size_of_image, pe.section_align);
    const uint32_t tramp_rel_off = sizeof(YellowstoneRecompHeader);
    const uint32_t tramp_table_bytes = static_cast<uint32_t>(kKnownDetourCount) * kTrampolineStride;
    const uint32_t meta_rel_off = tramp_rel_off + tramp_table_bytes;
    const uint32_t meta_table_bytes = static_cast<uint32_t>(kKnownDetourCount) * sizeof(YellowstoneTrampolineSlot);
    const uint32_t dll_str_rel_off = meta_rel_off + meta_table_bytes;
    const uint32_t dll_str_bytes = static_cast<uint32_t>(sizeof(kNativePcRuntimeDll));
    const uint32_t dll_str_rva = recomp_rva + dll_str_rel_off;

    const uint32_t sdk_ver_rel_off = align_up(dll_str_rel_off + dll_str_bytes, 8u);
    const uint32_t sdk_path_ptr_rel_off = align_up(sdk_ver_rel_off + 4u, 8u);
    const uint32_t sdk_path_str_rel_off = sdk_path_ptr_rel_off + 8u;
    const uint32_t sdk_ver_rva = recomp_rva + sdk_ver_rel_off;
    const uint32_t sdk_path_ptr_rva = recomp_rva + sdk_path_ptr_rel_off;
    const uint32_t sdk_path_str_rva = recomp_rva + sdk_path_str_rel_off;

    exports.push_back({"D3D12SDKVersion", sdk_ver_rva});
    exports.push_back({"D3D12SDKPath", sdk_path_ptr_rva});
    std::sort(exports.begin(), exports.end(), [](const ExportEntry& a, const ExportEntry& b) {
        return a.name < b.name;
    });

    const uint32_t exp_dir_rel_off = align_up(sdk_path_str_rel_off + static_cast<uint32_t>(sizeof(kAgilitySdkPath)), 4u);
    const uint32_t exp_count = static_cast<uint32_t>(exports.size());
    const uint32_t exp_funcs_rel_off = exp_dir_rel_off + 40u;
    const uint32_t exp_names_rel_off = exp_funcs_rel_off + exp_count * 4u;
    const uint32_t exp_ords_rel_off = exp_names_rel_off + exp_count * 4u;
    const uint32_t exp_mod_name_rel_off = exp_ords_rel_off + exp_count * 2u;
    uint32_t exp_strings_cursor = exp_mod_name_rel_off + static_cast<uint32_t>(sizeof(kExportModuleName));
    std::vector<uint32_t> exp_name_rel_offs;
    exp_name_rel_offs.reserve(exports.size());
    for (const auto& e : exports) {
        exp_name_rel_offs.push_back(exp_strings_cursor);
        exp_strings_cursor += static_cast<uint32_t>(e.name.size() + 1u);
    }
    const uint32_t exp_dir_rva = recomp_rva + exp_dir_rel_off;
    const uint32_t exp_dir_size = exp_strings_cursor - exp_dir_rel_off;
    const uint32_t virtual_size = exp_strings_cursor;
    const uint32_t raw_size = align_up(virtual_size, pe.file_align);

    // 3b. Rebind ALL legacy Xbox console DLL descriptors in IMAGE_DIRECTORY_ENTRY_IMPORT
    //     directly to our single native PC engine DLL (`yellowstone_pc.dll`).
    uint32_t rebound_descriptors = 0;
    if (pe.import_rva != 0 && pe.import_size >= 20u) {
        uint64_t imp_off = 0;
        if (!rva_to_file_off(pe, pe.import_rva, 20u, imp_off)) {
            return false;
        }
        for (uint32_t idx = 0;; ++idx) {
            const uint64_t desc_off = imp_off + static_cast<uint64_t>(idx) * 20u;
            if (desc_off + 20u > buf.size()) {
                break;
            }
            const uint32_t ilt_rva = read_le<uint32_t>(buf.data() + desc_off + 0);
            const uint32_t name_rva = read_le<uint32_t>(buf.data() + desc_off + 12);
            const uint32_t iat_rva = read_le<uint32_t>(buf.data() + desc_off + 16);
            if (ilt_rva == 0 && name_rva == 0 && iat_rva == 0) {
                break;
            }
            uint64_t name_off = 0;
            if (!rva_to_file_off(pe, name_rva, 1u, name_off)) {
                continue;
            }
            char dll_name[260] = {};
            for (size_t k = 0; k + 1 < sizeof(dll_name) && name_off + k < buf.size(); ++k) {
                const char ch = static_cast<char>(buf[name_off + k]);
                dll_name[k] = ch;
                if (ch == '\0') break;
            }
            if (yellowstone_classify_import_dll(dll_name) == YS_DLL_CONSOLE_SHIM) {
                write_le<uint32_t>(buf.data() + desc_off + 12u, dll_str_rva);
                ++rebound_descriptors;
            }
        }
    }

    std::vector<uint8_t> sec_data(raw_size, 0xCC); // INT3 padding in executable section
    YellowstoneRecompHeader hdr{};
    std::memcpy(hdr.magic, "YSRC", 4);
    hdr.version = 2u;
    hdr.detour_count = static_cast<uint32_t>(kKnownDetourCount);
    hdr.patch_count = static_cast<uint32_t>(kBinaryPatchCount);
    hdr.trampoline_table_rva = recomp_rva + tramp_rel_off;
    hdr.trampoline_stride = kTrampolineStride;
    hdr.metadata_table_rva = recomp_rva + meta_rel_off;
    hdr.rebound_descriptors = rebound_descriptors;
    std::memcpy(sec_data.data(), &hdr, sizeof(hdr));
    std::memcpy(sec_data.data() + dll_str_rel_off, kNativePcRuntimeDll, dll_str_bytes);

    // Emit D3D12 Agility SDK data exports (`D3D12SDKVersion`, `D3D12SDKPath`)
    // and PE32+ IMAGE_EXPORT_DIRECTORY (preserving `__XMemAllocationHooks__`).
    write_le<uint32_t>(sec_data.data() + sdk_ver_rel_off, kAgilitySdkVersion);
    write_le<uint64_t>(sec_data.data() + sdk_path_ptr_rel_off, pe.image_base + sdk_path_str_rva);
    std::memcpy(sec_data.data() + sdk_path_str_rel_off, kAgilitySdkPath, sizeof(kAgilitySdkPath));

    std::memset(sec_data.data() + exp_dir_rel_off, 0, 40u);
    write_le<uint32_t>(sec_data.data() + exp_dir_rel_off + 12u, recomp_rva + exp_mod_name_rel_off); // Name
    write_le<uint32_t>(sec_data.data() + exp_dir_rel_off + 16u, 1u);                                // Base ordinal
    write_le<uint32_t>(sec_data.data() + exp_dir_rel_off + 20u, exp_count);                         // NumberOfFunctions
    write_le<uint32_t>(sec_data.data() + exp_dir_rel_off + 24u, exp_count);                         // NumberOfNames
    write_le<uint32_t>(sec_data.data() + exp_dir_rel_off + 28u, recomp_rva + exp_funcs_rel_off);    // AddressOfFunctions
    write_le<uint32_t>(sec_data.data() + exp_dir_rel_off + 32u, recomp_rva + exp_names_rel_off);    // AddressOfNames
    write_le<uint32_t>(sec_data.data() + exp_dir_rel_off + 36u, recomp_rva + exp_ords_rel_off);     // AddressOfNameOrdinals
    std::memcpy(sec_data.data() + exp_mod_name_rel_off, kExportModuleName, sizeof(kExportModuleName));
    for (uint32_t i = 0; i < exp_count; ++i) {
        write_le<uint32_t>(sec_data.data() + exp_funcs_rel_off + i * 4u, exports[i].rva);
        write_le<uint32_t>(sec_data.data() + exp_names_rel_off + i * 4u, recomp_rva + exp_name_rel_offs[i]);
        write_le<uint16_t>(sec_data.data() + exp_ords_rel_off + i * 2u, static_cast<uint16_t>(i));
        std::memcpy(sec_data.data() + exp_name_rel_offs[i], exports[i].name.c_str(), exports[i].name.size() + 1u);
    }

    for (size_t i = 0; i < kKnownDetourCount; ++i) {
        const auto& d = kKnownDetours[i];
        const uint32_t slot_rel = tramp_rel_off + static_cast<uint32_t>(i) * kTrampolineStride;
        const uint32_t slot_rva = recomp_rva + slot_rel;
        if (static_cast<uint32_t>(d.entry_len) + 5u > kTrampolineStride) {
            return false;
        }
        uint8_t* tramp_ptr = sec_data.data() + slot_rel;
        if (!yellowstone_relocate_prologue(
                d.entry,
                d.entry_len,
                d.rip_rel,
                d.rip_rel_count,
                pe.image_base + d.rva,
                pe.image_base + slot_rva,
                tramp_ptr)) {
            return false;
        }
        // Append 5-byte `JMP rel32` returning to `orig_rva + entry_len`.
        const uint64_t jmp_next_rva = static_cast<uint64_t>(slot_rva) + d.entry_len + 5u;
        const uint64_t ret_rva = d.rva + d.entry_len;
        const int64_t rel = static_cast<int64_t>(ret_rva) - static_cast<int64_t>(jmp_next_rva);
        if (rel < (std::numeric_limits<int32_t>::min)() || rel > (std::numeric_limits<int32_t>::max)()) {
            return false;
        }
        tramp_ptr[d.entry_len] = 0xE9u;
        write_le<int32_t>(tramp_ptr + d.entry_len + 1u, static_cast<int32_t>(rel));

        YellowstoneTrampolineSlot meta{};
        meta.orig_rva = static_cast<uint32_t>(d.rva);
        meta.trampoline_rva = slot_rva;
        meta.entry_len = d.entry_len;
        meta.rip_rel_count = d.rip_rel_count;
        meta.reserved = 0u;
        meta.return_rva = static_cast<uint32_t>(ret_rva);
        std::memcpy(
            sec_data.data() + meta_rel_off + i * sizeof(YellowstoneTrampolineSlot),
            &meta,
            sizeof(meta));
    }

    // 4. Pad file to FileAlignment, append `.recomp`, and update PE32+ headers.
    const uint32_t aligned_end = align_up(static_cast<uint32_t>(buf.size()), pe.file_align);
    buf.resize(aligned_end, 0x00);
    const uint32_t recomp_raw_ptr = aligned_end;
    buf.insert(buf.end(), sec_data.begin(), sec_data.end());

    // Write new IMAGE_SECTION_HEADER for `.recomp`
    uint8_t* sh = buf.data() + new_hdr_off;
    std::memset(sh, 0, 40);
    std::memcpy(sh, ".recomp", 7);
    write_le<uint32_t>(sh + 8, virtual_size);
    write_le<uint32_t>(sh + 12, recomp_rva);
    write_le<uint32_t>(sh + 16, raw_size);
    write_le<uint32_t>(sh + 20, recomp_raw_ptr);
    write_le<uint32_t>(sh + 36, kScnCntCode | kScnCntInitData | kScnMemExecute | kScnMemRead);

    // Point IMAGE_DIRECTORY_ENTRY_EXPORT (dir 0) at `.recomp`'s export table.
    const uint32_t opt_off = pe.pe_off + 24u;
    if (pe.opt_size >= 120u) {
        write_le<uint32_t>(buf.data() + opt_off + 112u, exp_dir_rva);
        write_le<uint32_t>(buf.data() + opt_off + 116u, exp_dir_size);
    }

    // Append a 12-byte IMAGE_REL_BASED_DIR64 base relocation for `D3D12SDKPath`
    // into `.reloc`'s trailing zero padding so ASLR relocates the string pointer.
    if (pe.reloc_rva != 0 && pe.reloc_size > 0 && pe.opt_size >= 160u) {
        for (size_t si = 0; si < pe.sections.size(); ++si) {
            const auto& sec = pe.sections[si];
            if (pe.reloc_rva >= sec.vaddr && pe.reloc_rva < sec.vaddr + std::max(sec.vsize, sec.raw_size)) {
                const uint32_t reloc_end_in_sec = (pe.reloc_rva - sec.vaddr) + pe.reloc_size;
                const uint32_t block_off_in_sec = align_up(reloc_end_in_sec, 4u);
                const uint32_t new_reloc_end_in_sec = block_off_in_sec + 12u;
                if (new_reloc_end_in_sec <= sec.raw_size
                    && static_cast<uint64_t>(sec.raw_ptr) + new_reloc_end_in_sec <= buf.size()) {
                    uint8_t* blk = buf.data() + sec.raw_ptr + block_off_in_sec;
                    write_le<uint32_t>(blk + 0u, sdk_path_ptr_rva & ~0xFFFu);
                    write_le<uint32_t>(blk + 4u, 12u);
                    write_le<uint16_t>(blk + 8u, static_cast<uint16_t>((10u << 12) | (sdk_path_ptr_rva & 0xFFFu)));
                    write_le<uint16_t>(blk + 10u, 0u);
                    const uint32_t new_reloc_size = new_reloc_end_in_sec - (pe.reloc_rva - sec.vaddr);
                    write_le<uint32_t>(buf.data() + opt_off + 156u, new_reloc_size);
                    if (new_reloc_end_in_sec > sec.vsize) {
                        uint8_t* reloc_sh = buf.data() + pe.section_table_off + si * 40u;
                        write_le<uint32_t>(reloc_sh + 8u, new_reloc_end_in_sec);
                    }
                }
                break;
            }
        }
    }

    // Update NumberOfSections and SizeOfImage
    write_le<uint16_t>(buf.data() + pe.pe_off + 6u, static_cast<uint16_t>(pe.num_sections + 1u));
    const uint32_t new_size_of_image = align_up(recomp_rva + virtual_size, pe.section_align);
    write_le<uint32_t>(buf.data() + opt_off + 56u, new_size_of_image);

    // Recompute PE32+ checksum
    const uint32_t csum = compute_pe_checksum(buf, pe.checksum_off);
    write_le<uint32_t>(buf.data() + pe.checksum_off, csum);

    std::ofstream out(out_exe_path, std::ios::binary | std::ios::trunc);
    if (!out || !out.write(reinterpret_cast<const char*>(buf.data()), static_cast<std::streamsize>(buf.size()))) {
        return false;
    }

    if (out_stats) {
        out_stats->patches_applied = static_cast<uint32_t>(kBinaryPatchCount);
        out_stats->trampolines_emitted = static_cast<uint32_t>(kKnownDetourCount);
        out_stats->rebound_descriptors = rebound_descriptors;
        out_stats->recomp_section_rva = recomp_rva;
        out_stats->recomp_section_size = raw_size;
        out_stats->pe_checksum = csum;
        out_stats->output_file_size = static_cast<uint64_t>(buf.size());
    }
    return true;
}

extern "C" uint32_t yellowstone_verify_rewritten_pe(
    const char* recomp_exe_path,
    YellowstoneRecompHeader* out_header) {
    if (!recomp_exe_path) {
        return 1u;
    }
    std::ifstream in(recomp_exe_path, std::ios::binary | std::ios::ate);
    if (!in) {
        return 1u;
    }
    const std::streamsize fsize = in.tellg();
    if (fsize <= 0) {
        return 1u;
    }
    std::vector<uint8_t> buf(static_cast<size_t>(fsize));
    in.seekg(0);
    if (!in.read(reinterpret_cast<char*>(buf.data()), fsize)) {
        return 1u;
    }

    ParsedPe pe{};
    if (!parse_pe(buf, pe)) {
        return 1u;
    }

    uint32_t errors = 0;

    // 1. Check PE32+ checksum
    const uint32_t stored_csum = read_le<uint32_t>(buf.data() + pe.checksum_off);
    const uint32_t calc_csum = compute_pe_checksum(buf, pe.checksum_off);
    if (stored_csum != calc_csum) {
        ++errors;
    }

    // 2. Verify all 20 baked patches hold their exact `new_bytes`
    for (size_t i = 0; i < kBinaryPatchCount; ++i) {
        const auto& p = kBinaryPatches[i];
        uint64_t off = 0;
        if (!rva_to_file_off(pe, p.rva, p.len, off)
            || std::memcmp(buf.data() + off, p.new_bytes, p.len) != 0) {
            ++errors;
        }
    }

    // 3. Locate `.recomp` section & verify `YSRC` header + all 89 trampolines
    const PeSection* recomp_sec = nullptr;
    for (const auto& s : pe.sections) {
        if (std::strcmp(s.name, ".recomp") == 0) {
            recomp_sec = &s;
            break;
        }
    }
    if (!recomp_sec || recomp_sec->raw_ptr + sizeof(YellowstoneRecompHeader) > buf.size()) {
        return errors + 1u;
    }

    YellowstoneRecompHeader hdr{};
    std::memcpy(&hdr, buf.data() + recomp_sec->raw_ptr, sizeof(hdr));
    if (out_header) {
        *out_header = hdr;
    }
    if (std::memcmp(hdr.magic, "YSRC", 4) != 0
        || hdr.version != 2u
        || hdr.detour_count != kKnownDetourCount
        || hdr.patch_count != kBinaryPatchCount
        || hdr.trampoline_stride != kTrampolineStride) {
        return errors + 1u;
    }

    // 3b. Verify zero Xbox console DLL imports remain and all rebound descriptors point to yellowstone_pc.dll.
    if (pe.import_rva != 0 && pe.import_size >= 20u) {
        uint64_t imp_off = 0;
        if (!rva_to_file_off(pe, pe.import_rva, 20u, imp_off)) {
            ++errors;
        } else {
            uint32_t pc_runtime_descs = 0;
            for (uint32_t idx = 0;; ++idx) {
                const uint64_t desc_off = imp_off + static_cast<uint64_t>(idx) * 20u;
                if (desc_off + 20u > buf.size()) break;
                const uint32_t ilt_rva = read_le<uint32_t>(buf.data() + desc_off + 0);
                const uint32_t name_rva = read_le<uint32_t>(buf.data() + desc_off + 12);
                const uint32_t iat_rva = read_le<uint32_t>(buf.data() + desc_off + 16);
                if (ilt_rva == 0 && name_rva == 0 && iat_rva == 0) break;
                uint64_t name_off = 0;
                if (!rva_to_file_off(pe, name_rva, 1u, name_off)) {
                    ++errors;
                    continue;
                }
                char dll_name[260] = {};
                for (size_t k = 0; k + 1 < sizeof(dll_name) && name_off + k < buf.size(); ++k) {
                    const char ch = static_cast<char>(buf[name_off + k]);
                    dll_name[k] = ch;
                    if (ch == '\0') break;
                }
                const uint32_t cls = yellowstone_classify_import_dll(dll_name);
                if (cls == YS_DLL_CONSOLE_SHIM) {
                    ++errors; // Legacy console DLL must not remain!
                } else if (cls == YS_DLL_NATIVE_PC_RUNTIME) {
                    ++pc_runtime_descs;
                }
            }
            if (pc_runtime_descs != hdr.rebound_descriptors) {
                ++errors;
            }
        }
    }

    for (size_t i = 0; i < hdr.detour_count; ++i) {
        const auto& d = kKnownDetours[i];
        uint64_t meta_off = 0;
        if (!rva_to_file_off(
                pe,
                hdr.metadata_table_rva + i * sizeof(YellowstoneTrampolineSlot),
                sizeof(YellowstoneTrampolineSlot),
                meta_off)) {
            ++errors;
            continue;
        }
        YellowstoneTrampolineSlot meta{};
        std::memcpy(&meta, buf.data() + meta_off, sizeof(meta));
        if (meta.orig_rva != d.rva || meta.entry_len != d.entry_len || meta.return_rva != d.rva + d.entry_len) {
            ++errors;
            continue;
        }
        uint64_t tramp_off = 0;
        if (!rva_to_file_off(pe, meta.trampoline_rva, static_cast<size_t>(d.entry_len) + 5u, tramp_off)) {
            ++errors;
            continue;
        }
        const uint8_t* tp = buf.data() + tramp_off;
        if (tp[d.entry_len] != 0xE9u) {
            ++errors;
            continue;
        }
        const int32_t rel = read_le<int32_t>(tp + d.entry_len + 1u);
        const uint64_t target = static_cast<uint64_t>(
            static_cast<int64_t>(meta.trampoline_rva) + d.entry_len + 5 + rel);
        if (target != meta.return_rva) {
            ++errors;
        }
    }

    return errors;
}

extern "C" bool yellowstone_rebind_pe_dll_offline(
    const char* in_dll_path,
    const char* out_dll_path,
    uint32_t* out_rebound_count) {
    if (!in_dll_path || !out_dll_path) {
        return false;
    }
    std::ifstream in(in_dll_path, std::ios::binary | std::ios::ate);
    if (!in) return false;
    const std::streamsize fsize = in.tellg();
    if (fsize <= 0) return false;
    std::vector<uint8_t> buf(static_cast<size_t>(fsize));
    in.seekg(0);
    if (!in.read(reinterpret_cast<char*>(buf.data()), fsize)) return false;
    in.close();

    ParsedPe pe{};
    if (!parse_pe(buf, pe)) return false;

    const uint32_t new_hdr_off = pe.section_table_off + static_cast<uint32_t>(pe.num_sections) * 40u;
    if (new_hdr_off + 40u > pe.size_of_headers) return false;

    const uint32_t bind_rva = align_up(pe.size_of_image, pe.section_align);
    const uint32_t str_bytes = static_cast<uint32_t>(sizeof(kNativePcRuntimeDll));
    const uint32_t raw_size = align_up(str_bytes, pe.file_align);

    uint32_t rebound = 0;
    if (pe.import_rva != 0 && pe.import_size >= 20u) {
        uint64_t imp_off = 0;
        if (!rva_to_file_off(pe, pe.import_rva, 20u, imp_off)) return false;
        for (uint32_t idx = 0;; ++idx) {
            const uint64_t desc_off = imp_off + static_cast<uint64_t>(idx) * 20u;
            if (desc_off + 20u > buf.size()) break;
            const uint32_t ilt_rva = read_le<uint32_t>(buf.data() + desc_off + 0);
            const uint32_t name_rva = read_le<uint32_t>(buf.data() + desc_off + 12);
            const uint32_t iat_rva = read_le<uint32_t>(buf.data() + desc_off + 16);
            if (ilt_rva == 0 && name_rva == 0 && iat_rva == 0) break;
            uint64_t name_off = 0;
            if (!rva_to_file_off(pe, name_rva, 1u, name_off)) continue;
            char dll_name[260] = {};
            for (size_t k = 0; k + 1 < sizeof(dll_name) && name_off + k < buf.size(); ++k) {
                const char ch = static_cast<char>(buf[name_off + k]);
                dll_name[k] = ch;
                if (ch == '\0') break;
            }
            if (yellowstone_classify_import_dll(dll_name) == YS_DLL_CONSOLE_SHIM) {
                write_le<uint32_t>(buf.data() + desc_off + 12u, bind_rva);
                ++rebound;
            }
        }
    }

    std::vector<uint8_t> sec_data(raw_size, 0x00);
    std::memcpy(sec_data.data(), kNativePcRuntimeDll, str_bytes);

    const uint32_t aligned_end = align_up(static_cast<uint32_t>(buf.size()), pe.file_align);
    buf.resize(aligned_end, 0x00);
    const uint32_t raw_ptr = aligned_end;
    buf.insert(buf.end(), sec_data.begin(), sec_data.end());

    uint8_t* sh = buf.data() + new_hdr_off;
    std::memset(sh, 0, 40);
    std::memcpy(sh, ".ybind", 6);
    write_le<uint32_t>(sh + 8, str_bytes);
    write_le<uint32_t>(sh + 12, bind_rva);
    write_le<uint32_t>(sh + 16, raw_size);
    write_le<uint32_t>(sh + 20, raw_ptr);
    write_le<uint32_t>(sh + 36, 0x00000040u | kScnMemRead); // IMAGE_SCN_CNT_INITIALIZED_DATA | READ

    write_le<uint16_t>(buf.data() + pe.pe_off + 6u, static_cast<uint16_t>(pe.num_sections + 1u));
    const uint32_t new_size_of_image = align_up(bind_rva + str_bytes, pe.section_align);
    write_le<uint32_t>(buf.data() + pe.pe_off + 24u + 56u, new_size_of_image);

    const uint32_t csum = compute_pe_checksum(buf, pe.checksum_off);
    write_le<uint32_t>(buf.data() + pe.checksum_off, csum);

    std::ofstream out(out_dll_path, std::ios::binary | std::ios::trunc);
    if (!out || !out.write(reinterpret_cast<const char*>(buf.data()), static_cast<std::streamsize>(buf.size()))) {
        return false;
    }
    if (out_rebound_count) *out_rebound_count = rebound;
    return true;
}

} // namespace rage::scarlett
