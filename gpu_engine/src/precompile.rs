//! Offline shader precompilation support for the Yellowstone Native PC Launcher.
//!
//! Probes the user's real D3D12 GPU (`WaveLaneCountMax` and shader-visible
//! descriptor heap capacity) so that offline GFX10 -> DXIL SM 6.6 shader
//! translation produces cache keys 100% identical to `yellowstone_pc.dll` at
//! runtime — without initializing the full swapchain or runtime threads.

use std::path::Path;

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12CreateDevice, D3D12_FEATURE_D3D12_OPTIONS1, D3D12_FEATURE_DATA_D3D12_OPTIONS1,
    ID3D12Device,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1,
    IDXGIFactory1,
};

/// Summary of the primary D3D12 hardware GPU detected on the user's machine.
#[derive(Clone, Debug)]
pub struct GpuInfo {
    pub name: String,
    pub vram_mb: u64,
    pub vendor_id: u32,
    pub wave_max: u32,
    pub view_heap_size: u32,
}

/// Probes the primary hardware D3D12 GPU, configures `foxhunt_shader` wave size
/// and descriptor heap limits to match runtime, opens `shader-replace` if
/// provided, and opens the on-disk shader cache directory.
pub fn init(cache_dir: &Path, shader_replace_dir: Option<&Path>) -> Result<GpuInfo, String> {
    if let Some(dir) = shader_replace_dir.filter(|d| d.is_dir()) {
        // SAFETY: called once from the launcher before precompile worker threads start.
        unsafe { std::env::set_var("FOXHUNT_SHADER_REPLACE", dir) };
    } else if std::env::var_os("FOXHUNT_SHADER_REPLACE").is_none() {
        // SAFETY: called once before worker threads start.
        unsafe { std::env::set_var("FOXHUNT_SHADER_REPLACE", "0") };
    }
    let _ = crate::shader_replace::open();

    let info = probe_primary_gpu()?;
    let _ = std::fs::create_dir_all(cache_dir);
    crate::shader_cache::use_shader_cache(cache_dir.to_path_buf());
    Ok(info)
}

/// Probes the primary hardware GPU without opening the shader cache (for
/// displaying the GPU badge in the launcher UI immediately at startup).
pub fn probe_primary_gpu() -> Result<GpuInfo, String> {
    // SAFETY: standard DXGI + D3D12 device probe; all COM objects dropped cleanly.
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;
        let mut best: Option<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> = None;
        let mut idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(idx) {
            idx += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let better = best
                .as_ref()
                .is_none_or(|(_, prev)| desc.DedicatedVideoMemory > prev.DedicatedVideoMemory);
            if better {
                best = Some((adapter, desc));
            }
        }
        let (adapter, desc) = best.ok_or_else(|| "No hardware Direct3D 12 GPU detected".to_owned())?;
        let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..end]);
        let vram_mb = (desc.DedicatedVideoMemory as u64) / (1024 * 1024);

        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)
            .map_err(|e| format!("D3D12CreateDevice failed on {name}: {e}"))?;
        let device = device.ok_or_else(|| "D3D12CreateDevice returned null device".to_owned())?;

        let mut opts1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        let wave_max = if device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS1,
                std::ptr::from_mut(&mut opts1).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS1>() as u32,
            )
            .is_ok()
            && opts1.WaveLaneCountMax > 0
        {
            let target = crate::host::select_shader_wave(opts1.WaveLaneCountMin, opts1.WaveLaneCountMax);
            crate::host::record_host_wave_caps(opts1.WaveLaneCountMin, opts1.WaveLaneCountMax, target);
            target
        } else {
            32
        };
        foxhunt_shader::emit::set_host_max_wave(wave_max);
        let view_heap_size = crate::descriptor::host::probe_view_limit_with_device(&device);

        Ok(GpuInfo {
            name,
            vram_mb,
            vendor_id: desc.VendorId,
            wave_max,
            view_heap_size,
        })
    }
}

/// Outcome of precompiling one console shader container into the on-disk cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerOutcome {
    /// Already present in `pc_storage/shaders`.
    Cached,
    /// Newly translated from AMD GFX10 to PC DXIL SM 6.6 and written to disk.
    Compiled,
    /// Skipped (non-native / unsupported / unparseable container).
    Skipped,
}

/// Translates `container` into the configured on-disk shader cache (or hits an
/// existing cached entry) using the exact runtime cache key.
pub fn compile_container(container: &[u8]) -> ContainerOutcome {
    let (hits_before, misses_before) = crate::shader_cache::counts();
    match crate::shader_cache::host_shader(container) {
        Ok(_) => {
            let (hits_after, misses_after) = crate::shader_cache::counts();
            if misses_after > misses_before {
                ContainerOutcome::Compiled
            } else if hits_after > hits_before {
                ContainerOutcome::Cached
            } else {
                ContainerOutcome::Compiled
            }
        }
        Err(_) => ContainerOutcome::Skipped,
    }
}

/// Global `(hits, misses)` counters from the active shader cache.
pub fn cache_counts() -> (u64, u64) {
    crate::shader_cache::counts()
}
