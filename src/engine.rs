use crate::audio;
use crate::gpu_driver::{self, AmdGpuLimitMode, GpuDriverController};
use crate::mem_clean;
use crate::safety::SafetyGuard;
use crate::state::{recover_from_journal, ManagedEntry, ManagedMode, RuntimeManager};
use crate::watchdog;
use crate::win_api::{self, ForegroundListenerGuard, ProcessInfo};
use anyhow::{anyhow, Context, Result};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MAX_LOG_ENTRIES: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RamCleanReason {
    Startup,
    Manual,
    Periodic,
}

fn elapsed_since_last_ram_clean(
    now_mono: Instant,
    last_mono: Instant,
    now_wall: chrono::DateTime<Local>,
    last_wall: chrono::DateTime<Local>,
) -> Duration {
    let mono_elapsed = now_mono.saturating_duration_since(last_mono);
    let wall_elapsed = now_wall
        .signed_duration_since(last_wall)
        .to_std()
        .unwrap_or(Duration::ZERO);
    mono_elapsed.max(wall_elapsed)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub first_run_completed: bool,
    pub auto_start_engine: bool,
    pub minimize_to_tray: bool,
    pub auto_optimize_all: bool,
    pub mode: ManagedMode,
    pub idle_seconds: u64,
    pub poll_interval_ms: u64,
    pub skip_audio_playing: bool,
    pub trim_memory: bool,
    pub enable_watchdog: bool,
    pub auto_clean_ram_enabled: bool,
    pub auto_clean_ram_interval_mins: u64,
    pub gpu_driver_fps_limit_enabled: bool,
    pub gpu_driver_bg_fps: u32,
    pub amd_gpu_limit_mode: AmdGpuLimitMode,
    pub excluded_targets: Vec<String>,
    pub targets: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            first_run_completed: false,
            auto_start_engine: true,
            minimize_to_tray: true,
            auto_optimize_all: true,
            mode: ManagedMode::DeepNap,
            idle_seconds: 10,
            poll_interval_ms: 250,
            skip_audio_playing: true,
            trim_memory: true,
            enable_watchdog: true,
            auto_clean_ram_enabled: false,
            auto_clean_ram_interval_mins: 15,
            gpu_driver_fps_limit_enabled: false,
            gpu_driver_bg_fps: 30,
            amd_gpu_limit_mode: AmdGpuLimitMode::Chill,
            excluded_targets: Vec::new(),
            targets: Vec::new(),
        }
    }
}

impl AppConfig {
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("Failed to parse TOML config {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let body = toml::to_string_pretty(self).context("Failed to serialize config to TOML")?;
        let tmp_path = path.with_extension("toml.tmp");
        fs::write(&tmp_path, body)?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Optimize,
    Wake,
    AudioGuard,
    Safety,
    Error,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppStatus {
    Active,
    Audio,
    Idle {
        elapsed_secs: u64,
        threshold_secs: u64,
    },
    Napped,
    DeepNapped,
    NotRunning,
}

#[derive(Debug, Clone)]
pub struct TargetMetrics {
    pub exe_name: String,
    pub process_count: usize,
    pub status: AppStatus,
    pub ram_before_bytes: u64,
    pub ram_current_bytes: u64,
    pub ram_saved_bytes: i64,
    pub cpu_percent: f32,
    pub mode: Option<ManagedMode>,
    pub is_special: bool,
}

#[derive(Debug, Clone)]
pub struct RunningAppCandidate {
    pub exe_name: String,
    pub process_count: usize,
    pub ram_bytes: u64,
    pub audio_active: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DashboardSnapshot {
    pub running: bool,
    pub watchdog_pid: Option<u32>,
    pub foreground_exe: Option<String>,
    pub self_ram_bytes: u64,
    pub self_cpu_percent: f32,
    pub sys_ram_used_bytes: u64,
    pub sys_ram_total_bytes: u64,
    pub sys_ram_load_pct: u32,
    pub sys_cpu_percent: f32,
    pub is_elevated: bool,
    pub gpu_driver_summary: String,
    pub gpu_driver_supported: bool,
    pub gpu_driver_active: bool,
    pub gpu_driver_amd_frtc_supported: bool,
    pub gpu_driver_frtc_engaged: bool,
    pub next_ram_clean_secs: Option<u64>,
    pub auto_ram_clean_count: u64,
    pub last_auto_ram_clean_time: Option<String>,
    pub total_ram_cleaned_bytes: i64,
    pub total_managed_procs: usize,
    pub total_ram_saved_bytes: i64,
    pub total_wakes: u64,
    pub last_wake_ms: Option<f64>,
    pub targets: Vec<TargetMetrics>,
    pub running_candidates: Vec<RunningAppCandidate>,
    pub logs: VecDeque<LogEntry>,
}

#[derive(Debug, Clone)]
pub enum EngineCommand {
    Start(AppConfig),
    Stop,
    ToggleStartStop,
    UpdateConfig(AppConfig),
    ManualApply {
        exe_name: String,
        mode: ManagedMode,
    },
    ManualWake {
        exe_name: String,
    },
    CleanRamNow,
    RecoverAll,
    RefreshCandidates,
    ClearLogs,
    Shutdown,
}

#[derive(Clone)]
pub struct EngineDispatcher {
    cmd_tx: Sender<EngineCommand>,
    wake_tx: Sender<()>,
}

impl EngineDispatcher {
    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.cmd_tx.send(cmd);
        let _ = self.wake_tx.send(());
    }
}

pub struct EngineHandle {
    cmd_tx: Sender<EngineCommand>,
    wake_tx: Sender<()>,
    snapshot: Arc<Mutex<DashboardSnapshot>>,
    join_handle: Option<JoinHandle<()>>,
}

impl EngineHandle {
    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.cmd_tx.send(cmd);
        let _ = self.wake_tx.send(());
    }

    pub fn dispatcher(&self) -> EngineDispatcher {
        EngineDispatcher {
            cmd_tx: self.cmd_tx.clone(),
            wake_tx: self.wake_tx.clone(),
        }
    }

    pub fn snapshot(&self) -> DashboardSnapshot {
        self.snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn snapshot_arc(&self) -> Arc<Mutex<DashboardSnapshot>> {
        Arc::clone(&self.snapshot)
    }

    pub fn shutdown_and_join(&mut self) {
        self.send(EngineCommand::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

pub fn default_state_path() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("frozen_state.json")
}

/// Store frozen_state.json next to the active config.toml (important when auto-started from System32).
pub fn state_path_for_config(config_path: &Path) -> PathBuf {
    let abs = if config_path.is_absolute() {
        config_path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(config_path)
    };
    abs.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("frozen_state.json")
}

pub fn format_bytes(bytes: i64) -> String {
    let abs = bytes.unsigned_abs();
    let sign = if bytes < 0 { "-" } else { "" };
    if abs >= 1024 * 1024 * 1024 {
        format!("{sign}{:.1} GB", abs as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if abs >= 1024 * 1024 {
        format!("{sign}{:.1} MB", abs as f64 / (1024.0 * 1024.0))
    } else if abs >= 1024 {
        format!("{sign}{:.1} KB", abs as f64 / 1024.0)
    } else {
        format!("{sign}{abs} B")
    }
}

/// Safely apply 5-layer Soft Nap Max (or Deep Nap) to one PID and persist it to the journal.
/// Returns RAM working-set delta in bytes (positive = RAM freed).
pub fn apply_mode_to_pid(
    pid: u32,
    exe_name: &str,
    mode: ManagedMode,
    trim_memory: bool,
    safety: &SafetyGuard,
    manager: &mut RuntimeManager,
) -> Result<i64> {
    apply_mode_to_pid_with_flush(pid, exe_name, mode, trim_memory, safety, manager, true)
}

fn apply_mode_to_pid_with_flush(
    pid: u32,
    exe_name: &str,
    mode: ManagedMode,
    trim_memory: bool,
    safety: &SafetyGuard,
    manager: &mut RuntimeManager,
    persist_now: bool,
) -> Result<i64> {
    safety
        .is_safe_to_manage(pid, exe_name)
        .map_err(|reason| anyhow!(reason))?;

    let creation_time = win_api::get_process_creation_time(pid)
        .ok_or_else(|| anyhow!("Cannot query creation time for PID {pid} ({exe_name})"))?;
    let ws_before = win_api::get_process_memory_bytes(pid).unwrap_or(0);

    let orig_priority = win_api::apply_soft_nap(pid, trim_memory)?;

    let entry = ManagedEntry {
        pid,
        exe_name: exe_name.to_string(),
        creation_time,
        original_priority: orig_priority,
        mode,
        working_set_before: ws_before,
        managed_since_unix: chrono::Utc::now().timestamp(),
    };
    if persist_now {
        manager.record(entry)?;
    } else {
        manager.record_deferred(entry);
    }

    let ws_after = win_api::get_process_memory_bytes(pid).unwrap_or(ws_before);
    Ok(ws_before as i64 - ws_after as i64)
}

fn ts() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

fn push_log(
    logs: &mut VecDeque<LogEntry>,
    level: LogLevel,
    message: impl Into<String>,
    also_stdout: bool,
) {
    let msg = message.into();
    let timestamp = ts();
    if also_stdout {
        if level == LogLevel::Error || level == LogLevel::Safety {
            eprintln!("[{timestamp}] {msg}");
        } else {
            println!("[{timestamp}] {msg}");
        }
    }
    if logs.len() >= MAX_LOG_ENTRIES {
        logs.pop_front();
    }
    logs.push_back(LogEntry {
        timestamp,
        level,
        message: msg,
    });
}

fn filter_targets(targets: &[String], logs: &mut VecDeque<LogEntry>, also_stdout: bool) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut clean = Vec::new();
    for raw in targets {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if SafetyGuard::is_denylisted(&lower) {
            push_log(
                logs,
                LogLevel::Safety,
                format!("[SAFETY] Bỏ qua '{trimmed}' vì nằm trong danh sách bảo vệ hệ thống/anti-cheat."),
                also_stdout,
            );
            continue;
        }
        if seen.insert(lower) {
            clean.push(trimmed.to_string());
        }
    }
    clean
}

/// Core stateful monitoring & metrics engine shared between CLI `watch` and the Native GUI worker.
struct EngineCore {
    config: AppConfig,
    safety: SafetyGuard,
    manager: RuntimeManager,
    state_path: PathBuf,
    running: bool,
    watchdog_pid: Option<u32>,
    fg_listener: Option<ForegroundListenerGuard>,
    wake_tx: Sender<()>,
    last_active: HashMap<String, Instant>,
    active_audio_pids: HashSet<u32>,
    last_audio_check: Instant,
    prev_cpu_samples: HashMap<u32, (u64, Instant)>,
    cached_cpu: HashMap<u32, f32>,
    logical_cores: usize,
    total_wakes: u64,
    last_wake_ms: Option<f64>,
    cached_candidates: Vec<RunningAppCandidate>,
    candidates_dirty: bool,
    last_metrics_refresh: Instant,
    self_ram_bytes: u64,
    self_cpu_percent: f32,
    last_snapshot: Option<DashboardSnapshot>,
    logged_skip_pids: HashSet<u32>,
    accessible_pid_cache: HashMap<u32, bool>,
    last_retrim: HashMap<u32, (Instant, u64)>,
    last_ram_clean: Instant,
    last_ram_clean_wall: chrono::DateTime<Local>,
    auto_ram_clean_count: u64,
    last_auto_ram_clean_time: Option<String>,
    total_ram_cleaned_bytes: i64,
    is_elevated: bool,
    gpu_driver: GpuDriverController,
    sys_ram_used_bytes: u64,
    sys_ram_total_bytes: u64,
    sys_ram_load_pct: u32,
    prev_sys_cpu: Option<(u64, u64, u64)>,
    sys_cpu_percent: f32,
    logs: VecDeque<LogEntry>,
    also_stdout: bool,
}

impl EngineCore {
    fn new(
        state_path: PathBuf,
        initial_config: AppConfig,
        wake_tx: Sender<()>,
        also_stdout: bool,
    ) -> Self {
        let mut logs = VecDeque::with_capacity(MAX_LOG_ENTRIES);
        let pre_heal = recover_from_journal(&state_path);
        if pre_heal.total > 0 {
            push_log(
                &mut logs,
                LogLevel::Wake,
                format!(
                    "[SELF-HEAL] Phục hồi từ journal cũ ({} mục): {} đã mở, {} đã tắt, {} bỏ qua (PID đổi)",
                    pre_heal.total,
                    pre_heal.restored,
                    pre_heal.skipped_exited,
                    pre_heal.skipped_reused_pid
                ),
                also_stdout,
            );
            for err in pre_heal.errors {
                push_log(&mut logs, LogLevel::Error, format!("[SELF-HEAL][ERR] {err}"), also_stdout);
            }
        }

        let safety = SafetyGuard::new();
        let manager = RuntimeManager::new(&state_path);
        let logical_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        let sys_mem = mem_clean::get_system_memory_info().unwrap_or_default();
        let is_elevated = mem_clean::is_process_elevated();
        let gpu_driver = GpuDriverController::new();
        push_log(
            &mut logs,
            LogLevel::Info,
            format!("[GPU] {}", gpu_driver.info().summary),
            also_stdout,
        );

        Self {
            config: initial_config,
            safety,
            manager,
            state_path,
            running: false,
            watchdog_pid: None,
            fg_listener: None,
            wake_tx,
            last_active: HashMap::new(),
            active_audio_pids: HashSet::new(),
            last_audio_check: Instant::now() - Duration::from_secs(10),
            prev_cpu_samples: HashMap::new(),
            cached_cpu: HashMap::new(),
            logical_cores,
            total_wakes: 0,
            last_wake_ms: None,
            cached_candidates: Vec::new(),
            candidates_dirty: false,
            last_metrics_refresh: Instant::now() - Duration::from_secs(10),
            self_ram_bytes: 0,
            self_cpu_percent: 0.0,
            last_snapshot: None,
            logged_skip_pids: HashSet::new(),
            accessible_pid_cache: HashMap::new(),
            last_retrim: HashMap::new(),
            last_ram_clean: Instant::now(),
            last_ram_clean_wall: Local::now(),
            auto_ram_clean_count: 0,
            last_auto_ram_clean_time: None,
            total_ram_cleaned_bytes: 0,
            is_elevated,
            gpu_driver,
            sys_ram_used_bytes: sys_mem.used_bytes,
            sys_ram_total_bytes: sys_mem.total_bytes,
            sys_ram_load_pct: sys_mem.load_percent,
            prev_sys_cpu: win_api::get_system_cpu_times_100ns(),
            sys_cpu_percent: 0.0,
            logs,
            also_stdout,
        }
    }

    fn sync_gpu_driver_limit(&mut self) {
        if self.running && self.config.gpu_driver_fps_limit_enabled {
            if !self.gpu_driver.info().supported {
                return;
            }
            let target = self.config.gpu_driver_bg_fps.clamp(20, 60);
            if !self.gpu_driver.is_active()
                || self.gpu_driver.applied_fps() != Some(target)
                || self.gpu_driver.amd_mode() != self.config.amd_gpu_limit_mode
            {
                let engage_now = self.config.amd_gpu_limit_mode == AmdGpuLimitMode::FrtcDynamic
                    && current_fg_is_desktop_utility();
                match self.gpu_driver.apply_background_fps(
                    target,
                    self.config.amd_gpu_limit_mode,
                    engage_now,
                ) {
                    Ok(msg) => push_log(
                        &mut self.logs,
                        LogLevel::Optimize,
                        format!("[GPU-DRIVER] {msg}"),
                        self.also_stdout,
                    ),
                    Err(err) => push_log(
                        &mut self.logs,
                        LogLevel::Error,
                        format!("[GPU-DRIVER][WARN] {err}"),
                        self.also_stdout,
                    ),
                }
            }
        } else if self.gpu_driver.is_active() {
            match self.gpu_driver.restore() {
                Ok(Some(msg)) => push_log(
                    &mut self.logs,
                    LogLevel::Wake,
                    format!("[GPU-DRIVER] {msg}"),
                    self.also_stdout,
                ),
                Ok(None) => {}
                Err(err) => push_log(
                    &mut self.logs,
                    LogLevel::Error,
                    format!("[GPU-DRIVER][ERR] {err}"),
                    self.also_stdout,
                ),
            }
        }
    }

    fn clean_ram_now(&mut self, reason: RamCleanReason) {
        let report = mem_clean::clean_system_ram(&self.safety);
        self.last_ram_clean = Instant::now();
        self.last_ram_clean_wall = Local::now();
        if reason == RamCleanReason::Periodic {
            self.auto_ram_clean_count += 1;
            self.last_auto_ram_clean_time = Some(ts());
        }
        if report.freed_bytes > 0 {
            self.total_ram_cleaned_bytes += report.freed_bytes;
        }
        if let Some(mem) = mem_clean::get_system_memory_info() {
            self.sys_ram_used_bytes = mem.used_bytes;
            self.sys_ram_total_bytes = mem.total_bytes;
            self.sys_ram_load_pct = mem.load_percent;
        }
        let kernel_status = if report.is_elevated {
            format!(
                "FileCache: {} | Standby: {} | Combine: {}",
                if report.file_cache_cleared { "OK" } else { "-" },
                if report.standby_purged { "OK" } else { "-" },
                if report.combined_pages { "OK" } else { "-" }
            )
        } else {
            "User mode (chạy Admin để xả FileCache + Standby List)".to_string()
        };
        let delta_str = if report.freed_bytes >= 0 {
            format!("-{}", format_bytes(report.freed_bytes))
        } else {
            format!("+{}", format_bytes(report.freed_bytes.abs()))
        };
        let tag = match reason {
            RamCleanReason::Periodic => "AUTO-RAM-CLEAN",
            RamCleanReason::Startup => "START-RAM-CLEAN",
            RamCleanReason::Manual => "RAM-CLEAN",
        };
        push_log(
            &mut self.logs,
            LogLevel::Optimize,
            format!(
                "[{tag}] RAM hệ thống: {} -> {} ({delta_str}) | WorkingSet: {} proc | {kernel_status}",
                format_bytes(report.before_used_bytes as i64),
                format_bytes(report.after_used_bytes as i64),
                report.trimmed_procs
            ),
            self.also_stdout,
        );
    }

    fn is_pid_accessible(&mut self, pid: u32) -> bool {
        if let Some(&ok) = self.accessible_pid_cache.get(&pid) {
            return ok;
        }
        let ok = win_api::get_process_creation_time(pid).is_some();
        self.accessible_pid_cache.insert(pid, ok);
        ok
    }

    fn sample_pid_cpu(&mut self, pid: u32, now: Instant) -> f32 {
        if let Some(curr_cpu) = win_api::get_process_cpu_time_100ns(pid) {
            if let Some((prev_cpu, prev_t)) = self.prev_cpu_samples.get(&pid).copied() {
                let elapsed = now.duration_since(prev_t).as_secs_f64();
                if elapsed >= 0.4 {
                    let pct = win_api::compute_cpu_percent(
                        prev_cpu,
                        curr_cpu,
                        elapsed,
                        self.logical_cores,
                    );
                    self.cached_cpu.insert(pid, pct);
                    self.prev_cpu_samples.insert(pid, (curr_cpu, now));
                }
            } else {
                self.prev_cpu_samples.insert(pid, (curr_cpu, now));
            }
        }
        self.cached_cpu.get(&pid).copied().unwrap_or(0.0)
    }

    fn start(&mut self, cfg: AppConfig) {
        self.config = cfg;
        if self.running {
            return;
        }
        self.ensure_watchdog();
        if self.fg_listener.is_none() {
            self.fg_listener = Some(win_api::start_foreground_listener(self.wake_tx.clone()));
        }
        self.running = true;
        // Reset idle timers on start so newly started watch doesn't instantly freeze everything at t=0.
        let now = Instant::now();
        for t in &self.config.targets {
            self.last_active.insert(t.to_ascii_lowercase(), now);
        }
        let filtered = filter_targets(&self.config.targets, &mut self.logs, self.also_stdout);
        push_log(
            &mut self.logs,
            LogLevel::Info,
            format!(
                "[START] Engine bật | mode={} | idle={}s | audio_guard={} | trim_ram={} | targets={:?}",
                self.config.mode,
                self.config.idle_seconds,
                self.config.skip_audio_playing,
                self.config.trim_memory,
                filtered
            ),
            self.also_stdout,
        );
        // Clean RAM immediately when starting so the user gets instant Mem Reduct-style relief.
        self.clean_ram_now(RamCleanReason::Startup);
        self.sync_gpu_driver_limit();
    }

    fn stop(&mut self) {
        if !self.running && self.manager.entries().is_empty() && !self.gpu_driver.is_active() {
            return;
        }
        self.running = false;
        self.fg_listener = None;
        self.sync_gpu_driver_limit();
        let restored = self.manager.restore_all();
        if !restored.is_empty() {
            let ok = restored.iter().filter(|(_, r)| r.is_ok()).count();
            let err_cnt = restored.len().saturating_sub(ok);
            push_log(
                &mut self.logs,
                LogLevel::Wake,
                format!("[STOP] Đã dừng engine và khôi phục {ok} tiến trình ({err_cnt} lỗi)."),
                self.also_stdout,
            );
        } else {
            push_log(
                &mut self.logs,
                LogLevel::Info,
                "[STOP] Đã tạm dừng tự động tối ưu.",
                self.also_stdout,
            );
        }
    }

    fn ensure_watchdog(&mut self) {
        if !self.config.enable_watchdog || self.watchdog_pid.is_some() {
            return;
        }
        match watchdog::spawn_watchdog(self.safety.self_pid(), &self.state_path) {
            Ok(child) => {
                let wpid = child.id();
                self.watchdog_pid = Some(wpid);
                push_log(
                    &mut self.logs,
                    LogLevel::Info,
                    format!(
                        "[WATCHDOG] Đã kích hoạt (PID {wpid}) giám sát tiến trình chính PID {}",
                        self.safety.self_pid()
                    ),
                    self.also_stdout,
                );
            }
            Err(err) => {
                push_log(
                    &mut self.logs,
                    LogLevel::Error,
                    format!("[WATCHDOG][WARN] Không thể khởi chạy watchdog: {err}"),
                    self.also_stdout,
                );
            }
        }
    }

    fn manual_apply(&mut self, exe_name: &str, mode: ManagedMode) {
        let lower = exe_name.trim().to_ascii_lowercase();
        if SafetyGuard::is_denylisted(&lower) {
            push_log(
                &mut self.logs,
                LogLevel::Safety,
                format!("[SAFETY] Từ chối {mode} '{exe_name}': tiến trình được bảo vệ."),
                self.also_stdout,
            );
            return;
        }
        self.ensure_watchdog();
        let Ok(procs) = win_api::list_processes() else {
            push_log(&mut self.logs, LogLevel::Error, "[ERR] Không đọc được danh sách tiến trình.", self.also_stdout);
            return;
        };
        let matching: Vec<ProcessInfo> = procs
            .into_iter()
            .filter(|p| p.exe_name.to_ascii_lowercase() == lower)
            .collect();
        if matching.is_empty() {
            push_log(
                &mut self.logs,
                LogLevel::Info,
                format!("[INFO] '{exe_name}' hiện không chạy."),
                self.also_stdout,
            );
            return;
        }
        let mut count = 0usize;
        let mut saved: i64 = 0;
        for p in matching {
            if let Some(existing) = self.manager.entries().get(&p.pid) {
                if existing.mode == mode {
                    continue;
                }
            }
            match apply_mode_to_pid(
                p.pid,
                &p.exe_name,
                mode,
                self.config.trim_memory,
                &self.safety,
                &mut self.manager,
            ) {
                Ok(delta) => {
                    count += 1;
                    saved += delta;
                }
                Err(err) => {
                    push_log(
                        &mut self.logs,
                        LogLevel::Safety,
                        format!("[SKIP] PID {} ({}): {err}", p.pid, p.exe_name),
                        self.also_stdout,
                    );
                }
            }
        }
        if count > 0 {
            push_log(
                &mut self.logs,
                LogLevel::Optimize,
                format!(
                    "[MANUAL-{}] {} ({count} proc) | RAM giảm: {}",
                    mode.to_string().to_uppercase(),
                    lower,
                    format_bytes(saved)
                ),
                self.also_stdout,
            );
        }
    }

    fn manual_wake(&mut self, exe_name: &str) {
        let start = Instant::now();
        let lower = exe_name.trim().to_ascii_lowercase();
        let restored = self.manager.restore_by_exe(&lower);
        if !restored.is_empty() {
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            let ok_cnt = restored.iter().filter(|(_, r)| r.is_ok()).count();
            self.total_wakes += 1;
            self.last_wake_ms = Some(ms);
            push_log(
                &mut self.logs,
                LogLevel::Wake,
                format!("[WAKE] {lower} ({ok_cnt} proc) mở lại sau {ms:.2} ms"),
                self.also_stdout,
            );
            for (entry, res) in restored {
                if let Err(err) = res {
                    push_log(
                        &mut self.logs,
                        LogLevel::Error,
                        format!("[WAKE][ERR] PID {} ({}): {err}", entry.pid, entry.exe_name),
                        self.also_stdout,
                    );
                }
            }
        } else if let Ok(procs) = win_api::list_processes() {
            let mut touched = 0usize;
            for p in procs {
                if p.exe_name.to_ascii_lowercase() == lower
                    && self.safety.is_safe_to_manage(p.pid, &p.exe_name).is_ok()
                {
                    let _ = win_api::restore_soft_nap(p.pid, 0);
                    touched += 1;
                }
            }
            if touched > 0 {
                push_log(
                    &mut self.logs,
                    LogLevel::Wake,
                    format!("[WAKE] Đã gửi lệnh khôi phục trực tiếp tới {lower} ({touched} proc)"),
                    self.also_stdout,
                );
            }
        }
        self.last_active.insert(lower, Instant::now());
    }

    fn recover_all(&mut self) {
        let restored = self.manager.restore_all();
        let file_summary = recover_from_journal(&self.state_path);
        let total_ok = restored.iter().filter(|(_, r)| r.is_ok()).count() + file_summary.restored;
        push_log(
            &mut self.logs,
            LogLevel::Wake,
            format!("[RECOVER] Cứu hộ hoàn tất: đã khôi phục {total_ok} tiến trình."),
            self.also_stdout,
        );
        for (_, res) in restored {
            if let Err(err) = res {
                push_log(&mut self.logs, LogLevel::Error, format!("[RECOVER][ERR] {err}"), self.also_stdout);
            }
        }
        for err in file_summary.errors {
            push_log(&mut self.logs, LogLevel::Error, format!("[RECOVER][ERR] {err}"), self.also_stdout);
        }
        if let Ok(Some(msg)) = self.gpu_driver.restore() {
            push_log(
                &mut self.logs,
                LogLevel::Wake,
                format!("[GPU-DRIVER] {msg}"),
                self.also_stdout,
            );
        }
    }

    /// Run one engine tick: wake foreground apps, optimize idle targets (when running),
    /// and compute a fresh DashboardSnapshot when metrics/state changed.
    fn tick(&mut self, force_metrics: bool) -> (DashboardSnapshot, bool) {
        let now = Instant::now();
        let prev_log_len = self.logs.len();
        let processes: Vec<ProcessInfo> = match win_api::list_processes() {
            Ok(p) => p,
            Err(err) => {
                push_log(
                    &mut self.logs,
                    LogLevel::Error,
                    format!("[WARN] Không lấy được Process snapshot: {err}"),
                    self.also_stdout,
                );
                return (self.build_empty_snapshot(), true);
            }
        };

        let pid_to_exe: HashMap<u32, String> = processes
            .iter()
            .map(|p| (p.pid, p.exe_name.clone()))
            .collect();
        let live_pids: HashSet<u32> = processes.iter().map(|p| p.pid).collect();

        // Prune stale CPU samples, skip-log flags, and accessibility cache for exited PIDs.
        self.prev_cpu_samples.retain(|pid, _| live_pids.contains(pid));
        self.cached_cpu.retain(|pid, _| live_pids.contains(pid));
        self.logged_skip_pids.retain(|pid| live_pids.contains(pid));
        self.accessible_pid_cache.retain(|pid, _| live_pids.contains(pid));
        self.last_retrim
            .retain(|pid, _| live_pids.contains(pid) && self.manager.is_managed(*pid));

        let fg_pid = win_api::get_foreground_pid();
        let fg_exe_display = fg_pid.and_then(|pid| pid_to_exe.get(&pid)).cloned();
        let fg_exe_lower = fg_exe_display.as_ref().map(|n| n.to_ascii_lowercase());

        if self.running
            && self.config.gpu_driver_fps_limit_enabled
            && self.config.amd_gpu_limit_mode == AmdGpuLimitMode::FrtcDynamic
        {
            let engage = fg_exe_display
                .as_deref()
                .map(gpu_driver::is_desktop_utility_exe)
                .unwrap_or(false);
            match self
                .gpu_driver
                .set_frtc_engaged(engage, self.config.gpu_driver_bg_fps)
            {
                Ok(Some(msg)) => push_log(
                    &mut self.logs,
                    if engage {
                        LogLevel::Optimize
                    } else {
                        LogLevel::Wake
                    },
                    format!("[GPU-DRIVER] {msg}"),
                    self.also_stdout,
                ),
                Ok(None) => {}
                Err(err) => push_log(
                    &mut self.logs,
                    LogLevel::Error,
                    format!("[GPU-DRIVER][WARN] {err}"),
                    self.also_stdout,
                ),
            }
        }

        // Instant wake-up whenever a managed app gains foreground focus.
        if let Some(ref fg_exe) = fg_exe_lower {
            self.last_active.insert(fg_exe.clone(), now);
            let wake_start = Instant::now();
            let restored = self.manager.restore_by_exe(fg_exe);
            if !restored.is_empty() {
                let wake_ms = wake_start.elapsed().as_secs_f64() * 1000.0;
                let ok_count = restored.iter().filter(|(_, r)| r.is_ok()).count();
                self.total_wakes += 1;
                self.last_wake_ms = Some(wake_ms);
                if ok_count > 0 {
                    push_log(
                        &mut self.logs,
                        LogLevel::Wake,
                        format!("[WAKE] {fg_exe} ({ok_count} proc) mở lại tức thì trong {wake_ms:.2} ms"),
                        self.also_stdout,
                    );
                }
                for (entry, res) in &restored {
                    if let Err(err) = res {
                        push_log(
                            &mut self.logs,
                            LogLevel::Error,
                            format!("[WAKE][ERR] PID {} ({}): {err}", entry.pid, entry.exe_name),
                            self.also_stdout,
                        );
                    }
                }
            }
        } else if let Some(pid) = fg_pid {
            if self.manager.is_managed(pid) {
                let wake_start = Instant::now();
                if let Ok(Some(entry)) = self.manager.restore_pid(pid) {
                    let wake_ms = wake_start.elapsed().as_secs_f64() * 1000.0;
                    self.total_wakes += 1;
                    self.last_wake_ms = Some(wake_ms);
                    push_log(
                        &mut self.logs,
                        LogLevel::Wake,
                        format!(
                            "[WAKE] {} (PID {}) mở lại tức thì trong {wake_ms:.2} ms",
                            entry.exe_name, entry.pid
                        ),
                        self.also_stdout,
                    );
                }
            }
        }

        // Refresh WASAPI active audio sessions once per second.
        if now.duration_since(self.last_audio_check) >= Duration::from_secs(1) {
            self.active_audio_pids = audio::get_active_audio_pids();
            self.last_audio_check = now;
        }

        let mut active_audio_exes: HashSet<String> = HashSet::new();
        for audio_pid in &self.active_audio_pids {
            if let Some(exe) = pid_to_exe.get(audio_pid) {
                let lower = exe.to_ascii_lowercase();
                active_audio_exes.insert(lower.clone());
                if self.config.skip_audio_playing {
                    self.last_active.insert(lower, now);
                }
            }
        }

        let clean_targets = filter_targets(&self.config.targets, &mut self.logs, false);
        let target_set_lower: HashSet<String> =
            clean_targets.iter().map(|s| s.to_ascii_lowercase()).collect();
        let excluded_set_lower: HashSet<String> = self
            .config
            .excluded_targets
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        // Group all running processes by lowercase exe name for quick lookup.
        let mut proc_groups: HashMap<String, Vec<&ProcessInfo>> = HashMap::new();
        for p in &processes {
            proc_groups
                .entry(p.exe_name.to_ascii_lowercase())
                .or_default()
                .push(p);
        }

        // Collect safe background app groups eligible for Tier 1 automatic Soft Nap.
        let mut auto_exes: Vec<String> = Vec::new();
        if self.config.auto_optimize_all {
            for (exe_lower, group) in &proc_groups {
                if target_set_lower.contains(exe_lower) || excluded_set_lower.contains(exe_lower) {
                    continue;
                }
                let first = group[0];
                if self
                    .safety
                    .is_safe_to_manage(first.pid, &first.exe_name)
                    .is_err()
                {
                    continue;
                }
                if group.iter().any(|p| self.is_pid_accessible(p.pid)) {
                    auto_exes.push(exe_lower.clone());
                }
            }
        }
        let auto_set_lower: HashSet<String> = auto_exes.iter().cloned().collect();

        self.last_active.retain(|exe, _| {
            proc_groups.contains_key(exe)
                && !excluded_set_lower.contains(exe)
                && (target_set_lower.contains(exe) || auto_set_lower.contains(exe))
        });

        let idle_threshold_secs = self.config.idle_seconds.max(1);
        let idle_threshold = Duration::from_secs(idle_threshold_secs);

        // Apply two-tier automatic optimization only while `running == true`.
        if self.running {
            let mut work_queue: Vec<(String, ManagedMode)> = clean_targets
                .iter()
                .map(|t| t.to_ascii_lowercase())
                .filter(|exe| !excluded_set_lower.contains(exe))
                .map(|exe| (exe, self.config.mode))
                .collect();

            for exe_lower in &auto_exes {
                work_queue.push((exe_lower.clone(), self.config.mode));
            }

            let mut any_recorded = false;
            for (exe_lower, mode_for_app) in work_queue {
                let Some(group) = proc_groups.get(&exe_lower) else {
                    continue;
                };
                let last = *self.last_active.entry(exe_lower.clone()).or_insert(now);

                if fg_exe_lower.as_deref() == Some(exe_lower.as_str()) {
                    continue;
                }
                if self.config.skip_audio_playing && active_audio_exes.contains(&exe_lower) {
                    let restored = self.manager.restore_by_exe(&exe_lower);
                    if !restored.is_empty() {
                        push_log(
                            &mut self.logs,
                            LogLevel::AudioGuard,
                            format!("[AUDIO-GUARD] Tự mở lại {exe_lower} vì đang phát âm thanh."),
                            self.also_stdout,
                        );
                    }
                    continue;
                }

                if now.duration_since(last) < idle_threshold {
                    continue;
                }

                let mut applied_count = 0usize;
                let mut total_saved: i64 = 0;
                for proc_info in group {
                    if self.manager.is_managed(proc_info.pid) {
                        continue;
                    }
                    if !self.is_pid_accessible(proc_info.pid) {
                        continue;
                    }
                    match apply_mode_to_pid_with_flush(
                        proc_info.pid,
                        &proc_info.exe_name,
                        mode_for_app,
                        self.config.trim_memory,
                        &self.safety,
                        &mut self.manager,
                        false,
                    ) {
                        Ok(saved) => {
                            applied_count += 1;
                            any_recorded = true;
                            total_saved += saved;
                        }
                        Err(err) => {
                            if self.logged_skip_pids.insert(proc_info.pid) {
                                push_log(
                                    &mut self.logs,
                                    LogLevel::Safety,
                                    format!(
                                        "[SKIP] PID {} ({}): {err}",
                                        proc_info.pid, proc_info.exe_name
                                    ),
                                    self.also_stdout,
                                );
                            }
                        }
                    }
                }

                if applied_count > 0 {
                    let tier_tag = if mode_for_app == ManagedMode::DeepNap {
                        "DEEP-NAP"
                    } else if target_set_lower.contains(&exe_lower) {
                        "NAP"
                    } else {
                        "AUTO-NAP"
                    };
                    push_log(
                        &mut self.logs,
                        LogLevel::Optimize,
                        format!(
                            "[{tier_tag}] {exe_lower} ({applied_count} proc) | RAM giảm: {}",
                            format_bytes(total_saved)
                        ),
                        self.also_stdout,
                    );
                }
            }

            if any_recorded {
                let _ = self.manager.flush();
            }

            if self.config.trim_memory {
                self.retrim_deep_napped(now);
            }
        }

        // Periodic Mem Reduct-style RAM clean check (runs whether watch is active or idle).
        if self.config.auto_clean_ram_enabled {
            let clean_interval =
                Duration::from_secs(self.config.auto_clean_ram_interval_mins.max(1) * 60);
            let elapsed = elapsed_since_last_ram_clean(
                now,
                self.last_ram_clean,
                Local::now(),
                self.last_ram_clean_wall,
            );
            if elapsed >= clean_interval {
                self.clean_ram_now(RamCleanReason::Periodic);
            }
        }

        let metrics_due = force_metrics
            || self.candidates_dirty
            || self.logs.len() != prev_log_len
            || now.duration_since(self.last_metrics_refresh) >= Duration::from_secs(1)
            || self.last_snapshot.is_none();

        if !metrics_due {
            if let Some(ref cached) = self.last_snapshot {
                return (cached.clone(), false);
            }
        }

        // Measure WinOpti's own RAM & CPU overhead and live system RAM/CPU usage.
        let self_pid = self.safety.self_pid();
        self.self_ram_bytes = win_api::get_process_memory_bytes(self_pid).unwrap_or(self.self_ram_bytes);
        self.self_cpu_percent = self.sample_pid_cpu(self_pid, now);
        if let Some(curr_sys) = win_api::get_system_cpu_times_100ns() {
            if let Some(prev_sys) = self.prev_sys_cpu {
                self.sys_cpu_percent = win_api::compute_system_cpu_percent(prev_sys, curr_sys);
            }
            self.prev_sys_cpu = Some(curr_sys);
        }
        if let Some(mem) = mem_clean::get_system_memory_info() {
            self.sys_ram_used_bytes = mem.used_bytes;
            self.sys_ram_total_bytes = mem.total_bytes;
            self.sys_ram_load_pct = mem.load_percent;
        }
        let next_ram_clean_secs = if self.config.auto_clean_ram_enabled {
            let interval_secs = self.config.auto_clean_ram_interval_mins.max(1) * 60;
            let elapsed = elapsed_since_last_ram_clean(
                Instant::now(),
                self.last_ram_clean,
                Local::now(),
                self.last_ram_clean_wall,
            )
            .as_secs();
            Some(interval_secs.saturating_sub(elapsed))
        } else {
            None
        };

        // Build per-target live metrics: special targets first, then currently auto-managed apps.
        let mut target_metrics = Vec::with_capacity(clean_targets.len());
        let mut total_ram_saved_bytes: i64 = 0;

        for target_display in &clean_targets {
            let exe_lower = target_display.to_ascii_lowercase();
            let Some(group) = proc_groups.get(&exe_lower) else {
                target_metrics.push(TargetMetrics {
                    exe_name: target_display.clone(),
                    process_count: 0,
                    status: AppStatus::NotRunning,
                    ram_before_bytes: 0,
                    ram_current_bytes: 0,
                    ram_saved_bytes: 0,
                    cpu_percent: 0.0,
                    mode: None,
                    is_special: true,
                });
                continue;
            };

            let m = self.compute_group_metric(
                group,
                &exe_lower,
                fg_exe_lower.as_deref(),
                &active_audio_exes,
                idle_threshold_secs,
                now,
                true,
            );
            total_ram_saved_bytes += m.ram_saved_bytes.max(0);
            target_metrics.push(m);
        }

        if self.config.auto_optimize_all {
            let mut auto_exes_set: HashSet<String> = self
                .manager
                .entries()
                .values()
                .map(|e| e.exe_name.to_ascii_lowercase())
                .filter(|exe| !target_set_lower.contains(exe))
                .collect();
            for exe in &auto_exes {
                auto_exes_set.insert(exe.clone());
            }
            let mut auto_all: Vec<String> = auto_exes_set.into_iter().collect();
            auto_all.sort();

            let mut auto_metrics = Vec::with_capacity(auto_all.len());
            for exe_lower in auto_all {
                if let Some(group) = proc_groups.get(&exe_lower) {
                    let m = self.compute_group_metric(
                        group,
                        &exe_lower,
                        fg_exe_lower.as_deref(),
                        &active_audio_exes,
                        idle_threshold_secs,
                        now,
                        false,
                    );
                    total_ram_saved_bytes += m.ram_saved_bytes.max(0);
                    auto_metrics.push(m);
                }
            }
            auto_metrics.sort_by(|a, b| {
                b.mode
                    .is_some()
                    .cmp(&a.mode.is_some())
                    .then_with(|| b.ram_saved_bytes.cmp(&a.ram_saved_bytes))
                    .then_with(|| b.ram_current_bytes.cmp(&a.ram_current_bytes))
            });
            target_metrics.extend(auto_metrics);
        }

        // Only scan system-wide candidate RAM when explicitly requested (e.g. picker opened/refreshed).
        if self.candidates_dirty {
            let mut running_candidates = Vec::new();
            for (exe_lower, group) in &proc_groups {
                if target_set_lower.contains(exe_lower) || excluded_set_lower.contains(exe_lower) {
                    continue;
                }
                let first = group[0];
                if self
                    .safety
                    .is_safe_to_manage(first.pid, &first.exe_name)
                    .is_err()
                {
                    continue;
                }
                if !group.iter().any(|p| self.is_pid_accessible(p.pid)) {
                    continue;
                }
                let ram_bytes: u64 = group
                    .iter()
                    .filter_map(|p| win_api::get_process_memory_bytes(p.pid))
                    .sum();
                if ram_bytes == 0 {
                    continue;
                }
                running_candidates.push(RunningAppCandidate {
                    exe_name: first.exe_name.clone(),
                    process_count: group.len(),
                    ram_bytes,
                    audio_active: active_audio_exes.contains(exe_lower),
                });
            }
            running_candidates.sort_by(|a, b| b.ram_bytes.cmp(&a.ram_bytes));
            self.cached_candidates = running_candidates;
            self.candidates_dirty = false;
        }

        let snap = DashboardSnapshot {
            running: self.running,
            watchdog_pid: self.watchdog_pid,
            foreground_exe: fg_exe_display,
            self_ram_bytes: self.self_ram_bytes,
            self_cpu_percent: self.self_cpu_percent,
            sys_ram_used_bytes: self.sys_ram_used_bytes,
            sys_ram_total_bytes: self.sys_ram_total_bytes,
            sys_ram_load_pct: self.sys_ram_load_pct,
            sys_cpu_percent: self.sys_cpu_percent,
            is_elevated: self.is_elevated,
            gpu_driver_summary: self.gpu_driver.info().summary.clone(),
            gpu_driver_supported: self.gpu_driver.info().supported,
            gpu_driver_active: self.gpu_driver.is_active(),
            gpu_driver_amd_frtc_supported: self.gpu_driver.info().amd_frtc_supported,
            gpu_driver_frtc_engaged: self.gpu_driver.is_frtc_engaged(),
            next_ram_clean_secs,
            auto_ram_clean_count: self.auto_ram_clean_count,
            last_auto_ram_clean_time: self.last_auto_ram_clean_time.clone(),
            total_ram_cleaned_bytes: self.total_ram_cleaned_bytes,
            total_managed_procs: self.manager.entries().len(),
            total_ram_saved_bytes,
            total_wakes: self.total_wakes,
            last_wake_ms: self.last_wake_ms,
            targets: target_metrics,
            running_candidates: self.cached_candidates.clone(),
            logs: self.logs.clone(),
        };
        self.last_metrics_refresh = now;
        self.last_snapshot = Some(snap.clone());
        (snap, true)
    }

    fn compute_group_metric(
        &mut self,
        group: &[&ProcessInfo],
        exe_lower: &str,
        fg_exe_lower: Option<&str>,
        active_audio_exes: &HashSet<String>,
        idle_threshold_secs: u64,
        now: Instant,
        is_special: bool,
    ) -> TargetMetrics {
        let mut ram_current: u64 = 0;
        let mut ram_before: u64 = 0;
        let mut cpu_sum: f32 = 0.0;
        let mut has_deep_nap = false;
        let mut has_napped = false;

        for p in group {
            let ws = win_api::get_process_memory_bytes(p.pid).unwrap_or(0);
            ram_current += ws;

            if let Some(entry) = self.manager.entries().get(&p.pid) {
                ram_before += entry.working_set_before;
                match entry.mode {
                    ManagedMode::DeepNap => has_deep_nap = true,
                    ManagedMode::Nap => has_napped = true,
                }
            } else {
                ram_before += ws;
            }

            cpu_sum += self.sample_pid_cpu(p.pid, now);
        }

        let managed_mode = if has_deep_nap {
            Some(ManagedMode::DeepNap)
        } else if has_napped {
            Some(ManagedMode::Nap)
        } else {
            None
        };

        let ram_saved = if managed_mode.is_some() {
            ram_before as i64 - ram_current as i64
        } else {
            0
        };

        let status = if has_deep_nap {
            AppStatus::DeepNapped
        } else if has_napped {
            AppStatus::Napped
        } else if fg_exe_lower == Some(exe_lower) {
            AppStatus::Active
        } else if self.config.skip_audio_playing && active_audio_exes.contains(exe_lower) {
            AppStatus::Audio
        } else {
            let elapsed = self
                .last_active
                .get(exe_lower)
                .map(|t| now.duration_since(*t).as_secs())
                .unwrap_or(0);
            AppStatus::Idle {
                elapsed_secs: elapsed.min(idle_threshold_secs),
                threshold_secs: idle_threshold_secs,
            }
        };

        TargetMetrics {
            exe_name: group[0].exe_name.clone(),
            process_count: group.len(),
            status,
            ram_before_bytes: ram_before,
            ram_current_bytes: ram_current,
            ram_saved_bytes: ram_saved,
            cpu_percent: cpu_sum.clamp(0.0, 100.0),
            mode: managed_mode,
            is_special,
        }
    }

    /// Periodically re-trim Working Set RAM for DeepNapped apps if they regrow >= 15 MB while idle.
    fn retrim_deep_napped(&mut self, now: Instant) {
        const RETRIM_INTERVAL_SECS: u64 = 15;
        const REGROW_THRESHOLD_BYTES: u64 = 15 * 1024 * 1024;

        let deep_pids: Vec<(u32, String)> = self
            .manager
            .entries()
            .values()
            .filter(|e| e.mode == ManagedMode::DeepNap)
            .map(|e| (e.pid, e.exe_name.clone()))
            .collect();

        let mut saved_by_exe: HashMap<String, i64> = HashMap::new();
        for (pid, exe_name) in deep_pids {
            let curr_ws = win_api::get_process_memory_bytes(pid).unwrap_or(0);
            match self.last_retrim.get(&pid).copied() {
                None => {
                    self.last_retrim.insert(pid, (now, curr_ws));
                }
                Some((last_t, baseline_ws)) => {
                    if now.duration_since(last_t) < Duration::from_secs(RETRIM_INTERVAL_SECS) {
                        continue;
                    }
                    if curr_ws >= baseline_ws.saturating_add(REGROW_THRESHOLD_BYTES) {
                        let _ = win_api::trim_working_set(pid);
                        let after_ws = win_api::get_process_memory_bytes(pid).unwrap_or(curr_ws);
                        self.last_retrim.insert(pid, (now, after_ws));
                        let saved = curr_ws as i64 - after_ws as i64;
                        if saved > 0 {
                            *saved_by_exe.entry(exe_name.to_ascii_lowercase()).or_insert(0) += saved;
                        }
                    } else {
                        self.last_retrim.insert(pid, (now, baseline_ws.min(curr_ws)));
                    }
                }
            }
        }

        for (exe, saved) in saved_by_exe {
            push_log(
                &mut self.logs,
                LogLevel::Optimize,
                format!("[RE-TRIM] {exe} | RAM giảm thêm: {}", format_bytes(saved)),
                self.also_stdout,
            );
        }
    }

    fn build_empty_snapshot(&self) -> DashboardSnapshot {
        DashboardSnapshot {
            running: self.running,
            watchdog_pid: self.watchdog_pid,
            foreground_exe: None,
            self_ram_bytes: self.self_ram_bytes,
            self_cpu_percent: self.self_cpu_percent,
            sys_ram_used_bytes: self.sys_ram_used_bytes,
            sys_ram_total_bytes: self.sys_ram_total_bytes,
            sys_ram_load_pct: self.sys_ram_load_pct,
            sys_cpu_percent: self.sys_cpu_percent,
            is_elevated: self.is_elevated,
            gpu_driver_summary: self.gpu_driver.info().summary.clone(),
            gpu_driver_supported: self.gpu_driver.info().supported,
            gpu_driver_active: self.gpu_driver.is_active(),
            gpu_driver_amd_frtc_supported: self.gpu_driver.info().amd_frtc_supported,
            gpu_driver_frtc_engaged: self.gpu_driver.is_frtc_engaged(),
            next_ram_clean_secs: None,
            auto_ram_clean_count: self.auto_ram_clean_count,
            last_auto_ram_clean_time: self.last_auto_ram_clean_time.clone(),
            total_ram_cleaned_bytes: self.total_ram_cleaned_bytes,
            total_managed_procs: self.manager.entries().len(),
            total_ram_saved_bytes: 0,
            total_wakes: self.total_wakes,
            last_wake_ms: self.last_wake_ms,
            targets: Vec::new(),
            running_candidates: self.cached_candidates.clone(),
            logs: self.logs.clone(),
        }
    }
}

/// Spawn the background engine worker used by the Native GUI.
pub fn spawn_engine_worker(
    state_path: PathBuf,
    initial_config: AppConfig,
    repaint_cb: Box<dyn Fn() + Send + Sync>,
) -> EngineHandle {
    let (cmd_tx, cmd_rx): (Sender<EngineCommand>, Receiver<EngineCommand>) = mpsc::channel();
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let snapshot = Arc::new(Mutex::new(DashboardSnapshot::default()));
    let snapshot_clone = Arc::clone(&snapshot);
    let wake_tx_worker = wake_tx.clone();

    let join_handle = std::thread::spawn(move || {
        let mut core = EngineCore::new(state_path, initial_config.clone(), wake_tx_worker, false);
        if initial_config.first_run_completed && initial_config.auto_start_engine {
            core.start(initial_config);
        } else {
            push_log(
                &mut core.logs,
                LogLevel::Info,
                "[READY] Lần đầu chạy: nhấn 'Bắt đầu' để tự động tối ưu mọi app đang mở & mới mở.",
                false,
            );
        }

        let (initial_snap, _) = core.tick(true);
        if let Ok(mut guard) = snapshot_clone.lock() {
            *guard = initial_snap;
        }
        repaint_cb();

        loop {
            let mut should_exit = false;
            let mut force_metrics = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                force_metrics = true;
                match cmd {
                    EngineCommand::Start(cfg) => core.start(cfg),
                    EngineCommand::Stop => core.stop(),
                    EngineCommand::ToggleStartStop => {
                        if core.running {
                            core.stop();
                        } else {
                            core.start(core.config.clone());
                        }
                    }
                    EngineCommand::UpdateConfig(cfg) => {
                        let old_targets: HashSet<String> = core
                            .config
                            .targets
                            .iter()
                            .map(|s| s.to_ascii_lowercase())
                            .collect();
                        let new_targets: HashSet<String> =
                            cfg.targets.iter().map(|s| s.to_ascii_lowercase()).collect();
                        let old_excluded: HashSet<String> = core
                            .config
                            .excluded_targets
                            .iter()
                            .map(|s| s.to_ascii_lowercase())
                            .collect();
                        let new_excluded: HashSet<String> = cfg
                            .excluded_targets
                            .iter()
                            .map(|s| s.to_ascii_lowercase())
                            .collect();

                        // If a user removed a target while it was frozen/napped, restore it immediately
                        // (if auto_optimize_all is still on, it can re-enter Soft Nap after idle_seconds).
                        for removed in old_targets.difference(&new_targets) {
                            let restored = core.manager.restore_by_exe(removed);
                            if !restored.is_empty() {
                                push_log(
                                    &mut core.logs,
                                    LogLevel::Wake,
                                    format!("[WAKE] Đã gỡ khỏi danh sách riêng và khôi phục {removed}"),
                                    false,
                                );
                            }
                        }

                        // If an app was added to excluded_targets, restore immediately and log.
                        for excl in new_excluded.difference(&old_excluded) {
                            let restored = core.manager.restore_by_exe(excl);
                            push_log(
                                &mut core.logs,
                                LogLevel::Wake,
                                if restored.is_empty() {
                                    format!("[EXCLUDE] Đã chừa {excl} khỏi tối ưu tự động")
                                } else {
                                    format!("[EXCLUDE] Đã chừa và mở lại {excl}")
                                },
                                false,
                            );
                        }

                        // If auto_optimize_all was turned OFF, restore any auto-managed apps not in targets.
                        if core.config.auto_optimize_all && !cfg.auto_optimize_all {
                            let non_target_exes: Vec<String> = core
                                .manager
                                .entries()
                                .values()
                                .map(|e| e.exe_name.to_ascii_lowercase())
                                .filter(|exe| !new_targets.contains(exe))
                                .collect::<HashSet<_>>()
                                .into_iter()
                                .collect();
                            for exe in non_target_exes {
                                let _ = core.manager.restore_by_exe(&exe);
                            }
                            push_log(
                                &mut core.logs,
                                LogLevel::Info,
                                "[INFO] Đã tắt tự tối ưu toàn bộ app nền và khôi phục các app tự động.",
                                false,
                            );
                        }

                        if old_targets != new_targets || old_excluded != new_excluded {
                            core.candidates_dirty = true;
                        }
                        if !core.config.auto_clean_ram_enabled && cfg.auto_clean_ram_enabled {
                            core.last_ram_clean = Instant::now();
                            core.last_ram_clean_wall = Local::now();
                        }
                        core.config = cfg;
                        core.sync_gpu_driver_limit();
                    }
                    EngineCommand::ManualApply { exe_name, mode } => {
                        core.manual_apply(&exe_name, mode);
                    }
                    EngineCommand::ManualWake { exe_name } => {
                        core.manual_wake(&exe_name);
                    }
                    EngineCommand::CleanRamNow => {
                        core.clean_ram_now(RamCleanReason::Manual);
                    }
                    EngineCommand::RecoverAll => {
                        core.recover_all();
                    }
                    EngineCommand::RefreshCandidates => {
                        core.candidates_dirty = true;
                    }
                    EngineCommand::ClearLogs => {
                        core.logs.clear();
                    }
                    EngineCommand::Shutdown => {
                        core.stop();
                        should_exit = true;
                    }
                }
            }

            if should_exit {
                let final_snap = core.build_empty_snapshot();
                if let Ok(mut guard) = snapshot_clone.lock() {
                    *guard = final_snap;
                }
                break;
            }

            let (snap, should_repaint) = core.tick(force_metrics);
            if should_repaint {
                if let Ok(mut guard) = snapshot_clone.lock() {
                    *guard = snap;
                }
                repaint_cb();
            }

            let wait_ms = if core.running {
                core.config.poll_interval_ms.clamp(50, 1000)
            } else {
                1200
            };
            let _ = wake_rx.recv_timeout(Duration::from_millis(wait_ms));
            while wake_rx.try_recv().is_ok() {}
        }
    });

    EngineHandle {
        cmd_tx,
        wake_tx,
        snapshot,
        join_handle: Some(join_handle),
    }
}

/// Headless CLI watch loop (unchanged behavior for terminal users).
pub fn run_watch(config: AppConfig, state_path: PathBuf) -> Result<()> {
    let shutdown = Arc::new(AtomicBool::new(false));
    win_api::install_ctrl_handler(Arc::clone(&shutdown))?;

    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let mut core = EngineCore::new(state_path, config.clone(), wake_tx, true);
    let filtered = filter_targets(&config.targets, &mut core.logs, true);
    if !config.auto_optimize_all && filtered.is_empty() {
        return Err(anyhow!(
            "No valid targets configured after safety filtering. Add safe app names to config.toml or --targets."
        ));
    }

    core.start(config);
    println!("[{}] Press Ctrl+C to restore all processes and exit safely.", ts());

    while !shutdown.load(Ordering::SeqCst) {
        let _ = core.tick(false);
        let wait_ms = core.config.poll_interval_ms.clamp(50, 1000);
        let _ = wake_rx.recv_timeout(Duration::from_millis(wait_ms));
        while wake_rx.try_recv().is_ok() {}
    }

    println!("\n[{}] Shutting down safely, restoring managed processes...", ts());
    core.stop();
    Ok(())
}

fn current_fg_is_desktop_utility() -> bool {
    let Some(fg_pid) = win_api::get_foreground_pid() else {
        return false;
    };
    win_api::list_processes()
        .ok()
        .and_then(|procs| procs.into_iter().find(|p| p.pid == fg_pid))
        .map(|p| gpu_driver::is_desktop_utility_exe(&p.exe_name))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trip_toml() {
        let unique = format!(
            "optimize_core_cfg_test_{}_{}.toml",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let path = std::env::temp_dir().join(unique);
        let cfg = AppConfig {
            first_run_completed: true,
            auto_start_engine: true,
            minimize_to_tray: true,
            auto_optimize_all: true,
            mode: ManagedMode::DeepNap,
            idle_seconds: 25,
            poll_interval_ms: 200,
            skip_audio_playing: false,
            trim_memory: true,
            enable_watchdog: true,
            auto_clean_ram_enabled: true,
            auto_clean_ram_interval_mins: 12,
            gpu_driver_fps_limit_enabled: true,
            gpu_driver_bg_fps: 25,
            amd_gpu_limit_mode: AmdGpuLimitMode::FrtcDynamic,
            excluded_targets: vec!["spotify.exe".to_string()],
            targets: vec!["notepad.exe".to_string(), "discord.exe".to_string()],
        };
        cfg.save(&path).expect("save config should succeed");
        let loaded = AppConfig::load_or_default(&path).expect("load config should succeed");
        assert!(loaded.first_run_completed);
        assert!(loaded.auto_start_engine);
        assert!(loaded.minimize_to_tray);
        assert!(loaded.auto_optimize_all);
        assert_eq!(loaded.mode, ManagedMode::DeepNap);
        assert_eq!(loaded.idle_seconds, 25);
        assert!(!loaded.skip_audio_playing);
        assert!(loaded.auto_clean_ram_enabled);
        assert_eq!(loaded.auto_clean_ram_interval_mins, 12);
        assert!(loaded.gpu_driver_fps_limit_enabled);
        assert_eq!(loaded.gpu_driver_bg_fps, 25);
        assert_eq!(loaded.amd_gpu_limit_mode, AmdGpuLimitMode::FrtcDynamic);
        assert_eq!(loaded.excluded_targets, vec!["spotify.exe"]);
        assert_eq!(loaded.targets, vec!["notepad.exe", "discord.exe"]);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn ram_clean_elapsed_handles_sleep_and_clock_rollback() {
        let now_mono = Instant::now();
        let last_mono = now_mono - Duration::from_secs(30);
        let now_wall = Local::now();
        // Simulated sleep/hibernation: monotonic advanced 30s, wall clock advanced 20m.
        let last_wall_sleep = now_wall - chrono::Duration::minutes(20);
        let elapsed_sleep =
            elapsed_since_last_ram_clean(now_mono, last_mono, now_wall, last_wall_sleep);
        assert!(
            elapsed_sleep >= Duration::from_secs(1200),
            "Expected >= 1200s after simulated sleep, got {:?}",
            elapsed_sleep
        );

        // Simulated backwards NTP clock adjustment: wall delta is negative -> falls back to mono (30s).
        let last_wall_future = now_wall + chrono::Duration::minutes(10);
        let elapsed_rollback =
            elapsed_since_last_ram_clean(now_mono, last_mono, now_wall, last_wall_future);
        assert!(elapsed_rollback >= Duration::from_secs(30));
        assert!(elapsed_rollback < Duration::from_secs(35));
    }

    #[test]
    fn engine_worker_start_stop_with_default_config() {
        let unique = format!(
            "optimize_core_worker_test_{}_{}.json",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let state_path = std::env::temp_dir().join(unique);
        let mut cfg = AppConfig::default();
        cfg.enable_watchdog = false;

        let mut handle = spawn_engine_worker(
            state_path.clone(),
            cfg.clone(),
            Box::new(|| {}),
        );

        handle.send(EngineCommand::Start(cfg));

        let mut started = false;
        let mut last_snap = handle.snapshot();
        for _ in 0..300 {
            last_snap = handle.snapshot();
            if last_snap.running && last_snap.logs.iter().any(|l| l.message.contains("[START]")) {
                started = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            started,
            "Engine worker should transition to running and log [START] (running={}, logs={:?})",
            last_snap.running,
            last_snap
                .logs
                .iter()
                .map(|l| l.message.as_str())
                .collect::<Vec<_>>()
        );

        handle.send(EngineCommand::Stop);
        handle.shutdown_and_join();

        let _ = fs::remove_file(state_path);
    }
}
