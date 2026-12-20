//! `P2pNode` wrapping `iroh::Endpoint`, `iroh_gossip::net::Gossip`, `iroh_blobs` (`BlobManager`),
//! `MemoryLookup`, `SyncProtocolHandler` (`/truongchat/sync/1`), and `iroh::protocol::Router`.

use std::net::SocketAddr;
use std::sync::Arc;

use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey};
use iroh_blobs::BlobsProtocol;
use iroh_gossip::Gossip;
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc};
use truongchat_media_transport::{
    IrohMediaConfig, IrohMediaProtocol, IrohMediaTransport, MEDIA_ALPN, MediaEpochCipher,
    PeerAccessControl,
};
use truongchat_protocol::{BootstrapPeer, DaemonEvent, GroupId, PeerId, SignedCapability};
use truongchat_state_crdt::{KnownPeerRecord, LocalIdentity, StateStore};

use crate::NetP2pError;
use crate::blobs::{AuthorizedBlobsHandler, BlobManager, BlobStoreConfig};
use crate::sync::{SYNC_ALPN, SyncProtocolHandler};

/// Configuration for starting a [`P2pNode`].
#[derive(Debug, Clone)]
pub struct P2pConfig {
    /// Enable n0 DNS discovery & relay fallback (set `false` for fast offline loopback tests).
    pub use_relays: bool,
    /// Backing store for `iroh-blobs` (`Memory` for tests, `Disk` for production).
    pub blob_store: BlobStoreConfig,
    /// Application version string advertised in `VersionHandshake`.
    pub app_version: String,
}

impl Default for P2pConfig {
    fn default() -> Self {
        Self {
            use_relays: true,
            blob_store: BlobStoreConfig::Memory,
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

/// Converts a protocol [`PeerId`] (64-char hex Ed25519 public key) to an `iroh` [`EndpointId`].
pub fn peer_id_to_endpoint_id(peer_id: &PeerId) -> Result<EndpointId, NetP2pError> {
    let bytes = peer_id.to_bytes()?;
    EndpointId::from_bytes(&bytes)
        .map_err(|e| NetP2pError::Transport(format!("invalid endpoint id: {e}")))
}

/// Converts an `iroh` [`EndpointId`] back into a TruongChat [`PeerId`].
pub fn endpoint_id_to_peer_id(endpoint_id: &EndpointId) -> PeerId {
    PeerId::from_bytes(*endpoint_id.as_bytes())
}

/// Converts a reachable [`EndpointAddr`] into a persisted [`KnownPeerRecord`].
pub fn endpoint_addr_to_known_peer(
    group_id: GroupId,
    addr: &EndpointAddr,
    last_seen_ms: u64,
) -> KnownPeerRecord {
    KnownPeerRecord {
        group_id,
        peer_id: endpoint_id_to_peer_id(&addr.id),
        relay_url: addr.relay_urls().next().map(ToString::to_string),
        direct_addrs: addr.ip_addrs().map(ToString::to_string).collect(),
        last_seen_ms,
    }
}

/// Converts a persisted [`KnownPeerRecord`] into a [`BootstrapPeer`] hint.
pub fn known_peer_to_bootstrap_peer(record: &KnownPeerRecord) -> BootstrapPeer {
    BootstrapPeer {
        peer_id: record.peer_id.clone(),
        relay_url: record.relay_url.clone(),
        direct_addrs: record.direct_addrs.clone(),
    }
}

/// Converts a persisted [`KnownPeerRecord`] directly into an `iroh` [`EndpointAddr`].
pub fn known_peer_to_endpoint_addr(record: &KnownPeerRecord) -> Option<EndpointAddr> {
    let id = peer_id_to_endpoint_id(&record.peer_id).ok()?;
    let mut addr = EndpointAddr::new(id);
    if let Some(relay_str) = &record.relay_url
        && let Ok(url) = relay_str.parse::<RelayUrl>()
    {
        addr = addr.with_relay_url(url);
    }
    for sock_str in &record.direct_addrs {
        if let Ok(sock) = sock_str.parse::<SocketAddr>() {
            addr = addr.with_ip_addr(sock);
        }
    }
    Some(addr)
}

type AdmittedCapReceiver = mpsc::UnboundedReceiver<(GroupId, SignedCapability)>;

/// Active `iroh` networking node hosting QUIC transport, gossip, blobs, and `/truongchat/sync/1`.
#[derive(Clone)]
pub struct P2pNode {
    endpoint: Endpoint,
    memory_lookup: MemoryLookup,
    gossip: Gossip,
    blobs: BlobManager,
    router: Router,
    app_version: String,
    admitted_cap_rx: Arc<Mutex<Option<AdmittedCapReceiver>>>,
}

impl P2pNode {
    /// Starts a new [`P2pNode`] using the Ed25519 secret key from `identity`.
    pub async fn start(
        identity: &LocalIdentity,
        config: P2pConfig,
        state_store: Arc<StateStore>,
        events: broadcast::Sender<DaemonEvent>,
    ) -> Result<Self, NetP2pError> {
        Self::start_inner(identity, config, state_store, events, None).await
    }

    /// Starts a [`P2pNode`] that additionally registers an [`IrohMediaProtocol`] handler
    /// (`/truongchat/media/1`) on the exact same `iroh::protocol::Router` and NAT hole-punched
    /// `iroh::Endpoint` as gossip, blobs, and `/truongchat/sync/1`.
    pub async fn start_with_media(
        identity: &LocalIdentity,
        config: P2pConfig,
        state_store: Arc<StateStore>,
        events: broadcast::Sender<DaemonEvent>,
        media_protocol: IrohMediaProtocol,
    ) -> Result<Self, NetP2pError> {
        Self::start_inner(identity, config, state_store, events, Some(media_protocol)).await
    }

    /// Starts a [`P2pNode`] and an [`IrohMediaTransport`] sharing the exact same bound
    /// `iroh::Endpoint`, [`MemoryLookup`], and `iroh::protocol::Router`.
    pub async fn start_with_shared_media(
        identity: &LocalIdentity,
        config: P2pConfig,
        state_store: Arc<StateStore>,
        events: broadcast::Sender<DaemonEvent>,
        media_config: IrohMediaConfig,
        access: Arc<PeerAccessControl>,
        cipher: Arc<MediaEpochCipher>,
    ) -> Result<(Self, IrohMediaTransport), NetP2pError> {
        let (endpoint, memory_lookup) = bind_endpoint(identity, &config).await?;
        let (media_transport, media_proto) = IrohMediaTransport::from_shared_endpoint(
            endpoint.clone(),
            memory_lookup.clone(),
            media_config,
            access,
            cipher,
        );
        let node = Self::finish_start(
            endpoint,
            memory_lookup,
            identity,
            config,
            state_store,
            events,
            Some(media_proto),
        )
        .await?;
        Ok((node, media_transport))
    }

    async fn start_inner(
        identity: &LocalIdentity,
        config: P2pConfig,
        state_store: Arc<StateStore>,
        events: broadcast::Sender<DaemonEvent>,
        media_protocol: Option<IrohMediaProtocol>,
    ) -> Result<Self, NetP2pError> {
        let (endpoint, memory_lookup) = bind_endpoint(identity, &config).await?;
        Self::finish_start(
            endpoint,
            memory_lookup,
            identity,
            config,
            state_store,
            events,
            media_protocol,
        )
        .await
    }

    async fn finish_start(
        endpoint: Endpoint,
        memory_lookup: MemoryLookup,
        identity: &LocalIdentity,
        config: P2pConfig,
        state_store: Arc<StateStore>,
        events: broadcast::Sender<DaemonEvent>,
        media_protocol: Option<IrohMediaProtocol>,
    ) -> Result<Self, NetP2pError> {
        let gossip = Gossip::builder().spawn(endpoint.clone());
        let blobs = BlobManager::open(config.blob_store, &endpoint).await?;
        let blobs_proto = AuthorizedBlobsHandler::new(
            BlobsProtocol::new(blobs.store(), None),
            Arc::clone(&state_store),
        );
        let (cap_tx, cap_rx) = mpsc::unbounded_channel();
        let sync_handler = SyncProtocolHandler::new_with_cap_broadcaster(
            identity.clone(),
            state_store,
            config.app_version.clone(),
            events,
            Some(cap_tx),
        );

        let mut router_builder = Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .accept(iroh_blobs::ALPN, blobs_proto)
            .accept(SYNC_ALPN, sync_handler);
        if let Some(media_proto) = media_protocol {
            router_builder = router_builder.accept(MEDIA_ALPN, media_proto);
        }
        let router = router_builder.spawn();

        Ok(Self {
            endpoint,
            memory_lookup,
            gossip,
            blobs,
            router,
            app_version: config.app_version,
            admitted_cap_rx: Arc::new(Mutex::new(Some(cap_rx))),
        })
    }

    pub(crate) fn take_admitted_cap_rx(
        &self,
    ) -> Option<mpsc::UnboundedReceiver<(GroupId, SignedCapability)>> {
        self.admitted_cap_rx.lock().take()
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn memory_lookup(&self) -> &MemoryLookup {
        &self.memory_lookup
    }

    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    pub fn peer_id(&self) -> PeerId {
        endpoint_id_to_peer_id(&self.endpoint.id())
    }

    /// Current reachable [`EndpointAddr`] (direct sockets + optional relay URL).
    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Builds a [`BootstrapPeer`] hint advertising this node for `InviteTicket`s.
    pub fn local_bootstrap_peer(&self) -> BootstrapPeer {
        let addr = self.endpoint.addr();
        let relay_url = addr.relay_urls().next().map(ToString::to_string);
        let direct_addrs = addr.ip_addrs().map(ToString::to_string).collect();
        BootstrapPeer {
            peer_id: self.peer_id(),
            relay_url,
            direct_addrs,
        }
    }

    /// Registers a peer's [`EndpointAddr`] in the local [`MemoryLookup`] table for direct dialing.
    pub fn add_peer_addr(&self, addr: EndpointAddr) {
        self.memory_lookup.add_endpoint_info(addr);
    }

    /// Populates [`MemoryLookup`] from [`BootstrapPeer`] hints inside an [`truongchat_protocol::InviteTicket`].
    pub fn add_bootstrap_peers(&self, peers: &[BootstrapPeer]) -> Vec<EndpointAddr> {
        let mut addrs = Vec::with_capacity(peers.len());
        for peer in peers {
            let Ok(id) = peer_id_to_endpoint_id(&peer.peer_id) else {
                continue;
            };
            let mut addr = EndpointAddr::new(id);
            if let Some(relay_str) = &peer.relay_url
                && let Ok(url) = relay_str.parse::<RelayUrl>()
            {
                addr = addr.with_relay_url(url);
            }
            for sock_str in &peer.direct_addrs {
                if let Ok(sock) = sock_str.parse::<SocketAddr>() {
                    addr = addr.with_ip_addr(sock);
                }
            }
            self.memory_lookup.add_endpoint_info(addr.clone());
            addrs.push(addr);
        }
        addrs
    }

    pub fn gossip(&self) -> &Gossip {
        &self.gossip
    }

    pub fn blobs(&self) -> &BlobManager {
        &self.blobs
    }

    pub fn app_version(&self) -> &str {
        &self.app_version
    }

    /// Cleanly shuts down the protocol router, blob store actor, and closes the QUIC endpoint.
    pub async fn shutdown(&self) -> Result<(), NetP2pError> {
        let router_res = self
            .router
            .shutdown()
            .await
            .map_err(|e| NetP2pError::Transport(format!("router shutdown: {e}")));
        self.blobs.shutdown().await;
        router_res
    }
}

async fn bind_endpoint(
    identity: &LocalIdentity,
    config: &P2pConfig,
) -> Result<(Endpoint, MemoryLookup), NetP2pError> {
    let secret_key = SecretKey::from_bytes(&identity.ed25519_seed());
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
        .map_err(|e| NetP2pError::Transport(format!("endpoint bind failed: {e}")))?;
    Ok((endpoint, memory_lookup))
}
