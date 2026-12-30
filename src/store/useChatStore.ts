import { create } from 'zustand';
import type {
  AppLockStatus,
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
  UserProfile,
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
import { playVoiceSound } from '../lib/voiceSounds';
import { useAppStore } from './useAppStore';
import { toast } from './feedback';
import { isSafeRasterMediaUrl } from '../components/chat/Avatar';
import {
  filterMessagesLocally,
  messageMatchesSearchFilters,
  parseSearchQuery,
} from '../lib/searchFilters';
import { clearSessionVerifiedFingerprints } from '../lib/safetySession';

export type StageMode = 'text' | 'voice' | 'split';
export type InspectorTab = 'members' | 'pins' | 'media';
export type NoiseSuppressionMode = 'rnnoise' | 'studio' | 'off';
export type VideoCodecPref = 'av1' | 'hevc' | 'h264';
export type MessageDisplayMode = 'cozy' | 'compact';
export type SettingsTab =
  | 'account'
  | 'security'
  | 'voice'
  | 'appearance'
  | 'storage'
  | 'updates';

export const DEFAULT_LOCK_STATUS: AppLockStatus = {
  enabled: false,
  locked: false,
  auto_lock_minutes: 15,
  failed_attempts: 0,
  retry_after_ms: 0,
  storage_encrypted_at_rest: false,
};

const ACTIVITY_PING_THROTTLE_MS = 30_000;
let lastActivityPingMs = 0;
let unlockReloadPromise: Promise<void> | null = null;

export type ActiveModal =
  | null
  | { kind: 'create-join-group'; tab: 'create' | 'join' }
  | { kind: 'invite-ticket'; groupId: GroupId }
  | { kind: 'group-settings'; groupId: GroupId }
  | { kind: 'create-channel'; groupId: GroupId; defaultKind: ChannelKind };

export interface AudioPrefs {
  inputDevice: string;
  outputDevice: string;
  noiseSuppression: NoiseSuppressionMode;
  pttEnabled: boolean;
  pttKeybind: string;
  bluetoothHfpDetected: boolean;
  voiceSounds: boolean;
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

const DRAFTS_STORAGE_KEY = 'truongchat.drafts.v1';
const MUTED_CHANNELS_STORAGE_KEY = 'truongchat.mutedChannels.v1';
const DRAFT_PERSIST_DEBOUNCE_MS = 250;
const MAX_STORED_DRAFTS = 50;
const MAX_DRAFT_CHARS = 8_000;
const MAX_IN_MEMORY_DRAFT_CHARS = 64_000;
const MAX_TOTAL_DRAFT_CHARS = 64_000;

let draftPersistTimerId: ReturnType<typeof setTimeout> | null = null;
let pendingDraftsSnapshot: Record<string, string> | null = null;
let draftFlushListenersAttached = false;

function boundDraftsMap(drafts: Record<string, string>): Record<string, string> {
  const entries = Object.entries(drafts)
    .filter(([, v]) => typeof v === 'string' && v.length > 0)
    .map(([k, v]) => [k, v.length > MAX_DRAFT_CHARS ? v.slice(0, MAX_DRAFT_CHARS) : v] as const);
  const capped =
    entries.length > MAX_STORED_DRAFTS ? entries.slice(-MAX_STORED_DRAFTS) : entries;
  const kept: Array<readonly [string, string]> = [];
  let total = 0;
  for (let i = capped.length - 1; i >= 0; i -= 1) {
    const [k, v] = capped[i];
    const cost = k.length + v.length + 8;
    if (total + cost > MAX_TOTAL_DRAFT_CHARS && kept.length > 0) break;
    kept.push([k, v]);
    total += cost;
  }
  kept.reverse();
  const out: Record<string, string> = {};
  for (const [k, v] of kept) {
    out[k] = v;
  }
  return out;
}

function clearPersistedDrafts(): void {
  if (draftPersistTimerId !== null) {
    clearTimeout(draftPersistTimerId);
    draftPersistTimerId = null;
  }
  pendingDraftsSnapshot = null;
  if (typeof localStorage === 'undefined') return;
  try {
    localStorage.removeItem(DRAFTS_STORAGE_KEY);
  } catch {
    // Ignore storage errors.
  }
}

function flushPendingDrafts(): void {
  if (draftPersistTimerId !== null) {
    clearTimeout(draftPersistTimerId);
    draftPersistTimerId = null;
  }
  if (pendingDraftsSnapshot !== null) {
    const { enabled, locked } = useChatStore.getState().lockStatus;
    if (enabled || locked) {
      pendingDraftsSnapshot = null;
      clearPersistedDrafts();
      return;
    }
    saveJsonToStorage(DRAFTS_STORAGE_KEY, boundDraftsMap(pendingDraftsSnapshot));
    pendingDraftsSnapshot = null;
  }
}

function ensureDraftFlushListeners(): void {
  if (draftFlushListenersAttached || typeof window === 'undefined') return;
  draftFlushListenersAttached = true;
  window.addEventListener('beforeunload', flushPendingDrafts);
  window.addEventListener('pagehide', flushPendingDrafts);
}

function scheduleDraftPersist(drafts: Record<string, string>): void {
  ensureDraftFlushListeners();
  pendingDraftsSnapshot = drafts;
  if (draftPersistTimerId !== null) {
    clearTimeout(draftPersistTimerId);
  }
  draftPersistTimerId = setTimeout(() => {
    draftPersistTimerId = null;
    if (pendingDraftsSnapshot !== null) {
      const { enabled, locked } = useChatStore.getState().lockStatus;
      if (enabled || locked) {
        pendingDraftsSnapshot = null;
        clearPersistedDrafts();
        return;
      }
      saveJsonToStorage(DRAFTS_STORAGE_KEY, boundDraftsMap(pendingDraftsSnapshot));
      pendingDraftsSnapshot = null;
    }
  }, DRAFT_PERSIST_DEBOUNCE_MS);
}

function persistDraftsImmediately(drafts: Record<string, string>): void {
  if (draftPersistTimerId !== null) {
    clearTimeout(draftPersistTimerId);
    draftPersistTimerId = null;
  }
  pendingDraftsSnapshot = null;
  const { enabled, locked } = useChatStore.getState().lockStatus;
  if (enabled || locked) {
    clearPersistedDrafts();
    return;
  }
  saveJsonToStorage(DRAFTS_STORAGE_KEY, boundDraftsMap(drafts));
}

function loadStringMapFromStorage(key: string): Record<string, string> {
  if (typeof localStorage === 'undefined') return {};
  try {
    const raw = localStorage.getItem(key);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return {};
    const out: Record<string, string> = {};
    for (const [k, v] of Object.entries(parsed)) {
      if (typeof v === 'string' && v.length > 0) out[k] = v;
    }
    return key === DRAFTS_STORAGE_KEY ? boundDraftsMap(out) : out;
  } catch {
    return {};
  }
}

function loadBoolMapFromStorage(key: string): Record<string, boolean> {
  if (typeof localStorage === 'undefined') return {};
  try {
    const raw = localStorage.getItem(key);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return {};
    const out: Record<string, boolean> = {};
    for (const [k, v] of Object.entries(parsed)) {
      if (v === true) out[k] = true;
    }
    return out;
  } catch {
    return {};
  }
}

function saveJsonToStorage(key: string, value: unknown): void {
  if (typeof localStorage === 'undefined') return;
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // Ignore storage quota or privacy-mode errors.
  }
}

function messageMentionsDisplayName(content: string, displayName: string): boolean {
  const target = displayName.trim().toLowerCase();
  if (!target) return false;
  const lower = content.toLowerCase();
  const needle = `@${target}`;
  let idx = lower.indexOf(needle);
  while (idx !== -1) {
    const before = idx === 0 ? '' : lower[idx - 1];
    const after = lower[idx + needle.length] ?? '';
    const beforeOk = idx === 0 || /[\s(]/.test(before);
    const afterOk = after === '' || /[\s.,!?;:)\]]/.test(after);
    if (beforeOk && afterOk) return true;
    idx = lower.indexOf(needle, idx + 1);
  }
  return false;
}

function findGroupIdForChannel(
  channelsByGroup: Record<GroupId, ChannelMeta[]>,
  channelId: ChannelId,
): GroupId | null {
  for (const [gid, list] of Object.entries(channelsByGroup)) {
    if (list.some((c) => c.id === channelId)) return gid;
  }
  return null;
}

export interface SendErrorRecord {
  content: string;
  linkPreview: LinkPreview | null;
  error: string;
}

export const MAX_INACTIVE_CHANNEL_MESSAGES = 150;
export const MAX_TOTAL_CACHED_MESSAGES = 1500;
export const MESSAGE_PAGE_LIMIT = 50;
export const EVENT_COALESCE_INTERVAL_MS = 50;
export const TYPING_EXPIRY_MS = 6_000;

const typingTimestamps = new Map<ChannelId, Map<PeerId, number>>();
let typingExpiryTimerId: ReturnType<typeof setTimeout> | null = null;

function clearTypingTracking(): void {
  if (typingExpiryTimerId !== null) {
    clearTimeout(typingExpiryTimerId);
    typingExpiryTimerId = null;
  }
  typingTimestamps.clear();
}

function scheduleTypingExpiry(
  set: (partial: Partial<ChatStore> | ((s: ChatStore) => Partial<ChatStore>)) => void,
): void {
  if (typingExpiryTimerId !== null) {
    clearTimeout(typingExpiryTimerId);
    typingExpiryTimerId = null;
  }
  let earliest = Infinity;
  for (const peers of typingTimestamps.values()) {
    for (const ts of peers.values()) {
      const expiresAt = ts + TYPING_EXPIRY_MS;
      if (expiresAt < earliest) earliest = expiresAt;
    }
  }
  if (!Number.isFinite(earliest)) return;
  const delay = Math.max(0, earliest - Date.now());
  typingExpiryTimerId = setTimeout(() => {
    typingExpiryTimerId = null;
    const now = Date.now();
    const expiredByChannel = new Map<ChannelId, PeerId[]>();
    for (const [channelId, peers] of typingTimestamps.entries()) {
      for (const [peerId, ts] of peers.entries()) {
        if (now - ts >= TYPING_EXPIRY_MS) {
          peers.delete(peerId);
          const list = expiredByChannel.get(channelId);
          if (list) list.push(peerId);
          else expiredByChannel.set(channelId, [peerId]);
        }
      }
      if (peers.size === 0) {
        typingTimestamps.delete(channelId);
      }
    }
    if (expiredByChannel.size > 0) {
      set((s) => {
        let changed = false;
        const nextTyping = { ...s.typingByChannel };
        for (const [channelId, expiredPeers] of expiredByChannel.entries()) {
          const existing = s.typingByChannel[channelId];
          if (!existing || existing.length === 0) continue;
          const expiredSet = new Set(expiredPeers);
          const filtered = existing.filter((id) => !expiredSet.has(id));
          if (filtered.length !== existing.length) {
            nextTyping[channelId] = filtered;
            changed = true;
          }
        }
        return changed ? { typingByChannel: nextTyping } : s;
      });
    }
    scheduleTypingExpiry(set);
  }, delay);
}

interface TrimResult {
  messagesByChannel: Record<ChannelId, ChatMessage[]>;
  hasMoreByChannel: Record<ChannelId, boolean>;
  trimmed: boolean;
}

function touchChannelAccessOrder(order: ChannelId[], channelId: ChannelId): ChannelId[] {
  if (order[order.length - 1] === channelId) return order;
  const next = order.filter((id) => id !== channelId);
  next.push(channelId);
  return next;
}

function trimChannelCache(
  messagesByChannel: Record<ChannelId, ChatMessage[]>,
  hasMoreByChannel: Record<ChannelId, boolean>,
  activeChannelId: ChannelId | null,
  channelAccessOrder: ChannelId[],
): TrimResult {
  let nextMessages = messagesByChannel;
  let nextHasMore = hasMoreByChannel;
  let trimmed = false;

  const ensureCopies = () => {
    if (!trimmed) {
      nextMessages = { ...messagesByChannel };
      nextHasMore = { ...hasMoreByChannel };
      trimmed = true;
    }
  };

  let total = 0;
  for (const [cid, list] of Object.entries(messagesByChannel)) {
    if (cid !== activeChannelId && list.length > MAX_INACTIVE_CHANNEL_MESSAGES) {
      ensureCopies();
      nextMessages[cid] = list.slice(-MAX_INACTIVE_CHANNEL_MESSAGES);
      nextHasMore[cid] = true;
      total += MAX_INACTIVE_CHANNEL_MESSAGES;
    } else {
      total += list.length;
    }
  }

  if (total > MAX_TOTAL_CACHED_MESSAGES) {
    const knownKeys = Object.keys(nextMessages);
    const seen = new Set<ChannelId>();
    const lruOrder: ChannelId[] = [];
    for (const cid of knownKeys) {
      if (!channelAccessOrder.includes(cid)) {
        seen.add(cid);
        lruOrder.push(cid);
      }
    }
    for (const cid of channelAccessOrder) {
      if (!seen.has(cid) && cid in nextMessages) {
        seen.add(cid);
        lruOrder.push(cid);
      }
    }

    for (const cid of lruOrder) {
      if (total <= MAX_TOTAL_CACHED_MESSAGES) break;
      if (cid === activeChannelId) continue;
      const list = nextMessages[cid];
      if (!list || list.length === 0) continue;
      const excess = total - MAX_TOTAL_CACHED_MESSAGES;
      const dropCount = Math.min(list.length, excess);
      if (dropCount <= 0) continue;
      ensureCopies();
      nextMessages[cid] = dropCount >= list.length ? [] : list.slice(dropCount);
      nextHasMore[cid] = true;
      total -= dropCount;
    }
  }

  return {
    messagesByChannel: nextMessages,
    hasMoreByChannel: nextHasMore,
    trimmed,
  };
}

function mergeUniqueMessagesChronological(
  older: ChatMessage[],
  existing: ChatMessage[],
): ChatMessage[] {
  if (older.length === 0) return existing;
  const existingIds = new Set(existing.map((m) => m.id));
  const seenOlder = new Set<string>();
  const uniqueOlder: ChatMessage[] = [];
  for (const msg of older) {
    if (existingIds.has(msg.id) || seenOlder.has(msg.id)) continue;
    seenOlder.add(msg.id);
    uniqueOlder.push(msg);
  }
  if (uniqueOlder.length === 0) return existing;
  uniqueOlder.sort((a, b) => a.timestamp_ms - b.timestamp_ms);
  return [...uniqueOlder, ...existing];
}

// High-frequency daemon event coalescing buffers (module-scoped, reset in dispose()).
let pendingAudioLevels: Map<PeerId, PeerAudioLevel> = new Map();
let pendingStreamStats: StreamStatsSnapshot | null = null;
let hasPendingStreamStats = false;
let pendingBlobProgress: Map<string, BlobTransferProgress> = new Map();
let pendingMessagesByChannel: Map<ChannelId, ChatMessage[]> = new Map();
let coalesceTimerId: ReturnType<typeof setTimeout> | null = null;
let coalesceRafId: number | null = null;
const inflightOlderFetches = new Set<ChannelId>();

function cancelScheduledFlush(): void {
  if (coalesceTimerId !== null) {
    clearTimeout(coalesceTimerId);
    coalesceTimerId = null;
  }
  if (coalesceRafId !== null && typeof cancelAnimationFrame === 'function') {
    cancelAnimationFrame(coalesceRafId);
    coalesceRafId = null;
  }
}

function resetCoalesceBuffers(): void {
  cancelScheduledFlush();
  pendingAudioLevels = new Map();
  pendingStreamStats = null;
  hasPendingStreamStats = false;
  pendingBlobProgress = new Map();
  pendingMessagesByChannel = new Map();
  inflightOlderFetches.clear();
}

function hasPendingCoalescedEvents(): boolean {
  return (
    pendingAudioLevels.size > 0 ||
    hasPendingStreamStats ||
    pendingBlobProgress.size > 0 ||
    pendingMessagesByChannel.size > 0
  );
}

interface ChatStore {
  initialized: boolean;
  ready: boolean;
  daemonConnected: boolean;
  status: DaemonStatus | null;
  identity: LocalIdentitySummary | null;
  groups: GroupSummary[];
  channelsByGroup: Record<GroupId, ChannelMeta[]>;
  membersByGroup: Record<GroupId, MemberRecord[]>;
  emotesByGroup: Record<GroupId, CustomEmote[]>;
  messagesByChannel: Record<ChannelId, ChatMessage[]>;
  hasMoreByChannel: Record<ChannelId, boolean>;
  loadingOlderByChannel: Record<ChannelId, boolean>;
  channelAccessOrder: ChannelId[];
  unreadByChannel: Record<ChannelId, number>;
  mentionsByChannel: Record<ChannelId, number>;
  lastReadMessageIdByChannel: Record<ChannelId, MessageId | null>;
  draftByChannel: Record<ChannelId, string>;
  mutedChannelIds: Record<ChannelId, boolean>;
  sendErrorByChannel: Record<ChannelId, SendErrorRecord>;
  attachmentPreviewUrls: Record<string, string>;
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
  quickSwitcherOpen: boolean;
  shortcutsModalOpen: boolean;
  messageDisplay: MessageDisplayMode;
  localAvatarUrl: string | null;
  localBannerUrl: string | null;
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

  lockStatus: AppLockStatus;
  verifiedPeers: Record<PeerId, boolean>;
  safetyNumberPeerId: PeerId | null;

  unlistenEvents: (() => void) | null;
  bootstrapError: string | null;
  retryingBootstrap: boolean;

  bootstrap: () => Promise<void>;
  retryBootstrap: () => Promise<void>;
  dispose: () => void;
  handleDaemonEvent: (event: DaemonEvent) => void;

  selectGroup: (groupId: GroupId) => Promise<void>;
  selectChannel: (channelId: ChannelId) => Promise<void>;
  selectGroupAndChannel: (groupId: GroupId, channelId: ChannelId) => Promise<void>;
  markChannelRead: (channelId: ChannelId) => void;
  markGroupRead: (groupId: GroupId) => void;
  setChannelDraft: (channelId: ChannelId, draft: string) => void;
  toggleMuteChannel: (channelId: ChannelId) => void;
  clearSendError: (channelId: ChannelId) => void;
  setDaemonConnected: (connected: boolean) => void;
  setStageMode: (mode: StageMode) => void;
  toggleInspector: () => void;
  setInspectorTab: (tab: InspectorTab) => void;
  setSidebarWidth: (width: number) => void;
  openModal: (modal: ActiveModal) => void;
  setQuickSwitcherOpen: (open: boolean) => void;
  setShortcutsModalOpen: (open: boolean) => void;
  setMessageDisplay: (mode: MessageDisplayMode) => void;
  setLocalAvatarUrl: (url: string | null) => void;
  setLocalBannerUrl: (url: string | null) => void;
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

  updateProfile: (patch: Partial<UserProfile>) => Promise<{ ok: boolean; error?: string }>;
  createGroup: (name: string, description: string | null) => Promise<{ ok: boolean; error?: string }>;
  leaveGroup: (groupId: GroupId) => Promise<void>;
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

  sendMessage: (
    content: string,
    linkPreview?: LinkPreview | null,
  ) => Promise<{ ok: boolean; error?: string }>;
  editMessage: (messageId: MessageId, newContent: string) => Promise<void>;
  deleteMessage: (messageId: MessageId) => Promise<void>;
  toggleReaction: (messageId: MessageId, emoji: string, emoteId?: string | null) => Promise<void>;
  togglePin: (messageId: MessageId, pinned: boolean) => Promise<void>;
  loadOlderMessages: (groupId?: GroupId, channelId?: ChannelId) => Promise<void>;
  flushPendingEvents: () => void;
  setReplyToMessage: (msg: ChatMessage | null) => void;
  setEditingMessageId: (id: MessageId | null) => void;
  stageAttachmentPaths: (paths: string[]) => Promise<void>;
  stageAttachmentFiles: (files: File[]) => Promise<void>;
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

  refreshLockStatus: () => Promise<AppLockStatus>;
  enablePasscode: (
    passcode: string,
    autoLockMinutes: number,
  ) => Promise<{ ok: boolean; error?: string }>;
  changePasscode: (
    currentPasscode: string,
    newPasscode: string,
  ) => Promise<{ ok: boolean; error?: string }>;
  disablePasscode: (currentPasscode: string) => Promise<{ ok: boolean; error?: string }>;
  setAutoLockMinutes: (minutes: number) => Promise<{ ok: boolean; error?: string }>;
  lockApp: () => Promise<{ ok: boolean; error?: string }>;
  unlockApp: (passcode: string) => Promise<{ ok: boolean; error?: string }>;
  touchActivity: () => void;
  openSafetyNumber: (peerId: PeerId | null) => void;
  setPeerVerified: (peerId: PeerId, verified: boolean) => Promise<{ ok: boolean; error?: string }>;
  setPeerVerifiedCached: (peerId: PeerId, verified: boolean) => void;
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

function readFileAsRasterDataUrl(file: File): Promise<string | null> {
  const allowed = new Set(['image/png', 'image/jpeg', 'image/webp', 'image/gif', 'image/avif']);
  if (!allowed.has(file.type.toLowerCase())) return Promise.resolve(null);
  return new Promise((resolve) => {
    const reader = new FileReader();
    reader.onload = () => {
      const result = typeof reader.result === 'string' ? reader.result : null;
      resolve(isSafeRasterMediaUrl(result) ? result : null);
    };
    reader.onerror = () => resolve(null);
    reader.readAsDataURL(file);
  });
}

function isSvgFile(name: string, mimeType?: string): boolean {
  return (
    mimeType?.toLowerCase() === 'image/svg+xml' ||
    name.trim().toLowerCase().endsWith('.svg') ||
    name.trim().toLowerCase().endsWith('.svgz')
  );
}

function syntheticBlobHash(seed: string): string {
  let out = '';
  let h = 2166136261;
  for (let i = 0; i < seed.length; i += 1) {
    h ^= seed.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  for (let i = 0; i < 64; i += 1) {
    h ^= i + seed.charCodeAt(i % Math.max(1, seed.length));
    h = Math.imul(h, 16777619);
    out += ((h >>> 0) % 16).toString(16);
  }
  return out;
}

export const useChatStore = create<ChatStore>((set, get) => ({
  initialized: false,
  ready: false,
  daemonConnected: true,
  status: null,
  identity: null,
  groups: [],
  channelsByGroup: {},
  membersByGroup: {},
  emotesByGroup: {},
  messagesByChannel: {},
  hasMoreByChannel: {},
  loadingOlderByChannel: {},
  channelAccessOrder: [],
  unreadByChannel: {},
  mentionsByChannel: {},
  lastReadMessageIdByChannel: {},
  draftByChannel: loadStringMapFromStorage(DRAFTS_STORAGE_KEY),
  mutedChannelIds: loadBoolMapFromStorage(MUTED_CHANNELS_STORAGE_KEY),
  sendErrorByChannel: {},
  attachmentPreviewUrls: {},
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
  quickSwitcherOpen: false,
  shortcutsModalOpen: false,
  messageDisplay: 'cozy',
  localAvatarUrl: null,
  localBannerUrl: null,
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
    voiceSounds: true,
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
  bootstrapError: null,
  retryingBootstrap: false,
  lockStatus: DEFAULT_LOCK_STATUS,
  verifiedPeers: {},
  safetyNumberPeerId: null,

  bootstrap: async () => {
    if (get().initialized) return;
    set({ initialized: true, bootstrapError: null });

    const unlisten = await subscribeDaemonEvents((evt) => {
      get().handleDaemonEvent(evt);
    });
    set({ unlistenEvents: unlisten });

    await loadInitialWorkspace(set, get, [250, 600, 1200]);
  },

  retryBootstrap: async () => {
    if (get().retryingBootstrap) return;
    set({ retryingBootstrap: true, bootstrapError: null });
    try {
      if (!get().unlistenEvents) {
        const unlisten = await subscribeDaemonEvents((evt) => {
          get().handleDaemonEvent(evt);
        });
        set({ unlistenEvents: unlisten });
      }
      await loadInitialWorkspace(set, get, [0]);
    } finally {
      set({ retryingBootstrap: false });
    }
  },

  dispose: () => {
    flushPendingDrafts();
    resetCoalesceBuffers();
    clearTypingTracking();
    lastActivityPingMs = 0;
    unlockReloadPromise = null;
    const fn = get().unlistenEvents;
    if (fn) fn();
    set({
      unlistenEvents: null,
      initialized: false,
      ready: false,
      bootstrapError: null,
      retryingBootstrap: false,
      loadingOlderByChannel: {},
    });
  },

  flushPendingEvents: () => {
    cancelScheduledFlush();
    if (!hasPendingCoalescedEvents()) return;

    const audioBatch = pendingAudioLevels;
    const statsNext = pendingStreamStats;
    const applyStats = hasPendingStreamStats;
    const blobBatch = pendingBlobProgress;
    const msgBatch = pendingMessagesByChannel;

    pendingAudioLevels = new Map();
    pendingStreamStats = null;
    hasPendingStreamStats = false;
    pendingBlobProgress = new Map();
    pendingMessagesByChannel = new Map();

    set((s) => {
      const patch: Partial<ChatStore> = {};

      if (applyStats) {
        patch.streamStats = statsNext;
      }

      if (blobBatch.size > 0) {
        let nextBlobs = s.blobTransfers;
        let changed = false;
        for (const [hash, progress] of blobBatch) {
          const prev = nextBlobs[hash];
          if (
            !prev ||
            prev.bytes_transferred !== progress.bytes_transferred ||
            prev.total_bytes !== progress.total_bytes ||
            prev.state !== progress.state ||
            prev.seeder_count !== progress.seeder_count
          ) {
            if (!changed) {
              nextBlobs = { ...s.blobTransfers };
              changed = true;
            }
            nextBlobs[hash] = progress;
          }
        }
        if (changed) {
          patch.blobTransfers = nextBlobs;
        }
      }

      if (msgBatch.size > 0) {
        let nextMessages = s.messagesByChannel;
        let nextUnread = s.unreadByChannel;
        let nextMentions = s.mentionsByChannel;
        let nextLastRead = s.lastReadMessageIdByChannel;
        let nextGroups = s.groups;
        let msgChanged = false;
        let unreadChanged = false;
        let mentionsChanged = false;
        let lastReadChanged = false;
        let groupsChanged = false;
        const myPeerId = s.identity?.peer_id ?? '';
        const myDisplayName = s.identity?.profile.display_name ?? '';
        const groupUnreadDeltas = new Map<GroupId, { unread: number; mentions: number }>();

        for (const [cid, incoming] of msgBatch) {
          const current = nextMessages[cid] ?? [];
          const existingIds = new Set(current.map((m) => m.id));
          const additions: ChatMessage[] = [];
          for (const msg of incoming) {
            if (!existingIds.has(msg.id)) {
              existingIds.add(msg.id);
              additions.push(msg);
            }
          }
          if (additions.length > 0) {
            if (!msgChanged) {
              nextMessages = { ...s.messagesByChannel };
              msgChanged = true;
            }
            nextMessages[cid] = [...current, ...additions];

            if (cid !== s.activeChannelId && !s.mutedChannelIds[cid]) {
              if (!unreadChanged) {
                nextUnread = { ...s.unreadByChannel };
                unreadChanged = true;
              }
              const prevCount = nextUnread[cid] ?? 0;
              nextUnread[cid] = prevCount + additions.length;
              let addedMentions = 0;
              if (myDisplayName) {
                for (const msg of additions) {
                  if (
                    msg.author_id !== myPeerId &&
                    !msg.deleted &&
                    messageMentionsDisplayName(msg.content, myDisplayName)
                  ) {
                    addedMentions += 1;
                  }
                }
              }
              if (addedMentions > 0) {
                if (!mentionsChanged) {
                  nextMentions = { ...s.mentionsByChannel };
                  mentionsChanged = true;
                }
                nextMentions[cid] = (nextMentions[cid] ?? 0) + addedMentions;
              }
              const ownerGroupId =
                additions[0]?.group_id ?? findGroupIdForChannel(s.channelsByGroup, cid);
              if (ownerGroupId) {
                const prevDelta = groupUnreadDeltas.get(ownerGroupId) ?? { unread: 0, mentions: 0 };
                groupUnreadDeltas.set(ownerGroupId, {
                  unread: prevDelta.unread + additions.length,
                  mentions: prevDelta.mentions + addedMentions,
                });
              }
              if (prevCount === 0 && !(cid in nextLastRead)) {
                if (!lastReadChanged) {
                  nextLastRead = { ...s.lastReadMessageIdByChannel };
                  lastReadChanged = true;
                }
                nextLastRead[cid] = current[current.length - 1]?.id ?? null;
              }
            }
          }
        }
        if (groupUnreadDeltas.size > 0) {
          nextGroups = s.groups.map((g) => {
            const delta = groupUnreadDeltas.get(g.id);
            if (!delta) return g;
            groupsChanged = true;
            return {
              ...g,
              unread_count: g.unread_count + delta.unread,
              mention_count: g.mention_count + delta.mentions,
            };
          });
        }
        if (msgChanged) {
          const trimmed = trimChannelCache(
            nextMessages,
            s.hasMoreByChannel,
            s.activeChannelId,
            s.channelAccessOrder,
          );
          patch.messagesByChannel = trimmed.messagesByChannel;
          if (trimmed.trimmed) {
            patch.hasMoreByChannel = trimmed.hasMoreByChannel;
          }
        }
        if (unreadChanged) {
          patch.unreadByChannel = nextUnread;
        }
        if (mentionsChanged) {
          patch.mentionsByChannel = nextMentions;
        }
        if (lastReadChanged) {
          patch.lastReadMessageIdByChannel = nextLastRead;
        }
        if (groupsChanged) {
          patch.groups = nextGroups;
        }
      }

      if (audioBatch.size > 0) {
        let nextLevels = s.audioLevelsByPeer;
        let levelsChanged = false;
        const speakingMap = new Map<PeerId, boolean>();
        for (const [peerId, lvl] of audioBatch) {
          speakingMap.set(peerId, lvl.is_speaking);
          const prev = nextLevels[peerId];
          if (
            !prev ||
            prev.is_speaking !== lvl.is_speaking ||
            Math.abs(prev.rms_db - lvl.rms_db) >= 0.25
          ) {
            if (!levelsChanged) {
              nextLevels = { ...s.audioLevelsByPeer };
              levelsChanged = true;
            }
            nextLevels[peerId] = lvl;
          }
        }
        if (levelsChanged) {
          patch.audioLevelsByPeer = nextLevels;
        }

        const nextVoiceByGroup: Record<GroupId, VoicePresenceSnapshot[]> = {};
        let voiceChanged = false;
        for (const [gid, snaps] of Object.entries(s.voiceByGroup)) {
          let groupChanged = false;
          const mappedSnaps = snaps.map((snap) => {
            let snapChanged = false;
            const mappedParticipants = snap.participants.map((p) => {
              const speaking = speakingMap.get(p.peer_id);
              if (speaking !== undefined && speaking !== p.speaking) {
                snapChanged = true;
                return { ...p, speaking };
              }
              return p;
            });
            if (snapChanged) {
              groupChanged = true;
              return { ...snap, participants: mappedParticipants };
            }
            return snap;
          });
          if (groupChanged) {
            voiceChanged = true;
            nextVoiceByGroup[gid] = mappedSnaps;
          } else {
            nextVoiceByGroup[gid] = snaps;
          }
        }
        if (voiceChanged) {
          patch.voiceByGroup = nextVoiceByGroup;
        }
      }

      return Object.keys(patch).length > 0 ? patch : s;
    });
  },

  handleDaemonEvent: (event) => {
    const scheduleFlush = () => {
      if (coalesceTimerId !== null || coalesceRafId !== null) return;
      const runFlush = () => {
        coalesceTimerId = null;
        coalesceRafId = null;
        get().flushPendingEvents();
      };
      if (typeof requestAnimationFrame === 'function') {
        coalesceTimerId = setTimeout(() => {
          coalesceTimerId = null;
          if (typeof requestAnimationFrame === 'function') {
            coalesceRafId = requestAnimationFrame(runFlush);
          } else {
            runFlush();
          }
        }, EVENT_COALESCE_INTERVAL_MS);
      } else {
        coalesceTimerId = setTimeout(runFlush, EVENT_COALESCE_INTERVAL_MS);
      }
    };
    if (typeof event === 'string') {
      if (event === 'AppLocked') {
        if (draftPersistTimerId !== null) {
          clearTimeout(draftPersistTimerId);
          draftPersistTimerId = null;
        }
        pendingDraftsSnapshot = null;
        resetCoalesceBuffers();
        lastActivityPingMs = 0;
        useAppStore.getState().setPage('home');
        set((s) => ({
          ...buildClearedSensitiveState(s.attachmentPreviewUrls),
          lockStatus: {
            ...s.lockStatus,
            enabled: true,
            locked: true,
          },
        }));
      }
      return;
    }
    if ('AppUnlocked' in event) {
      const nextLock = event.AppUnlocked;
      set({ lockStatus: nextLock });
      void reloadUnlockedWorkspace(set, get);
      return;
    }
    if ('PeerVerificationChanged' in event) {
      const { peer_id, verified } = event.PeerVerificationChanged;
      set((s) => ({
        verifiedPeers: {
          ...s.verifiedPeers,
          [peer_id]: verified,
        },
      }));
      return;
    }
    if ('StatusChanged' in event) {
      set({ status: event.StatusChanged, daemonConnected: event.StatusChanged.running !== false });
      return;
    }
    if (get().lockStatus.locked) {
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
      let fallbackToSelect: string | null = null;
      set((s) => {
        const remaining = (s.channelsByGroup[group_id] ?? []).filter((c) => c.id !== channel_id);
        const wasActive = s.activeGroupId === group_id && s.activeChannelId === channel_id;
        const nextDrafts = { ...s.draftByChannel };
        const nextMuted = { ...s.mutedChannelIds };
        const nextErrors = { ...s.sendErrorByChannel };
        const hadDraft = channel_id in nextDrafts;
        const hadMuted = channel_id in nextMuted;
        delete nextDrafts[channel_id];
        delete nextMuted[channel_id];
        delete nextErrors[channel_id];
        if (hadDraft) persistDraftsImmediately(nextDrafts);
        if (hadMuted) saveJsonToStorage(MUTED_CHANNELS_STORAGE_KEY, nextMuted);
        if (!wasActive) {
          return {
            channelsByGroup: {
              ...s.channelsByGroup,
              [group_id]: remaining,
            },
            draftByChannel: nextDrafts,
            mutedChannelIds: nextMuted,
            sendErrorByChannel: nextErrors,
          };
        }
        const fallback = remaining.find((c) => c.kind === 'Text') ?? remaining[0] ?? null;
        if (fallback && fallback.kind === 'Text') {
          fallbackToSelect = fallback.id;
        }
        return {
          channelsByGroup: {
            ...s.channelsByGroup,
            [group_id]: remaining,
          },
          draftByChannel: nextDrafts,
          mutedChannelIds: nextMuted,
          sendErrorByChannel: nextErrors,
          activeChannelId: fallback?.id ?? null,
          stageMode: fallback?.kind === 'Voice' ? 'voice' : 'text',
          replyToMessage: null,
          editingMessageId: null,
        };
      });
      if (fallbackToSelect) {
        void get().selectChannel(fallbackToSelect);
      }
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
      const bucket = pendingMessagesByChannel.get(msg.channel_id);
      if (bucket) {
        if (!bucket.some((m) => m.id === msg.id)) {
          bucket.push(msg);
        }
      } else {
        pendingMessagesByChannel.set(msg.channel_id, [msg]);
      }
      scheduleFlush();
      return;
    }
    if ('MessageEdited' in event) {
      if (pendingMessagesByChannel.size > 0) get().flushPendingEvents();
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
      if (pendingMessagesByChannel.size > 0) get().flushPendingEvents();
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
      if (pendingMessagesByChannel.size > 0) get().flushPendingEvents();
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
      let channelMap = typingTimestamps.get(t.channel_id);
      if (t.is_typing) {
        if (!channelMap) {
          channelMap = new Map();
          typingTimestamps.set(t.channel_id, channelMap);
        }
        channelMap.set(t.peer_id, Date.now());
      } else if (channelMap) {
        channelMap.delete(t.peer_id);
        if (channelMap.size === 0) {
          typingTimestamps.delete(t.channel_id);
        }
      }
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
      scheduleTypingExpiry(set);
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
        // Someone who switched channels is only in the new one.
        const here = new Set(snap.participants.map((p) => p.peer_id));
        const others = list.map((v) =>
          v.channel_id === snap.channel_id
            ? snap
            : v.participants.some((p) => here.has(p.peer_id))
              ? { ...v, participants: v.participants.filter((p) => !here.has(p.peer_id)) }
              : v,
        );
        const own =
          ownCall(s, [snap]) ??
          (s.identity && s.joinedVoiceChannelId === snap.channel_id ? leftVoice(s) : {});
        return {
          ...own,
          voiceByGroup: {
            ...s.voiceByGroup,
            [snap.group_id]: exists ? others : [...others, snap],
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
      pendingBlobProgress.set(p.blob_hash, p);
      scheduleFlush();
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
      for (const lvl of event.AudioLevels) {
        pendingAudioLevels.set(lvl.peer_id, lvl);
      }
      scheduleFlush();
      return;
    }
    if ('AudioDeviceChanged' in event) {
      const devices = event.AudioDeviceChanged;
      const currentConfig = get().voiceConfig;
      const inputMissing = Boolean(
        currentConfig?.input_device_id &&
          !devices.some((d) => d.is_input && d.id === currentConfig.input_device_id),
      );
      const outputMissing = Boolean(
        currentConfig?.output_device_id &&
          !devices.some((d) => !d.is_input && d.id === currentConfig.output_device_id),
      );
      if (currentConfig && (inputMissing || outputMissing)) {
        const nextConfig: VoiceConfig = {
          ...currentConfig,
          input_device_id: inputMissing ? null : currentConfig.input_device_id,
          output_device_id: outputMissing ? null : currentConfig.output_device_id,
        };
        set({ audioDevices: devices, voiceConfig: nextConfig });
        toast.info('Audio device disconnected — switched to system default.');
        return;
      }
      set({ audioDevices: devices });
      return;
    }
    if ('RelayTreeUpdated' in event) {
      set({ relayTree: event.RelayTreeUpdated });
      return;
    }
    if ('StreamStatsUpdated' in event) {
      pendingStreamStats = event.StreamStatsUpdated;
      hasPendingStreamStats = true;
      scheduleFlush();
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
    flushPendingDrafts();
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

    if (get().lockStatus.locked) return;

    set((s) => ({
      channelsByGroup: { ...s.channelsByGroup, [groupId]: channels },
      membersByGroup: { ...s.membersByGroup, [groupId]: members },
      emotesByGroup: { ...s.emotesByGroup, [groupId]: emotes },
      voiceByGroup: { ...s.voiceByGroup, [groupId]: voice },
      ...ownCall(s, voice),
    }));

    const firstText = channels.find((c) => c.kind === 'Text') ?? channels[0];
    if (firstText) {
      await get().selectChannel(firstText.id);
    } else {
      set({ activeChannelId: null });
    }
  },

  selectChannel: async (channelId) => {
    flushPendingDrafts();
    const groupId = get().activeGroupId;
    if (!groupId) return;
    if (pendingMessagesByChannel.size > 0) get().flushPendingEvents();

    const ch = (get().channelsByGroup[groupId] ?? []).find((c) => c.id === channelId);
    set((s) => {
      const nextOrder = touchChannelAccessOrder(s.channelAccessOrder, channelId);
      const trimmed = trimChannelCache(
        s.messagesByChannel,
        s.hasMoreByChannel,
        channelId,
        nextOrder,
      );
      const clearedUnread = s.unreadByChannel[channelId] ?? 0;
      const clearedMentions = s.mentionsByChannel[channelId] ?? 0;
      const nextUnread = clearedUnread
        ? { ...s.unreadByChannel, [channelId]: 0 }
        : s.unreadByChannel;
      const nextMentions = clearedMentions
        ? { ...s.mentionsByChannel, [channelId]: 0 }
        : s.mentionsByChannel;
      const nextGroups =
        clearedUnread > 0 || clearedMentions > 0
          ? s.groups.map((g) =>
              g.id === groupId
                ? {
                    ...g,
                    unread_count: Math.max(0, g.unread_count - clearedUnread),
                    mention_count: Math.max(0, g.mention_count - clearedMentions),
                  }
                : g,
            )
          : s.groups;
      const nextLastRead =
        s.activeChannelId && s.activeChannelId !== channelId && s.activeChannelId in s.lastReadMessageIdByChannel
          ? { ...s.lastReadMessageIdByChannel, [s.activeChannelId]: null }
          : s.lastReadMessageIdByChannel;
      return {
        activeChannelId: channelId,
        channelAccessOrder: nextOrder,
        messagesByChannel: trimmed.messagesByChannel,
        hasMoreByChannel: trimmed.hasMoreByChannel,
        unreadByChannel: nextUnread,
        mentionsByChannel: nextMentions,
        groups: nextGroups,
        lastReadMessageIdByChannel: nextLastRead,
        replyToMessage: null,
        editingMessageId: null,
        stageMode: ch?.kind === 'Voice' ? 'voice' : 'text',
      };
    });

    if (ch?.kind === 'Voice') {
      return;
    }

    const res = await daemonRequest({
      GetMessages: {
        group_id: groupId,
        channel_id: channelId,
        before_timestamp_ms: null,
        limit: MESSAGE_PAGE_LIMIT,
      },
    }).catch(() => null);

    if (hasVariant(res, 'Messages')) {
      if (get().lockStatus.locked) return;
      set((s) => {
        const nextOrder = touchChannelAccessOrder(s.channelAccessOrder, channelId);
        const existing = s.messagesByChannel[channelId] ?? [];
        const nextList =
          existing.length > res.Messages.messages.length
            ? mergeUniqueMessagesChronological(existing, res.Messages.messages)
            : res.Messages.messages;
        const mergedMessages = {
          ...s.messagesByChannel,
          [channelId]: nextList,
        };
        const mergedHasMore = {
          ...s.hasMoreByChannel,
          [channelId]:
            existing.length > res.Messages.messages.length
              ? Boolean(s.hasMoreByChannel[channelId] || res.Messages.has_more)
              : res.Messages.has_more,
        };
        const trimmed = trimChannelCache(
          mergedMessages,
          mergedHasMore,
          s.activeChannelId,
          nextOrder,
        );
        return {
          channelAccessOrder: nextOrder,
          messagesByChannel: trimmed.messagesByChannel,
          hasMoreByChannel: trimmed.hasMoreByChannel,
        };
      });
    }
  },

  selectGroupAndChannel: async (groupId, channelId) => {
    const state = get();
    if (state.activeGroupId !== groupId) {
      await state.selectGroup(groupId);
    }
    const ch = (get().channelsByGroup[groupId] ?? []).find((c) => c.id === channelId);
    if (ch?.kind === 'Voice') {
      await get().joinVoice(groupId, channelId);
    } else {
      await get().selectChannel(channelId);
    }
  },

  markChannelRead: (channelId) =>
    set((s) => {
      const clearedUnread = s.unreadByChannel[channelId] ?? 0;
      const clearedMentions = s.mentionsByChannel[channelId] ?? 0;
      if (
        clearedUnread === 0 &&
        clearedMentions === 0 &&
        s.lastReadMessageIdByChannel[channelId] == null
      ) {
        return s;
      }
      const ownerGroupId = findGroupIdForChannel(s.channelsByGroup, channelId);
      const nextGroups =
        ownerGroupId && (clearedUnread > 0 || clearedMentions > 0)
          ? s.groups.map((g) =>
              g.id === ownerGroupId
                ? {
                    ...g,
                    unread_count: Math.max(0, g.unread_count - clearedUnread),
                    mention_count: Math.max(0, g.mention_count - clearedMentions),
                  }
                : g,
            )
          : s.groups;
      return {
        unreadByChannel: { ...s.unreadByChannel, [channelId]: 0 },
        mentionsByChannel: { ...s.mentionsByChannel, [channelId]: 0 },
        lastReadMessageIdByChannel: { ...s.lastReadMessageIdByChannel, [channelId]: null },
        groups: nextGroups,
      };
    }),

  markGroupRead: (groupId) =>
    set((s) => {
      const channels = s.channelsByGroup[groupId] ?? [];
      const group = s.groups.find((g) => g.id === groupId);
      const hasChannelDirty = channels.some(
        (c) =>
          (s.unreadByChannel[c.id] ?? 0) > 0 ||
          (s.mentionsByChannel[c.id] ?? 0) > 0 ||
          s.lastReadMessageIdByChannel[c.id] != null,
      );
      const hasGroupDirty = Boolean(
        group && (group.unread_count > 0 || group.mention_count > 0),
      );
      if (!hasChannelDirty && !hasGroupDirty) {
        return s;
      }
      const nextUnread = { ...s.unreadByChannel };
      const nextMentions = { ...s.mentionsByChannel };
      const nextLastRead = { ...s.lastReadMessageIdByChannel };
      for (const ch of channels) {
        nextUnread[ch.id] = 0;
        nextMentions[ch.id] = 0;
        nextLastRead[ch.id] = null;
      }
      const nextGroups = s.groups.map((g) =>
        g.id === groupId ? { ...g, unread_count: 0, mention_count: 0 } : g,
      );
      return {
        unreadByChannel: nextUnread,
        mentionsByChannel: nextMentions,
        lastReadMessageIdByChannel: nextLastRead,
        groups: nextGroups,
      };
    }),

  setChannelDraft: (channelId, draft) =>
    set((s) => {
      const bounded =
        draft.length > MAX_IN_MEMORY_DRAFT_CHARS
          ? draft.slice(0, MAX_IN_MEMORY_DRAFT_CHARS)
          : draft;
      const prev = s.draftByChannel[channelId] ?? '';
      if (prev === bounded) return s;
      const next = { ...s.draftByChannel };
      if (bounded.length === 0) {
        delete next[channelId];
      } else {
        delete next[channelId];
        next[channelId] = bounded;
      }
      if (s.lockStatus.enabled || s.lockStatus.locked) {
        clearPersistedDrafts();
      } else {
        scheduleDraftPersist(next);
      }
      return { draftByChannel: next };
    }),

  toggleMuteChannel: (channelId) =>
    set((s) => {
      const next = { ...s.mutedChannelIds };
      if (next[channelId]) {
        delete next[channelId];
      } else {
        next[channelId] = true;
      }
      saveJsonToStorage(MUTED_CHANNELS_STORAGE_KEY, next);
      return { mutedChannelIds: next };
    }),

  clearSendError: (channelId) =>
    set((s) => {
      if (!(channelId in s.sendErrorByChannel)) return s;
      const next = { ...s.sendErrorByChannel };
      delete next[channelId];
      return { sendErrorByChannel: next };
    }),

  setDaemonConnected: (connected) =>
    set((s) => (s.daemonConnected === connected ? s : { daemonConnected: connected })),

  setStageMode: (mode) => set({ stageMode: mode }),
  toggleInspector: () => set((s) => ({ inspectorOpen: !s.inspectorOpen })),
  setInspectorTab: (tab) => set({ inspectorTab: tab, inspectorOpen: true }),
  setSidebarWidth: (width) => set({ sidebarWidth: Math.max(196, Math.min(340, width)) }),
  openModal: (modal) => set({ activeModal: modal }),
  setQuickSwitcherOpen: (open) => set({ quickSwitcherOpen: open }),
  setShortcutsModalOpen: (open) => set({ shortcutsModalOpen: open }),
  setMessageDisplay: (mode) => set({ messageDisplay: mode }),
  setLocalAvatarUrl: (url) => set({ localAvatarUrl: url }),
  setLocalBannerUrl: (url) => set({ localBannerUrl: url }),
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

  updateProfile: async (patch) => {
    const current = get().identity;
    if (!current) {
      return { ok: false, error: 'Profile is still loading.' };
    }
    const nextProfile: UserProfile = {
      ...current.profile,
      ...patch,
    };
    const res = await daemonRequest({ UpdateProfile: { profile: nextProfile } }).catch((err) => ({
      Error: { code: 'PROFILE_FAILED', message: err instanceof Error ? err.message : String(err) },
    }));
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    const updatedIdentity = hasVariant(res, 'Identity')
      ? res.Identity
      : { ...current, profile: nextProfile };
    set((s) => {
      const nextMembersByGroup: Record<GroupId, MemberRecord[]> = {};
      for (const [gid, list] of Object.entries(s.membersByGroup)) {
        nextMembersByGroup[gid] = list.map((m) =>
          m.peer_id === updatedIdentity.peer_id ? { ...m, profile: updatedIdentity.profile } : m,
        );
      }
      return {
        identity: updatedIdentity,
        membersByGroup: nextMembersByGroup,
      };
    });
    return { ok: true };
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

  leaveGroup: async (groupId) => {
    if (get().joinedVoiceGroupId === groupId) {
      await get().leaveVoice();
    }
    const removedChannelIds = new Set((get().channelsByGroup[groupId] ?? []).map((c) => c.id));
    await daemonRequest({ LeaveGroup: { group_id: groupId } }).catch(() => null);
    const remaining = get().groups.filter((g) => g.id !== groupId);
    const wasActive = get().activeGroupId === groupId;
    set((s) => {
      const nextDrafts = { ...s.draftByChannel };
      const nextMuted = { ...s.mutedChannelIds };
      const nextErrors = { ...s.sendErrorByChannel };
      let draftsChanged = false;
      let mutedChanged = false;
      for (const cid of removedChannelIds) {
        if (cid in nextDrafts) {
          delete nextDrafts[cid];
          draftsChanged = true;
        }
        if (cid in nextMuted) {
          delete nextMuted[cid];
          mutedChanged = true;
        }
        delete nextErrors[cid];
      }
      if (draftsChanged) persistDraftsImmediately(nextDrafts);
      else flushPendingDrafts();
      if (mutedChanged) saveJsonToStorage(MUTED_CHANNELS_STORAGE_KEY, nextMuted);
      return {
        groups: remaining,
        draftByChannel: nextDrafts,
        mutedChannelIds: nextMuted,
        sendErrorByChannel: nextErrors,
        activeGroupId: wasActive ? (remaining[0]?.id ?? null) : s.activeGroupId,
        activeChannelId: wasActive ? null : s.activeChannelId,
        ...(wasActive
          ? {
              stageMode: 'text' as StageMode,
              replyToMessage: null,
              editingMessageId: null,
              searchOpen: false,
              searchResults: [],
            }
          : {}),
      };
    });
    if (wasActive && remaining[0]) {
      await get().selectGroup(remaining[0].id);
    }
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
    const remaining = (get().channelsByGroup[groupId] ?? []).filter((c) => c.id !== channelId);
    const wasActive = get().activeGroupId === groupId && get().activeChannelId === channelId;
    const fallback = wasActive
      ? (remaining.find((c) => c.kind === 'Text') ?? remaining[0] ?? null)
      : null;

    set((s) => {
      const nextDrafts = { ...s.draftByChannel };
      const nextMuted = { ...s.mutedChannelIds };
      const nextErrors = { ...s.sendErrorByChannel };
      const hadDraft = channelId in nextDrafts;
      const hadMuted = channelId in nextMuted;
      delete nextDrafts[channelId];
      delete nextMuted[channelId];
      delete nextErrors[channelId];
      if (hadDraft) persistDraftsImmediately(nextDrafts);
      if (hadMuted) saveJsonToStorage(MUTED_CHANNELS_STORAGE_KEY, nextMuted);
      return {
        channelsByGroup: {
          ...s.channelsByGroup,
          [groupId]: remaining,
        },
        draftByChannel: nextDrafts,
        mutedChannelIds: nextMuted,
        sendErrorByChannel: nextErrors,
        ...(wasActive
          ? {
              activeChannelId: fallback?.id ?? null,
              stageMode: fallback?.kind === 'Voice' ? 'voice' : 'text',
              replyToMessage: null,
              editingMessageId: null,
            }
          : {}),
      };
    });

    if (wasActive && fallback && fallback.kind === 'Text') {
      await get().selectChannel(fallback.id);
    }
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
    if (!activeGroupId || !activeChannelId) {
      return { ok: false, error: 'No active channel selected.' };
    }
    const trimmed = content.trim();
    if (!trimmed && pendingAttachments.length === 0) {
      return { ok: false, error: 'Message is empty.' };
    }

    try {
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
          const nextErrors = { ...s.sendErrorByChannel };
          delete nextErrors[activeChannelId];
          const nextDrafts = { ...s.draftByChannel };
          delete nextDrafts[activeChannelId];
          persistDraftsImmediately(nextDrafts);
          return {
            messagesByChannel: { ...s.messagesByChannel, [activeChannelId]: nextList },
            replyToMessage: null,
            pendingAttachments: [],
            sendErrorByChannel: nextErrors,
            draftByChannel: nextDrafts,
            daemonConnected: true,
          };
        });
        return { ok: true };
      }

      if (hasVariant(res, 'Error')) {
        const errorMsg = res.Error.message || "Couldn't send message.";
        set((s) => ({
          sendErrorByChannel: {
            ...s.sendErrorByChannel,
            [activeChannelId]: { content, linkPreview, error: errorMsg },
          },
        }));
        return { ok: false, error: errorMsg };
      }

      const fallbackError = "Couldn't send message.";
      set((s) => ({
        sendErrorByChannel: {
          ...s.sendErrorByChannel,
          [activeChannelId]: { content, linkPreview, error: fallbackError },
        },
      }));
      return { ok: false, error: fallbackError };
    } catch (err) {
      const errorMsg = err instanceof Error ? err.message : "Couldn't send message.";
      set((s) => ({
        sendErrorByChannel: {
          ...s.sendErrorByChannel,
          [activeChannelId]: { content, linkPreview, error: errorMsg },
        },
      }));
      return { ok: false, error: errorMsg };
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

  loadOlderMessages: async (groupIdArg, channelIdArg) => {
    if (pendingMessagesByChannel.size > 0) get().flushPendingEvents();
    const state = get();
    const targetGroupId = groupIdArg ?? state.activeGroupId;
    const targetChannelId = channelIdArg ?? state.activeChannelId;
    if (!targetGroupId || !targetChannelId) return;
    if (inflightOlderFetches.has(targetChannelId)) return;

    const current = state.messagesByChannel[targetChannelId] ?? [];
    const oldest = current[0]?.timestamp_ms ?? null;
    if (oldest === null) return;

    inflightOlderFetches.add(targetChannelId);
    set((s) => ({
      loadingOlderByChannel: {
        ...s.loadingOlderByChannel,
        [targetChannelId]: true,
      },
    }));

    try {
      const res = await daemonRequest({
        GetMessages: {
          group_id: targetGroupId,
          channel_id: targetChannelId,
          before_timestamp_ms: oldest,
          limit: MESSAGE_PAGE_LIMIT,
        },
      }).catch(() => null);

      if (hasVariant(res, 'Messages')) {
        set((s) => {
          const latestCurrent = s.messagesByChannel[targetChannelId] ?? [];
          const merged = mergeUniqueMessagesChronological(res.Messages.messages, latestCurrent);
          return {
            messagesByChannel: {
              ...s.messagesByChannel,
              [targetChannelId]: merged,
            },
            hasMoreByChannel: {
              ...s.hasMoreByChannel,
              [targetChannelId]: res.Messages.has_more,
            },
          };
        });
      }
    } finally {
      inflightOlderFetches.delete(targetChannelId);
      set((s) => {
        if (!s.loadingOlderByChannel[targetChannelId]) return s;
        return {
          loadingOlderByChannel: {
            ...s.loadingOlderByChannel,
            [targetChannelId]: false,
          },
        };
      });
    }
  },

  setReplyToMessage: (msg) => set({ replyToMessage: msg }),
  setEditingMessageId: (id) => set({ editingMessageId: id }),

  stageAttachmentPaths: async (paths) => {
    const groupId = get().activeGroupId;
    const staged: AttachmentMeta[] = [];
    for (const filePath of paths) {
      const mimeType = guessMime(filePath);
      if (isSvgFile(filePath, mimeType)) {
        toast.error('SVG files are not supported for security reasons. Please upload PNG, JPEG, WebP, GIF, or AVIF.');
        continue;
      }
      const res = await daemonRequest({
        UploadBlob: { file_path: filePath, mime_type: mimeType, group_id: groupId },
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

  stageAttachmentFiles: async (files) => {
    const groupId = get().activeGroupId;
    const staged: AttachmentMeta[] = [];
    const previews: Record<string, string> = {};
    for (const file of files) {
      const fileName = file.name || `image-${Date.now()}.png`;
      const mimeType = file.type || guessMime(fileName);
      if (isSvgFile(fileName, mimeType)) {
        toast.error('SVG files are not supported for security reasons. Please upload PNG, JPEG, WebP, GIF, or AVIF.');
        continue;
      }
      const res = await daemonRequest({
        UploadBlob: { file_path: fileName, mime_type: mimeType, group_id: groupId },
      }).catch(() => null);
      const dataUrl = await readFileAsRasterDataUrl(file);
      if (hasVariant(res, 'BlobUploaded')) {
        const meta = { ...res.BlobUploaded, filename: fileName, mime_type: mimeType, size_bytes: file.size || res.BlobUploaded.size_bytes };
        staged.push(meta);
        if (dataUrl) previews[meta.blob_hash] = dataUrl;
      } else {
        const hash = syntheticBlobHash(`${fileName}-${file.size}-${Date.now()}`);
        staged.push({
          blob_hash: hash,
          filename: fileName,
          mime_type: mimeType,
          size_bytes: file.size,
          width: null,
          height: null,
          blurhash: null,
          thumb_blob_hash: null,
          seeder_count: 1,
        });
        if (dataUrl) previews[hash] = dataUrl;
      }
    }
    if (staged.length > 0) {
      set((s) => ({
        pendingAttachments: [...s.pendingAttachments, ...staged].slice(0, 10),
        attachmentPreviewUrls: { ...s.attachmentPreviewUrls, ...previews },
      }));
    }
  },

  removePendingAttachment: (blobHash) =>
    set((s) => {
      const nextPreviews = { ...s.attachmentPreviewUrls };
      delete nextPreviews[blobHash];
      return {
        pendingAttachments: s.pendingAttachments.filter((a) => a.blob_hash !== blobHash),
        attachmentPreviewUrls: nextPreviews,
      };
    }),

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
    const parsed = parseSearchQuery(query);
    set({ searchQuery: query, searchLoading: true, searchOpen: true });

    const state = get();
    const members = state.membersByGroup[groupId] ?? [];
    const groupChannels = state.channelsByGroup[groupId] ?? [];

    // Filter-only queries (e.g. `has:file`, `has:link`, `from:Alice`) run against cached group messages
    // so they work identically with both the Rust daemon FTS index and mock/offline mode.
    if (parsed.hasFilters && !parsed.textQuery) {
      const localMessages = groupChannels.flatMap((c) => state.messagesByChannel[c.id] ?? []);
      if (get().lockStatus.locked) return;
      set({
        searchLoading: false,
        searchResults: filterMessagesLocally(localMessages, parsed, members, 40),
      });
      return;
    }

    const daemonQuery = parsed.hasFilters ? parsed.textQuery : query;
    const res = await daemonRequest({
      SearchMessages: {
        group_id: groupId,
        channel_id: null,
        query: daemonQuery,
        limit: parsed.hasFilters ? 100 : 40,
      },
    }).catch(() => null);
    if (get().lockStatus.locked) return;
    const rawResults = hasVariant(res, 'SearchResults') ? res.SearchResults : [];
    const nextResults = parsed.hasFilters
      ? rawResults.filter((r) => messageMatchesSearchFilters(r.message, parsed, members)).slice(0, 40)
      : rawResults;
    set({
      searchLoading: false,
      searchResults: nextResults,
    });
  },

  closeSearch: () => set({ searchOpen: false }),

  joinVoice: async (groupId, channelId) => {
    // A call starts with the microphone on; muting before joining has to carry over.
    const { muted, deafened } = get();
    const res = await daemonRequest({
      JoinVoiceChannel: { group_id: groupId, channel_id: channelId },
    }).catch(() => null);
    playVoiceSound('join', get().audioPrefs.voiceSounds);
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
      if (muted || deafened) {
        await daemonRequest({ SetVoiceState: { muted, deafened } }).catch(() => null);
      }
    }
  },

  leaveVoice: async () => {
    await daemonRequest('LeaveVoiceChannel').catch(() => null);
    playVoiceSound('leave', get().audioPrefs.voiceSounds);
    set(leftVoice);
  },

  toggleMute: async () => {
    const nextMuted = !get().muted;
    // Being deafened keeps the microphone off, so unmuting ends both.
    const nextDeafened = nextMuted && get().deafened;
    set({ muted: nextMuted, deafened: nextDeafened });
    playVoiceSound(nextMuted ? 'mute' : 'unmute', get().audioPrefs.voiceSounds);
    await daemonRequest({ SetVoiceState: { muted: nextMuted, deafened: nextDeafened } }).catch(
      () => null,
    );
  },

  toggleDeafen: async () => {
    const nextDeafened = !get().deafened;
    const nextMuted = nextDeafened ? true : get().muted;
    set({ deafened: nextDeafened, muted: nextMuted });
    playVoiceSound(nextDeafened ? 'mute' : 'unmute', get().audioPrefs.voiceSounds);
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

  refreshLockStatus: async () => {
    const res = await daemonRequest('GetLockStatus').catch(() => null);
    if (hasVariant(res, 'LockStatus')) {
      set({ lockStatus: res.LockStatus });
      return res.LockStatus;
    }
    return get().lockStatus;
  },

  enablePasscode: async (passcode, autoLockMinutes) => {
    const res = await daemonRequest({
      EnablePasscode: { passcode, auto_lock_minutes: autoLockMinutes },
    }).catch((err) => ({
      Error: { code: 'LOCK_ERROR', message: err instanceof Error ? err.message : String(err) },
    }));
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    if (hasVariant(res, 'LockStatus')) {
      lastActivityPingMs = Date.now();
      clearPersistedDrafts();
      set({ lockStatus: res.LockStatus });
      return { ok: true };
    }
    return { ok: false, error: 'Could not enable passcode lock.' };
  },

  changePasscode: async (currentPasscode, newPasscode) => {
    const res = await daemonRequest({
      ChangePasscode: { current_passcode: currentPasscode, new_passcode: newPasscode },
    }).catch((err) => ({
      Error: { code: 'LOCK_ERROR', message: err instanceof Error ? err.message : String(err) },
    }));
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    if (hasVariant(res, 'LockStatus')) {
      set({ lockStatus: res.LockStatus });
      return { ok: true };
    }
    return { ok: false, error: 'Could not change passcode.' };
  },

  disablePasscode: async (currentPasscode) => {
    const res = await daemonRequest({
      DisablePasscode: { current_passcode: currentPasscode },
    }).catch((err) => ({
      Error: { code: 'LOCK_ERROR', message: err instanceof Error ? err.message : String(err) },
    }));
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    if (hasVariant(res, 'LockStatus')) {
      set({ lockStatus: res.LockStatus });
      return { ok: true };
    }
    return { ok: false, error: 'Could not disable passcode.' };
  },

  setAutoLockMinutes: async (minutes) => {
    const res = await daemonRequest({
      SetAutoLockMinutes: { minutes },
    }).catch((err) => ({
      Error: { code: 'LOCK_ERROR', message: err instanceof Error ? err.message : String(err) },
    }));
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    if (hasVariant(res, 'LockStatus')) {
      set({ lockStatus: res.LockStatus });
      return { ok: true };
    }
    return { ok: false, error: 'Could not update auto-lock timer.' };
  },

  lockApp: async () => {
    if (!get().lockStatus.enabled) {
      return { ok: false, error: 'Enable a passcode before locking the app.' };
    }
    const res = await daemonRequest('LockApp').catch((err) => ({
      Error: { code: 'LOCK_ERROR', message: err instanceof Error ? err.message : String(err) },
    }));
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    if (draftPersistTimerId !== null) {
      clearTimeout(draftPersistTimerId);
      draftPersistTimerId = null;
    }
    pendingDraftsSnapshot = null;
    resetCoalesceBuffers();
    clearTypingTracking();
    lastActivityPingMs = 0;
    useAppStore.getState().setPage('home');
    set((s) => ({
      ...buildClearedSensitiveState(s.attachmentPreviewUrls),
      lockStatus: hasVariant(res, 'LockStatus')
        ? res.LockStatus
        : { ...s.lockStatus, enabled: true, locked: true },
    }));
    return { ok: true };
  },

  unlockApp: async (passcode) => {
    const res = await daemonRequest({
      UnlockApp: { passcode },
    }).catch((err) => ({
      Error: { code: 'LOCK_ERROR', message: err instanceof Error ? err.message : String(err) },
    }));
    if (hasVariant(res, 'Error')) {
      const statusRes = await daemonRequest('GetLockStatus').catch(() => null);
      if (hasVariant(statusRes, 'LockStatus')) {
        set({ lockStatus: statusRes.LockStatus });
      }
      return { ok: false, error: res.Error.message };
    }
    if (hasVariant(res, 'LockStatus')) {
      lastActivityPingMs = Date.now();
      set({ lockStatus: res.LockStatus });
      if (!res.LockStatus.locked) {
        await reloadUnlockedWorkspace(set, get);
      }
      return { ok: true };
    }
    return { ok: false, error: 'Could not unlock TruongChat.' };
  },

  touchActivity: () => {
    const { lockStatus } = get();
    if (!lockStatus.enabled || lockStatus.locked || lockStatus.auto_lock_minutes <= 0) {
      return;
    }
    const now = Date.now();
    if (now - lastActivityPingMs < ACTIVITY_PING_THROTTLE_MS) {
      return;
    }
    lastActivityPingMs = now;
    void daemonRequest('TouchActivity').catch(() => null);
  },

  openSafetyNumber: (peerId) => set({ safetyNumberPeerId: peerId }),

  setPeerVerified: async (peerId, verified) => {
    const res = await daemonRequest({
      SetPeerVerified: { peer_id: peerId, verified },
    }).catch((err) => ({
      Error: { code: 'VERIFY_ERROR', message: err instanceof Error ? err.message : String(err) },
    }));
    if (hasVariant(res, 'Error')) {
      return { ok: false, error: res.Error.message };
    }
    set((s) => ({
      verifiedPeers: {
        ...s.verifiedPeers,
        [peerId]: verified,
      },
    }));
    return { ok: true };
  },

  setPeerVerifiedCached: (peerId, verified) =>
    set((s) => (s.verifiedPeers[peerId] === verified ? s : {
      verifiedPeers: {
        ...s.verifiedPeers,
        [peerId]: verified,
      },
    })),
}));

/**
 * This computer's side of a call it is in. The mini view acts on the same call, so this window
 * follows what the call says instead of only its own buttons.
 */
function ownCall(s: ChatStore, rooms: VoicePresenceSnapshot[]): Partial<ChatStore> | null {
  const me = s.identity?.peer_id;
  for (const room of rooms) {
    const mine = room.participants.find((p) => p.peer_id === me);
    if (mine)
      return {
        joinedVoiceGroupId: room.group_id,
        joinedVoiceChannelId: room.channel_id,
        muted: mine.muted,
        deafened: mine.deafened,
        screenSharing: mine.screen_sharing,
      };
  }
  return null;
}

/** What changes in this window when the call ends, from here or from the mini view. */
function leftVoice(s: ChatStore): Partial<ChatStore> {
  const channels = s.activeGroupId ? (s.channelsByGroup[s.activeGroupId] ?? []) : [];
  const onVoiceChannel = channels.some((c) => c.id === s.activeChannelId && c.kind === 'Voice');
  const firstText = channels.find((c) => c.kind === 'Text');
  return {
    joinedVoiceGroupId: null,
    joinedVoiceChannelId: null,
    screenSharing: false,
    watchingStreamPeerId: null,
    stageMode: 'text',
    activeChannelId: onVoiceChannel && firstText ? firstText.id : s.activeChannelId,
  };
}

function buildClearedSensitiveState(prevPreviews: Record<string, string>): Partial<ChatStore> {
  clearPersistedDrafts();
  clearTypingTracking();
  clearSessionVerifiedFingerprints();
  if (typeof URL !== 'undefined' && typeof URL.revokeObjectURL === 'function') {
    for (const url of Object.values(prevPreviews)) {
      if (url.startsWith('blob:')) {
        try {
          URL.revokeObjectURL(url);
        } catch {
          // Ignore revoke errors.
        }
      }
    }
  }
  return {
    identity: null,
    groups: [],
    channelsByGroup: {},
    membersByGroup: {},
    emotesByGroup: {},
    messagesByChannel: {},
    hasMoreByChannel: {},
    loadingOlderByChannel: {},
    channelAccessOrder: [],
    unreadByChannel: {},
    mentionsByChannel: {},
    lastReadMessageIdByChannel: {},
    draftByChannel: {},
    sendErrorByChannel: {},
    attachmentPreviewUrls: {},
    localAvatarUrl: null,
    localBannerUrl: null,
    voiceByGroup: {},
    metricsByGroup: {},
    blobTransfers: {},
    typingByChannel: {},
    audioLevelsByPeer: {},
    relayTree: null,
    streamStats: null,
    soundboardClipsByGroup: {},
    lastSoundboardEvent: null,
    storageQuotasByGroup: {},
    verifiedPeers: {},
    activeGroupId: null,
    activeChannelId: null,
    stageMode: 'text',
    activeModal: null,
    quickSwitcherOpen: false,
    shortcutsModalOpen: false,
    screenShareModalOpen: false,
    safetyNumberPeerId: null,
    watchingStreamPeerId: null,
    streamPopout: false,
    replyToMessage: null,
    editingMessageId: null,
    pendingAttachments: [],
    searchQuery: '',
    searchOpen: false,
    searchLoading: false,
    searchResults: [],
  };
}

const BOOTSTRAP_UNAVAILABLE_MESSAGE =
  "Couldn't connect to TruongChat's background service. Please try again.";

function sleepMs(ms: number): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

async function loadInitialWorkspace(
  set: (partial: Partial<ChatStore> | ((s: ChatStore) => Partial<ChatStore>)) => void,
  get: () => ChatStore,
  retryDelaysMs: number[],
): Promise<void> {
  let lockRes: Awaited<ReturnType<typeof daemonRequest>> | null = null;
  let lockFailed = false;
  let lockError: string | null = null;
  for (let attempt = 0; attempt < retryDelaysMs.length; attempt += 1) {
    const delay = retryDelaysMs[attempt];
    if (attempt > 0 && delay > 0) {
      await sleepMs(delay);
    }
    try {
      lockRes = await daemonRequest('GetLockStatus');
      lockFailed = false;
      if (hasVariant(lockRes, 'LockStatus') || !hasVariant(lockRes, 'Error')) {
        break;
      }
    } catch (err) {
      lockRes = null;
      lockFailed = true;
      // The desktop shell rejects with a message written for the user.
      lockError = typeof err === 'string' && err ? err : null;
    }
  }

  if (lockFailed || hasVariant(lockRes, 'Error')) {
    set({
      lockStatus: DEFAULT_LOCK_STATUS,
      ready: true,
      daemonConnected: false,
      bootstrapError: lockError ?? BOOTSTRAP_UNAVAILABLE_MESSAGE,
    });
    return;
  }

  const lockStatus: AppLockStatus = hasVariant(lockRes, 'LockStatus')
    ? lockRes.LockStatus
    : DEFAULT_LOCK_STATUS;
  if (lockStatus.locked) {
    if (draftPersistTimerId !== null) {
      clearTimeout(draftPersistTimerId);
      draftPersistTimerId = null;
    }
    pendingDraftsSnapshot = null;
    resetCoalesceBuffers();
    useAppStore.getState().setPage('home');
    set({
      lockStatus,
      ready: true,
      daemonConnected: true,
      bootstrapError: null,
      ...buildClearedSensitiveState(get().attachmentPreviewUrls),
    });
    return;
  }

  let [status, identityRes, groupsRes] = await Promise.all([
    getDaemonStatus().catch(() => null),
    daemonRequest('GetIdentity').catch(() => null),
    daemonRequest('ListGroups').catch(() => null),
  ]);

  if (!hasVariant(identityRes, 'Identity') || !hasVariant(groupsRes, 'Groups')) {
    await sleepMs(250);
    [status, identityRes, groupsRes] = await Promise.all([
      status ? Promise.resolve(status) : getDaemonStatus().catch(() => null),
      hasVariant(identityRes, 'Identity')
        ? Promise.resolve(identityRes)
        : daemonRequest('GetIdentity').catch(() => null),
      hasVariant(groupsRes, 'Groups')
        ? Promise.resolve(groupsRes)
        : daemonRequest('ListGroups').catch(() => null),
    ]);
  }

  if (get().lockStatus.locked) return;

  const identity = hasVariant(identityRes, 'Identity') ? identityRes.Identity : null;
  const groups = hasVariant(groupsRes, 'Groups') ? groupsRes.Groups : [];
  const anySucceeded = status !== null || identityRes !== null || groupsRes !== null;
  const daemonConnected = identity !== null
    ? status
      ? status.running !== false
      : true
    : status !== null
      ? status.running !== false
      : anySucceeded && !hasVariant(identityRes, 'Error') && !hasVariant(groupsRes, 'Error');
  const bootstrapError =
    identity !== null || (!lockFailed && anySucceeded && !hasVariant(identityRes, 'Error') && !hasVariant(groupsRes, 'Error'))
      ? null
      : "Your profile couldn't be loaded yet. Click Retry to reconnect.";

  set({
    status,
    identity,
    groups,
    lockStatus,
    ready: true,
    daemonConnected,
    bootstrapError,
  });

  const firstGroup = groups[0];
  if (firstGroup) {
    await get().selectGroup(firstGroup.id);
  }
}

function reloadUnlockedWorkspace(
  set: (partial: Partial<ChatStore> | ((s: ChatStore) => Partial<ChatStore>)) => void,
  get: () => ChatStore,
): Promise<void> {
  if (unlockReloadPromise) return unlockReloadPromise;
  unlockReloadPromise = (async () => {
    try {
      const [status, identityRes, groupsRes] = await Promise.all([
        getDaemonStatus().catch(() => null),
        daemonRequest('GetIdentity').catch(() => null),
        daemonRequest('ListGroups').catch(() => null),
      ]);
      if (get().lockStatus.locked) return;
      const identity = hasVariant(identityRes, 'Identity') ? identityRes.Identity : null;
      const groups = hasVariant(groupsRes, 'Groups') ? groupsRes.Groups : [];
      const daemonConnected = status
        ? status.running !== false
        : identityRes !== null || groupsRes !== null;
      set({
        status,
        identity,
        groups,
        draftByChannel: get().lockStatus.enabled ? {} : loadStringMapFromStorage(DRAFTS_STORAGE_KEY),
        ready: true,
        daemonConnected,
      });
      const firstGroup = groups[0];
      if (firstGroup) {
        await get().selectGroup(firstGroup.id);
      }
    } finally {
      unlockReloadPromise = null;
    }
  })();
  return unlockReloadPromise;
}

export function getGroupQuotaMb(store: StoragePrefs, groupId: GroupId): number {
  return store.groupQuotaMb[groupId] ?? DEFAULT_QUOTA_MB;
}
