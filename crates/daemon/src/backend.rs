//! Trait boundary between the headless daemon runtime and the P2P/CRDT backend.

use std::future::Future;
use std::pin::Pin;

use truongchat_protocol::{DaemonRequest, DaemonResponse, DaemonStatus};

use crate::loopback_ws::LoopbackWsHandle;

/// Boxed future returned by [`DaemonBackend`] methods so implementations are object-safe.
pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Backend implementation powering `truongchat-daemon`.
///
/// Phase 1 ships [`crate::LocalDaemonBackend`] for immediate end-to-end UI + IPC operation.
/// Once `net-p2p` and `state-crdt` are wired together, the integrator can swap in a full
/// P2P-backed implementation without changing the IPC server, loopback WebSocket, or Tauri shell.
pub trait DaemonBackend: Send + Sync {
    /// Handles a single [`DaemonRequest`] and returns its correlated [`DaemonResponse`].
    fn handle_request(&self, request: DaemonRequest) -> BackendFuture<'_, DaemonResponse>;

    /// Returns a snapshot of the daemon's current health and identity status.
    fn status(&self) -> DaemonStatus;

    /// Returns a human-readable reason while a call, screen share, or transfer is active.
    ///
    /// Used by the daemon wake lock and forwarded to quit/auto-update guards.
    fn busy_reason(&self) -> Option<String> {
        None
    }

    /// Registers the per-launch loopback WebSocket URL and bearer token for 4K60 WebCodecs frames.
    fn set_loopback_ws(&self, _url: String, _token: String) {}

    /// Registers the full [`LoopbackWsHandle`] so backends can broadcast `TCV1` binary video frames.
    fn set_loopback_ws_handle(&self, handle: LoopbackWsHandle) {
        self.set_loopback_ws(handle.url().to_string(), handle.token().to_string());
    }

    /// Checks idle auto-lock conditions and locks the backend when the configured timeout expires.
    fn check_auto_lock(&self) -> BackendFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Performs graceful backend shutdown (flushing CRDT snapshots, leaving voice, etc.).
    fn shutdown(&self) -> BackendFuture<'_, ()> {
        Box::pin(async {})
    }
}
