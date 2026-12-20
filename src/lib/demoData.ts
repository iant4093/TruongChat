import type {
  AttachmentMeta,
  BlobTransferProgress,
  ChannelMeta,
  ChatMessage,
  CustomEmote,
  DaemonStatus,
  GroupSummary,
  LocalIdentitySummary,
  MemberRecord,
  PeerNetworkMetrics,
  VoicePresenceSnapshot,
} from '../types/ipc';

const NOW = Date.now();
const min = 60_000;
const hr = 60 * min;

const hex = (seed: string, len = 64) => {
  let out = '';
  for (let i = 0; i < len; i += 1) {
    const code = (seed.charCodeAt(i % seed.length) * 31 + i * 17) % 16;
    out += code.toString(16);
  }
  return out;
};

export const DEMO_PEERS = {
  ian: hex('ian-ed25519-local'),
  maya: hex('maya-chen-peer'),
  dev: hex('devon-k-peer'),
  sora: hex('sora-t-peer'),
  theo: hex('theo-m-peer'),
  nina: hex('nina-p-peer'),
  eli: hex('eli-r-peer'),
  jade: hex('jade-l-peer'),
  omar: hex('omar-b-peer'),
  kai: hex('kai-w-peer'),
} as const;

export const DEMO_LOCAL_IDENTITY: LocalIdentitySummary = {
  peer_id: DEMO_PEERS.ian,
  device_id: 'dev-mac-studio-01',
  x25519_pubkey: hex('ian-x25519-local'),
  profile: {
    display_name: 'Ian Truong',
    status: 'Online',
    status_text: 'Shipping Phase 1 P2P workspace',
    avatar_blob: null,
    banner_blob: null,
    group_nicknames: {},
  },
  devices: [
    {
      device_id: 'dev-mac-studio-01',
      device_name: 'MacBook Pro (M4 Max)',
      platform: 'macOS 15',
      ed25519_pubkey: DEMO_PEERS.ian,
      x25519_pubkey: hex('ian-x25519-local'),
      added_at_ms: NOW - 14 * 24 * hr,
      last_seen_ms: NOW,
      revoked: false,
      owner_signature: hex('sig-mac-device', 128),
    },
    {
      device_id: 'dev-win-rig-02',
      device_name: 'Workstation RTX 5090',
      platform: 'Windows 11 x64',
      ed25519_pubkey: hex('ian-win-ed25519'),
      x25519_pubkey: hex('ian-win-x25519'),
      added_at_ms: NOW - 5 * 24 * hr,
      last_seen_ms: NOW - 2 * hr,
      revoked: false,
      owner_signature: hex('sig-win-device', 128),
    },
  ],
};

export const DEMO_STATUS: DaemonStatus = {
  running: true,
  protocol_version: 1,
  peer_id: DEMO_PEERS.ian,
  device_id: 'dev-mac-studio-01',
  health: 'DirectMesh',
  connected_peers: 7,
  active_groups: 3,
  uptime_secs: 4920,
  relay_url: 'https://relay.iroh.network',
};

export const DEMO_GROUPS: GroupSummary[] = [
  {
    id: 'grp-lab',
    name: 'Studio Lab',
    description: 'Nightly builds, 4K60 screen-share tests, and audio tuning.',
    icon_blob: null,
    current_epoch: 4,
    member_count: 6,
    unread_count: 2,
    mention_count: 1,
    created_at_ms: NOW - 45 * 24 * hr,
  },
  {
    id: 'grp-crew',
    name: 'Weekend Crew',
    description: 'Co-op nights, watch parties, and clips (full 10/10 room).',
    icon_blob: null,
    current_epoch: 9,
    member_count: 10,
    unread_count: 5,
    mention_count: 0,
    created_at_ms: NOW - 120 * 24 * hr,
  },
  {
    id: 'grp-arch',
    name: 'Rust & QUIC',
    description: 'Zero-server protocols, MoQ GoP streams, and CRDT benchmarks.',
    icon_blob: null,
    current_epoch: 2,
    member_count: 4,
    unread_count: 0,
    mention_count: 0,
    created_at_ms: NOW - 21 * 24 * hr,
  },
];

export const DEMO_CHANNELS: Record<string, ChannelMeta[]> = {
  'grp-lab': [
    {
      id: 'ch-lab-general',
      group_id: 'grp-lab',
      name: 'general',
      topic: 'Direct P2P mesh · monthly encrypted shards',
      kind: 'Text',
      position: 0,
      created_at_ms: NOW - 45 * 24 * hr,
      archived: false,
    },
    {
      id: 'ch-lab-clips',
      group_id: 'grp-lab',
      name: 'clips-and-builds',
      topic: 'Drop BLAKE3-verified recordings & test installers',
      kind: 'Text',
      position: 1,
      created_at_ms: NOW - 40 * 24 * hr,
      archived: false,
    },
    {
      id: 'ch-lab-notes',
      group_id: 'grp-lab',
      name: 'protocol-notes',
      topic: 'iroh-gossip + Loro CRDT sync traces',
      kind: 'Text',
      position: 2,
      created_at_ms: NOW - 30 * 24 * hr,
      archived: false,
    },
    {
      id: 'vc-lab-lounge',
      group_id: 'grp-lab',
      name: 'Pairing Stage',
      topic: '4K60 AV1 low-latency screen share',
      kind: 'Voice',
      position: 3,
      created_at_ms: NOW - 45 * 24 * hr,
      archived: false,
    },
    {
      id: 'vc-lab-quiet',
      group_id: 'grp-lab',
      name: 'Focus Room',
      topic: 'Optional RNNoise push-to-talk',
      kind: 'Voice',
      position: 4,
      created_at_ms: NOW - 38 * 24 * hr,
      archived: false,
    },
  ],
  'grp-crew': [
    {
      id: 'ch-crew-general',
      group_id: 'grp-crew',
      name: 'general',
      topic: '10/10 full crew chat',
      kind: 'Text',
      position: 0,
      created_at_ms: NOW - 120 * 24 * hr,
      archived: false,
    },
    {
      id: 'ch-crew-watch',
      group_id: 'grp-crew',
      name: 'watch-party',
      topic: 'HDR→SDR tonemapped streams',
      kind: 'Text',
      position: 1,
      created_at_ms: NOW - 110 * 24 * hr,
      archived: false,
    },
    {
      id: 'vc-crew-couch',
      group_id: 'grp-crew',
      name: 'Living Room',
      topic: 'Everyone hangs out here',
      kind: 'Voice',
      position: 2,
      created_at_ms: NOW - 120 * 24 * hr,
      archived: false,
    },
  ],
  'grp-arch': [
    {
      id: 'ch-arch-general',
      group_id: 'grp-arch',
      name: 'general',
      topic: 'QUIC datagrams & congestion control',
      kind: 'Text',
      position: 0,
      created_at_ms: NOW - 21 * 24 * hr,
      archived: false,
    },
    {
      id: 'vc-arch-review',
      group_id: 'grp-arch',
      name: 'Whiteboard',
      topic: 'Code & profiling reviews',
      kind: 'Voice',
      position: 1,
      created_at_ms: NOW - 21 * 24 * hr,
      archived: false,
    },
  ],
};

function makeMember(
  peer_id: string,
  name: string,
  role: MemberRecord['role'],
  status: MemberRecord['profile']['status'],
  status_text: string | null,
  seed: string,
  joinedAgoDays: number,
): MemberRecord {
  return {
    peer_id,
    x25519_pubkey: hex(`x25519-${seed}`),
    role,
    profile: {
      display_name: name,
      status,
      status_text,
      avatar_blob: null,
      banner_blob: null,
      group_nicknames: {},
    },
    joined_at_ms: NOW - joinedAgoDays * 24 * hr,
    revoked: false,
    revoked_at_ms: null,
    devices: [
      {
        device_id: `dev-${seed}`,
        device_name: `${name.split(' ')[0]}'s Desktop`,
        platform: joinedAgoDays % 2 === 0 ? 'macOS 15' : 'Windows 11',
        ed25519_pubkey: peer_id,
        x25519_pubkey: hex(`x25519-${seed}`),
        added_at_ms: NOW - joinedAgoDays * 24 * hr,
        last_seen_ms: status === 'Offline' ? NOW - 8 * hr : NOW,
        revoked: false,
        owner_signature: hex(`sig-${seed}`, 128),
      },
    ],
  };
}

export const DEMO_MEMBERS: Record<string, MemberRecord[]> = {
  'grp-lab': [
    makeMember(DEMO_PEERS.ian, 'Ian Truong', 'Owner', 'Online', 'Shipping Phase 1', 'ian', 45),
    makeMember(DEMO_PEERS.maya, 'Maya Chen', 'Admin', 'Online', 'Streaming 4K60 test', 'maya', 42),
    makeMember(DEMO_PEERS.dev, 'Devon Park', 'Moderator', 'Online', 'Tuning RNNoise threshold', 'dev', 39),
    makeMember(DEMO_PEERS.sora, 'Sora Tanaka', 'Member', 'Idle', 'Away for coffee', 'sora', 30),
    makeMember(DEMO_PEERS.theo, 'Theo Morales', 'Member', 'DoNotDisturb', 'Benchmarking NVENC', 'theo', 22),
    makeMember(DEMO_PEERS.nina, 'Nina Patel', 'Member', 'Offline', null, 'nina', 14),
  ],
  'grp-crew': [
    makeMember(DEMO_PEERS.ian, 'Ian Truong', 'Admin', 'Online', null, 'ian', 120),
    makeMember(DEMO_PEERS.maya, 'Maya Chen', 'Owner', 'Online', 'In Living Room', 'maya', 120),
    makeMember(DEMO_PEERS.dev, 'Devon Park', 'Moderator', 'Online', null, 'dev', 110),
    makeMember(DEMO_PEERS.sora, 'Sora Tanaka', 'Member', 'Online', null, 'sora', 100),
    makeMember(DEMO_PEERS.theo, 'Theo Morales', 'Member', 'Online', null, 'theo', 95),
    makeMember(DEMO_PEERS.nina, 'Nina Patel', 'Member', 'Idle', null, 'nina', 90),
    makeMember(DEMO_PEERS.eli, 'Eli Rivera', 'Member', 'Online', null, 'eli', 80),
    makeMember(DEMO_PEERS.jade, 'Jade Lin', 'Member', 'DoNotDisturb', 'Editing montage', 'jade', 70),
    makeMember(DEMO_PEERS.omar, 'Omar Brooks', 'Member', 'Offline', null, 'omar', 60),
    makeMember(DEMO_PEERS.kai, 'Kai Watanabe', 'Member', 'Offline', null, 'kai', 50),
  ],
  'grp-arch': [
    makeMember(DEMO_PEERS.ian, 'Ian Truong', 'Owner', 'Online', null, 'ian', 21),
    makeMember(DEMO_PEERS.theo, 'Theo Morales', 'Admin', 'Online', 'Profiling Loro', 'theo', 20),
    makeMember(DEMO_PEERS.dev, 'Devon Park', 'Member', 'Idle', null, 'dev', 18),
    makeMember(DEMO_PEERS.eli, 'Eli Rivera', 'Member', 'Offline', null, 'eli', 12),
  ],
};

export const DEMO_EMOTES: Record<string, CustomEmote[]> = {
  'grp-lab': [
    {
      id: 'em-shipit',
      group_id: 'grp-lab',
      name: 'shipit',
      blob_hash: hex('emote-shipit'),
      animated: false,
      mime_type: 'image/png',
      uploader_id: DEMO_PEERS.ian,
      created_at_ms: NOW - 10 * 24 * hr,
    },
    {
      id: 'em-4k60',
      group_id: 'grp-lab',
      name: 'live4k60',
      blob_hash: hex('emote-4k60'),
      animated: true,
      mime_type: 'image/webp',
      uploader_id: DEMO_PEERS.maya,
      created_at_ms: NOW - 8 * 24 * hr,
    },
    {
      id: 'em-mesh',
      group_id: 'grp-lab',
      name: 'mesh_ok',
      blob_hash: hex('emote-mesh'),
      animated: false,
      mime_type: 'image/png',
      uploader_id: DEMO_PEERS.dev,
      created_at_ms: NOW - 5 * 24 * hr,
    },
  ],
  'grp-crew': [
    {
      id: 'em-gg',
      group_id: 'grp-crew',
      name: 'gg_ez',
      blob_hash: hex('emote-gg'),
      animated: false,
      mime_type: 'image/png',
      uploader_id: DEMO_PEERS.maya,
      created_at_ms: NOW - 50 * 24 * hr,
    },
  ],
  'grp-arch': [],
};

const clipAttachment: AttachmentMeta = {
  blob_hash: hex('clip-av1-4k60-hdr'),
  filename: 'mesh_screen_share_4k60_hdr.mp4',
  mime_type: 'video/mp4',
  size_bytes: 48_720_192,
  width: 3840,
  height: 2160,
  blurhash: 'L6PZfSi_.AyE_3t7t7R**0o#DgR4',
  thumb_blob_hash: hex('clip-thumb'),
  seeder_count: 3,
};

const offlineAttachment: AttachmentMeta = {
  blob_hash: hex('nina-audio-capture-wav'),
  filename: 'bt_hfp_echo_repro.wav',
  mime_type: 'audio/wav',
  size_bytes: 12_451_840,
  width: null,
  height: null,
  blurhash: null,
  thumb_blob_hash: null,
  seeder_count: 0,
};

export const DEMO_BLOB_TRANSFERS: Record<string, BlobTransferProgress> = {
  [clipAttachment.blob_hash]: {
    blob_hash: clipAttachment.blob_hash,
    filename: clipAttachment.filename,
    direction: 'Download',
    state: 'Transferring',
    bytes_transferred: 31_668_000,
    total_bytes: clipAttachment.size_bytes,
    seeder_count: 3,
    error: null,
  },
  [offlineAttachment.blob_hash]: {
    blob_hash: offlineAttachment.blob_hash,
    filename: offlineAttachment.filename,
    direction: 'Download',
    state: 'Unavailable',
    bytes_transferred: 0,
    total_bytes: offlineAttachment.size_bytes,
    seeder_count: 0,
    error: null,
  },
};

export const DEMO_MESSAGES: Record<string, ChatMessage[]> = {
  'ch-lab-general': [
    {
      id: 'msg-1',
      group_id: 'grp-lab',
      channel_id: 'ch-lab-general',
      author_id: DEMO_PEERS.maya,
      timestamp_ms: NOW - 4 * hr,
      content:
        'Welcome to **Studio Lab** — zero central servers, full end-to-end encrypted monthly shards. :shipit:\n> Tip: Use `Cmd/Ctrl+F` to run local SQLite **FTS5** search directly against decrypted history.',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [],
      link_preview: null,
      reactions: [
        { emoji: '🔥', emote_id: null, reactors: [DEMO_PEERS.ian, DEMO_PEERS.dev, DEMO_PEERS.sora] },
        { emoji: ':mesh_ok:', emote_id: 'em-mesh', reactors: [DEMO_PEERS.ian] },
      ],
      pinned: true,
    },
    {
      id: 'msg-2',
      group_id: 'grp-lab',
      channel_id: 'ch-lab-general',
      author_id: DEMO_PEERS.dev,
      timestamp_ms: NOW - 3 * hr,
      content:
        'Direct hole-punch succeeded across both macOS and Windows NATs. Here is the quick check I ran:\n```rust\nlet health = daemon.connection_health();\nassert_eq!(health, ConnectionHealth::DirectMesh);\nprintln!("connected peers: {}", daemon.peer_count());\n```',
      edited_at_ms: NOW - 170 * min,
      deleted: false,
      reply_to: 'msg-1',
      attachments: [],
      link_preview: null,
      reactions: [{ emoji: '🚀', emote_id: null, reactors: [DEMO_PEERS.maya, DEMO_PEERS.ian] }],
      pinned: false,
    },
    {
      id: 'msg-3',
      group_id: 'grp-lab',
      channel_id: 'ch-lab-general',
      author_id: DEMO_PEERS.nina,
      timestamp_ms: NOW - 95 * min,
      content:
        'Captured the Bluetooth HFP sample-rate drop repro before heading offline. Leaving it queued in the swarm:',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [offlineAttachment],
      link_preview: null,
      reactions: [],
      pinned: false,
    },
    {
      id: 'msg-4',
      group_id: 'grp-lab',
      channel_id: 'ch-lab-general',
      author_id: DEMO_PEERS.maya,
      timestamp_ms: NOW - 28 * min,
      content:
        'Streaming **Pairing Stage** at 4K60 AV1 right now :live4k60: — @Ian check the motion clarity on this capture and the spec link below:\nhttps://iroh.computer/docs',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [clipAttachment],
      link_preview: {
        url: 'https://iroh.computer/docs',
        title: 'iroh Documentation — Peer-to-peer QUIC networking',
        description:
          'Sender-embedded preview only: receivers never make outbound HTTP requests to fetch link metadata.',
        site_name: 'iroh.computer',
        thumb_data_url: null,
      },
      reactions: [{ emoji: '👀', emote_id: null, reactors: [DEMO_PEERS.ian, DEMO_PEERS.theo] }],
      pinned: true,
    },
    {
      id: 'msg-5',
      group_id: 'grp-lab',
      channel_id: 'ch-lab-general',
      author_id: DEMO_PEERS.theo,
      timestamp_ms: NOW - 8 * min,
      content:
        'Remember: our invite tickets look like `truongchat://invite/v1/...` and expire cleanly after the TTL window. No permanent open server links.',
      edited_at_ms: null,
      deleted: false,
      reply_to: 'msg-4',
      attachments: [],
      link_preview: null,
      reactions: [{ emoji: '✅', emote_id: null, reactors: [DEMO_PEERS.maya] }],
      pinned: false,
    },
  ],
  'ch-lab-clips': [
    {
      id: 'msg-clips-1',
      group_id: 'grp-lab',
      channel_id: 'ch-lab-clips',
      author_id: DEMO_PEERS.maya,
      timestamp_ms: NOW - 55 * min,
      content: 'Fresh AV1 4K60 HDR capture from M4 Max VideoToolbox encoder:',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [clipAttachment],
      link_preview: null,
      reactions: [{ emoji: '🎬', emote_id: null, reactors: [DEMO_PEERS.dev] }],
      pinned: false,
    },
  ],
  'ch-lab-notes': [
    {
      id: 'msg-notes-1',
      group_id: 'grp-lab',
      channel_id: 'ch-lab-notes',
      author_id: DEMO_PEERS.dev,
      timestamp_ms: NOW - 2 * hr,
      content:
        '- Monthly shards rotate on UTC `YYYY-MM` boundary\n- Epoch keys re-wrap via X25519 on member revoke\n- Attachments use content-addressed BLAKE3 hashes',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [],
      link_preview: null,
      reactions: [],
      pinned: true,
    },
  ],
  'ch-crew-general': [
    {
      id: 'msg-crew-1',
      group_id: 'grp-crew',
      channel_id: 'ch-crew-general',
      author_id: DEMO_PEERS.maya,
      timestamp_ms: NOW - 1 * hr,
      content: 'Full house tonight — **10/10** members in Weekend Crew. Starting watch party in 15!',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [],
      link_preview: null,
      reactions: [{ emoji: '🍿', emote_id: null, reactors: [DEMO_PEERS.sora, DEMO_PEERS.eli, DEMO_PEERS.jade] }],
      pinned: true,
    },
  ],
  'ch-arch-general': [
    {
      id: 'msg-arch-1',
      group_id: 'grp-arch',
      channel_id: 'ch-arch-general',
      author_id: DEMO_PEERS.theo,
      timestamp_ms: NOW - 3 * hr,
      content:
        'Unidirectional GoP streams with `RESET_STREAM` cut recovery latency way below TCP head-of-line blocking.',
      edited_at_ms: null,
      deleted: false,
      reply_to: null,
      attachments: [],
      link_preview: null,
      reactions: [],
      pinned: false,
    },
  ],
};

export const DEMO_VOICE_PRESENCE: Record<string, VoicePresenceSnapshot[]> = {
  'grp-lab': [
    {
      group_id: 'grp-lab',
      channel_id: 'vc-lab-lounge',
      participants: [
        {
          peer_id: DEMO_PEERS.maya,
          channel_id: 'vc-lab-lounge',
          muted: false,
          deafened: false,
          speaking: true,
          screen_sharing: true,
          screen_fps: 60,
          screen_resolution: '3840x2160',
          joined_at_ms: NOW - 42 * min,
        },
        {
          peer_id: DEMO_PEERS.dev,
          channel_id: 'vc-lab-lounge',
          muted: true,
          deafened: false,
          speaking: false,
          screen_sharing: false,
          screen_fps: null,
          screen_resolution: null,
          joined_at_ms: NOW - 19 * min,
        },
      ],
      active_screen_sharer: DEMO_PEERS.maya,
      loopback_ws_url: null,
      loopback_ws_token: null,
    },
  ],
  'grp-crew': [
    {
      group_id: 'grp-crew',
      channel_id: 'vc-crew-couch',
      participants: [
        {
          peer_id: DEMO_PEERS.eli,
          channel_id: 'vc-crew-couch',
          muted: false,
          deafened: false,
          speaking: false,
          screen_sharing: false,
          screen_fps: null,
          screen_resolution: null,
          joined_at_ms: NOW - 14 * min,
        },
      ],
      active_screen_sharer: null,
      loopback_ws_url: null,
      loopback_ws_token: null,
    },
  ],
  'grp-arch': [],
};

export const DEMO_PEER_METRICS: Record<string, PeerNetworkMetrics[]> = {
  'grp-lab': [
    {
      peer_id: DEMO_PEERS.maya,
      direct: true,
      rtt_ms: 14,
      packet_loss_pct: 0.0,
      audio_bitrate_kbps: 96,
      video_bitrate_kbps: 18_400,
    },
    {
      peer_id: DEMO_PEERS.dev,
      direct: true,
      rtt_ms: 21,
      packet_loss_pct: 0.1,
      audio_bitrate_kbps: 64,
      video_bitrate_kbps: 0,
    },
    {
      peer_id: DEMO_PEERS.sora,
      direct: false,
      rtt_ms: 58,
      packet_loss_pct: 0.4,
      audio_bitrate_kbps: 0,
      video_bitrate_kbps: 0,
    },
    {
      peer_id: DEMO_PEERS.theo,
      direct: true,
      rtt_ms: 33,
      packet_loss_pct: 0.0,
      audio_bitrate_kbps: 0,
      video_bitrate_kbps: 0,
    },
  ],
  'grp-crew': [
    {
      peer_id: DEMO_PEERS.eli,
      direct: true,
      rtt_ms: 19,
      packet_loss_pct: 0.0,
      audio_bitrate_kbps: 64,
      video_bitrate_kbps: 0,
    },
  ],
  'grp-arch': [
    {
      peer_id: DEMO_PEERS.theo,
      direct: true,
      rtt_ms: 31,
      packet_loss_pct: 0.0,
      audio_bitrate_kbps: 0,
      video_bitrate_kbps: 0,
    },
  ],
};
