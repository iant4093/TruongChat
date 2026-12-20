import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import {
  INVITE_TICKET_PREFIX,
  MAX_GROUP_MEMBERS,
  type AppLockStatus,
  type AttachmentMeta,
  type ChannelMeta,
  type ChatMessage,
  type CustomEmote,
  type DaemonEvent,
  type DaemonRequest,
  type DaemonResponse,
  type DaemonStatus,
  type GroupId,
  type GroupSummary,
  type IdentityRecoveryBundle,
  type MemberRecord,
  type PeerSafetyNumber,
  type SearchResult,
  type SoundboardClip,
  type StorageQuotaConfig,
  type VoiceConfig,
  type VoicePresenceSnapshot,
} from '../types/ipc';
import {
  DEMO_CHANNELS,
  DEMO_EMOTES,
  DEMO_GROUPS,
  DEMO_LOCAL_IDENTITY,
  DEMO_MEMBERS,
  DEMO_MESSAGES,
  DEMO_STATUS,
  DEMO_VOICE_PRESENCE,
} from './demoData';
import { isSafeHttpUrl } from './markdown';

export type TrayQuickAction =
  | 'toggle_mute'
  | 'toggle_deafen'
  | 'toggle_screen_share'
  | 'disconnect_voice';

export const isTauri = (): boolean =>
  typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

type EventListener = (event: DaemonEvent) => void;

// Deep clone helper for mock state isolation
function clone<T>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T;
}

class MockDaemon {
  status: DaemonStatus = clone(DEMO_STATUS);
  identity = clone(DEMO_LOCAL_IDENTITY);
  groups: GroupSummary[] = clone(DEMO_GROUPS);
  channels: Record<string, ChannelMeta[]> = clone(DEMO_CHANNELS);
  members: Record<string, MemberRecord[]> = clone(DEMO_MEMBERS);
  messages: Record<string, ChatMessage[]> = clone(DEMO_MESSAGES);
  emotes: Record<string, CustomEmote[]> = clone(DEMO_EMOTES);
  voice: Record<string, VoicePresenceSnapshot[]> = clone(DEMO_VOICE_PRESENCE);
  voiceConfig: VoiceConfig = {
    input_device_id: null,
    output_device_id: null,
    input_gain: 1.0,
    output_gain: 1.0,
    bitrate_kbps: 96,
    stereo_music_mode: false,
    noise_suppression: 'RnNoise',
    echo_cancellation: true,
    ptt_enabled: false,
    ptt_keybind: null,
    duck_screen_share_pct: 35,
  };
  soundboardClips: Record<string, SoundboardClip[]> = {};
  storageQuotas: Record<string, StorageQuotaConfig> = {};
  lockStatus: AppLockStatus = {
    enabled: false,
    locked: false,
    auto_lock_minutes: 15,
    failed_attempts: 0,
    retry_after_ms: 0,
    storage_encrypted_at_rest: false,
  };
  passcode: string | null = null;
  verifiedPeers: Record<string, number> = {};
  joinedVoice: { groupId: string; channelId: string; muted: boolean; deafened: boolean; sharing: boolean } | null =
    null;
  listeners = new Set<EventListener>();
  seq = 1000;

  nextId(prefix: string): string {
    this.seq += 1;
    return `${prefix}-${this.seq}`;
  }

  emit(event: DaemonEvent): void {
    for (const fn of this.listeners) {
      fn(event);
    }
  }

  handle(request: DaemonRequest): DaemonResponse {
    if (request === 'Ping') {
      return { Pong: { protocol_version: 1, timestamp_ms: Date.now() } };
    }
    if (request === 'GetStatus') {
      return { Status: clone(this.status) };
    }
    if (request === 'GetIdentity') {
      return { Identity: clone(this.identity) };
    }
    if (request === 'ListGroups') {
      return { Groups: clone(this.groups) };
    }
    if (request === 'Shutdown') {
      return 'Ack';
    }
    if (request === 'LeaveVoiceChannel') {
      this.removeLocalFromVoice();
      return 'Ack';
    }
    if (request === 'StopScreenShare') {
      if (this.joinedVoice) {
        this.joinedVoice.sharing = false;
        this.syncLocalVoiceEntry();
      }
      return 'Ack';
    }
    if (request === 'ListAudioDevices') {
      return { AudioDevices: [] };
    }
    if (request === 'GetVoiceConfig') {
      return { VoiceConfig: clone(this.voiceConfig) };
    }
    if (request === 'ListCaptureSources') {
      return { CaptureSources: [] };
    }
    if (request === 'StopWatchingStream') {
      return 'Ack';
    }
    if (request === 'GetStreamStats') {
      return { StreamStats: null };
    }
    if (request === 'CreateDevicePairingChallenge') {
      return {
        DevicePairing: {
          code: '482910',
          device_name: 'Mock Desktop',
          expires_at_ms: Date.now() + 5 * 60 * 1000,
        },
      };
    }
    if (request === 'GetLockStatus') {
      return { LockStatus: clone(this.lockStatus) };
    }
    if (request === 'LockApp') {
      if (!this.lockStatus.enabled) {
        return {
          Error: {
            code: 'PASSCODE_NOT_ENABLED',
            message: 'Enable a passcode before locking the app.',
          },
        };
      }
      this.lockStatus.locked = true;
      this.emit('AppLocked');
      return { LockStatus: clone(this.lockStatus) };
    }
    if (request === 'TouchActivity') {
      return 'Ack';
    }

    if ('UpdateProfile' in request) {
      this.identity.profile = clone(request.UpdateProfile.profile);
      return { Identity: clone(this.identity) };
    }

    if ('ExportRecoveryBundle' in request) {
      const bundle: IdentityRecoveryBundle = {
        version: 1,
        peer_id: this.identity.peer_id,
        kdf_salt: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        kdf_m_cost_kib: 65536,
        kdf_t_cost: 3,
        kdf_p_cost: 1,
        nonce: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        ciphertext: Array.from(new TextEncoder().encode(`encrypted:${request.ExportRecoveryBundle.passphrase.length}`)),
        created_at_ms: Date.now(),
      };
      return { RecoveryBundle: bundle };
    }

    if ('ImportRecoveryBundle' in request) {
      if (!request.ImportRecoveryBundle.passphrase.trim()) {
        return { Error: { code: 'INVALID_PASSPHRASE', message: 'Passphrase is required.' } };
      }
      return { Identity: clone(this.identity) };
    }

    if ('CreateGroup' in request) {
      const name = request.CreateGroup.name.trim();
      if (!name) {
        return { Error: { code: 'INVALID_NAME', message: 'Group name cannot be empty.' } };
      }
      const id = this.nextId('grp');
      const group: GroupSummary = {
        id,
        name,
        description: request.CreateGroup.description,
        icon_blob: null,
        current_epoch: 1,
        member_count: 1,
        unread_count: 0,
        mention_count: 0,
        created_at_ms: Date.now(),
      };
      this.groups.push(group);
      const generalId = `${id}-general`;
      const voiceId = `${id}-voice`;
      this.channels[id] = [
        {
          id: generalId,
          group_id: id,
          name: 'general',
          topic: `${name} main channel`,
          kind: 'Text',
          position: 0,
          created_at_ms: Date.now(),
          archived: false,
        },
        {
          id: voiceId,
          group_id: id,
          name: 'Lounge',
          topic: 'Voice & screen share',
          kind: 'Voice',
          position: 1,
          created_at_ms: Date.now(),
          archived: false,
        },
      ];
      this.members[id] = [
        {
          peer_id: this.identity.peer_id,
          x25519_pubkey: this.identity.x25519_pubkey,
          role: 'Owner',
          profile: clone(this.identity.profile),
          joined_at_ms: Date.now(),
          revoked: false,
          revoked_at_ms: null,
          devices: clone(this.identity.devices),
        },
      ];
      this.messages[generalId] = [];
      this.emotes[id] = [];
      this.voice[id] = [];
      this.status.active_groups = this.groups.length;
      this.emit({ GroupUpdated: clone(group) });
      this.emit({ StatusChanged: clone(this.status) });
      return { GroupCreated: clone(group) };
    }

    if ('JoinGroupByTicket' in request) {
      const ticket = request.JoinGroupByTicket.ticket.trim();
      if (!ticket.startsWith(INVITE_TICKET_PREFIX) || ticket.length <= INVITE_TICKET_PREFIX.length + 6) {
        return {
          Error: {
            code: 'INVALID_TICKET',
            message: `Invite ticket must start with ${INVITE_TICKET_PREFIX}`,
          },
        };
      }
      const slug = ticket.slice(INVITE_TICKET_PREFIX.length).split(/[/?#]/)[0] || 'Invited Group';
      const id = this.nextId('grp');
      const group: GroupSummary = {
        id,
        name: slug.replace(/[-_]/g, ' ').slice(0, 28) || 'Joined Group',
        description: 'Joined via signed invite ticket',
        icon_blob: null,
        current_epoch: 1,
        member_count: 2,
        unread_count: 0,
        mention_count: 0,
        created_at_ms: Date.now(),
      };
      this.groups.push(group);
      const generalId = `${id}-general`;
      this.channels[id] = [
        {
          id: generalId,
          group_id: id,
          name: 'general',
          topic: 'Welcome to the mesh',
          kind: 'Text',
          position: 0,
          created_at_ms: Date.now(),
          archived: false,
        },
      ];
      this.members[id] = [
        {
          peer_id: this.identity.peer_id,
          x25519_pubkey: this.identity.x25519_pubkey,
          role: 'Member',
          profile: clone(this.identity.profile),
          joined_at_ms: Date.now(),
          revoked: false,
          revoked_at_ms: null,
          devices: clone(this.identity.devices),
        },
      ];
      this.messages[generalId] = [];
      this.emotes[id] = [];
      this.voice[id] = [];
      this.emit({ GroupUpdated: clone(group) });
      return { GroupCreated: clone(group) };
    }

    if ('CreateInviteTicket' in request) {
      const { group_id, ttl_secs } = request.CreateInviteTicket;
      const group = this.groups.find((g) => g.id === group_id);
      if (group && group.member_count >= MAX_GROUP_MEMBERS) {
        return {
          Error: {
            code: 'GROUP_FULL',
            message: `Group has reached the ${MAX_GROUP_MEMBERS}/${MAX_GROUP_MEMBERS} member cap.`,
          },
        };
      }
      const expires_at_ms = Date.now() + ttl_secs * 1000;
      const token = Math.random().toString(36).slice(2, 12);
      const ticket = `${INVITE_TICKET_PREFIX}v1/${group_id}-${token}?exp=${Math.floor(expires_at_ms / 1000)}`;
      return { InviteTicket: { ticket, expires_at_ms } };
    }

    if ('LeaveGroup' in request) {
      const { group_id } = request.LeaveGroup;
      this.groups = this.groups.filter((g) => g.id !== group_id);
      this.status.active_groups = this.groups.length;
      this.emit({ GroupRemoved: { group_id } });
      return 'Ack';
    }

    if ('ListChannels' in request) {
      return { Channels: clone(this.channels[request.ListChannels.group_id] ?? []) };
    }

    if ('CreateChannel' in request) {
      const { group_id, name, kind, topic } = request.CreateChannel;
      const cleanName = name.trim().replace(/^#/, '');
      if (!cleanName) {
        return { Error: { code: 'INVALID_CHANNEL', message: 'Channel name is required.' } };
      }
      const list = this.channels[group_id] ?? [];
      const meta: ChannelMeta = {
        id: this.nextId(kind === 'Voice' ? 'vc' : 'ch'),
        group_id,
        name: kind === 'Text' ? cleanName.toLowerCase().replace(/\s+/g, '-') : cleanName,
        topic,
        kind,
        position: list.length,
        created_at_ms: Date.now(),
        archived: false,
      };
      this.channels[group_id] = [...list, meta];
      this.messages[meta.id] = [];
      this.emit({ ChannelUpdated: clone(meta) });
      return { ChannelCreated: clone(meta) };
    }

    if ('DeleteChannel' in request) {
      const { group_id, channel_id } = request.DeleteChannel;
      this.channels[group_id] = (this.channels[group_id] ?? []).filter((c) => c.id !== channel_id);
      this.emit({ ChannelRemoved: { group_id, channel_id } });
      return 'Ack';
    }

    if ('ListMembers' in request) {
      return { Members: clone(this.members[request.ListMembers.group_id] ?? []) };
    }

    if ('SetMemberRole' in request) {
      const { group_id, target_peer, role } = request.SetMemberRole;
      const list = this.members[group_id] ?? [];
      const target = list.find((m) => m.peer_id === target_peer);
      if (target) {
        target.role = role;
        this.emit({ MemberUpdated: { group_id, member: clone(target) } });
      }
      return 'Ack';
    }

    if ('KickMember' in request) {
      const { group_id, target_peer } = request.KickMember;
      const list = this.members[group_id] ?? [];
      const target = list.find((m) => m.peer_id === target_peer);
      if (target) {
        target.revoked = true;
        target.revoked_at_ms = Date.now();
        this.emit({ MemberUpdated: { group_id, member: clone(target) } });
      }
      const group = this.groups.find((g) => g.id === group_id);
      if (group) {
        group.member_count = list.filter((m) => !m.revoked).length;
        group.current_epoch += 1;
        this.emit({ GroupUpdated: clone(group) });
        this.emit({ EpochRotated: { group_id, epoch_id: group.current_epoch } });
      }
      return 'Ack';
    }

    if ('GetMessages' in request) {
      const { channel_id, before_timestamp_ms, limit } = request.GetMessages;
      const all = this.messages[channel_id] ?? [];
      const filtered = before_timestamp_ms
        ? all.filter((m) => m.timestamp_ms < before_timestamp_ms)
        : all;
      const slice = filtered.slice(-limit);
      return {
        Messages: {
          messages: clone(slice),
          has_more: filtered.length > slice.length,
        },
      };
    }

    if ('SendMessage' in request) {
      const { group_id, channel_id, content, reply_to, attachments, link_preview } =
        request.SendMessage;
      const msg: ChatMessage = {
        id: this.nextId('msg'),
        group_id,
        channel_id,
        author_id: this.identity.peer_id,
        timestamp_ms: Date.now(),
        content,
        edited_at_ms: null,
        deleted: false,
        reply_to,
        attachments: clone(attachments),
        link_preview: clone(link_preview),
        reactions: [],
        pinned: false,
      };
      this.messages[channel_id] = [...(this.messages[channel_id] ?? []), msg];
      this.emit({ MessageReceived: clone(msg) });
      return { MessageSent: clone(msg) };
    }

    if ('EditMessage' in request) {
      const { channel_id, message_id, new_content } = request.EditMessage;
      const list = this.messages[channel_id] ?? [];
      const msg = list.find((m) => m.id === message_id);
      if (msg) {
        msg.content = new_content;
        msg.edited_at_ms = Date.now();
        this.emit({ MessageEdited: clone(msg) });
      }
      return 'Ack';
    }

    if ('DeleteMessage' in request) {
      const { group_id, channel_id, message_id } = request.DeleteMessage;
      const list = this.messages[channel_id] ?? [];
      const msg = list.find((m) => m.id === message_id);
      if (msg) {
        msg.deleted = true;
        msg.content = '';
        this.emit({ MessageDeleted: { group_id, channel_id, message_id } });
      }
      return 'Ack';
    }

    if ('ToggleReaction' in request) {
      const { group_id, channel_id, message_id, emoji, emote_id } = request.ToggleReaction;
      const list = this.messages[channel_id] ?? [];
      const msg = list.find((m) => m.id === message_id);
      let added = true;
      if (msg) {
        const existing = msg.reactions.find((r) => r.emoji === emoji && r.emote_id === emote_id);
        if (existing) {
          if (existing.reactors.includes(this.identity.peer_id)) {
            existing.reactors = existing.reactors.filter((p) => p !== this.identity.peer_id);
            added = false;
            if (existing.reactors.length === 0) {
              msg.reactions = msg.reactions.filter((r) => r !== existing);
            }
          } else {
            existing.reactors.push(this.identity.peer_id);
          }
        } else {
          msg.reactions.push({ emoji, emote_id, reactors: [this.identity.peer_id] });
        }
        this.emit({
          ReactionChanged: {
            group_id,
            channel_id,
            message_id,
            emoji,
            emote_id,
            reactor_id: this.identity.peer_id,
            added,
            timestamp_ms: Date.now(),
          },
        });
      }
      return 'Ack';
    }

    if ('SetPinnedMessage' in request) {
      const { channel_id, message_id, pinned } = request.SetPinnedMessage;
      const msg = (this.messages[channel_id] ?? []).find((m) => m.id === message_id);
      if (msg) {
        msg.pinned = pinned;
        this.emit({ MessageEdited: clone(msg) });
      }
      return 'Ack';
    }

    if ('SendTyping' in request) {
      return 'Ack';
    }

    if ('SearchMessages' in request) {
      const { group_id, channel_id, query, limit } = request.SearchMessages;
      const needle = query.trim().toLowerCase();
      if (!needle) return { SearchResults: [] };
      const results: SearchResult[] = [];
      const groupChannels = this.channels[group_id] ?? [];
      for (const ch of groupChannels) {
        if (channel_id && ch.id !== channel_id) continue;
        const msgs = this.messages[ch.id] ?? [];
        for (const message of msgs) {
          if (message.deleted) continue;
          const idx = message.content.toLowerCase().indexOf(needle);
          if (idx >= 0) {
            const start = Math.max(0, idx - 32);
            const end = Math.min(message.content.length, idx + needle.length + 64);
            results.push({
              message: clone(message),
              snippet: message.content.slice(start, end),
              rank: 100 - idx,
            });
          }
        }
      }
      return { SearchResults: results.slice(0, limit) };
    }

    if ('UploadBlob' in request) {
      const { file_path, mime_type } = request.UploadBlob;
      void request.UploadBlob.group_id;
      const filename = file_path.split(/[\\/]/).pop() || 'attachment.bin';
      const blob_hash = `${Date.now().toString(16).padStart(16, '0')}${'a7'.repeat(24)}`.slice(0, 64);
      const attachment: AttachmentMeta = {
        blob_hash,
        filename,
        mime_type,
        size_bytes: 1_048_576,
        width: mime_type.startsWith('image/') ? 1920 : null,
        height: mime_type.startsWith('image/') ? 1080 : null,
        blurhash: null,
        thumb_blob_hash: null,
        seeder_count: 1,
      };
      this.emit({
        BlobProgress: {
          blob_hash,
          filename,
          direction: 'Upload',
          state: 'Completed',
          bytes_transferred: attachment.size_bytes,
          total_bytes: attachment.size_bytes,
          seeder_count: 1,
          error: null,
        },
      });
      return { BlobUploaded: attachment };
    }

    if ('DownloadBlob' in request) {
      const { blob_hash } = request.DownloadBlob;
      this.emit({
        BlobProgress: {
          blob_hash,
          filename: 'download.bin',
          direction: 'Download',
          state: 'Transferring',
          bytes_transferred: 512_000,
          total_bytes: 1_024_000,
          seeder_count: 2,
          error: null,
        },
      });
      return { BlobDownloadStarted: { blob_hash } };
    }

    if ('ListCustomEmotes' in request) {
      return { CustomEmotes: clone(this.emotes[request.ListCustomEmotes.group_id] ?? []) };
    }

    if ('AddCustomEmote' in request) {
      const { group_id, name, blob_hash, animated, mime_type } = request.AddCustomEmote;
      const emote: CustomEmote = {
        id: this.nextId('em'),
        group_id,
        name: name.trim().toLowerCase().replace(/[^a-z0-9_]/g, '_'),
        blob_hash,
        animated,
        mime_type,
        uploader_id: this.identity.peer_id,
        created_at_ms: Date.now(),
      };
      this.emotes[group_id] = [...(this.emotes[group_id] ?? []), emote];
      return { CustomEmotes: clone(this.emotes[group_id]) };
    }

    if ('GetVoicePresence' in request) {
      return { VoicePresence: clone(this.voice[request.GetVoicePresence.group_id] ?? []) };
    }

    if ('JoinVoiceChannel' in request) {
      const { group_id, channel_id } = request.JoinVoiceChannel;
      this.removeLocalFromVoice();
      this.joinedVoice = { groupId: group_id, channelId: channel_id, muted: false, deafened: false, sharing: false };
      const snap = this.syncLocalVoiceEntry();
      return { VoiceJoined: clone(snap) };
    }

    if ('SetVoiceState' in request) {
      if (this.joinedVoice) {
        this.joinedVoice.muted = request.SetVoiceState.muted;
        this.joinedVoice.deafened = request.SetVoiceState.deafened;
        this.syncLocalVoiceEntry();
      }
      return 'Ack';
    }

    if ('StartScreenShare' in request) {
      if (this.joinedVoice) {
        this.joinedVoice.sharing = true;
        this.syncLocalVoiceEntry();
      }
      return 'Ack';
    }

    if ('UpdateVoiceConfig' in request) {
      this.voiceConfig = clone(request.UpdateVoiceConfig);
      return { VoiceConfig: clone(this.voiceConfig) };
    }

    if ('SetPeerVolume' in request || 'SetPttActive' in request || 'WatchStream' in request) {
      return 'Ack';
    }

    if ('StartScreenShareWithConfig' in request) {
      if (this.joinedVoice) {
        this.joinedVoice.sharing = true;
        this.syncLocalVoiceEntry();
      }
      return 'Ack';
    }

    if ('ListSoundboardClips' in request) {
      return { SoundboardClips: clone(this.soundboardClips[request.ListSoundboardClips.group_id] ?? []) };
    }

    if ('PlaySoundboardClip' in request) {
      const { group_id, clip_id } = request.PlaySoundboardClip;
      this.emit({ SoundboardPlayed: { group_id, clip_id, played_by: this.identity.peer_id } });
      return 'Ack';
    }

    if ('AddSoundboardClip' in request) {
      const { group_id, name, is_join_sound } = request.AddSoundboardClip;
      const clip: SoundboardClip = {
        id: this.nextId('sb'),
        group_id,
        name: name.trim() || 'Clip',
        blob_hash: '0'.repeat(64),
        duration_ms: 1500,
        volume: 1.0,
        is_join_sound,
      };
      this.soundboardClips[group_id] = [...(this.soundboardClips[group_id] ?? []), clip];
      return { SoundboardClips: clone(this.soundboardClips[group_id]) };
    }

    if ('GetStorageQuota' in request) {
      const { group_id } = request.GetStorageQuota;
      const quota: StorageQuotaConfig = this.storageQuotas[group_id] ?? {
        max_cache_bytes: 2 * 1024 * 1024 * 1024,
        max_blob_age_days: 30,
        used_cache_bytes: 0,
        pinned_bytes: 0,
      };
      return { StorageQuota: clone(quota) };
    }

    if ('UpdateStorageQuota' in request) {
      const { group_id, max_cache_bytes, max_blob_age_days } = request.UpdateStorageQuota;
      const current: StorageQuotaConfig = this.storageQuotas[group_id] ?? {
        max_cache_bytes,
        max_blob_age_days,
        used_cache_bytes: 0,
        pinned_bytes: 0,
      };
      const updated: StorageQuotaConfig = {
        ...current,
        max_cache_bytes,
        max_blob_age_days,
      };
      this.storageQuotas[group_id] = updated;
      return { StorageQuota: clone(updated) };
    }

    if ('ClearGroupBlobCache' in request) {
      const { group_id } = request.ClearGroupBlobCache;
      const current = this.storageQuotas[group_id];
      if (current) {
        current.used_cache_bytes = current.pinned_bytes;
      }
      return 'Ack';
    }

    if ('GenerateLinkPreview' in request) {
      return { LinkPreview: null };
    }

    if ('CompleteDevicePairing' in request) {
      return 'Ack';
    }

    if ('EnablePasscode' in request) {
      const { passcode, auto_lock_minutes } = request.EnablePasscode;
      if (!passcode) {
        return { Error: { code: 'INVALID_PASSCODE', message: 'Passcode cannot be empty.' } };
      }
      this.passcode = passcode;
      this.lockStatus = {
        ...this.lockStatus,
        enabled: true,
        locked: false,
        auto_lock_minutes,
        failed_attempts: 0,
        retry_after_ms: 0,
      };
      return { LockStatus: clone(this.lockStatus) };
    }

    if ('ChangePasscode' in request) {
      const { current_passcode, new_passcode } = request.ChangePasscode;
      if (!this.lockStatus.enabled || current_passcode !== this.passcode) {
        return { Error: { code: 'INVALID_PASSCODE', message: 'Current passcode is incorrect.' } };
      }
      if (!new_passcode) {
        return { Error: { code: 'INVALID_PASSCODE', message: 'New passcode cannot be empty.' } };
      }
      this.passcode = new_passcode;
      this.lockStatus.failed_attempts = 0;
      this.lockStatus.retry_after_ms = 0;
      return { LockStatus: clone(this.lockStatus) };
    }

    if ('DisablePasscode' in request) {
      const { current_passcode } = request.DisablePasscode;
      if (!this.lockStatus.enabled || current_passcode !== this.passcode) {
        return { Error: { code: 'INVALID_PASSCODE', message: 'Current passcode is incorrect.' } };
      }
      this.passcode = null;
      this.lockStatus = {
        ...this.lockStatus,
        enabled: false,
        locked: false,
        failed_attempts: 0,
        retry_after_ms: 0,
      };
      return { LockStatus: clone(this.lockStatus) };
    }

    if ('SetAutoLockMinutes' in request) {
      this.lockStatus.auto_lock_minutes = request.SetAutoLockMinutes.minutes;
      return { LockStatus: clone(this.lockStatus) };
    }

    if ('UnlockApp' in request) {
      const { passcode } = request.UnlockApp;
      if (!this.lockStatus.enabled || !this.lockStatus.locked) {
        return { LockStatus: clone(this.lockStatus) };
      }
      if (passcode === this.passcode) {
        this.lockStatus.locked = false;
        this.lockStatus.failed_attempts = 0;
        this.lockStatus.retry_after_ms = 0;
        this.emit({ AppUnlocked: clone(this.lockStatus) });
        return { LockStatus: clone(this.lockStatus) };
      }
      this.lockStatus.failed_attempts += 1;
      return { Error: { code: 'INVALID_PASSCODE', message: 'Incorrect passcode.' } };
    }

    if ('GetPeerSafetyNumber' in request) {
      const { peer_id } = request.GetPeerSafetyNumber;
      const pair = [this.identity.peer_id, peer_id].sort().join(':');
      let h = 2166136261;
      let fingerprint = '';
      for (let i = 0; i < 64; i += 1) {
        h ^= pair.charCodeAt(i % pair.length) + i;
        h = Math.imul(h, 16777619) >>> 0;
        fingerprint += (h % 16).toString(16);
      }
      const formatted_groups = Array.from({ length: 12 }, (_, idx) => {
        const chunk = fingerprint.slice(idx * 5, idx * 5 + 5).padEnd(5, '0');
        return String(parseInt(chunk, 16) % 100000).padStart(5, '0');
      });
      const verifiedAt = this.verifiedPeers[peer_id] ?? null;
      const safety: PeerSafetyNumber = {
        peer_id,
        fingerprint,
        formatted_groups,
        verified: verifiedAt !== null,
        verified_at_ms: verifiedAt,
      };
      return { PeerSafetyNumber: safety };
    }

    if ('SetPeerVerified' in request) {
      const { peer_id, verified } = request.SetPeerVerified;
      if (verified) {
        this.verifiedPeers[peer_id] = Date.now();
      } else {
        delete this.verifiedPeers[peer_id];
      }
      this.emit({ PeerVerificationChanged: { peer_id, verified } });
      return 'Ack';
    }

    return { Error: { code: 'UNKNOWN_REQUEST', message: 'Unsupported daemon request' } };
  }

  private removeLocalFromVoice(): void {
    if (!this.joinedVoice) return;
    const { groupId, channelId } = this.joinedVoice;
    const snaps = this.voice[groupId] ?? [];
    const target = snaps.find((s) => s.channel_id === channelId);
    if (target) {
      target.participants = target.participants.filter((p) => p.peer_id !== this.identity.peer_id);
      if (target.active_screen_sharer === this.identity.peer_id) {
        target.active_screen_sharer = null;
      }
      this.emit({ VoicePresenceChanged: clone(target) });
    }
    this.joinedVoice = null;
  }

  private syncLocalVoiceEntry(): VoicePresenceSnapshot {
    const active = this.joinedVoice!;
    const snaps = this.voice[active.groupId] ?? [];
    let snap = snaps.find((s) => s.channel_id === active.channelId);
    if (!snap) {
      snap = {
        group_id: active.groupId,
        channel_id: active.channelId,
        participants: [],
        active_screen_sharer: null,
        loopback_ws_url: null,
        loopback_ws_token: null,
      };
      snaps.push(snap);
      this.voice[active.groupId] = snaps;
    }
    const existing = snap.participants.find((p) => p.peer_id === this.identity.peer_id);
    const entry = {
      peer_id: this.identity.peer_id,
      channel_id: active.channelId,
      muted: active.muted,
      deafened: active.deafened,
      speaking: !active.muted && !active.deafened,
      screen_sharing: active.sharing,
      screen_fps: active.sharing ? 60 : null,
      screen_resolution: active.sharing ? '3840x2160' : null,
      joined_at_ms: existing?.joined_at_ms ?? Date.now(),
    };
    snap.participants = [
      ...snap.participants.filter((p) => p.peer_id !== this.identity.peer_id),
      entry,
    ];
    if (active.sharing) {
      snap.active_screen_sharer = this.identity.peer_id;
    } else if (snap.active_screen_sharer === this.identity.peer_id) {
      snap.active_screen_sharer = null;
    }
    this.emit({ VoicePresenceChanged: clone(snap) });
    return snap;
  }

  groupExists(groupId: GroupId): boolean {
    return this.groups.some((g) => g.id === groupId);
  }
}

const mockDaemon = new MockDaemon();

function isMissingMockError(err: unknown): boolean {
  const text = err instanceof Error ? err.message : String(err);
  return text.includes('No mock for command');
}

export async function daemonRequest(request: DaemonRequest): Promise<DaemonResponse> {
  if (!isTauri()) {
    return mockDaemon.handle(request);
  }
  try {
    return await invoke<DaemonResponse>('daemon_request', { request });
  } catch (err) {
    if (isMissingMockError(err)) {
      return mockDaemon.handle(request);
    }
    throw err;
  }
}

export async function getDaemonStatus(): Promise<DaemonStatus> {
  if (!isTauri()) {
    return clone(mockDaemon.status);
  }
  try {
    return await invoke<DaemonStatus>('get_daemon_status');
  } catch (err) {
    if (isMissingMockError(err)) {
      return clone(mockDaemon.status);
    }
    throw err;
  }
}

export async function openExternalUrl(url: string): Promise<void> {
  if (!isSafeHttpUrl(url)) {
    throw new Error('Blocked unsafe external link protocol.');
  }
  if (!isTauri()) {
    window.open(url, '_blank', 'noopener,noreferrer');
    return;
  }
  await invoke<void>('open_external_url', { url });
}

export async function pickAttachmentFiles(): Promise<string[]> {
  if (!isTauri()) {
    return [];
  }
  try {
    return await invoke<string[]>('pick_attachment_files');
  } catch {
    return [];
  }
}

export async function trayQuickAction(action: TrayQuickAction): Promise<DaemonStatus> {
  if (!isTauri()) {
    if (action === 'toggle_mute') {
      mockDaemon.handle({
        SetVoiceState: {
          muted: !(mockDaemon.joinedVoice?.muted ?? false),
          deafened: mockDaemon.joinedVoice?.deafened ?? false,
        },
      });
    } else if (action === 'toggle_deafen') {
      mockDaemon.handle({
        SetVoiceState: {
          muted: mockDaemon.joinedVoice?.muted ?? false,
          deafened: !(mockDaemon.joinedVoice?.deafened ?? false),
        },
      });
    } else if (action === 'toggle_screen_share') {
      if (mockDaemon.joinedVoice?.sharing) {
        mockDaemon.handle('StopScreenShare');
      } else {
        mockDaemon.handle({
          StartScreenShare: {
            target_id: 'primary',
            fps: 60,
            max_bitrate_kbps: 20_000,
            capture_audio: true,
          },
        });
      }
    } else if (action === 'disconnect_voice') {
      mockDaemon.handle('LeaveVoiceChannel');
    }
    return clone(mockDaemon.status);
  }
  return await invoke<DaemonStatus>('tray_quick_action', { action });
}

export async function subscribeDaemonEvents(handler: EventListener): Promise<UnlistenFn> {
  mockDaemon.listeners.add(handler);
  if (!isTauri()) {
    return () => {
      mockDaemon.listeners.delete(handler);
    };
  }
  try {
    const unlisten = await listen<DaemonEvent>('daemon-event', (ev) => {
      handler(ev.payload);
    });
    return () => {
      mockDaemon.listeners.delete(handler);
      unlisten();
    };
  } catch {
    return () => {
      mockDaemon.listeners.delete(handler);
    };
  }
}

export function hasVariant<
  T extends object | string,
  K extends T extends object ? keyof T : never,
>(value: T | null | undefined, key: K): value is Extract<T, Record<K, unknown>> {
  return value != null && typeof value === 'object' && key in value;
}

export function getMockVoiceState() {
  return mockDaemon.joinedVoice ? { ...mockDaemon.joinedVoice } : null;
}
