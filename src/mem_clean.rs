use crate::safety::SafetyGuard;
use crate::win_api::{self, OwnedHandle};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::OnceLock;
use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LookupPrivilegeValueW, TokenElevation,
    LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION,
    TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const SYSTEM_FILE_CACHE_INFORMATION: u32 = 21;
const SYSTEM_MEMORY_LIST_INFORMATION: u32 = 80;
const SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION: u32 = 130;

const MEMORY_EMPTY_WORKING_SETS: i32 = 2;
const MEMORY_FLUSH_MODIFIED_LIST: i32 = 3;
const MEMORY_PURGE_STANDBY_LIST: i32 = 4;
const MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST: i32 = 5;

#[repr(C)]
#[derive(Default)]
struct SystemFileCacheInformation {
    current_size: usize,
    peak_size: usize,
    page_fault_count: u32,
    minimum_working_set: usize,
    maximum_working_set: usize,
    current_size_including_transition_in_pages: usize,
    peak_size_including_transition_in_pages: usize,
    transition_repurpose_count: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Default)]
struct MemoryCombineInformationEx {
    handle: usize,
    pages_combined: usize,
    flags: u32,
}

type NtSetSystemInfoFn = unsafe extern "system" fn(u32, *const c_void, u32) -> i32;

static NT_SET_SYS_INFO: OnceLock<Option<NtSetSystemInfoFn>> = OnceLock::new();

fn get_nt_set_system_information() -> Option<NtSetSystemInfoFn> {
    *NT_SET_SYS_INFO.get_or_init(|| unsafe {
        let module = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let proc_addr = GetProcAddress(module, s!("NtSetSystemInformation"))?;
        Some(std::mem::transmute::<_, NtSetSystemInfoFn>(proc_addr))
    })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemMemoryInfo {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub load_percent: u32,
}

#[derive(Debug, Clone, Default)]
pub struct RamCleanReport {
    pub before_used_bytes: u64,
    pub after_used_bytes: u64,
    pub freed_bytes: i64,
    pub trimmed_procs: usize,
    pub file_cache_cleared: bool,
    pub modified_flushed: bool,
    pub standby_purged: bool,
    pub combined_pages: bool,
    pub is_elevated: bool,
}

/// Query current physical RAM totals and usage percentage via GlobalMemoryStatusEx.
pub fn get_system_memory_info() -> Option<SystemMemoryInfo> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut status).ok()? };
    let total = status.ullTotalPhys;
    let avail = status.ullAvailPhys.min(total);
    let used = total.saturating_sub(avail);
    Some(SystemMemoryInfo {
        total_bytes: total,
        used_bytes: used,
        load_percent: status.dwMemoryLoad,
    })
}

/// Returns true if the current process is running with elevated Administrator privileges.
pub fn is_process_elevated() -> bool {
    unsafe {
        let mut raw_token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).is_err() {
            return false;
        }
        let Ok(token) = OwnedHandle::from_raw(raw_token) else {
            return false;
        };

        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token.raw(),
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION) as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        ok.is_ok() && elevation.TokenIsElevated != 0
    }
}

fn enable_privilege(token: HANDLE, priv_name: PCWSTR) -> bool {
    unsafe {
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(None, priv_name, &mut luid).is_err() {
            return false;
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None).is_ok()
    }
}

fn enable_mem_reduct_privileges() -> bool {
    unsafe {
        let mut raw_token = HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut raw_token,
        )
        .is_err()
        {
            return false;
        }
        let Ok(token) = OwnedHandle::from_raw(raw_token) else {
            return false;
        };

        let prof_ok = enable_privilege(token.raw(), w!("SeProfileSingleProcessPrivilege"));
        let _quota_ok = enable_privilege(token.raw(), w!("SeIncreaseQuotaPrivilege"));
        prof_ok
    }
}

fn call_memory_list_command(nt_fn: NtSetSystemInfoFn, cmd: i32) -> bool {
    let status = unsafe {
        nt_fn(
            SYSTEM_MEMORY_LIST_INFORMATION,
            (&cmd as *const i32) as *const c_void,
            size_of::<i32>() as u32,
        )
    };
    status >= 0
}

/// Clean physical RAM using Mem Reduct's full strategy:
/// 1) Trim Working Sets of safe current-session user processes (always runs safely, skips Session 0).
/// 2) When elevated, acquire SeProfileSingleProcessPrivilege + SeIncreaseQuotaPrivilege and run:
///    - SystemFileCacheInformation (clear system file cache)
///    - MemoryEmptyWorkingSets (kernel-wide working set trim)
///    - MemoryFlushModifiedList (flush modified pages)
///    - MemoryPurgeStandbyList + MemoryPurgeLowPriorityStandbyList (purge Standby cache)
///    - SystemCombinePhysicalMemoryInformation (physical page combining)
pub fn clean_system_ram(safety: &SafetyGuard) -> RamCleanReport {
    let before = get_system_memory_info().unwrap_or_default();
    let elevated = is_process_elevated();

    let mut trimmed_procs = 0usize;
    if let Ok(procs) = win_api::list_processes() {
        for p in procs {
            if safety.is_safe_to_manage(p.pid, &p.exe_name).is_err() {
                continue;
            }
            if win_api::trim_working_set(p.pid).is_ok() {
                trimmed_procs += 1;
            }
        }
    }

    let mut file_cache_cleared = false;
    let mut modified_flushed = false;
    let mut standby_purged = false;
    let mut combined_pages = false;

    if elevated && enable_mem_reduct_privileges() {
        if let Some(nt_fn) = get_nt_set_system_information() {
            let file_cache = SystemFileCacheInformation {
                minimum_working_set: usize::MAX,
                maximum_working_set: usize::MAX,
                ..Default::default()
            };
            file_cache_cleared = unsafe {
                nt_fn(
                    SYSTEM_FILE_CACHE_INFORMATION,
                    (&file_cache as *const SystemFileCacheInformation) as *const c_void,
                    size_of::<SystemFileCacheInformation>() as u32,
                )
            } >= 0;

            let _ = call_memory_list_command(nt_fn, MEMORY_EMPTY_WORKING_SETS);
            modified_flushed = call_memory_list_command(nt_fn, MEMORY_FLUSH_MODIFIED_LIST);
            let standby_main = call_memory_list_command(nt_fn, MEMORY_PURGE_STANDBY_LIST);
            let standby_low =
                call_memory_list_command(nt_fn, MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST);
            standby_purged = standby_main || standby_low;

            let combine_info = MemoryCombineInformationEx::default();
            combined_pages = unsafe {
                nt_fn(
                    SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION,
                    (&combine_info as *const MemoryCombineInformationEx) as *const c_void,
                    size_of::<MemoryCombineInformationEx>() as u32,
                )
            } >= 0;
        }
    }

    let after = get_system_memory_info().unwrap_or(before);
    let freed_bytes = before.used_bytes as i64 - after.used_bytes as i64;

    RamCleanReport {
        before_used_bytes: before.used_bytes,
        after_used_bytes: after.used_bytes,
        freed_bytes,
        trimmed_procs,
        file_cache_cleared,
        modified_flushed,
        standby_purged,
        combined_pages,
        is_elevated: elevated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_memory_status_valid() {
        let info = get_system_memory_info().expect("GlobalMemoryStatusEx should succeed on Windows");
        assert!(info.total_bytes > 0);
        assert!(info.used_bytes <= info.total_bytes);
        assert!(info.load_percent <= 100);
    }
}
