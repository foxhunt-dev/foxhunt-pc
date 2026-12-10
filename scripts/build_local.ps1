<#
.SYNOPSIS
    Build Yellowstone Native PC (`yellowstone_pc.dll`) in Release mode.
.PARAMETER NativeCpu
    Build with `-C target-cpu=native` (e.g. Zen 5 AVX-512/VNNI on 9950X3D)
    for local maximum-FPS testing. Omit (default) for portable AVX2
    (`-C target-cpu=x86-64-v3`) suitable for distributable packages.
.PARAMETER SkipTests
    Skip Rust unit tests and CTest.
#>
param(
    [switch]$NativeCpu,
    [switch]$SkipTests
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$cpuFlag = if ($NativeCpu) { "native" } else { "x86-64-v3" }
Write-Host "[BUILD] target-cpu=$cpuFlag (root=$root)"

$vcvars = "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
if (-not (Test-Path $vcvars)) {
    $vcvars = "C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Auxiliary\Build\vcvars64.bat"
}

$testCmd = if ($SkipTests) {
    ""
} else {
    "cargo test --lib -p foxhunt-gpu cmdstream::tests && cargo test --lib -p foxhunt-gpu barriers::compact_tests && cargo test --lib -p foxhunt-gpu draw:: && cargo test --lib -p foxhunt-gpu list::wait_tests && "
}
$ctestCmd = if ($SkipTests) { "" } else { " && ctest --test-dir build --output-on-failure" }

$cmd = "call `"$vcvars`" >nul && cd /d `"$root\gpu_bridge`" && set RUSTFLAGS=-C target-cpu=$cpuFlag && ${testCmd}cargo build --release && cd /d `"$root`" && cmake --build build --config Release --target yellowstone_pc && copy /Y build\yellowstone_pc.dll out\yellowstone_pc.dll${ctestCmd}"
cmd /c $cmd
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host "[BUILD] SUCCESS ($root\out\yellowstone_pc.dll, target-cpu=$cpuFlag)"
