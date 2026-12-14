use crate::state::recover_from_journal;
use crate::win_api;
use anyhow::{Context, Result};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Spawn an isolated background watchdog process that waits for the parent PID to exit.
/// If the parent crashes or is force-killed, the watchdog immediately restores all processes
/// listed in `state_path`.
pub fn spawn_watchdog(parent_pid: u32, state_path: &Path) -> Result<Child> {
    let exe = std::env::current_exe().context("Failed to resolve current executable path")?;
    let child = Command::new(exe)
        .arg("--internal-watchdog")
        .arg(parent_pid.to_string())
        .arg("--state-file")
        .arg(state_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .context("Failed to spawn safety watchdog")?;
    Ok(child)
}

/// Watchdog entry point: waits for `parent_pid` to terminate, then heals any leftover frozen state.
pub fn run_watchdog(parent_pid: u32, state_path: &Path) -> Result<()> {
    win_api::wait_for_process_exit(parent_pid)?;
    if state_path.exists() {
        let _ = recover_from_journal(state_path);
    }
    Ok(())
}
