import React, { useEffect, useRef, useState } from 'react';
import {
  Bell,
  BellOff,
  CheckCheck,
  ChevronDown,
  ChevronRight,
  Copy,
  Hash,
  HeadphoneOff,
  Headphones,
  Lock,
  LogOut,
  Mic,
  MicOff,
  Monitor,
  MonitorOff,
  Music2,
  PhoneOff,
  Plus,
  Settings,
  Settings2,
  Trash2,
  UserPlus,
  Volume2,
  Wifi,
} from 'lucide-react';
import { MAX_GROUP_MEMBERS, type ChannelMeta } from '../../types/ipc';
import { StatusBanner } from '../Feedback';
import { useAppStore } from '../../store/useAppStore';
import { useChatStore } from '../../store/useChatStore';
import { copyText } from '../../lib/clipboard';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { toast } from '../../store/feedback';
import { AudioDevicePopover, type AudioDevicePopoverKind } from './AudioDevicePopover';
import { Avatar } from './Avatar';
import { ChatContextMenu, type ChatContextMenuEntry } from './ChatContextMenu';
import { ConfirmDialog } from './ConfirmDialog';
import { SoundboardPopover } from './SoundboardPopover';
import { UserStatusPopover } from './UserStatusPopover';

export const ChannelSidebar: React.FC = () => {
  const [textCollapsed, setTextCollapsed] = useState(false);
  const [voiceCollapsed, setVoiceCollapsed] = useState(false);
  const [soundboardOpen, setSoundboardOpen] = useState(false);
  const [statusMenuOpen, setStatusMenuOpen] = useState(false);
  const [audioMenu, setAudioMenu] = useState<AudioDevicePopoverKind | null>(null);
  const [groupMenuOpen, setGroupMenuOpen] = useState(false);
  const [channelMenu, setChannelMenu] = useState<{
    x: number;
    y: number;
    channel: ChannelMeta;
  } | null>(null);
  const [confirmState, setConfirmState] = useState<
    | null
    | { kind: 'leave-group'; groupId: string; name: string }
    | { kind: 'delete-channel'; groupId: string; channelId: string; name: string }
  >(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const userBarRef = useRef<HTMLDivElement>(null);
  const profileButtonRef = useRef<HTMLButtonElement>(null);
  const micButtonRef = useRef<HTMLButtonElement>(null);
  const deafenButtonRef = useRef<HTMLButtonElement>(null);

  const setPage = useAppStore((s) => s.setPage);

  const ready = useChatStore((s) => s.ready);
  const identity = useChatStore((s) => s.identity);
  const localAvatarUrl = useChatStore((s) => s.localAvatarUrl);
  const groups = useChatStore((s) => s.groups);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const unreadByChannel = useChatStore((s) => s.unreadByChannel);
  const mentionsByChannel = useChatStore((s) => s.mentionsByChannel);
  const mutedChannelIds = useChatStore((s) => s.mutedChannelIds);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const voiceByGroup = useChatStore((s) => s.voiceByGroup);
  const metricsByGroup = useChatStore((s) => s.metricsByGroup);
  const audioLevelsByPeer = useChatStore((s) => s.audioLevelsByPeer);
  const status = useChatStore((s) => s.status);
  const joinedVoiceGroupId = useChatStore((s) => s.joinedVoiceGroupId);
  const joinedVoiceChannelId = useChatStore((s) => s.joinedVoiceChannelId);
  const muted = useChatStore((s) => s.muted);
  const deafened = useChatStore((s) => s.deafened);
  const screenSharing = useChatStore((s) => s.screenSharing);
  const sidebarWidth = useChatStore((s) => s.sidebarWidth);

  const selectChannel = useChatStore((s) => s.selectChannel);
  const markChannelRead = useChatStore((s) => s.markChannelRead);
  const toggleMuteChannel = useChatStore((s) => s.toggleMuteChannel);
  const deleteChannel = useChatStore((s) => s.deleteChannel);
  const joinVoice = useChatStore((s) => s.joinVoice);
  const leaveVoice = useChatStore((s) => s.leaveVoice);
  const watchStream = useChatStore((s) => s.watchStream);
  const toggleMute = useChatStore((s) => s.toggleMute);
  const toggleDeafen = useChatStore((s) => s.toggleDeafen);
  const toggleScreenShare = useChatStore((s) => s.toggleScreenShare);
  const setScreenShareModalOpen = useChatStore((s) => s.setScreenShareModalOpen);
  const openModal = useChatStore((s) => s.openModal);
  const leaveGroup = useChatStore((s) => s.leaveGroup);
  const setSidebarWidth = useChatStore((s) => s.setSidebarWidth);
  const lockStatus = useChatStore((s) => s.lockStatus);
  const lockApp = useChatStore((s) => s.lockApp);

  useEffect(() => {
    if (!groupMenuOpen) return;
    const token = pushEscapeLayer();
    const onDown = (e: MouseEvent) => {
      if (menuRef.current && !menuRef.current.contains(e.target as Node)) {
        setGroupMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        setGroupMenuOpen(false);
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
    };
  }, [groupMenuOpen]);

  const activeGroup = groups.find((g) => g.id === activeGroupId);
  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];
  const members = activeGroupId
    ? (membersByGroup[activeGroupId] ?? []).filter((m) => !m.revoked)
    : [];
  const voiceSnapshots = activeGroupId ? (voiceByGroup[activeGroupId] ?? []) : [];
  const metrics = activeGroupId ? (metricsByGroup[activeGroupId] ?? []) : [];

  const textChannels = channels.filter((c) => c.kind === 'Text');
  const voiceChannels = channels.filter((c) => c.kind === 'Voice');
  const memberCount = members.length || activeGroup?.member_count || 0;
  const isGroupFull = memberCount >= MAX_GROUP_MEMBERS;
  const localMember = members.find((m) => m.peer_id === identity?.peer_id);
  const canManageChannels = localMember?.role === 'Owner' || localMember?.role === 'Admin';

  const openChannelMenu = (e: React.MouseEvent, channel: ChannelMeta) => {
    e.preventDefault();
    setChannelMenu({ x: e.clientX, y: e.clientY, channel });
  };

  const channelMenuItems: ChatContextMenuEntry[] = channelMenu
    ? (() => {
        const isMuted = Boolean(mutedChannelIds[channelMenu.channel.id]);
        return [
          {
            label: 'Mark as Read',
            icon: <CheckCheck size={14} />,
            disabled:
              (unreadByChannel[channelMenu.channel.id] ?? 0) === 0 &&
              (mentionsByChannel[channelMenu.channel.id] ?? 0) === 0,
            onSelect: () => {
              markChannelRead(channelMenu.channel.id);
              toast.success(`Marked #${channelMenu.channel.name} as read`);
            },
          },
          {
            label: isMuted ? 'Unmute Channel' : 'Mute Channel',
            icon: isMuted ? <Bell size={14} /> : <BellOff size={14} />,
            onSelect: () => {
              toggleMuteChannel(channelMenu.channel.id);
              toast.info(
                isMuted
                  ? `Unmuted #${channelMenu.channel.name}`
                  : `Muted #${channelMenu.channel.name}`,
              );
            },
          },
          {
            label: 'Copy Channel Name',
            icon: <Copy size={14} />,
            onSelect: async () => {
              const label =
                channelMenu.channel.kind === 'Text'
                  ? `#${channelMenu.channel.name}`
                  : channelMenu.channel.name;
              const ok = await copyText(label);
              if (ok) toast.success(`Copied ${label}`);
            },
          },
          ...(canManageChannels && activeGroupId
            ? [
                { type: 'separator' as const },
                {
                  label: 'Delete Channel',
                  icon: <Trash2 size={14} />,
                  danger: true,
                  onSelect: (evt?: { shiftKey: boolean }) => {
                    const name = channelMenu.channel.name;
                    if (evt?.shiftKey) {
                      void deleteChannel(activeGroupId, channelMenu.channel.id).then(() => {
                        toast.success(`Deleted ${name}`);
                      });
                      return;
                    }
                    setConfirmState({
                      kind: 'delete-channel',
                      groupId: activeGroupId,
                      channelId: channelMenu.channel.id,
                      name,
                    });
                  },
                },
              ]
            : []),
        ];
      })()
    : [];

  const avgRtt =
    metrics.length > 0
      ? Math.round(
          metrics.reduce((acc, m) => acc + (m.rtt_ms ?? 0), 0) /
            Math.max(1, metrics.filter((m) => m.rtt_ms != null).length),
        )
      : null;

  const connectionTooltip = (() => {
    const mode =
      status?.health === 'DirectMesh'
        ? 'Direct connection'
        : status?.health === 'Relayed'
          ? 'Relayed connection'
          : 'Connecting';
    return avgRtt != null && avgRtt > 0 ? `${mode} · ${avgRtt} ms` : mode;
  })();

  const activeVoiceGroupChannels = joinedVoiceGroupId
    ? (channelsByGroup[joinedVoiceGroupId] ?? [])
    : [];
  const activeVoiceChannel = joinedVoiceChannelId
    ? activeVoiceGroupChannels.find((c) => c.id === joinedVoiceChannelId)
    : undefined;
  const activeVoiceGroupName = joinedVoiceGroupId
    ? groups.find((g) => g.id === joinedVoiceGroupId)?.name
    : undefined;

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

  const myName = identity?.profile.display_name || 'You';
  const myStatus = identity?.profile.status ?? 'Online';
  const myStatusLabel =
    identity?.profile.status_text ||
    (myStatus === 'DoNotDisturb'
      ? 'Do Not Disturb'
      : myStatus === 'Offline'
        ? 'Invisible'
        : myStatus);

  return (
    <aside className="chat-channel-sidebar" aria-label="Channels">
      {/* Group Header */}
      <div className="chat-sidebar-header" ref={menuRef}>
        <button
          type="button"
          className="chat-sidebar-group-btn"
          aria-expanded={groupMenuOpen}
          aria-haspopup="menu"
          disabled={!activeGroup}
          onClick={() => setGroupMenuOpen((v) => !v)}
        >
          <span className="chat-sidebar-group-name" title={activeGroup?.name}>
            {activeGroup?.name ?? 'TruongChat'}
          </span>
          {activeGroup && (
            <ChevronDown
              size={15}
              className={`chat-sidebar-chevron${groupMenuOpen ? ' is-open' : ''}`}
            />
          )}
        </button>

        {activeGroup && (
          <button
            type="button"
            className="icon-button chat-sidebar-invite-btn"
            aria-label="Invite People"
            title={isGroupFull ? 'Group is full (10/10)' : 'Invite People'}
            onClick={() => openModal({ kind: 'invite-ticket', groupId: activeGroup.id })}
          >
            <UserPlus size={15} />
          </button>
        )}

        {groupMenuOpen && activeGroup && (
          <div className="panel chat-group-dropdown" role="menu" aria-label="Group menu">
            <button
              type="button"
              role="menuitem"
              className="chat-group-menu-item is-accent"
              onClick={() => {
                setGroupMenuOpen(false);
                openModal({ kind: 'invite-ticket', groupId: activeGroup.id });
              }}
            >
              <span>Invite People</span>
              <UserPlus size={14} />
            </button>
            <button
              type="button"
              role="menuitem"
              className="chat-group-menu-item"
              onClick={() => {
                setGroupMenuOpen(false);
                openModal({
                  kind: 'create-channel',
                  groupId: activeGroup.id,
                  defaultKind: 'Text',
                });
              }}
            >
              <span>Create Channel</span>
              <Plus size={14} />
            </button>
            <button
              type="button"
              role="menuitem"
              className="chat-group-menu-item"
              onClick={() => {
                setGroupMenuOpen(false);
                openModal({ kind: 'group-settings', groupId: activeGroup.id });
              }}
            >
              <span>Group Settings</span>
              <Settings2 size={14} />
            </button>
            <div className="chat-menu-sep" aria-hidden="true" />
            <button
              type="button"
              role="menuitem"
              className="chat-group-menu-item is-danger"
              onClick={() => {
                setGroupMenuOpen(false);
                setConfirmState({
                  kind: 'leave-group',
                  groupId: activeGroup.id,
                  name: activeGroup.name,
                });
              }}
            >
              <span>Leave Group</span>
              <LogOut size={14} />
            </button>
          </div>
        )}
      </div>

      {/* Collapsible Channel List */}
      <div className="chat-channel-scroll">
        {!ready ? (
          <div className="chat-channel-skeleton" aria-hidden="true">
            <div className="chat-skeleton-line" style={{ width: '58%' }} />
            <div className="chat-skeleton-line" style={{ width: '82%' }} />
            <div className="chat-skeleton-line" style={{ width: '74%' }} />
            <div className="chat-skeleton-line" style={{ width: '68%' }} />
            <div className="chat-skeleton-line" style={{ width: '50%', marginTop: 14 }} />
            <div className="chat-skeleton-line" style={{ width: '76%' }} />
          </div>
        ) : (
        <>
        <div className="chat-channel-section">
          <div className="chat-channel-section-header">
            <button
              type="button"
              className="chat-channel-section-toggle"
              aria-expanded={!textCollapsed}
              onClick={() => setTextCollapsed((v) => !v)}
            >
              {textCollapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
              <span>Text Channels</span>
            </button>
            {activeGroup && (
              <button
                type="button"
                className="chat-channel-add-btn"
                aria-label="Create text channel"
                title="Create Channel"
                onClick={() =>
                  openModal({
                    kind: 'create-channel',
                    groupId: activeGroup.id,
                    defaultKind: 'Text',
                  })
                }
              >
                <Plus size={13} />
              </button>
            )}
          </div>

          {!textCollapsed && (
            <div className="chat-channel-list">
              {textChannels.map((channel) => {
                const active = channel.id === activeChannelId;
                const isChannelMuted = Boolean(mutedChannelIds[channel.id]);
                const mentionCount =
                  !active && !isChannelMuted ? (mentionsByChannel[channel.id] ?? 0) : 0;
                const unread =
                  !active && !isChannelMuted && (unreadByChannel[channel.id] ?? 0) > 0;
                return (
                  <div key={channel.id} className="chat-channel-row-wrap">
                    {unread && mentionCount === 0 && (
                      <span
                        className="chat-channel-unread-dot"
                        aria-label="Unread messages"
                      />
                    )}
                    <button
                      type="button"
                      className={`chat-channel-item${active ? ' is-active' : ''}${unread || mentionCount > 0 ? ' is-unread' : ''}${isChannelMuted ? ' is-muted' : ''}`}
                      aria-current={active ? 'page' : undefined}
                      onClick={() => void selectChannel(channel.id)}
                      onContextMenu={(e) => openChannelMenu(e, channel)}
                    >
                      <Hash size={15} className="chat-channel-icon" />
                      <span className="chat-channel-name">{channel.name}</span>
                      {mentionCount > 0 && (
                        <span
                          className="chat-channel-mention-badge"
                          aria-label={`${mentionCount} mention${mentionCount === 1 ? '' : 's'}`}
                        >
                          {mentionCount > 99 ? '99+' : mentionCount}
                        </span>
                      )}
                      {isChannelMuted && (
                        <BellOff
                          size={12}
                          className="chat-channel-muted-icon"
                          aria-label="Channel muted"
                        />
                      )}
                    </button>
                  </div>
                );
              })}
            </div>
          )}
        </div>

        <div className="chat-channel-section">
          <div className="chat-channel-section-header">
            <button
              type="button"
              className="chat-channel-section-toggle"
              aria-expanded={!voiceCollapsed}
              onClick={() => setVoiceCollapsed((v) => !v)}
            >
              {voiceCollapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
              <span>Voice Channels</span>
            </button>
            {activeGroup && (
              <button
                type="button"
                className="chat-channel-add-btn"
                aria-label="Create voice channel"
                title="Create Voice Channel"
                onClick={() =>
                  openModal({
                    kind: 'create-channel',
                    groupId: activeGroup.id,
                    defaultKind: 'Voice',
                  })
                }
              >
                <Plus size={13} />
              </button>
            )}
          </div>

          {!voiceCollapsed && (
            <div className="chat-channel-list">
              {voiceChannels.map((channel) => {
                const snap = voiceSnapshots.find((v) => v.channel_id === channel.id);
                const participants = snap?.participants ?? [];
                const active = channel.id === activeChannelId;
                const isJoinedHere = channel.id === joinedVoiceChannelId;
                const isChannelMuted = Boolean(mutedChannelIds[channel.id]);

                return (
                  <div key={channel.id} className="chat-voice-room-block">
                    <button
                      type="button"
                      className={`chat-channel-item${active ? ' is-active' : ''}${isJoinedHere ? ' is-connected' : ''}${isChannelMuted ? ' is-muted' : ''}`}
                      onClick={() => {
                        if (activeGroupId) void joinVoice(activeGroupId, channel.id);
                      }}
                      onContextMenu={(e) => openChannelMenu(e, channel)}
                    >
                      <Volume2 size={15} className="chat-channel-icon" />
                      <span className="chat-channel-name">{channel.name}</span>
                      {isChannelMuted && (
                        <BellOff
                          size={12}
                          className="chat-channel-muted-icon"
                          aria-label="Channel muted"
                        />
                      )}
                    </button>

                    {participants.length > 0 && (
                      <div className="chat-voice-participants">
                        {participants.map((p) => {
                          const isSpeaking =
                            audioLevelsByPeer[p.peer_id]?.is_speaking ?? p.speaking;
                          const member = members.find((m) => m.peer_id === p.peer_id);
                          const display = memberName(p.peer_id);
                          return (
                            <div
                              key={p.peer_id}
                              className={`chat-voice-member${isSpeaking ? ' is-speaking' : ''}`}
                            >
                              <Avatar
                                name={display}
                                size="xs"
                                speaking={isSpeaking}
                                avatarBlob={member?.profile.avatar_blob}
                              />
                              <span className="chat-voice-member-name">{display}</span>
                              <span className="chat-voice-member-icons">
                                {p.screen_sharing && (
                                  <button
                                    type="button"
                                    className="chat-live-badge is-clickable"
                                    title={`Watch ${display}'s stream`}
                                    onClick={() => {
                                      if (!activeGroupId) return;
                                      void joinVoice(activeGroupId, channel.id).then(() =>
                                        watchStream(activeGroupId, channel.id, p.peer_id),
                                      );
                                    }}
                                  >
                                    LIVE
                                  </button>
                                )}
                                {p.deafened ? (
                                  <HeadphoneOff size={12} className="is-muted" />
                                ) : p.muted ? (
                                  <MicOff size={12} className="is-muted" />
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
        </>
        )}
      </div>

      {/* Bottom Dock: Status banner + Slide-up Voice Connected (only when in voice!) + Classic Discord User Bar */}
      <div className="chat-sidebar-footer">
        <StatusBanner />

        {activeVoiceChannel && (
          <div className="chat-voice-connected-panel" role="status" aria-label="Voice connected">
            <div className="chat-voice-connected-top">
              <div className="chat-voice-connected-meta" title={connectionTooltip}>
                <div className="chat-voice-connected-status">
                  <Wifi size={13} className="is-ok" />
                  <span>Voice Connected</span>
                </div>
                <div className="chat-voice-connected-room">
                  {activeVoiceChannel.name}
                  {activeVoiceGroupName ? ` · ${activeVoiceGroupName}` : ''}
                </div>
              </div>
              <button
                type="button"
                className="icon-button chat-hangup-btn"
                aria-label="Disconnect voice"
                title="Disconnect"
                onClick={() => void leaveVoice()}
              >
                <PhoneOff size={15} />
              </button>
            </div>

            <div className="chat-voice-connected-actions" style={{ position: 'relative' }}>
              {soundboardOpen && activeGroupId && (
                <SoundboardPopover
                  groupId={activeGroupId}
                  onClose={() => setSoundboardOpen(false)}
                />
              )}
              <button
                type="button"
                className={`chat-dock-pill-btn${screenSharing ? ' is-active' : ''}`}
                aria-label={screenSharing ? 'Stop screen share' : 'Share screen'}
                aria-pressed={screenSharing}
                onClick={() => {
                  if (screenSharing) {
                    void toggleScreenShare();
                  } else {
                    setScreenShareModalOpen(true);
                  }
                }}
              >
                {screenSharing ? <MonitorOff size={14} /> : <Monitor size={14} />}
                <span>{screenSharing ? 'Stop Sharing' : 'Share Screen'}</span>
              </button>
              <button
                type="button"
                className={`chat-dock-pill-btn${soundboardOpen ? ' is-active' : ''}`}
                aria-label="Open soundboard"
                aria-pressed={soundboardOpen}
                onClick={() => setSoundboardOpen((v) => !v)}
              >
                <Music2 size={14} />
                <span>Soundboard</span>
              </button>
            </div>
          </div>
        )}

        {/* Classic Discord User Profile Bar */}
        <div className="chat-user-bar-wrap" ref={userBarRef}>
          {statusMenuOpen && (
            <UserStatusPopover
              containerRef={userBarRef}
              onClose={(restoreFocus) => {
                setStatusMenuOpen(false);
                if (restoreFocus) {
                  profileButtonRef.current?.focus();
                }
              }}
            />
          )}
          {audioMenu && (
            <AudioDevicePopover
              kind={audioMenu}
              containerRef={userBarRef}
              onClose={(restoreFocus) => {
                const closingKind = audioMenu;
                setAudioMenu(null);
                if (restoreFocus) {
                  if (closingKind === 'input') {
                    micButtonRef.current?.focus();
                  } else {
                    deafenButtonRef.current?.focus();
                  }
                }
              }}
            />
          )}
          <div className="chat-user-bar" aria-label="User controls">
            <button
              ref={profileButtonRef}
              type="button"
              className={`chat-user-bar-profile${statusMenuOpen ? ' is-open' : ''}`}
              aria-haspopup="dialog"
              aria-expanded={statusMenuOpen}
              aria-label={`Set status for ${myName}`}
              title="Set status"
              onClick={() => {
                setAudioMenu(null);
                setStatusMenuOpen((v) => !v);
              }}
            >
              <Avatar
                name={myName}
                size="sm"
                status={myStatus}
                avatarBlob={identity?.profile.avatar_blob}
                avatarUrl={localAvatarUrl}
              />
              <div className="chat-user-bar-info">
                <div className="chat-user-bar-name">{myName}</div>
                <div className="chat-user-bar-status">{myStatusLabel}</div>
              </div>
            </button>

          <div className="chat-user-bar-actions">
            <button
              ref={micButtonRef}
              type="button"
              className={`icon-button chat-user-btn${muted ? ' is-danger' : ''}`}
              aria-label={muted ? 'Unmute microphone' : 'Mute microphone'}
              aria-pressed={muted}
              aria-haspopup="dialog"
              aria-expanded={audioMenu === 'input'}
              title={
                muted
                  ? 'Unmute (Right-click for input device)'
                  : 'Mute (Right-click for input device)'
              }
              onClick={() => void toggleMute()}
              onContextMenu={(e) => {
                e.preventDefault();
                setStatusMenuOpen(false);
                setAudioMenu((prev) => (prev === 'input' ? null : 'input'));
              }}
            >
              {muted ? <MicOff size={15} /> : <Mic size={15} />}
            </button>
            <button
              ref={deafenButtonRef}
              type="button"
              className={`icon-button chat-user-btn${deafened ? ' is-danger' : ''}`}
              aria-label={deafened ? 'Undeafen audio' : 'Deafen audio'}
              aria-pressed={deafened}
              aria-haspopup="dialog"
              aria-expanded={audioMenu === 'output'}
              title={
                deafened
                  ? 'Undeafen (Right-click for output device)'
                  : 'Deafen (Right-click for output device)'
              }
              onClick={() => void toggleDeafen()}
              onContextMenu={(e) => {
                e.preventDefault();
                setStatusMenuOpen(false);
                setAudioMenu((prev) => (prev === 'output' ? null : 'output'));
              }}
            >
              {deafened ? <HeadphoneOff size={15} /> : <Headphones size={15} />}
            </button>
            {lockStatus.enabled && (
              <button
                type="button"
                className="icon-button chat-user-btn"
                aria-label="Lock app"
                title="Lock App (⌘⇧L)"
                onClick={() => void lockApp()}
              >
                <Lock size={15} />
              </button>
            )}
            <button
              type="button"
              className="icon-button chat-user-btn"
              aria-label="Settings"
              title="Settings (⌘,)"
              onClick={() => setPage('settings')}
            >
              <Settings size={15} />
            </button>
          </div>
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

      {channelMenu && (
        <ChatContextMenu
          x={channelMenu.x}
          y={channelMenu.y}
          label="Channel actions"
          items={channelMenuItems}
          onClose={() => setChannelMenu(null)}
        />
      )}

      <ConfirmDialog
        open={confirmState !== null}
        title={confirmState?.kind === 'leave-group' ? 'Leave Group' : 'Delete Channel'}
        description={
          confirmState?.kind === 'leave-group'
            ? `Are you sure you want to leave ${confirmState.name}? You'll need a new invite code to rejoin.`
            : confirmState
              ? `Are you sure you want to delete #${confirmState.name}? This cannot be undone.`
              : ''
        }
        hint={
          confirmState?.kind === 'delete-channel'
            ? 'Tip: Hold Shift while clicking Delete to skip this confirmation.'
            : undefined
        }
        confirmLabel={confirmState?.kind === 'leave-group' ? 'Leave Group' : 'Delete Channel'}
        onCancel={() => setConfirmState(null)}
        onConfirm={() => {
          const target = confirmState;
          setConfirmState(null);
          if (!target) return;
          if (target.kind === 'leave-group') {
            void leaveGroup(target.groupId).then(() => {
              toast.success(`Left ${target.name}`);
            });
          } else {
            void deleteChannel(target.groupId, target.channelId).then(() => {
              toast.success(`Deleted ${target.name}`);
            });
          }
        }}
      />
    </aside>
  );
};
