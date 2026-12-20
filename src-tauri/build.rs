/// Every app command registered in `generate_handler!` (`lib.rs`). Declaring them in an app ACL
/// manifest makes Tauri check every call against the window's capability. The
/// `command_check` test keeps this list, the handler list and the capabilities in step.
const APP_COMMANDS: &[&str] = &[
    "get_theme",
    "set_theme",
    "settings_all",
    "settings_set",
    "log_error",
    "recent_errors",
    "request_quit",
    "about_info",
    "open_data_folder",
    "open_release_notes",
    "take_version_change",
    "check_update_feed",
    "install_native_update",
    "get_auto_update",
    "set_auto_update",
    "set_auto_update_busy",
    "show_main_window",
    "daemon_request",
    "get_daemon_status",
    "open_external_url",
    "pick_attachment_files",
    "tray_quick_action",
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(APP_COMMANDS)),
    )
    .expect("failed to run tauri-build");
}
