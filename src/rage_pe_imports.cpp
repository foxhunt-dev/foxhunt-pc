#include "yellowstone_recomp.h"

#include <algorithm>
#include <cctype>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <string>
#include <vector>

namespace rage::scarlett {

namespace {

struct PeSection {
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

std::string to_lower_ascii(const char* s) {
    std::string out;
    if (!s) return out;
    for (; *s; ++s) {
        out.push_back(static_cast<char>(std::tolower(static_cast<unsigned char>(*s))));
    }
    return out;
}

bool rva_to_off(const std::vector<PeSection>& secs, uint32_t rva, uint64_t& out_off) {
    for (const auto& s : secs) {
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

std::string read_cstr_at(std::ifstream& f, uint64_t off, size_t max_len = 260) {
    std::string out;
    f.seekg(static_cast<std::streamoff>(off));
    char ch = 0;
    while (out.size() < max_len && f.get(ch) && ch != '\0') {
        out.push_back(ch);
    }
    return out;
}

std::string json_escape(const std::string& s) {
    std::string out;
    out.reserve(s.size() + 4);
    for (char c : s) {
        if (c == '"' || c == '\\') out.push_back('\\');
        out.push_back(c);
    }
    return out;
}

} // namespace

extern "C" uint32_t yellowstone_classify_import_dll(const char* dll_name) {
    const std::string low = to_lower_ascii(dll_name);
    if (low == "yellowstone_pc.dll") {
        return YS_DLL_NATIVE_PC_RUNTIME;
    }
    if (low == "xboxbvhbuilder.dll"
        || low == "amd_fidelityfx_loader_xbox.dll"
        || low == "libhttpclient.gdk.dll"
        || low == "bink2scarlett.dll") {
        return YS_DLL_TITLE_BUNDLED;
    }
    if (low == "d3d12_xs.dll"
        || low == "xgameruntime.dll"
        || low == "xgameplatform.dll"
        || low == "acphal.dll"
        || low == "xapu.dll"
        || low == "chad.dll"
        || low == "dstorage_xs.dll"
        || low == "dstorage.dll"
        || low == "xcrdapi.dll"
        || low == "gameinput.dll"
        || low == "pixevt.dll"
        || low == "xcrypt.dll"
        || low == "xmem.dll"
        || low == "etwplus.dll"
        || low.rfind("xbl", 0) == 0
        || low.rfind("xsapi", 0) == 0
        || low.find("_xs.") != std::string::npos
        || low.find("scarlett") != std::string::npos
        || low.find("xbox") != std::string::npos) {
        return YS_DLL_CONSOLE_SHIM;
    }
    return YS_DLL_NATIVE_WIN32;
}

extern "C" bool yellowstone_analyze_pe_imports(
    const char* exe_path,
    const char* out_json_path,
    YellowstoneImportSummary* out_summary) {
    if (!exe_path || !out_summary) {
        return false;
    }
    *out_summary = YellowstoneImportSummary{};

    std::ifstream f(exe_path, std::ios::binary);
    if (!f) {
        return false;
    }

    uint8_t dos[64] = {};
    if (!f.read(reinterpret_cast<char*>(dos), sizeof(dos)) || dos[0] != 'M' || dos[1] != 'Z') {
        return false;
    }
    const uint32_t pe_off = read_le<uint32_t>(dos + 0x3C);
    uint8_t pe[24] = {};
    f.seekg(pe_off);
    if (!f.read(reinterpret_cast<char*>(pe), sizeof(pe)) || std::memcmp(pe, "PE\0\0", 4) != 0) {
        return false;
    }
    const uint16_t num_sections = read_le<uint16_t>(pe + 6);
    const uint16_t opt_size = read_le<uint16_t>(pe + 20);
    std::vector<uint8_t> opt(opt_size);
    if (!f.read(reinterpret_cast<char*>(opt.data()), opt_size) || opt_size < 0x80) {
        return false;
    }
    // PE32+ magic = 0x20B; DataDirectory[1] (Import) starts at opt+112+8 = opt+120
    if (read_le<uint16_t>(opt.data()) != 0x020Bu) {
        return false;
    }
    const uint32_t import_rva = read_le<uint32_t>(opt.data() + 120);
    const uint32_t import_size = read_le<uint32_t>(opt.data() + 124);

    std::vector<PeSection> secs;
    secs.reserve(num_sections);
    for (uint16_t i = 0; i < num_sections; ++i) {
        uint8_t hdr[40] = {};
        if (!f.read(reinterpret_cast<char*>(hdr), sizeof(hdr))) {
            return false;
        }
        secs.push_back(PeSection{
            read_le<uint32_t>(hdr + 8),
            read_le<uint32_t>(hdr + 12),
            read_le<uint32_t>(hdr + 16),
            read_le<uint32_t>(hdr + 20),
        });
    }

    struct DllReport {
        std::string name;
        uint32_t cls;
        std::vector<std::string> functions;
    };
    std::vector<DllReport> dlls;

    if (import_rva != 0 && import_size >= 20) {
        uint64_t imp_off = 0;
        if (!rva_to_off(secs, import_rva, imp_off)) {
            return false;
        }
        for (uint32_t idx = 0;; ++idx) {
            uint8_t desc[20] = {};
            f.seekg(static_cast<std::streamoff>(imp_off + static_cast<uint64_t>(idx) * 20u));
            if (!f.read(reinterpret_cast<char*>(desc), sizeof(desc))) {
                break;
            }
            const uint32_t ilt_rva = read_le<uint32_t>(desc + 0);
            const uint32_t name_rva = read_le<uint32_t>(desc + 12);
            const uint32_t iat_rva = read_le<uint32_t>(desc + 16);
            if (ilt_rva == 0 && name_rva == 0 && iat_rva == 0) {
                break;
            }
            uint64_t name_off = 0;
            if (!rva_to_off(secs, name_rva, name_off)) {
                continue;
            }
            DllReport rep{};
            rep.name = read_cstr_at(f, name_off);
            rep.cls = yellowstone_classify_import_dll(rep.name.c_str());

            const uint32_t thunk_rva = (ilt_rva != 0) ? ilt_rva : iat_rva;
            uint64_t thunk_off = 0;
            if (thunk_rva != 0 && rva_to_off(secs, thunk_rva, thunk_off)) {
                for (uint32_t t = 0; t < 65536u; ++t) {
                    uint8_t qbuf[8] = {};
                    f.seekg(static_cast<std::streamoff>(thunk_off + static_cast<uint64_t>(t) * 8u));
                    if (!f.read(reinterpret_cast<char*>(qbuf), 8)) {
                        break;
                    }
                    const uint64_t thunk = read_le<uint64_t>(qbuf);
                    if (thunk == 0) {
                        break;
                    }
                    if ((thunk & (1ULL << 63)) != 0) {
                        rep.functions.push_back("ordinal#" + std::to_string(thunk & 0xFFFFu));
                    } else {
                        uint64_t hn_off = 0;
                        if (rva_to_off(secs, static_cast<uint32_t>(thunk), hn_off)) {
                            rep.functions.push_back(read_cstr_at(f, hn_off + 2u));
                        }
                    }
                }
            }

            ++out_summary->total_dlls;
            out_summary->total_imports += static_cast<uint32_t>(rep.functions.size());
            if (rep.cls == YS_DLL_NATIVE_WIN32) {
                ++out_summary->native_win32_dlls;
                out_summary->native_win32_imports += static_cast<uint32_t>(rep.functions.size());
            } else if (rep.cls == YS_DLL_CONSOLE_SHIM) {
                ++out_summary->console_shim_dlls;
                out_summary->console_shim_imports += static_cast<uint32_t>(rep.functions.size());
            } else if (rep.cls == YS_DLL_NATIVE_PC_RUNTIME) {
                ++out_summary->native_pc_runtime_dlls;
                out_summary->native_pc_runtime_imports += static_cast<uint32_t>(rep.functions.size());
            } else {
                ++out_summary->title_bundled_dlls;
                out_summary->title_bundled_imports += static_cast<uint32_t>(rep.functions.size());
            }
            dlls.push_back(std::move(rep));
        }
    }

    if (out_json_path && out_json_path[0] != '\0') {
        std::ofstream out(out_json_path, std::ios::binary | std::ios::trunc);
        if (!out) {
            return false;
        }
        auto cls_name = [](uint32_t c) -> const char* {
            if (c == YS_DLL_CONSOLE_SHIM) return "console_shim";
            if (c == YS_DLL_TITLE_BUNDLED) return "title_bundled";
            if (c == YS_DLL_NATIVE_PC_RUNTIME) return "native_pc_runtime";
            return "native_win32";
        };
        out << "{\n"
            << "  \"target\": \"" << kTargetExe << "\",\n"
            << "  \"build\": \"" << kTargetBuild << "\",\n"
            << "  \"summary\": {\n"
            << "    \"total_dlls\": " << out_summary->total_dlls << ",\n"
            << "    \"native_win32_dlls\": " << out_summary->native_win32_dlls << ",\n"
            << "    \"console_shim_dlls\": " << out_summary->console_shim_dlls << ",\n"
            << "    \"title_bundled_dlls\": " << out_summary->title_bundled_dlls << ",\n"
            << "    \"native_pc_runtime_dlls\": " << out_summary->native_pc_runtime_dlls << ",\n"
            << "    \"total_imports\": " << out_summary->total_imports << ",\n"
            << "    \"native_win32_imports\": " << out_summary->native_win32_imports << ",\n"
            << "    \"console_shim_imports\": " << out_summary->console_shim_imports << ",\n"
            << "    \"title_bundled_imports\": " << out_summary->title_bundled_imports << ",\n"
            << "    \"native_pc_runtime_imports\": " << out_summary->native_pc_runtime_imports << "\n"
            << "  },\n"
            << "  \"dlls\": [\n";
        for (size_t i = 0; i < dlls.size(); ++i) {
            const auto& d = dlls[i];
            out << "    {\"name\": \"" << json_escape(d.name)
                << "\", \"class\": \"" << cls_name(d.cls)
                << "\", \"count\": " << d.functions.size() << ", \"imports\": [";
            for (size_t j = 0; j < d.functions.size(); ++j) {
                if (j > 0) out << ", ";
                out << "\"" << json_escape(d.functions[j]) << "\"";
            }
            out << "]}" << (i + 1 < dlls.size() ? "," : "") << "\n";
        }
        out << "  ]\n}\n";
    }
    return true;
}

} // namespace rage::scarlett
