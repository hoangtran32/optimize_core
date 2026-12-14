use crate::win_api::{current_pid, get_process_session_id, list_processes};
use std::collections::{HashMap, HashSet};

/// Hardcoded system, UI shell, terminal, security, and anti-cheat executables
/// that optimize_core will NEVER nap or freeze under any circumstances.
const DENYLIST: &[&str] = &[
    // Windows kernel & core services
    "system",
    "secure system",
    "registry",
    "memory compression",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "lsaiso.exe",
    "svchost.exe",
    "winlogon.exe",
    "dwm.exe",
    "fontdrvhost.exe",
    "sihost.exe",
    "ctfmon.exe",
    "audiodg.exe",
    "spoolsv.exe",
    "dllhost.exe",
    "wmiprvse.exe",
    "trustedinstaller.exe",
    "tiworker.exe",
    "dashost.exe",
    "taskhostw.exe",
    "rundll32.exe",
    "alg.exe",
    "dax3api.exe",
    "officeclicktorun.exe",
    // Desktop shell & input
    "explorer.exe",
    "taskmgr.exe",
    "runtimebroker.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
    "textinputhost.exe",
    "applicationframehost.exe",
    // Terminals & shells (avoid freezing the user's control console)
    "conhost.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "windowsterminal.exe",
    "openconsole.exe",
    // Security & Windows Defender
    "msmpeng.exe",
    "mpdefendercoreservice.exe",
    "defenderaiplatformhost.exe",
    "nissrv.exe",
    "securityhealthservice.exe",
    "securityhealthsystray.exe",
    // Anti-Cheat & game launcher services
    "vgtray.exe",
    "vgc.exe",
    "easyanticheat.exe",
    "easyanticheat_eos.exe",
    "beservice.exe",
    "faceitservice.exe",
    "faceitclient.exe",
    "riotclientservices.exe",
    "steamservice.exe",
    // WinOpti itself (protects extra instances / watchdog processes)
    "optimize_core.exe",
    // GPU driver containers
    "nvcontainer.exe",
    "nvdisplay.container.exe",
    "amdrsserv.exe",
    "radeonsoftware.exe",
];

/// Guards against ever suspending or throttling self, ancestor shells/IDEs, or critical OS processes.
#[derive(Debug, Clone)]
pub struct SafetyGuard {
    self_pid: u32,
    ancestor_pids: HashSet<u32>,
    current_session_id: Option<u32>,
}

impl SafetyGuard {
    /// Build a SafetyGuard from the live process tree, recording up to 5 ancestor PIDs
    /// and the current interactive session ID (to isolate Session 0 system services).
    pub fn new() -> Self {
        let self_pid = current_pid();
        let current_session_id = get_process_session_id(self_pid);
        let mut ancestor_pids = HashSet::new();

        if let Ok(procs) = list_processes() {
            let ppid_map: HashMap<u32, u32> = procs.into_iter().map(|p| (p.pid, p.ppid)).collect();
            let mut cursor = self_pid;
            for _ in 0..5 {
                match ppid_map.get(&cursor).copied() {
                    Some(ppid) if ppid > 4 && ppid != cursor && !ancestor_pids.contains(&ppid) => {
                        ancestor_pids.insert(ppid);
                        cursor = ppid;
                    }
                    _ => break,
                }
            }
        }

        Self {
            self_pid,
            ancestor_pids,
            current_session_id,
        }
    }

    #[cfg(test)]
    pub fn from_parts(self_pid: u32, ancestor_pids: HashSet<u32>) -> Self {
        Self {
            self_pid,
            ancestor_pids,
            current_session_id: None,
        }
    }

    #[cfg(test)]
    pub fn from_parts_with_session(
        self_pid: u32,
        ancestor_pids: HashSet<u32>,
        current_session_id: Option<u32>,
    ) -> Self {
        Self {
            self_pid,
            ancestor_pids,
            current_session_id,
        }
    }

    pub fn self_pid(&self) -> u32 {
        self.self_pid
    }

    /// Returns true if the executable name belongs to the hardcoded critical denylist.
    pub fn is_denylisted(exe_name: &str) -> bool {
        let lower = exe_name.trim().to_ascii_lowercase();
        DENYLIST.contains(&lower.as_str())
    }

    /// Validates whether a target PID + exe_name may be managed (Soft Napped or trimmed).
    pub fn is_safe_to_manage(&self, pid: u32, exe_name: &str) -> Result<(), String> {
        let pid_session = if self.current_session_id.is_some() {
            get_process_session_id(pid)
        } else {
            None
        };
        self.is_safe_to_manage_in_session(pid, exe_name, pid_session)
    }

    /// Session-aware validation helper (allows deterministic unit testing without OS calls).
    pub fn is_safe_to_manage_in_session(
        &self,
        pid: u32,
        exe_name: &str,
        pid_session: Option<u32>,
    ) -> Result<(), String> {
        if pid == 0 || pid == 4 {
            return Err(format!("Refused PID {pid}: kernel/system pseudo-process"));
        }
        if pid == self.self_pid {
            return Err(format!("Refused PID {pid}: cannot manage self"));
        }
        if self.ancestor_pids.contains(&pid) {
            return Err(format!(
                "Refused PID {pid} ({exe_name}): ancestor shell/IDE process"
            ));
        }
        if let (Some(my_sess), Some(sess)) = (self.current_session_id, pid_session) {
            if sess == 0 || sess != my_sess {
                return Err(format!(
                    "Refused PID {pid} ({exe_name}): Session {sess} / system service"
                ));
            }
        }
        if Self::is_denylisted(exe_name) {
            return Err(format!(
                "Refused PID {pid} ({exe_name}): protected by system/anti-cheat denylist"
            ));
        }
        if exe_name.trim().is_empty() {
            return Err(format!("Refused PID {pid}: empty executable name"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> SafetyGuard {
        let mut ancestors = HashSet::new();
        ancestors.insert(2000);
        ancestors.insert(1000);
        SafetyGuard::from_parts(3000, ancestors)
    }

    #[test]
    fn rejects_kernel_and_self_pids() {
        let g = guard();
        assert!(g.is_safe_to_manage(0, "System Idle Process").is_err());
        assert!(g.is_safe_to_manage(4, "System").is_err());
        assert!(g.is_safe_to_manage(3000, "optimize_core.exe").is_err());
    }

    #[test]
    fn rejects_ancestor_pids() {
        let g = guard();
        assert!(g.is_safe_to_manage(2000, "custom_launcher.exe").is_err());
        assert!(g.is_safe_to_manage(1000, "code.exe").is_err());
    }

    #[test]
    fn rejects_denylisted_processes_case_insensitively() {
        let g = guard();
        for name in [
            "explorer.exe",
            "EXPLORER.EXE",
            "CsRsS.exe",
            "dwm.exe",
            "VGC.exe",
            "EasyAntiCheat.exe",
            "powershell.exe",
            "WindowsTerminal.exe",
            "MsMpEng.exe",
        ] {
            assert!(
                g.is_safe_to_manage(5555, name).is_err(),
                "expected {name} to be rejected"
            );
        }
    }

    #[test]
    fn allows_normal_user_apps() {
        let g = guard();
        assert!(g.is_safe_to_manage(5555, "notepad.exe").is_ok());
        assert!(g.is_safe_to_manage(5556, "Discord.exe").is_ok());
    }

    #[test]
    fn rejects_session_zero_processes() {
        let g = SafetyGuard::from_parts_with_session(3000, HashSet::new(), Some(1));
        assert!(g
            .is_safe_to_manage_in_session(5555, "some_service.exe", Some(0))
            .is_err());
        assert!(g
            .is_safe_to_manage_in_session(5556, "other_user_app.exe", Some(2))
            .is_err());
        assert!(g
            .is_safe_to_manage_in_session(5557, "notepad.exe", Some(1))
            .is_ok());
    }
}
