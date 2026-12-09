use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuPreset {
    Rtx3090,
    Rtx5090,
    HighFps,
    Custom,
}

impl GpuPreset {
    pub fn title(self) -> &'static str {
        match self {
            Self::Rtx3090 => "RTX 3090 (24 GB)",
            Self::Rtx5090 => "RTX 5090 / 4090",
            Self::HighFps => "12-16 GB High-FPS",
            Self::Custom => "Custom",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Rtx3090 => "1440p · Series X Ultra · DLSS 4 Quality · 20% Sharpness · 20 GB VRAM Cap",
            Self::Rtx5090 => "1440p · Series X Ultra · DLSS 4 Quality (or DLAA 100%) · 20% Sharpness",
            Self::HighFps => "1080p · Series S High-FPS · DLSS 4 Quality · Lean VRAM",
            Self::Custom => "Customize resolution, DLSS/DLAA, sharpness, profile & limits below",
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
    pub fn label(self) -> &'static str {
        match self {
            Self::Dlaa => "DLAA (Native 100%)",
            Self::UltraQuality => "DLSS Ultra Quality (77%)",
            Self::Quality => "DLSS Quality (67%)",
            Self::Balanced => "DLSS Balanced (58%)",
            Self::Performance => "DLSS Performance (50%)",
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
pub enum DisplayMode {
    Borderless,
    Windowed,
}

impl DisplayMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Borderless => "Borderless Fullscreen",
            Self::Windowed => "Windowed",
        }
    }

    pub fn env_val(self) -> &'static str {
        match self {
            Self::Borderless => "borderless",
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
    pub upscaler: UpscalerMode,
    pub dlss_preset: DlssPreset,
    pub sharpness: f32,
    pub prompt_style: PromptStyle,
    pub mouse_sens: f32,
    pub fps_cap: u32,
    pub vram_cap_mb: u32,
    pub vsync: bool,
    pub hud_enabled: bool,
    pub frame_gen: bool,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        let mut cfg = Self {
            preset: GpuPreset::Rtx3090,
            game_dir: String::new(),
            width: 2560,
            height: 1440,
            display_mode: DisplayMode::Borderless,
            console_mode: ConsoleMode::SeriesX,
            graphics_profile: GraphicsProfile::Ultra,
            upscaler: UpscalerMode::Quality,
            dlss_preset: DlssPreset::K,
            sharpness: 0.20,
            prompt_style: PromptStyle::Auto,
            mouse_sens: 1.0,
            fps_cap: 120,
            vram_cap_mb: 20480,
            vsync: false,
            hud_enabled: true,
            frame_gen: false,
        };
        cfg.apply_preset(GpuPreset::Rtx3090);
        cfg
    }
}

impl LauncherConfig {
    pub fn apply_preset(&mut self, preset: GpuPreset) {
        self.preset = preset;
        match preset {
            GpuPreset::Rtx3090 => {
                self.width = 2560;
                self.height = 1440;
                self.display_mode = DisplayMode::Borderless;
                self.console_mode = ConsoleMode::SeriesX;
                self.graphics_profile = GraphicsProfile::Ultra;
                self.upscaler = UpscalerMode::Quality;
                self.dlss_preset = DlssPreset::K;
                self.sharpness = 0.20;
                self.fps_cap = 120;
                self.vram_cap_mb = 20480;
                self.vsync = false;
                self.frame_gen = false;
            }
            GpuPreset::Rtx5090 => {
                self.width = 2560;
                self.height = 1440;
                self.display_mode = DisplayMode::Borderless;
                self.console_mode = ConsoleMode::SeriesX;
                self.graphics_profile = GraphicsProfile::Ultra;
                self.upscaler = UpscalerMode::Quality;
                self.dlss_preset = DlssPreset::M;
                self.sharpness = 0.20;
                self.fps_cap = 120;
                self.vram_cap_mb = 0;
                self.vsync = false;
                self.frame_gen = false;
            }
            GpuPreset::HighFps => {
                self.width = 1920;
                self.height = 1080;
                self.display_mode = DisplayMode::Borderless;
                self.console_mode = ConsoleMode::SeriesS;
                self.graphics_profile = GraphicsProfile::High;
                self.upscaler = UpscalerMode::Quality;
                self.dlss_preset = DlssPreset::E;
                self.sharpness = 0.20;
                self.fps_cap = 120;
                self.vram_cap_mb = 0;
                self.vsync = false;
                self.frame_gen = false;
            }
            GpuPreset::Custom => {}
        }
    }

    pub fn load(runtime_dir: &Path) -> Self {
        let path = runtime_dir.join("yellowstone_launcher.json");
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(cfg) = serde_json::from_str::<Self>(&text)
        {
            return cfg;
        }
        Self::default()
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
            if self.display_mode == DisplayMode::Borderless { "true" } else { "false" },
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
}
