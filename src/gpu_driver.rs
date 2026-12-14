use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::ffi::{c_char, c_void, CStr};
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};
use windows::core::{s, HSTRING};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmdGpuLimitMode {
    Chill,
    FrtcDynamic,
}

impl Default for AmdGpuLimitMode {
    fn default() -> Self {
        Self::Chill
    }
}

#[derive(Debug, Clone, Default)]
pub struct GpuDriverInfo {
    pub summary: String,
    pub supported: bool,
    pub amd_detected: bool,
    pub nvidia_detected: bool,
    pub amd_chill_supported: bool,
    pub amd_frtc_supported: bool,
    pub amd_chill_range: Option<(i32, i32)>,
    pub amd_frtc_range: Option<(i32, i32)>,
}

#[derive(Debug, Clone)]
struct AmdChillSavedState {
    gpu_index: u32,
    enabled: bool,
    min_fps: i32,
    max_fps: i32,
}

#[derive(Debug, Clone)]
struct AmdFrtcSavedState {
    gpu_index: u32,
    enabled: bool,
    fps: i32,
}

#[derive(Debug, Clone)]
struct NvSavedState {
    had_value: bool,
    prev_value: u32,
}

pub struct GpuDriverController {
    info: GpuDriverInfo,
    active: bool,
    applied_fps: Option<u32>,
    amd_mode: AmdGpuLimitMode,
    frtc_currently_engaged: bool,
    amd_saved: Vec<AmdChillSavedState>,
    amd_saved_frtc: Vec<AmdFrtcSavedState>,
    nvidia_saved: Option<NvSavedState>,
}

impl GpuDriverController {
    pub fn new() -> Self {
        Self {
            info: probe_gpu_drivers(),
            active: false,
            applied_fps: None,
            amd_mode: AmdGpuLimitMode::Chill,
            frtc_currently_engaged: false,
            amd_saved: Vec::new(),
            amd_saved_frtc: Vec::new(),
            nvidia_saved: None,
        }
    }

    pub fn info(&self) -> &GpuDriverInfo {
        &self.info
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn applied_fps(&self) -> Option<u32> {
        self.applied_fps
    }

    pub fn amd_mode(&self) -> AmdGpuLimitMode {
        self.amd_mode
    }

    pub fn is_frtc_engaged(&self) -> bool {
        self.active && self.amd_mode == AmdGpuLimitMode::FrtcDynamic && self.frtc_currently_engaged
    }

    pub fn apply_background_fps(
        &mut self,
        target_fps: u32,
        amd_mode: AmdGpuLimitMode,
        engage_frtc_now: bool,
    ) -> Result<String> {
        let clamped_fps = target_fps.clamp(20, 60);
        if !self.info.supported {
            return Err(anyhow!(
                "Không phát hiện driver AMD (ADLX) hoặc NVIDIA (NVAPI) hỗ trợ."
            ));
        }

        // If switching AMD limit mode while already active, restore the previous AMD state first
        // because AMD Adrenalin does not allow Radeon Chill and FRTC simultaneously.
        if self.active && self.info.amd_detected && self.amd_mode != amd_mode {
            if !self.amd_saved.is_empty() {
                let saved = std::mem::take(&mut self.amd_saved);
                let _ = amd_restore_chill(&saved);
            }
            if !self.amd_saved_frtc.is_empty() {
                let saved = std::mem::take(&mut self.amd_saved_frtc);
                let _ = amd_restore_frtc(&saved);
            }
            self.frtc_currently_engaged = false;
        }

        let mut parts = Vec::new();
        let mut errors = Vec::new();

        if self.info.nvidia_detected {
            match nvapi_apply_bg_fps(clamped_fps, &mut self.nvidia_saved) {
                Ok(msg) => parts.push(msg),
                Err(err) => errors.push(format!("NVIDIA: {err}")),
            }
        }

        if self.info.amd_detected {
            match amd_mode {
                AmdGpuLimitMode::Chill => {
                    if self.info.amd_chill_supported {
                        match amd_apply_chill_fps(clamped_fps, &mut self.amd_saved) {
                            Ok(msg) => parts.push(msg),
                            Err(err) => errors.push(format!("AMD Chill: {err}")),
                        }
                    } else {
                        errors.push("AMD GPU không hỗ trợ Radeon Chill".to_string());
                    }
                    self.frtc_currently_engaged = false;
                }
                AmdGpuLimitMode::FrtcDynamic => {
                    if self.info.amd_frtc_supported {
                        if engage_frtc_now {
                            match amd_apply_frtc_fps(clamped_fps, &mut self.amd_saved_frtc) {
                                Ok(msg) => {
                                    self.frtc_currently_engaged = true;
                                    parts.push(msg);
                                }
                                Err(err) => errors.push(format!("AMD FRTC: {err}")),
                            }
                        } else {
                            if self.frtc_currently_engaged {
                                let _ = amd_pause_frtc();
                            }
                            self.frtc_currently_engaged = false;
                            parts.push(format!(
                                "AMD ADLX FRTC động sẵn sàng (khóa {clamped_fps} FPS khi Alt+Tab khỏi game)"
                            ));
                        }
                    } else {
                        errors.push("AMD GPU không hỗ trợ FRTC".to_string());
                    }
                }
            }
        }

        if parts.is_empty() {
            return Err(anyhow!("{}", errors.join(" | ")));
        }

        self.active = true;
        self.applied_fps = Some(clamped_fps);
        self.amd_mode = amd_mode;

        if errors.is_empty() {
            Ok(parts.join(" | "))
        } else {
            Ok(format!("{} (cảnh báo: {})", parts.join(" | "), errors.join("; ")))
        }
    }

    /// Dynamically engage/pause AMD FRTC when Alt+Tabbing between desktop utilities and games.
    pub fn set_frtc_engaged(&mut self, engage: bool, target_fps: u32) -> Result<Option<String>> {
        if !self.active
            || !self.info.amd_detected
            || !self.info.amd_frtc_supported
            || self.amd_mode != AmdGpuLimitMode::FrtcDynamic
        {
            return Ok(None);
        }
        if engage == self.frtc_currently_engaged {
            return Ok(None);
        }

        let clamped_fps = target_fps.clamp(20, 60);
        if engage {
            let msg = amd_apply_frtc_fps(clamped_fps, &mut self.amd_saved_frtc)?;
            self.frtc_currently_engaged = true;
            self.applied_fps = Some(clamped_fps);
            Ok(Some(msg))
        } else {
            amd_pause_frtc()?;
            self.frtc_currently_engaged = false;
            Ok(Some(
                "AMD ADLX FRTC tạm mở khóa FPS (đang focus game/app 3D)".to_string(),
            ))
        }
    }

    pub fn restore(&mut self) -> Result<Option<String>> {
        if !self.active {
            return Ok(None);
        }

        let mut parts = Vec::new();
        let mut errors = Vec::new();

        if let Some(saved) = self.nvidia_saved.take() {
            match nvapi_restore_bg_fps(&saved) {
                Ok(msg) => parts.push(msg),
                Err(err) => errors.push(format!("NVIDIA restore: {err}")),
            }
        }

        if !self.amd_saved.is_empty() {
            let saved_list = std::mem::take(&mut self.amd_saved);
            match amd_restore_chill(&saved_list) {
                Ok(msg) => parts.push(msg),
                Err(err) => errors.push(format!("AMD Chill restore: {err}")),
            }
        }

        if !self.amd_saved_frtc.is_empty() {
            let saved_list = std::mem::take(&mut self.amd_saved_frtc);
            match amd_restore_frtc(&saved_list) {
                Ok(msg) => parts.push(msg),
                Err(err) => errors.push(format!("AMD FRTC restore: {err}")),
            }
        }

        self.active = false;
        self.applied_fps = None;
        self.frtc_currently_engaged = false;

        if !errors.is_empty() {
            return Err(anyhow!("{}", errors.join(" | ")));
        }

        if parts.is_empty() {
            Ok(Some(
                "Đã khôi phục cài đặt GPU Driver về mặc định.".to_string(),
            ))
        } else {
            Ok(Some(parts.join(" | ")))
        }
    }
}

/// Returns `true` when the foreground window belongs to a desktop utility, browser, IDE, chat app,
/// or Windows shell (as opposed to a full-screen/3D game) so AMD FRTC dynamic throttling engages.
pub fn is_desktop_utility_exe(exe_name: &str) -> bool {
    let lower = exe_name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "optimize_core.exe"
            | "chrome.exe"
            | "msedge.exe"
            | "brave.exe"
            | "firefox.exe"
            | "opera.exe"
            | "vivaldi.exe"
            | "arc.exe"
            | "coccoc.exe"
            | "explorer.exe"
            | "shellexperiencehost.exe"
            | "searchhost.exe"
            | "startmenuexperiencehost.exe"
            | "applicationframehost.exe"
            | "textinputhost.exe"
            | "lockapp.exe"
            | "taskmgr.exe"
            | "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "windowsterminal.exe"
            | "code.exe"
            | "antigravity.exe"
            | "cursor.exe"
            | "zalo.exe"
            | "discord.exe"
            | "telegram.exe"
            | "slack.exe"
            | "spotify.exe"
            | "notepad.exe"
            | "notepad++.exe"
            | "everything.exe"
    )
}

impl Default for GpuDriverController {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for GpuDriverController {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn load_system_dll(name: &str) -> Option<HMODULE> {
    let wide = HSTRING::from(name);
    unsafe {
        if let Ok(h) = GetModuleHandleW(&wide) {
            if !h.is_invalid() && !h.0.is_null() {
                return Some(h);
            }
        }
        LoadLibraryW(&wide).ok().filter(|h| !h.is_invalid() && !h.0.is_null())
    }
}

/// Safely probe available NVIDIA NVAPI / AMD ADLX drivers without changing any settings.
pub fn probe_gpu_drivers() -> GpuDriverInfo {
    let mut info = GpuDriverInfo::default();
    let mut labels = Vec::new();

    if let Ok(nv_name) = nvapi_probe() {
        info.nvidia_detected = true;
        info.supported = true;
        labels.push(nv_name);
    }

    if let Ok(amd) = amd_probe() {
        info.amd_detected = true;
        info.supported = true;
        info.amd_chill_supported = amd.chill_supported;
        info.amd_frtc_supported = amd.frtc_supported;
        info.amd_chill_range = amd.chill_range;
        info.amd_frtc_range = amd.frtc_range;
        labels.push(amd.summary);
    }

    if labels.is_empty() {
        info.summary = "Không phát hiện driver NVIDIA/AMD hỗ trợ".to_string();
    } else {
        info.summary = labels.join(" + ");
    }

    info
}

// ============================================================================
// AMD ADLX (amdadlx64.dll) — COM-style C ABI vtables
// ============================================================================

const ADLX_OK: i32 = 0;
const ADLX_ALREADY_ENABLED: i32 = 1;
const ADLX_ALREADY_INITIALIZED: i32 = 2;

fn adlx_succeeded(res: i32) -> bool {
    res == ADLX_OK || res == ADLX_ALREADY_ENABLED || res == ADLX_ALREADY_INITIALIZED
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AdlxIntRange {
    min_value: i32,
    max_value: i32,
    step: i32,
}

#[repr(C)]
struct IAdlxSystem {
    vtbl: *const IAdlxSystemVtbl,
}

#[repr(C)]
struct IAdlxSystemVtbl {
    get_hybrid_graphics_type: unsafe extern "system" fn(*mut IAdlxSystem, *mut i32) -> i32,
    get_gpus: unsafe extern "system" fn(*mut IAdlxSystem, *mut *mut IAdlxGpuList) -> i32,
    query_interface: unsafe extern "system" fn(*mut IAdlxSystem, *const u16, *mut *mut c_void) -> i32,
    get_displays_services: unsafe extern "system" fn(*mut IAdlxSystem, *mut *mut c_void) -> i32,
    get_desktops_services: unsafe extern "system" fn(*mut IAdlxSystem, *mut *mut c_void) -> i32,
    get_gpus_changed_handling: unsafe extern "system" fn(*mut IAdlxSystem, *mut *mut c_void) -> i32,
    enable_log: unsafe extern "system" fn(*mut IAdlxSystem, i32, i32, *mut c_void, *const u16) -> i32,
    get_3d_settings_services:
        unsafe extern "system" fn(*mut IAdlxSystem, *mut *mut IAdlx3DSettingsServices) -> i32,
}

#[repr(C)]
struct IAdlxGpuList {
    vtbl: *const IAdlxGpuListVtbl,
}

#[repr(C)]
struct IAdlxGpuListVtbl {
    acquire: unsafe extern "system" fn(*mut IAdlxGpuList) -> i32,
    release: unsafe extern "system" fn(*mut IAdlxGpuList) -> i32,
    query_interface:
        unsafe extern "system" fn(*mut IAdlxGpuList, *const u16, *mut *mut c_void) -> i32,
    size: unsafe extern "system" fn(*mut IAdlxGpuList) -> u32,
    empty: unsafe extern "system" fn(*mut IAdlxGpuList) -> u8,
    begin: unsafe extern "system" fn(*mut IAdlxGpuList) -> u32,
    end: unsafe extern "system" fn(*mut IAdlxGpuList) -> u32,
    at: unsafe extern "system" fn(*mut IAdlxGpuList, u32, *mut *mut c_void) -> i32,
    clear: unsafe extern "system" fn(*mut IAdlxGpuList) -> i32,
    remove_back: unsafe extern "system" fn(*mut IAdlxGpuList) -> i32,
    add_back: unsafe extern "system" fn(*mut IAdlxGpuList, *mut c_void) -> i32,
    at_gpu_list: unsafe extern "system" fn(*mut IAdlxGpuList, u32, *mut *mut IAdlxGpu) -> i32,
}

#[repr(C)]
struct IAdlxGpu {
    vtbl: *const IAdlxGpuVtbl,
}

#[repr(C)]
struct IAdlxGpuVtbl {
    acquire: unsafe extern "system" fn(*mut IAdlxGpu) -> i32,
    release: unsafe extern "system" fn(*mut IAdlxGpu) -> i32,
    query_interface: unsafe extern "system" fn(*mut IAdlxGpu, *const u16, *mut *mut c_void) -> i32,
    vendor_id: unsafe extern "system" fn(*mut IAdlxGpu, *mut *const c_char) -> i32,
    asic_family_type: unsafe extern "system" fn(*mut IAdlxGpu, *mut i32) -> i32,
    gpu_type: unsafe extern "system" fn(*mut IAdlxGpu, *mut i32) -> i32,
    is_external: unsafe extern "system" fn(*mut IAdlxGpu, *mut u8) -> i32,
    name: unsafe extern "system" fn(*mut IAdlxGpu, *mut *const c_char) -> i32,
}

#[repr(C)]
struct IAdlx3DSettingsServices {
    vtbl: *const IAdlx3DSettingsServicesVtbl,
}

#[repr(C)]
struct IAdlx3DSettingsServicesVtbl {
    acquire: unsafe extern "system" fn(*mut IAdlx3DSettingsServices) -> i32,
    release: unsafe extern "system" fn(*mut IAdlx3DSettingsServices) -> i32,
    query_interface: unsafe extern "system" fn(
        *mut IAdlx3DSettingsServices,
        *const u16,
        *mut *mut c_void,
    ) -> i32,
    get_anti_lag:
        unsafe extern "system" fn(*mut IAdlx3DSettingsServices, *mut IAdlxGpu, *mut *mut c_void) -> i32,
    get_chill: unsafe extern "system" fn(
        *mut IAdlx3DSettingsServices,
        *mut IAdlxGpu,
        *mut *mut IAdlx3DChill,
    ) -> i32,
    get_boost:
        unsafe extern "system" fn(*mut IAdlx3DSettingsServices, *mut IAdlxGpu, *mut *mut c_void) -> i32,
    get_image_sharpening:
        unsafe extern "system" fn(*mut IAdlx3DSettingsServices, *mut IAdlxGpu, *mut *mut c_void) -> i32,
    get_enhanced_sync:
        unsafe extern "system" fn(*mut IAdlx3DSettingsServices, *mut IAdlxGpu, *mut *mut c_void) -> i32,
    get_wait_for_vertical_refresh:
        unsafe extern "system" fn(*mut IAdlx3DSettingsServices, *mut IAdlxGpu, *mut *mut c_void) -> i32,
    get_frame_rate_target_control: unsafe extern "system" fn(
        *mut IAdlx3DSettingsServices,
        *mut IAdlxGpu,
        *mut *mut IAdlx3DFrameRateTargetControl,
    ) -> i32,
}

#[repr(C)]
struct IAdlx3DFrameRateTargetControl {
    vtbl: *const IAdlx3DFrameRateTargetControlVtbl,
}

#[repr(C)]
struct IAdlx3DFrameRateTargetControlVtbl {
    acquire: unsafe extern "system" fn(*mut IAdlx3DFrameRateTargetControl) -> i32,
    release: unsafe extern "system" fn(*mut IAdlx3DFrameRateTargetControl) -> i32,
    query_interface: unsafe extern "system" fn(
        *mut IAdlx3DFrameRateTargetControl,
        *const u16,
        *mut *mut c_void,
    ) -> i32,
    is_supported: unsafe extern "system" fn(*mut IAdlx3DFrameRateTargetControl, *mut u8) -> i32,
    is_enabled: unsafe extern "system" fn(*mut IAdlx3DFrameRateTargetControl, *mut u8) -> i32,
    get_fps_range:
        unsafe extern "system" fn(*mut IAdlx3DFrameRateTargetControl, *mut AdlxIntRange) -> i32,
    get_fps: unsafe extern "system" fn(*mut IAdlx3DFrameRateTargetControl, *mut i32) -> i32,
    set_enabled: unsafe extern "system" fn(*mut IAdlx3DFrameRateTargetControl, u8) -> i32,
    set_fps: unsafe extern "system" fn(*mut IAdlx3DFrameRateTargetControl, i32) -> i32,
}

#[repr(C)]
struct IAdlx3DChill {
    vtbl: *const IAdlx3DChillVtbl,
}

#[repr(C)]
struct IAdlx3DChillVtbl {
    acquire: unsafe extern "system" fn(*mut IAdlx3DChill) -> i32,
    release: unsafe extern "system" fn(*mut IAdlx3DChill) -> i32,
    query_interface:
        unsafe extern "system" fn(*mut IAdlx3DChill, *const u16, *mut *mut c_void) -> i32,
    is_supported: unsafe extern "system" fn(*mut IAdlx3DChill, *mut u8) -> i32,
    is_enabled: unsafe extern "system" fn(*mut IAdlx3DChill, *mut u8) -> i32,
    get_fps_range: unsafe extern "system" fn(*mut IAdlx3DChill, *mut AdlxIntRange) -> i32,
    get_min_fps: unsafe extern "system" fn(*mut IAdlx3DChill, *mut i32) -> i32,
    get_max_fps: unsafe extern "system" fn(*mut IAdlx3DChill, *mut i32) -> i32,
    set_enabled: unsafe extern "system" fn(*mut IAdlx3DChill, u8) -> i32,
    set_min_fps: unsafe extern "system" fn(*mut IAdlx3DChill, i32) -> i32,
    set_max_fps: unsafe extern "system" fn(*mut IAdlx3DChill, i32) -> i32,
}

type AdlxQueryFullVersionFn = unsafe extern "C" fn(*mut u64) -> i32;
type AdlxInitializeFn = unsafe extern "C" fn(u64, *mut *mut IAdlxSystem) -> i32;

struct AdlxRuntime {
    system: *mut IAdlxSystem,
}

// ADLX IAdlxSystem is safe to serialize across threads under our process-wide Mutex,
// avoiding repeated ADLXInitialize/ADLXTerminate cycles that trigger 0xc0000005 in amdadlx64.dll.
unsafe impl Send for AdlxRuntime {}

static ADLX_RUNTIME: OnceLock<Option<Mutex<AdlxRuntime>>> = OnceLock::new();

fn get_adlx_runtime() -> Option<&'static Mutex<AdlxRuntime>> {
    ADLX_RUNTIME
        .get_or_init(|| unsafe {
            let module = load_system_dll("amdadlx64.dll")?;
            let qv_raw = GetProcAddress(module, s!("ADLXQueryFullVersion"))?;
            let init_raw = GetProcAddress(module, s!("ADLXInitialize"))?;
            let query_full_version: AdlxQueryFullVersionFn = std::mem::transmute(qv_raw);
            let initialize: AdlxInitializeFn = std::mem::transmute(init_raw);

            let mut full_ver: u64 = 0;
            let qres = query_full_version(&mut full_ver);
            if !adlx_succeeded(qres) {
                return None;
            }
            let mut system: *mut IAdlxSystem = null_mut();
            let ires = initialize(full_ver, &mut system);
            if !adlx_succeeded(ires) || system.is_null() {
                return None;
            }
            Some(Mutex::new(AdlxRuntime { system }))
        })
        .as_ref()
}

fn with_adlx_3d_gpus<F>(mut f: F) -> Result<()>
where
    F: FnMut(u32, &str, *mut IAdlx3DSettingsServices, *mut IAdlxGpu) -> Result<()>,
{
    let runtime =
        get_adlx_runtime().ok_or_else(|| anyhow!("Không khởi tạo được AMD ADLX (amdadlx64.dll)"))?;
    let guard = runtime
        .lock()
        .map_err(|_| anyhow!("ADLX mutex bị lock bất thường"))?;
    let system = guard.system;
    unsafe {
        let sys_vtbl = &*(*system).vtbl;
        let mut gpu_list: *mut IAdlxGpuList = null_mut();
        let res = (sys_vtbl.get_gpus)(system, &mut gpu_list);
        if !adlx_succeeded(res) || gpu_list.is_null() {
            return Err(anyhow!("ADLX GetGPUs lỗi {res}"));
        }

        let mut settings_srv: *mut IAdlx3DSettingsServices = null_mut();
        let res3d = (sys_vtbl.get_3d_settings_services)(system, &mut settings_srv);
        if !adlx_succeeded(res3d) || settings_srv.is_null() {
            ((*(*gpu_list).vtbl).release)(gpu_list);
            return Err(anyhow!("ADLX Get3DSettingsServices lỗi {res3d}"));
        }

        let count = ((*(*gpu_list).vtbl).size)(gpu_list);
        let mut first_err: Option<anyhow::Error> = None;

        for idx in 0..count {
            let mut gpu: *mut IAdlxGpu = null_mut();
            let gres = ((*(*gpu_list).vtbl).at_gpu_list)(gpu_list, idx, &mut gpu);
            if !adlx_succeeded(gres) || gpu.is_null() {
                continue;
            }

            let mut name_ptr: *const c_char = null();
            let _ = ((*(*gpu).vtbl).name)(gpu, &mut name_ptr);
            let gpu_name = if name_ptr.is_null() {
                format!("AMD GPU #{idx}")
            } else {
                CStr::from_ptr(name_ptr).to_string_lossy().into_owned()
            };

            if let Err(err) = f(idx, &gpu_name, settings_srv, gpu) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
            ((*(*gpu).vtbl).release)(gpu);
        }

        ((*(*settings_srv).vtbl).release)(settings_srv);
        ((*(*gpu_list).vtbl).release)(gpu_list);

        if let Some(err) = first_err {
            return Err(err);
        }
    }
    Ok(())
}

fn with_adlx_chill_gpus<F>(mut f: F) -> Result<()>
where
    F: FnMut(u32, &str, *mut IAdlx3DChill) -> Result<()>,
{
    with_adlx_3d_gpus(|idx, gpu_name, settings_srv, gpu| unsafe {
        let mut chill: *mut IAdlx3DChill = null_mut();
        let cres = ((*(*settings_srv).vtbl).get_chill)(settings_srv, gpu, &mut chill);
        if adlx_succeeded(cres) && !chill.is_null() {
            let res = f(idx, gpu_name, chill);
            ((*(*chill).vtbl).release)(chill);
            res?;
        }
        Ok(())
    })
}

fn with_adlx_frtc_gpus<F>(mut f: F) -> Result<()>
where
    F: FnMut(u32, &str, *mut IAdlx3DFrameRateTargetControl) -> Result<()>,
{
    with_adlx_3d_gpus(|idx, gpu_name, settings_srv, gpu| unsafe {
        let mut frtc: *mut IAdlx3DFrameRateTargetControl = null_mut();
        let fres =
            ((*(*settings_srv).vtbl).get_frame_rate_target_control)(settings_srv, gpu, &mut frtc);
        if adlx_succeeded(fres) && !frtc.is_null() {
            let res = f(idx, gpu_name, frtc);
            ((*(*frtc).vtbl).release)(frtc);
            res?;
        }
        Ok(())
    })
}

fn align_to_range(val: i32, range: AdlxIntRange) -> i32 {
    let clamped = val.clamp(range.min_value, range.max_value);
    if range.step <= 1 {
        return clamped;
    }
    let offset = clamped - range.min_value;
    let stepped = range.min_value + (offset / range.step) * range.step;
    stepped.clamp(range.min_value, range.max_value)
}

struct AmdProbeResult {
    summary: String,
    chill_supported: bool,
    frtc_supported: bool,
    chill_range: Option<(i32, i32)>,
    frtc_range: Option<(i32, i32)>,
}

fn amd_probe() -> Result<AmdProbeResult> {
    let mut found_name: Option<String> = None;
    let mut chill_range: Option<(i32, i32)> = None;
    let mut frtc_range: Option<(i32, i32)> = None;
    let mut chill_supported_any = false;
    let mut frtc_supported_any = false;

    with_adlx_3d_gpus(|_idx, gpu_name, settings_srv, gpu| unsafe {
        if found_name.is_none() {
            found_name = Some(gpu_name.to_string());
        }

        let mut chill: *mut IAdlx3DChill = null_mut();
        let cres = ((*(*settings_srv).vtbl).get_chill)(settings_srv, gpu, &mut chill);
        if adlx_succeeded(cres) && !chill.is_null() {
            let mut supported: u8 = 0;
            let sres = ((*(*chill).vtbl).is_supported)(chill, &mut supported);
            if adlx_succeeded(sres) && supported != 0 {
                chill_supported_any = true;
                let mut range = AdlxIntRange::default();
                if adlx_succeeded(((*(*chill).vtbl).get_fps_range)(chill, &mut range)) {
                    chill_range = Some((range.min_value, range.max_value));
                }
            }
            ((*(*chill).vtbl).release)(chill);
        }

        let mut frtc: *mut IAdlx3DFrameRateTargetControl = null_mut();
        let fres =
            ((*(*settings_srv).vtbl).get_frame_rate_target_control)(settings_srv, gpu, &mut frtc);
        if adlx_succeeded(fres) && !frtc.is_null() {
            let mut supported: u8 = 0;
            let sres = ((*(*frtc).vtbl).is_supported)(frtc, &mut supported);
            if adlx_succeeded(sres) && supported != 0 {
                frtc_supported_any = true;
                let mut range = AdlxIntRange::default();
                if adlx_succeeded(((*(*frtc).vtbl).get_fps_range)(frtc, &mut range)) {
                    frtc_range = Some((range.min_value, range.max_value));
                }
            }
            ((*(*frtc).vtbl).release)(frtc);
        }
        Ok(())
    })?;

    let name = found_name.ok_or_else(|| anyhow!("Không tìm thấy GPU AMD qua ADLX"))?;
    if !chill_supported_any && !frtc_supported_any {
        return Err(anyhow!("{name}: Radeon Chill & FRTC không được hỗ trợ"));
    }
    let feat = match (chill_supported_any, frtc_supported_any) {
        (true, true) => "ADLX Chill / FRTC",
        (true, false) => "ADLX Chill",
        (false, true) => "ADLX FRTC",
        (false, false) => unreachable!(),
    };
    Ok(AmdProbeResult {
        summary: format!("{name} ({feat})"),
        chill_supported: chill_supported_any,
        frtc_supported: frtc_supported_any,
        chill_range,
        frtc_range,
    })
}

fn amd_apply_chill_fps(
    target_min_fps: u32,
    saved_states: &mut Vec<AmdChillSavedState>,
) -> Result<String> {
    let mut applied_count = 0usize;
    let mut applied_min = target_min_fps as i32;
    let mut applied_max = 240i32;

    with_adlx_chill_gpus(|idx, _gpu_name, chill| unsafe {
        let vtbl = &*(*chill).vtbl;
        let mut supported: u8 = 0;
        if !adlx_succeeded((vtbl.is_supported)(chill, &mut supported)) || supported == 0 {
            return Ok(());
        }

        let mut cur_enabled: u8 = 0;
        let mut cur_min: i32 = 30;
        let mut cur_max: i32 = 144;
        let _ = (vtbl.is_enabled)(chill, &mut cur_enabled);
        let _ = (vtbl.get_min_fps)(chill, &mut cur_min);
        let _ = (vtbl.get_max_fps)(chill, &mut cur_max);

        if !saved_states.iter().any(|s| s.gpu_index == idx) {
            saved_states.push(AmdChillSavedState {
                gpu_index: idx,
                enabled: cur_enabled != 0,
                min_fps: cur_min,
                max_fps: cur_max,
            });
        }

        let mut range = AdlxIntRange {
            min_value: 20,
            max_value: 300,
            step: 1,
        };
        let _ = (vtbl.get_fps_range)(chill, &mut range);

        let new_min = align_to_range(target_min_fps as i32, range);
        let desired_max = cur_max.max(240).max(new_min);
        let new_max = align_to_range(desired_max, range).max(new_min);

        // Set MaxFPS first (unless reducing below current min) so MinFPS <= MaxFPS constraint always holds.
        let r_max = (vtbl.set_max_fps)(chill, new_max);
        let r_min = (vtbl.set_min_fps)(chill, new_min);
        if !adlx_succeeded(r_min) {
            let _ = (vtbl.set_max_fps)(chill, new_max);
            let r_min2 = (vtbl.set_min_fps)(chill, new_min);
            if !adlx_succeeded(r_min2) {
                return Err(anyhow!("SetMinFPS lỗi {r_min2} (SetMaxFPS={r_max})"));
            }
        }
        let r_en = (vtbl.set_enabled)(chill, 1);
        if !adlx_succeeded(r_en) {
            return Err(anyhow!("SetEnabled(true) lỗi {r_en}"));
        }

        applied_min = new_min;
        applied_max = new_max;
        applied_count += 1;
        Ok(())
    })?;

    if applied_count == 0 {
        return Err(anyhow!("Không có GPU AMD nào hỗ trợ Radeon Chill"));
    }

    Ok(format!(
        "AMD ADLX Radeon Chill ON (Min {applied_min} / Max {applied_max} FPS)"
    ))
}

fn amd_restore_chill(saved_states: &[AmdChillSavedState]) -> Result<String> {
    let mut restored_count = 0usize;
    with_adlx_chill_gpus(|idx, _gpu_name, chill| unsafe {
        let Some(saved) = saved_states.iter().find(|s| s.gpu_index == idx) else {
            return Ok(());
        };
        let vtbl = &*(*chill).vtbl;
        let _ = (vtbl.set_max_fps)(chill, saved.max_fps);
        let _ = (vtbl.set_min_fps)(chill, saved.min_fps);
        let _ = (vtbl.set_enabled)(chill, u8::from(saved.enabled));
        restored_count += 1;
        Ok(())
    })?;
    Ok(format!("Đã khôi phục AMD Radeon Chill ({restored_count} GPU)"))
}

fn amd_apply_frtc_fps(
    target_fps: u32,
    saved_states: &mut Vec<AmdFrtcSavedState>,
) -> Result<String> {
    let mut applied_count = 0usize;
    let mut applied_fps = target_fps as i32;

    with_adlx_frtc_gpus(|idx, _gpu_name, frtc| unsafe {
        let vtbl = &*(*frtc).vtbl;
        let mut supported: u8 = 0;
        if !adlx_succeeded((vtbl.is_supported)(frtc, &mut supported)) || supported == 0 {
            return Ok(());
        }

        let mut cur_enabled: u8 = 0;
        let mut cur_fps: i32 = 60;
        let _ = (vtbl.is_enabled)(frtc, &mut cur_enabled);
        let _ = (vtbl.get_fps)(frtc, &mut cur_fps);

        if !saved_states.iter().any(|s| s.gpu_index == idx) {
            saved_states.push(AmdFrtcSavedState {
                gpu_index: idx,
                enabled: cur_enabled != 0,
                fps: cur_fps,
            });
        }

        let mut range = AdlxIntRange {
            min_value: 20,
            max_value: 300,
            step: 1,
        };
        let _ = (vtbl.get_fps_range)(frtc, &mut range);

        let new_fps = align_to_range(target_fps as i32, range);
        let r_fps = (vtbl.set_fps)(frtc, new_fps);
        if !adlx_succeeded(r_fps) {
            return Err(anyhow!("FRTC SetFPS lỗi {r_fps}"));
        }
        let r_en = (vtbl.set_enabled)(frtc, 1);
        if !adlx_succeeded(r_en) {
            return Err(anyhow!("FRTC SetEnabled(true) lỗi {r_en}"));
        }

        applied_fps = new_fps;
        applied_count += 1;
        Ok(())
    })?;

    if applied_count == 0 {
        return Err(anyhow!("Không có GPU AMD nào hỗ trợ FRTC"));
    }

    Ok(format!("AMD ADLX FRTC ON (khóa trần {applied_fps} FPS)"))
}

fn amd_pause_frtc() -> Result<()> {
    with_adlx_frtc_gpus(|_idx, _gpu_name, frtc| unsafe {
        let vtbl = &*(*frtc).vtbl;
        let mut supported: u8 = 0;
        if adlx_succeeded((vtbl.is_supported)(frtc, &mut supported)) && supported != 0 {
            let _ = (vtbl.set_enabled)(frtc, 0);
        }
        Ok(())
    })
}

fn amd_restore_frtc(saved_states: &[AmdFrtcSavedState]) -> Result<String> {
    let mut restored_count = 0usize;
    with_adlx_frtc_gpus(|idx, _gpu_name, frtc| unsafe {
        let Some(saved) = saved_states.iter().find(|s| s.gpu_index == idx) else {
            return Ok(());
        };
        let vtbl = &*(*frtc).vtbl;
        let _ = (vtbl.set_fps)(frtc, saved.fps);
        let _ = (vtbl.set_enabled)(frtc, u8::from(saved.enabled));
        restored_count += 1;
        Ok(())
    })?;
    Ok(format!("Đã khôi phục AMD FRTC ({restored_count} GPU)"))
}

// ============================================================================
// NVIDIA NVAPI DRS (nvapi64.dll) — Global Base Profile Background Max FPS
// ============================================================================

const NVAPI_OK: i32 = 0;
const NVAPI_SETTING_NOT_FOUND: i32 = -163;

const NVAPI_INITIALIZE_ID: u32 = 0x0150_E828;
const NVAPI_UNLOAD_ID: u32 = 0xD22B_DD7E;
const NVAPI_DRS_CREATE_SESSION_ID: u32 = 0x0694_D52E;
const NVAPI_DRS_DESTROY_SESSION_ID: u32 = 0xDAD9_CFF8;
const NVAPI_DRS_LOAD_SETTINGS_ID: u32 = 0x375D_BD6B;
const NVAPI_DRS_SAVE_SETTINGS_ID: u32 = 0xFCBC_7E14;
const NVAPI_DRS_GET_BASE_PROFILE_ID: u32 = 0xDA84_66A0;
const NVAPI_DRS_GET_SETTING_ID: u32 = 0x73BF_8338;
const NVAPI_DRS_SET_SETTING_ID: u32 = 0x577D_D202;
const NVAPI_DRS_DELETE_PROFILE_SETTING_ID: u32 = 0xE4A2_6362;

/// NVAPI DRS Setting ID for "Background Application Max Frame Rate".
const NVDRS_BG_APP_MAX_FRAME_RATE_ID: u32 = 0x1083_5005;
const NVDRS_DWORD_TYPE: u32 = 0;
const NVAPI_UNICODE_STRING_MAX: usize = 2048;
const NVDRS_BINARY_DATA_MAX: usize = 4096;

#[repr(C)]
#[derive(Clone, Copy)]
struct NvDrsBinarySetting {
    value_length: u32,
    value_data: [u8; NVDRS_BINARY_DATA_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
union NvDrsSettingValue {
    u32_value: u32,
    binary_value: NvDrsBinarySetting,
    wsz_value: [u16; NVAPI_UNICODE_STRING_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NvDrsSettingV1 {
    version: u32,
    setting_name: [u16; NVAPI_UNICODE_STRING_MAX],
    setting_id: u32,
    setting_type: u32,
    setting_location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined: NvDrsSettingValue,
    current: NvDrsSettingValue,
}

const NVDRS_SETTING_VER1: u32 = (size_of::<NvDrsSettingV1>() as u32) | (1 << 16);

impl NvDrsSettingV1 {
    fn zeroed_dword(setting_id: u32, value: u32) -> Self {
        let mut s: Self = unsafe { std::mem::zeroed() };
        s.version = NVDRS_SETTING_VER1;
        s.setting_id = setting_id;
        s.setting_type = NVDRS_DWORD_TYPE;
        s.current.u32_value = value;
        s
    }
}

type NvApiQueryInterfaceFn = unsafe extern "C" fn(u32) -> *const c_void;
type NvApiVoidFn = unsafe extern "C" fn() -> i32;
type NvApiDrsCreateSessionFn = unsafe extern "C" fn(*mut *mut c_void) -> i32;
type NvApiDrsSessionFn = unsafe extern "C" fn(*mut c_void) -> i32;
type NvApiDrsGetBaseProfileFn = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
type NvApiDrsSettingFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut NvDrsSettingV1) -> i32;
type NvApiDrsDeleteSettingFn = unsafe extern "C" fn(*mut c_void, *mut c_void, u32) -> i32;

struct NvApiExports {
    initialize: NvApiVoidFn,
    unload: Option<NvApiVoidFn>,
    drs_create_session: NvApiDrsCreateSessionFn,
    drs_destroy_session: NvApiDrsSessionFn,
    drs_load_settings: NvApiDrsSessionFn,
    drs_save_settings: NvApiDrsSessionFn,
    drs_get_base_profile: NvApiDrsGetBaseProfileFn,
    drs_get_setting: NvApiDrsSettingFn,
    drs_set_setting: NvApiDrsSettingFn,
    drs_delete_profile_setting: NvApiDrsDeleteSettingFn,
}

static NVAPI_EXPORTS: OnceLock<Option<NvApiExports>> = OnceLock::new();

unsafe fn resolve_nv(qi: NvApiQueryInterfaceFn, id: u32) -> Option<*const c_void> {
    let ptr = qi(id);
    if ptr.is_null() {
        None
    } else {
        Some(ptr)
    }
}

fn get_nvapi_exports() -> Option<&'static NvApiExports> {
    NVAPI_EXPORTS
        .get_or_init(|| unsafe {
            let module = load_system_dll("nvapi64.dll")?;
            let qi_raw = GetProcAddress(module, s!("nvapi_QueryInterface"))?;
            let qi: NvApiQueryInterfaceFn = std::mem::transmute(qi_raw);

            Some(NvApiExports {
                initialize: std::mem::transmute(resolve_nv(qi, NVAPI_INITIALIZE_ID)?),
                unload: resolve_nv(qi, NVAPI_UNLOAD_ID).map(|p| std::mem::transmute(p)),
                drs_create_session: std::mem::transmute(resolve_nv(qi, NVAPI_DRS_CREATE_SESSION_ID)?),
                drs_destroy_session: std::mem::transmute(resolve_nv(
                    qi,
                    NVAPI_DRS_DESTROY_SESSION_ID,
                )?),
                drs_load_settings: std::mem::transmute(resolve_nv(qi, NVAPI_DRS_LOAD_SETTINGS_ID)?),
                drs_save_settings: std::mem::transmute(resolve_nv(qi, NVAPI_DRS_SAVE_SETTINGS_ID)?),
                drs_get_base_profile: std::mem::transmute(resolve_nv(
                    qi,
                    NVAPI_DRS_GET_BASE_PROFILE_ID,
                )?),
                drs_get_setting: std::mem::transmute(resolve_nv(qi, NVAPI_DRS_GET_SETTING_ID)?),
                drs_set_setting: std::mem::transmute(resolve_nv(qi, NVAPI_DRS_SET_SETTING_ID)?),
                drs_delete_profile_setting: std::mem::transmute(resolve_nv(
                    qi,
                    NVAPI_DRS_DELETE_PROFILE_SETTING_ID,
                )?),
            })
        })
        .as_ref()
}

struct NvDrsSession {
    exports: &'static NvApiExports,
    session: *mut c_void,
    base_profile: *mut c_void,
}

impl NvDrsSession {
    fn open() -> Result<Self> {
        let exports = get_nvapi_exports().ok_or_else(|| anyhow!("Không nạp được nvapi64.dll"))?;
        let init_status = unsafe { (exports.initialize)() };
        if init_status != NVAPI_OK {
            return Err(anyhow!("NvAPI_Initialize lỗi {init_status}"));
        }

        let mut session: *mut c_void = null_mut();
        let res = unsafe { (exports.drs_create_session)(&mut session) };
        if res != NVAPI_OK || session.is_null() {
            if let Some(unload) = exports.unload {
                unsafe {
                    let _ = unload();
                }
            }
            return Err(anyhow!("NvAPI_DRS_CreateSession lỗi {res}"));
        }

        let load_res = unsafe { (exports.drs_load_settings)(session) };
        if load_res != NVAPI_OK {
            unsafe {
                let _ = (exports.drs_destroy_session)(session);
                if let Some(unload) = exports.unload {
                    let _ = unload();
                }
            }
            return Err(anyhow!("NvAPI_DRS_LoadSettings lỗi {load_res}"));
        }

        let mut base_profile: *mut c_void = null_mut();
        let prof_res = unsafe { (exports.drs_get_base_profile)(session, &mut base_profile) };
        if prof_res != NVAPI_OK || base_profile.is_null() {
            unsafe {
                let _ = (exports.drs_destroy_session)(session);
                if let Some(unload) = exports.unload {
                    let _ = unload();
                }
            }
            return Err(anyhow!("NvAPI_DRS_GetBaseProfile lỗi {prof_res}"));
        }

        Ok(Self {
            exports,
            session,
            base_profile,
        })
    }
}

impl Drop for NvDrsSession {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.exports.drs_destroy_session)(self.session);
            if let Some(unload) = self.exports.unload {
                let _ = unload();
            }
        }
    }
}

fn nvapi_probe() -> Result<String> {
    let _session = NvDrsSession::open()?;
    Ok("NVIDIA GPU (NVAPI DRS)".to_string())
}

fn nvapi_apply_bg_fps(target_fps: u32, saved: &mut Option<NvSavedState>) -> Result<String> {
    let drs = NvDrsSession::open()?;

    if saved.is_none() {
        let mut cur = NvDrsSettingV1::zeroed_dword(NVDRS_BG_APP_MAX_FRAME_RATE_ID, 0);
        let gres = unsafe { (drs.exports.drs_get_setting)(drs.session, drs.base_profile, &mut cur) };
        if gres == NVAPI_OK {
            *saved = Some(NvSavedState {
                had_value: true,
                prev_value: unsafe { cur.current.u32_value },
            });
        } else {
            *saved = Some(NvSavedState {
                had_value: false,
                prev_value: 0,
            });
        }
    }

    let mut setting = NvDrsSettingV1::zeroed_dword(NVDRS_BG_APP_MAX_FRAME_RATE_ID, target_fps);
    let sres = unsafe { (drs.exports.drs_set_setting)(drs.session, drs.base_profile, &mut setting) };
    if sres != NVAPI_OK {
        return Err(anyhow!("NvAPI_DRS_SetSetting lỗi {sres}"));
    }

    let save_res = unsafe { (drs.exports.drs_save_settings)(drs.session) };
    if save_res != NVAPI_OK {
        return Err(anyhow!("NvAPI_DRS_SaveSettings lỗi {save_res}"));
    }

    Ok(format!("NVIDIA Background Max FPS = {target_fps}"))
}

fn nvapi_restore_bg_fps(saved: &NvSavedState) -> Result<String> {
    let drs = NvDrsSession::open()?;
    if saved.had_value {
        let mut setting =
            NvDrsSettingV1::zeroed_dword(NVDRS_BG_APP_MAX_FRAME_RATE_ID, saved.prev_value);
        let sres =
            unsafe { (drs.exports.drs_set_setting)(drs.session, drs.base_profile, &mut setting) };
        if sres != NVAPI_OK {
            return Err(anyhow!("NvAPI_DRS_SetSetting restore lỗi {sres}"));
        }
    } else {
        let dres = unsafe {
            (drs.exports.drs_delete_profile_setting)(
                drs.session,
                drs.base_profile,
                NVDRS_BG_APP_MAX_FRAME_RATE_ID,
            )
        };
        if dres != NVAPI_OK && dres != NVAPI_SETTING_NOT_FOUND {
            return Err(anyhow!("NvAPI_DRS_DeleteProfileSetting lỗi {dres}"));
        }
    }

    let save_res = unsafe { (drs.exports.drs_save_settings)(drs.session) };
    if save_res != NVAPI_OK {
        return Err(anyhow!("NvAPI_DRS_SaveSettings restore lỗi {save_res}"));
    }

    Ok("Đã khôi phục NVIDIA Background Max FPS".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvapi_drs_struct_layout_and_version_valid() {
        assert_eq!(size_of::<NvDrsSettingV1>(), 12320);
        assert_eq!(NVDRS_SETTING_VER1, 0x0001_3020);
    }

    #[test]
    fn detect_gpu_driver_probe_safe() {
        let info = probe_gpu_drivers();
        assert!(!info.summary.is_empty());
        if get_adlx_runtime().is_some() {
            assert!(
                info.amd_detected,
                "Expected AMD GPU detection when amdadlx64.dll is loaded (got: {})",
                info.summary
            );
        }
    }

    #[test]
    fn adlx_repeated_probe_does_not_crash() {
        for _ in 0..5 {
            let info = probe_gpu_drivers();
            assert!(!info.summary.is_empty());
        }
    }

    #[test]
    fn desktop_utility_classifier_distinguishes_games() {
        assert!(is_desktop_utility_exe("chrome.exe"));
        assert!(is_desktop_utility_exe("Antigravity.exe"));
        assert!(is_desktop_utility_exe("explorer.exe"));
        assert!(is_desktop_utility_exe("optimize_core.exe"));
        assert!(!is_desktop_utility_exe("DeltaForceClient-Win64-Shipping.exe"));
        assert!(!is_desktop_utility_exe("cs2.exe"));
        assert!(!is_desktop_utility_exe("eldenring.exe"));
    }
}
