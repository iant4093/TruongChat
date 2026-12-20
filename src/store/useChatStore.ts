import { create } from 'zustand';
import type {
  AttachmentMeta,
  AudioDeviceInfo,
  BlobTransferProgress,
  ChannelId,
  ChannelKind,
  ChannelMeta,
  ChatMessage,
  CustomEmote,
  DaemonEvent,
  DaemonStatus,
  GroupId,
  GroupSummary,
  LinkPreview,
  LocalIdentitySummary,
  MemberRecord,
  MemberRole,
  MessageId,
  PeerAudioLevel,
  PeerId,
  PeerNetworkMetrics,
  RelayTreeSnapshot,
  ScreenShareConfig,
  SearchResult,
  SoundboardClip,
  StorageQuotaConfig,
  StreamStatsSnapshot,
  VoiceConfig,
  VoicePresenceSnapshot,
} from '../types/ipc';
import {
  daemonRequest,
  getDaemonStatus,
  hasVariant,
  subscribeDaemonEvents,
} from '../lib/daemonClient';
import { DEMO_BLOB_TRANSFERS, DEMO_PEER_METRICS } from '../lib/demoData';
import { probeViewerCodecCapabilities } from '../lib/videoStageClient';
import { toast } from './feedback';

export type StageMode = 'text' | 'voice' | 'split';
export type InspectorTab = 'members' | 'pins' | 'media';
export type NoiseSuppressionMode = 'rnnoise' | 'studio' | 'off';
export type VideoCodecPref = 'av1' | 'hevc' | 'h264';
export type SettingsTab =
  | 'appearance'
  | 'audio'
  | 'video'
  | 'identity'
  | 'storage'
  | 'updates'
  | 'about';

export type ActiveModal =
  | null
  | { kind: 'create-join-group'; tab: 'create' | 'join' }
  | { kind: 'invite-ticket'; groupId: GroupId }
  | { kind: 'group-settings'; groupId: GroupId };

export interface AudioPrefs {
  inputDevice: string;
  outputDevice: string;
  noiseSuppression: NoiseSuppressionMode;
  pttEnabled: boolean;
  pttKeybind: string;
  bluetoothHfpDetected: boolean;
}

export interface VideoPrefs {
  codec: VideoCodecPref;
  maxBitrateKbps: number;
  fps: 30 | 60;
  hdrToSdr: boolean;
}

export interface StoragePrefs {
  groupQuotaMb: Record<GroupId, number>;
  usedBytesByGroup: Record<GroupId, number>;
}

const DEFAULT_QUOTA_MB = 2048;

interface ChatStore {
  initialized: boolean;
  status: DaemonStatus | null;
  identity: LocalIdentitySummary | null;
  groups: GroupSummary[];
  channelsByGroup: Record<GroupId, ChannelMeta[]>;
  membersByGroup: Record<GroupId, MemberRecord[]>;
  emotesByGroup: Record<GroupId, CustomEmote[]>;
  messagesByChannel: Record<ChannelId, ChatMessage[]>;
  hasMoreByChannel: Record<ChannelId, boolean>;
  voiceByGroup: Record<GroupId, VoicePresenceSnapshot[]>;
  metricsByGroup: Record<GroupId, PeerNetworkMetrics[]>;
  blobTransfers: Record<string, BlobTransferProgress>;
  typingByChannel: Record<ChannelId, PeerId[]>;
  memberVolumes: Record<PeerId, number>;
  streamVolume: number;

  // Phase 2/3/4 live media state
  audioDevices: AudioDeviceInfo[];
  voiceConfig: VoiceConfig | null;
  audioLevelsByPeer: Record<PeerId, PeerAudioLevel>;
  pttActive: boolean;
  relayTree: RelayTreeSnapshot | null;
  streamStats: StreamStatsSnapshot | null;
  soundboardClipsByGroup: Record<GroupId, SoundboardClip[]>;
  lastSoundboardEvent: { group_id: GroupId; clip_id: string; played_by: PeerId; at_ms: number } | null;
  storageQuotasByGroup: Record<GroupId, StorageQuotaConfig>;
  screenShareModalOpen: boolean;
  streamPopout: boolean;

  activeGroupId: GroupId | null;
  activeChannelId: ChannelId | null;
  stageMode: StageMode;
  inspectorOpen: boolean;
  inspectorTab: InspectorTab;
  sidebarWidth: number;
  activeModal: ActiveModal;
  settingsTab: SettingsTab;
  statsForNerds: boolean;
  watchingStreamPeerId: PeerId | null;

  joinedVoiceGroupId: GroupId | null;
  joinedVoiceChannelId: ChannelId | null;
  muted: boolean;
  deafened: boolean;
  screenSharing: boolean;

  replyToMessage: ChatMessage | null;
  editingMessageId: MessageId | null;
  pendingAttachments: AttachmentMeta[];

  searchQuery: string;
  searchOpen: boolean;
  searchLoading: boolean;
  searchResults: SearchResult[];

  audioPrefs: AudioPrefs;
  videoPrefs: VideoPrefs;
  storagePrefs: StoragePrefs;

  unlistenEvents: (() => void) | null;

  bootstrap: () => Promise<void>;
  dispose: () => void;
  handleDaemonEvent: (event: DaemonEvent) => void;

  selectGroup: (groupId: GroupId) => Promise<void>;
  selectChannel: (channelId: ChannelId) => Promise<void>;
  setStageMode: (mode: StageMode) => void;
  toggleInspector: () => void;
  setInspectorTab: (tab: InspectorTab) => void;
  setSidebarWidth: (width: number) => void;
  openModal: (modal: ActiveModal) => void;
  setSettingsTab: (tab: SettingsTab) => void;
  setStatsForNerds: (enabled: boolean) => void;
  setWatchingStreamPeerId: (peerId: PeerId | null) => void;
  setScreenShareModalOpen: (open: boolean) => void;
  setStreamPopout: (popout: boolean) => void;
  setStreamStats: (stats: StreamStatsSnapshot | null) => void;
  setRelayTree: (tree: RelayTreeSnapshot | null) => void;
  setMemberVolume: (peerId: PeerId, volumePct: number) => void;
  setStreamVolume: (volumePct: number) => void;

  loadAudioState: () => Promise<void>;
  saveVoiceConfig: (config: VoiceConfig) => Promise<void>;
  setPttActive: (active: boolean) => Promise<void>;
  watchStream: (groupId: GroupId, channelId: ChannelId, streamerPeerId: PeerId) => Promise<void>;
  stopWatchingStream: () => Promise<void>;
  startScreenShareWithConfig: (
    groupId: GroupId,
    channelId: ChannelId,
    config: ScreenShareConfig,
  ) => Promise<{ ok: boolean; error?: string }>;
  loadSoundboardClips: (groupId: GroupId) => Promise<void>;
  playSoundboardClip: (groupId: GroupId, clipId: string) => Promise<void>;
  addSoundboardClip: (
    groupId: GroupId,
    name: string,
    filePath: string,
    isJoinSound: boolean,
  ) => Promise<void>;
  loadStorageQuota: (groupId: GroupId) => Promise<void>;
  updateStorageQuota: (
    groupId: GroupId,
    maxCacheBytes: number,
    maxBlobAgeDays: number,
  ) => Promise<void>;

  createGroup: (name: string, description: string | null) => Promise<{ ok: boolean; error?: string }>;
  joinGroupByTicket: (ticket: string) => Promise<{ ok: boolean; error?: string }>;
  createInviteTicket: (
    groupId: GroupId,
    ttlSecs: number,
  ) => Promise<{ ticket: string; expires_at_ms: number } | { error: string }>;
  createChannel: (
    groupId: GroupId,
    name: string,
    kind: ChannelKind,
    topic: string | null,
  ) => Promise<{ ok: boolean; error?: string }>;
  deleteChannel: (groupId: GroupId, channelId: ChannelId) => Promise<void>;
  setMemberRole: (groupId: GroupId, targetPeer: PeerId, role: MemberRole) => Promise<void>;
  kickMember: (groupId: GroupId, targetPeer: PeerId, reason: string | null) => Promise<void>;
  addCustomEmote: (groupId: GroupId, name: string) => Promise<void>;

  sendMessage: (content: string, linkPreview?: LinkPreview | null) => Promise<void>;
  editMessage: (messageId: MessageId, newContent: string) => Promise<void>;
  deleteMessage: (messageId: MessageId) => Promise<void>;
  toggleReaction: (messageId: MessageId, emoji: string, emoteId?: string | null) => Promise<void>;
  togglePin: (messageId: MessageId, pinned: boolean) => Promise<void>;
  loadOlderMessages: () => Promise<void>;
  setReplyToMessage: (msg: ChatMessage | null) => void;
  setEditingMessageId: (id: MessageId | null) => void;
  stageAttachmentPaths: (paths: string[]) => Promise<void>;
  removePendingAttachment: (blobHash: string) => void;
  downloadBlob: (blobHash: string, filename: string) => Promise<void>;

  setSearchQuery: (query: string) => void;
  runSearch: (query?: string) => Promise<void>;
  closeSearch: () => void;

  joinVoice: (groupId: GroupId, channelId: ChannelId) => Promise<void>;
  leaveVoice: () => Promise<void>;
  toggleMute: () => Promise<void>;
  toggleDeafen: () => Promise<void>;
  toggleScreenShare: () => Promise<void>;

  updateAudioPrefs: (patch: Partial<AudioPrefs>) => void;
  updateVideoPrefs: (patch: Partial<VideoPrefs>) => void;
  setGroupQuotaMb: (groupId: GroupId, mb: number) => void;
  clearGroupCache: (groupId: GroupId) => void;
}

function guessMime(path: string): string {
  const lower = path.toLowerCase();
  if (lower.endsWith('.png')) return 'image/png';
  if (lower.endsWith('.jpg') || lower.endsWith('.jpeg')) return 'image/jpeg';
  if (lower.endsWith('.webp')) return 'image/webp';
  if (lower.endsWith('.gif')) return 'image/gif';
  if (lower.endsWith('.mp4')) return 'video/mp4';
  if (lower.endsWith('.mov')) return 'video/quicktime';
  if (lower.endsWith('.wav')) return 'audio/wav';
  if (lower.endsWith('.mp3')) return 'audio/mpeg';
  if (lower.endsWith('.pdf')) return 'application/pdf';
  return 'application/octet-stream';
}

export const useChatStore = create<ChatStore>((set, get) => ({
  initialized: false,
  status: null,
  identity: null,
  groups: [],
  channelsByGroup: {},
  membersByGroup: {},
  emotesByGroup: {},
  messagesByChannel: {},
  hasMoreByChannel: {},
  voiceByGroup: {},
  metricsByGroup: DEMO_PEER_METRICS,
  blobTransfers: DEMO_BLOB_TRANSFERS,
  typingByChannel: {},
  memberVolumes: {},
  streamVolume: 100,

  audioDevices: [],
  voiceConfig: null,
  audioLevelsByPeer: {},
  pttActive: false,
  relayTree: null,
  streamStats: null,
  soundboardClipsByGroup: {},
  lastSoundboardEvent: null,
  storageQuotasByGroup: {},
  screenShareModalOpen: false,
  streamPopout: false,

  activeGroupId: null,
  activeChannelId: null,
  stageMode: 'text',
  inspectorOpen: true,
  inspectorTab: 'members',
  sidebarWidth: 240,
  activeModal: null,
  settingsTab: 'appearance',
  statsForNerds: false,
  watchingStreamPeerId: null,

  joinedVoiceGroupId: null,
  joinedVoiceChannelId: null,
  muted: false,
  deafened: false,
  screenSharing: false,

  replyToMessage: null,
  editingMessageId: null,
  pendingAttachments: [],

  searchQuery: '',
  searchOpen: false,
  searchLoading: false,
  searchResults: [],

  audioPrefs: {
    inputDevice: 'MacBook Pro Microphone',
    outputDevice: 'Studio Headphones (AirPods Max · Bluetooth)',
    noiseSuppression: 'rnnoise',
    pttEnabled: false,
    pttKeybind: 'Space',
    bluetoothHfpDetected: true,
  },
  videoPrefs: {
    codec: 'av1',
    maxBitrateKbps: 20_000,
    fps: 60,
    hdrToSdr: true,
  },
  storagePrefs: {
    groupQuotaMb: {
      'grp-lab': 4096,
      'grp-crew': 2048,
      'grp-arch': 1024,
    },
    usedBytesByGroup: {
      'grp-lab': 642 * 1024 * 1024,
      'grp-crew': 318 * 1024 * 1024,
      'grp-arch': 84 * 1024 * 1024,
    },
  },

  unlistenEvents: null,

  bootstrap: async () => {
    if (get().initialized) return;
    set({ initialized: true });

    const unlisten = await subscribeDaemonEvents((evt) => {
      get().handleDaemonEvent(evt);
    });
    set({ unlistenEvents: unlisten });

    const [status, identityRes, groupsRes] = await Promise.all([
      getDaemonStatus().catch(() => null),
      daemonRequest('GetIdentity').catch(() => null),
      daemonRequest('ListGroups').catch(() => null),
    ]);

    const identity = hasVariant(identityRes, 'Identity') ? identityRes.Identity : null;
    const groups = hasVariant(groupsRes, 'Groups') ? groupsRes.Groups : [];

    set({ status, identity, groups });

    const firstGroup = groups[0];
    if (firstGroup) {
      await get().selectGroup(firstGroup.id);
    }
  },

  dispose: () => {
    const fn = get().unlistenEvents;
    if (fn) fn();
    set({ unlistenEvents: null, initialized: false });
  },

  handleDaemonEvent: (event) => {
    if ('StatusChanged' in event) {
      set({ status: event.StatusChanged });
      return;
    }
    if ('GroupUpdated' in event) {
      const updated = event.GroupUpdated;
      set((s) => {
        const exists = s.groups.some((g) => g.id === updated.id);
        return {
          groups: exists
            ? s.groups.map((g) => (g.id === updated.id ? updated : g))
            : [...s.groups, updated],
        };
      });
      return;
    }
    if ('GroupRemoved' in event) {
      const { group_id } = event.GroupRemoved;
      set((s) => ({
        groups: s.groups.filter((g) => g.id !== group_id),
      }));
      return;
    }
    if ('ChannelUpdated' in event) {
      const ch = event.ChannelUpdated;
      set((s) => {
        const list = s.channelsByGroup[ch.group_id] ?? [];
        const exists = list.some((c) => c.id === ch.id);
        return {
          channelsByGroup: {
            ...s.channelsByGroup,
            [ch.group_id]: exists
              ? list.map((c) => (c.id === ch.id ? ch : c))
              : [...list, ch],
          },
        };
      });
      return;
    }
    if ('ChannelRemoved' in event) {
      const { group_id, channel_id } = event.ChannelRemoved;
      set((s) => ({
        channelsByGroup: {
          ...s.channelsByGroup,
          [group_id]: (s.channelsByGroup[group_id] ?? []).filter((c) => c.id !== channel_id),
        },
      }));
      return;
    }
    if ('MemberUpdated' in event) {
      const { group_id, member } = event.MemberUpdated;
      set((s) => {
        const list = s.membersByGroup[group_id] ?? [];
        const exists = list.some((m) => m.peer_id === member.peer_id);
        return {
          membersByGroup: {
            ...s.membersByGroup,
            [group_id]: exists
              ? list.map((m) => (m.peer_id === member.peer_id ? member : m))
              : [...list, member],
          },
        };
      });
      return;
    }
    if ('MessageReceived' in event) {
      const msg = event.MessageReceived;
      set((s) => {
        const list = s.messagesByChannel[msg.channel_id] ?? [];
        if (list.some((m) => m.id === msg.id)) return s;
        return {
          messagesByChannel: {
            ...s.messagesByChannel,
            [msg.channel_id]: [...list, msg],
          },
        };
      });
      return;
    }
    if ('MessageEdited' in event) {
      const msg = event.MessageEdited;
      set((s) => ({
        messagesByChannel: {
          ...s.messagesByChannel,
          [msg.channel_id]: (s.messagesByChannel[msg.channel_id] ?? []).map((m) =>
            m.id === msg.id ? msg : m,
          ),
        },
      }));
      return;
    }
    if ('MessageDeleted' in event) {
      const { channel_id, message_id } = event.MessageDeleted;
      set((s) => ({
        messagesByChannel: {
          ...s.messagesByChannel,
          [channel_id]: (s.messagesByChannel[channel_id] ?? []).map((m) =>
            m.id === message_id ? { ...m, deleted: true, content: '' } : m,
          ),
        },
      }));
      return;
    }
    if ('ReactionChanged' in event) {
      const r = event.ReactionChanged;
      set((s) => ({
        messagesByChannel: {
          ...s.messagesByChannel,
          [r.channel_id]: (s.messagesByChannel[r.channel_id] ?? []).map((m) => {
            if (m.id !== r.message_id) return m;
            const next = m.reactions.map((item) => ({ ...item, reactors: [...item.reactors] }));
            const found = next.find((item) => item.emoji === r.emoji && item.emote_id === r.emote_id);
            if (r.added) {
              if (found) {
                if (!found.reactors.includes(r.reactor_id)) found.reactors.push(r.reactor_id);
              } else {
                next.push({ emoji: r.emoji, emote_id: r.emote_id, reactors: [r.reactor_id] });
              }
            } else if (found) {
              found.reactors = found.reactors.filter((p) => p !== r.reactor_id);
            }
            return { ...m, reactions: next.filter((item) => item.reactors.length > 0) };
          }),
        },
      }));
      return;
    }
    if ('TypingChanged' in event) {
      const t = event.TypingChanged;
      set((s) => {
        const current = new Set(s.typingByChannel[t.channel_id] ?? []);
        if (t.is_typing) current.add(t.peer_id);
        else current.delete(t.peer_id);
        return {
          typingByChannel: {
            ...s.typingByChannel,
            [t.channel_id]: Array.from(current),
          },
        };
      });
      return;
    }
    if ('PresenceChanged' in event) {
      const p = event.PresenceChanged;
      set((s) => ({
        membersByGroup: {
          ...s.membersByGroup,
          [p.group_id]: (s.membersByGroup[p.group_id] ?? []).map((m) =>
            m.peer_id === p.peer_id
              ? { ...m, profile: { ...m.profile, status: p.status, status_text: p.status_text } }
              : m,
          ),
        },
      }));
      return;
    }
    if ('VoicePresenceChanged' in event) {
      const snap = event.VoicePresenceChanged;
      set((s) => {
        const list = s.voiceByGroup[snap.group_id] ?? [];
        const exists = list.some((v) => v.channel_id === snap.channel_id);
        return {
          voiceByGroup: {
            ...s.voiceByGroup,
            [snap.group_id]: exists
              ? list.map((v) => (v.channel_id === snap.channel_id ? snap : v))
              : [...list, snap],
          },
        };
      });
      return;
    }
    if ('PeerMetricsUpdated' in event) {
      const { group_id, metrics } = event.PeerMetricsUpdated;
      set((s) => ({
        metricsByGroup: {
          ...s.metricsByGroup,
          [group_id]: metrics,
        },
      }));
      return;
    }
    if ('BlobProgress' in event) {
      const p = event.BlobProgress;
      set((s) => ({
        blobTransfers: {
          ...s.blobTransfers,
          [p.blob_hash]: p,
        },
      }));
      return;
    }
    if ('EpochRotated' in event) {
      const { group_id, epoch_id } = event.EpochRotated;
      set((s) => ({
        groups: s.groups.map((g) => (g.id === group_id ? { ...g, current_epoch: epoch_id } : g)),
      }));
      return;
    }
    if ('AudioLevels' in event) {
      const levels = event.AudioLevels;
      set((s) => {
        const nextLevels: Record<PeerId, PeerAudioLevel> = { ...s.audioLevelsByPeer };
        const speakingMap = new Map<PeerId, boolean>();
        for (const lvl of levels) {
          nextLevels[lvl.peer_id] = lvl;
          speakingMap.set(lvl.peer_id, lvl.is_speaking);
        }
        const nextVoiceByGroup: Record<GroupId, VoicePresenceSnapshot[]> = {};
        let voiceChanged = false;
        for (const [gid, snaps] of Object.entries(s.voiceByGroup)) {
          nextVoiceByGroup[gid] = snaps.map((snap) => ({
            ...snap,
            participants: snap.participants.map((p) => {
              const speaking = speakingMap.get(p.peer_id);
              if (speaking !== undefined && speaking !== p.speaking) {
                voiceChanged = true;
                return { ...p, speaking };
              }
              return p;
            }),
          }));
        }
        return voiceChanged
          ? { audioLevelsByPeer: nextLevels, voiceByGroup: nextVoiceByGroup }
          : { audioLevelsByPeer: nextLevels };
      });
      return;
    }
    if ('AudioDeviceChanged' in event) {
      set({ audioDevices: event.AudioDeviceChanged });
      return;
    }
    if ('RelayTreeUpdated' in event) {
      set({ relayTree: event.RelayTreeUpdated });
      return;
    }
    if ('StreamStatsUpdated' in event) {
      set({ streamStats: event.StreamStatsUpdated });
      return;
    }
    if ('SoundboardPlayed' in event) {
      const ev = event.SoundboardPlayed;
      const clips = get().soundboardClipsByGroup[ev.group_id] ?? [];
      const clipName = clips.find((c) => c.id === ev.clip_id)?.name ?? 'Soundboard clip';
      const members = get().membersByGroup[ev.group_id] ?? [];
      const actor =
        members.find((m) => m.peer_id === ev.played_by)?.profile.display_name ??
        ev.played_by.slice(0, 8);
      set({ lastSoundboardEvent: { ...ev, at_ms: Date.now() } });
      toast.info(`Soundboard: ${actor} played “${clipName}”`);
    }
  },

  selectGroup: async (groupId) => {
    set({
      activeGroupId: groupId,
      replyToMessage: null,
      editingMessageId: null,
      searchOpen: false,
      searchResults: [],
    });

    const [channelsRes, membersRes, emotesRes, voiceRes] = await Promise.all([
      daemonRequest({ ListChannels: { group_id: groupId } }).catch(() => null),
      daemonRequest({ ListMembers: { group_id: groupId } }).catch(() => null),
      daemonRequest({ ListCustomEmotes: { group_id: groupId } }).catch(() => null),
      daemonRequest({ GetVoicePresence: { group_id: groupId } }).catch(() => null),
    ]);

    const channels = hasVariant(channelsRes, 'Channels') ? channelsRes.Channels : [];
    const members = hasVariant(membersRes, 'Members') ? membersRes.Members : [];
    const emotes = hasVariant(emotesRes, 'CustomEmotes') ? emotesRes.CustomEmotes : [];
    const voice = hasVariant(voiceRes, 'VoicePresence') ? voiceRes.VoicePresence : [];

    set((s) => ({
      channelsByGroup: { ...s.channelsByGroup, [groupId]: channels },
      membersByGroup: { ...s.membersByGroup, [groupId]: members },
      emotesByGroup: { ...s.emotesByGroup, [groupId]: emotes },
      voiceByGroup: { ...s.voiceByGroup, [groupId]: voice },
    }));

    const firstText = channels.find((c) => c.kind === 'Text') ?? channels[0];
    if (firstText) {
      await get().selectChannel(firstText.id);
    } else {
      set({ activeChannelId: null });
    }
  },

  selectChannel: async (channelId) => {
    const groupId = get().activeGroupId;
    if (!groupId) return;
    const ch = (get().channelsByGroup[groupId] ?? []).find((c) => c.id === channelId);
    set({
      activeChannelId: channelId,
      replyToMessage: null,
      editingMessageId: null,
      stageMode: ch?.kind === 'Voice' ? 'voice' : 'text',
    });

    if (ch?.kind === 'Voice') {
      return;
    }

    const res = await daemonRequest({
      GetMessages: {
        group_id: groupId,
        channel_id: channelId,
        before_timestamp_ms: null,
        limit: 50,
      },
    }).catch(() => null);

    if (hasVariant(res, 'Messages')) {
      set((s) => ({
        messagesByChannel: {
          ...s.messagesByChannel,
          [channelId]: res.Messages.messages,
        },
        hasMoreByChannel: {
          ...s.hasMoreByChannel,
          [channelId]: res.Messages.has_more,
        },
      }));
    }
  },

  setStageMode: (mode) => set({ stageMode: mode }),
  toggleInspector: () => set((s) => ({ inspectorOpen: !s.inspectorOpen })),
  setInspectorTab: (tab) => set({ inspectorTab: tab, inspectorOpen: true }),
  setSidebarWidth: (width) => set({ sidebarWidth: Math.max(196, Math.min(340, width)) }),
  openModal: (modal) => set({ activeModal: modal }),
  setSettingsTab: (tab) => set({ settingsTab: tab }),
  setStatsForNerds: (enabled) => set({ statsForNerds: enabled }),
  setWatchingStreamPeerId: (peerId) => set({ watchingStreamPeerId: peerId }),
  setScreenShareModalOpen: (open) => set({ screenShareModalOpen: open }),
  setStreamPopout: (popout) => set({ streamPopout: popout }),
  setStreamStats: (stats) => set({ streamStats: stats }),
  setRelayTree: (tree) => set({ relayTree: tree }),
  setMemberVolume: (peerId, volumePct) => {
    const clamped = Math.max(0, Math.min(200, volumePct));
    set((s) => ({
      memberVolumes: {
        ...s.memberVolumes,
        [peerId]: clamped,
      },
    }));
    void daemonRequest({ SetPeerVolume: { peer_id: peerId, volume: clamped / 100 } }).catch(
      () => null,
    );
  },
  setStreamVolume: (volumePct) => set({ streamVolume: Math.max(0, Math.min(200, volumePct)) }),

  loadAudioState: async () => {
    const [devicesRes, configRes] = await Promise.all([
      daemonRequest('ListAudioDevices').catch(() => null),
      daemonRequest('GetVoiceConfig').catch(() => null),
    ]);
    const devices = hasVariant(devicesRes, 'AudioDevices') ? devicesRes.AudioDevices : [];
    const config = hasVariant(configRes, 'VoiceConfig') ? configRes.VoiceConfig : null;
    set((s) => {
      if (!config) return { audioDevices: devices };
      const noiseMap = {
        Off: 'off',
        RnNoise: 'rnnoise',
        Studio: 'studio',
      } as const;
      return {
        audioDevices: devices,
        voiceConfig: config,
        audioPrefs: {
          ...s.audioPrefs,
          inputDevice: config.input_device_id ?? s.audioPrefs.inputDevice,
          outputDevice: config.output_device_id ?? s.audioPrefs.outputDevice,
          noiseSuppression: noiseMap[config.noise_suppression],
          pttEnabled: config.ptt_enabled,
          pttKeybind: config.ptt_keybind ?? s.audioPrefs.pttKeybind,
        },
      };
    });
  },

  saveVoiceConfig: async (config) => {
    const noiseMap = {
      Off: 'off',
      RnNoise: 'rnnoise',
      Studio: 'studio',
    } as const;
    set((s) => ({
      voiceConfig: config,
      audioPrefs: {
        ...s.audioPrefs,
        inputDevice: config.input_device_id ?? s.audioPrefs.inputDevice,
        outputDevice: config.output_device_id ?? s.audioPrefs.outputDevice,
        noiseSuppression: noiseMap[config.noise_suppression],
        pttEnabled: config.ptt_enabled,
        pttKeybind: config.ptt_keybind ?? s.audioPrefs.pttKeybind,
      },
    }));
    const res = await daemonRequest({ UpdateVoiceConfig: config }).catch(() => null);
    if (hasVariant(res, 'VoiceConfig')) {
      set({ voiceConfig: res.VoiceConfig });
    }
  },

  setPttActive: async (active) => {
    if (get().pttActive === active) return;
    set({ pttActive: active });
    await daemonRequest({ SetPttActive: active }).catch(() => null);
  },

  watchStream: async (groupId, channelId, streamerPeerId) => {
    const capabilities = await probeViewerCodecCapabilities();
    set({ watchingStreamPeerId: streamerPeerId });
    await daemonRequest({
      WatchStream: {
        group_id: groupId,
        channel_id: channelId,
        streamer_peer_id: streamerPeerId,
        capabilities,
      },
    }).catch(() => null);
  },

  stopWatchingStream: async () => {
    set({ watchingStreamPeerId: null, streamPopout: false, streamStats: null });
    await daemonRequest('StopWatchingStream').catch(() => null);
  },

  startScreenShareWithConfig: async (groupId, channelId, config) => {
    if (get().joinedVoiceChannelId !== channelId) {
      await get().joinVoice(groupId, channelId);
    }
    const res = await daemonRequest({
      StartScreenShareWithConfig: {
        group_id: groupId,
        channel_id: channelId,
        config,
      },
    }).catch((err) => ({
      Error: { code: 'SHARE_FAILED', message: err instanceof Error ? err.message : String(err) },
    }));
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    set({
      screenSharing: true,
      screenShareModalOpen: false,
      stageMode: 'voice',
      videoPrefs: {
        codec: config.preferred_codec === 'Av1' ? 'av1' : config.preferred_codec === 'Hevc' ? 'hevc' : 'h264',
        maxBitrateKbps: config.max_bitrate_kbps,
        fps: config.target_fps === 30 ? 30 : 60,
        hdrToSdr: config.hdr_to_sdr,
      },
    });
    return { ok: true };
  },

  loadSoundboardClips: async (groupId) => {
    const res = await daemonRequest({ ListSoundboardClips: { group_id: groupId } }).catch(() => null);
    if (hasVariant(res, 'SoundboardClips')) {
      set((s) => ({
        soundboardClipsByGroup: {
          ...s.soundboardClipsByGroup,
          [groupId]: res.SoundboardClips,
        },
      }));
    }
  },

  playSoundboardClip: async (groupId, clipId) => {
    await daemonRequest({ PlaySoundboardClip: { group_id: groupId, clip_id: clipId } }).catch(
      () => null,
    );
  },

  addSoundboardClip: async (groupId, name, filePath, isJoinSound) => {
    const res = await daemonRequest({
      AddSoundboardClip: {
        group_id: groupId,
        name,
        file_path: filePath,
        is_join_sound: isJoinSound,
      },
    }).catch(() => null);
    if (hasVariant(res, 'SoundboardClips')) {
      set((s) => ({
        soundboardClipsByGroup: {
          ...s.soundboardClipsByGroup,
          [groupId]: res.SoundboardClips,
        },
      }));
    }
  },

  loadStorageQuota: async (groupId) => {
    const res = await daemonRequest({ GetStorageQuota: { group_id: groupId } }).catch(() => null);
    if (hasVariant(res, 'StorageQuota')) {
      const q = res.StorageQuota;
      set((s) => ({
        storageQuotasByGroup: { ...s.storageQuotasByGroup, [groupId]: q },
        storagePrefs: {
          groupQuotaMb: {
            ...s.storagePrefs.groupQuotaMb,
            [groupId]: Math.max(256, Math.round(q.max_cache_bytes / (1024 * 1024))),
          },
          usedBytesByGroup: {
            ...s.storagePrefs.usedBytesByGroup,
            [groupId]: q.used_cache_bytes,
          },
        },
      }));
    }
  },

  updateStorageQuota: async (groupId, maxCacheBytes, maxBlobAgeDays) => {
    const res = await daemonRequest({
      UpdateStorageQuota: {
        group_id: groupId,
        max_cache_bytes: maxCacheBytes,
        max_blob_age_days: maxBlobAgeDays,
      },
    }).catch(() => null);
    if (hasVariant(res, 'StorageQuota')) {
      const q = res.StorageQuota;
      set((s) => ({
        storageQuotasByGroup: { ...s.storageQuotasByGroup, [groupId]: q },
        storagePrefs: {
          groupQuotaMb: {
            ...s.storagePrefs.groupQuotaMb,
            [groupId]: Math.max(256, Math.round(q.max_cache_bytes / (1024 * 1024))),
          },
          usedBytesByGroup: {
            ...s.storagePrefs.usedBytesByGroup,
            [groupId]: q.used_cache_bytes,
          },
        },
      }));
    }
  },

  createGroup: async (name, description) => {
    const res = await daemonRequest({ CreateGroup: { name, description } });
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    if (hasVariant(res, 'GroupCreated')) {
      const grp = res.GroupCreated;
      set((s) => ({
        groups: s.groups.some((g) => g.id === grp.id) ? s.groups : [...s.groups, grp],
      }));
      await get().selectGroup(grp.id);
      return { ok: true };
    }
    return { ok: false, error: 'Unexpected response creating group.' };
  },

  joinGroupByTicket: async (ticket) => {
    const res = await daemonRequest({ JoinGroupByTicket: { ticket } });
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    if (hasVariant(res, 'GroupCreated')) {
      const grp = res.GroupCreated;
      set((s) => ({
        groups: s.groups.some((g) => g.id === grp.id) ? s.groups : [...s.groups, grp],
      }));
      await get().selectGroup(grp.id);
      return { ok: true };
    }
    return { ok: false, error: 'Invalid invite ticket response.' };
  },

  createInviteTicket: async (groupId, ttlSecs) => {
    const res = await daemonRequest({ CreateInviteTicket: { group_id: groupId, ttl_secs: ttlSecs } });
    if (hasVariant(res, 'InviteTicket')) {
      return res.InviteTicket;
    }
    if (hasVariant(res, 'Error')) {
      return { error: res.Error.message };
    }
    return { error: 'Could not generate invite ticket.' };
  },

  createChannel: async (groupId, name, kind, topic) => {
    const res = await daemonRequest({ CreateChannel: { group_id: groupId, name, kind, topic } });
    if (hasVariant(res, 'Error')) return { ok: false, error: res.Error.message };
    if (hasVariant(res, 'ChannelCreated')) {
      const ch = res.ChannelCreated;
      set((s) => ({
        channelsByGroup: {
          ...s.channelsByGroup,
          [groupId]: [...(s.channelsByGroup[groupId] ?? []).filter((c) => c.id !== ch.id), ch],
        },
      }));
      return { ok: true };
    }
    return { ok: false, error: 'Failed to create channel.' };
  },

  deleteChannel: async (groupId, channelId) => {
    await daemonRequest({ DeleteChannel: { group_id: groupId, channel_id: channelId } });
    set((s) => ({
      channelsByGroup: {
        ...s.channelsByGroup,
        [groupId]: (s.channelsByGroup[groupId] ?? []).filter((c) => c.id !== channelId),
      },
    }));
  },

  setMemberRole: async (groupId, targetPeer, role) => {
    await daemonRequest({ SetMemberRole: { group_id: groupId, target_peer: targetPeer, role } });
    set((s) => ({
      membersByGroup: {
        ...s.membersByGroup,
        [groupId]: (s.membersByGroup[groupId] ?? []).map((m) =>
          m.peer_id === targetPeer ? { ...m, role } : m,
        ),
      },
    }));
  },

  kickMember: async (groupId, targetPeer, reason) => {
    await daemonRequest({ KickMember: { group_id: groupId, target_peer: targetPeer, reason } });
    set((s) => ({
      membersByGroup: {
        ...s.membersByGroup,
        [groupId]: (s.membersByGroup[groupId] ?? []).map((m) =>
          m.peer_id === targetPeer ? { ...m, revoked: true, revoked_at_ms: Date.now() } : m,
        ),
      },
    }));
  },

  addCustomEmote: async (groupId, name) => {
    const clean = name.trim().toLowerCase().replace(/[^a-z0-9_]/g, '_');
    if (!clean) return;
    const blobHash = `${Date.now().toString(16).padStart(16, '0')}${'e1'.repeat(24)}`.slice(0, 64);
    const res = await daemonRequest({
      AddCustomEmote: {
        group_id: groupId,
        name: clean,
        blob_hash: blobHash,
        animated: false,
        mime_type: 'image/png',
      },
    });
    if (hasVariant(res, 'CustomEmotes')) {
      set((s) => ({
        emotesByGroup: { ...s.emotesByGroup, [groupId]: res.CustomEmotes },
      }));
    }
  },

  sendMessage: async (content, linkPreview = null) => {
    const { activeGroupId, activeChannelId, replyToMessage, pendingAttachments } = get();
    if (!activeGroupId || !activeChannelId) return;
    const trimmed = content.trim();
    if (!trimmed && pendingAttachments.length === 0) return;

    const res = await daemonRequest({
      SendMessage: {
        group_id: activeGroupId,
        channel_id: activeChannelId,
        content: trimmed,
        reply_to: replyToMessage?.id ?? null,
        attachments: pendingAttachments,
        link_preview: linkPreview,
      },
    });

    if (hasVariant(res, 'MessageSent')) {
      const msg = res.MessageSent;
      set((s) => {
        const list = s.messagesByChannel[activeChannelId] ?? [];
        const nextList = list.some((m) => m.id === msg.id) ? list : [...list, msg];
        return {
          messagesByChannel: { ...s.messagesByChannel, [activeChannelId]: nextList },
          replyToMessage: null,
          pendingAttachments: [],
        };
      });
    }
  },

  editMessage: async (messageId, newContent) => {
    const { activeGroupId, activeChannelId } = get();
    if (!activeGroupId || !activeChannelId) return;
    await daemonRequest({
      EditMessage: {
        group_id: activeGroupId,
        channel_id: activeChannelId,
        message_id: messageId,
        new_content: newContent,
      },
    });
    set({ editingMessageId: null });
  },

  deleteMessage: async (messageId) => {
    const { activeGroupId, activeChannelId } = get();
    if (!activeGroupId || !activeChannelId) return;
    await daemonRequest({
      DeleteMessage: {
        group_id: activeGroupId,
        channel_id: activeChannelId,
        message_id: messageId,
      },
    });
  },

  toggleReaction: async (messageId, emoji, emoteId = null) => {
    const { activeGroupId, activeChannelId } = get();
    if (!activeGroupId || !activeChannelId) return;
    await daemonRequest({
      ToggleReaction: {
        group_id: activeGroupId,
        channel_id: activeChannelId,
        message_id: messageId,
        emoji,
        emote_id: emoteId,
      },
    });
  },

  togglePin: async (messageId, pinned) => {
    const { activeGroupId, activeChannelId } = get();
    if (!activeGroupId || !activeChannelId) return;
    await daemonRequest({
      SetPinnedMessage: {
        group_id: activeGroupId,
        channel_id: activeChannelId,
        message_id: messageId,
        pinned,
      },
    });
  },

  loadOlderMessages: async () => {
    const { activeGroupId, activeChannelId, messagesByChannel } = get();
    if (!activeGroupId || !activeChannelId) return;
    const current = messagesByChannel[activeChannelId] ?? [];
    const oldest = current[0]?.timestamp_ms ?? null;
    if (!oldest) return;
    const res = await daemonRequest({
      GetMessages: {
        group_id: activeGroupId,
        channel_id: activeChannelId,
        before_timestamp_ms: oldest,
        limit: 50,
      },
    }).catch(() => null);
    if (hasVariant(res, 'Messages')) {
      set((s) => ({
        messagesByChannel: {
          ...s.messagesByChannel,
          [activeChannelId]: [...res.Messages.messages, ...current],
        },
        hasMoreByChannel: {
          ...s.hasMoreByChannel,
          [activeChannelId]: res.Messages.has_more,
        },
      }));
    }
  },

  setReplyToMessage: (msg) => set({ replyToMessage: msg }),
  setEditingMessageId: (id) => set({ editingMessageId: id }),

  stageAttachmentPaths: async (paths) => {
    const staged: AttachmentMeta[] = [];
    for (const filePath of paths) {
      const res = await daemonRequest({
        UploadBlob: { file_path: filePath, mime_type: guessMime(filePath) },
      }).catch(() => null);
      if (hasVariant(res, 'BlobUploaded')) {
        staged.push(res.BlobUploaded);
      }
    }
    if (staged.length > 0) {
      set((s) => ({
        pendingAttachments: [...s.pendingAttachments, ...staged].slice(0, 10),
      }));
    }
  },

  removePendingAttachment: (blobHash) =>
    set((s) => ({
      pendingAttachments: s.pendingAttachments.filter((a) => a.blob_hash !== blobHash),
    })),

  downloadBlob: async (blobHash, filename) => {
    await daemonRequest({
      DownloadBlob: { blob_hash: blobHash, destination_path: filename },
    }).catch(() => null);
  },

  setSearchQuery: (query) => set({ searchQuery: query }),

  runSearch: async (overrideQuery) => {
    const groupId = get().activeGroupId;
    const query = (overrideQuery ?? get().searchQuery).trim();
    if (!groupId || !query) {
      set({ searchResults: [], searchOpen: false, searchLoading: false });
      return;
    }
    set({ searchQuery: query, searchLoading: true, searchOpen: true });
    const res = await daemonRequest({
      SearchMessages: {
        group_id: groupId,
        channel_id: null,
        query,
        limit: 40,
      },
    }).catch(() => null);
    set({
      searchLoading: false,
      searchResults: hasVariant(res, 'SearchResults') ? res.SearchResults : [],
    });
  },

  closeSearch: () => set({ searchOpen: false }),

  joinVoice: async (groupId, channelId) => {
    const res = await daemonRequest({
      JoinVoiceChannel: { group_id: groupId, channel_id: channelId },
    }).catch(() => null);
    set({
      joinedVoiceGroupId: groupId,
      joinedVoiceChannelId: channelId,
      activeGroupId: groupId,
      activeChannelId: channelId,
      stageMode: 'voice',
    });
    if (hasVariant(res, 'VoiceJoined')) {
      const snap = res.VoiceJoined;
      set((s) => ({
        watchingStreamPeerId: snap.active_screen_sharer,
        voiceByGroup: {
          ...s.voiceByGroup,
          [groupId]: [
            ...(s.voiceByGroup[groupId] ?? []).filter((v) => v.channel_id !== channelId),
            snap,
          ],
        },
      }));
    }
  },

  leaveVoice: async () => {
    await daemonRequest('LeaveVoiceChannel').catch(() => null);
    set({
      joinedVoiceGroupId: null,
      joinedVoiceChannelId: null,
      screenSharing: false,
      watchingStreamPeerId: null,
      stageMode: 'text',
    });
  },

  toggleMute: async () => {
    const nextMuted = !get().muted;
    set({ muted: nextMuted });
    await daemonRequest({ SetVoiceState: { muted: nextMuted, deafened: get().deafened } }).catch(
      () => null,
    );
  },

  toggleDeafen: async () => {
    const nextDeafened = !get().deafened;
    const nextMuted = nextDeafened ? true : get().muted;
    set({ deafened: nextDeafened, muted: nextMuted });
    await daemonRequest({ SetVoiceState: { muted: nextMuted, deafened: nextDeafened } }).catch(
      () => null,
    );
  },

  toggleScreenShare: async () => {
    const { screenSharing, videoPrefs, joinedVoiceGroupId, activeGroupId, channelsByGroup } = get();
    if (!joinedVoiceGroupId && activeGroupId) {
      const firstVoice = (channelsByGroup[activeGroupId] ?? []).find((c) => c.kind === 'Voice');
      if (firstVoice) await get().joinVoice(activeGroupId, firstVoice.id);
    }
    if (screenSharing) {
      await daemonRequest('StopScreenShare').catch(() => null);
      set({ screenSharing: false });
    } else {
      await daemonRequest({
        StartScreenShare: {
          target_id: 'primary-display',
          fps: videoPrefs.fps,
          max_bitrate_kbps: videoPrefs.maxBitrateKbps,
          capture_audio: true,
        },
      }).catch(() => null);
      set({ screenSharing: true, stageMode: 'voice' });
    }
  },

  updateAudioPrefs: (patch) =>
    set((s) => ({
      audioPrefs: { ...s.audioPrefs, ...patch },
    })),

  updateVideoPrefs: (patch) =>
    set((s) => ({
      videoPrefs: { ...s.videoPrefs, ...patch },
    })),

  setGroupQuotaMb: (groupId, mb) =>
    set((s) => ({
      storagePrefs: {
        ...s.storagePrefs,
        groupQuotaMb: {
          ...s.storagePrefs.groupQuotaMb,
          [groupId]: Math.max(256, Math.min(16384, mb)),
        },
      },
    })),

  clearGroupCache: (groupId) => {
    void daemonRequest({ ClearGroupBlobCache: { group_id: groupId } }).catch(() => null);
    set((s) => {
      const existing = s.storageQuotasByGroup[groupId];
      const nextUsed = existing ? existing.pinned_bytes : 0;
      return {
        storageQuotasByGroup: existing
          ? {
              ...s.storageQuotasByGroup,
              [groupId]: { ...existing, used_cache_bytes: nextUsed },
            }
          : s.storageQuotasByGroup,
        storagePrefs: {
          ...s.storagePrefs,
          usedBytesByGroup: {
            ...s.storagePrefs.usedBytesByGroup,
            [groupId]: nextUsed,
          },
        },
      };
    });
  },
}));

export function getGroupQuotaMb(store: StoragePrefs, groupId: GroupId): number {
  return store.groupQuotaMb[groupId] ?? DEFAULT_QUOTA_MB;
}
