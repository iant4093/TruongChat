//! The app's own commands and state. Start here: add a command, then list it in `lib.rs`'s
//! `generate_handler!`, `build.rs`'s `APP_COMMANDS` and a window's capability (the
//! `command_check` test fails until all three agree).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;
use truongchat_protocol::{DaemonRequest, DaemonResponse, DaemonStatus};

use crate::daemon_client::DaemonBridge;
use crate::updater::{self, UpdateLockGuard, UpdaterAppState};

pub struct AppState {
    data_dir: PathBuf,
    update_flag: Arc<AtomicBool>,
    quiesce_flag: Arc<AtomicBool>,
    shutting_down: AtomicBool,
    daemon: Mutex<Option<Arc<DaemonBridge>>>,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            update_flag: Arc::new(AtomicBool::new(false)),
            quiesce_flag: Arc::new(AtomicBool::new(false)),
            shutting_down: AtomicBool::new(false),
            daemon: Mutex::new(None),
        }
    }

    pub fn attach_daemon(&self, bridge: Arc<DaemonBridge>) {
        *self.daemon.lock() = Some(bridge);
    }

    /// True while the app is downloading or installing its own update.
    pub fn self_updating(&self) -> bool {
        self.update_flag.load(Ordering::SeqCst)
    }

    /// What quitting or an automatic update would cut short right now ("You are in a voice call"),
    /// or `None`.
    pub fn busy_reason(&self) -> Option<String> {
        self.daemon
            .lock()
            .as_ref()
            .and_then(|bridge| bridge.busy_reason())
    }
}

impl UpdaterAppState for AppState {
    fn try_lock_update(&self) -> Option<UpdateLockGuard> {
        UpdateLockGuard::try_acquire(&self.update_flag)
    }
    fn enter_update_quiesce(&self) -> UpdateLockGuard {
        UpdateLockGuard::set_scoped(&self.quiesce_flag)
    }
    fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }
    fn cancel_all_and_wait(&self, _timeout: std::time::Duration) {
        if let Some(bridge) = self.daemon.lock().as_ref() {
            bridge.close();
        }
    }
    fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }
}

/// Settings' Install button. The automatic updater calls `install_update` with `auto` true.
#[tauri::command]
pub async fn install_native_update(app: AppHandle) -> Result<(), String> {
    install_update(app, false).await
}

pub async fn install_update(app: AppHandle, auto: bool) -> Result<(), String> {
    let busy = app
        .try_state::<AppState>()
        .and_then(|state| state.busy_reason());
    if let Some(reason) = busy {
        return Err(if auto {
            format!("{}{reason}", crate::auto_update::BUSY_ERROR_PREFIX)
        } else {
            format!("{reason}. Try again when it's done.")
        });
    }
    updater::install_update::<AppState>(app, auto).await
}

/// The mini view's Open button.
#[tauri::command]
pub fn show_main_window(app: AppHandle) {
    crate::main_window::show(&app);
}

/// Sends any [`DaemonRequest`] to `truongchat-daemon` over local IPC.
#[tauri::command]
pub async fn daemon_request(
    app: AppHandle,
    request: DaemonRequest,
) -> Result<DaemonResponse, String> {
    let bridge = daemon_bridge(&app)?;
    bridge.request(&app, request).await
}

/// Queries live health and identity status from `truongchat-daemon`.
#[tauri::command]
pub async fn get_daemon_status(app: AppHandle) -> Result<DaemonStatus, String> {
    let bridge = daemon_bridge(&app)?;
    bridge.get_status(&app).await
}

/// Opens a strictly validated `http://` or `https://` URL using the OS default browser.
///
/// Does not widen `plugins.shell.open` regex in `tauri.conf.json`.
#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), String> {
    validate_external_url(&url)?;
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let program = "xdg-open";

    std::process::Command::new(program)
        .arg(&url)
        .spawn()
        .map(|_| ())
        .map_err(|err| {
            tracing::warn!(url = %url, error = %err, "failed to open external URL");
            "Couldn't open that link in your browser.".into()
        })
}

/// Opens a native multi-file picker dialog and returns selected local file paths.
///
/// Returns an empty vector cleanly if the user cancels the dialog.
#[tauri::command]
pub async fn pick_attachment_files(app: AppHandle) -> Result<Vec<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_files(move |selection| {
        let paths = selection
            .unwrap_or_default()
            .into_iter()
            .filter_map(|fp| fp.into_path().ok())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let _ = tx.send(paths);
    });
    rx.await
        .map_err(|_| "Couldn't open the file picker. Please try again.".into())
}

/// Executes a voice/screen-share quick action from the tray mini view or menu.
#[tauri::command]
pub async fn tray_quick_action(app: AppHandle, action: String) -> Result<DaemonStatus, String> {
    let bridge = daemon_bridge(&app)?;
    bridge.tray_quick_action(&app, &action).await
}

fn daemon_bridge(app: &AppHandle) -> Result<Arc<DaemonBridge>, String> {
    app.try_state::<Arc<DaemonBridge>>()
        .map(|s| Arc::clone(s.inner()))
        .ok_or_else(|| "TruongChat is still starting up. Please try again in a moment.".into())
}

const MAX_EXTERNAL_URL_LEN: usize = 4096;

/// Validates that `url` is a well-formed `http://` or `https://` URL with a non-empty host,
/// no embedded credentials (`user:pass@`), no control characters, and a bounded length.
pub(crate) fn validate_external_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("URL cannot be empty".into());
    }
    if trimmed.len() > MAX_EXTERNAL_URL_LEN {
        return Err("URL exceeds maximum allowed length".into());
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("URL contains invalid whitespace or control characters".into());
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| "Only http:// and https:// URLs are allowed".to_string())?;
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    if authority.is_empty() || authority.starts_with(':') {
        return Err("URL must include a valid host".into());
    }
    if authority.contains('@') {
        return Err("Credentialed URLs are not allowed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_external_url;

    #[test]
    fn external_url_validation_allows_only_http_and_https() {
        assert!(validate_external_url("https://example.com/path?a=1#b").is_ok());
        assert!(validate_external_url("http://localhost:8080/test").is_ok());
        assert!(validate_external_url("javascript:alert(1)").is_err());
        assert!(validate_external_url("file:///etc/passwd").is_err());
        assert!(validate_external_url("data:text/html,<script>").is_err());
        assert!(validate_external_url("https://").is_err());
        assert!(validate_external_url("https://example.com/a b").is_err());
        assert!(validate_external_url("https://example.com/\r\ninjected").is_err());
        assert!(validate_external_url("HTTPS://example.com").is_err());
        // Userinfo spoofing / credentialed URLs
        assert!(validate_external_url("https://user:pass@example.com").is_err());
        assert!(validate_external_url("http://trusted.example@evil.example/login").is_err());
        assert!(validate_external_url("https://user@example.com/path").is_err());
        // Backslash authority confusion
        assert!(validate_external_url("https://user@evil.com\\@good.com").is_err());
        // Control characters
        assert!(validate_external_url("https://example.com/\0foo").is_err());
        assert!(validate_external_url("https://example.com/\tfoo").is_err());
        assert!(validate_external_url("https://example.com/\x7ffoo").is_err());
        // Oversized URLs (> 4096 chars)
        let exact_max = format!("https://example.com/{}", "a".repeat(4096 - 20));
        assert_eq!(exact_max.len(), 4096);
        assert!(validate_external_url(&exact_max).is_ok());
        let too_long = format!("https://example.com/{}", "a".repeat(4096));
        assert!(validate_external_url(&too_long).is_err());
    }
}
