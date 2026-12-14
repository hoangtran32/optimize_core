use anyhow::{anyhow, Context, Result};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use windows::core::PCWSTR;
use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
};

const TASK_NAME: &str = "WinOptiAutoStart";
const LEGACY_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const LEGACY_VALUE_NAME: &str = "WinOpti";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn resolve_abs_config_and_dir(config_path: &Path) -> (PathBuf, PathBuf) {
    let abs_config = if config_path.is_absolute() {
        config_path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(config_path)
    };
    let work_dir = abs_config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    (abs_config, work_dir)
}

/// Build the Windows Task Scheduler XML for elevated ONLOGON auto-start with no UAC prompt at boot.
pub fn build_task_xml(exe_path: &Path, config_path: &Path) -> String {
    let (abs_config, work_dir) = resolve_abs_config_and_dir(config_path);
    let exe_esc = xml_escape(&exe_path.display().to_string());
    let args_esc = xml_escape(&format!("gui --config \"{}\"", abs_config.display()));
    let dir_esc = xml_escape(&work_dir.display().to_string());

    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>WinOpti Auto-Start (Elevated without UAC prompt at logon)</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe_esc}</Command>
      <Arguments>{args_esc}</Arguments>
      <WorkingDirectory>{dir_esc}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
    )
}

fn encode_utf16_le_with_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.push(0xFF);
    bytes.push(0xFE);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Best-effort cleanup of the legacy HKCU\...\Run\WinOpti value from earlier builds.
fn remove_legacy_registry_run() {
    let subkey = to_wide_null(LEGACY_RUN_SUBKEY);
    let value_name = to_wide_null(LEGACY_VALUE_NAME);
    let mut hkey = HKEY::default();
    let open_res = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if open_res == WIN32_ERROR(0) {
        let _guard = RegKeyGuard(hkey);
        unsafe {
            let _ = RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr()));
        }
    }
}

/// Check whether the Task Scheduler auto-start task is registered.
pub fn is_startup_enabled() -> bool {
    Command::new("schtasks.exe")
        .args(["/Query", "/TN", TASK_NAME])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Register or remove the elevated Task Scheduler logon task (`WinOptiAutoStart`).
pub fn set_startup_enabled(enable: bool, config_path: &Path) -> Result<()> {
    remove_legacy_registry_run();

    if enable {
        let exe = std::env::current_exe().context("Không xác định được đường dẫn file thực thi")?;
        let xml = build_task_xml(&exe, config_path);
        let xml_path = std::env::temp_dir().join(format!("winopti_task_{}.xml", std::process::id()));
        fs::write(&xml_path, encode_utf16_le_with_bom(&xml))
            .context("Không ghi được file XML tạm cho Task Scheduler")?;

        let output = Command::new("schtasks.exe")
            .arg("/Create")
            .arg("/F")
            .arg("/TN")
            .arg(TASK_NAME)
            .arg("/XML")
            .arg(&xml_path)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        let _ = fs::remove_file(&xml_path);

        let out = output.context("Không chạy được schtasks.exe")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(anyhow!(
                "Không đăng ký được Task Scheduler (hãy chạy WinOpti với quyền Administrator): {detail}"
            ));
        }
    } else if is_startup_enabled() {
        let out = Command::new("schtasks.exe")
            .args(["/Delete", "/F", "/TN", TASK_NAME])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("Không chạy được schtasks.exe")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(anyhow!("Không xóa được Task Scheduler: {stderr}"));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_task_xml_has_highest_privileges_and_battery_flags() {
        let exe = PathBuf::from(r"E:\optimize_core\target\release\optimize_core.exe");
        let cfg = PathBuf::from(r"E:\optimize_core\config.toml");
        let xml = build_task_xml(&exe, &cfg);

        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains(r"<Command>E:\optimize_core\target\release\optimize_core.exe</Command>"));
        assert!(xml.contains(r"<Arguments>gui --config &quot;E:\optimize_core\config.toml&quot;</Arguments>"));
        assert!(xml.contains(r"<WorkingDirectory>E:\optimize_core</WorkingDirectory>"));
    }
}
