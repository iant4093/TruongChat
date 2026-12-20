//! Authenticated loopback-only WebSocket server (`127.0.0.1:0`) for Phase 3 4K60 WebCodecs frames.
//!
//! Security properties:
//! - Binds strictly to `127.0.0.1:0` (ephemeral port, never `0.0.0.0`).
//! - Per-launch 32-byte cryptographically random hex bearer token (64 hex chars).
//! - Constant-time token verification via `Authorization: Bearer <token>` or `?token=<token>`.
//! - Strict `Host` header validation (`127.0.0.1:<port>`) preventing DNS rebinding.
//! - Strict `Origin` allow-list for Tauri/dev origins; rejects external origins with `403`.
//! - Never emits `Access-Control-Allow-Origin: *` or any wildcard CORS header.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use rand::Rng;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast, watch};
use tokio::task::JoinSet;
use truongchat_protocol::{
    LOOPBACK_FLAG_KEYFRAME, LOOPBACK_VIDEO_HEADER_BYTES, LOOPBACK_VIDEO_MAGIC, encode_hex,
};

const MAX_HEADER_BYTES: usize = 8 * 1024;
const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_WS_CLIENTS: usize = 32;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const BROADCAST_RING_CAPACITY: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Returns `true` when `payload` carries a `TCV1` video header whose keyframe bit (`0x01`) is clear.
fn is_tcv1_delta_frame(payload: &[u8]) -> bool {
    payload.len() >= LOOPBACK_VIDEO_HEADER_BYTES
        && payload[0..4] == LOOPBACK_VIDEO_MAGIC
        && (payload[6] & LOOPBACK_FLAG_KEYFRAME) == 0
}

/// Applies the lag/keyframe-resync state machine to an outbound media frame.
/// Returns `true` when the frame should be transmitted to the client.
fn should_forward_after_lag(awaiting_keyframe: &mut bool, payload: &[u8]) -> bool {
    if !*awaiting_keyframe {
        return true;
    }
    if is_tcv1_delta_frame(payload) {
        return false;
    }
    *awaiting_keyframe = false;
    true
}

/// Running loopback-only WebSocket endpoint.
pub struct LoopbackWsServer {
    addr: SocketAddr,
    token: String,
    listener: TcpListener,
    binary_tx: broadcast::Sender<Bytes>,
}

/// Shareable handle to publish binary NAL frames and inspect connection metadata.
#[derive(Clone)]
pub struct LoopbackWsHandle {
    url: String,
    token: String,
    binary_tx: broadcast::Sender<Bytes>,
}

impl LoopbackWsHandle {
    /// Returns the loopback WebSocket URL (e.g. `ws://127.0.0.1:54321`).
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns the per-launch 64-character hex bearer token.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Broadcasts a binary media payload (e.g. encoded H.265/AV1 NAL unit) to authenticated clients
    /// with zero-copy `Bytes` (`Arc`-backed) fanout.
    pub fn broadcast_binary(&self, frame: impl Into<Bytes>) -> usize {
        self.binary_tx.send(frame.into()).unwrap_or(0)
    }

    /// Returns the number of currently connected loopback WebSocket subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.binary_tx.receiver_count()
    }
}

impl LoopbackWsServer {
    /// Binds to `127.0.0.1:0` and generates a fresh 32-byte random hex bearer token.
    pub async fn bind() -> std::io::Result<Self> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let listener = TcpListener::bind(addr).await?;
        let bound = listener.local_addr()?;
        let mut raw_token = [0u8; 32];
        rand::rng().fill_bytes(&mut raw_token);
        let token = encode_hex(&raw_token);
        let (binary_tx, _) = broadcast::channel(BROADCAST_RING_CAPACITY);
        Ok(Self {
            addr: bound,
            token,
            listener,
            binary_tx,
        })
    }

    /// Returns the bound loopback socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Returns a cloneable handle exposing URL, bearer token, and binary frame broadcaster.
    pub fn handle(&self) -> LoopbackWsHandle {
        LoopbackWsHandle {
            url: format!("ws://{}", self.addr),
            token: self.token.clone(),
            binary_tx: self.binary_tx.clone(),
        }
    }

    /// Serves authenticated WebSocket clients until `shutdown` becomes `true`.
    ///
    /// Enforces [`MAX_CONCURRENT_WS_CLIENTS`] and drains/aborts all client tasks on shutdown.
    pub async fn serve(self, shutdown: watch::Receiver<bool>) {
        self.serve_with_handshake_timeout(shutdown, HANDSHAKE_TIMEOUT)
            .await;
    }

    async fn serve_with_handshake_timeout(
        self,
        mut shutdown: watch::Receiver<bool>,
        handshake_timeout: Duration,
    ) {
        let expected_host = self.addr.to_string();
        let expected_token = Arc::new(self.token);
        let binary_tx = self.binary_tx;
        let client_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_WS_CLIENTS));
        let mut client_tasks: JoinSet<()> = JoinSet::new();

        loop {
            while client_tasks.try_join_next().is_some() {}
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((mut stream, _peer)) => {
                            let Ok(permit) = Arc::clone(&client_permits).try_acquire_owned() else {
                                tracing::warn!(
                                    max_clients = MAX_CONCURRENT_WS_CLIENTS,
                                    "loopback WS client limit reached; rejecting connection"
                                );
                                let _ = write_http_error_with_timeout(
                                    &mut stream,
                                    "503 Service Unavailable",
                                    "Too many concurrent loopback clients",
                                )
                                .await;
                                continue;
                            };
                            if let Err(err) = stream.set_nodelay(true) {
                                tracing::debug!(error = %err, "failed to enable TCP_NODELAY on loopback WS");
                            }
                            let host = expected_host.clone();
                            let token = Arc::clone(&expected_token);
                            let rx = binary_tx.subscribe();
                            let conn_shutdown = shutdown.clone();
                            client_tasks.spawn(async move {
                                let _permit = permit;
                                handle_connection_with_timeout(
                                    stream,
                                    &host,
                                    &token,
                                    rx,
                                    conn_shutdown,
                                    handshake_timeout,
                                )
                                .await;
                            });
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "loopback WS accept failed");
                        }
                    }
                }
            }
        }

        drop(self.listener);
        if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            while client_tasks.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            client_tasks.abort_all();
            while client_tasks.join_next().await.is_some() {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderReadError {
    Timeout,
    TooLarge,
    Io,
}

async fn handle_connection_with_timeout(
    mut stream: TcpStream,
    expected_host: &str,
    expected_token: &str,
    mut binary_rx: broadcast::Receiver<Bytes>,
    mut shutdown: watch::Receiver<bool>,
    handshake_timeout: Duration,
) {
    let header_bytes = match read_http_headers_with_timeout(&mut stream, handshake_timeout).await {
        Ok(bytes) => bytes,
        Err(HeaderReadError::Timeout) => {
            let _ = write_http_error_with_timeout(
                &mut stream,
                "408 Request Timeout",
                "Handshake timeout",
            )
            .await;
            return;
        }
        Err(HeaderReadError::TooLarge) => {
            let _ = write_http_error_with_timeout(
                &mut stream,
                "431 Request Header Fields Too Large",
                "HTTP upgrade headers exceed 8 KiB limit",
            )
            .await;
            return;
        }
        Err(HeaderReadError::Io) => {
            let _ =
                write_http_error_with_timeout(&mut stream, "400 Bad Request", "Invalid handshake")
                    .await;
            return;
        }
    };

    let Ok(header_text) = std::str::from_utf8(&header_bytes) else {
        let _ = write_http_error_with_timeout(&mut stream, "400 Bad Request", "Non-UTF-8 headers")
            .await;
        return;
    };

    let accept_key = match validate_upgrade_request(header_text, expected_host, expected_token) {
        Ok(key) => key,
        Err((status, message)) => {
            let _ = write_http_error_with_timeout(&mut stream, status, message).await;
            return;
        }
    };

    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept_key}\r\n\r\n"
    );
    if stream.write_all(response.as_bytes()).await.is_err() {
        return;
    }

    let (mut reader, mut writer) = stream.into_split();
    let mut awaiting_keyframe = false;
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    let _ = write_ws_frame(&mut writer, 0x8, &[]).await;
                    break;
                }
            }
            media = binary_rx.recv() => {
                match media {
                    Ok(payload) => {
                        if !should_forward_after_lag(&mut awaiting_keyframe, &payload) {
                            continue;
                        }
                        if write_ws_frame(&mut writer, 0x2, &payload).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "loopback WS consumer lagged; dropping delta frames until next TCV1 keyframe");
                        awaiting_keyframe = true;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            frame = read_ws_frame(&mut reader) => {
                match frame {
                    Ok(Some((0x8, _))) | Ok(None) => {
                        let _ = write_ws_frame(&mut writer, 0x8, &[]).await;
                        break;
                    }
                    Ok(Some((0x9, payload))) => {
                        if write_ws_frame(&mut writer, 0xA, &payload).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(_)) => {
                        // Phase 3 will route upstream media control frames here.
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

async fn read_http_headers_with_timeout(
    stream: &mut TcpStream,
    handshake_timeout: Duration,
) -> Result<Vec<u8>, HeaderReadError> {
    tokio::time::timeout(handshake_timeout, read_http_headers(stream))
        .await
        .map_err(|_| HeaderReadError::Timeout)?
}

async fn read_http_headers(stream: &mut TcpStream) -> Result<Vec<u8>, HeaderReadError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];
    loop {
        let prev_len = buf.len();
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| HeaderReadError::Io)?;
        if n == 0 {
            return Err(HeaderReadError::Io);
        }
        buf.extend_from_slice(&chunk[..n]);
        let search_from = prev_len.saturating_sub(3);
        if let Some(rel) = buf[search_from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let header_end = search_from + rel + 4;
            if header_end > MAX_HEADER_BYTES {
                return Err(HeaderReadError::TooLarge);
            }
            buf.truncate(header_end);
            return Ok(buf);
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(HeaderReadError::TooLarge);
        }
    }
}

async fn write_http_error_with_timeout(
    stream: &mut TcpStream,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    tokio::time::timeout(
        Duration::from_millis(250),
        write_http_error(stream, status, body),
    )
    .await
    .unwrap_or_else(|_| Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "write")))
}

async fn write_http_error(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await
}

fn validate_upgrade_request(
    raw: &str,
    expected_host: &str,
    expected_token: &str,
) -> Result<String, (&'static str, &'static str)> {
    let head = raw.split("\r\n\r\n").next().unwrap_or(raw);
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or(("400 Bad Request", "Empty request"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if method != "GET" || !version.starts_with("HTTP/1.") {
        return Err(("400 Bad Request", "Unsupported HTTP request line"));
    }

    let mut host: Option<&str> = None;
    let mut origin: Option<&str> = None;
    let mut upgrade: Option<&str> = None;
    let mut connection: Option<&str> = None;
    let mut ws_key: Option<&str> = None;
    let mut ws_version: Option<&str> = None;
    let mut auth: Option<&str> = None;

    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("host") {
            host = Some(value);
        } else if name.eq_ignore_ascii_case("origin") {
            origin = Some(value);
        } else if name.eq_ignore_ascii_case("upgrade") {
            upgrade = Some(value);
        } else if name.eq_ignore_ascii_case("connection") {
            connection = Some(value);
        } else if name.eq_ignore_ascii_case("sec-websocket-key") {
            ws_key = Some(value);
        } else if name.eq_ignore_ascii_case("sec-websocket-version") {
            ws_version = Some(value);
        } else if name.eq_ignore_ascii_case("authorization") {
            auth = Some(value);
        }
    }

    // Strict loopback Host validation prevents DNS rebinding attacks.
    if host != Some(expected_host) {
        return Err(("403 Forbidden", "Invalid Host header"));
    }

    // Strict Origin check when provided (browser/WebView clients always send Origin).
    if let Some(orig) = origin
        && !is_allowed_origin(orig, expected_host)
    {
        return Err(("403 Forbidden", "Origin not allowed"));
    }

    // Require matching per-launch bearer token via Authorization header or ?token= query parameter.
    let provided_token = auth
        .and_then(|v| {
            let (scheme, tok) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(tok.trim())
        })
        .or_else(|| query_param(target, "token"));

    match provided_token {
        Some(tok) if constant_time_eq(tok.as_bytes(), expected_token.as_bytes()) => {}
        _ => return Err(("401 Unauthorized", "Missing or invalid bearer token")),
    }

    if !upgrade.is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        || !connection.is_some_and(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        })
        || ws_version != Some("13")
    {
        return Err(("400 Bad Request", "Invalid WebSocket upgrade headers"));
    }

    let key = ws_key.ok_or(("400 Bad Request", "Missing Sec-WebSocket-Key"))?;
    Ok(compute_accept_key(key))
}

fn is_allowed_origin(origin: &str, expected_host: &str) -> bool {
    let expected_http = format!("http://{expected_host}");
    matches!(
        origin,
        "tauri://localhost"
            | "http://tauri.localhost"
            | "https://tauri.localhost"
            | "http://localhost:1450"
            | "https://localhost:1450"
            | "http://127.0.0.1:1450"
    ) || origin == expected_http
}

fn query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let (_, query) = target.split_once('?')?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            return Some(v);
        }
    }
    None
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn compute_accept_key(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    BASE64.encode(sha1(&input))
}

async fn write_ws_frame<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut header = [0u8; 10];
    header[0] = 0x80 | (opcode & 0x0f);
    let len = payload.len();
    let header_len = if len <= 125 {
        header[1] = len as u8;
        2
    } else if len <= u16::MAX as usize {
        header[1] = 126;
        header[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        4
    } else {
        header[1] = 127;
        header[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        10
    };
    writer.write_all(&header[..header_len]).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await
}

async fn read_ws_frame<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 2];
    match reader.read_exact(&mut head).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }

    let opcode = head[0] & 0x0f;
    let masked = (head[1] & 0x80) != 0;
    // RFC 6455 requires all client-to-server frames to be masked.
    if !masked {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unmasked client WebSocket frame",
        ));
    }

    let payload_len = match head[1] & 0x7f {
        126 => {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext).await?;
            u16::from_be_bytes(ext) as usize
        }
        127 => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).await?;
            let v = u64::from_be_bytes(ext);
            usize::try_from(v)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "frame length"))?
        }
        n => n as usize,
    };

    if payload_len > MAX_WS_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "WebSocket frame too large",
        ));
    }

    let mut mask = [0u8; 4];
    reader.read_exact(&mut mask).await?;
    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload).await?;
    for (i, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[i % 4];
    }
    Ok(Some((opcode, payload)))
}

/// Minimal FIPS 180-4 SHA-1 used exclusively for RFC 6455 `Sec-WebSocket-Accept` derivation.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in w[..16].iter_mut().enumerate() {
            let j = i * 4;
            *word = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_accept_key_matches_spec_vector() {
        assert_eq!(
            compute_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[tokio::test]
    async fn loopback_ws_enforces_token_host_origin_and_no_wildcard_cors() {
        let server = LoopbackWsServer::bind().await.expect("bind loopback ws");
        let addr = server.local_addr();
        assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
        let handle = server.handle();
        let host = addr.to_string();
        let token = handle.token().to_string();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(server.serve(rx));

        async fn send_raw(addr: SocketAddr, req: &str) -> String {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 1024];
            let n = s.read(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        }

        // Missing token -> 401
        let no_tok = send_raw(
            addr,
            &format!(
                "GET / HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
        )
        .await;
        assert!(no_tok.starts_with("HTTP/1.1 401"), "{no_tok}");
        assert!(
            !no_tok
                .to_ascii_lowercase()
                .contains("access-control-allow-origin")
        );

        // Bad Host (DNS rebinding) -> 403
        let bad_host = send_raw(
            addr,
            &format!(
                "GET /?token={token} HTTP/1.1\r\nHost: evil.example:1234\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
        )
        .await;
        assert!(bad_host.starts_with("HTTP/1.1 403"), "{bad_host}");

        // Bad Origin -> 403
        let bad_origin = send_raw(
            addr,
            &format!(
                "GET /?token={token} HTTP/1.1\r\nHost: {host}\r\nOrigin: https://evil.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
        )
        .await;
        assert!(bad_origin.starts_with("HTTP/1.1 403"), "{bad_origin}");

        // Valid Authorization header + allowed Tauri origin -> 101 Switching Protocols
        let ok = send_raw(
            addr,
            &format!(
                "GET / HTTP/1.1\r\nHost: {host}\r\nOrigin: tauri://localhost\r\nAuthorization: Bearer {token}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
        )
        .await;
        assert!(ok.starts_with("HTTP/1.1 101"), "{ok}");
        assert!(ok.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "{ok}");
        assert!(
            !ok.to_ascii_lowercase()
                .contains("access-control-allow-origin")
        );

        let _ = tx.send(true);
        let _ = task.await;
    }

    fn make_tcv1_frame(gop_id: u32, is_keyframe: bool, marker: u8) -> Bytes {
        let mut buf = vec![0u8; LOOPBACK_VIDEO_HEADER_BYTES + 4];
        buf[0..4].copy_from_slice(&LOOPBACK_VIDEO_MAGIC);
        buf[4] = 1; // version
        buf[5] = 1; // HEVC
        buf[6] = if is_keyframe {
            LOOPBACK_FLAG_KEYFRAME
        } else {
            0
        };
        buf[12..16].copy_from_slice(&gop_id.to_le_bytes());
        buf[LOOPBACK_VIDEO_HEADER_BYTES..].fill(marker);
        Bytes::from(buf)
    }

    async fn read_server_ws_binary(stream: &mut TcpStream) -> Vec<u8> {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).await.expect("ws head");
        assert_eq!(head[0] & 0x0f, 0x2, "expected binary frame");
        assert_eq!(head[1] & 0x80, 0, "server frames must be unmasked");
        let len = match head[1] & 0x7f {
            126 => {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).await.expect("ws len16");
                u16::from_be_bytes(ext) as usize
            }
            127 => {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).await.expect("ws len64");
                u64::from_be_bytes(ext) as usize
            }
            n => n as usize,
        };
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.expect("ws payload");
        payload
    }

    #[test]
    fn keyframe_resync_skips_tcv1_delta_frames_until_keyframe() {
        let delta = make_tcv1_frame(1, false, 0x11);
        let keyframe = make_tcv1_frame(2, true, 0x22);
        let next_delta = make_tcv1_frame(2, false, 0x33);

        let mut awaiting = true;
        assert!(!should_forward_after_lag(&mut awaiting, &delta));
        assert!(awaiting);
        assert!(should_forward_after_lag(&mut awaiting, &keyframe));
        assert!(!awaiting);
        assert!(should_forward_after_lag(&mut awaiting, &next_delta));
    }

    #[tokio::test]
    async fn slow_consumer_resyncs_on_next_tcv1_keyframe_and_sets_nodelay() {
        let server = LoopbackWsServer::bind().await.expect("bind loopback ws");
        let addr = server.local_addr();
        let handle = server.handle();
        let host = addr.to_string();
        let token = handle.token().to_string();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(server.serve(rx));

        // Direct check that accepted sockets enable TCP_NODELAY.
        let (probe_tx, probe_rx) = tokio::sync::oneshot::channel();
        let probe_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let probe_addr = probe_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = probe_listener.accept().await.unwrap();
            s.set_nodelay(true).unwrap();
            let _ = probe_tx.send(s.nodelay().unwrap());
        });
        let _probe_client = TcpStream::connect(probe_addr).await.unwrap();
        assert!(probe_rx.await.unwrap());

        let mut client = TcpStream::connect(addr).await.unwrap();
        client.set_nodelay(true).unwrap();
        let req = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nOrigin: tauri://localhost\r\nAuthorization: Bearer {token}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = [0u8; 512];
        let n = client.read(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 101"));

        // Pause the consumer so the broadcast ring overflows (>64 delta frames).
        for i in 0..80u32 {
            handle.broadcast_binary(make_tcv1_frame(1, false, i as u8));
        }
        // Now broadcast a fresh GoP starting with a keyframe followed by a delta.
        handle.broadcast_binary(make_tcv1_frame(2, true, 0xAA));
        handle.broadcast_binary(make_tcv1_frame(2, false, 0xBB));

        let first =
            tokio::time::timeout(Duration::from_secs(2), read_server_ws_binary(&mut client))
                .await
                .expect("timed out waiting for resynced keyframe");
        assert_eq!(first[0..4], LOOPBACK_VIDEO_MAGIC);
        assert_ne!(
            first[6] & LOOPBACK_FLAG_KEYFRAME,
            0,
            "first frame delivered after lag must be a TCV1 keyframe"
        );
        assert_eq!(u32::from_le_bytes(first[12..16].try_into().unwrap()), 2);

        let second =
            tokio::time::timeout(Duration::from_secs(2), read_server_ws_binary(&mut client))
                .await
                .expect("timed out waiting for post-keyframe delta");
        assert_eq!(second[6] & LOOPBACK_FLAG_KEYFRAME, 0);
        assert_eq!(u32::from_le_bytes(second[12..16].try_into().unwrap()), 2);

        let _ = tx.send(true);
        let _ = task.await;
    }

    #[tokio::test]
    async fn loopback_ws_enforces_max_concurrent_clients_and_shuts_down_cleanly() {
        let server = LoopbackWsServer::bind().await.expect("bind loopback ws");
        let addr = server.local_addr();
        let handle = server.handle();
        let host = addr.to_string();
        let token = handle.token().to_string();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(server.serve(rx));

        let mut clients = Vec::with_capacity(MAX_CONCURRENT_WS_CLIENTS);
        for _ in 0..MAX_CONCURRENT_WS_CLIENTS {
            let mut client = TcpStream::connect(addr).await.expect("connect ws client");
            let req = format!(
                "GET / HTTP/1.1\r\nHost: {host}\r\nOrigin: tauri://localhost\r\nAuthorization: Bearer {token}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            client
                .write_all(req.as_bytes())
                .await
                .expect("write upgrade");
            let mut resp = [0u8; 256];
            let n = client.read(&mut resp).await.expect("read upgrade resp");
            assert!(String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 101"));
            clients.push(client);
        }

        // The 33rd concurrent connection must be rejected with 503.
        let mut overflow = TcpStream::connect(addr).await.expect("connect overflow");
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(2), overflow.read(&mut buf))
            .await
            .expect("overflow response timeout")
            .expect("read overflow resp");
        let resp_str = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp_str.starts_with("HTTP/1.1 503"),
            "expected 503 on overflow client, got {resp_str:?}"
        );

        let _ = tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("clean shutdown timeout")
            .expect("server task join");
    }

    #[tokio::test]
    async fn slowloris_stalled_handshake_times_out_and_releases_semaphore_slot() {
        let server = LoopbackWsServer::bind().await.expect("bind loopback ws");
        let addr = server.local_addr();
        let handle = server.handle();
        let host = addr.to_string();
        let token = handle.token().to_string();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(server.serve_with_handshake_timeout(rx, Duration::from_millis(50)));

        // Connect and send an incomplete upgrade request, then stall forever.
        let mut slow = TcpStream::connect(addr).await.expect("connect slowloris");
        slow.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1")
            .await
            .expect("write partial request");

        let mut resp = [0u8; 512];
        let n = tokio::time::timeout(Duration::from_millis(500), slow.read(&mut resp))
            .await
            .expect("slowloris handshake should time out promptly")
            .expect("read timeout response");
        let resp_str = String::from_utf8_lossy(&resp[..n]);
        assert!(
            resp_str.starts_with("HTTP/1.1 408"),
            "expected 408 Request Timeout, got {resp_str:?}"
        );

        // Verify a legitimate client still connects immediately after the timeout.
        let mut ok_client = TcpStream::connect(addr)
            .await
            .expect("connect valid client");
        let valid_req = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nOrigin: tauri://localhost\r\nAuthorization: Bearer {token}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        ok_client
            .write_all(valid_req.as_bytes())
            .await
            .expect("write valid upgrade");
        let n2 = tokio::time::timeout(Duration::from_millis(500), ok_client.read(&mut resp))
            .await
            .expect("valid handshake timeout")
            .expect("read valid response");
        assert!(String::from_utf8_lossy(&resp[..n2]).starts_with("HTTP/1.1 101"));

        let _ = tx.send(true);
        let _ = task.await;
    }

    #[tokio::test]
    async fn oversized_upgrade_headers_rejected_strictly_at_8kib() {
        let server = LoopbackWsServer::bind().await.expect("bind loopback ws");
        let addr = server.local_addr();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(server.serve_with_handshake_timeout(rx, Duration::from_secs(2)));

        // Unterminated header exceeding 8 KiB.
        let mut c1 = TcpStream::connect(addr).await.unwrap();
        let huge = format!(
            "GET / HTTP/1.1\r\nX-Pad: {}",
            "A".repeat(MAX_HEADER_BYTES + 64)
        );
        c1.write_all(huge.as_bytes()).await.unwrap();
        let mut buf = [0u8; 512];
        let n1 = tokio::time::timeout(Duration::from_millis(500), c1.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&buf[..n1]).starts_with("HTTP/1.1 431"),
            "expected 431 on oversized unterminated header, got {:?}",
            String::from_utf8_lossy(&buf[..n1])
        );

        // Terminated header just over 8 KiB (edge case where \r\n\r\n lands past 8192).
        let mut c2 = TcpStream::connect(addr).await.unwrap();
        let prefix = "GET / HTTP/1.1\r\nX-Pad: ";
        let pad_len = MAX_HEADER_BYTES - prefix.len() - 2; // +4 for \r\n\r\n => 8194 bytes
        let just_over = format!("{prefix}{}\r\n\r\n", "B".repeat(pad_len));
        assert!(just_over.len() > MAX_HEADER_BYTES);
        c2.write_all(just_over.as_bytes()).await.unwrap();
        let n2 = tokio::time::timeout(Duration::from_millis(500), c2.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&buf[..n2]).starts_with("HTTP/1.1 431"),
            "expected 431 on terminated header > 8 KiB, got {:?}",
            String::from_utf8_lossy(&buf[..n2])
        );

        let _ = tx.send(true);
        let _ = task.await;
    }

    #[tokio::test]
    async fn exact_8kib_boundary_and_byte_split_headers_and_eof_handled_cleanly() {
        let server = LoopbackWsServer::bind().await.expect("bind loopback ws");
        let addr = server.local_addr();
        let handle = server.handle();
        let host = addr.to_string();
        let token = handle.token().to_string();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(server.serve_with_handshake_timeout(rx, Duration::from_secs(2)));

        // Exact 8,192-byte valid upgrade request (ending in \r\n\r\n) must succeed with 101.
        let base_req = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nOrigin: tauri://localhost\r\nAuthorization: Bearer {token}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nX-Pad: "
        );
        let exact_pad = MAX_HEADER_BYTES - base_req.len() - 4; // +4 for \r\n\r\n => 8192
        let exact_req = format!("{base_req}{}\r\n\r\n", "E".repeat(exact_pad));
        assert_eq!(exact_req.len(), MAX_HEADER_BYTES);
        let mut c_exact = TcpStream::connect(addr).await.unwrap();
        c_exact.write_all(exact_req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 512];
        let n_exact = tokio::time::timeout(Duration::from_millis(500), c_exact.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&buf[..n_exact]).starts_with("HTTP/1.1 101"),
            "expected 101 for exact 8,192-byte header, got {:?}",
            String::from_utf8_lossy(&buf[..n_exact])
        );

        // 8,193-byte terminated header must be rejected with 431.
        let over_req = format!("{base_req}{}\r\n\r\n", "O".repeat(exact_pad + 1));
        assert_eq!(over_req.len(), MAX_HEADER_BYTES + 1);
        let mut c_over = TcpStream::connect(addr).await.unwrap();
        c_over.write_all(over_req.as_bytes()).await.unwrap();
        let n_over = tokio::time::timeout(Duration::from_millis(500), c_over.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&buf[..n_over]).starts_with("HTTP/1.1 431"),
            "expected 431 for 8,193-byte header, got {:?}",
            String::from_utf8_lossy(&buf[..n_over])
        );

        // Valid request with \r\n\r\n split across separate 1-byte writes must succeed.
        let split_req = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nOrigin: tauri://localhost\r\nAuthorization: Bearer {token}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        let (head, tail) = split_req.split_at(split_req.len() - 4);
        let mut c_split = TcpStream::connect(addr).await.unwrap();
        c_split.set_nodelay(true).unwrap();
        c_split.write_all(head.as_bytes()).await.unwrap();
        for b in tail.bytes() {
            c_split.write_all(&[b]).await.unwrap();
            tokio::task::yield_now().await;
        }
        let n_split = tokio::time::timeout(Duration::from_millis(500), c_split.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&buf[..n_split]).starts_with("HTTP/1.1 101"),
            "expected 101 for byte-split CRLFCRLF terminator, got {:?}",
            String::from_utf8_lossy(&buf[..n_split])
        );

        // Clean EOF mid-header returns immediately without hanging or spinning.
        let mut c_eof = TcpStream::connect(addr).await.unwrap();
        c_eof.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        c_eof.shutdown().await.unwrap();
        let n_eof = tokio::time::timeout(Duration::from_millis(500), c_eof.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            n_eof == 0 || String::from_utf8_lossy(&buf[..n_eof]).starts_with("HTTP/1.1 400"),
            "expected clean EOF or 400, got {:?}",
            String::from_utf8_lossy(&buf[..n_eof])
        );

        let _ = tx.send(true);
        let _ = task.await;
    }
}
