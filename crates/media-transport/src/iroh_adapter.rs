//! `iroh 1.7.0` / `noq 1.7.0` adapter implementing [`MediaTransport`] over `/truongchat/media/1`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Semaphore, mpsc};
use truongchat_protocol::{
    EncodedVideoFrame, PeerId, RelayTelemetry, RelayTreeSnapshot, StreamQualityRung,
    StreamStatsSnapshot, VideoCodec, VoiceDatagramPacket,
};

use crate::security::{
    MEDIA_SSAUDIO_MAGIC, MEDIA_VIDEO_MAGIC, MEDIA_VOICE_MAGIC, MediaEpochCipher, PeerAccessControl,
};
use crate::transport::{
    DEFAULT_GOP_TTL, GopStreamHeader, MEDIA_ALPN, MediaControlMessage, MediaStreamKind,
    MediaTransport, MediaTransportError, RESET_CODE_GOP_TTL_EXPIRED, RESET_CODE_TRACK_SUPERSEDED,
    RESET_CODE_UNAUTHORIZED, ScreenShareAudioFrame, TransportFuture, priority,
};

/// Maximum number of concurrent incoming unidirectional streams processed per peer connection.
/// Prevents stalled receivers or GoP floods from spawning unbounded Tokio tasks.
const MAX_CONCURRENT_UNI_STREAMS_PER_PEER: usize = 64;

/// Hard maximum wire size of an inbound or outbound voice QUIC datagram (2 KiB).
pub const MAX_VOICE_DATAGRAM_BYTES: usize = 2048;

/// Hard maximum wire size of an inbound or outbound encoded video GoP frame payload (4 MiB).
pub const MAX_VIDEO_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Hard maximum wire size of an inbound media control message (64 KiB).
pub const MAX_CONTROL_MESSAGE_BYTES: usize = 64 * 1024;

/// Hard maximum wire size of an inbound screen-share stereo audio frame (16 KiB).
pub const MAX_SSAUDIO_FRAME_BYTES: usize = 16 * 1024;

/// Hard maximum wire size of an inbound GoP stream header (4 KiB).
pub const MAX_GOP_HEADER_BYTES: usize = 4 * 1024;

/// Configuration for [`IrohMediaTransport`].
#[derive(Debug, Clone)]
pub struct IrohMediaConfig {
    /// Whether to enable n0 relay/DNS discovery (set `false` for offline LAN/loopback tests).
    pub use_relays: bool,
    /// Per-GoP strict delivery TTL before issuing QUIC `RESET_STREAM` (`0x10`).
    pub gop_ttl: Duration,
}

impl Default for IrohMediaConfig {
    fn default() -> Self {
        Self {
            use_relays: true,
            gop_ttl: DEFAULT_GOP_TTL,
        }
    }
}

/// Event emitted on the receiving side of an [`IrohMediaTransport`] node.
#[derive(Debug, Clone)]
pub enum ReceivedMediaEvent {
    VoiceDatagram {
        from: PeerId,
        packet: VoiceDatagramPacket,
    },
    ControlMessage {
        from: PeerId,
        message: MediaControlMessage,
    },
    ScreenShareAudio {
        from: PeerId,
        frame: ScreenShareAudioFrame,
    },
    VideoGopHeader {
        from: PeerId,
        header: GopStreamHeader,
    },
    VideoFrame {
        from: PeerId,
        frame: EncodedVideoFrame,
    },
    VideoGopReset {
        from: PeerId,
        gop_id: u32,
        error_code: u64,
    },
}

struct ActiveGopStream {
    gop_id: u32,
    conn_stable_id: usize,
    opened_at: Instant,
    ttl: Duration,
    stream: SendStream,
}

type GopKey = (PeerId, u8);

fn rung_key(rung: StreamQualityRung) -> u8 {
    match rung {
        StreamQualityRung::Primary4k60 => 0,
        StreamQualityRung::Fallback1080p60 => 1,
    }
}

/// Converts a protocol [`PeerId`] into an `iroh` [`EndpointId`].
pub fn peer_id_to_endpoint_id(peer_id: &PeerId) -> Result<EndpointId, MediaTransportError> {
    let bytes = peer_id
        .to_bytes()
        .map_err(|e| MediaTransportError::Codec(e.to_string()))?;
    EndpointId::from_bytes(&bytes).map_err(|e| MediaTransportError::Codec(e.to_string()))
}

/// Converts an `iroh` [`EndpointId`] into a protocol [`PeerId`].
#[must_use]
pub fn endpoint_id_to_peer_id(endpoint_id: &EndpointId) -> PeerId {
    PeerId::from_bytes(*endpoint_id.as_bytes())
}

/// Sends a Priority 0 [`VoiceDatagramPacket`] as an unreliable QUIC datagram.
pub fn send_iroh_voice_datagram(
    connection: &Connection,
    packet: &VoiceDatagramPacket,
) -> Result<(), MediaTransportError> {
    let raw = packet.encode_datagram();
    if raw.len() > MAX_VOICE_DATAGRAM_BYTES {
        return Err(MediaTransportError::Datagram(format!(
            "voice datagram size {} exceeds {MAX_VOICE_DATAGRAM_BYTES}-byte limit",
            raw.len()
        )));
    }
    let bytes = Bytes::from(raw);
    connection
        .send_datagram(bytes)
        .map_err(|e| MediaTransportError::Datagram(e.to_string()))
}

/// Opens a prioritized unidirectional GoP stream on an `iroh 1.7` (`noq 1.7`) connection.
pub async fn open_prioritized_gop_stream(
    connection: &Connection,
    header: &GopStreamHeader,
) -> Result<SendStream, MediaTransportError> {
    let mut stream = connection
        .open_uni()
        .await
        .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
    let prio = match header.rung {
        StreamQualityRung::Primary4k60 => priority::VIDEO_PRIMARY_GOP,
        StreamQualityRung::Fallback1080p60 => priority::VIDEO_FALLBACK_GOP,
    };
    stream
        .set_priority(prio)
        .map_err(|e| MediaTransportError::Stream(e.to_string()))?;

    stream
        .write_all(&[MediaStreamKind::VideoGop as u8])
        .await
        .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
    write_lp_postcard(&mut stream, header).await?;
    Ok(stream)
}

/// Cancels an in-flight unidirectional GoP stream immediately with a QUIC `RESET_STREAM` frame.
pub fn cancel_gop_stream(stream: &mut SendStream, error_code: u32) {
    let _ = stream.reset(VarInt::from_u32(error_code));
}

async fn write_lp_postcard<T: serde::Serialize>(
    stream: &mut SendStream,
    value: &T,
) -> Result<(), MediaTransportError> {
    let encoded =
        postcard::to_allocvec(value).map_err(|e| MediaTransportError::Codec(e.to_string()))?;
    let len = u32::try_from(encoded.len())
        .map_err(|_| MediaTransportError::Codec("payload exceeds u32::MAX".into()))?;
    stream
        .write_all(&len.to_le_bytes())
        .await
        .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
    stream
        .write_all(&encoded)
        .await
        .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
    Ok(())
}

async fn read_lp_bytes(
    stream: &mut RecvStream,
    max_len: usize,
) -> Result<Option<Vec<u8>>, MediaTransportError> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(iroh::endpoint::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(iroh::endpoint::ReadExactError::ReadError(iroh::endpoint::ReadError::Reset(code))) => {
            return Err(MediaTransportError::StreamReset {
                error_code: code.into_inner(),
            });
        }
        Err(e) => return Err(MediaTransportError::Stream(e.to_string())),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > max_len {
        return Err(MediaTransportError::Codec(format!(
            "incoming frame length {len} exceeds {max_len}-byte safety cap"
        )));
    }
    let mut buf = vec![0u8; len];
    match stream.read_exact(&mut buf).await {
        Ok(()) => Ok(Some(buf)),
        Err(iroh::endpoint::ReadExactError::ReadError(iroh::endpoint::ReadError::Reset(code))) => {
            Err(MediaTransportError::StreamReset {
                error_code: code.into_inner(),
            })
        }
        Err(e) => Err(MediaTransportError::Stream(e.to_string())),
    }
}

/// Validates that an inbound voice datagram does not exceed [`MAX_VOICE_DATAGRAM_BYTES`]
/// before decoding.
fn decode_bounded_voice_datagram(bytes: &[u8]) -> Result<VoiceDatagramPacket, MediaTransportError> {
    if bytes.len() > MAX_VOICE_DATAGRAM_BYTES {
        return Err(MediaTransportError::Datagram(format!(
            "voice datagram size {} exceeds {MAX_VOICE_DATAGRAM_BYTES}-byte limit",
            bytes.len()
        )));
    }
    VoiceDatagramPacket::decode_datagram(bytes)
        .map_err(|e| MediaTransportError::Codec(e.to_string()))
}

/// Incoming `/truongchat/media/1` protocol handler spawning datagram and uni-stream readers.
#[derive(Clone)]
pub struct IrohMediaProtocol {
    events: mpsc::UnboundedSender<ReceivedMediaEvent>,
    peers: Arc<RwLock<HashMap<PeerId, Connection>>>,
    active_gops: Arc<tokio::sync::Mutex<HashMap<GopKey, ActiveGopStream>>>,
    access: Arc<PeerAccessControl>,
    cipher: Arc<MediaEpochCipher>,
}

impl std::fmt::Debug for IrohMediaProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohMediaProtocol")
            .field("peer_count", &self.peers.read().len())
            .field("access_enforced", &self.access.is_enforced())
            .finish()
    }
}

impl ProtocolHandler for IrohMediaProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer_id = endpoint_id_to_peer_id(&connection.remote_id());
        if !self.access.is_allowed(&peer_id) {
            tracing::warn!(peer = %peer_id, "rejecting unauthorized peer on /truongchat/media/1");
            connection.close(VarInt::from_u32(RESET_CODE_UNAUTHORIZED), b"unauthorized");
            return Err(AcceptError::from_err(
                MediaTransportError::UnauthorizedPeer(peer_id),
            ));
        }

        self.peers
            .write()
            .insert(peer_id.clone(), connection.clone());

        spawn_connection_readers(
            peer_id,
            connection,
            self.peers.clone(),
            self.active_gops.clone(),
            self.access.clone(),
            self.cipher.clone(),
            self.events.clone(),
        );
        Ok(())
    }
}

fn spawn_connection_readers(
    peer_id: PeerId,
    connection: Connection,
    peers: Arc<RwLock<HashMap<PeerId, Connection>>>,
    active_gops: Arc<tokio::sync::Mutex<HashMap<GopKey, ActiveGopStream>>>,
    access: Arc<PeerAccessControl>,
    cipher: Arc<MediaEpochCipher>,
    events: mpsc::UnboundedSender<ReceivedMediaEvent>,
) {
    let conn_id = connection.stable_id();

    // Priority 0: unreliable QUIC voice datagrams.
    let dg_conn = connection.clone();
    let dg_peer = peer_id.clone();
    let dg_tx = events.clone();
    let dg_peers = peers.clone();
    let dg_gops = active_gops.clone();
    let dg_access = access.clone();
    let dg_cipher = cipher.clone();
    tokio::spawn(async move {
        while let Ok(bytes) = dg_conn.read_datagram().await {
            if !dg_access.is_allowed(&dg_peer) {
                dg_conn.close(VarInt::from_u32(RESET_CODE_UNAUTHORIZED), b"revoked");
                break;
            }
            if bytes.len() > MAX_VOICE_DATAGRAM_BYTES {
                tracing::warn!(
                    peer = %dg_peer,
                    len = bytes.len(),
                    max = MAX_VOICE_DATAGRAM_BYTES,
                    "dropping oversized voice datagram"
                );
                continue;
            }
            if let Ok(mut packet) = decode_bounded_voice_datagram(&bytes) {
                if dg_cipher.require_encryption()
                    || MediaEpochCipher::is_envelope(&packet.opus_payload, MEDIA_VOICE_MAGIC)
                {
                    match dg_cipher.decrypt_voice_payload(
                        &dg_peer,
                        packet.sequence,
                        &packet.opus_payload,
                    ) {
                        Ok((epoch_id, plaintext)) => {
                            packet.epoch_id = epoch_id;
                            packet.opus_payload = plaintext;
                        }
                        Err(err) => {
                            tracing::warn!(peer = %dg_peer, error = %err, "dropping unauthenticated voice datagram");
                            continue;
                        }
                    }
                }
                let _ = dg_tx.send(ReceivedMediaEvent::VoiceDatagram {
                    from: dg_peer.clone(),
                    packet,
                });
            }
        }
        evict_peer_if_matching(&dg_peers, &dg_peer, conn_id);
        evict_gops_for_connection(&dg_gops, &dg_peer, conn_id).await;
    });

    // Priorities 1-4: unidirectional streams demultiplexed by leading `MediaStreamKind` byte.
    let uni_conn = connection;
    let uni_peer = peer_id;
    let uni_tx = events;
    let uni_peers = peers;
    let uni_gops = active_gops;
    let stream_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_UNI_STREAMS_PER_PEER));
    tokio::spawn(async move {
        while let Ok(mut recv) = uni_conn.accept_uni().await {
            if !access.is_allowed(&uni_peer) {
                let _ = recv.stop(VarInt::from_u32(RESET_CODE_UNAUTHORIZED));
                uni_conn.close(VarInt::from_u32(RESET_CODE_UNAUTHORIZED), b"revoked");
                break;
            }
            let Ok(permit) = Arc::clone(&stream_permits).try_acquire_owned() else {
                tracing::warn!(
                    peer = %uni_peer,
                    max_streams = MAX_CONCURRENT_UNI_STREAMS_PER_PEER,
                    "per-peer uni-stream concurrency cap reached; resetting excess stream"
                );
                let _ = recv.stop(VarInt::from_u32(RESET_CODE_GOP_TTL_EXPIRED));
                continue;
            };
            let from = uni_peer.clone();
            let tx = uni_tx.clone();
            let s_access = access.clone();
            let s_cipher = cipher.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let mut tag = [0u8; 1];
                if recv.read_exact(&mut tag).await.is_err() {
                    return;
                }
                match MediaStreamKind::from_u8(tag[0]) {
                    Some(MediaStreamKind::Control) => {
                        if !s_access.is_allowed(&from) {
                            return;
                        }
                        if let Ok(Some(bytes)) =
                            read_lp_bytes(&mut recv, MAX_CONTROL_MESSAGE_BYTES).await
                            && let Ok(message) = postcard::from_bytes::<MediaControlMessage>(&bytes)
                        {
                            let _ = tx.send(ReceivedMediaEvent::ControlMessage { from, message });
                        }
                    }
                    Some(MediaStreamKind::ScreenShareAudio) => {
                        if let Ok(Some(bytes)) =
                            read_lp_bytes(&mut recv, MAX_SSAUDIO_FRAME_BYTES).await
                            && let Ok(mut frame) =
                                postcard::from_bytes::<ScreenShareAudioFrame>(&bytes)
                        {
                            if !s_access.is_allowed(&from) {
                                return;
                            }
                            if s_cipher.require_encryption()
                                || MediaEpochCipher::is_envelope(
                                    &frame.opus_stereo_payload,
                                    MEDIA_SSAUDIO_MAGIC,
                                )
                            {
                                match s_cipher.decrypt_ssaudio_payload(
                                    &from,
                                    frame.sequence,
                                    &frame.opus_stereo_payload,
                                ) {
                                    Ok((_epoch, plaintext)) => {
                                        frame.opus_stereo_payload = plaintext;
                                    }
                                    Err(err) => {
                                        tracing::warn!(peer = %from, error = %err, "dropping unauthenticated screen-share audio frame");
                                        return;
                                    }
                                }
                            }
                            let _ = tx.send(ReceivedMediaEvent::ScreenShareAudio { from, frame });
                        }
                    }
                    Some(MediaStreamKind::VideoGop) => {
                        let Ok(Some(header_bytes)) =
                            read_lp_bytes(&mut recv, MAX_GOP_HEADER_BYTES).await
                        else {
                            return;
                        };
                        let Ok(header) = postcard::from_bytes::<GopStreamHeader>(&header_bytes)
                        else {
                            return;
                        };
                        let gop_id = header.gop_id;
                        let _ = tx.send(ReceivedMediaEvent::VideoGopHeader {
                            from: from.clone(),
                            header,
                        });
                        loop {
                            match read_lp_bytes(&mut recv, MAX_VIDEO_FRAME_BYTES).await {
                                Ok(Some(frame_bytes)) => {
                                    if !s_access.is_allowed(&from) {
                                        break;
                                    }
                                    if let Ok(mut frame) =
                                        postcard::from_bytes::<EncodedVideoFrame>(&frame_bytes)
                                    {
                                        if s_cipher.require_encryption()
                                            || MediaEpochCipher::is_envelope(
                                                &frame.data,
                                                MEDIA_VIDEO_MAGIC,
                                            )
                                        {
                                            match s_cipher.decrypt_video_payload(
                                                &from,
                                                frame.gop_id,
                                                frame.frame_index,
                                                &frame.data,
                                            ) {
                                                Ok((_epoch, plaintext)) => {
                                                    frame.data = plaintext;
                                                }
                                                Err(err) => {
                                                    tracing::warn!(peer = %from, error = %err, "dropping unauthenticated video GoP frame");
                                                    continue;
                                                }
                                            }
                                        }
                                        let _ = tx.send(ReceivedMediaEvent::VideoFrame {
                                            from: from.clone(),
                                            frame,
                                        });
                                    }
                                }
                                Ok(None) => break,
                                Err(MediaTransportError::StreamReset { error_code }) => {
                                    let _ = tx.send(ReceivedMediaEvent::VideoGopReset {
                                        from: from.clone(),
                                        gop_id,
                                        error_code,
                                    });
                                    break;
                                }
                                Err(_) => {
                                    break;
                                }
                            }
                        }
                    }
                    None => {}
                }
            });
        }
        evict_peer_if_matching(&uni_peers, &uni_peer, conn_id);
        evict_gops_for_connection(&uni_gops, &uni_peer, conn_id).await;
    });
}

fn evict_peer_if_matching(
    peers: &RwLock<HashMap<PeerId, Connection>>,
    peer_id: &PeerId,
    stable_id: usize,
) {
    let mut map = peers.write();
    if map
        .get(peer_id)
        .is_some_and(|c| c.stable_id() == stable_id && c.close_reason().is_some())
    {
        map.remove(peer_id);
    }
}

async fn evict_gops_for_connection(
    active_gops: &tokio::sync::Mutex<HashMap<GopKey, ActiveGopStream>>,
    peer_id: &PeerId,
    stable_id: usize,
) {
    let mut gops = active_gops.lock().await;
    gops.retain(|(p, _), active| {
        if p == peer_id && active.conn_stable_id == stable_id {
            cancel_gop_stream(&mut active.stream, RESET_CODE_GOP_TTL_EXPIRED);
            false
        } else {
            true
        }
    });
}

/// Concrete [`MediaTransport`] backed by `iroh 1.7.0` / `noq 1.7.0` over `/truongchat/media/1`.
pub struct IrohMediaTransport {
    endpoint: Endpoint,
    memory_lookup: MemoryLookup,
    router: Option<Router>,
    peers: Arc<RwLock<HashMap<PeerId, Connection>>>,
    access: Arc<PeerAccessControl>,
    cipher: Arc<MediaEpochCipher>,
    active_gops: Arc<tokio::sync::Mutex<HashMap<GopKey, ActiveGopStream>>>,
    relay_tree: Arc<RwLock<Option<RelayTreeSnapshot>>>,
    events_tx: mpsc::UnboundedSender<ReceivedMediaEvent>,
    events_rx: Mutex<Option<mpsc::UnboundedReceiver<ReceivedMediaEvent>>>,
    gop_ttl: Duration,
    dropped_gops: AtomicU64,
    last_codec: RwLock<VideoCodec>,
    last_rung: RwLock<StreamQualityRung>,
    last_dims: RwLock<(u16, u16)>,
}

impl IrohMediaTransport {
    /// Starts an `iroh 1.7.0` media endpoint serving ALPN `/truongchat/media/1`.
    pub async fn start(
        secret_key: SecretKey,
        config: IrohMediaConfig,
    ) -> Result<Self, MediaTransportError> {
        Self::start_with_security(
            secret_key,
            config,
            Arc::new(PeerAccessControl::open()),
            Arc::new(MediaEpochCipher::default()),
        )
        .await
    }

    /// Starts an `iroh 1.7.0` media endpoint sharing caller-managed [`PeerAccessControl`] and
    /// [`MediaEpochCipher`] handles so group membership changes and epoch rotations apply
    /// atomically without state drift.
    pub async fn start_with_security(
        secret_key: SecretKey,
        config: IrohMediaConfig,
        access: Arc<PeerAccessControl>,
        cipher: Arc<MediaEpochCipher>,
    ) -> Result<Self, MediaTransportError> {
        let memory_lookup = MemoryLookup::new();
        let builder = if config.use_relays {
            Endpoint::builder(presets::N0)
                .secret_key(secret_key)
                .address_lookup(memory_lookup.clone())
        } else {
            Endpoint::builder(presets::Minimal)
                .secret_key(secret_key)
                .relay_mode(RelayMode::Disabled)
                .address_lookup(memory_lookup.clone())
        };

        let endpoint = builder
            .bind()
            .await
            .map_err(|e| MediaTransportError::Stream(format!("iroh bind failed: {e}")))?;

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let peers = Arc::new(RwLock::new(HashMap::new()));
        let active_gops = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let protocol = IrohMediaProtocol {
            events: events_tx.clone(),
            peers: peers.clone(),
            active_gops: active_gops.clone(),
            access: access.clone(),
            cipher: cipher.clone(),
        };
        let router = Router::builder(endpoint.clone())
            .accept(MEDIA_ALPN, protocol)
            .spawn();

        Ok(Self {
            endpoint,
            memory_lookup,
            router: Some(router),
            peers,
            access,
            cipher,
            active_gops,
            relay_tree: Arc::new(RwLock::new(None)),
            events_tx,
            events_rx: Mutex::new(Some(events_rx)),
            gop_ttl: config.gop_ttl,
            dropped_gops: AtomicU64::new(0),
            last_codec: RwLock::new(VideoCodec::Hevc),
            last_rung: RwLock::new(StreamQualityRung::Primary4k60),
            last_dims: RwLock::new((3840, 2160)),
        })
    }

    /// Creates an [`IrohMediaTransport`] and matching [`IrohMediaProtocol`] handler bound to an
    /// existing shared `iroh::Endpoint` and [`MemoryLookup`], so voice datagrams and 4K60 video
    /// GoPs reuse the exact same NAT hole-punched endpoint and `iroh::protocol::Router` as
    /// gossip, blobs, and `/truongchat/sync/1`.
    pub fn from_shared_endpoint(
        endpoint: Endpoint,
        memory_lookup: MemoryLookup,
        config: IrohMediaConfig,
        access: Arc<PeerAccessControl>,
        cipher: Arc<MediaEpochCipher>,
    ) -> (Self, IrohMediaProtocol) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let peers = Arc::new(RwLock::new(HashMap::new()));
        let active_gops = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let protocol = IrohMediaProtocol {
            events: events_tx.clone(),
            peers: peers.clone(),
            active_gops: active_gops.clone(),
            access: access.clone(),
            cipher: cipher.clone(),
        };
        let transport = Self {
            endpoint,
            memory_lookup,
            router: None,
            peers,
            access,
            cipher,
            active_gops,
            relay_tree: Arc::new(RwLock::new(None)),
            events_tx,
            events_rx: Mutex::new(Some(events_rx)),
            gop_ttl: config.gop_ttl,
            dropped_gops: AtomicU64::new(0),
            last_codec: RwLock::new(VideoCodec::Hevc),
            last_rung: RwLock::new(StreamQualityRung::Primary4k60),
            last_dims: RwLock::new((3840, 2160)),
        };
        (transport, protocol)
    }

    /// Returns the underlying `iroh::Endpoint`.
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Returns this node's [`PeerId`].
    #[must_use]
    pub fn peer_id(&self) -> PeerId {
        endpoint_id_to_peer_id(&self.endpoint.id())
    }

    /// Returns this node's reachable [`EndpointAddr`].
    #[must_use]
    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Returns the configured GoP delivery TTL.
    #[must_use]
    pub const fn gop_ttl(&self) -> Duration {
        self.gop_ttl
    }

    /// Returns the total count of GoPs cancelled via `RESET_STREAM` due to TTL expiry.
    #[must_use]
    pub fn dropped_gops(&self) -> u64 {
        self.dropped_gops.load(Ordering::Relaxed)
    }

    /// Takes ownership of the incoming [`ReceivedMediaEvent`] receiver channel.
    #[must_use]
    pub fn take_event_rx(&self) -> Option<mpsc::UnboundedReceiver<ReceivedMediaEvent>> {
        self.events_rx.lock().take()
    }

    /// Updates the cached [`RelayTreeSnapshot`] exposed by [`MediaTransport::current_relay_tree`].
    pub fn set_relay_tree(&self, snapshot: RelayTreeSnapshot) {
        *self.relay_tree.write() = Some(snapshot);
    }

    /// Returns the peer allowlist controller gating incoming `/truongchat/media/1` sessions.
    #[must_use]
    pub fn access_control(&self) -> &Arc<PeerAccessControl> {
        &self.access
    }

    /// Returns the application-layer `ChaCha20-Poly1305` epoch media cipher.
    #[must_use]
    pub fn media_cipher(&self) -> &Arc<MediaEpochCipher> {
        &self.cipher
    }

    /// Enables strict fail-closed allowlist enforcement on `/truongchat/media/1`.
    pub fn enable_strict_allowlist(&self) {
        self.access.set_enforced(true);
    }

    /// Authorizes `peer_id` on the `/truongchat/media/1` allowlist.
    pub fn allow_peer(&self, peer_id: PeerId) {
        self.access.allow_peer(peer_id);
    }

    /// Revokes `peer_id`, immediately closing and evicting any cached QUIC connection and
    /// resetting any active outbound GoP stream for that peer.
    pub async fn revoke_peer(&self, peer_id: &PeerId) {
        self.access.revoke_peer(peer_id);
        if let Some(conn) = self.peers.write().remove(peer_id) {
            conn.close(VarInt::from_u32(RESET_CODE_UNAUTHORIZED), b"peer revoked");
        }
        let mut gops = self.active_gops.lock().await;
        gops.retain(|(p, _), active| {
            if p == peer_id {
                cancel_gop_stream(&mut active.stream, RESET_CODE_UNAUTHORIZED);
                false
            } else {
                true
            }
        });
    }

    /// Installs a group epoch key for application-layer `ChaCha20-Poly1305` media encryption.
    pub fn set_epoch_key(&self, epoch_id: u32, key: [u8; 32]) {
        self.cipher.set_epoch_key(epoch_id, key);
    }

    /// Rotates strictly to `new_epoch_id`, zeroizing prior keys so kicked peers are locked out.
    pub fn rotate_epoch_key(&self, new_epoch_id: u32, key: [u8; 32]) {
        self.cipher.rotate_to_epoch(new_epoch_id, key);
    }

    /// Enables or disables mandatory inbound media payload AEAD encryption.
    pub fn set_require_encryption(&self, required: bool) {
        self.cipher.set_require_encryption(required);
    }

    /// Returns the number of cached (possibly not yet evicted) peer QUIC connections.
    #[must_use]
    pub fn cached_peer_count(&self) -> usize {
        self.peers.read().len()
    }

    /// Returns the number of active outbound GoP stream entries retained in memory.
    pub async fn active_gop_count(&self) -> usize {
        self.active_gops.lock().await.len()
    }

    /// Connects directly to a peer over `/truongchat/media/1` and registers the connection.
    ///
    /// Reuses an existing open cached connection for the peer (avoiding a redundant QUIC
    /// handshake) and automatically evicts closed connections before reconnecting.
    pub async fn connect_peer(&self, addr: EndpointAddr) -> Result<PeerId, MediaTransportError> {
        let peer_id = endpoint_id_to_peer_id(&addr.id);
        self.memory_lookup.add_endpoint_info(addr.clone());

        if let Some(existing) = self.peers.read().get(&peer_id).cloned() {
            if existing.close_reason().is_none() {
                return Ok(peer_id);
            }
            evict_peer_if_matching(&self.peers, &peer_id, existing.stable_id());
        }

        let connection = self
            .endpoint
            .connect(addr, MEDIA_ALPN)
            .await
            .map_err(|e| MediaTransportError::Stream(format!("iroh connect failed: {e}")))?;

        self.peers
            .write()
            .insert(peer_id.clone(), connection.clone());
        spawn_connection_readers(
            peer_id.clone(),
            connection,
            self.peers.clone(),
            self.active_gops.clone(),
            self.access.clone(),
            self.cipher.clone(),
            self.events_tx.clone(),
        );
        Ok(peer_id)
    }

    /// Sends a video frame on an explicit GoP stream deadline — useful for enforcing custom
    /// per-GoP TTL values or verifying `RESET_STREAM` cancellation deterministically in tests.
    pub async fn send_video_frame_with_ttl(
        &self,
        peer_id: &PeerId,
        frame: &EncodedVideoFrame,
        ttl: Duration,
        simulated_elapsed: Option<Duration>,
    ) -> Result<(), MediaTransportError> {
        let conn = self.peer_connection(peer_id)?;
        *self.last_codec.write() = frame.codec;
        *self.last_rung.write() = frame.track_rung;
        *self.last_dims.write() = (frame.width, frame.height);

        let key = (peer_id.clone(), rung_key(frame.track_rung));
        let mut gops = self.active_gops.lock().await;

        let need_new_stream = match gops.get(&key) {
            Some(active) => frame.is_keyframe || active.gop_id != frame.gop_id,
            None => true,
        };

        if need_new_stream {
            if let Some(mut prev) = gops.remove(&key) {
                if prev.opened_at.elapsed() >= prev.ttl {
                    cancel_gop_stream(&mut prev.stream, RESET_CODE_GOP_TTL_EXPIRED);
                    self.dropped_gops.fetch_add(1, Ordering::Relaxed);
                } else {
                    let _ = prev.stream.finish();
                }
            }

            let header = GopStreamHeader {
                gop_id: frame.gop_id,
                rung: frame.track_rung,
                codec: frame.codec,
                width: frame.width,
                height: frame.height,
                ttl_ms: ttl.as_millis() as u32,
            };
            let stream = open_prioritized_gop_stream(&conn, &header).await?;
            gops.insert(
                key.clone(),
                ActiveGopStream {
                    gop_id: frame.gop_id,
                    conn_stable_id: conn.stable_id(),
                    opened_at: Instant::now(),
                    ttl,
                    stream,
                },
            );
        }

        let active = gops
            .get_mut(&key)
            .ok_or_else(|| MediaTransportError::Stream("active GoP stream missing".into()))?;
        let elapsed = simulated_elapsed.unwrap_or_else(|| active.opened_at.elapsed());
        if elapsed >= active.ttl {
            cancel_gop_stream(&mut active.stream, RESET_CODE_GOP_TTL_EXPIRED);
            let gop_id = active.gop_id;
            gops.remove(&key);
            self.dropped_gops.fetch_add(1, Ordering::Relaxed);
            return Err(MediaTransportError::GopTtlExpired {
                gop_id,
                elapsed_ms: elapsed.as_millis() as u64,
            });
        }

        let remaining = active.ttl.saturating_sub(elapsed);
        let outbound_frame = if self.cipher.has_active_key() {
            let mut sealed_frame = frame.clone();
            sealed_frame.data = self.cipher.encrypt_video_payload(
                &self.peer_id(),
                frame.gop_id,
                frame.frame_index,
                &frame.data,
            )?;
            std::borrow::Cow::Owned(sealed_frame)
        } else {
            std::borrow::Cow::Borrowed(frame)
        };
        if outbound_frame.data.len() > MAX_VIDEO_FRAME_BYTES {
            return Err(MediaTransportError::Codec(format!(
                "video frame payload size {} exceeds {MAX_VIDEO_FRAME_BYTES}-byte limit",
                outbound_frame.data.len()
            )));
        }
        match tokio::time::timeout(
            remaining,
            write_lp_postcard(&mut active.stream, outbound_frame.as_ref()),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                cancel_gop_stream(&mut active.stream, RESET_CODE_GOP_TTL_EXPIRED);
                gops.remove(&key);
                Err(err)
            }
            Err(_) => {
                cancel_gop_stream(&mut active.stream, RESET_CODE_GOP_TTL_EXPIRED);
                let gop_id = active.gop_id;
                let elapsed_ms = active.opened_at.elapsed().as_millis() as u64;
                gops.remove(&key);
                self.dropped_gops.fetch_add(1, Ordering::Relaxed);
                Err(MediaTransportError::GopTtlExpired { gop_id, elapsed_ms })
            }
        }
    }

    /// Gracefully shuts down the protocol router (if owned by this transport) and closes
    /// cached media peer connections.
    pub async fn shutdown(&self) -> Result<(), MediaTransportError> {
        {
            let mut gops = self.active_gops.lock().await;
            for (_, mut active) in gops.drain() {
                cancel_gop_stream(&mut active.stream, RESET_CODE_GOP_TTL_EXPIRED);
            }
        }
        let cached: Vec<Connection> = self.peers.write().drain().map(|(_, c)| c).collect();
        for conn in cached {
            conn.close(VarInt::from_u32(0), b"shutdown");
        }
        if let Some(router) = &self.router {
            router
                .shutdown()
                .await
                .map_err(|e| MediaTransportError::Stream(format!("router shutdown: {e}")))?;
        }
        Ok(())
    }

    fn peer_connection(&self, peer_id: &PeerId) -> Result<Connection, MediaTransportError> {
        let maybe_conn = self.peers.read().get(peer_id).cloned();
        match maybe_conn {
            Some(conn) if conn.close_reason().is_none() => Ok(conn),
            Some(closed) => {
                evict_peer_if_matching(&self.peers, peer_id, closed.stable_id());
                Err(MediaTransportError::PeerNotConnected(peer_id.clone()))
            }
            None => Err(MediaTransportError::PeerNotConnected(peer_id.clone())),
        }
    }
}

impl MediaTransport for IrohMediaTransport {
    fn send_voice_datagram(
        &self,
        peer_id: &PeerId,
        packet: &VoiceDatagramPacket,
    ) -> TransportFuture<'_, ()> {
        let peer_id = peer_id.clone();
        let packet = packet.clone();
        Box::pin(async move {
            let conn = self.peer_connection(&peer_id)?;
            if self.cipher.has_active_key() {
                let mut sealed_pkt = packet;
                let (epoch_id, sealed) = self.cipher.encrypt_voice_payload(
                    &self.peer_id(),
                    sealed_pkt.sequence,
                    &sealed_pkt.opus_payload,
                )?;
                sealed_pkt.epoch_id = epoch_id;
                sealed_pkt.opus_payload = sealed;
                send_iroh_voice_datagram(&conn, &sealed_pkt)
            } else {
                send_iroh_voice_datagram(&conn, &packet)
            }
        })
    }

    fn send_control_message(
        &self,
        peer_id: &PeerId,
        message: &MediaControlMessage,
    ) -> TransportFuture<'_, ()> {
        let peer_id = peer_id.clone();
        let message = message.clone();
        Box::pin(async move {
            let conn = self.peer_connection(&peer_id)?;
            let mut stream = conn
                .open_uni()
                .await
                .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
            stream
                .set_priority(priority::CONTROL)
                .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
            stream
                .write_all(&[MediaStreamKind::Control as u8])
                .await
                .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
            write_lp_postcard(&mut stream, &message).await?;
            let _ = stream.finish();
            Ok(())
        })
    }

    fn send_screen_share_audio(
        &self,
        peer_id: &PeerId,
        frame: &ScreenShareAudioFrame,
    ) -> TransportFuture<'_, ()> {
        let peer_id = peer_id.clone();
        let frame = frame.clone();
        Box::pin(async move {
            let conn = self.peer_connection(&peer_id)?;
            let mut stream = conn
                .open_uni()
                .await
                .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
            stream
                .set_priority(priority::SCREEN_SHARE_AUDIO)
                .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
            stream
                .write_all(&[MediaStreamKind::ScreenShareAudio as u8])
                .await
                .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
            let outbound_frame = if self.cipher.has_active_key() {
                let mut sealed = frame;
                sealed.opus_stereo_payload = self.cipher.encrypt_ssaudio_payload(
                    &self.peer_id(),
                    sealed.sequence,
                    &sealed.opus_stereo_payload,
                )?;
                sealed
            } else {
                frame
            };
            write_lp_postcard(&mut stream, &outbound_frame).await?;
            let _ = stream.finish();
            Ok(())
        })
    }

    fn send_video_frame(
        &self,
        peer_id: &PeerId,
        frame: &EncodedVideoFrame,
    ) -> TransportFuture<'_, ()> {
        let peer_id = peer_id.clone();
        let frame = frame.clone();
        let ttl = self.gop_ttl;
        Box::pin(async move {
            self.send_video_frame_with_ttl(&peer_id, &frame, ttl, None)
                .await
        })
    }

    fn reset_gop_stream(
        &self,
        peer_id: &PeerId,
        rung: StreamQualityRung,
        gop_id: u32,
    ) -> TransportFuture<'_, ()> {
        let key = (peer_id.clone(), rung_key(rung));
        Box::pin(async move {
            let mut gops = self.active_gops.lock().await;
            if let Some(active) = gops.get(&key)
                && active.gop_id == gop_id
                && let Some(mut active) = gops.remove(&key)
            {
                cancel_gop_stream(&mut active.stream, RESET_CODE_TRACK_SUPERSEDED);
            }
            Ok(())
        })
    }

    fn publish_relay_telemetry(&self, telemetry: RelayTelemetry) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let live_peers: HashMap<PeerId, usize> = {
                let mut peers = self.peers.write();
                peers.retain(|_, conn| conn.close_reason().is_none());
                peers
                    .iter()
                    .map(|(p, conn)| (p.clone(), conn.stable_id()))
                    .collect()
            };
            {
                let mut gops = self.active_gops.lock().await;
                gops.retain(|(p, _), active| {
                    if live_peers.get(p).copied() == Some(active.conn_stable_id) {
                        true
                    } else {
                        cancel_gop_stream(&mut active.stream, RESET_CODE_GOP_TTL_EXPIRED);
                        false
                    }
                });
            }
            let peer_ids: Vec<PeerId> = live_peers.into_keys().collect();
            let msg = MediaControlMessage::TelemetryHeartbeat(telemetry);
            for peer_id in peer_ids {
                let _ = self.send_control_message(&peer_id, &msg).await;
            }
            Ok(())
        })
    }

    fn current_relay_tree(&self) -> Option<RelayTreeSnapshot> {
        self.relay_tree.read().clone()
    }

    fn stats_snapshot(&self) -> StreamStatsSnapshot {
        let (width, height) = *self.last_dims.read();
        StreamStatsSnapshot {
            codec: *self.last_codec.read(),
            width,
            height,
            fps: 60.0,
            bitrate_kbps: 0,
            hop_depth: 0,
            rtt_ms: 0,
            packet_loss_pct: 0.0,
            jitter_ms: 0.0,
            dropped_gops: self.dropped_gops.load(Ordering::Relaxed),
            active_rung: *self.last_rung.read(),
            decoder_backend: "iroh-1.7/noq-1.7".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connect_peer_reuses_open_connection_and_evicts_closed_connection() {
        let cfg = IrohMediaConfig {
            use_relays: false,
            gop_ttl: DEFAULT_GOP_TTL,
        };
        let a = IrohMediaTransport::start(rand_secret(), cfg.clone())
            .await
            .expect("start transport a");
        let b = IrohMediaTransport::start(rand_secret(), cfg)
            .await
            .expect("start transport b");

        let b_peer = a
            .connect_peer(b.endpoint_addr())
            .await
            .expect("initial connect");
        let first_id = a
            .peer_connection(&b_peer)
            .expect("cached open conn")
            .stable_id();
        assert_eq!(a.cached_peer_count(), 1);

        // Second connect_peer must reuse the existing QUIC connection (same stable_id).
        let b_peer_2 = a
            .connect_peer(b.endpoint_addr())
            .await
            .expect("reused connect");
        assert_eq!(b_peer, b_peer_2);
        let second_id = a.peer_connection(&b_peer).expect("reused conn").stable_id();
        assert_eq!(first_id, second_id, "must reuse existing QUIC connection");

        // Closing the peer connection triggers automatic eviction on lookup.
        let conn = a.peer_connection(&b_peer).unwrap();
        conn.close(VarInt::from_u32(0), b"test close");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(matches!(
            a.peer_connection(&b_peer),
            Err(MediaTransportError::PeerNotConnected(_))
        ));
        assert_eq!(a.cached_peer_count(), 0);

        let _ = a.shutdown().await;
        let _ = b.shutdown().await;
    }

    fn rand_secret() -> iroh::SecretKey {
        use std::sync::atomic::AtomicU64;
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&n.to_le_bytes());
        bytes[8..12].copy_from_slice(&std::process::id().to_le_bytes());
        SecretKey::from_bytes(&bytes)
    }

    #[tokio::test]
    async fn unauthorized_and_revoked_peers_are_rejected_on_media_alpn() {
        let cfg = IrohMediaConfig {
            use_relays: false,
            gop_ttl: DEFAULT_GOP_TTL,
        };
        let host = IrohMediaTransport::start(rand_secret(), cfg.clone())
            .await
            .expect("host");
        host.enable_strict_allowlist();
        let mut host_events = host.take_event_rx().unwrap();

        let stranger = IrohMediaTransport::start(rand_secret(), cfg.clone())
            .await
            .expect("stranger");
        let member = IrohMediaTransport::start(rand_secret(), cfg)
            .await
            .expect("member");

        // Stranger is NOT in allowlist -> rejected on connect/accept, zero events delivered.
        if let Ok(host_pid) = stranger.connect_peer(host.endpoint_addr()).await {
            let _ = stranger
                .send_control_message(
                    &host_pid,
                    &MediaControlMessage::UnsubscribeTrack {
                        rung: StreamQualityRung::Primary4k60,
                    },
                )
                .await;
        }
        let stranger_evt =
            tokio::time::timeout(Duration::from_millis(200), host_events.recv()).await;
        assert!(
            stranger_evt.is_err(),
            "unauthorized stranger must never deliver media events"
        );
        assert_eq!(host.cached_peer_count(), 0);

        // Explicitly allow member -> connection succeeds and delivers event.
        host.allow_peer(member.peer_id());
        let host_pid = member
            .connect_peer(host.endpoint_addr())
            .await
            .expect("allowed member connects");
        member
            .send_control_message(
                &host_pid,
                &MediaControlMessage::UnsubscribeTrack {
                    rung: StreamQualityRung::Fallback1080p60,
                },
            )
            .await
            .expect("allowed member control");
        let allowed_evt = tokio::time::timeout(Duration::from_secs(2), host_events.recv())
            .await
            .expect("allowed member event received")
            .unwrap();
        assert!(matches!(
            allowed_evt,
            ReceivedMediaEvent::ControlMessage { ref from, .. } if from == &member.peer_id()
        ));

        // Revoke member mid-session -> connection evicted & subsequent frames rejected.
        host.revoke_peer(&member.peer_id()).await;
        assert_eq!(host.cached_peer_count(), 0);
        let _ = member
            .send_control_message(
                &host_pid,
                &MediaControlMessage::UnsubscribeTrack {
                    rung: StreamQualityRung::Primary4k60,
                },
            )
            .await;
        let revoked_evt =
            tokio::time::timeout(Duration::from_millis(200), host_events.recv()).await;
        assert!(
            revoked_evt.is_err(),
            "revoked member must not deliver events after revoke_peer"
        );

        let _ = host.shutdown().await;
        let _ = stranger.shutdown().await;
        let _ = member.shutdown().await;
    }

    #[test]
    fn media_aead_rejects_tampering_wrong_aad_and_revoked_epochs() {
        let sender = PeerId("peer-alice".into());
        let other = PeerId("peer-mallory".into());
        let key_e1 = [0x11u8; 32];
        let key_e2 = [0x22u8; 32];

        let tx_cipher = MediaEpochCipher::new(true);
        tx_cipher.set_epoch_key(1, key_e1);
        let rx_cipher = MediaEpochCipher::new(true);
        rx_cipher.set_epoch_key(1, key_e1);

        // Voice round-trip + tamper / wrong sender / wrong seq rejections.
        let plaintext = b"secret-opus-frame-48khz";
        let (ep, mut sealed_voice) = tx_cipher
            .encrypt_voice_payload(&sender, 7, plaintext)
            .expect("encrypt voice");
        assert_eq!(ep, 1);
        assert_ne!(&sealed_voice[..], plaintext);
        assert_eq!(
            rx_cipher
                .decrypt_voice_payload(&sender, 7, &sealed_voice)
                .unwrap(),
            (1, plaintext.to_vec())
        );
        // Wrong sender AAD
        assert!(
            rx_cipher
                .decrypt_voice_payload(&other, 7, &sealed_voice)
                .is_err()
        );
        // Wrong sequence AAD
        assert!(
            rx_cipher
                .decrypt_voice_payload(&sender, 8, &sealed_voice)
                .is_err()
        );
        // Flip last byte (tag tamper)
        *sealed_voice.last_mut().unwrap() ^= 0x01;
        assert!(
            rx_cipher
                .decrypt_voice_payload(&sender, 7, &sealed_voice)
                .is_err()
        );

        // Video GoP round-trip + wrong epoch after rotation (kicked peer lockout).
        let video_plain = b"annex-b-idr-slice-4k60";
        let sealed_video = tx_cipher
            .encrypt_video_payload(&sender, 42, 0, video_plain)
            .expect("encrypt video");
        assert_eq!(
            rx_cipher
                .decrypt_video_payload(&sender, 42, 0, &sealed_video)
                .unwrap(),
            (1, video_plain.to_vec())
        );

        // Rotate both peers to epoch 2 -> epoch 1 ciphertext MUST fail on receiver.
        rx_cipher.rotate_to_epoch(2, key_e2);
        assert!(
            rx_cipher
                .decrypt_video_payload(&sender, 42, 0, &sealed_video)
                .is_err()
        );
        // Plaintext without envelope is rejected when required.
        assert!(
            rx_cipher
                .decrypt_video_payload(&sender, 42, 0, video_plain)
                .is_err()
        );
        // Debug impl never leaks raw key bytes.
        let dbg = format!("{rx_cipher:?}");
        assert!(!dbg.contains("34, 34"));
    }

    #[tokio::test]
    async fn oversized_voice_datagram_and_video_frame_are_rejected_cleanly() {
        // 1. Oversized voice datagram rejected before decoding.
        let oversized_dg = vec![0xaa; MAX_VOICE_DATAGRAM_BYTES + 1];
        assert!(
            decode_bounded_voice_datagram(&oversized_dg).is_err(),
            "oversized voice datagram must be rejected"
        );

        let cfg = IrohMediaConfig {
            use_relays: false,
            gop_ttl: DEFAULT_GOP_TTL,
        };
        let sender = IrohMediaTransport::start(rand_secret(), cfg.clone())
            .await
            .expect("sender");
        let receiver = IrohMediaTransport::start(rand_secret(), cfg)
            .await
            .expect("receiver");
        let mut rx_events = receiver.take_event_rx().unwrap();

        let rx_pid = sender
            .connect_peer(receiver.endpoint_addr())
            .await
            .expect("connect");

        // 2. Oversized outbound voice datagram rejected cleanly.
        let big_pkt = VoiceDatagramPacket {
            version: truongchat_protocol::VOICE_DATAGRAM_VERSION,
            flags: 0,
            sequence: 1,
            timestamp_samples: 0,
            epoch_id: 1,
            sender_ssrc: 42,
            opus_payload: vec![0x11; MAX_VOICE_DATAGRAM_BYTES],
        };
        assert!(sender.send_voice_datagram(&rx_pid, &big_pkt).await.is_err());

        // 3. Oversized outbound video frame rejected cleanly.
        let big_frame = EncodedVideoFrame {
            track_rung: StreamQualityRung::Primary4k60,
            gop_id: 1,
            frame_index: 0,
            is_keyframe: true,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            pts_us: 0,
            data: vec![0x22; MAX_VIDEO_FRAME_BYTES + 1],
        };
        assert!(sender.send_video_frame(&rx_pid, &big_frame).await.is_err());

        // 4. Malicious peer claiming a >4 MiB GoP frame length prefix on the wire is rejected
        //    before allocating or emitting VideoFrame!
        let conn = sender.peer_connection(&rx_pid).expect("conn");
        let mut uni = conn.open_uni().await.expect("open_uni");
        uni.write_all(&[MediaStreamKind::VideoGop as u8])
            .await
            .expect("write kind");
        let header = GopStreamHeader {
            gop_id: 7,
            rung: StreamQualityRung::Primary4k60,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            ttl_ms: 500,
        };
        write_lp_postcard(&mut uni, &header).await.expect("header");
        let bad_len = ((MAX_VIDEO_FRAME_BYTES + 1024) as u32).to_le_bytes();
        uni.write_all(&bad_len).await.expect("write bad len");
        let _ = uni.finish();

        let mut saw_video_frame = false;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(50), rx_events.recv()).await {
                Ok(Some(ReceivedMediaEvent::VideoFrame { .. })) => {
                    saw_video_frame = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(
            !saw_video_frame,
            "malicious >4 MiB video frame length prefix must never emit VideoFrame"
        );

        let _ = sender.shutdown().await;
        let _ = receiver.shutdown().await;
    }

    #[tokio::test]
    async fn active_gops_evicted_on_connection_close_and_revoke() {
        let cfg = IrohMediaConfig {
            use_relays: false,
            gop_ttl: DEFAULT_GOP_TTL,
        };
        let sender = IrohMediaTransport::start(rand_secret(), cfg.clone())
            .await
            .expect("sender");
        let receiver = IrohMediaTransport::start(rand_secret(), cfg)
            .await
            .expect("receiver");
        let rx_pid = sender
            .connect_peer(receiver.endpoint_addr())
            .await
            .expect("connect");

        let frame = EncodedVideoFrame {
            track_rung: StreamQualityRung::Primary4k60,
            gop_id: 1,
            frame_index: 0,
            is_keyframe: true,
            codec: VideoCodec::H264,
            width: 1280,
            height: 720,
            pts_us: 0,
            data: vec![0x42; 64],
        };
        sender
            .send_video_frame(&rx_pid, &frame)
            .await
            .expect("send frame");
        assert_eq!(sender.active_gop_count().await, 1);

        // Natural peer disconnect must evict BOTH cached connection and active_gops entry.
        let conn = sender.peer_connection(&rx_pid).unwrap();
        conn.close(VarInt::from_u32(0), b"peer disconnected");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline
            && (sender.cached_peer_count() > 0 || sender.active_gop_count().await > 0)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(sender.cached_peer_count(), 0);
        assert_eq!(sender.active_gop_count().await, 0);

        let _ = sender.shutdown().await;
        let _ = receiver.shutdown().await;
    }
}
