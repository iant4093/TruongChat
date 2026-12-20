//! Headless background P2P daemon for TruongChat.
//!
//! Hosts the `iroh` mesh endpoint, Loro CRDT store, SQLite FTS5 index, voice/media engine,
//! and local `interprocess` IPC server (implemented across Phases 2–4).

use truongchat_protocol::PROTOCOL_VERSION;

#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "truongchat_daemon=info".into()),
        )
        .try_init();

    tracing::info!(
        protocol_version = PROTOCOL_VERSION,
        max_group_members = truongchat_state_crdt::max_group_members(),
        net_protocol = truongchat_net_p2p::supported_protocol_version(),
        ipc_socket = truongchat_ipc::DEFAULT_IPC_SOCKET_NAME,
        "truongchat-daemon stub initialized"
    );
}
