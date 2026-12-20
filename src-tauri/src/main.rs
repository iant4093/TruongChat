#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod uninstall;

fn main() {
    // The uninstaller and TruongLauncher run the app with --uninstall-cleanup; nothing else starts.
    if let Some(cleanup) = uninstall::requested() {
        uninstall::run(cleanup);
        return;
    }
    truongchat_desktop_lib::run();
}
