// Yellowstone Native PC Preflight & Boot-Diagnostics Launcher
// Strictly read-only on the user's retail asset directory.

#include "yellowstone_pc_audio.h"
#include "yellowstone_pc_renderer.h"
#include "yellowstone_rage_hooks.h"
#include "yellowstone_recomp.h"

#include <cstdio>
#include <cstring>
#include <filesystem>
#include <string>
#include <vector>

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>

namespace fs = std::filesystem;

namespace {

std::string default_out_dir() {
    char buf[MAX_PATH] = {};
    const DWORD n = GetModuleFileNameA(nullptr, buf, MAX_PATH);
    if (n > 0 && n < MAX_PATH) {
        return fs::path(std::string(buf, n)).parent_path().string();
    }
    return ".";
}

std::string default_assets_dir() {
    char buf[MAX_PATH] = {};
    const DWORD n = GetEnvironmentVariableA("YS_GAME_DIR", buf, MAX_PATH);
    if (n > 0 && n < MAX_PATH) {
        return std::string(buf, n);
    }
    return ".";
}

struct LauncherOpts {
    std::string assets_dir = default_assets_dir();
    std::string out_dir    = default_out_dir();
    bool        do_rebuild = false;
    bool        do_launch  = false;
    uint32_t    timeout_ms = 0; // 0 = wait indefinitely when launching
};

bool check_file_exists(const fs::path& p, const char* label) {
    std::error_code ec;
    const bool ok = fs::exists(p, ec) && fs::is_regular_file(p, ec);
    const uint64_t sz = ok ? fs::file_size(p, ec) : 0;
    std::printf("  [%s] %-36s (%s, %.2f MiB)\n",
                ok ? " OK " : "MISS",
                label,
                p.string().c_str(),
                static_cast<double>(sz) / (1024.0 * 1024.0));
    return ok;
}

int run_preflight(const LauncherOpts& opts) {
    using namespace yellowstone::pc;
    std::printf("===================================================================\n");
    std::printf("  Yellowstone Native PC Port — Preflight & Hardware Diagnostics\n");
    std::printf("===================================================================\n");

    const fs::path retail_exe = fs::path(opts.assets_dir) / "game_scarlett_master.exe";
    const fs::path native_exe = fs::path(opts.out_dir) / "game_pc_native.exe";
    const fs::path pc_dll     = fs::path(opts.out_dir) / "yellowstone_pc.dll";
    const fs::path pc_ini     = fs::path(opts.out_dir) / "yellowstone_pc.ini";

    bool ok = true;
    std::printf("\n[1/4] Read-Only Retail Assets (%s):\n", opts.assets_dir.c_str());
    ok &= check_file_exists(retail_exe, "game_scarlett_master.exe (RO)");
    const char* title_dlls[] = {
        "XboxBvhBuilder.dll",
        "amd_fidelityfx_loader_xbox.dll",
        "libHttpClient.GDK.dll",
        "Bink2Scarlett.dll",
    };
    for (const char* d : title_dlls) {
        check_file_exists(fs::path(opts.assets_dir) / d, d);
    }

    if (opts.do_rebuild || !fs::exists(native_exe)) {
        std::printf("\n[*] Building native PC executable -> %s ...\n", native_exe.string().c_str());
        YellowstoneRewriteStats st{};
        if (!yellowstone_rewrite_pe_offline(retail_exe.string().c_str(), native_exe.string().c_str(), &st)) {
            std::fprintf(stderr, "ERROR: Failed to build %s from %s\n",
                         native_exe.string().c_str(), retail_exe.string().c_str());
            return 2;
        }
        std::printf("    Built %.2f MiB | %u patches | %u trampolines | %u console DLLs purged\n",
                    static_cast<double>(st.output_file_size) / (1024.0 * 1024.0),
                    st.patches_applied, st.trampolines_emitted, st.rebound_descriptors);

        const char* aux_dlls[] = {"XboxBvhBuilder.dll", "Bink2Scarlett.dll"};
        for (const char* d : aux_dlls) {
            uint32_t reb = 0;
            const fs::path src = fs::path(opts.assets_dir) / d;
            const fs::path dst = fs::path(opts.out_dir) / d;
            if (fs::exists(src) && yellowstone_rebind_pe_dll_offline(src.string().c_str(), dst.string().c_str(), &reb)) {
                std::printf("    Rebound auxiliary DLL %s -> %s (%u console refs purged)\n",
                            d, dst.string().c_str(), reb);
            }
        }
    }

    std::printf("\n[2/4] Native PC Output Artifacts (%s):\n", opts.out_dir.c_str());
    ok &= check_file_exists(native_exe, "game_pc_native.exe");
    ok &= check_file_exists(pc_dll,     "yellowstone_pc.dll");
    check_file_exists(pc_ini,           "yellowstone_pc.ini");

    YellowstoneRecompHeader hdr{};
    const uint32_t verify_errs = yellowstone_verify_rewritten_pe(native_exe.string().c_str(), &hdr);
    YellowstoneImportSummary imp{};
    const bool imp_ok = yellowstone_analyze_pe_imports(native_exe.string().c_str(), nullptr, &imp);
    std::printf("  [%s] PE32+ Verify : magic=%.4s v%u detours=%u patches=%u pc_rebound=%u errors=%u\n",
                verify_errs == 0 ? " OK " : "FAIL",
                hdr.magic, hdr.version, hdr.detour_count, hdr.patch_count, hdr.rebound_descriptors, verify_errs);
    std::printf("  [%s] Import Table : Win32=%u (%u), NativePC=%u (%u), Console=%u (%u), Bundled=%u (%u)\n",
                (imp_ok && imp.console_shim_dlls == 0) ? " OK " : "FAIL",
                imp.native_win32_dlls, imp.native_win32_imports,
                imp.native_pc_runtime_dlls, imp.native_pc_runtime_imports,
                imp.console_shim_dlls, imp.console_shim_imports,
                imp.title_bundled_dlls, imp.title_bundled_imports);
    ok &= (verify_errs == 0) && imp_ok && (imp.console_shim_dlls == 0);

    std::printf("\n[3/4] Native PC GPU, VRAM & Configuration:\n");
    const PcUserConfig ucfg = load_pc_config_ini(pc_ini.string().c_str());
    std::printf("  Config       : %ux%u | vsync=%s | fps_cap=%u | borderless=%s | vram_cap=%llu MiB | tex_drop=%u\n",
                ucfg.output_width, ucfg.output_height,
                ucfg.vsync ? "on" : "off",
                ucfg.fps_cap,
                ucfg.borderless ? "on" : "off",
                static_cast<unsigned long long>(ucfg.vram_cap_bytes >> 20),
                ucfg.texture_drop);

    PcD3D12Device dev;
    PcDeviceConfig dcfg{};
    dcfg.vram_budget_cap_bytes = ucfg.vram_cap_bytes;
    if (dev.initialize(dcfg)) {
        const auto& c = dev.caps();
        uint64_t os_budget = 0, os_usage = 0;
        dev.query_vram_usage(os_budget, os_usage);
        std::printf("  [ OK ] GPU   : %s (discrete=%d, SM 0x%X, DXR Tier %u, Tearing=%d)\n",
                    c.adapter_name.c_str(), c.is_discrete_gpu ? 1 : 0,
                    c.shader_model, c.raytracing_tier, c.tearing_supported ? 1 : 0);
        std::printf("  [ OK ] VRAM  : %.2f GiB dedicated | OS budget %.2f GiB | in-use %.2f MiB\n",
                    static_cast<double>(c.dedicated_vram_bytes) / (1024.0 * 1024.0 * 1024.0),
                    static_cast<double>(os_budget) / (1024.0 * 1024.0 * 1024.0),
                    static_cast<double>(os_usage) / (1024.0 * 1024.0));
        dev.shutdown();
    } else {
        std::printf("  [FAIL] Could not initialize native PC D3D12/DXGI device\n");
        ok = false;
    }

    std::printf("\n[4/4] Native PC WASAPI Audio Endpoint:\n");
    PcWasapiAudio audio;
    if (audio.start(8192u)) {
        const PcAudioStats as = audio.stats();
        std::printf("  [ OK ] Audio : %s | %u Hz | %u ch | buffer=%u frames | hw=%u\n",
                    as.device_name, as.sample_rate, as.channels, as.buffer_frames, as.using_hardware_endpoint);
        audio.stop();
    } else {
        std::printf("  [WARN] WASAPI audio failed to start\n");
    }

    std::printf("\nPreflight Status: %s\n", ok ? "READY FOR NATIVE PC LAUNCH" : "ISSUES DETECTED");
    return ok ? 0 : 1;
}

int run_launch(const LauncherOpts& opts) {
    const fs::path native_exe = fs::path(opts.out_dir) / "game_pc_native.exe";
    if (!fs::exists(native_exe)) {
        std::fprintf(stderr, "ERROR: %s not found; run with --rebuild first.\n", native_exe.string().c_str());
        return 2;
    }

    // Prepend out_dir and assets_dir to PATH so Windows resolves yellowstone_pc.dll + bundled DLLs
    // without touching or copying anything into read-only assets_dir!
    std::string new_path = opts.out_dir + ";" + opts.assets_dir;
    char old_path[32768] = {};
    if (GetEnvironmentVariableA("PATH", old_path, sizeof(old_path)) > 0) {
        new_path.push_back(';');
        new_path.append(old_path);
    }
    SetEnvironmentVariableA("PATH", new_path.c_str());

    STARTUPINFOA si{};
    si.cb = sizeof(si);
    PROCESS_INFORMATION pi{};
    std::string cmd = "\"" + native_exe.string() + "\"";
    std::printf("Launching %s (cwd=%s, read-only assets)...\n", cmd.c_str(), opts.assets_dir.c_str());
    if (!CreateProcessA(
            native_exe.string().c_str(),
            cmd.data(),
            nullptr,
            nullptr,
            FALSE,
            0,
            nullptr,
            opts.assets_dir.c_str(),
            &si,
            &pi)) {
        std::fprintf(stderr, "ERROR: CreateProcessA failed (Win32 error %lu)\n", GetLastError());
        return 3;
    }

    const DWORD wait_ms = (opts.timeout_ms > 0) ? opts.timeout_ms : INFINITE;
    const DWORD wr = WaitForSingleObject(pi.hProcess, wait_ms);
    if (wr == WAIT_TIMEOUT) {
        std::printf("Process PID %lu still running after %u ms timeout — terminating cleanly.\n",
                    pi.dwProcessId, opts.timeout_ms);
        TerminateProcess(pi.hProcess, 0);
        WaitForSingleObject(pi.hProcess, 3000u);
    }
    DWORD exit_code = 0;
    GetExitCodeProcess(pi.hProcess, &exit_code);
    std::printf("Process PID %lu exited with code 0x%08lX (%ld)\n",
                pi.dwProcessId, exit_code, static_cast<long>(exit_code));
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return 0;
}

} // namespace

int main(int argc, char** argv) {
    LauncherOpts opts{};
    for (int i = 1; i < argc; ++i) {
        if (std::strcmp(argv[i], "--rebuild") == 0) {
            opts.do_rebuild = true;
        } else if (std::strcmp(argv[i], "--launch") == 0) {
            opts.do_launch = true;
        } else if (std::strcmp(argv[i], "--assets") == 0 && i + 1 < argc) {
            opts.assets_dir = argv[++i];
        } else if (std::strcmp(argv[i], "--out") == 0 && i + 1 < argc) {
            opts.out_dir = argv[++i];
        } else if (std::strcmp(argv[i], "--timeout-ms") == 0 && i + 1 < argc) {
            opts.timeout_ms = static_cast<uint32_t>(std::strtoul(argv[++i], nullptr, 10));
        }
    }

    const int rc = run_preflight(opts);
    if (rc != 0) {
        return rc;
    }
    if (opts.do_launch) {
        return run_launch(opts);
    }
    return 0;
}
