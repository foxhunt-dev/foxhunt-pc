//! All Yellowstone Launcher tabs in the classic obsidian & sunset-copper wgpu style:
//! - Overview (animated Vice sunset wgpu hero banner, PLAY/STOP, GPU presets, live status)
//! - Graphics (AMD FSR 3.1/4 + NVIDIA DLSS 4 + FG + Reflex + sharpness + fidelity)
//! - Controls (DualSense / XInput / KBM prompts, mouse-look sens, F10 Pause Menu guide)
//! - Shader Cache (live offline GFX10 -> DXIL SM 6.6 precompiler with copper progress bar)
//! - Game Files (retail folder picker, 1-click native PE builder, runtime health checklist)
//! - About (geometric emblem, detected GPU & wgpu info, native architecture summary)

use std::path::Path;

use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, RichText, Sense, Stroke,
    StrokeKind, Ui, vec2,
};

use crate::config::{
    ConsoleMode, DisplayMode, DlssPreset, FgBackend, GpuPreset, GraphicsProfile, PromptStyle,
    ReflexMode, UpscalerBackend, UpscalerMode,
};
use crate::fox_logo;
use crate::hero_wgpu::WgpuBackdropCallback;
use crate::precompile::Phase;
use crate::theme;
use crate::updater::{APP_VERSION, UpdateState};
use crate::{GpuVendor, NvHeapState, PatchState, YellowstoneApp};

const RESOLUTIONS: &[(u32, u32, &str)] = &[
    (1920, 1080, "1920 x 1080 (1080p)"),
    (2560, 1440, "2560 x 1440 (1440p)"),
    (3440, 1440, "3440 x 1440 (Ultrawide)"),
    (3840, 2160, "3840 x 2160 (4K UHD)"),
];

const FPS_CAPS: &[u32] = &[60, 90, 120, 144, 165, 240];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Overview,
    Graphics,
    Controls,
    ShaderCache,
    GameFiles,
    About,
}

impl Page {
    pub const ALL: [Self; 6] = [
        Self::Overview,
        Self::Graphics,
        Self::Controls,
        Self::ShaderCache,
        Self::GameFiles,
        Self::About,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Graphics => "Graphics",
            Self::Controls => "Controls",
            Self::ShaderCache => "Shader cache",
            Self::GameFiles => "Game files",
            Self::About => "About",
        }
    }
}

pub fn nav_button(ui: &mut Ui, label: &str, active: bool) -> egui::Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 38.0), Sense::click());
    let painter = ui.painter();

    if active {
        painter.rect_filled(rect, CornerRadius::ZERO, theme::ACCENT_NAV_BG);
        let bar = egui::Rect::from_min_max(rect.min, egui::pos2(rect.left() + 3.0, rect.bottom()));
        painter.rect_filled(bar, CornerRadius::ZERO, theme::ACCENT_BAR);
    } else if resp.hovered() {
        painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(0x17, 0x18, 0x1f));
    }

    let col = if active {
        theme::ACCENT_NAV_TEXT
    } else if resp.hovered() {
        theme::TEXT_PRIMARY
    } else {
        theme::TEXT_MUTED
    };

    painter.text(
        egui::pos2(rect.left() + 20.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.5),
        col,
    );
    resp
}

pub fn metric_card(ui: &mut Ui, label: &str, value: &str, value_col: Color32) {
    theme::panel_frame()
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(theme::small_mono(label, theme::TEXT_MUTED));
            ui.add_space(4.0);
            ui.label(
                RichText::new(value)
                    .font(FontId::proportional(16.0))
                    .strong()
                    .color(value_col),
            );
        });
}

fn section_header(ui: &mut Ui, eyebrow: &str, title: &str) {
    ui.label(theme::small_mono(eyebrow, theme::ACCENT));
    ui.label(
        RichText::new(title)
            .font(FontId::proportional(22.0))
            .strong()
            .color(theme::TEXT_PRIMARY),
    );
    ui.add_space(6.0);
}

fn setting_row(ui: &mut Ui, label: &str, hint: &str, add_ctrl: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(
                RichText::new(label)
                    .font(FontId::proportional(13.5))
                    .color(theme::TEXT_PRIMARY),
            );
            if !hint.is_empty() {
                ui.label(theme::small_mono(hint, theme::TEXT_MUTED));
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), add_ctrl);
    });
    ui.add_space(6.0);
    let rect = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover()).0;
    ui.painter().rect_filled(rect, CornerRadius::ZERO, theme::BORDER_DIVIDER);
    ui.add_space(6.0);
}

pub fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

pub fn render_overview(
    ui: &mut Ui,
    app: &mut YellowstoneApp,
    time: f32,
    target_format: wgpu::TextureFormat,
    goto_page: &mut Option<Page>,
) {
    let running = app.is_game_running();
    let retail_ok = app.cfg.retail_exe().is_some();
    let native_ok = app.native_exe_path().is_file();
    let dll_ok = app.runtime_dll_path().is_file();
    let ready = retail_ok && native_ok && dll_ok;

    // 1. Animated wgpu Vice sunset Hero Banner (295px tall)
    let hero_w = ui.available_width();
    let hero_h = 295.0;
    let (hero_rect, _) = ui.allocate_exact_size(vec2(hero_w, hero_h), Sense::hover());
    ui.painter()
        .add(WgpuBackdropCallback::hero(hero_rect, time, target_format));
    ui.painter().rect_stroke(
        hero_rect,
        CornerRadius::ZERO,
        Stroke::new(1.0, theme::BORDER_HERO),
        StrokeKind::Inside,
    );

    let inner = hero_rect.shrink2(vec2(26.0, 22.0));
    let mut hero_ui = ui.new_child(egui::UiBuilder::new().max_rect(inner));
    hero_ui.with_layout(Layout::top_down(Align::Min), |ui| {
        ui.horizontal(|ui| {
            let vendor_tag = match app.gpu_vendor {
                GpuVendor::Amd => ("● AMD RADEON · FSR 3.1 / 4", theme::AMD_RED),
                GpuVendor::Nvidia => ("● NVIDIA RTX · DLSS 4 + FSR", theme::NV_GREEN),
                GpuVendor::Other => ("● DIRECTX 12 · FSR 3.1 + MVFG", theme::ACCENT),
            };
            ui.label(theme::small_mono(vendor_tag.0, vendor_tag.1));
            ui.label(theme::small_mono("  |  ", theme::TEXT_MUTED));
            ui.label(theme::small_mono("DIRECT NATIVE PC PORT · ZERO EMULATION", theme::ACCENT));
        });

        ui.add_space(10.0);
        ui.label(
            RichText::new("Y E L L O W S T O N E")
                .font(FontId::proportional(32.0))
                .strong()
                .color(Color32::WHITE),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!(
                "{}  ·  {}  ·  {}  ·  {}",
                app.cfg.resolution_str(),
                app.cfg.console_mode.env_val().to_uppercase(),
                app.cfg.graphics_profile.env_val().to_uppercase(),
                app.cfg.upscaler.label(),
            ))
            .font(FontId::proportional(13.5))
            .color(theme::TEXT_PRIMARY),
        );
        ui.label(theme::small_mono(
            "In-game settings & Save+Restart: Press F10 (Keyboard) or L1+R1+Options (Controller)",
            theme::TEXT_LOG,
        ));

        ui.add_space(28.0);
        ui.horizontal(|ui| {
            if running {
                if theme::danger_button(ui, "  STOP GAME  ").clicked() {
                    app.stop_game();
                }
            } else if ready {
                if theme::primary_button(ui, "  PLAY YELLOWSTONE  ").clicked() {
                    app.launch_game();
                }
            } else if !retail_ok {
                if theme::primary_button(ui, "  SELECT GAME FOLDER  ").clicked() {
                    *goto_page = Some(Page::GameFiles);
                }
            } else if theme::primary_button(ui, "  BUILD NATIVE PC BINARY  ").clicked() {
                app.start_binary_setup();
                *goto_page = Some(Page::GameFiles);
            }

            ui.add_space(6.0);
            if theme::label_button(ui, "PRECOMPILE SHADERS").clicked() {
                *goto_page = Some(Page::ShaderCache);
            }
            if theme::label_button(ui, "GRAPHICS").clicked() {
                *goto_page = Some(Page::Graphics);
            }
            if theme::label_button(ui, "CHECK FOR UPDATES").clicked() {
                app.check_for_updates();
            }
            if theme::label_button(ui, "EXPORT LOGS (.ZIP)").clicked() {
                app.export_diagnostic_logs();
            }
        });

        // Manual Update Banner (only shown after user clicks CHECK FOR UPDATES)
        let ustate = app.update_state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match ustate {
            UpdateState::Idle => {}
            UpdateState::Checking => {
                ui.add_space(8.0);
                ui.label(theme::small_mono("Checking GitHub releases (foxhunt-dev/foxhunt-pc)...", theme::ACCENT));
            }
            UpdateState::UpToDate { latest_tag } => {
                ui.add_space(8.0);
                ui.label(theme::small_mono(
                    format!("Up to date ({APP_VERSION} · latest {latest_tag})"),
                    theme::STATUS_OK,
                ));
            }
            UpdateState::Available(info) => {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(theme::small_mono(
                        format!(
                            "Update available: {} (current {APP_VERSION}, {:.1} MB)",
                            info.tag, info.asset_size_mb
                        ),
                        theme::ACCENT,
                    ));
                    ui.add_space(8.0);
                    if theme::primary_button(ui, "UPDATE NOW (KEEPS SAVES & BINARY)").clicked() {
                        app.apply_available_update(info.clone());
                    }
                });
            }
            UpdateState::Updating(msg) => {
                ui.add_space(8.0);
                ui.label(theme::small_mono(msg, theme::ACCENT));
            }
            UpdateState::ReadyToRestart(tag) => {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(theme::small_mono(
                        format!("Runtime updated to {tag}! Restart launcher to finish."),
                        theme::STATUS_OK,
                    ));
                    ui.add_space(8.0);
                    if theme::primary_button(ui, "RESTART LAUNCHER").clicked() {
                        app.restart_into_updated_launcher(ui.ctx());
                    }
                });
            }
            UpdateState::Failed(err) => {
                ui.add_space(8.0);
                ui.label(theme::small_mono(err, theme::STATUS_ERR));
            }
        }

        ui.add_space(12.0);
        if let Some((msg, col, at)) = &app.toast
            && at.elapsed().as_secs() < 8
        {
            ui.label(theme::small_mono(msg.as_str(), *col));
        } else if !ready {
            let need = if !retail_ok {
                "Action needed: Open 'Game files' tab and select your retail game folder (read-only)."
            } else if !native_ok {
                "Action needed: Click 'BUILD NATIVE PC BINARY' to generate game_pc_native.exe locally."
            } else {
                "yellowstone_pc.dll missing next to launcher."
            };
            ui.label(theme::small_mono(need, theme::STATUS_WARN));
        } else {
            ui.label(theme::small_mono(
                "Ready to launch · Native PC D3D12 + GFX10->DXIL SM 6.6 + FSR 3.1/4 + DLSS 4",
                theme::STATUS_OK,
            ));
        }
    });

    ui.add_space(16.0);

    // 2. Three Metric Cards (GPU, Shader Cache, Driver / Upscaler)
    let gpu_label = app.gpu_short_display();
    let gpu_col = match app.gpu_vendor {
        GpuVendor::Amd => theme::AMD_RED,
        GpuVendor::Nvidia => theme::NV_GREEN,
        GpuVendor::Other => theme::TEXT_PRIMARY,
    };
    let nv_state = app.nv_heap.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let (drv_title, drv_val, drv_col) = match app.gpu_vendor {
        GpuVendor::Amd => {
            let fsr_ok = app.fsr_dir().is_some();
            (
                "AMD FIDELITYFX",
                if fsr_ok { "FSR 3.1 / 4 READY" } else { "FSR DLL MISSING" },
                if fsr_ok { theme::STATUS_OK } else { theme::STATUS_WARN },
            )
        }
        GpuVendor::Nvidia => match &nv_state {
            NvHeapState::Active { mb, .. } => ("NVIDIA DRS HEAP", if *mb >= 2048 { "2048 MiB ACTIVE" } else { "CONFIGURED" }, theme::STATUS_OK),
            NvHeapState::NeedsElevation => ("NVIDIA DRS HEAP", "512 MiB (CLICK FIX)", theme::STATUS_WARN),
            NvHeapState::Checking => ("NVIDIA DRS HEAP", "CHECKING...", theme::TEXT_MUTED),
            NvHeapState::NotNvidia => ("UPSCALER ENGINE", "FSR 3.1 + MVFG", theme::STATUS_OK),
            NvHeapState::Warning(_) => ("NVIDIA DRS HEAP", "CHECK NEEDED", theme::STATUS_WARN),
        },
        GpuVendor::Other => ("UPSCALER ENGINE", "FSR 3.1 + MVFG", theme::ACCENT),
    };

    ui.columns(3, |cols| {
        metric_card(&mut cols[0], "DETECTED GPU", &gpu_label, gpu_col);
        metric_card(
            &mut cols[1],
            "COMPILED SHADERS",
            &format!("{} cached", fmt_num(app.cached_shader_count)),
            if app.cached_shader_count > 100 {
                theme::STATUS_OK
            } else {
                theme::ACCENT
            },
        );
        metric_card(&mut cols[2], drv_title, drv_val, drv_col);
    });

    // 2b. NVIDIA DRS 1-click fix banner (ONLY shown on NVIDIA GPUs when elevation is needed)
    if app.gpu_vendor == GpuVendor::Nvidia
        && let NvHeapState::NeedsElevation | NvHeapState::Warning(_) = &nv_state
    {
        ui.add_space(12.0);
        theme::panel_frame()
            .stroke(Stroke::new(1.0, theme::STATUS_WARN))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("NVIDIA Shader Heap is at default 512 MiB")
                                .strong()
                                .color(theme::STATUS_WARN),
                        );
                        ui.label(theme::small_mono(
                            "One-time fix raises game_pc_native.exe DRS heap (0x001ABC0F) to 2048 MiB to prevent long-session DXGI Device Removed.",
                            theme::TEXT_MUTED,
                        ));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::primary_button(ui, "APPLY 2048 MiB FIX (ADMIN)").clicked() {
                            app.trigger_nv_heap_elevation();
                        }
                    });
                });
            });
    }

    ui.add_space(16.0);

    // 3. One-Click Hardware Presets (NVIDIA RTX + AMD Radeon)
    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::small_mono("HARDWARE PRESETS (NVIDIA RTX & AMD RADEON)", theme::ACCENT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(theme::small_mono(app.cfg.preset.subtitle(), theme::TEXT_MUTED));
            });
        });
        ui.add_space(10.0);

        ui.horizontal_wrapped(|ui| {
            for preset in [
                GpuPreset::Rtx5090,
                GpuPreset::Rtx3090,
                GpuPreset::AmdRx7900,
                GpuPreset::AmdRx7800,
                GpuPreset::HighFps,
                GpuPreset::LowVram8Gb,
            ] {
                let active = app.cfg.preset == preset;
                let btn = egui::Button::new(
                    RichText::new(preset.title())
                        .font(FontId::proportional(12.5))
                        .color(if active { theme::PRIMARY_TEXT } else { theme::TEXT_PRIMARY }),
                )
                .fill(if active { theme::PRIMARY_BG } else { theme::BG_CONTROL })
                .stroke(Stroke::new(
                    1.0,
                    if active { theme::PRIMARY_BORDER } else { theme::BORDER_CONTROL },
                ))
                .corner_radius(CornerRadius::ZERO)
                .min_size(vec2(148.0, 34.0));
                if ui.add(btn).clicked() {
                    app.cfg.apply_preset(preset);
                    let _ = app.cfg.save(&app.runtime_dir);
                    app.set_toast(format!("Applied preset: {}", preset.title()), theme::STATUS_OK);
                }
            }
        });
    });

    ui.add_space(16.0);

    // 4. Live Runtime Log Tail
    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(theme::small_mono("RUNTIME TELEMETRY LOG", theme::TEXT_MUTED));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::label_button(ui, "EXPORT LOGS (.ZIP)").clicked() {
                    app.export_diagnostic_logs();
                }
                ui.add_space(6.0);
                if theme::label_button(ui, "REFRESH LOG").clicked() {
                    app.refresh_log_tail();
                }
            });
        });
        ui.add_space(8.0);
        egui::ScrollArea::vertical()
            .id_salt("overview_log_scroll")
            .max_height(145.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new(&app.log_tail)
                        .font(FontId::monospace(11.0))
                        .color(theme::TEXT_LOG),
                );
            });
    });
}

pub fn render_graphics(ui: &mut Ui, app: &mut YellowstoneApp) {
    section_header(ui, "DISPLAY & SCALING", "Graphics & Upscaler Configuration");

    let mut changed = false;

    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());

        setting_row(ui, "Output Resolution", "Requires restart if changed in-game (F10 Save & Restart)", |ui| {
            let cur_label = format!("{} x {}", app.cfg.width, app.cfg.height);
            egui::ComboBox::from_id_salt("gfx_res")
                .selected_text(cur_label)
                .show_ui(ui, |ui| {
                    for &(w, h, label) in RESOLUTIONS {
                        if ui.selectable_label(app.cfg.width == w && app.cfg.height == h, label).clicked() {
                            app.cfg.width = w;
                            app.cfg.height = h;
                            app.cfg.preset = GpuPreset::Custom;
                            changed = true;
                        }
                    }
                });
        });

        setting_row(ui, "Display Mode", "Borderless Fullscreen recommended for zero-hitch flips", |ui| {
            egui::ComboBox::from_id_salt("gfx_disp")
                .selected_text(app.cfg.display_mode.label())
                .show_ui(ui, |ui| {
                    for m in [DisplayMode::Borderless, DisplayMode::Fullscreen, DisplayMode::Windowed] {
                        if ui.selectable_value(&mut app.cfg.display_mode, m, m.label()).changed() {
                            app.cfg.preset = GpuPreset::Custom;
                            changed = true;
                        }
                    }
                });
        });

        setting_row(ui, "Console Fidelity Profile", "Series X = full RT/LODs · Series S = lean/high-FPS", |ui| {
            egui::ComboBox::from_id_salt("gfx_console")
                .selected_text(app.cfg.console_mode.label())
                .show_ui(ui, |ui| {
                    for m in [ConsoleMode::SeriesX, ConsoleMode::SeriesS] {
                        if ui.selectable_value(&mut app.cfg.console_mode, m, m.label()).changed() {
                            app.cfg.preset = GpuPreset::Custom;
                            changed = true;
                        }
                    }
                });
        });

        setting_row(ui, "Texture Mip Detail", "Drops top mip levels to save VRAM on 8-16 GB cards", |ui| {
            egui::ComboBox::from_id_salt("gfx_profile")
                .selected_text(app.cfg.graphics_profile.label())
                .show_ui(ui, |ui| {
                    for m in [GraphicsProfile::Ultra, GraphicsProfile::High, GraphicsProfile::Medium] {
                        if ui.selectable_value(&mut app.cfg.graphics_profile, m, m.label()).changed() {
                            app.cfg.preset = GpuPreset::Custom;
                            changed = true;
                        }
                    }
                });
        });

        setting_row(ui, "Upscaler Backend", "Auto picks DLSS 4 on NVIDIA RTX and FSR 3.1/4 on AMD Radeon", |ui| {
            egui::ComboBox::from_id_salt("gfx_up_backend")
                .selected_text(app.cfg.upscaler_backend.label())
                .show_ui(ui, |ui| {
                    for b in UpscalerBackend::ALL {
                        if ui.selectable_value(&mut app.cfg.upscaler_backend, b, b.label()).changed() {
                            app.cfg.preset = GpuPreset::Custom;
                            changed = true;
                        }
                    }
                });
        });

        setting_row(ui, "Upscaler Quality", "Switchable live in-game via F10 menu", |ui| {
            egui::ComboBox::from_id_salt("gfx_up_qual")
                .selected_text(app.cfg.upscaler.label())
                .show_ui(ui, |ui| {
                    for m in UpscalerMode::ALL {
                        if ui.selectable_value(&mut app.cfg.upscaler, m, m.label()).changed() {
                            app.cfg.preset = GpuPreset::Custom;
                            changed = true;
                        }
                    }
                });
        });

        if app.gpu_vendor != GpuVendor::Amd {
            setting_row(ui, "NVIDIA DLSS Preset", "M = Transformer v2 sharpest · K = balanced · E = fastest CNN", |ui| {
                egui::ComboBox::from_id_salt("gfx_dlss_preset")
                    .selected_text(app.cfg.dlss_preset.label())
                    .show_ui(ui, |ui| {
                        for p in [DlssPreset::M, DlssPreset::K, DlssPreset::E] {
                            if ui.selectable_value(&mut app.cfg.dlss_preset, p, p.label()).changed() {
                                app.cfg.preset = GpuPreset::Custom;
                                changed = true;
                            }
                        }
                    });
            });
        }

        setting_row(ui, "HDR Sharpening (NIS / RCAS)", "Crispness pass after upscaling (works on NVIDIA & AMD)", |ui| {
            let mut pct = (app.cfg.sharpness * 100.0).round();
            if ui.add(egui::Slider::new(&mut pct, 0.0..=100.0).suffix("%")).changed() {
                app.cfg.sharpness = pct / 100.0;
                changed = true;
            }
        });

        setting_row(ui, "Frame Generation (Opt-In)", "Off by default for pure raw FPS; supports DLSS-FG, FSR 3.1 FG & MVFG", |ui| {
            ui.horizontal(|ui| {
                if app.cfg.frame_gen {
                    egui::ComboBox::from_id_salt("gfx_fg_mult")
                        .width(80.0)
                        .selected_text(format!("{}x", app.cfg.fg_multiplier.clamp(2, 4)))
                        .show_ui(ui, |ui| {
                            for m in [2u32, 3, 4] {
                                if ui.selectable_value(&mut app.cfg.fg_multiplier, m, format!("{m}x")).changed() {
                                    changed = true;
                                }
                            }
                        });
                }
                let fg_lbl = if app.cfg.frame_gen { "Enabled" } else { "Off (Raw FPS)" };
                if ui.checkbox(&mut app.cfg.frame_gen, fg_lbl).changed() {
                    changed = true;
                }
            });
        });

        setting_row(ui, "Frame Generation Backend", "AMD cards automatically use FSR 3.1 FG or MVFG", |ui| {
            egui::ComboBox::from_id_salt("gfx_fg_backend")
                .selected_text(app.cfg.fg_backend.label())
                .show_ui(ui, |ui| {
                    for b in FgBackend::ALL {
                        if ui.selectable_value(&mut app.cfg.fg_backend, b, b.label()).changed() {
                            changed = true;
                        }
                    }
                });
        });

        if app.gpu_vendor != GpuVendor::Amd {
            setting_row(ui, "NVIDIA Reflex", "Off maximizes GPU feed; On/Boost lowers input latency", |ui| {
                egui::ComboBox::from_id_salt("gfx_reflex")
                    .selected_text(app.cfg.reflex.label())
                    .show_ui(ui, |ui| {
                        for r in ReflexMode::ALL {
                            if ui.selectable_value(&mut app.cfg.reflex, r, r.label()).changed() {
                                changed = true;
                            }
                        }
                    });
            });
        }

        setting_row(ui, "Frame Rate Cap", "Target FPS ceiling (when VSync is Off)", |ui| {
            egui::ComboBox::from_id_salt("gfx_fps")
                .selected_text(format!("{} FPS", app.cfg.fps_cap))
                .show_ui(ui, |ui| {
                    for &cap in FPS_CAPS {
                        if ui.selectable_value(&mut app.cfg.fps_cap, cap, format!("{cap} FPS")).changed() {
                            changed = true;
                        }
                    }
                });
        });

        setting_row(ui, "VRAM Cap (MB)", "0 = Automatic; set 20480 on 24 GB or 14336 on 16 GB cards", |ui| {
            let mut gb = app.cfg.vram_cap_mb / 1024;
            let lbl = if gb == 0 { "Auto".to_owned() } else { format!("{gb} GB") };
            egui::ComboBox::from_id_salt("gfx_vram")
                .selected_text(lbl)
                .show_ui(ui, |ui| {
                    for v in [0u32, 10, 12, 14, 16, 20, 24] {
                        let t = if v == 0 { "Auto (Full Card)".to_owned() } else { format!("{v} GB") };
                        if ui.selectable_value(&mut gb, v, t).clicked() {
                            app.cfg.vram_cap_mb = v * 1024;
                            changed = true;
                        }
                    }
                });
        });

        setting_row(ui, "VSync, HUD, Intro & Mods", "F3 toggles HUD; Skip Intro jumps straight past boot splash; mods\\*.dll load into Pause Menu", |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.checkbox(&mut app.cfg.hud_enabled, "Telemetry HUD (F3)").changed() {
                    changed = true;
                }
                if ui.checkbox(&mut app.cfg.skip_intro, "Skip Intro").changed() {
                    changed = true;
                }
                if ui.checkbox(&mut app.cfg.vsync, "VSync").changed() {
                    changed = true;
                }
                if ui.checkbox(&mut app.cfg.mods_enabled, "Load Mods (mods\\)").changed() {
                    changed = true;
                }
            });
        });
        let mods_dir = app.runtime_dir.join("mods");
        let found_mods: Vec<String> = std::fs::read_dir(&mods_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("dll") || ext.eq_ignore_ascii_case("asi")
                    })
            })
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        setting_row(
            ui,
            "Installed Mods",
            if found_mods.is_empty() {
                "Drop .dll or .asi mods into mods\\ to load automatically"
            } else {
                "Active mods loaded into GTA VI's native Pause Menu & gameplay loop"
            },
            |ui| {
                ui.horizontal(|ui| {
                    let summary = if found_mods.is_empty() {
                        "None found".to_owned()
                    } else {
                        found_mods.join(", ")
                    };
                    ui.label(RichText::new(summary).size(12.0).color(theme::TEXT_MUTED));
                    if ui.button("Open mods\\").clicked() {
                        let _ = std::fs::create_dir_all(&mods_dir);
                        let _ = std::process::Command::new("explorer.exe").arg(&mods_dir).spawn();
                    }
                });
            },
        );
    });

    if changed {
        let _ = app.cfg.save(&app.runtime_dir);
    }
}

pub fn render_controls(ui: &mut Ui, app: &mut YellowstoneApp) {
    section_header(ui, "INPUT & IN-GAME PAUSE MENU", "Controllers, Mouse-Look & Hotkeys");

    let mut changed = false;
    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());

        setting_row(ui, "On-Screen Button Prompts", "DualSense USB/BT HID, Xbox XInput, and PC Keyboard supported natively", |ui| {
            egui::ComboBox::from_id_salt("ctrl_prompts")
                .selected_text(app.cfg.prompt_style.label())
                .show_ui(ui, |ui| {
                    for p in PromptStyle::ALL {
                        if ui.selectable_value(&mut app.cfg.prompt_style, p, p.label()).changed() {
                            changed = true;
                        }
                    }
                });
        });

        setting_row(ui, "PC Mouse-Look Sensitivity (F8)", "Also adjustable live in-game inside the F10 Settings Menu", |ui| {
            if ui.add(egui::Slider::new(&mut app.cfg.mouse_sens, 0.2..=3.0).step_by(0.05).suffix("x")).changed() {
                changed = true;
            }
        });
    });

    if changed {
        let _ = app.cfg.save(&app.runtime_dir);
    }

    ui.add_space(16.0);

    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(theme::small_mono("IN-GAME HOTKEY REFERENCE", theme::ACCENT));
        ui.add_space(8.0);

        let rows = [
            ("F10  /  L1 + R1 + Options", "Open Pause & Settings Menu (Live Apply + Save Game & Restart)"),
            ("F3", "Toggle Live Frametime / VRAM / PSO Telemetry HUD"),
            ("F8", "Toggle Native PC Mouse-Look Lock (Esc releases cursor)"),
            ("F6", "Teleport to Active Pause-Map GPS Waypoint"),
            ("F9", "Cycle Curated Open-World Benchmark Locations"),
            ("F11", "Toggle Automated Open-World Benchmark Tour"),
        ];
        for (key, desc) in rows {
            ui.horizontal(|ui| {
                ui.allocate_ui(vec2(230.0, 22.0), |ui| {
                    ui.label(theme::small_mono(key, theme::ACCENT_NAV_TEXT));
                });
                ui.label(
                    RichText::new(desc)
                        .font(FontId::proportional(13.0))
                        .color(theme::TEXT_PRIMARY),
                );
            });
            ui.add_space(4.0);
        }
    });
}

pub fn render_shader_cache(ui: &mut Ui, app: &mut YellowstoneApp) {
    section_header(ui, "GFX10 -> DXIL SM 6.6 PRECOMPILER", "Offline Shader & Pipeline Cache");

    let snap = app.precompile.as_ref().map(|h| h.snapshot());
    let running = app.precompile.as_ref().is_some_and(|h| h.is_running());

    ui.columns(3, |cols| {
        metric_card(
            &mut cols[0],
            "DISK SHADERS",
            &fmt_num(app.cached_shader_count),
            theme::STATUS_OK,
        );
        metric_card(
            &mut cols[1],
            "TARGET ARCH",
            match app.gpu_vendor {
                GpuVendor::Amd => "AMD RDNA DXIL SM 6.6",
                GpuVendor::Nvidia => "NVIDIA DXIL SM 6.6",
                GpuVendor::Other => "PC DXIL SM 6.6",
            },
            theme::ACCENT,
        );
        metric_card(
            &mut cols[2],
            "CACHE FOLDER",
            "pc_storage/shaders",
            theme::TEXT_PRIMARY,
        );
    });

    ui.add_space(16.0);

    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new("Precompile all retail shaders ahead of time for zero-stutter gameplay")
                .font(FontId::proportional(14.0))
                .strong()
                .color(theme::TEXT_PRIMARY),
        );
        ui.add_space(4.0);
        ui.label(theme::small_mono(
            "Reads your retail game folder strictly read-only, translates AMD GFX10 machine code to optimized SM 6.6 DXIL keyed for your exact GPU (NVIDIA or AMD), and saves to pc_storage/shaders.",
            theme::TEXT_MUTED,
        ));
        ui.add_space(14.0);

        if let Some(s) = &snap {
            let frac = if s.files_total > 0 {
                (s.files_done as f32 / s.files_total as f32).clamp(0.0, 1.0)
            } else if s.phase == Phase::Done {
                1.0
            } else {
                0.05
            };
            ui.horizontal(|ui| {
                ui.label(theme::small_mono(&s.status_line, theme::ACCENT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(theme::small_mono(
                        format!("{:.0}% · {:.1}s", frac * 100.0, s.elapsed_secs),
                        theme::TEXT_PRIMARY,
                    ));
                });
            });
            ui.add_space(6.0);
            theme::progress_bar(ui, frac, 6.0);
            ui.add_space(8.0);
            ui.label(theme::small_mono(
                format!(
                    "Files: {}/{}  |  Compiled: {}  |  Already Cached: {}  |  Skipped: {}  |  Current: {}",
                    s.files_done, s.files_total, s.compiled, s.cached, s.skipped, s.current_file
                ),
                theme::TEXT_MUTED,
            ));
            ui.add_space(12.0);
        }

        ui.horizontal(|ui| {
            if running {
                if theme::danger_button(ui, "CANCEL PRECOMPILE").clicked()
                    && let Some(h) = &app.precompile
                {
                    h.cancel();
                }
            } else if theme::primary_button(ui, "PRECOMPILE ALL SHADERS").clicked() {
                app.start_precompile();
            }
            if !running && theme::label_button(ui, "CLEAR SHADER & PSO CACHE").clicked() {
                app.clear_shader_cache();
            }
        });
    });
}

pub fn render_game_files(ui: &mut Ui, app: &mut YellowstoneApp) {
    section_header(ui, "LOCAL INSTALLATION (STRICTLY READ-ONLY)", "Retail Game Folder & Native Binary");

    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(theme::small_mono("RETAIL GAME FOLDER (CONTAINING game_scarlett_master.exe)", theme::ACCENT));
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut app.cfg.game_dir)
                    .desired_width(ui.available_width() - 130.0)
                    .hint_text("Select folder containing game_scarlett_master.exe..."),
            );
            if resp.changed() {
                let _ = app.cfg.save(&app.runtime_dir);
            }
            if theme::label_button(ui, "BROWSE...").clicked()
                && let Some(dir) = rfd::FileDialog::new().pick_folder()
            {
                app.cfg.game_dir = dir.to_string_lossy().into_owned();
                let _ = app.cfg.save(&app.runtime_dir);
            }
        });

        ui.add_space(8.0);
        let retail_ok = app.cfg.retail_exe().is_some();
        ui.label(theme::small_mono(
            if retail_ok {
                "● Verified: game_scarlett_master.exe detected (folder is NEVER modified)"
            } else {
                "● game_scarlett_master.exe not found in selected folder"
            },
            if retail_ok { theme::STATUS_OK } else { theme::STATUS_WARN },
        ));

        ui.add_space(14.0);

        let pstate = app.patch_state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ui.horizontal(|ui| {
            let busy = matches!(pstate, PatchState::Running);
            if busy {
                ui.label(theme::small_mono("Building native PC PE executable & rebinding DLLs...", theme::ACCENT));
            } else if theme::primary_button(ui, "BUILD NATIVE PC BINARY (game_pc_native.exe)").clicked() {
                app.start_binary_setup();
            }
        });
        match pstate {
            PatchState::Success(msg) => {
                ui.add_space(6.0);
                ui.label(theme::small_mono(msg, theme::STATUS_OK));
            }
            PatchState::Failed(err) => {
                ui.add_space(6.0);
                ui.label(theme::small_mono(err, theme::STATUS_ERR));
            }
            _ => {}
        }
    });

    ui.add_space(16.0);

    // Manual Runtime Updater (never auto-updates; keeps game_pc_native.exe, saves & shaders)
    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(theme::small_mono(
            format!("RUNTIME UPDATES (MANUAL · CURRENT {APP_VERSION})"),
            theme::ACCENT,
        ));
        ui.add_space(4.0);
        ui.label(
            RichText::new("Updates yellowstone_pc.dll, launcher, mods, and shader-replace in-place without rebuilding game_pc_native.exe or touching your saves, settings, or shader cache.")
                .size(12.0)
                .color(theme::TEXT_MUTED),
        );
        ui.add_space(10.0);

        let ustate = app.update_state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ui.horizontal_wrapped(|ui| {
            let busy = matches!(ustate, UpdateState::Checking | UpdateState::Updating(_));
            if !busy && theme::label_button(ui, "CHECK FOR UPDATES").clicked() {
                app.check_for_updates();
            }
            match &ustate {
                UpdateState::Idle => {}
                UpdateState::Checking => {
                    ui.label(theme::small_mono("Checking GitHub releases...", theme::ACCENT));
                }
                UpdateState::UpToDate { latest_tag } => {
                    ui.label(theme::small_mono(
                        format!("● Up to date (latest {latest_tag})"),
                        theme::STATUS_OK,
                    ));
                }
                UpdateState::Available(info) => {
                    ui.label(theme::small_mono(
                        format!("● {} ready ({} · {:.1} MB)", info.tag, info.asset_name, info.asset_size_mb),
                        theme::ACCENT,
                    ));
                    if theme::primary_button(ui, "UPDATE NOW (KEEPS SAVES & BINARY)").clicked() {
                        app.apply_available_update(info.clone());
                    }
                    if theme::label_button(ui, "RELEASE NOTES").clicked() {
                        let _ = std::process::Command::new("explorer.exe").arg(&info.html_url).spawn();
                    }
                }
                UpdateState::Updating(msg) => {
                    ui.label(theme::small_mono(msg, theme::ACCENT));
                }
                UpdateState::ReadyToRestart(tag) => {
                    ui.label(theme::small_mono(
                        format!("● Updated to {tag} — restart launcher to finish swap"),
                        theme::STATUS_OK,
                    ));
                    if theme::primary_button(ui, "RESTART LAUNCHER").clicked() {
                        app.restart_into_updated_launcher(ui.ctx());
                    }
                }
                UpdateState::Failed(err) => {
                    ui.label(theme::small_mono(err, theme::STATUS_ERR));
                }
            }
        });
    });

    ui.add_space(16.0);

    // Save Migrator & Backup Utility (Foxhunt / LARP / VIctory / Yellowstone)
    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(theme::small_mono(
            "SAVE MIGRATOR & BACKUPS (FOXHUNT / LARP / YELLOWSTONE)",
            theme::ACCENT,
        ));
        ui.add_space(4.0);
        ui.label(
            RichText::new("Import saves from Foxhunt/LARP (v<N>/manifest) or another Yellowstone folder into pc_storage\\saves. Existing saves are automatically backed up first.")
                .size(12.0)
                .color(theme::TEXT_MUTED),
        );
        ui.add_space(8.0);

        let (cnt, ref names, bytes) = app.local_save_summary;
        let local_summary = if cnt == 0 {
            "Current pc_storage\\saves: empty (no save containers yet)".to_owned()
        } else {
            format!(
                "Current pc_storage\\saves: {cnt} container(s) ({:.1} KB) — {}",
                bytes as f64 / 1024.0,
                names.join(", ")
            )
        };
        ui.label(theme::small_mono(
            local_summary,
            if cnt > 0 { theme::STATUS_OK } else { theme::TEXT_MUTED },
        ));
        ui.add_space(10.0);

        ui.horizontal_wrapped(|ui| {
            if theme::primary_button(ui, "IMPORT FROM FOLDER...").clicked()
                && let Some(dir) = rfd::FileDialog::new().pick_folder()
            {
                app.migrate_saves_from(&dir);
            }
            if theme::label_button(ui, "AUTO-DETECT SAVES").clicked() {
                app.scan_external_saves();
            }
            if theme::label_button(ui, "BACKUP SAVES").clicked() {
                app.backup_saves_now();
            }
            if theme::label_button(ui, "OPEN SAVES FOLDER").clicked() {
                let saves_dir = app.runtime_dir.join("pc_storage").join("saves");
                let _ = std::fs::create_dir_all(&saves_dir);
                let _ = std::process::Command::new("explorer.exe").arg(&saves_dir).spawn();
            }
        });

        if let Some((msg, col)) = &app.save_status {
            ui.add_space(8.0);
            ui.label(theme::small_mono(msg.as_str(), *col));
        }

        if !app.detected_saves.is_empty() {
            ui.add_space(10.0);
            let mut migrate_pick: Option<std::path::PathBuf> = None;
            for src in &app.detected_saves {
                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::small_mono(
                        format!(
                            "[{}] {} container(s) ({:.1} KB) · {}",
                            src.format.label(),
                            src.containers.len(),
                            src.total_bytes as f64 / 1024.0,
                            src.path.display()
                        ),
                        theme::TEXT_PRIMARY,
                    ));
                    if theme::label_button(ui, "MIGRATE").clicked() {
                        migrate_pick = Some(src.path.clone());
                    }
                });
                ui.add_space(4.0);
            }
            if let Some(p) = migrate_pick {
                app.migrate_saves_from(&p);
            }
        }
    });

    ui.add_space(16.0);

    // Runtime Health Checklist (verifying both NVIDIA DLSS and AMD FSR DLLs!)
    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(theme::small_mono("PORTABLE RUNTIME COMPONENTS (NVIDIA + AMD)", theme::ACCENT));
        ui.add_space(8.0);

        let check = |ui: &mut Ui, name: &str, ok: bool, detail: &str| {
            ui.horizontal(|ui| {
                ui.label(theme::small_mono(
                    if ok { "[ OK ]" } else { "[MISS]" },
                    if ok { theme::STATUS_OK } else { theme::STATUS_WARN },
                ));
                ui.allocate_ui(vec2(240.0, 20.0), |ui| {
                    ui.label(RichText::new(name).font(FontId::monospace(12.0)).color(theme::TEXT_PRIMARY));
                });
                ui.label(theme::small_mono(detail, theme::TEXT_MUTED));
            });
            ui.add_space(3.0);
        };

        let rt = &app.runtime_dir;
        check(ui, "yellowstone_pc.dll", rt.join("yellowstone_pc.dll").is_file(), "Unified native PC D3D12 + GFX10->DXIL + audio runtime");
        check(ui, "game_pc_native.exe", rt.join("game_pc_native.exe").is_file(), "Locally built native Windows PC executable (zero retail edits)");
        check(ui, "yellowstone_recomp_cli.exe", rt.join("yellowstone_recomp_cli.exe").is_file(), "Offline PE port & DLL rebinder");
        check(
            ui,
            "fsr/amd_fidelityfx_loader_dx12.dll",
            rt.join("fsr").join("amd_fidelityfx_loader_dx12.dll").is_file(),
            "AMD FidelityFX FSR 3.1 / FSR 4 Upscaler + Frame Generation",
        );
        check(
            ui,
            "dlss/nvngx_dlss.dll",
            rt.join("dlss").join("nvngx_dlss.dll").is_file(),
            "NVIDIA DLSS 4 Super Resolution + Frame Generation",
        );
        check(
            ui,
            "shader-replace/",
            Path::new(&rt.join("shader-replace")).is_dir(),
            "DXR 1.1 RT Core & shader optimizations",
        );
    });
}

pub fn render_about(ui: &mut Ui, app: &YellowstoneApp) {
    section_header(ui, "YELLOWSTONE NATIVE PC PORT", "Architecture & Hardware Support");

    theme::panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            fox_logo::widget(ui, 64.0, true);
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("Yellowstone — Direct Native PC Port")
                        .font(FontId::proportional(18.0))
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.label(theme::small_mono(
                    format!("Renderer: {}  |  GPU: {}", app.adapter_info, app.gpu_short_display()),
                    theme::ACCENT,
                ));
                ui.label(theme::small_mono(
                    "Portable x86-64-v3 (AVX2) · Zero Game Files · NVIDIA RTX & AMD Radeon RDNA2/3/4",
                    theme::TEXT_MUTED,
                ));
            });
        });

        ui.add_space(14.0);
        let bullets = [
            "Direct Native PC PE Execution: game_pc_native.exe executes natively on Windows x64 with zero console emulator.",
            "Universal GPU Support: Native DirectX 12 + DXR 1.1 on both AMD Radeon (RX 6000/7000/9000 with FSR 3.1/4 & FSR FG) and NVIDIA RTX (DLSS 4 & DLSS-FG), plus vendor-neutral MVFG & HDR sharpening.",
            "Bit-Exact GFX10 -> DXIL SM 6.6 Compiler: Static shader translation with LICM, entry binding hoisting, prefix mask narrowing, and scalar-to-vector rawBufferLoad coalescing.",
            "Dual-CCD / E-Core PSO Isolation: Background shader compilers automatically bind off the gaming V-Cache / P-core cluster.",
            "In-Game Pause & Settings Menu (F10 / L1+R1+Options): Adjust upscaler, quality, sharpness, frame gen, HUD, and sensitivity live; restart-required changes flush & back up your save files and automatically relaunch the game.",
            "100% Portable Saves & Caches: All saves, backups, shader caches, and configs store inside pc_storage/ beside the launcher.",
        ];
        for b in bullets {
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::small_mono("•", theme::ACCENT));
                ui.label(RichText::new(b).font(FontId::proportional(13.0)).color(theme::TEXT_LOG));
            });
            ui.add_space(4.0);
        }
    });
}
