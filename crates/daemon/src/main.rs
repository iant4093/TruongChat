//! Standalone headless `truongchat-daemon` binary.

use truongchat_daemon::{DaemonConfig, run_daemon};

#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "truongchat_daemon=info,truongchat_ipc=info".into()),
        )
        .try_init();

    let config = DaemonConfig::from_args(std::env::args().skip(1));
    if let Err(err) = run_daemon(config).await {
        tracing::error!(error = %err, "truongchat-daemon exited with error");
        std::process::exit(1);
    }
}
