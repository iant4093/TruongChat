//! RAII wake lock keeping the OS awake while voice calls, screen shares, or transfers run.

#[cfg(target_os = "macos")]
use std::process::{Child, Command, Stdio};

/// Holds an OS sleep-prevention assertion until dropped.
pub struct DaemonWakeLock {
    #[cfg(target_os = "macos")]
    child: Option<Child>,
    #[cfg(target_os = "windows")]
    handle: Option<isize>,
}

impl DaemonWakeLock {
    pub fn acquire(reason: &str) -> Self {
        #[cfg(target_os = "macos")]
        {
            let _ = reason;
            let pid = std::process::id().to_string();
            let child = Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Power::{
                PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
            };
            use windows::Win32::System::Threading::{
                POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
            };
            use windows::core::PWSTR;
            let mut reason_w: Vec<u16> = reason.encode_utf16().chain(std::iter::once(0)).collect();
            let ctx = REASON_CONTEXT {
                Version: 0,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    SimpleReasonString: PWSTR(reason_w.as_mut_ptr()),
                },
            };
            let handle = unsafe { PowerCreateRequest(&ctx) }.ok().and_then(|h| {
                if unsafe { PowerSetRequest(h, PowerRequestSystemRequired) }.is_ok() {
                    Some(h.0 as isize)
                } else {
                    let _ = unsafe { CloseHandle(h) };
                    None
                }
            });
            Self { handle }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = reason;
            Self {}
        }
    }
}

impl Drop for DaemonWakeLock {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(ref mut child) = self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(target_os = "windows")]
        if let Some(raw) = self.handle.take() {
            use windows::Win32::Foundation::{CloseHandle, HANDLE};
            use windows::Win32::System::Power::{PowerClearRequest, PowerRequestSystemRequired};
            let h = HANDLE(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PowerClearRequest(h, PowerRequestSystemRequired);
                let _ = CloseHandle(h);
            }
        }
    }
}
