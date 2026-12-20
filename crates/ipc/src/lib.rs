//! Length-prefixed `postcard` framing over `interprocess` local sockets (Unix domain sockets on
//! macOS/Linux, named pipes on Windows) connecting `truongchat-daemon` and the Tauri UI shell.

pub mod client;
pub mod server;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use interprocess::local_socket::{GenericFilePath, Name, ToFsName};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use truongchat_protocol::{IpcWireMessage, MAX_IPC_FRAME_BYTES};

pub use client::IpcClient;
pub use server::IpcServer;

/// Default per-user IPC endpoint filename (scoped to the current user directory or named pipe).
pub const DEFAULT_IPC_SOCKET_NAME: &str = "truongchat-daemon.sock";

/// Filename inside the daemon data directory holding the per-launch hex IPC auth token.
pub const IPC_AUTH_TOKEN_FILENAME: &str = "ipc.token";

const IPC_AUTH_MAGIC: &[u8; 4] = b"TCA1";
const IPC_AUTH_OK: &[u8; 4] = b"TCOK";
const MAX_IPC_AUTH_TOKEN_BYTES: usize = 256;
const IPC_AUTH_TIMEOUT: Duration = Duration::from_secs(2);
static TOKEN_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Safe upper bound for Unix domain socket path length (macOS `sun_path` is 104 bytes).
#[cfg(unix)]
const MAX_UNIX_SOCKET_PATH_LEN: usize = 100;

/// Errors produced while encoding, decoding, or transporting local IPC frames.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC frame length {len} exceeds maximum {max} bytes")]
    FrameTooLarge { len: usize, max: usize },
    #[error("postcard serialization error: {0}")]
    Codec(#[from] postcard::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC endpoint error: {0}")]
    InvalidEndpoint(String),
    #[error("IPC client disconnected")]
    Disconnected,
    #[error("IPC request timed out")]
    Timeout,
    #[error("IPC authentication failed")]
    Unauthorized,
    #[error("daemon returned unexpected response variant")]
    UnexpectedResponse,
    #[error("daemon error [{code}]: {message}")]
    DaemonError { code: String, message: String },
}

/// Cross-platform local IPC endpoint (Unix domain socket path on Unix, named pipe on Windows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcEndpoint {
    pub path: String,
}

impl IpcEndpoint {
    /// Creates an endpoint from an explicit socket path or Windows named pipe string.
    pub fn from_path(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }

    /// Returns the default per-user IPC endpoint for TruongChat.
    pub fn default_for_user() -> Self {
        #[cfg(windows)]
        {
            let user = std::env::var("USERNAME")
                .unwrap_or_else(|_| "user".to_string())
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>();
            Self {
                path: format!(r"\\.\pipe\truongchat-daemon-{user}"),
            }
        }
        #[cfg(unix)]
        {
            let dir = default_unix_runtime_dir();
            Self::for_dir(&dir)
        }
    }

    /// Derives an endpoint scoped to `dir`.
    ///
    /// On Unix, if `<dir>/truongchat-daemon.sock` would exceed the OS `sun_path` limit, falls back
    /// to a short owner-scoped path under the temp directory using a stable hash of `dir`.
    pub fn for_dir(dir: &Path) -> Self {
        #[cfg(windows)]
        {
            let key = fnv1a_hex(dir.to_string_lossy().as_bytes());
            let user = std::env::var("USERNAME")
                .unwrap_or_else(|_| "user".to_string())
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect::<String>();
            Self {
                path: format!(r"\\.\pipe\truongchat-daemon-{user}-{key}"),
            }
        }
        #[cfg(unix)]
        {
            let candidate = dir.join(DEFAULT_IPC_SOCKET_NAME);
            let candidate_str = candidate.to_string_lossy();
            if candidate_str.len() <= MAX_UNIX_SOCKET_PATH_LEN {
                Self {
                    path: candidate_str.into_owned(),
                }
            } else {
                let uid = current_uid();
                let hash = fnv1a_hex(dir.to_string_lossy().as_bytes());
                let short_dir = PathBuf::from(format!("/tmp/tc-{uid}"));
                Self {
                    path: short_dir
                        .join(format!("{hash}.sock"))
                        .to_string_lossy()
                        .into_owned(),
                }
            }
        }
    }

    /// Returns the filesystem path on Unix, or `None` on Windows named pipes.
    pub fn unix_path(&self) -> Option<PathBuf> {
        #[cfg(unix)]
        {
            Some(PathBuf::from(&self.path))
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Ensures the parent directory exists with owner-only `0700` permissions on Unix.
    pub fn ensure_parent_dir(&self) -> Result<(), IpcError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = Path::new(&self.path);
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }

    /// Converts this endpoint into an `interprocess` local socket [`Name`].
    pub fn to_fs_name(&self) -> Result<Name<'_>, IpcError> {
        self.path
            .as_str()
            .to_fs_name::<GenericFilePath>()
            .map_err(|e| IpcError::InvalidEndpoint(format!("{}: {e}", self.path)))
    }
}

#[cfg(unix)]
fn default_unix_runtime_dir() -> PathBuf {
    let uid = current_uid();
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("truongchat");
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let candidate = PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("TruongChat")
                .join("run");
            let sock = candidate.join(DEFAULT_IPC_SOCKET_NAME);
            if sock.to_string_lossy().len() <= MAX_UNIX_SOCKET_PATH_LEN {
                return candidate;
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let candidate = PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("truongchat")
                .join("run");
            let sock = candidate.join(DEFAULT_IPC_SOCKET_NAME);
            if sock.to_string_lossy().len() <= MAX_UNIX_SOCKET_PATH_LEN {
                return candidate;
            }
        }
    }
    std::env::temp_dir().join(format!("truongchat-{uid}"))
}

#[cfg(unix)]
fn current_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::env::var_os("HOME")
        .and_then(|h| std::fs::metadata(h).ok())
        .map(|m| m.uid())
        .unwrap_or(0)
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Encodes an [`IpcWireMessage`] with a 4-byte little-endian length prefix.
pub fn encode_frame(msg: &IpcWireMessage) -> Result<Vec<u8>, IpcError> {
    let payload = postcard::to_allocvec(msg)?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            len: payload.len(),
            max: MAX_IPC_FRAME_BYTES,
        });
    }
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// Decodes an [`IpcWireMessage`] from a raw `postcard` payload slice.
pub fn decode_payload(payload: &[u8]) -> Result<IpcWireMessage, IpcError> {
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            len: payload.len(),
            max: MAX_IPC_FRAME_BYTES,
        });
    }
    Ok(postcard::from_bytes(payload)?)
}

/// Writes a length-prefixed [`IpcWireMessage`] frame to an async writer and flushes it.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &IpcWireMessage,
) -> Result<(), IpcError> {
    let framed = encode_frame(msg)?;
    writer.write_all(&framed).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single length-prefixed [`IpcWireMessage`] frame from an async reader.
///
/// Returns `Ok(None)` on clean EOF at a frame boundary. Rejects frames larger than
/// [`MAX_IPC_FRAME_BYTES`] immediately upon inspecting the 4-byte length prefix without
/// allocating the payload buffer.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<IpcWireMessage>, IpcError> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(IpcError::Io(err)),
    }

    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge {
            len,
            max: MAX_IPC_FRAME_BYTES,
        });
    }

    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    decode_payload(&payload).map(Some)
}

/// Returns the canonical path of the per-launch IPC auth token file inside `data_dir`.
pub fn ipc_auth_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join(IPC_AUTH_TOKEN_FILENAME)
}

/// Replaces `dest` with `tmp`, handling Windows `AlreadyExists` and transient AV `PermissionDenied`
/// errors cleanly without weakening atomicity on Unix.
pub fn replace_file_atomic(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, dest)
    }
    #[cfg(windows)]
    {
        let mut last_err = None;
        for attempt in 0..5 {
            match std::fs::rename(tmp, dest) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let _ = std::fs::remove_file(dest);
                    match std::fs::rename(tmp, dest) {
                        Ok(()) => return Ok(()),
                        Err(retry_err) => last_err = Some(retry_err),
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied && attempt < 4 => {
                    last_err = Some(err);
                    std::thread::sleep(Duration::from_millis(20 * (attempt as u64 + 1)));
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::other("failed to replace file atomically on Windows")
        }))
    }
}

/// Atomically writes `token` to `path` with owner-only `0600` permissions on Unix.
pub fn write_auth_token_atomic(path: &Path, token: &str) -> Result<(), IpcError> {
    use std::io::Write;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }

    let seq = TOKEN_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(IPC_AUTH_TOKEN_FILENAME);
    let tmp_path = path.with_file_name(format!("{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    }

    if let Err(err) = replace_file_atomic(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(IpcError::Io(err));
    }
    Ok(())
}

/// Reads a trimmed IPC auth token from `path`, returning `Ok(None)` if missing or empty.
pub fn read_auth_token(path: &Path) -> Result<Option<String>, IpcError> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(IpcError::Io(err)),
    }
}

/// Removes the IPC auth token file at `path` (best effort).
pub fn remove_auth_token(path: &Path) {
    let _ = std::fs::remove_file(path);
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(av ^ bv);
    }
    diff == 0
}

pub(crate) async fn client_auth_handshake<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut R,
    writer: &mut W,
    token: &str,
) -> Result<(), IpcError> {
    let token_bytes = token.as_bytes();
    if token_bytes.is_empty() || token_bytes.len() > MAX_IPC_AUTH_TOKEN_BYTES {
        return Err(IpcError::Unauthorized);
    }
    let mut frame = Vec::with_capacity(8 + token_bytes.len());
    frame.extend_from_slice(IPC_AUTH_MAGIC);
    frame.extend_from_slice(&(token_bytes.len() as u32).to_le_bytes());
    frame.extend_from_slice(token_bytes);

    let res = tokio::time::timeout(IPC_AUTH_TIMEOUT, async {
        writer.write_all(&frame).await?;
        writer.flush().await?;
        let mut ack = [0u8; 4];
        reader.read_exact(&mut ack).await?;
        Ok::<[u8; 4], std::io::Error>(ack)
    })
    .await;

    match res {
        Ok(Ok(ack)) if constant_time_eq(&ack, IPC_AUTH_OK) => Ok(()),
        Ok(Ok(_)) => Err(IpcError::Unauthorized),
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            Err(IpcError::Unauthorized)
        }
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::BrokenPipe => Err(IpcError::Unauthorized),
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::ConnectionReset => {
            Err(IpcError::Unauthorized)
        }
        Ok(Err(err)) => Err(IpcError::Io(err)),
        Err(_) => Err(IpcError::Unauthorized),
    }
}

pub(crate) async fn server_auth_handshake<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut R,
    writer: &mut W,
    expected_token: &str,
) -> Result<bool, IpcError> {
    let res = tokio::time::timeout(IPC_AUTH_TIMEOUT, async {
        let mut header = [0u8; 8];
        if reader.read_exact(&mut header).await.is_err() {
            return Ok::<bool, IpcError>(false);
        }
        if &header[0..4] != IPC_AUTH_MAGIC {
            return Ok(false);
        }
        let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if len == 0 || len > MAX_IPC_AUTH_TOKEN_BYTES {
            return Ok(false);
        }
        let mut got = vec![0u8; len];
        if reader.read_exact(&mut got).await.is_err() {
            return Ok(false);
        }
        if !constant_time_eq(&got, expected_token.as_bytes()) {
            return Ok(false);
        }
        writer.write_all(IPC_AUTH_OK).await?;
        writer.flush().await?;
        Ok(true)
    })
    .await;

    match res {
        Ok(Ok(valid)) => Ok(valid),
        Ok(Err(err)) => Err(err),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use truongchat_protocol::{DaemonRequest, IpcRequestFrame};

    #[test]
    fn length_prefixed_frame_round_trips() {
        let msg = IpcWireMessage::Request(IpcRequestFrame {
            request_id: 42,
            request: DaemonRequest::Ping,
        });
        let framed = encode_frame(&msg).unwrap();
        let len = u32::from_le_bytes(framed[0..4].try_into().unwrap()) as usize;
        assert_eq!(len, framed.len() - 4);
        assert_eq!(decode_payload(&framed[4..]).unwrap(), msg);
    }

    #[test]
    fn decode_rejects_oversized_payload() {
        let oversized = vec![0u8; MAX_IPC_FRAME_BYTES + 1];
        let err = decode_payload(&oversized).unwrap_err();
        assert!(matches!(
            err,
            IpcError::FrameTooLarge { len, max }
            if len == MAX_IPC_FRAME_BYTES + 1 && max == MAX_IPC_FRAME_BYTES
        ));
    }

    #[tokio::test]
    async fn read_frame_rejects_oversized_header_without_allocating() {
        let bad_len = (MAX_IPC_FRAME_BYTES as u32 + 1024).to_le_bytes();
        let mut cursor = Cursor::new(bad_len.to_vec());
        let err = read_frame(&mut cursor).await.unwrap_err();
        assert!(matches!(
            err,
            IpcError::FrameTooLarge { len, max }
            if len == MAX_IPC_FRAME_BYTES + 1024 && max == MAX_IPC_FRAME_BYTES
        ));
    }

    #[tokio::test]
    async fn async_frame_round_trip_and_clean_eof() {
        let msg = IpcWireMessage::Request(IpcRequestFrame {
            request_id: 99,
            request: DaemonRequest::GetStatus,
        });
        let mut buf = Vec::new();
        write_frame(&mut buf, &msg).await.unwrap();
        let mut cursor = Cursor::new(buf);
        assert_eq!(read_frame(&mut cursor).await.unwrap(), Some(msg));
        assert_eq!(read_frame(&mut cursor).await.unwrap(), None);
    }
}
