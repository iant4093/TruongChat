//! The app's own commands and state. Start here: add a command, then list it in `lib.rs`'s
//! `generate_handler!`, `build.rs`'s `APP_COMMANDS` and a window's capability (the
//! `command_check` test fails until all three agree).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tauri::{AppHandle, Manager};

use crate::updater::{self, UpdateLockGuard, UpdaterAppState};

pub struct AppState {
    data_dir: PathBuf,
    update_flag: Arc<AtomicBool>,
    quiesce_flag: Arc<AtomicBool>,
    shutting_down: AtomicBool,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            update_flag: Arc::new(AtomicBool::new(false)),
            quiesce_flag: Arc::new(AtomicBool::new(false)),
            shutting_down: AtomicBool::new(false),
        }
    }

    /// True while the app is downloading or installing its own update.
    pub fn self_updating(&self) -> bool {
        self.update_flag.load(Ordering::SeqCst)
    }

    /// What quitting or an automatic update would cut short right now ("A sync is running"),
    /// or `None`. Add the app's own long jobs here.
    pub fn busy_reason(&self) -> Option<String> {
        None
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
        // Stop the app's own background work here before an update replaces the app.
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
