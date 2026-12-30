//! TruongChat: the shared desktop shell from TruongTemplate, wired up. Start with
//! `commands.rs` for the app's own work; the shared modules stay as copied from the template.

// Shared from TruongTemplate (desktop-shell/, updater/tauri/). Each app uses only some of
// their helpers, so unused ones are allowed.
#[allow(dead_code)]
mod about;
#[allow(dead_code)]
mod auto_update;
#[cfg(test)]
mod command_check;
#[allow(dead_code)]
pub mod data_home;
#[allow(dead_code)]
mod error_log;
#[allow(dead_code)]
mod main_window;
#[allow(dead_code)]
pub mod power;
#[allow(dead_code)]
mod quit;
#[allow(dead_code)]
mod settings_file;
#[allow(dead_code)]
mod tray;
#[allow(dead_code)]
mod tray_popover;
#[allow(dead_code)]
mod updater;

mod commands;
mod daemon_client;

use std::sync::Arc;
use tauri::Manager;

const APP_NAME: &str = "TruongChat";

fn setup_app(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    // The one data folder (data_home.rs). A new app has no older layout to move.
    let home = data_home::Home::for_app(APP_NAME);
    let _ = data_home::migrate(&home, &[]);
    home.ensure_dirs()?;
    data_home::prune_backups(&home);

    // Errors and crashes go to logs/errors.log; everything else only to the terminal.
    let log = error_log::ErrorLog::open(home.logs());
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        use tracing_subscriber::Layer;
        let _ = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer().with_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "truongchat_desktop_lib=info".into()),
                ),
            )
            .with(error_log::layer(Arc::clone(&log)))
            .try_init();
    }
    error_log::install_panic_hook(Arc::clone(&log));

    app.manage(settings_file::Settings::load(home.settings_file()));
    app.manage(Arc::clone(&log));
    app.manage(data_home::DataFolder(home.root.clone()));

    let daemon_bridge = daemon_client::DaemonBridge::new(home.data().join("daemon"));
    let app_state = commands::AppState::new(home.root.clone());
    app_state.attach_daemon(Arc::clone(&daemon_bridge));
    app.manage(Arc::clone(&daemon_bridge));
    app.manage(app_state);
    daemon_bridge.start_background(app.handle().clone());

    let relaunch = updater::take_post_update_marker(&home.root);

    let auto_updater = auto_update::AutoUpdater::load(&home.root);
    app.manage(Arc::clone(&auto_updater));
    auto_update::start(
        app.handle(),
        auto_updater,
        auto_update::busy_check(|app| async move {
            app.try_state::<commands::AppState>()
                .and_then(|state| state.busy_reason())
        }),
        auto_update::installer(|app| commands::install_update(app, true)),
    );

    // Quit asks first while the app is busy or installing its own update.
    app.manage(Arc::new(
        quit::QuitGuard::new(|app| {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                if let Some(bridge) = app.try_state::<Arc<daemon_client::DaemonBridge>>() {
                    bridge.leave_call().await;
                }
                app.exit(0);
            });
        })
        .busy_when(|app| async move {
            app.try_state::<commands::AppState>()
                .and_then(|state| state.busy_reason())
        })
        .busy_when(|app| async move {
            app.try_state::<commands::AppState>()
                .is_some_and(|state| state.self_updating())
                .then(|| format!("{APP_NAME} is installing its update"))
        }),
    ));
    #[cfg(target_os = "macos")]
    quit::install_mac_menu(app.handle())?;

    let window = main_window::build(
        app.handle(),
        &main_window::Spec {
            title: APP_NAME,
            size: (1080.0, 720.0),
            min_size: (820.0, 560.0),
        },
    )?;
    main_window::open_on_start(&window, relaunch);

    // The app's own tray items go here (tray::Item::new("id", "Label")).
    tray::setup(app.handle(), &[], |_app, _id| {})?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = main_window::with_standard_plugins(tauri::Builder::default(), |app, _args| {
        main_window::show(app)
    });
    let app = builder
        .setup(setup_app)
        .invoke_handler(tauri::generate_handler![
            settings_file::get_theme,
            settings_file::set_theme,
            settings_file::settings_all,
            settings_file::settings_set,
            error_log::log_error,
            error_log::recent_errors,
            quit::request_quit,
            about::about_info,
            about::open_data_folder,
            about::open_release_notes,
            about::take_version_change,
            updater::check_update_feed,
            commands::install_native_update,
            auto_update::get_auto_update,
            auto_update::set_auto_update,
            auto_update::set_auto_update_busy,
            commands::show_main_window,
            commands::daemon_request,
            commands::get_daemon_status,
            commands::open_external_url,
            commands::pick_attachment_files,
            commands::tray_quick_action,
        ])
        .build(tauri::generate_context!())
        .expect("error while building TruongChat");

    app.run(|app_handle, event| main_window::on_run_event(app_handle, &event));
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_command_is_registered_listed_and_allowed() {
        crate::command_check::check(
            include_str!("lib.rs"),
            include_str!("../build.rs"),
            &[
                include_str!("../capabilities/main.json"),
                include_str!("../capabilities/tray.json"),
            ],
        );
    }
}
