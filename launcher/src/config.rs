use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuPreset {
    Rtx5090,
    Rtx3090,
    AmdRx7900,
    AmdRx7800,
    HighFps,
    LowVram8Gb,
    Custom,
}

impl GpuPreset {
    pub const ALL: [Self; 7] = [
        Self::Rtx5090,
        Self::Rtx3090,
        Self::AmdRx7900,
        Self::AmdRx7800,
        Self::HighFps,
        Self::LowVram8Gb,
        Self::Custom,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Rtx5090 => "RTX 5090 / 4090",
            Self::Rtx3090 => "RTX 3090 (24 GB)",
            Self::AmdRx7900 => "AMD RX 7900 / 9070 XT",
            Self::AmdRx7800 => "AMD RX 7800 / 6800 XT",
            Self::HighFps => "1080p High-FPS (12 GB)",
            Self::LowVram8Gb => "8–10 GB GPU (3070 / 4060)",
            Self::Custom => "Custom",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Rtx5090 => "1440p · Series X Ultra · DLSS 4 Quality (Preset K) · 5% Sharpen",
            Self::Rtx3090 => "1440p · Series X Ultra · DLSS 4 Quality (Preset K) · 20 GB VRAM Cap",
            Self::AmdRx7900 => "1440p · Series X Ultra · AMD FSR 3.1/4 Quality · 20% Sharpen",
            Self::AmdRx7800 => "1440p · Series X High · AMD FSR 3.1/4 Quality · 12 GB VRAM Cap",
            Self::HighFps => "1080p · Series S High · Auto DLSS/FSR Quality · Lean VRAM",
            Self::LowVram8Gb => "1080p · Series S Medium (-2 Mip) · Auto DLSS/FSR Balanced · 6 GB VRAM Cap",
            Self::Custom => "Custom resolution, upscaler, sharpening, fidelity & limits",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpscalerBackend {
    Auto,
    Dlss,
    Fsr,
    Taa2,
}

impl UpscalerBackend {
    pub const ALL: [Self; 4] = [Self::Auto, Self::Dlss, Self::Fsr, Self::Taa2];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (DLSS on RTX · FSR on AMD)",
            Self::Dlss => "NVIDIA DLSS 4 (RTX)",
            Self::Fsr => "AMD FidelityFX FSR 3.1 / 4",
            Self::Taa2 => "RAGE Native TAA",
        }
    }

    pub fn env_val(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dlss => "dlss",
            Self::Fsr => "fsr",
            Self::Taa2 => "own",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpscalerMode {
    #[serde(alias = "Native")]
    Dlaa,
    UltraQuality,
    Quality,
    Balanced,
    Performance,
}

impl UpscalerMode {
    pub const ALL: [Self; 5] = [
        Self::Dlaa,
        Self::UltraQuality,
        Self::Quality,
        Self::Balanced,
        Self::Performance,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Dlaa => "Native AA / DLAA (100%)",
            Self::UltraQuality => "Ultra Quality (77%)",
            Self::Quality => "Quality (67%)",
            Self::Balanced => "Balanced (58%)",
            Self::Performance => "Performance (50%)",
        }
    }

    pub fn env_scale(self) -> &'static str {
        match self {
            Self::Dlaa => "1.0",
            Self::UltraQuality => "0.77",
            Self::Quality => "0.67",
            Self::Balanced => "0.58",
            Self::Performance => "0.50",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FgBackend {
    Auto,
    Dlss,
    Fsr,
    Mvfg,
}

impl FgBackend {
    pub const ALL: [Self; 4] = [Self::Auto, Self::Dlss, Self::Fsr, Self::Mvfg];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (DLSS-FG on RTX · FSR 3.1 on AMD)",
            Self::Dlss => "NVIDIA DLSS Frame Generation",
            Self::Fsr => "AMD FSR 3.1 Frame Generation",
            Self::Mvfg => "Vendor-Neutral MVFG",
        }
    }

    pub fn env_val(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dlss => "dlss",
            Self::Fsr => "fsr",
            Self::Mvfg => "mvfg",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReflexMode {
    Off,
    On,
    Boost,
}

impl ReflexMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::On, Self::Boost];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off (Max Raw GPU Throughput)",
            Self::On => "On (Low Latency)",
            Self::Boost => "On + Boost",
        }
    }

    pub fn env_val(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Boost => "boost",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayMode {
    Borderless,
    Fullscreen,
    Windowed,
}

impl DisplayMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Borderless => "Borderless Fullscreen",
            Self::Fullscreen => "Fullscreen",
            Self::Windowed => "Windowed",
        }
    }

    pub fn env_val(self) -> &'static str {
        match self {
            Self::Borderless => "borderless",
            Self::Fullscreen => "fullscreen",
            Self::Windowed => "windowed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsoleMode {
    SeriesX,
    SeriesS,
}

impl ConsoleMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::SeriesX => "Xbox Series X (Full Fidelity)",
            Self::SeriesS => "Xbox Series S (Lean / High-FPS)",
        }
    }

    pub fn env_val(self) -> &'static str {
        match self {
            Self::SeriesX => "series-x",
            Self::SeriesS => "series-s",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphicsProfile {
    Ultra,
    High,
    Medium,
}

impl GraphicsProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ultra => "Ultra (Full Textures)",
            Self::High => "High (-1 Mip Drop)",
            Self::Medium => "Medium (-2 Mip Drop)",
        }
    }

    pub fn env_val(self) -> &'static str {
        match self {
            Self::Ultra => "ultra",
            Self::High => "high",
            Self::Medium => "medium",
        }
    }

    pub fn texture_drop(self) -> u32 {
        match self {
            Self::Ultra => 0,
            Self::High => 1,
            Self::Medium => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DlssPreset {
    M,
    K,
    E,
}

impl DlssPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::M => "Preset M (Transformer v2 · Sharpest)",
            Self::K => "Preset K (Transformer · Balanced)",
            Self::E => "Preset E (CNN · Fastest Raw FPS)",
        }
    }

    pub fn env_val(self) -> &'static str {
        match self {
            Self::M => "M",
            Self::K => "K",
            Self::E => "E",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptStyle {
    Auto,
    PlayStation,
    Keyboard,
    Xbox,
}

impl PromptStyle {
    pub const ALL: [Self; 4] = [Self::Auto, Self::PlayStation, Self::Keyboard, Self::Xbox];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (DualSense / KBM / Xbox)",
            Self::PlayStation => "PlayStation (DualSense)",
            Self::Keyboard => "PC Keyboard Keycaps",
            Self::Xbox => "Xbox Icons",
        }
    }

    pub fn env_val(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::PlayStation => "playstation",
            Self::Keyboard => "keyboard",
            Self::Xbox => "xbox",
        }
    }
}

/// Persisted configuration shared 1:1 with `gpu_bridge/src/pause_menu.rs` (`yellowstone_launcher.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherConfig {
    pub preset: GpuPreset,
    pub game_dir: String,
    pub width: u32,
    pub height: u32,
    pub display_mode: DisplayMode,
    pub console_mode: ConsoleMode,
    pub graphics_profile: GraphicsProfile,
    pub upscaler_backend: UpscalerBackend,
    pub upscaler: UpscalerMode,
    pub dlss_preset: DlssPreset,
    pub sharpness: f32,
    pub prompt_style: PromptStyle,
    pub mouse_sens: f32,
    pub fps_cap: u32,
    pub vram_cap_mb: u32,
    pub vsync: bool,
    pub hud_enabled: bool,
    #[serde(default)]
    pub skip_intro: bool,
    #[serde(default = "default_true")]
    pub mods_enabled: bool,
    pub frame_gen: bool,
    pub fg_multiplier: u32,
    pub fg_backend: FgBackend,
    pub reflex: ReflexMode,
    /// Native RAGE 0x6F8 settings block overrides (applied directly by SettingsManager hook).
    #[serde(default)]
    pub engine: BTreeMap<String, f64>,
}

fn default_true() -> bool {
    true
}

impl Default for LauncherConfig {
    fn default() -> Self {
        let mut cfg = Self {
            preset: GpuPreset::Rtx5090,
            game_dir: String::new(),
            width: 2560,
            height: 1440,
            display_mode: DisplayMode::Borderless,
            console_mode: ConsoleMode::SeriesX,
            graphics_profile: GraphicsProfile::Ultra,
            upscaler_backend: UpscalerBackend::Auto,
            upscaler: UpscalerMode::Quality,
            dlss_preset: DlssPreset::M,
            sharpness: 0.20,
            prompt_style: PromptStyle::Auto,
            mouse_sens: 1.0,
            fps_cap: 120,
            vram_cap_mb: 0,
            vsync: false,
            hud_enabled: true,
            skip_intro: false,
            mods_enabled: true,
            frame_gen: false,
            fg_multiplier: 2,
            fg_backend: FgBackend::Auto,
            reflex: ReflexMode::Off,
            engine: BTreeMap::new(),
        };
        cfg.apply_preset(GpuPreset::Rtx5090);
        cfg
    }
}

impl LauncherConfig {
    pub fn apply_preset(&mut self, preset: GpuPreset) {
        self.preset = preset;
        match preset {
            GpuPreset::Rtx5090 => {
                self.width = 2560;
                self.height = 1440;
                self.display_mode = DisplayMode::Borderless;
                self.console_mode = ConsoleMode::SeriesX;
                self.graphics_profile = GraphicsProfile::Ultra;
                self.upscaler_backend = UpscalerBackend::Auto;
                self.upscaler = UpscalerMode::Quality;
                self.dlss_preset = DlssPreset::K;
                self.sharpness = 0.05;
                self.fps_cap = 120;
                self.vram_cap_mb = 0;
                self.vsync = false;
                self.frame_gen = false;
                self.fg_backend = FgBackend::Auto;
                self.reflex = ReflexMode::Off;
            }
            GpuPreset::Rtx3090 => {
                self.width = 2560;
                self.height = 1440;
                self.display_mode = DisplayMode::Borderless;
                self.console_mode = ConsoleMode::SeriesX;
                self.graphics_profile = GraphicsProfile::Ultra;
                self.upscaler_backend = UpscalerBackend::Auto;
                self.upscaler = UpscalerMode::Quality;
                self.dlss_preset = DlssPreset::K;
                self.sharpness = 0.20;
                self.fps_cap = 120;
                self.vram_cap_mb = 20480;
                self.vsync = false;
                self.frame_gen = false;
                self.fg_backend = FgBackend::Auto;
                self.reflex = ReflexMode::Off;
            }
            GpuPreset::AmdRx7900 => {
                self.width = 2560;
                self.height = 1440;
                self.display_mode = DisplayMode::Borderless;
                self.console_mode = ConsoleMode::SeriesX;
                self.graphics_profile = GraphicsProfile::Ultra;
                self.upscaler_backend = UpscalerBackend::Fsr;
                self.upscaler = UpscalerMode::Quality;
                self.sharpness = 0.20;
                self.fps_cap = 120;
                self.vram_cap_mb = 0;
                self.vsync = false;
                self.frame_gen = false;
                self.fg_backend = FgBackend::Fsr;
                self.reflex = ReflexMode::Off;
            }
            GpuPreset::AmdRx7800 => {
                self.width = 2560;
                self.height = 1440;
                self.display_mode = DisplayMode::Borderless;
                self.console_mode = ConsoleMode::SeriesX;
                self.graphics_profile = GraphicsProfile::High;
                self.upscaler_backend = UpscalerBackend::Fsr;
                self.upscaler = UpscalerMode::Quality;
                self.sharpness = 0.20;
                self.fps_cap = 120;
                self.vram_cap_mb = 12288;
                self.vsync = false;
                self.frame_gen = false;
                self.fg_backend = FgBackend::Fsr;
                self.reflex = ReflexMode::Off;
            }
            GpuPreset::HighFps => {
                self.width = 1920;
                self.height = 1080;
                self.display_mode = DisplayMode::Borderless;
                self.console_mode = ConsoleMode::SeriesS;
                self.graphics_profile = GraphicsProfile::High;
                self.upscaler_backend = UpscalerBackend::Auto;
                self.upscaler = UpscalerMode::Quality;
                self.dlss_preset = DlssPreset::K;
                self.sharpness = 0.10;
                self.fps_cap = 120;
                self.vram_cap_mb = 9216;
                self.vsync = false;
                self.frame_gen = false;
                self.fg_backend = FgBackend::Auto;
                self.reflex = ReflexMode::Off;
            }
            GpuPreset::LowVram8Gb => {
                self.width = 1920;
                self.height = 1080;
                self.display_mode = DisplayMode::Borderless;
                self.console_mode = ConsoleMode::SeriesS;
                self.graphics_profile = GraphicsProfile::Medium;
                self.upscaler_backend = UpscalerBackend::Auto;
                self.upscaler = UpscalerMode::Balanced;
                self.dlss_preset = DlssPreset::K;
                self.sharpness = 0.10;
                self.fps_cap = 120;
                self.vram_cap_mb = 6144;
                self.vsync = false;
                self.frame_gen = false;
                self.fg_backend = FgBackend::Auto;
                self.reflex = ReflexMode::Off;
            }
            GpuPreset::Custom => {}
        }
    }

    pub fn load(runtime_dir: &Path) -> (Self, bool) {
        let path = runtime_dir.join("yellowstone_launcher.json");
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(cfg) = serde_json::from_str::<Self>(text.trim_start_matches('\u{feff}'))
        {
            return (cfg, true);
        }
        (Self::default(), false)
    }

    pub fn save(&self, runtime_dir: &Path) -> Result<(), String> {
        let path = runtime_dir.join("yellowstone_launcher.json");
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize launcher settings: {e}"))?;
        std::fs::write(&path, text)
            .map_err(|e| format!("Failed to write {}: {e}", path.display()))
    }

    pub fn write_ini(&self, runtime_dir: &Path) -> Result<(), String> {
        let path = runtime_dir.join("yellowstone_pc.ini");
        let content = format!(
            "# Yellowstone Native PC Configuration (generated by YellowstoneLauncher)\n\
             width={}\n\
             height={}\n\
             vsync={}\n\
             borderless={}\n\
             fps_cap={}\n\
             vram_cap_mb={}\n\
             texture_drop={}\n",
            self.width,
            self.height,
            if self.vsync { "true" } else { "false" },
            if self.display_mode != DisplayMode::Windowed { "true" } else { "false" },
            self.fps_cap,
            self.vram_cap_mb,
            self.graphics_profile.texture_drop(),
        );
        std::fs::write(&path, content)
            .map_err(|e| format!("Failed to write {}: {e}", path.display()))
    }

    pub fn retail_exe(&self) -> Option<PathBuf> {
        if self.game_dir.trim().is_empty() {
            return None;
        }
        let p = PathBuf::from(self.game_dir.trim()).join("game_scarlett_master.exe");
        p.is_file().then_some(p)
    }

    pub fn resolution_str(&self) -> String {
        format!("{}x{}", self.width, self.height)
    }

    /// Builds the exact `Command` to launch `game_pc_native.exe` with all AMD + NVIDIA env vars.
    /// Used by both the GUI PLAY button and `--relaunch <pid>` from the in-game F10 Save & Restart menu.
    pub fn build_launch_command(&self, runtime_dir: &Path) -> Result<Command, String> {
        let retail_exe = self
            .retail_exe()
            .ok_or_else(|| "Select your retail game folder in Game Files first.".to_owned())?;
        let game_dir = retail_exe.parent().unwrap_or(Path::new(".")).to_path_buf();
        let native_exe = runtime_dir.join("game_pc_native.exe");
        if !native_exe.is_file() {
            return Err("game_pc_native.exe not built yet — click Build Native PC Binary first.".to_owned());
        }
        if !runtime_dir.join("yellowstone_pc.dll").is_file() {
            return Err("yellowstone_pc.dll is missing next to YellowstoneLauncher.exe.".to_owned());
        }

        self.save(runtime_dir)?;
        self.write_ini(runtime_dir)?;

        let storage_dir = runtime_dir.join("pc_storage");
        let _ = std::fs::create_dir_all(&storage_dir);

        let old_path = std::env::var("PATH").unwrap_or_default();
        let new_path = format!(
            "{};{};{}",
            runtime_dir.display(),
            game_dir.display(),
            old_path
        );

        let fg_count = if self.frame_gen {
            self.fg_multiplier.clamp(2, 4) - 1
        } else {
            0
        };

        let mut cmd = Command::new(&native_exe);
        cmd.current_dir(&game_dir)
            .env("PATH", new_path)
            .env("YS_CONSOLE", self.console_mode.env_val())
            .env("YS_GRAPHICS_PROFILE", self.graphics_profile.env_val())
            .env("YS_RESOLUTION", self.resolution_str())
            .env("YS_STORAGE_DIR", &storage_dir)
            .env("YS_PROMPTS", self.prompt_style.env_val())
            .env("YS_MOUSE_SENS", format!("{:.2}", self.mouse_sens.clamp(0.1, 10.0)))
            .env("FOXHUNT_UPSCALER", self.upscaler_backend.env_val())
            .env("FOXHUNT_UPSCALER_SCALE", self.upscaler.env_scale())
            .env("FOXHUNT_DLSS_PRESET", self.dlss_preset.env_val())
            .env("FOXHUNT_SHARPENING", format!("{:.2}", self.sharpness.clamp(0.0, 1.0)))
            .env("FOXHUNT_DISPLAY_MODE", self.display_mode.env_val())
            .env("FOXHUNT_HUD", if self.hud_enabled { "1" } else { "0" })
            .env("FOXHUNT_SKIP_INTRO", if self.skip_intro { "1" } else { "0" })
            .env("YS_NO_MODS", if self.mods_enabled { "0" } else { "1" })
            .env("FOXHUNT_DLSS_FG", fg_count.to_string())
            .env("FOXHUNT_FG_BACKEND", self.fg_backend.env_val())
            .env("FOXHUNT_REFLEX", self.reflex.env_val());

        let dlss_dir = runtime_dir.join("dlss");
        if dlss_dir.is_dir() {
            cmd.env("FOXHUNT_DLSS_PATH", dlss_dir);
        }
        let fsr_dir = runtime_dir.join("fsr");
        if fsr_dir.is_dir() {
            cmd.env("FOXHUNT_FSR_PATH", fsr_dir);
        }
        let sr_dir = runtime_dir.join("shader-replace");
        if sr_dir.is_dir() {
            cmd.env("FOXHUNT_SHADER_REPLACE", sr_dir);
        }

        Ok(cmd)
    }
}
