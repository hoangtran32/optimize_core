use std::collections::HashSet;
use windows::core::Interface;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::Audio::{
    eConsole, eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2,
    IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self, ()> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(())
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Returns PIDs that currently have an active WASAPI audio playback session on the default render device.
/// Degrades gracefully to an empty set if no audio device is present or COM fails.
pub fn get_active_audio_pids() -> HashSet<u32> {
    let mut pids = HashSet::new();
    let Ok(_com) = ComGuard::init() else {
        return pids;
    };

    unsafe {
        let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return pids;
        };

        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
            return pids;
        };

        let Ok(session_mgr): windows::core::Result<IAudioSessionManager2> =
            device.Activate(CLSCTX_ALL, None)
        else {
            return pids;
        };

        let Ok(session_enum) = session_mgr.GetSessionEnumerator() else {
            return pids;
        };

        let Ok(count) = session_enum.GetCount() else {
            return pids;
        };

        for idx in 0..count {
            let Ok(ctrl) = session_enum.GetSession(idx) else {
                continue;
            };
            let Ok(ctrl2): windows::core::Result<IAudioSessionControl2> = ctrl.cast() else {
                continue;
            };
            if let Ok(state) = ctrl2.GetState() {
                if state == AudioSessionStateActive {
                    if let Ok(pid) = ctrl2.GetProcessId() {
                        if pid != 0 {
                            pids.insert(pid);
                        }
                    }
                }
            }
        }
    }

    pids
}
