use crate::engine::{
    format_bytes, spawn_engine_worker, state_path_for_config, AppConfig, AppStatus,
    DashboardSnapshot, EngineCommand, EngineHandle, LogLevel,
};
use crate::gpu_driver::AmdGpuLimitMode;
use crate::safety::SafetyGuard;
use crate::startup;
use crate::tray::TrayController;
use crate::win_api;
use anyhow::{anyhow, Result};
use eframe::egui::{
    self, style::WidgetVisuals, Color32, FontData, FontDefinitions, FontFamily, RichText,
    Rounding, Stroke, TextureHandle, Vec2,
};
use image::imageops::FilterType;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub const WINDOW_TITLE: &str = "WinOpti — Resource Optimizer";
const LOGO_JPG: &[u8] = include_bytes!("../assets/winopti_logo.jpg");

/// Centralized WinOpti color tokens (deep navy surfaces + cyan/mint accents, >=4.5:1 text contrast).
mod theme {
    use eframe::egui::Color32;

    pub const BG_CANVAS: Color32 = Color32::from_rgb(11, 18, 32);        // #0B1220
    pub const BG_HEADER: Color32 = Color32::from_rgb(16, 25, 43);        // #10192B
    pub const BG_SURFACE: Color32 = Color32::from_rgb(21, 33, 54);       // #152136
    pub const BG_SURFACE_ALT: Color32 = Color32::from_rgb(27, 42, 68);   // #1B2A44
    pub const BG_HOVER: Color32 = Color32::from_rgb(35, 54, 87);         // #233657
    pub const BG_TERMINAL: Color32 = Color32::from_rgb(8, 13, 23);       // #080D17
    pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(36, 54, 86);    // #243656
    pub const BORDER_STRONG: Color32 = Color32::from_rgb(56, 82, 128);   // #385280

    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 249);  // #F1F5F9
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(148, 163, 184);// #94A3B8
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(100, 116, 139);    // #64748B

    pub const CYAN: Color32 = Color32::from_rgb(34, 211, 238);           // #22D3EE
    pub const MINT: Color32 = Color32::from_rgb(52, 211, 153);           // #34D399
    pub const EMERALD_CTA: Color32 = Color32::from_rgb(5, 150, 105);     // #059669
    pub const PURPLE: Color32 = Color32::from_rgb(167, 139, 250);        // #A78BFA
    pub const AMBER: Color32 = Color32::from_rgb(251, 191, 36);          // #FBBF24
    pub const AMBER_DARK: Color32 = Color32::from_rgb(180, 83, 9);       // #B45309
    pub const ROSE: Color32 = Color32::from_rgb(251, 113, 133);          // #FB7185
    pub const ROSE_CTA: Color32 = Color32::from_rgb(190, 18, 60);        // #BE123C
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactTab {
    Apps,
    Settings,
    Log,
}

/// Decode the embedded JPEG logo, crop the centered rounded-square emblem above the text,
/// and return RGBA bytes at the requested square resolution.
pub fn load_logo_icon_rgba(size: u32) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory(LOGO_JPG).ok()?;
    let (w, h) = (img.width(), img.height());
    let crop_x = (w as f32 * 0.24) as u32;
    let crop_y = (h as f32 * 0.18) as u32;
    let crop_w = ((w as f32 * 0.52) as u32).max(1).min(w - crop_x);
    let crop_h = ((h as f32 * 0.52) as u32).max(1).min(h - crop_y);
    let cropped = img.crop_imm(crop_x, crop_y, crop_w, crop_h);
    let resized = cropped.resize_exact(size, size, FilterType::Triangle);
    let rgba = resized.to_rgba8();
    Some((rgba.into_raw(), size, size))
}

pub fn run_gui(config_path: PathBuf) -> Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_inner_size([460.0, 560.0])
        .with_min_inner_size([420.0, 480.0]);

    if let Some((rgba, width, height)) = load_logo_icon_rgba(64) {
        viewport = viewport.with_icon(Arc::new(egui::IconData {
            rgba,
            width,
            height,
        }));
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        WINDOW_TITLE,
        native_options,
        Box::new(move |cc| Ok(Box::new(WinOptiApp::new(cc, config_path)))),
    )
    .map_err(|err| anyhow!("Failed to start native GUI: {err}"))
}

struct WinOptiApp {
    config_path: PathBuf,
    config: AppConfig,
    engine: EngineHandle,
    logo_texture: Option<TextureHandle>,
    tray: Option<TrayController>,
    window_hwnd: Arc<AtomicIsize>,
    window_visible: Arc<AtomicBool>,
    start_with_windows: bool,
    active_tab: CompactTab,
    new_target_input: String,
    auto_scroll: bool,
    force_quit: Arc<AtomicBool>,
    notice: Option<(String, Color32, Instant)>,
}

impl WinOptiApp {
    fn new(cc: &eframe::CreationContext<'_>, config_path: PathBuf) -> Self {
        configure_fonts_and_theme(&cc.egui_ctx);

        let logo_texture = load_logo_icon_rgba(96).map(|(rgba, w, h)| {
            let color_image =
                egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            cc.egui_ctx
                .load_texture("winopti_logo", color_image, egui::TextureOptions::LINEAR)
        });

        let config = AppConfig::load_or_default(&config_path).unwrap_or_default();
        let state_path = state_path_for_config(&config_path);
        let start_with_windows = startup::is_startup_enabled();
        let window_visible = Arc::new(AtomicBool::new(true));
        let repaint_visible = Arc::clone(&window_visible);
        let repaint_ctx = cc.egui_ctx.clone();
        let engine = spawn_engine_worker(
            state_path,
            config.clone(),
            Box::new(move || {
                if repaint_visible.load(Ordering::Relaxed) {
                    repaint_ctx.request_repaint();
                }
            }),
        );

        let window_hwnd = Arc::new(AtomicIsize::new(0));
        let force_quit = Arc::new(AtomicBool::new(false));
        let tray = TrayController::new(
            cc.egui_ctx.clone(),
            Arc::clone(&window_hwnd),
            Arc::clone(&window_visible),
            WINDOW_TITLE,
            Arc::clone(&force_quit),
            engine.dispatcher(),
            engine.snapshot_arc(),
        )
        .ok();

        Self {
            config_path,
            config,
            engine,
            logo_texture,
            tray,
            window_hwnd,
            window_visible,
            start_with_windows,
            active_tab: CompactTab::Apps,
            new_target_input: String::new(),
            auto_scroll: true,
            force_quit,
            notice: None,
        }
    }

    fn set_notice(&mut self, msg: impl Into<String>, color: Color32) {
        self.notice = Some((msg.into(), color, Instant::now()));
    }

    fn start_engine(&mut self) {
        if !self.config.first_run_completed {
            self.config.first_run_completed = true;
            let _ = self.config.save(&self.config_path);
        }
        self.engine.send(EngineCommand::Start(self.config.clone()));
    }

    fn add_target(&mut self, raw_name: &str) {
        let mut name = raw_name.trim().to_string();
        if name.is_empty() {
            return;
        }
        if !name.contains('.') {
            name.push_str(".exe");
        }
        if SafetyGuard::is_denylisted(&name) {
            self.set_notice(
                format!("Từ chối '{name}': được bảo vệ bởi SafetyGuard."),
                theme::AMBER,
            );
            return;
        }
        self.config
            .excluded_targets
            .retain(|e| !e.eq_ignore_ascii_case(&name));
        if !self
            .config
            .targets
            .iter()
            .any(|t| t.eq_ignore_ascii_case(&name))
        {
            self.config.targets.push(name.clone());
        }
        self.engine
            .send(EngineCommand::UpdateConfig(self.config.clone()));
        self.set_notice(format!("Đã thêm '{name}' vào danh sách tối ưu."), theme::MINT);
    }

    fn exclude_target(&mut self, exe_name: &str) {
        self.config
            .targets
            .retain(|t| !t.eq_ignore_ascii_case(exe_name));
        if !self
            .config
            .excluded_targets
            .iter()
            .any(|e| e.eq_ignore_ascii_case(exe_name))
        {
            self.config.excluded_targets.push(exe_name.to_string());
        }
        self.engine
            .send(EngineCommand::UpdateConfig(self.config.clone()));
        self.set_notice(format!("Đã chừa '{exe_name}'."), theme::AMBER);
    }

    fn unexclude_target(&mut self, exe_name: &str) {
        self.config
            .excluded_targets
            .retain(|e| !e.eq_ignore_ascii_case(exe_name));
        self.engine
            .send(EngineCommand::UpdateConfig(self.config.clone()));
    }

    fn draw_header(&mut self, ui: &mut egui::Ui, snap: &DashboardSnapshot, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if let Some(tex) = &self.logo_texture {
                ui.add(
                    egui::Image::new((tex.id(), Vec2::splat(28.0)))
                        .rounding(Rounding::same(6.0)),
                );
                ui.add_space(4.0);
            }

            ui.spacing_mut().item_spacing.x = 0.0;
            ui.label(
                RichText::new("Win")
                    .strong()
                    .size(16.5)
                    .color(theme::TEXT_PRIMARY),
            );
            ui.label(RichText::new("Opti").strong().size(16.5).color(theme::CYAN));
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.add_space(8.0);

            if snap.running {
                status_pill(ui, "CHẠY", theme::MINT, true);
            } else {
                status_pill(ui, "DỪNG", theme::TEXT_SECONDARY, false);
            }

            if snap.is_elevated {
                status_pill(ui, "Admin", theme::MINT, false);
            } else {
                status_pill(ui, "User", theme::TEXT_MUTED, false);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new("Thoát").size(11.0).color(theme::ROSE))
                            .fill(theme::ROSE.linear_multiply(0.12))
                            .stroke(Stroke::new(1.0_f32, theme::ROSE.linear_multiply(0.4)))
                            .rounding(Rounding::same(5.0))
                            .min_size(Vec2::new(48.0, 24.0)),
                    )
                    .on_hover_text("Tắt hẳn WinOpti và khôi phục toàn bộ tiến trình")
                    .clicked()
                {
                    self.force_quit.store(true, Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }

    fn draw_monitor_card(&self, ui: &mut egui::Ui, snap: &DashboardSnapshot) {
        egui::Frame::none()
            .fill(theme::BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
            .rounding(Rounding::same(8.0))
            .inner_margin(egui::Margin::symmetric(12.0, 10.0))
            .show(ui, |ui| {
                // RAM Progress Row
                let ram_frac = if snap.sys_ram_total_bytes > 0 {
                    (snap.sys_ram_load_pct as f32 / 100.0).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let ram_color = if snap.sys_ram_load_pct >= 85 {
                    theme::ROSE
                } else if snap.sys_ram_load_pct >= 70 {
                    theme::AMBER
                } else {
                    theme::MINT
                };
                let ram_label = if snap.sys_ram_total_bytes > 0 {
                    format!(
                        "{} / {} ({}%)",
                        format_bytes(snap.sys_ram_used_bytes as i64),
                        format_bytes(snap.sys_ram_total_bytes as i64),
                        snap.sys_ram_load_pct
                    )
                } else {
                    "-".to_string()
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new("RAM").strong().size(12.0).color(theme::TEXT_SECONDARY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(ram_label).strong().size(12.0).color(ram_color));
                    });
                });
                progress_bar(ui, ram_frac, ram_color);

                ui.add_space(7.0);

                // CPU Progress Row
                let cpu_frac = (snap.sys_cpu_percent / 100.0).clamp(0.0, 1.0);
                let cpu_color = if snap.sys_cpu_percent >= 85.0 {
                    theme::ROSE
                } else {
                    theme::CYAN
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new("CPU").strong().size(12.0).color(theme::TEXT_SECONDARY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{:.1}%", snap.sys_cpu_percent))
                                .strong()
                                .size(12.0)
                                .color(cpu_color),
                        );
                    });
                });
                progress_bar(ui, cpu_frac, cpu_color);

                ui.add_space(7.0);

                // Compact Summary Strip
                let total_freed =
                    snap.total_ram_saved_bytes.max(0) + snap.total_ram_cleaned_bytes.max(0);
                let wake_txt = match snap.last_wake_ms {
                    Some(ms) => format!("{ms:.1} ms"),
                    None => "-".to_string(),
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Đang tối ưu: {} proc  ·  Đã giảm: {}  ·  Wake: {}",
                            snap.total_managed_procs,
                            format_bytes(total_freed),
                            wake_txt
                        ))
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                    );
                });
            });
    }

    fn draw_action_bar(&mut self, ui: &mut egui::Ui, snap: &DashboardSnapshot) {
        ui.columns(3, |cols| {
            let w = cols[0].available_width();
            if snap.running {
                if cols[0]
                    .add(
                        egui::Button::new(
                            RichText::new("Dừng tối ưu")
                                .color(Color32::WHITE)
                                .strong()
                                .size(12.5),
                        )
                        .fill(theme::ROSE_CTA)
                        .stroke(Stroke::new(1.0_f32, theme::ROSE.linear_multiply(0.5)))
                        .min_size(Vec2::new(w, 32.0)),
                    )
                    .clicked()
                {
                    self.engine.send(EngineCommand::Stop);
                    self.set_notice("Đang dừng và khôi phục tiến trình...", theme::AMBER);
                }
            } else if cols[0]
                .add(
                    egui::Button::new(
                        RichText::new("Bắt đầu")
                            .color(Color32::WHITE)
                            .strong()
                            .size(12.5),
                    )
                    .fill(theme::EMERALD_CTA)
                    .stroke(Stroke::new(1.0_f32, theme::MINT.linear_multiply(0.5)))
                    .min_size(Vec2::new(w, 32.0)),
                )
                .clicked()
            {
                self.start_engine();
                self.set_notice("Đã bật tối ưu + dọn RAM.", theme::MINT);
            }

            let w1 = cols[1].available_width();
            if cols[1]
                .add(
                    egui::Button::new(
                        RichText::new("Dọn RAM ngay")
                            .color(theme::CYAN)
                            .strong()
                            .size(12.5),
                    )
                    .fill(theme::CYAN.linear_multiply(0.15))
                    .stroke(Stroke::new(1.0_f32, theme::CYAN.linear_multiply(0.5)))
                    .min_size(Vec2::new(w1, 32.0)),
                )
                .clicked()
            {
                self.engine.send(EngineCommand::CleanRamNow);
                self.set_notice("Đang dọn RAM hệ thống...", theme::CYAN);
            }

            let w2 = cols[2].available_width();
            if cols[2]
                .add(
                    egui::Button::new(
                        RichText::new("Khôi phục")
                            .color(theme::AMBER)
                            .strong()
                            .size(12.5),
                    )
                    .fill(theme::AMBER_DARK.linear_multiply(0.32))
                    .stroke(Stroke::new(1.0_f32, theme::AMBER.linear_multiply(0.5)))
                    .min_size(Vec2::new(w2, 32.0)),
                )
                .on_hover_text("Trả lại trạng thái bình thường cho toàn bộ app đang tối ưu")
                .clicked()
            {
                self.engine.send(EngineCommand::RecoverAll);
                self.set_notice("Đã gửi lệnh khôi phục toàn bộ app.", theme::AMBER);
            }
        });

        if let Some((msg, color, created)) = &self.notice {
            if created.elapsed().as_secs() < 5 {
                ui.add_space(6.0);
                egui::Frame::none()
                    .fill(color.linear_multiply(0.12))
                    .stroke(Stroke::new(1.0_f32, color.linear_multiply(0.45)))
                    .rounding(Rounding::same(5.0))
                    .inner_margin(egui::Margin::symmetric(8.0, 4.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(msg).color(*color).size(11.5));
                    });
            }
        }
    }

    fn draw_tabs(&mut self, ui: &mut egui::Ui, snap: &DashboardSnapshot) {
        let managed_count = snap
            .targets
            .iter()
            .filter(|t| t.mode.is_some())
            .count();
        ui.horizontal(|ui| {
            tab_button(
                ui,
                &mut self.active_tab,
                CompactTab::Apps,
                &format!("Ứng dụng ({managed_count}/{})", snap.targets.len()),
            );
            tab_button(ui, &mut self.active_tab, CompactTab::Settings, "Cài đặt");
            tab_button(
                ui,
                &mut self.active_tab,
                CompactTab::Log,
                &format!("Log ({})", snap.logs.len()),
            );
        });
    }

    fn draw_apps_tab(&mut self, ui: &mut egui::Ui, snap: &DashboardSnapshot) {
        let mut pending_wake: Option<String> = None;
        let mut pending_exclude: Option<String> = None;
        let mut pending_unexclude: Option<String> = None;

        if !self.config.excluded_targets.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Đang chừa:")
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                );
                for excl in &self.config.excluded_targets {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("{excl} x"))
                                    .size(10.5)
                                    .color(theme::AMBER),
                            )
                            .fill(theme::AMBER.linear_multiply(0.12))
                            .stroke(Stroke::new(1.0_f32, theme::AMBER.linear_multiply(0.4)))
                            .rounding(Rounding::same(4.0)),
                        )
                        .clicked()
                    {
                        pending_unexclude = Some(excl.clone());
                    }
                }
            });
            ui.add_space(4.0);
        }

        egui::Frame::none()
            .fill(theme::BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
            .rounding(Rounding::same(8.0))
            .inner_margin(egui::Margin::same(8.0))
            .show(ui, |ui| {
                let list_h = (ui.available_height() - 36.0).max(120.0);
                egui::ScrollArea::vertical()
                    .id_salt("compact_apps_scroll")
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if snap.targets.is_empty() {
                            ui.label(
                                RichText::new(
                                    "Chưa có app nào trong danh sách. Hãy bật 'Tự tối ưu mọi app' trong Cài đặt.",
                                )
                                .size(12.0)
                                .color(theme::TEXT_SECONDARY),
                            );
                        } else {
                            egui::Grid::new("compact_apps_grid")
                                .num_columns(4)
                                .spacing([8.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for row in &snap.targets {
                                        ui.label(
                                            RichText::new(&row.exe_name)
                                                .size(12.0)
                                                .strong()
                                                .color(theme::TEXT_PRIMARY),
                                        );

                                        let (st, sc, dot) = format_status(&row.status);
                                        status_pill(ui, &st, sc, dot);

                                        let ram_col = if row.ram_saved_bytes > 0 && row.mode.is_some()
                                        {
                                            RichText::new(format!(
                                                "-{}",
                                                format_bytes(row.ram_saved_bytes)
                                            ))
                                            .size(11.5)
                                            .color(theme::MINT)
                                        } else {
                                            RichText::new(format_bytes(
                                                row.ram_current_bytes as i64,
                                            ))
                                            .size(11.5)
                                            .color(theme::TEXT_SECONDARY)
                                        };
                                        ui.label(ram_col);

                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0;
                                            if row.mode.is_some()
                                                && tinted_action_btn(
                                                    ui,
                                                    "Wake",
                                                    theme::MINT,
                                                    true,
                                                )
                                                .clicked()
                                            {
                                                pending_wake = Some(row.exe_name.clone());
                                            }
                                            if tinted_action_btn(ui, "Chừa", theme::AMBER, true)
                                                .on_hover_text("Không tự tối ưu app này")
                                                .clicked()
                                            {
                                                pending_exclude = Some(row.exe_name.clone());
                                            }
                                        });
                                        ui.end_row();
                                    }
                                });
                        }
                    });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.new_target_input)
                            .hint_text("Thêm riêng (vd: notepad.exe)")
                            .desired_width(ui.available_width() - 78.0),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("+ Thêm").clicked() || enter {
                        let txt = self.new_target_input.clone();
                        self.add_target(&txt);
                        self.new_target_input.clear();
                    }
                });
            });

        if let Some(exe) = pending_wake {
            self.engine.send(EngineCommand::ManualWake { exe_name: exe });
        }
        if let Some(exe) = pending_exclude {
            self.exclude_target(&exe);
        }
        if let Some(exe) = pending_unexclude {
            self.unexclude_target(&exe);
        }
    }

    fn draw_settings_tab(&mut self, ui: &mut egui::Ui, snap: &DashboardSnapshot) {
        let mut changed = false;
        egui::Frame::none()
            .fill(theme::BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
            .rounding(Rounding::same(8.0))
            .inner_margin(egui::Margin::same(12.0))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("compact_settings_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        changed |= ui
                            .checkbox(
                                &mut self.config.auto_optimize_all,
                                "Tự tối ưu mọi app đang chạy & mới mở (Soft Nap Max 6 tầng)",
                            )
                            .on_hover_text("Áp dụng 6 tầng: EcoQoS + Timer Coalescing, CPU Idle, RAM Very Low, I/O Very Low, GPU Priority Idle (D3DKMT) và cắt Working Set. Khôi phục < 1 ms khi quay lại.")
                            .changed();

                        changed |= ui
                            .checkbox(
                                &mut self.config.auto_start_engine,
                                "Tự động chạy tối ưu ngay khi mở WinOpti",
                            )
                            .changed();

                        changed |= ui
                            .checkbox(
                                &mut self.config.minimize_to_tray,
                                "Thu nhỏ chạy ngầm dưới khay hệ thống khi bấm X",
                            )
                            .changed();

                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Thời gian chờ nền (giây):")
                                    .color(theme::TEXT_SECONDARY),
                            );
                            let mut idle = self.config.idle_seconds as u32;
                            if ui
                                .add(egui::DragValue::new(&mut idle).range(3..=600).speed(1))
                                .changed()
                            {
                                self.config.idle_seconds = idle as u64;
                                changed = true;
                            }
                        });

                        changed |= ui
                            .checkbox(&mut self.config.skip_audio_playing, "Chừa app đang phát âm thanh")
                            .changed();
                        changed |= ui
                            .checkbox(&mut self.config.trim_memory, "Cắt RAM Working Set + Re-trim")
                            .changed();
                        changed |= ui
                            .checkbox(&mut self.config.enable_watchdog, "Bật Watchdog an toàn")
                            .changed();

                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);

                        let gpu_color = if snap.gpu_driver_active {
                            theme::MINT
                        } else if snap.gpu_driver_supported {
                            theme::CYAN
                        } else {
                            theme::TEXT_MUTED
                        };
                        let gpu_label = if snap.gpu_driver_summary.is_empty() {
                            "Đang dò GPU driver...".to_string()
                        } else {
                            format!("GPU: {}", snap.gpu_driver_summary)
                        };
                        ui.label(RichText::new(gpu_label).size(11.5).color(gpu_color));

                        ui.add_enabled_ui(snap.gpu_driver_supported, |ui| {
                            ui.horizontal(|ui| {
                                changed |= ui
                                    .checkbox(
                                        &mut self.config.gpu_driver_fps_limit_enabled,
                                        "Giới hạn FPS nền Driver:",
                                    )
                                    .on_hover_text(
                                        "Tự nhận diện GPU: bật Background Max FPS trên NVIDIA (NVAPI) hoặc Radeon Chill MinFPS trên AMD (ADLX), tự trả về mặc định khi dừng.",
                                    )
                                    .changed();
                                let mut bg_fps = self.config.gpu_driver_bg_fps.clamp(20, 60);
                                let fps_resp = ui.add(
                                    egui::DragValue::new(&mut bg_fps).range(20..=60).speed(1),
                                );
                                self.config.gpu_driver_bg_fps = bg_fps;
                                if fps_resp.drag_stopped()
                                    || fps_resp.lost_focus()
                                    || (fps_resp.changed() && !fps_resp.dragged())
                                {
                                    changed = true;
                                }
                                ui.label(RichText::new("FPS").color(theme::TEXT_SECONDARY));
                            });

                            if snap.gpu_driver_amd_frtc_supported {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Chế độ AMD:")
                                            .size(11.0)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                    changed |= ui
                                        .radio_value(
                                            &mut self.config.amd_gpu_limit_mode,
                                            AmdGpuLimitMode::Chill,
                                            "Radeon Chill",
                                        )
                                        .on_hover_text(
                                            "Tự hạ FPS khi không chạm chuột/phím (hợp game hỗ trợ Chill).",
                                        )
                                        .changed();
                                    changed |= ui
                                        .radio_value(
                                            &mut self.config.amd_gpu_limit_mode,
                                            AmdGpuLimitMode::FrtcDynamic,
                                            "FRTC động (Alt+Tab)",
                                        )
                                        .on_hover_text(
                                            "Tự khóa trần FPS driver khi Alt+Tab sang trình duyệt/desktop và mở lại ngay khi quay về game.",
                                        )
                                        .changed();
                                    if snap.gpu_driver_frtc_engaged {
                                        ui.label(
                                            RichText::new("• Đang khóa")
                                                .size(10.5)
                                                .color(theme::MINT),
                                        );
                                    }
                                });
                            }
                        });

                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);

                        ui.horizontal(|ui| {
                            changed |= ui
                                .checkbox(&mut self.config.auto_clean_ram_enabled, "Tự dọn RAM mỗi")
                                .changed();
                            let mut mins = self.config.auto_clean_ram_interval_mins.clamp(1, 240) as u32;
                            let mins_resp =
                                ui.add(egui::DragValue::new(&mut mins).range(1..=240).speed(1));
                            self.config.auto_clean_ram_interval_mins = mins as u64;
                            if mins_resp.drag_stopped()
                                || mins_resp.lost_focus()
                                || (mins_resp.changed() && !mins_resp.dragged())
                            {
                                changed = true;
                            }
                            ui.label(RichText::new("phút").color(theme::TEXT_SECONDARY));
                            if let Some(secs) = snap.next_ram_clean_secs {
                                ui.label(
                                    RichText::new(format!("({}m {:02}s)", secs / 60, secs % 60))
                                        .size(11.0)
                                        .color(theme::CYAN),
                                );
                            }
                        });
                        if self.config.auto_clean_ram_enabled {
                            if snap.auto_ram_clean_count > 0 {
                                let last_t = snap
                                    .last_auto_ram_clean_time
                                    .as_deref()
                                    .unwrap_or("-");
                                ui.label(
                                    RichText::new(format!(
                                        "   Đã tự dọn {} lần • Gần nhất: {last_t}",
                                        snap.auto_ram_clean_count
                                    ))
                                    .size(11.0)
                                    .color(theme::MINT),
                                );
                            } else {
                                ui.label(
                                    RichText::new("   Đang đếm ngược cho lần tự dọn đầu tiên...")
                                        .size(11.0)
                                        .color(theme::TEXT_MUTED),
                                );
                            }
                        }

                        let mut startup_checked = self.start_with_windows;
                        if ui
                            .checkbox(
                                &mut startup_checked,
                                "Khởi động cùng Windows (Admin, không popup UAC)",
                            )
                            .changed()
                        {
                            match startup::set_startup_enabled(startup_checked, &self.config_path) {
                                Ok(()) => {
                                    self.start_with_windows = startup_checked;
                                    self.set_notice(
                                        if startup_checked {
                                            "Đã bật khởi động cùng Windows (Task Scheduler)."
                                        } else {
                                            "Đã tắt khởi động cùng Windows."
                                        },
                                        theme::MINT,
                                    );
                                }
                                Err(err) => {
                                    self.set_notice(format!("Lỗi Startup: {err}"), theme::ROSE);
                                }
                            }
                        }

                        ui.add_space(10.0);
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Lưu cài đặt (config.toml)")
                                        .color(theme::TEXT_PRIMARY),
                                )
                                .fill(theme::BG_SURFACE_ALT)
                                .stroke(Stroke::new(1.0_f32, theme::BORDER_STRONG))
                                .min_size(Vec2::new(ui.available_width(), 30.0)),
                            )
                            .clicked()
                        {
                            match self.config.save(&self.config_path) {
                                Ok(()) => self.set_notice("Đã lưu config.toml.", theme::MINT),
                                Err(err) => self.set_notice(format!("Lỗi lưu: {err}"), theme::ROSE),
                            }
                        }
                    });
            });

        if changed {
            self.engine
                .send(EngineCommand::UpdateConfig(self.config.clone()));
            let _ = self.config.save(&self.config_path);
        }
    }

    fn draw_log_tab(&mut self, ui: &mut egui::Ui, snap: &DashboardSnapshot, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.auto_scroll, "Auto-scroll");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Xóa").clicked() {
                    self.engine.send(EngineCommand::ClearLogs);
                }
                if ui.small_button("Copy").clicked() {
                    let all_text: String = snap
                        .logs
                        .iter()
                        .map(|e| format!("[{}] {}", e.timestamp, e.message))
                        .collect::<Vec<_>>()
                        .join("\n");
                    ctx.copy_text(all_text);
                    self.set_notice("Đã copy log.", theme::CYAN);
                }
            });
        });
        ui.add_space(4.0);

        egui::Frame::none()
            .fill(theme::BG_TERMINAL)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
            .rounding(Rounding::same(8.0))
            .inner_margin(egui::Margin::same(8.0))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("compact_logs_scroll")
                    .auto_shrink([false, false])
                    .stick_to_bottom(self.auto_scroll)
                    .show(ui, |ui| {
                        for entry in &snap.logs {
                            let color = match entry.level {
                                LogLevel::Optimize => theme::CYAN,
                                LogLevel::Wake => theme::MINT,
                                LogLevel::AudioGuard => theme::AMBER,
                                LogLevel::Safety => Color32::from_rgb(253, 186, 116),
                                LogLevel::Error => theme::ROSE,
                                LogLevel::Info => theme::TEXT_SECONDARY,
                            };
                            ui.label(
                                RichText::new(format!("[{}] {}", entry.timestamp, entry.message))
                                    .monospace()
                                    .size(11.0)
                                    .color(color),
                            );
                        }
                    });
            });
    }
}

impl eframe::App for WinOptiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.window_hwnd.load(Ordering::Relaxed) == 0 {
            if let Some(hwnd) = win_api::find_window_by_title(WINDOW_TITLE) {
                self.window_hwnd.store(hwnd, Ordering::Relaxed);
            }
        }

        let snap = self.engine.snapshot();

        // Minimize cleanly to Windows System Tray (Hidden Icons) when user clicks X.
        if ctx.input(|i| i.viewport().close_requested())
            && !self.force_quit.load(Ordering::SeqCst)
            && self.config.minimize_to_tray
            && self.tray.is_some()
        {
            self.window_visible.store(false, Ordering::Relaxed);
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        egui::TopBottomPanel::top("compact_header")
            .frame(
                egui::Frame::none()
                    .fill(theme::BG_HEADER)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| {
                self.draw_header(ui, &snap, ctx);
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(theme::BG_CANVAS)
                    .inner_margin(egui::Margin::symmetric(12.0, 10.0)),
            )
            .show(ctx, |ui| {
                self.draw_monitor_card(ui, &snap);
                ui.add_space(8.0);
                self.draw_action_bar(ui, &snap);
                ui.add_space(10.0);
                self.draw_tabs(ui, &snap);
                ui.add_space(6.0);

                match self.active_tab {
                    CompactTab::Apps => self.draw_apps_tab(ui, &snap),
                    CompactTab::Settings => self.draw_settings_tab(ui, &snap),
                    CompactTab::Log => self.draw_log_tab(ui, &snap, ctx),
                }
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.engine.shutdown_and_join();
    }
}

fn progress_bar(ui: &mut egui::Ui, fraction: f32, color: Color32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 8.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, Rounding::same(4.0), theme::BG_TERMINAL);
    if fraction > 0.0 {
        let mut fill_rect = rect;
        fill_rect.set_width((rect.width() * fraction).max(4.0));
        painter.rect_filled(fill_rect, Rounding::same(4.0), color);
    }
}

fn tab_button(ui: &mut egui::Ui, current: &mut CompactTab, target: CompactTab, label: &str) {
    let selected = *current == target;
    let (fill, stroke, text_col) = if selected {
        (
            theme::CYAN.linear_multiply(0.18),
            Stroke::new(1.0_f32, theme::CYAN.linear_multiply(0.6)),
            theme::CYAN,
        )
    } else {
        (
            theme::BG_SURFACE,
            Stroke::new(1.0_f32, theme::BORDER_SUBTLE),
            theme::TEXT_SECONDARY,
        )
    };
    if ui
        .add(
            egui::Button::new(RichText::new(label).size(12.0).color(text_col).strong())
                .fill(fill)
                .stroke(stroke)
                .rounding(Rounding::same(6.0)),
        )
        .clicked()
    {
        *current = target;
    }
}

fn format_status(status: &AppStatus) -> (String, Color32, bool) {
    match status {
        AppStatus::Active => ("ACTIVE".to_string(), theme::MINT, true),
        AppStatus::Audio => ("AUDIO".to_string(), theme::AMBER, true),
        AppStatus::Idle {
            elapsed_secs,
            threshold_secs,
        } => (
            format!("IDLE {elapsed_secs}/{threshold_secs}s"),
            theme::TEXT_SECONDARY,
            false,
        ),
        AppStatus::Napped => ("SOFT NAP".to_string(), theme::CYAN, true),
        AppStatus::DeepNapped => ("DEEP NAP".to_string(), theme::PURPLE, true),
        AppStatus::NotRunning => ("CHƯA CHẠY".to_string(), theme::TEXT_MUTED, false),
    }
}

fn status_pill(ui: &mut egui::Ui, text: &str, color: Color32, show_dot: bool) {
    egui::Frame::none()
        .fill(color.linear_multiply(0.14))
        .stroke(Stroke::new(1.0_f32, color.linear_multiply(0.5)))
        .rounding(Rounding::same(5.0))
        .inner_margin(egui::Margin::symmetric(6.0, 2.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if show_dot {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(6.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 2.8, color);
                }
                ui.label(RichText::new(text).color(color).size(10.5).strong());
            });
        });
}

fn tinted_action_btn(
    ui: &mut egui::Ui,
    label: &str,
    accent: Color32,
    enabled: bool,
) -> egui::Response {
    let (fill, stroke, text_color) = if enabled {
        (
            accent.linear_multiply(0.15),
            Stroke::new(1.0_f32, accent.linear_multiply(0.45)),
            accent,
        )
    } else {
        (
            theme::BG_SURFACE_ALT.linear_multiply(0.6),
            Stroke::new(1.0_f32, theme::BORDER_SUBTLE),
            theme::TEXT_MUTED,
        )
    };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).size(11.0).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .rounding(Rounding::same(5.0))
            .min_size(Vec2::new(40.0, 20.0)),
    )
}

fn widget_visual(bg_fill: Color32, stroke_color: Color32, fg_color: Color32) -> WidgetVisuals {
    WidgetVisuals {
        bg_fill,
        weak_bg_fill: bg_fill,
        bg_stroke: Stroke::new(1.0_f32, stroke_color),
        rounding: Rounding::same(6.0),
        fg_stroke: Stroke::new(1.0_f32, fg_color),
        expansion: 0.0,
    }
}

fn configure_fonts_and_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = theme::BG_CANVAS;
    visuals.window_fill = theme::BG_SURFACE;
    visuals.extreme_bg_color = theme::BG_TERMINAL;
    visuals.faint_bg_color = theme::BG_SURFACE_ALT;
    visuals.override_text_color = Some(theme::TEXT_PRIMARY);
    visuals.selection.bg_fill = theme::CYAN.linear_multiply(0.25);
    visuals.selection.stroke = Stroke::new(1.0_f32, theme::CYAN);

    visuals.widgets.noninteractive =
        widget_visual(theme::BG_SURFACE, theme::BORDER_SUBTLE, theme::TEXT_SECONDARY);
    visuals.widgets.inactive =
        widget_visual(theme::BG_SURFACE_ALT, theme::BORDER_SUBTLE, theme::TEXT_PRIMARY);
    visuals.widgets.hovered =
        widget_visual(theme::BG_HOVER, theme::CYAN.linear_multiply(0.7), theme::TEXT_PRIMARY);
    visuals.widgets.active =
        widget_visual(theme::CYAN.linear_multiply(0.25), theme::CYAN, Color32::WHITE);
    visuals.widgets.open =
        widget_visual(theme::BG_HOVER, theme::BORDER_STRONG, theme::TEXT_PRIMARY);

    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Light, visuals.clone());
    ctx.set_visuals(visuals);

    let mut fonts = FontDefinitions::default();
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
        fonts
            .font_data
            .insert("segoeui".to_owned(), FontData::from_owned(bytes));
        if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
            fam.insert(0, "segoeui".to_owned());
        }
    }
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\consola.ttf") {
        fonts
            .font_data
            .insert("consola".to_owned(), FontData::from_owned(bytes));
        if let Some(fam) = fonts.families.get_mut(&FontFamily::Monospace) {
            fam.insert(0, "consola".to_owned());
        }
    }
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_decodes_and_crops_cleanly() {
        let (rgba, w, h) = load_logo_icon_rgba(64).expect("logo asset should decode cleanly");
        assert_eq!(w, 64);
        assert_eq!(h, 64);
        assert_eq!(rgba.len(), 64 * 64 * 4);
    }
}
