import React from 'react';
import {
  FileText,
  Pin,
  Shield,
  UserMinus,
  Users,
  Volume2,
} from 'lucide-react';
import { MAX_GROUP_MEMBERS, type MemberRole } from '../../types/ipc';
import { useChatStore } from '../../store/useChatStore';
import { formatBytes, formatRelativeTime } from '../../lib/format';
import { Avatar } from './Avatar';

const ROLE_ORDER: MemberRole[] = ['Owner', 'Admin', 'Moderator', 'Member'];

export const RightInspector: React.FC<{
  onJumpToMessage: (channelId: string, messageId: string) => void;
}> = ({ onJumpToMessage }) => {
  const inspectorOpen = useChatStore((s) => s.inspectorOpen);
  const inspectorTab = useChatStore((s) => s.inspectorTab);
  const setInspectorTab = useChatStore((s) => s.setInspectorTab);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const identity = useChatStore((s) => s.identity);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const messagesByChannel = useChatStore((s) => s.messagesByChannel);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const metricsByGroup = useChatStore((s) => s.metricsByGroup);
  const memberVolumes = useChatStore((s) => s.memberVolumes);
  const audioLevelsByPeer = useChatStore((s) => s.audioLevelsByPeer);
  const setMemberVolume = useChatStore((s) => s.setMemberVolume);
  const setMemberRole = useChatStore((s) => s.setMemberRole);
  const kickMember = useChatStore((s) => s.kickMember);

  if (!inspectorOpen) return null;

  const members = activeGroupId
    ? (membersByGroup[activeGroupId] ?? []).filter((m) => !m.revoked)
    : [];
  const metrics = activeGroupId ? (metricsByGroup[activeGroupId] ?? []) : [];
  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];

  const localMember = members.find((m) => m.peer_id === identity?.peer_id);
  const canModerate = localMember?.role === 'Owner' || localMember?.role === 'Admin';

  const onlineMembers = members.filter((m) => m.profile.status !== 'Offline');
  const offlineMembers = members.filter((m) => m.profile.status === 'Offline');

  const groupMessages = channels.flatMap((c) => messagesByChannel[c.id] ?? []);
  const pinnedMessages = groupMessages.filter((m) => m.pinned && !m.deleted);
  const sharedAttachments = groupMessages.flatMap((m) =>
    m.attachments.map((att) => ({ ...att, message: m })),
  );

  const memberCount = members.length;
  const isFull = memberCount >= MAX_GROUP_MEMBERS;

  const renderMember = (m: (typeof members)[number]) => {
    const net = metrics.find((x) => x.peer_id === m.peer_id);
    const isSelf = m.peer_id === identity?.peer_id;
    const vol = memberVolumes[m.peer_id] ?? 100;

    const isSpeaking = audioLevelsByPeer[m.peer_id]?.is_speaking ?? false;
    return (
      <div key={m.peer_id} className="chat-member-card">
        <div className="chat-member-top">
          <Avatar
            name={m.profile.display_name}
            size="sm"
            status={m.profile.status}
            speaking={isSpeaking}
            avatarBlob={m.profile.avatar_blob}
          />
          <div className="chat-member-info">
            <div className="chat-member-name-row">
              <span className="chat-member-name">{m.profile.display_name}</span>
              {m.role !== 'Member' && (
                <span className={`chat-role-badge is-${m.role.toLowerCase()}`}>{m.role}</span>
              )}
            </div>
            <div className="chat-member-sub muted">
              {m.profile.status_text ?? m.profile.status}
            </div>
          </div>
        </div>

        <div className="chat-member-net-row">
          <span className={`chat-nat-pill ${net?.direct === false ? 'is-relay' : 'is-direct'}`}>
            {net ? (net.direct ? `Direct · ${net.rtt_ms ?? '—'}ms` : `Relay · ${net.rtt_ms ?? '—'}ms`) : m.profile.status}
          </span>
        </div>

        {!isSelf && (
          <div className="chat-member-volume">
            <Volume2 size={11} className="muted" />
            <input
              type="range"
              min={0}
              max={200}
              value={vol}
              aria-label={`Volume for ${m.profile.display_name}`}
              onChange={(e) => setMemberVolume(m.peer_id, Number(e.target.value))}
            />
            <span className="tabular muted">{vol}%</span>
          </div>
        )}

        {canModerate && !isSelf && activeGroupId && (
          <div className="chat-member-admin-actions">
            <button
              type="button"
              className="button button-quiet chat-mini-btn"
              title="Cycle role"
              onClick={() => {
                const idx = ROLE_ORDER.indexOf(m.role);
                const next = ROLE_ORDER[(idx + 1) % ROLE_ORDER.length];
                void setMemberRole(activeGroupId, m.peer_id, next === 'Owner' ? 'Admin' : next);
              }}
            >
              <Shield size={11} />
              <span>Role</span>
            </button>
            <button
              type="button"
              className="button button-quiet button-danger-quiet chat-mini-btn"
              title="Kick and revoke member"
              onClick={() => void kickMember(activeGroupId, m.peer_id, 'Removed by admin')}
            >
              <UserMinus size={11} />
              <span>Kick</span>
            </button>
          </div>
        )}
      </div>
    );
  };

  return (
    <aside className="chat-member-rail" aria-label="Inspector">
      <div className="chat-inspector-tabs" role="tablist">
        <button
          type="button"
          role="tab"
          aria-selected={inspectorTab === 'members'}
          className={`chat-inspector-tab${inspectorTab === 'members' ? ' is-active' : ''}`}
          onClick={() => setInspectorTab('members')}
        >
          <Users size={13} />
          <span className="tabular">
            {memberCount}/{MAX_GROUP_MEMBERS}
          </span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={inspectorTab === 'pins'}
          className={`chat-inspector-tab${inspectorTab === 'pins' ? ' is-active' : ''}`}
          onClick={() => setInspectorTab('pins')}
        >
          <Pin size={13} />
          <span className="tabular">{pinnedMessages.length}</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={inspectorTab === 'media'}
          className={`chat-inspector-tab${inspectorTab === 'media' ? ' is-active' : ''}`}
          onClick={() => setInspectorTab('media')}
        >
          <FileText size={13} />
          <span className="tabular">{sharedAttachments.length}</span>
        </button>
      </div>

      <div className="chat-inspector-body">
        {inspectorTab === 'members' && (
          <>
            {isFull && (
              <div className="warn-banner chat-cap-warning">
                Group is at the {MAX_GROUP_MEMBERS}/{MAX_GROUP_MEMBERS} member cap.
              </div>
            )}
            <div className="chat-inspector-section-title">Online — {onlineMembers.length}</div>
            <div className="chat-member-list">{onlineMembers.map(renderMember)}</div>
            {offlineMembers.length > 0 && (
              <>
                <div className="chat-inspector-section-title">
                  Offline — {offlineMembers.length}
                </div>
                <div className="chat-member-list">{offlineMembers.map(renderMember)}</div>
              </>
            )}
          </>
        )}

        {inspectorTab === 'pins' && (
          <div className="chat-pins-list">
            {pinnedMessages.length === 0 ? (
              <div className="muted chat-inspector-empty">No pinned messages yet.</div>
            ) : (
              pinnedMessages.map((msg) => {
                const author = members.find((m) => m.peer_id === msg.author_id);
                return (
                  <button
                    key={msg.id}
                    type="button"
                    className="chat-pin-card"
                    onClick={() => onJumpToMessage(msg.channel_id, msg.id)}
                  >
                    <div className="chat-pin-meta">
                      <strong>{author?.profile.display_name ?? msg.author_id.slice(0, 8)}</strong>
                      <span className="muted">{formatRelativeTime(msg.timestamp_ms)}</span>
                    </div>
                    <div className="chat-pin-content">{msg.content}</div>
                  </button>
                );
              })
            )}
          </div>
        )}

        {inspectorTab === 'media' && (
          <div className="chat-media-list">
            {sharedAttachments.length === 0 ? (
              <div className="muted chat-inspector-empty">
                No shared files in {activeChannelId ? 'this group' : 'view'}.
              </div>
            ) : (
              sharedAttachments.map((att) => (
                <button
                  key={`${att.message.id}-${att.blob_hash}`}
                  type="button"
                  className="chat-media-item"
                  onClick={() => onJumpToMessage(att.message.channel_id, att.message.id)}
                >
                  <div className="chat-media-name" title={att.filename}>
                    {att.filename}
                  </div>
                  <div className="chat-media-meta muted">
                    <span className="tabular">{formatBytes(att.size_bytes)}</span>
                    <span>·</span>
                    <span className="mono">{att.blob_hash.slice(0, 6)}</span>
                  </div>
                </button>
              ))
            )}
          </div>
        )}
      </div>
    </aside>
  );
};
