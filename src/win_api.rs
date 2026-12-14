use anyhow::{anyhow, Context, Result};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, BOOL, FILETIME, HANDLE, HWND, LPARAM, TRUE, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
    CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::ProcessStatus::{
    K32EmptyWorkingSet, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, GetPriorityClass, GetProcessTimes, GetSystemTimes,
    OpenProcess, ProcessMemoryPriority, ProcessPowerThrottling, SetPriorityClass,
    SetProcessInformation, WaitForSingleObject, IDLE_PRIORITY_CLASS, INFINITE,
    MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_NORMAL, MEMORY_PRIORITY_VERY_LOW,
    NORMAL_PRIORITY_CLASS, PROCESS_ACCESS_RIGHTS, PROCESS_CREATION_FLAGS,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
    PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, FindWindowW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId,
    PostMessageW, PostThreadMessageW, SetForegroundWindow, ShowWindow, TranslateMessage,
    EVENT_SYSTEM_FOREGROUND, MSG, SW_RESTORE, SW_SHOW, WINEVENT_OUTOFCONTEXT, WM_CLOSE, WM_QUIT,
};

/// Basic snapshot info for a running Windows process.
#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub exe_name: String,
}

/// RAII wrapper around a Win32 HANDLE that closes automatically on drop.
pub struct OwnedHandle(HANDLE);

impl OwnedHandle {
    pub fn from_raw(handle: HANDLE) -> Result<Self> {
        if handle.is_invalid() || handle.0.is_null() {
            Err(anyhow!("Invalid Win32 handle"))
        } else {
            Ok(Self(handle))
        }
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 0x4;
const PROCESS_IO_PRIORITY: u32 = 33;
const IO_PRIORITY_VERY_LOW: u32 = 0;
const IO_PRIORITY_NORMAL: u32 = 2;

const D3DKMT_SCHEDULINGPRIORITYCLASS_IDLE: u32 = 0;
const D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL: u32 = 2;

type NtSetInfoProcessFn = unsafe extern "system" fn(HANDLE, u32, *const c_void, u32) -> i32;
type D3dKmtSetGpuPriorityFn = unsafe extern "system" fn(HANDLE, u32) -> i32;

static NT_SET_INFO_PROCESS: OnceLock<Option<NtSetInfoProcessFn>> = OnceLock::new();
static D3DKMT_SET_GPU_PRIORITY: OnceLock<Option<D3dKmtSetGpuPriorityFn>> = OnceLock::new();

fn get_nt_set_information_process() -> Option<NtSetInfoProcessFn> {
    *NT_SET_INFO_PROCESS.get_or_init(|| unsafe {
        let module = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let ptr = GetProcAddress(module, s!("NtSetInformationProcess"))?;
        Some(std::mem::transmute::<_, NtSetInfoProcessFn>(ptr))
    })
}

fn get_d3dkmt_set_gpu_priority() -> Option<D3dKmtSetGpuPriorityFn> {
    *D3DKMT_SET_GPU_PRIORITY.get_or_init(|| unsafe {
        let module = GetModuleHandleW(w!("gdi32.dll"))
            .or_else(|_| LoadLibraryW(w!("gdi32.dll")))
            .ok()?;
        let ptr = GetProcAddress(module, s!("D3DKMTSetProcessSchedulingPriorityClass"))?;
        Some(std::mem::transmute::<_, D3dKmtSetGpuPriorityFn>(ptr))
    })
}

fn open_process_handle(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Result<OwnedHandle> {
    let handle = unsafe { OpenProcess(access, false, pid) }
        .with_context(|| format!("OpenProcess failed for PID {pid}"))?;
    OwnedHandle::from_raw(handle)
}

pub fn current_pid() -> u32 {
    unsafe { GetCurrentProcessId() }
}

/// Return the Windows Terminal Services session ID for `pid` (0 = kernel/Windows services).
pub fn get_process_session_id(pid: u32) -> Option<u32> {
    let mut session_id = 0u32;
    unsafe { ProcessIdToSessionId(pid, &mut session_id).ok()? };
    Some(session_id)
}

/// Enumerate all running processes using a ToolHelp snapshot.
pub fn list_processes() -> Result<Vec<ProcessInfo>> {
    let snapshot_raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .context("CreateToolhelp32Snapshot failed")?;
    let snapshot = OwnedHandle::from_raw(snapshot_raw)?;

    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    let mut processes = Vec::with_capacity(256);
    unsafe {
        if Process32FirstW(snapshot.raw(), &mut entry).is_err() {
            return Ok(processes);
        }
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let exe_name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            processes.push(ProcessInfo {
                pid: entry.th32ProcessID,
                ppid: entry.th32ParentProcessID,
                exe_name,
            });
            if Process32NextW(snapshot.raw(), &mut entry).is_err() {
                break;
            }
        }
    }

    Ok(processes)
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn query_process_times(pid: u32) -> Option<(FILETIME, FILETIME, FILETIME)> {
    let handle = open_process_handle(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetProcessTimes(
            handle.raw(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .ok()?;
    }
    Some((creation, kernel, user))
}

/// Return the process creation timestamp as a 64-bit Windows FILETIME integer.
/// Used to ensure recovery never touches a newly spawned process that reused an old PID.
pub fn get_process_creation_time(pid: u32) -> Option<u64> {
    let (creation, _, _) = query_process_times(pid)?;
    Some(filetime_to_u64(creation))
}

/// Return cumulative kernel + user CPU time in 100-nanosecond intervals.
pub fn get_process_cpu_time_100ns(pid: u32) -> Option<u64> {
    let (_, kernel, user) = query_process_times(pid)?;
    Some(filetime_to_u64(kernel).saturating_add(filetime_to_u64(user)))
}

/// Compute total system CPU percentage consumed by a process between two samples.
pub fn compute_cpu_percent(
    prev_cpu_100ns: u64,
    curr_cpu_100ns: u64,
    elapsed_secs: f64,
    logical_cores: usize,
) -> f32 {
    if elapsed_secs <= 0.0 || logical_cores == 0 || curr_cpu_100ns < prev_cpu_100ns {
        return 0.0;
    }
    let delta_secs = (curr_cpu_100ns - prev_cpu_100ns) as f64 / 10_000_000.0;
    let pct = (delta_secs / (elapsed_secs * logical_cores as f64)) * 100.0;
    (pct as f32).clamp(0.0, 100.0)
}

/// Return cumulative system (idle, kernel, user) CPU times in 100ns units via GetSystemTimes.
/// Note: Windows `kernel` time includes `idle` time.
pub fn get_system_cpu_times_100ns() -> Option<(u64, u64, u64)> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()?;
    }
    Some((
        filetime_to_u64(idle),
        filetime_to_u64(kernel),
        filetime_to_u64(user),
    ))
}

/// Compute total system CPU usage percentage between two `get_system_cpu_times_100ns` samples.
pub fn compute_system_cpu_percent(prev: (u64, u64, u64), curr: (u64, u64, u64)) -> f32 {
    if curr.0 < prev.0 || curr.1 < prev.1 || curr.2 < prev.2 {
        return 0.0;
    }
    let idle_delta = curr.0 - prev.0;
    let kernel_delta = curr.1 - prev.1;
    let user_delta = curr.2 - prev.2;
    let total_delta = kernel_delta.saturating_add(user_delta);
    if total_delta == 0 {
        return 0.0;
    }
    let busy_delta = total_delta.saturating_sub(idle_delta);
    let pct = (busy_delta as f64 / total_delta as f64) * 100.0;
    (pct as f32).clamp(0.0, 100.0)
}

/// Return current physical working set memory usage in bytes.
pub fn get_process_memory_bytes(pid: u32) -> Option<u64> {
    let handle = open_process_handle(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            handle.raw(),
            &mut counters,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    };
    if ok.as_bool() {
        Some(counters.WorkingSetSize as u64)
    } else {
        None
    }
}

/// Return the PID owning the current foreground window, if any.
pub fn get_foreground_pid() -> Option<u32> {
    let hwnd: HWND = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() || hwnd.0.is_null() {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        None
    } else {
        Some(pid)
    }
}

fn set_eco_qos(handle: HANDLE, enable: bool) -> Result<()> {
    let full_mask =
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: full_mask,
        StateMask: if enable { full_mask } else { 0 },
    };
    let res = unsafe {
        SetProcessInformation(
            handle,
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE) as *const c_void,
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if res.is_ok() {
        return Ok(());
    }

    // Fallback for older Windows 10 builds that do not support IGNORE_TIMER_RESOLUTION (0x4).
    let fallback = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if enable {
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED
        } else {
            0
        },
    };
    unsafe {
        SetProcessInformation(
            handle,
            ProcessPowerThrottling,
            (&fallback as *const PROCESS_POWER_THROTTLING_STATE) as *const c_void,
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }
    .context("SetProcessInformation(ProcessPowerThrottling) failed")
}

fn set_memory_priority(handle: HANDLE, very_low: bool) {
    let info = MEMORY_PRIORITY_INFORMATION {
        MemoryPriority: if very_low {
            MEMORY_PRIORITY_VERY_LOW
        } else {
            MEMORY_PRIORITY_NORMAL
        },
    };
    unsafe {
        let _ = SetProcessInformation(
            handle,
            ProcessMemoryPriority,
            (&info as *const MEMORY_PRIORITY_INFORMATION) as *const c_void,
            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        );
    }
}

fn set_io_priority(handle: HANDLE, very_low: bool) {
    let Some(nt_fn) = get_nt_set_information_process() else {
        return;
    };
    let prio = if very_low {
        IO_PRIORITY_VERY_LOW
    } else {
        IO_PRIORITY_NORMAL
    };
    unsafe {
        let _ = nt_fn(
            handle,
            PROCESS_IO_PRIORITY,
            (&prio as *const u32) as *const c_void,
            size_of::<u32>() as u32,
        );
    }
}

fn set_gpu_priority(handle: HANDLE, idle: bool) -> bool {
    let Some(d3d_fn) = get_d3dkmt_set_gpu_priority() else {
        return false;
    };
    let prio = if idle {
        D3DKMT_SCHEDULINGPRIORITYCLASS_IDLE
    } else {
        D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL
    };
    let status = unsafe { d3d_fn(handle, prio) };
    status >= 0
}

/// Apply 6-layer Soft Nap Max:
/// 1) EcoQoS + Timer Resolution Coalescing
/// 2) IDLE_PRIORITY_CLASS (lowest CPU scheduling)
/// 3) MEMORY_PRIORITY_VERY_LOW (page-out first)
/// 4) IoPriorityVeryLow (protect SSD/disk bandwidth for active apps)
/// 5) K32EmptyWorkingSet (immediate RAM trim)
/// 6) D3DKMT_SCHEDULINGPRIORITYCLASS_IDLE (lowest GPU scheduling priority)
/// Returns the process's original priority class so it can be restored cleanly.
pub fn apply_soft_nap(pid: u32, trim_memory: bool) -> Result<u32> {
    let handle = open_process_handle(
        pid,
        PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
    )?;

    let orig_priority = unsafe { GetPriorityClass(handle.raw()) };
    if orig_priority == 0 {
        return Err(anyhow!("GetPriorityClass failed for PID {pid}"));
    }

    let _ = set_eco_qos(handle.raw(), true);
    set_memory_priority(handle.raw(), true);
    set_io_priority(handle.raw(), true);
    let _ = set_gpu_priority(handle.raw(), true);

    unsafe { SetPriorityClass(handle.raw(), IDLE_PRIORITY_CLASS) }
        .with_context(|| format!("SetPriorityClass(IDLE) failed for PID {pid}"))?;

    if trim_memory {
        if let Ok(quota_handle) =
            open_process_handle(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_QUOTA)
        {
            unsafe {
                let _ = K32EmptyWorkingSet(quota_handle.raw());
            }
        }
    }

    Ok(orig_priority)
}

/// Restore normal power throttling, CPU priority, memory priority, I/O priority, and GPU priority after Soft Nap.
pub fn restore_soft_nap(pid: u32, orig_priority: u32) -> Result<()> {
    let handle = open_process_handle(
        pid,
        PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
    )?;

    let _ = set_eco_qos(handle.raw(), false);
    set_memory_priority(handle.raw(), false);
    set_io_priority(handle.raw(), false);
    let _ = set_gpu_priority(handle.raw(), false);

    let target_prio = if orig_priority == 0 {
        NORMAL_PRIORITY_CLASS
    } else {
        PROCESS_CREATION_FLAGS(orig_priority)
    };
    unsafe { SetPriorityClass(handle.raw(), target_prio) }
        .with_context(|| format!("SetPriorityClass restore failed for PID {pid}"))?;

    Ok(())
}

/// Trim physical working set RAM without changing priority.
pub fn trim_working_set(pid: u32) -> Result<()> {
    let handle = open_process_handle(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_QUOTA)?;
    let ok = unsafe { K32EmptyWorkingSet(handle.raw()) };
    if ok.as_bool() {
        Ok(())
    } else {
        Err(anyhow!("K32EmptyWorkingSet failed for PID {pid}"))
    }
}

/// Block until the given process exits (used by the safety watchdog).
pub fn wait_for_process_exit(pid: u32) -> Result<()> {
    let handle = match open_process_handle(pid, PROCESS_SYNCHRONIZE) {
        Ok(h) => h,
        Err(_) => return Ok(()), // Parent already exited
    };
    let wait_res = unsafe { WaitForSingleObject(handle.raw(), INFINITE) };
    if wait_res == WAIT_OBJECT_0 {
        Ok(())
    } else {
        Err(anyhow!(
            "WaitForSingleObject returned unexpected status {:?} for PID {pid}",
            wait_res
        ))
    }
}

static SHUTDOWN_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {
            if let Some(flag) = SHUTDOWN_FLAG.get() {
                flag.store(true, Ordering::SeqCst);
            }
            TRUE
        }
        _ => BOOL(0),
    }
}

/// Register a Windows Console Ctrl handler to ensure graceful process unfreezing on Ctrl+C / window close.
pub fn install_ctrl_handler(shutdown: Arc<AtomicBool>) -> Result<()> {
    let _ = SHUTDOWN_FLAG.set(shutdown);
    unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) }
        .context("SetConsoleCtrlHandler failed")
}

static FOREGROUND_SENDER: OnceLock<Mutex<Option<Sender<()>>>> = OnceLock::new();

unsafe extern "system" fn win_event_callback(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND {
        if let Some(lock) = FOREGROUND_SENDER.get() {
            if let Ok(guard) = lock.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(());
                }
            }
        }
    }
}

pub struct ForegroundListenerGuard {
    thread_id: u32,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ForegroundListenerGuard {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
        if let Some(lock) = FOREGROUND_SENDER.get() {
            if let Ok(mut guard) = lock.lock() {
                *guard = None;
            }
        }
    }
}

/// Spawn a lightweight Win32 message-pump thread that receives EVENT_SYSTEM_FOREGROUND
/// and notifies the engine channel within milliseconds of an Alt+Tab or taskbar click.
pub fn start_foreground_listener(tx: Sender<()>) -> ForegroundListenerGuard {
    let lock = FOREGROUND_SENDER.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(tx);
    }

    let (tid_tx, tid_rx) = std::sync::mpsc::channel::<u32>();
    let join_handle = std::thread::spawn(move || unsafe {
        let tid = GetCurrentThreadId();
        let _ = tid_tx.send(tid);

        let hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(win_event_callback),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !hook.is_invalid() && !hook.0.is_null() {
            let _ = UnhookWinEvent(hook);
        }
    });

    let thread_id = tid_rx.recv().unwrap_or(0);
    ForegroundListenerGuard {
        thread_id,
        join_handle: Some(join_handle),
    }
}

/// Find a top-level Win32 window handle by exact title.
pub fn find_window_by_title(title: &str) -> Option<isize> {
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let hwnd = unsafe { FindWindowW(None, PCWSTR(wide.as_ptr())) }.ok()?;
    if hwnd.is_invalid() || hwnd.0.is_null() {
        None
    } else {
        Some(hwnd.0 as isize)
    }
}

/// Unhide, restore from minimized if needed, and bring a native window to foreground focus.
pub fn show_and_focus_window(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Post a native WM_CLOSE message directly to the window so eframe exits even when hidden.
pub fn post_close_window(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_cpu_percent_calculates_and_clamps() {
        // 0.5s of CPU time across 1.0s wall time on 4 cores = 12.5%
        let pct = compute_cpu_percent(10_000_000, 15_000_000, 1.0, 4);
        assert!((pct - 12.5).abs() < 0.01);

        // Zero or reversed delta -> 0.0%
        assert_eq!(compute_cpu_percent(500, 500, 1.0, 4), 0.0);
        assert_eq!(compute_cpu_percent(600, 500, 1.0, 4), 0.0);
        assert_eq!(compute_cpu_percent(0, 1_000_000, 0.0, 4), 0.0);
        assert_eq!(compute_cpu_percent(0, 1_000_000, 1.0, 0), 0.0);
    }

    #[test]
    fn compute_system_cpu_percent_works() {
        // kernel includes idle: idle +100, kernel +160 (60 kernel busy), user +40 => total 200, busy 100 => 50%
        let pct = compute_system_cpu_percent((1000, 2000, 500), (1100, 2160, 540));
        assert!((pct - 50.0).abs() < 0.01);

        // 100% idle
        assert_eq!(compute_system_cpu_percent((100, 200, 50), (200, 300, 50)), 0.0);
        // Zero or reversed sample
        assert_eq!(compute_system_cpu_percent((100, 200, 50), (100, 200, 50)), 0.0);
        assert_eq!(compute_system_cpu_percent((200, 300, 50), (100, 200, 50)), 0.0);
    }

    #[test]
    fn d3dkmt_gpu_priority_resolves_and_sets_normal_on_self() {
        use windows::Win32::System::Threading::GetCurrentProcess;

        assert!(
            get_d3dkmt_set_gpu_priority().is_some(),
            "D3DKMTSetProcessSchedulingPriorityClass should resolve from gdi32.dll"
        );
        let ok = set_gpu_priority(unsafe { GetCurrentProcess() }, false);
        assert!(
            ok,
            "D3DKMTSetProcessSchedulingPriorityClass(NORMAL) should succeed on current process"
        );
    }
}
