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
use tokio::sync::mpsc;
use truongchat_protocol::{
    EncodedVideoFrame, PeerId, RelayTelemetry, RelayTreeSnapshot, StreamQualityRung,
    StreamStatsSnapshot, VideoCodec, VoiceDatagramPacket,
};

use crate::transport::{
    DEFAULT_GOP_TTL, GopStreamHeader, MEDIA_ALPN, MediaControlMessage, MediaStreamKind,
    MediaTransport, MediaTransportError, RESET_CODE_GOP_TTL_EXPIRED, RESET_CODE_TRACK_SUPERSEDED,
    ScreenShareAudioFrame, TransportFuture, priority,
};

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
    let bytes = Bytes::from(packet.encode_datagram());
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

async fn read_lp_bytes(stream: &mut RecvStream) -> Result<Option<Vec<u8>>, MediaTransportError> {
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
    if len > 64 * 1024 * 1024 {
        return Err(MediaTransportError::Codec(format!(
            "incoming frame length {len} exceeds 64 MiB safety cap"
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

/// Incoming `/truongchat/media/1` protocol handler spawning datagram and uni-stream readers.
#[derive(Clone, Debug)]
pub struct IrohMediaProtocol {
    events: mpsc::UnboundedSender<ReceivedMediaEvent>,
    peers: Arc<RwLock<HashMap<PeerId, Connection>>>,
}

impl ProtocolHandler for IrohMediaProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer_id = endpoint_id_to_peer_id(&connection.remote_id());
        self.peers
            .write()
            .insert(peer_id.clone(), connection.clone());

        spawn_connection_readers(peer_id, connection, self.events.clone());
        Ok(())
    }
}

fn spawn_connection_readers(
    peer_id: PeerId,
    connection: Connection,
    events: mpsc::UnboundedSender<ReceivedMediaEvent>,
) {
    // Priority 0: unreliable QUIC voice datagrams.
    let dg_conn = connection.clone();
    let dg_peer = peer_id.clone();
    let dg_tx = events.clone();
    tokio::spawn(async move {
        while let Ok(bytes) = dg_conn.read_datagram().await {
            if let Ok(packet) = VoiceDatagramPacket::decode_datagram(&bytes) {
                let _ = dg_tx.send(ReceivedMediaEvent::VoiceDatagram {
                    from: dg_peer.clone(),
                    packet,
                });
            }
        }
    });

    // Priorities 1-4: unidirectional streams demultiplexed by leading `MediaStreamKind` byte.
    let uni_conn = connection;
    let uni_peer = peer_id;
    let uni_tx = events;
    tokio::spawn(async move {
        while let Ok(mut recv) = uni_conn.accept_uni().await {
            let from = uni_peer.clone();
            let tx = uni_tx.clone();
            tokio::spawn(async move {
                let mut tag = [0u8; 1];
                if recv.read_exact(&mut tag).await.is_err() {
                    return;
                }
                match MediaStreamKind::from_u8(tag[0]) {
                    Some(MediaStreamKind::Control) => {
                        if let Ok(Some(bytes)) = read_lp_bytes(&mut recv).await
                            && let Ok(message) = postcard::from_bytes::<MediaControlMessage>(&bytes)
                        {
                            let _ = tx.send(ReceivedMediaEvent::ControlMessage { from, message });
                        }
                    }
                    Some(MediaStreamKind::ScreenShareAudio) => {
                        if let Ok(Some(bytes)) = read_lp_bytes(&mut recv).await
                            && let Ok(frame) = postcard::from_bytes::<ScreenShareAudioFrame>(&bytes)
                        {
                            let _ = tx.send(ReceivedMediaEvent::ScreenShareAudio { from, frame });
                        }
                    }
                    Some(MediaStreamKind::VideoGop) => {
                        let Ok(Some(header_bytes)) = read_lp_bytes(&mut recv).await else {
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
                            match read_lp_bytes(&mut recv).await {
                                Ok(Some(frame_bytes)) => {
                                    if let Ok(frame) =
                                        postcard::from_bytes::<EncodedVideoFrame>(&frame_bytes)
                                    {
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
    });
}

/// Concrete [`MediaTransport`] backed by `iroh 1.7.0` / `noq 1.7.0` over `/truongchat/media/1`.
pub struct IrohMediaTransport {
    endpoint: Endpoint,
    memory_lookup: MemoryLookup,
    router: Router,
    peers: Arc<RwLock<HashMap<PeerId, Connection>>>,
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
        let protocol = IrohMediaProtocol {
            events: events_tx.clone(),
            peers: peers.clone(),
        };
        let router = Router::builder(endpoint.clone())
            .accept(MEDIA_ALPN, protocol)
            .spawn();

        Ok(Self {
            endpoint,
            memory_lookup,
            router,
            peers,
            active_gops: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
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

    /// Connects directly to a peer over `/truongchat/media/1` and registers the connection.
    pub async fn connect_peer(&self, addr: EndpointAddr) -> Result<PeerId, MediaTransportError> {
        let peer_id = endpoint_id_to_peer_id(&addr.id);
        self.memory_lookup.add_endpoint_info(addr.clone());
        let connection = self
            .endpoint
            .connect(addr, MEDIA_ALPN)
            .await
            .map_err(|e| MediaTransportError::Stream(format!("iroh connect failed: {e}")))?;

        self.peers
            .write()
            .insert(peer_id.clone(), connection.clone());
        spawn_connection_readers(peer_id.clone(), connection, self.events_tx.clone());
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
                    opened_at: Instant::now(),
                    ttl,
                    stream,
                },
            );
        }

        let active = gops.get_mut(&key).expect("active GoP stream inserted");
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
        match tokio::time::timeout(remaining, write_lp_postcard(&mut active.stream, frame)).await {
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

    /// Gracefully shuts down the protocol router and QUIC endpoint.
    pub async fn shutdown(&self) -> Result<(), MediaTransportError> {
        self.router
            .shutdown()
            .await
            .map_err(|e| MediaTransportError::Stream(format!("router shutdown: {e}")))?;
        Ok(())
    }

    fn peer_connection(&self, peer_id: &PeerId) -> Result<Connection, MediaTransportError> {
        self.peers
            .read()
            .get(peer_id)
            .cloned()
            .ok_or_else(|| MediaTransportError::PeerNotConnected(peer_id.clone()))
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
            send_iroh_voice_datagram(&conn, &packet)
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
            write_lp_postcard(&mut stream, &frame).await?;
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
            let peer_ids: Vec<PeerId> = self.peers.read().keys().cloned().collect();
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
