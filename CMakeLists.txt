cmake_minimum_required(VERSION 3.24)
project(yellowstone_recomp LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

# Core offline PE port + lifted RAGE algorithms
add_library(rage_native STATIC
    src/rage_desc_tables.cpp
    src/rage_uma_heaps.cpp
    src/rage_scarlett_detile.cpp
    src/rage_pe_patcher.cpp
    src/rage_pe_imports.cpp
    src/rage_pe_rewriter.cpp
)

target_include_directories(rage_native PUBLIC
    ${CMAKE_CURRENT_SOURCE_DIR}/include
)

if(MSVC)
    target_compile_options(rage_native PRIVATE /W4 /WX /permissive- /Zc:__cplusplus /arch:AVX2)
else()
    target_compile_options(rage_native PRIVATE -Wall -Wextra -Werror -mavx2)
endif()

# Native PC D3D12 / DXGI 1.6 Renderer, Discrete-VRAM Manager, Presentation & Hook Dispatcher
if(WIN32)
    add_library(yellowstone_pc_backend STATIC
        src/native/pc_d3d12_device.cpp
        src/native/pc_vram_manager.cpp
        src/native/pc_renderer.cpp
        src/native/pc_descriptors.cpp
        src/native/pc_swapchain.cpp
        src/native/pc_hook_dispatcher.cpp
        src/native/rage_pc_hooks.cpp
        src/native/pc_resource_bridge.cpp
        src/native/pc_input.cpp
        src/native/pc_audio_wasapi.cpp
        src/native/pc_platform.cpp
        src/native/pc_dstorage.cpp
        src/native/pc_d3d12_adapter.cpp
    )
    target_include_directories(yellowstone_pc_backend PUBLIC
        ${CMAKE_CURRENT_SOURCE_DIR}/include
    )
    target_link_libraries(yellowstone_pc_backend PUBLIC d3d12 dxgi user32 ole32)
    if(MSVC)
        target_compile_options(yellowstone_pc_backend PRIVATE /W4 /WX /permissive- /Zc:__cplusplus /arch:AVX2)
    endif()

    # Single unified Native PC runtime DLL (`yellowstone_pc.dll`)
    # Statically links `yellowstone_gpu_bridge.lib` (GFX10->DXIL SM 6.6 shader translator +
    # live RTX D3D12/DXGI 1.6 execution + BCPack/Scarlett texture layout engine).
    set(YS_GPU_BRIDGE_LIB "${CMAKE_CURRENT_SOURCE_DIR}/target/release/yellowstone_gpu_bridge.lib" CACHE FILEPATH "Path to yellowstone_gpu_bridge.lib")
    add_library(yellowstone_pc SHARED
        src/native/pc_runtime_dll.cpp
        src/native/yellowstone_pc.def
    )
    target_link_libraries(yellowstone_pc PRIVATE
        yellowstone_pc_backend
        rage_native
        "${YS_GPU_BRIDGE_LIB}"
        psapi
        ws2_32
        bcrypt
        userenv
        ntdll
        advapi32
        crypt32
        wintrust
        gdi32
        d3dcompiler
        shcore
    )
    if(MSVC)
        target_compile_options(yellowstone_pc PRIVATE /W4 /WX /permissive- /Zc:__cplusplus /arch:AVX2)
    endif()

    # Cleanroom Native PC Preflight & Diagnostics Launcher
    add_executable(yellowstone_pc_launcher
        tools/pc_launcher.cpp
    )
    target_link_libraries(yellowstone_pc_launcher PRIVATE yellowstone_pc_backend rage_native)
    if(MSVC)
        target_compile_options(yellowstone_pc_launcher PRIVATE /W4 /WX /permissive- /Zc:__cplusplus /arch:AVX2)
    endif()
endif()

add_executable(yellowstone_recomp_cli
    tools/recomp_cli.cpp
)
target_link_libraries(yellowstone_recomp_cli PRIVATE rage_native)
if(MSVC)
    target_compile_options(yellowstone_recomp_cli PRIVATE /W4 /WX /permissive- /Zc:__cplusplus /arch:AVX2)
else()
    target_compile_options(yellowstone_recomp_cli PRIVATE -Wall -Wextra -Werror -mavx2)
endif()

include(CTest)
if(BUILD_TESTING)
    add_executable(yellowstone_recomp_tests
        tests/recomp_tests.cpp
    )
    target_link_libraries(yellowstone_recomp_tests PRIVATE rage_native)
    if(WIN32)
        target_link_libraries(yellowstone_recomp_tests PRIVATE yellowstone_pc_backend)
        add_dependencies(yellowstone_recomp_tests yellowstone_pc)
        target_compile_definitions(yellowstone_recomp_tests PRIVATE
            YS_PC_DLL_PATH="$<TARGET_FILE:yellowstone_pc>"
        )
    endif()
    if(MSVC)
        target_compile_options(yellowstone_recomp_tests PRIVATE /W4 /WX /permissive- /Zc:__cplusplus /arch:AVX2)
    else()
        target_compile_options(yellowstone_recomp_tests PRIVATE -Wall -Wextra -Werror -mavx2)
    endif()
    add_test(NAME yellowstone_recomp_tests COMMAND yellowstone_recomp_tests)
endif()
