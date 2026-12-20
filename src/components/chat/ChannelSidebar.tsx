import React, { useState } from 'react';
import {
  ChevronDown,
  ChevronRight,
  Hash,
  HeadphoneOff,
  Headphones,
  Mic,
  MicOff,
  Monitor,
  MonitorOff,
  Music2,
  PhoneOff,
  Settings2,
  Ticket,
  Volume2,
  Wifi,
} from 'lucide-react';
import { MAX_GROUP_MEMBERS } from '../../types/ipc';
import { Dropdown } from '../Dropdown';
import { StatusBanner } from '../Feedback';
import { useChatStore, type NoiseSuppressionMode } from '../../store/useChatStore';
import { Avatar } from './Avatar';
import { SoundboardPopover } from './SoundboardPopover';

const NOISE_OPTIONS: ReadonlyArray<readonly [NoiseSuppressionMode, string]> = [
  ['rnnoise', 'RNNoise'],
  ['studio', 'Studio'],
  ['off', 'Off'],
];

export const ChannelSidebar: React.FC = () => {
  const [textCollapsed, setTextCollapsed] = useState(false);
  const [voiceCollapsed, setVoiceCollapsed] = useState(false);
  const [soundboardOpen, setSoundboardOpen] = useState(false);

  const groups = useChatStore((s) => s.groups);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const voiceByGroup = useChatStore((s) => s.voiceByGroup);
  const metricsByGroup = useChatStore((s) => s.metricsByGroup);
  const audioLevelsByPeer = useChatStore((s) => s.audioLevelsByPeer);
  const voiceConfig = useChatStore((s) => s.voiceConfig);
  const status = useChatStore((s) => s.status);
  const joinedVoiceChannelId = useChatStore((s) => s.joinedVoiceChannelId);
  const muted = useChatStore((s) => s.muted);
  const deafened = useChatStore((s) => s.deafened);
  const screenSharing = useChatStore((s) => s.screenSharing);
  const audioPrefs = useChatStore((s) => s.audioPrefs);
  const sidebarWidth = useChatStore((s) => s.sidebarWidth);

  const selectChannel = useChatStore((s) => s.selectChannel);
  const joinVoice = useChatStore((s) => s.joinVoice);
  const leaveVoice = useChatStore((s) => s.leaveVoice);
  const toggleMute = useChatStore((s) => s.toggleMute);
  const toggleDeafen = useChatStore((s) => s.toggleDeafen);
  const toggleScreenShare = useChatStore((s) => s.toggleScreenShare);
  const setScreenShareModalOpen = useChatStore((s) => s.setScreenShareModalOpen);
  const updateAudioPrefs = useChatStore((s) => s.updateAudioPrefs);
  const saveVoiceConfig = useChatStore((s) => s.saveVoiceConfig);
  const openModal = useChatStore((s) => s.openModal);
  const setSidebarWidth = useChatStore((s) => s.setSidebarWidth);

  const activeGroup = groups.find((g) => g.id === activeGroupId);
  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];
  const members = activeGroupId ? (membersByGroup[activeGroupId] ?? []).filter((m) => !m.revoked) : [];
  const voiceSnapshots = activeGroupId ? (voiceByGroup[activeGroupId] ?? []) : [];
  const metrics = activeGroupId ? (metricsByGroup[activeGroupId] ?? []) : [];

  const textChannels = channels.filter((c) => c.kind === 'Text');
  const voiceChannels = channels.filter((c) => c.kind === 'Voice');
  const memberCount = members.length || activeGroup?.member_count || 0;
  const isGroupFull = memberCount >= MAX_GROUP_MEMBERS;

  const avgRtt =
    metrics.length > 0
      ? Math.round(
          metrics.reduce((acc, m) => acc + (m.rtt_ms ?? 0), 0) /
            Math.max(1, metrics.filter((m) => m.rtt_ms != null).length),
        )
      : null;

  const memberName = (peerId: string) =>
    members.find((m) => m.peer_id === peerId)?.profile.display_name ?? peerId.slice(0, 8);

  const onResizeStart = (event: React.MouseEvent) => {
    event.preventDefault();
    const startX = event.clientX;
    const startWidth = sidebarWidth;
    const onMove = (moveEvent: MouseEvent) => {
      setSidebarWidth(startWidth + (moveEvent.clientX - startX));
    };
    const onUp = () => {
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
    };
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
  };

  const healthLabel =
    status?.health === 'DirectMesh'
      ? 'Direct P2P'
      : status?.health === 'Relayed'
        ? 'Relayed'
        : 'Offline';

  const activeVoiceChannel = joinedVoiceChannelId
    ? channels.find((c) => c.id === joinedVoiceChannelId)
    : undefined;

  return (
    <aside className="chat-channel-sidebar" aria-label="Channels">
      {/* Group header */}
      <div className="chat-sidebar-header">
        <div className="chat-sidebar-group-meta">
          <div className="chat-sidebar-group-name" title={activeGroup?.name}>
            {activeGroup?.name ?? 'No group selected'}
          </div>
          {activeGroup && (
            <div className="chat-sidebar-group-sub">
              <span
                className={`badge ${isGroupFull ? 'badge-warn' : 'badge-ok'}`}
                title={
                  isGroupFull
                    ? `Group has reached the ${MAX_GROUP_MEMBERS}-member cap`
                    : `${memberCount} of ${MAX_GROUP_MEMBERS} members`
                }
              >
                {memberCount}/{MAX_GROUP_MEMBERS}
                {isGroupFull ? ' FULL' : ''}
              </span>
              <span className="muted tabular">E{activeGroup.current_epoch}</span>
            </div>
          )}
        </div>

        {activeGroup && (
          <div className="chat-sidebar-header-actions">
            <button
              type="button"
              className="icon-button"
              aria-label="Create invite ticket"
              title={isGroupFull ? 'Group is full (10/10)' : 'Create invite ticket'}
              onClick={() => openModal({ kind: 'invite-ticket', groupId: activeGroup.id })}
            >
              <Ticket size={14} />
            </button>
            <button
              type="button"
              className="icon-button"
              aria-label="Group settings"
              title="Group settings"
              onClick={() => openModal({ kind: 'group-settings', groupId: activeGroup.id })}
            >
              <Settings2 size={14} />
            </button>
          </div>
        )}
      </div>

      {/* Collapsible channel list */}
      <div className="chat-channel-scroll">
        <div className="chat-channel-section">
          <button
            type="button"
            className="chat-channel-section-toggle"
            aria-expanded={!textCollapsed}
            onClick={() => setTextCollapsed((v) => !v)}
          >
            {textCollapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
            <span>Text Channels</span>
          </button>

          {!textCollapsed && (
            <div className="chat-channel-list">
              {textChannels.map((channel) => {
                const active = channel.id === activeChannelId;
                return (
                  <button
                    key={channel.id}
                    type="button"
                    className={`chat-channel-item${active ? ' is-active' : ''}`}
                    aria-current={active ? 'page' : undefined}
                    onClick={() => void selectChannel(channel.id)}
                  >
                    <Hash size={14} className="chat-channel-icon" />
                    <span className="chat-channel-name">{channel.name}</span>
                  </button>
                );
              })}
            </div>
          )}
        </div>

        <div className="chat-channel-section">
          <button
            type="button"
            className="chat-channel-section-toggle"
            aria-expanded={!voiceCollapsed}
            onClick={() => setVoiceCollapsed((v) => !v)}
          >
            {voiceCollapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
            <span>Voice Rooms</span>
          </button>

          {!voiceCollapsed && (
            <div className="chat-channel-list">
              {voiceChannels.map((channel) => {
                const snap = voiceSnapshots.find((v) => v.channel_id === channel.id);
                const participants = snap?.participants ?? [];
                const active = channel.id === activeChannelId;
                const hasLive4K = participants.some((p) => p.screen_sharing);

                return (
                  <div key={channel.id} className="chat-voice-room-block">
                    <button
                      type="button"
                      className={`chat-channel-item${active ? ' is-active' : ''}`}
                      onClick={() => {
                        if (activeGroupId) void joinVoice(activeGroupId, channel.id);
                      }}
                    >
                      <Volume2 size={14} className="chat-channel-icon" />
                      <span className="chat-channel-name">{channel.name}</span>
                      {hasLive4K && <span className="chat-live-badge">LIVE 4K60</span>}
                    </button>

                    {participants.length > 0 && (
                      <div className="chat-voice-participants">
                        {participants.map((p) => {
                          const isSpeaking = audioLevelsByPeer[p.peer_id]?.is_speaking ?? p.speaking;
                          const member = members.find((m) => m.peer_id === p.peer_id);
                          return (
                            <div
                              key={p.peer_id}
                              className={`chat-voice-member${isSpeaking ? ' is-speaking' : ''}`}
                            >
                              <Avatar
                                name={memberName(p.peer_id)}
                                size="xs"
                                speaking={isSpeaking}
                                avatarBlob={member?.profile.avatar_blob}
                              />
                              <span className="chat-voice-member-name">{memberName(p.peer_id)}</span>
                              <span className="chat-voice-member-icons">
                                {p.screen_sharing && <Monitor size={11} className="is-live" />}
                                {p.deafened ? (
                                  <HeadphoneOff size={11} className="is-muted" />
                                ) : p.muted ? (
                                  <MicOff size={11} className="is-muted" />
                                ) : null}
                              </span>
                            </div>
                          );
                        })}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </div>

      {/* Sidebar footer: status banner + persistent Voice & Stream Dock */}
      <div className="chat-sidebar-footer">
        <StatusBanner />

        <div className="chat-voice-dock">
          <div className="chat-voice-dock-status">
            <div className="chat-voice-dock-health">
              <Wifi size={12} className={status?.health === 'DirectMesh' ? 'is-ok' : 'is-warn'} />
              <span>{activeVoiceChannel ? activeVoiceChannel.name : healthLabel}</span>
              {avgRtt != null && avgRtt > 0 && <span className="tabular muted">{avgRtt}ms</span>}
            </div>
            <div className="chat-voice-dock-sub">
              {activeVoiceChannel
                ? `Voice connected · ${healthLabel}`
                : status?.relay_url
                  ? 'Relay standby ready'
                  : 'Direct mesh active'}
            </div>
          </div>

          <div className="chat-voice-dock-noise">
            <Dropdown
              label="Noise suppression"
              value={audioPrefs.noiseSuppression}
              options={NOISE_OPTIONS}
              onChange={(next) => {
                updateAudioPrefs({ noiseSuppression: next });
                if (voiceConfig) {
                  void saveVoiceConfig({
                    ...voiceConfig,
                    noise_suppression:
                      next === 'off' ? 'Off' : next === 'studio' ? 'Studio' : 'RnNoise',
                  });
                }
              }}
            />
          </div>

          <div className="chat-voice-dock-controls" style={{ position: 'relative' }}>
            {soundboardOpen && activeGroupId && (
              <SoundboardPopover
                groupId={activeGroupId}
                onClose={() => setSoundboardOpen(false)}
              />
            )}
            <button
              type="button"
              className={`chat-dock-btn${muted ? ' is-danger' : ''}`}
              aria-label={muted ? 'Unmute microphone' : 'Mute microphone'}
              aria-pressed={muted}
              title={muted ? 'Unmute' : 'Mute'}
              onClick={() => void toggleMute()}
            >
              {muted ? <MicOff size={15} /> : <Mic size={15} />}
            </button>
            <button
              type="button"
              className={`chat-dock-btn${deafened ? ' is-danger' : ''}`}
              aria-label={deafened ? 'Undeafen audio' : 'Deafen audio'}
              aria-pressed={deafened}
              title={deafened ? 'Undeafen' : 'Deafen'}
              onClick={() => void toggleDeafen()}
            >
              {deafened ? <HeadphoneOff size={15} /> : <Headphones size={15} />}
            </button>
            <button
              type="button"
              className={`chat-dock-btn${screenSharing ? ' is-active' : ''}`}
              aria-label={screenSharing ? 'Stop screen share' : 'Share screen'}
              aria-pressed={screenSharing}
              title={screenSharing ? 'Stop sharing' : 'Share screen (4K60)'}
              onClick={() => {
                if (screenSharing) {
                  void toggleScreenShare();
                } else {
                  setScreenShareModalOpen(true);
                }
              }}
            >
              {screenSharing ? <MonitorOff size={15} /> : <Monitor size={15} />}
            </button>
            <button
              type="button"
              className={`chat-dock-btn${soundboardOpen ? ' is-active' : ''}`}
              aria-label="Open soundboard"
              aria-pressed={soundboardOpen}
              title="Soundboard"
              disabled={!activeGroupId}
              onClick={() => setSoundboardOpen((v) => !v)}
            >
              <Music2 size={15} />
            </button>
            <button
              type="button"
              className="chat-dock-btn is-hangup"
              aria-label="Disconnect voice"
              title="Disconnect voice"
              disabled={!activeVoiceChannel}
              onClick={() => void leaveVoice()}
            >
              <PhoneOff size={15} />
            </button>
          </div>
        </div>
      </div>

      {/* Resizable sidebar handle */}
      <div
        className="chat-sidebar-resizer"
        role="separator"
        aria-orientation="vertical"
        aria-label="Resize channel sidebar"
        onMouseDown={onResizeStart}
      />
    </aside>
  );
};
