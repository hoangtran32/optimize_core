#![windows_subsystem = "windows"]

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand, ValueEnum};
use optimize_core::{
    audio,
    engine::{apply_mode_to_pid, default_state_path, format_bytes, run_watch, AppConfig},
    gui, mem_clean,
    safety::SafetyGuard,
    state::{recover_from_journal, ManagedMode, RuntimeManager},
    watchdog, win_api,
};
use std::path::PathBuf;
use windows::core::w;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::Threading::CreateMutexW;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliMode {
    Nap,
    DeepNap,
}

impl From<CliMode> for ManagedMode {
    fn from(m: CliMode) -> Self {
        match m {
            CliMode::Nap => ManagedMode::Nap,
            CliMode::DeepNap => ManagedMode::DeepNap,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "optimize_core",
    version,
    about = "WinOpti — Safety-first Windows Soft Nap Max Resource Optimizer"
)]
struct Cli {
    /// Internal watchdog mode (spawned automatically by watch)
    #[arg(long, hide = true)]
    internal_watchdog: Option<u32>,

    #[arg(long, hide = true)]
    state_file: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Launch the native desktop GUI (default when run with no arguments)
    Gui {
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,
    },
    /// Monitor foreground focus and automatically nap/freeze idle target apps
    Watch {
        #[arg(long, default_value = "config.toml")]
        config: PathBuf,

        #[arg(long, value_enum)]
        mode: Option<CliMode>,

        #[arg(long, value_delimiter = ',')]
        targets: Option<Vec<String>>,

        #[arg(long)]
        idle: Option<u64>,
    },
    /// Put a specific PID or executable name into 5-layer Soft Nap Max
    Nap {
        target: String,
        #[arg(long, default_value_t = true)]
        trim: bool,
    },
    /// Resume and restore normal priority for a specific PID or executable name
    Resume { target: String },
    /// Emergency recovery: restore all processes recorded in frozen_state.json
    Recover,
    /// Clean system RAM now (Mem Reduct-style Working Set trim + Standby purge when elevated)
    CleanRam,
    /// List running processes with RAM usage, audio state, and safety status
    List,
}

fn resolve_target_pids(target: &str) -> Result<Vec<(u32, String)>> {
    let procs = win_api::list_processes()?;
    if let Ok(pid) = target.trim().parse::<u32>() {
        let found: Vec<(u32, String)> = procs
            .into_iter()
            .filter(|p| p.pid == pid)
            .map(|p| (p.pid, p.exe_name))
            .collect();
        if found.is_empty() {
            return Err(anyhow!("No running process found with PID {pid}"));
        }
        return Ok(found);
    }

    let lower = target.trim().to_ascii_lowercase();
    if SafetyGuard::is_denylisted(&lower) {
        return Err(anyhow!(
            "Refused '{target}': protected by hardcoded system/anti-cheat denylist"
        ));
    }

    let found: Vec<(u32, String)> = procs
        .into_iter()
        .filter(|p| p.exe_name.to_ascii_lowercase() == lower)
        .map(|p| (p.pid, p.exe_name))
        .collect();
    if found.is_empty() {
        return Err(anyhow!("No running process found matching '{target}'"));
    }
    Ok(found)
}

fn run_oneshot_apply(target: &str, mode: ManagedMode, trim: bool) -> Result<()> {
    let safety = SafetyGuard::new();
    let matches = resolve_target_pids(target)?;
    let state_path = default_state_path();
    let mut manager = RuntimeManager::new(&state_path);

    // Prevent RuntimeManager::drop from immediately undoing a deliberate one-shot freeze/nap.
    // Instead, persist the journal on disk so `resume` or `recover` can restore it later.
    let mut ok_count = 0usize;
    let mut total_saved: i64 = 0;
    for (pid, exe_name) in matches {
        match apply_mode_to_pid(pid, &exe_name, mode, trim, &safety, &mut manager) {
            Ok(saved) => {
                ok_count += 1;
                total_saved += saved;
                println!(
                    "[OK] Applied {mode} to PID {pid} ({exe_name}) | RAM delta: {}",
                    format_bytes(saved)
                );
            }
            Err(err) => {
                eprintln!("[REFUSED] PID {pid} ({exe_name}): {err}");
            }
        }
    }

    if ok_count == 0 {
        return Err(anyhow!("No processes were modified for target '{target}'"));
    }

    // Forget the manager so Drop does not immediately undo the one-shot action;
    // the entries remain safely persisted in frozen_state.json for `resume` / `recover`.
    std::mem::forget(manager);
    println!(
        "Done ({ok_count} process(es), total RAM delta: {}). Run `optimize_core recover` or `optimize_core resume {target}` to restore.",
        format_bytes(total_saved)
    );
    Ok(())
}

fn run_oneshot_resume(target: &str) -> Result<()> {
    let state_path = default_state_path();
    let mut manager = RuntimeManager::new(&state_path);
    let mut restored_any = false;

    if let Ok(pid) = target.trim().parse::<u32>() {
        if let Some(entry) = manager.restore_pid(pid)? {
            println!(
                "[OK] Restored {} PID {pid} ({}) from journal",
                entry.mode, entry.exe_name
            );
            restored_any = true;
        } else {
            // Fallback: attempt direct priority/QoS restore even if not in journal
            let _ = win_api::restore_soft_nap(pid, 0);
            println!("[OK] Sent direct normal priority restore to PID {pid}");
            restored_any = true;
        }
    } else {
        let results = manager.restore_by_exe(target.trim());
        for (entry, res) in results {
            match res {
                Ok(()) => {
                    println!(
                        "[OK] Restored {} PID {} ({}) from journal",
                        entry.mode, entry.pid, entry.exe_name
                    );
                    restored_any = true;
                }
                Err(err) => eprintln!(
                    "[ERR] Failed restoring PID {} ({}): {err}",
                    entry.pid, entry.exe_name
                ),
            }
        }
        if !restored_any {
            if let Ok(matches) = resolve_target_pids(target) {
                for (pid, exe_name) in matches {
                    let _ = win_api::restore_soft_nap(pid, 0);
                    println!("[OK] Sent direct normal priority restore to PID {pid} ({exe_name})");
                    restored_any = true;
                }
            }
        }
    }

    std::mem::forget(manager);
    if !restored_any {
        return Err(anyhow!("Could not find or restore '{target}'"));
    }
    Ok(())
}

fn run_recover() -> Result<()> {
    let state_path = default_state_path();
    let summary = recover_from_journal(&state_path);
    if summary.total == 0 {
        println!("No leftover state in {}. Nothing to recover.", state_path.display());
        return Ok(());
    }
    println!(
        "Recovery complete: total={}, restored={}, already_exited={}, skipped_reused_pid={}",
        summary.total, summary.restored, summary.skipped_exited, summary.skipped_reused_pid
    );
    for err in summary.errors {
        eprintln!("[ERR] {err}");
    }
    Ok(())
}

fn run_list() -> Result<()> {
    let safety = SafetyGuard::new();
    let audio_pids = audio::get_active_audio_pids();
    let mut procs = win_api::list_processes()?;
    procs.sort_by(|a, b| a.exe_name.to_lowercase().cmp(&b.exe_name.to_lowercase()));

    println!(
        "{:<8} {:<30} {:>10} {:<7} {}",
        "PID", "EXE", "RAM", "AUDIO", "SAFETY"
    );
    println!("{}", "-".repeat(78));
    for p in procs {
        let ram = win_api::get_process_memory_bytes(p.pid)
            .map(|b| format_bytes(b as i64))
            .unwrap_or_else(|| "-".to_string());
        let audio = if audio_pids.contains(&p.pid) {
            "ACTIVE"
        } else {
            "-"
        };
        let status = match safety.is_safe_to_manage(p.pid, &p.exe_name) {
            Ok(()) => "SAFE".to_string(),
            Err(_) => "PROTECTED".to_string(),
        };
        println!(
            "{:<8} {:<30} {:>10} {:<7} {}",
            p.pid, p.exe_name, ram, audio, status
        );
    }
    Ok(())
}

fn run_clean_ram() -> Result<()> {
    let safety = SafetyGuard::new();
    let report = mem_clean::clean_system_ram(&safety);
    let delta_str = if report.freed_bytes >= 0 {
        format!("-{}", format_bytes(report.freed_bytes))
    } else {
        format!("+{}", format_bytes(report.freed_bytes.abs()))
    };
    println!(
        "RAM Clean complete | Before: {} | After: {} | Delta: {} | Trimmed Procs: {} | Elevated: {} | FileCache: {} | Modified Flushed: {} | Standby Purged: {} | Combined: {}",
        format_bytes(report.before_used_bytes as i64),
        format_bytes(report.after_used_bytes as i64),
        delta_str,
        report.trimmed_procs,
        report.is_elevated,
        report.file_cache_cleared,
        report.modified_flushed,
        report.standby_purged,
        report.combined_pages
    );
    Ok(())
}

fn attach_parent_console() {
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn append_crash_log(msg: &str) {
    let exe_log = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("winopti_crash.log")));
    let fallback_log = std::env::temp_dir().join("winopti_crash.log");

    for path in [exe_log, Some(fallback_log)].into_iter().flatten() {
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, msg.as_bytes()));
        if written.is_ok() {
            break;
        }
    }
}

fn default_config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("config.toml")))
        .unwrap_or_else(|| PathBuf::from("config.toml"))
}

enum SingleInstance {
    Acquired(Option<win_api::OwnedHandle>),
    AlreadyRunning,
}

fn acquire_single_instance_guard() -> SingleInstance {
    unsafe {
        match CreateMutexW(None, false, w!("Local\\WinOpti_SingleInstance_Mutex")) {
            Ok(handle) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    if let Some(hwnd) = win_api::find_window_by_title(gui::WINDOW_TITLE) {
                        win_api::show_and_focus_window(hwnd);
                    }
                    let _ = win_api::OwnedHandle::from_raw(handle);
                    SingleInstance::AlreadyRunning
                } else {
                    SingleInstance::Acquired(win_api::OwnedHandle::from_raw(handle).ok())
                }
            }
            Err(_) => SingleInstance::Acquired(None),
        }
    }
}

fn install_crash_log_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!(
            "[{}] PANIC: {info}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
        append_crash_log(&msg);
    }));
}

fn main() -> Result<()> {
    install_crash_log_hook();
    let cli = Cli::parse();

    if let Some(parent_pid) = cli.internal_watchdog {
        let state_path = cli.state_file.unwrap_or_else(default_state_path);
        return watchdog::run_watchdog(parent_pid, &state_path);
    }

    let Some(command) = cli.command else {
        let _instance_guard = match acquire_single_instance_guard() {
            SingleInstance::Acquired(g) => g,
            SingleInstance::AlreadyRunning => return Ok(()),
        };
        let res = gui::run_gui(default_config_path());
        if let Err(ref err) = res {
            let msg = format!(
                "[{}] GUI ERROR: {err:#}\n",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
            );
            append_crash_log(&msg);
        }
        return res;
    };

    if !matches!(command, Commands::Gui { .. }) {
        attach_parent_console();
    }

    match command {
        Commands::Gui { config } => {
            let _instance_guard = match acquire_single_instance_guard() {
                SingleInstance::Acquired(g) => g,
                SingleInstance::AlreadyRunning => return Ok(()),
            };
            let res = gui::run_gui(config);
            if let Err(ref err) = res {
                let msg = format!(
                    "[{}] GUI ERROR: {err:#}\n",
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                );
                append_crash_log(&msg);
            }
            res
        }
        Commands::Watch {
            config,
            mode,
            targets,
            idle,
        } => {
            let mut cfg = AppConfig::load_or_default(&config)?;
            if let Some(m) = mode {
                cfg.mode = m.into();
            }
            if let Some(t) = targets {
                cfg.targets = t;
            }
            if let Some(secs) = idle {
                cfg.idle_seconds = secs;
            }
            run_watch(cfg, default_state_path())
        }
        Commands::Nap { target, trim } => run_oneshot_apply(&target, ManagedMode::Nap, trim),
        Commands::Resume { target } => run_oneshot_resume(&target),
        Commands::Recover => run_recover(),
        Commands::CleanRam => run_clean_ram(),
        Commands::List => run_list(),
    }
}
