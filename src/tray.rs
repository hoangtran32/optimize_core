use crate::engine::{format_bytes, DashboardSnapshot, EngineCommand, EngineDispatcher};
use crate::gui::load_logo_icon_rgba;
use crate::win_api;
use anyhow::{anyhow, Result};
use eframe::egui;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, PostThreadMessageW, SetTimer, TranslateMessage, MSG,
    WM_QUIT, WM_TIMER,
};

pub struct TrayController {
    tray_thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl Drop for TrayController {
    fn drop(&mut self) {
        if self.tray_thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.tray_thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

fn resolve_hwnd(window_hwnd: &AtomicIsize, window_title: &str) -> Option<isize> {
    let cached = window_hwnd.load(Ordering::Relaxed);
    if cached != 0 {
        return Some(cached);
    }
    let found = win_api::find_window_by_title(window_title)?;
    window_hwnd.store(found, Ordering::Relaxed);
    Some(found)
}

fn restore_native_window(
    window_hwnd: &AtomicIsize,
    window_title: &str,
    window_visible: &AtomicBool,
    ctx: &egui::Context,
) {
    window_visible.store(true, Ordering::Relaxed);
    if let Some(hwnd) = resolve_hwnd(window_hwnd, window_title) {
        win_api::show_and_focus_window(hwnd);
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

impl TrayController {
    /// Spawn a dedicated Win32 message-pump thread that owns the tray icon and refreshes its
    /// hover tooltip every 2 seconds even while the main GUI window is hidden in the tray.
    pub fn new(
        ctx: egui::Context,
        window_hwnd: Arc<AtomicIsize>,
        window_visible: Arc<AtomicBool>,
        window_title: &'static str,
        force_quit: Arc<AtomicBool>,
        dispatcher: EngineDispatcher,
        snapshot: Arc<Mutex<DashboardSnapshot>>,
    ) -> Result<Self> {
        let (rgba, w, h) = load_logo_icon_rgba(32)
            .ok_or_else(|| anyhow!("Không giải mã được icon cho System Tray"))?;

        let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, MenuId, MenuId, MenuId, MenuId)>>();
        let snap_timer = Arc::clone(&snapshot);

        let join_handle = std::thread::spawn(move || {
            let icon = match Icon::from_rgba(rgba, w, h) {
                Ok(ic) => ic,
                Err(err) => {
                    let _ = ready_tx.send(Err(anyhow!("Icon::from_rgba thất bại: {err}")));
                    return;
                }
            };

            let menu = Menu::new();
            let item_show = MenuItem::new("Mở WinOpti", true, None);
            let item_clean = MenuItem::new("Dọn RAM ngay", true, None);
            let item_toggle = MenuItem::new("Bắt đầu / Dừng tối ưu", true, None);
            let item_quit = MenuItem::new("Thoát hẳn", true, None);

            let id_show: MenuId = item_show.id().clone();
            let id_clean: MenuId = item_clean.id().clone();
            let id_toggle: MenuId = item_toggle.id().clone();
            let id_quit: MenuId = item_quit.id().clone();

            if let Err(err) = menu
                .append(&item_show)
                .and_then(|_| menu.append(&item_clean))
                .and_then(|_| menu.append(&item_toggle))
                .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
                .and_then(|_| menu.append(&item_quit))
            {
                let _ = ready_tx.send(Err(anyhow!("Tạo Tray Menu thất bại: {err}")));
                return;
            }

            let mut last_tooltip = snap_timer
                .lock()
                .map(|g| format_tray_tooltip(&g))
                .unwrap_or_else(|_| "WinOpti — Đang khởi tạo...".to_string());

            let tray_icon = match TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip(&last_tooltip)
                .with_icon(icon)
                .build()
            {
                Ok(t) => t,
                Err(err) => {
                    let _ = ready_tx.send(Err(anyhow!("TrayIconBuilder thất bại: {err}")));
                    return;
                }
            };

            let tid = unsafe { GetCurrentThreadId() };
            let timer_id = unsafe { SetTimer(HWND::default(), 0, 2000, None) };
            let _ = ready_tx.send(Ok((tid, id_show, id_clean, id_toggle, id_quit)));

            let mut msg = MSG::default();
            unsafe {
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    if msg.message == WM_TIMER {
                        if let Ok(guard) = snap_timer.lock() {
                            let tip = format_tray_tooltip(&guard);
                            if tip != last_tooltip {
                                let _ = tray_icon.set_tooltip(Some(&tip));
                                last_tooltip = tip;
                            }
                        }
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if timer_id != 0 {
                    let _ = KillTimer(HWND::default(), timer_id);
                }
            }
            drop(tray_icon);
        });

        let (tray_thread_id, id_show, id_clean, id_toggle, id_quit) = ready_rx
            .recv()
            .map_err(|_| anyhow!("Luồng System Tray thoát trước khi khởi tạo"))??;

        // Thread 1: left-click / double-click on the tray icon -> restore native HWND immediately.
        let hwnd_click = Arc::clone(&window_hwnd);
        let visible_click = Arc::clone(&window_visible);
        let ctx_click = ctx.clone();
        std::thread::spawn(move || {
            let rx_ev = TrayIconEvent::receiver();
            while let Ok(event) = rx_ev.recv() {
                let should_show = matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                );
                if should_show {
                    restore_native_window(&hwnd_click, window_title, &visible_click, &ctx_click);
                }
            }
        });

        // Thread 2: right-click tray menu actions execute directly at Win32/Engine level.
        std::thread::spawn(move || {
            let rx_menu = MenuEvent::receiver();
            while let Ok(event) = rx_menu.recv() {
                if event.id == id_show {
                    restore_native_window(&window_hwnd, window_title, &window_visible, &ctx);
                } else if event.id == id_clean {
                    dispatcher.send(EngineCommand::CleanRamNow);
                    if window_visible.load(Ordering::Relaxed) {
                        ctx.request_repaint();
                    }
                } else if event.id == id_toggle {
                    dispatcher.send(EngineCommand::ToggleStartStop);
                    if window_visible.load(Ordering::Relaxed) {
                        ctx.request_repaint();
                    }
                } else if event.id == id_quit {
                    force_quit.store(true, Ordering::SeqCst);
                    window_visible.store(true, Ordering::Relaxed);
                    if let Some(hwnd) = resolve_hwnd(&window_hwnd, window_title) {
                        win_api::show_and_focus_window(hwnd);
                        win_api::post_close_window(hwnd);
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    ctx.request_repaint();
                }
            }
        });

        Ok(Self {
            tray_thread_id,
            join_handle: Some(join_handle),
        })
    }
}

/// Format concise system stats for the Windows tray hover tooltip (<= 127 chars for NOTIFYICONDATAW).
pub fn format_tray_tooltip(snap: &DashboardSnapshot) -> String {
    let state = if snap.running { "Đang chạy" } else { "Đã dừng" };
    let ram_str = if snap.sys_ram_total_bytes > 0 {
        format!(
            "{}/{} ({}%)",
            format_bytes(snap.sys_ram_used_bytes as i64),
            format_bytes(snap.sys_ram_total_bytes as i64),
            snap.sys_ram_load_pct
        )
    } else {
        "-".to_string()
    };
    let saved = snap.total_ram_saved_bytes.max(0) + snap.total_ram_cleaned_bytes.max(0);
    let mut tip = format!(
        "WinOpti ({state})\nRAM: {ram_str}\nCPU: {:.1}% | Tối ưu: {} proc (-{})",
        snap.sys_cpu_percent,
        snap.total_managed_procs,
        format_bytes(saved)
    );
    if tip.chars().count() > 127 {
        tip = tip.chars().take(124).collect::<String>() + "...";
    }
    tip
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_tray_tooltip_within_windows_limit() {
        let snap = DashboardSnapshot {
            running: true,
            sys_ram_used_bytes: 11 * 1024 * 1024 * 1024,
            sys_ram_total_bytes: 16 * 1024 * 1024 * 1024,
            sys_ram_load_pct: 69,
            sys_cpu_percent: 14.3,
            total_managed_procs: 42,
            total_ram_saved_bytes: 650 * 1024 * 1024,
            total_ram_cleaned_bytes: 250 * 1024 * 1024,
            ..Default::default()
        };
        let tip = format_tray_tooltip(&snap);
        assert!(tip.chars().count() <= 127, "tooltip too long: {}", tip.len());
        assert!(tip.contains("WinOpti (Đang chạy)"));
        assert!(tip.contains("CPU: 14.3%"));
        assert!(tip.contains("42 proc"));
    }
}
