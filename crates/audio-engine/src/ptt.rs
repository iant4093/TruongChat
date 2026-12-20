//! Global Push-to-Talk (PTT) controller with cross-platform permission checks and
//! lock-free atomic gating for OS audio capture.
//!
//! - On **Windows**: polls `GetAsyncKeyState` so PTT remains responsive even when an
//!   admin-elevated fullscreen game holds foreground focus.
//! - On **macOS**: verifies Input Monitoring permission (`CGPreflightListenEventAccess`) and
//!   reads key state via `CGEventSourceKeyState` with graceful non-crashing fallback when
//!   permission is not yet granted.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::RwLock;

/// Checks whether macOS Input Monitoring permission has been granted for global PTT key monitoring.
/// Always returns `true` on non-macOS platforms.
#[cfg(target_os = "macos")]
#[must_use]
pub fn check_input_monitoring_permission() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightListenEventAccess() -> bool;
    }
    // SAFETY: Pure read-only CoreGraphics preflight check with no pointer arguments.
    unsafe { CGPreflightListenEventAccess() }
}

/// Checks whether Input Monitoring permission is available (always `true` outside macOS).
#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn check_input_monitoring_permission() -> bool {
    true
}

/// Thread-safe Push-to-Talk state and optional global keybind monitor.
#[derive(Debug, Clone)]
pub struct PttController {
    enabled: Arc<AtomicBool>,
    manual_active: Arc<AtomicBool>,
    global_key_active: Arc<AtomicBool>,
    keybind: Arc<RwLock<Option<String>>>,
}

impl Default for PttController {
    fn default() -> Self {
        Self::new(false, None)
    }
}

impl PttController {
    /// Creates a new [`PttController`].
    #[must_use]
    pub fn new(enabled: bool, keybind: Option<String>) -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(enabled)),
            manual_active: Arc::new(AtomicBool::new(false)),
            global_key_active: Arc::new(AtomicBool::new(false)),
            keybind: Arc::new(RwLock::new(keybind)),
        }
    }

    /// Enables or disables Push-to-Talk gating.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.manual_active.store(false, Ordering::Relaxed);
            self.global_key_active.store(false, Ordering::Relaxed);
        }
    }

    /// Returns whether Push-to-Talk gating is enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Sets the configured global keybind string (e.g. `"V"`, `"Space"`, `"LeftAlt"`, `"F9"`).
    pub fn set_keybind(&self, keybind: Option<String>) {
        *self.keybind.write() = keybind;
    }

    /// Returns the currently configured keybind string.
    #[must_use]
    pub fn keybind(&self) -> Option<String> {
        self.keybind.read().clone()
    }

    /// Sets manual PTT activation state (used by UI hold buttons and headless tests).
    pub fn set_active(&self, active: bool) {
        self.manual_active.store(active, Ordering::Relaxed);
    }

    /// Returns whether the microphone is allowed to transmit right now.
    ///
    /// When PTT is disabled (voice-activity mode), always returns `true`.
    /// When PTT is enabled, returns `true` iff manual or global keybind is pressed.
    #[inline]
    #[must_use]
    pub fn is_transmitting(&self) -> bool {
        !self.enabled.load(Ordering::Relaxed)
            || self.manual_active.load(Ordering::Relaxed)
            || self.global_key_active.load(Ordering::Relaxed)
    }

    /// Polls the OS key state once and updates the internal global key flag.
    /// Safe to call even when macOS Input Monitoring permission has not been granted.
    pub fn poll_once(&self) -> bool {
        if !self.enabled.load(Ordering::Relaxed) {
            self.global_key_active.store(false, Ordering::Relaxed);
            return false;
        }
        let Some(bind) = self.keybind.read().clone() else {
            self.global_key_active.store(false, Ordering::Relaxed);
            return false;
        };
        let pressed = query_platform_key_down(&bind);
        self.global_key_active.store(pressed, Ordering::Relaxed);
        pressed
    }

    /// Spawns a lightweight background polling task for global PTT key monitoring.
    /// Returns a stop handle that aborts polling when dropped.
    #[must_use]
    pub fn spawn_monitor(&self, poll_interval: Duration) -> PttMonitorHandle {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let controller = self.clone();
        let interval = poll_interval.max(Duration::from_millis(8));

        let task = tokio::spawn(async move {
            #[cfg(target_os = "macos")]
            if !check_input_monitoring_permission() {
                tracing::warn!(
                    "macOS Input Monitoring permission not granted; global PTT key monitor using manual fallback"
                );
                return;
            }

            while !stop_clone.load(Ordering::Relaxed) {
                controller.poll_once();
                tokio::time::sleep(interval).await;
            }
        });

        PttMonitorHandle {
            stop,
            task: Some(task),
        }
    }
}

/// RAII handle stopping a spawned global PTT monitor task.
pub struct PttMonitorHandle {
    stop: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl PttMonitorHandle {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

impl Drop for PttMonitorHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "macos")]
fn query_platform_key_down(keybind: &str) -> bool {
    if !check_input_monitoring_permission() {
        return false;
    }
    let Some(keycode) = macos_keycode(keybind) else {
        return false;
    };
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    }
    // kCGEventSourceStateCombinedSessionState = 0
    unsafe { CGEventSourceKeyState(0, keycode) }
}

#[cfg(target_os = "macos")]
fn macos_keycode(keybind: &str) -> Option<u16> {
    match keybind.trim().to_ascii_lowercase().as_str() {
        "a" => Some(0x00),
        "s" => Some(0x01),
        "d" => Some(0x02),
        "f" => Some(0x03),
        "h" => Some(0x04),
        "g" => Some(0x05),
        "z" => Some(0x06),
        "x" => Some(0x07),
        "c" => Some(0x08),
        "v" => Some(0x09),
        "b" => Some(0x0b),
        "q" => Some(0x0c),
        "w" => Some(0x0d),
        "e" => Some(0x0e),
        "r" => Some(0x0f),
        "t" => Some(0x11),
        "space" => Some(0x31),
        "tab" => Some(0x30),
        "leftalt" | "alt" | "option" | "leftoption" => Some(0x3a),
        "rightalt" | "rightoption" => Some(0x3d),
        "leftctrl" | "ctrl" | "control" => Some(0x3b),
        "leftshift" | "shift" => Some(0x38),
        "capslock" => Some(0x39),
        "f1" => Some(0x7a),
        "f2" => Some(0x78),
        "f3" => Some(0x63),
        "f4" => Some(0x76),
        "f5" => Some(0x60),
        "f6" => Some(0x61),
        "f7" => Some(0x62),
        "f8" => Some(0x64),
        "f9" => Some(0x65),
        "f10" => Some(0x6d),
        "f11" => Some(0x67),
        "f12" => Some(0x6f),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
fn query_platform_key_down(keybind: &str) -> bool {
    let Some(vk) = windows_virtual_key(keybind) else {
        return false;
    };
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetAsyncKeyState(vkey: i32) -> i16;
    }
    // High bit set means key is currently physically down (works even over elevated windows).
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

#[cfg(target_os = "windows")]
fn windows_virtual_key(keybind: &str) -> Option<i32> {
    let k = keybind.trim().to_ascii_lowercase();
    if k.len() == 1 {
        let ch = k.as_bytes()[0];
        if ch.is_ascii_alphabetic() {
            return Some(i32::from(ch.to_ascii_uppercase()));
        }
        if ch.is_ascii_digit() {
            return Some(i32::from(ch));
        }
    }
    match k.as_str() {
        "space" => Some(0x20),
        "tab" => Some(0x09),
        "capslock" => Some(0x14),
        "shift" | "leftshift" => Some(0xA0),
        "ctrl" | "control" | "leftctrl" => Some(0xA2),
        "alt" | "leftalt" => Some(0xA4),
        "rightalt" => Some(0xA5),
        "mouse4" | "xbutton1" => Some(0x05),
        "mouse5" | "xbutton2" => Some(0x06),
        "f1" => Some(0x70),
        "f2" => Some(0x71),
        "f3" => Some(0x72),
        "f4" => Some(0x73),
        "f5" => Some(0x74),
        "f6" => Some(0x75),
        "f7" => Some(0x76),
        "f8" => Some(0x77),
        "f9" => Some(0x78),
        "f10" => Some(0x79),
        "f11" => Some(0x7A),
        "f12" => Some(0x7B),
        _ => None,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn query_platform_key_down(_keybind: &str) -> bool {
    false
}
