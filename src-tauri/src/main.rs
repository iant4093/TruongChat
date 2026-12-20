#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod uninstall;

fn main() {
    // The uninstaller and TruongLauncher run the app with --uninstall-cleanup; nothing else starts.
    if let Some(cleanup) = uninstall::requested() {
        uninstall::run(cleanup);
        return;
    }

    // Dual-mode single binary: launch headless daemon without Tauri/WebView when --daemon is passed.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--daemon") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "truongchat_daemon=info,truongchat_ipc=info".into()),
            )
            .try_init();

        let config = truongchat_daemon::DaemonConfig::from_args(args);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build Tokio runtime for --daemon");
        if let Err(err) = rt.block_on(truongchat_daemon::run_daemon(config)) {
            tracing::error!(error = %err, "truongchat --daemon exited with error");
            std::process::exit(1);
        }
        return;
    }

    truongchat_desktop_lib::run();
}
