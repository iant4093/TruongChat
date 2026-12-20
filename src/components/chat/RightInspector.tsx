import React, { useEffect, useRef, useState } from 'react';
import { Shield, ShieldCheck, UserMinus, UserPlus, Volume2, X } from 'lucide-react';
import { MAX_GROUP_MEMBERS, type MemberRecord, type MemberRole } from '../../types/ipc';
import { useChatStore } from '../../store/useChatStore';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { Avatar } from './Avatar';

const ROLE_ORDER: MemberRole[] = ['Owner', 'Admin', 'Moderator', 'Member'];

export const RightInspector: React.FC = () => {
  const [selectedPeerId, setSelectedPeerId] = useState<string | null>(null);
  const popoverRef = useRef<HTMLDivElement>(null);

  const inspectorOpen = useChatStore((s) => s.inspectorOpen);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const identity = useChatStore((s) => s.identity);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const memberVolumes = useChatStore((s) => s.memberVolumes);
  const audioLevelsByPeer = useChatStore((s) => s.audioLevelsByPeer);
  const setMemberVolume = useChatStore((s) => s.setMemberVolume);
  const setMemberRole = useChatStore((s) => s.setMemberRole);
  const kickMember = useChatStore((s) => s.kickMember);
  const openModal = useChatStore((s) => s.openModal);
  const verifiedPeers = useChatStore((s) => s.verifiedPeers);
  const openSafetyNumber = useChatStore((s) => s.openSafetyNumber);

  useEffect(() => {
    setSelectedPeerId(null);
  }, [activeGroupId]);

  useEffect(() => {
    if (!selectedPeerId) return;
    const token = pushEscapeLayer();
    const onDown = (e: MouseEvent) => {
      if (popoverRef.current && !popoverRef.current.contains(e.target as Node)) {
        setSelectedPeerId(null);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        setSelectedPeerId(null);
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
    };
  }, [selectedPeerId]);

  if (!inspectorOpen) return null;

  const members = activeGroupId
    ? (membersByGroup[activeGroupId] ?? []).filter((m) => !m.revoked)
    : [];

  const localMember = members.find((m) => m.peer_id === identity?.peer_id);
  const canModerate = localMember?.role === 'Owner' || localMember?.role === 'Admin';

  const onlineMembers = members.filter((m) => m.profile.status !== 'Offline');
  const offlineMembers = members.filter((m) => m.profile.status === 'Offline');

  const memberCount = members.length;
  const isFull = memberCount >= MAX_GROUP_MEMBERS;
  const selectedMember = selectedPeerId
    ? members.find((m) => m.peer_id === selectedPeerId) ?? null
    : null;

  const renderMemberRow = (m: MemberRecord) => {
    const isOffline = m.profile.status === 'Offline';
    const isSpeaking = audioLevelsByPeer[m.peer_id]?.is_speaking ?? false;
    const isSelected = selectedPeerId === m.peer_id;
    const isVerified = Boolean(verifiedPeers[m.peer_id]);

    return (
      <button
        key={m.peer_id}
        type="button"
        className={`chat-member-row${isOffline ? ' is-offline' : ''}${isSelected ? ' is-selected' : ''}`}
        aria-expanded={isSelected}
        onClick={() => setSelectedPeerId((prev) => (prev === m.peer_id ? null : m.peer_id))}
        onContextMenu={(e) => {
          e.preventDefault();
          setSelectedPeerId(m.peer_id);
        }}
      >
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
            {isVerified && (
              <ShieldCheck
                size={13}
                className="chat-verified-icon"
                aria-label="Verified"
              />
            )}
            {m.role !== 'Member' && (
              <span className={`chat-role-badge is-${m.role.toLowerCase()}`}>{m.role}</span>
            )}
          </div>
          {m.profile.status_text && (
            <div className="chat-member-sub muted">{m.profile.status_text}</div>
          )}
        </div>
      </button>
    );
  };

  return (
    <aside className="chat-member-rail" aria-label="Members">
      <div className="chat-members-header">
        <span className="chat-members-header-title">Members</span>
        <span className={`chat-members-count tabular${isFull ? ' is-full' : ''}`}>
          {memberCount} / {MAX_GROUP_MEMBERS}
        </span>
      </div>

      <div className="chat-inspector-body">
        {isFull && (
          <div className="warn-banner chat-cap-warning">
            Group is full ({MAX_GROUP_MEMBERS}/{MAX_GROUP_MEMBERS}).
          </div>
        )}

        <div className="chat-inspector-section-title">Online — {onlineMembers.length}</div>
        <div className="chat-member-list">{onlineMembers.map(renderMemberRow)}</div>

        {offlineMembers.length > 0 && (
          <>
            <div className="chat-inspector-section-title">
              Offline — {offlineMembers.length}
            </div>
            <div className="chat-member-list">{offlineMembers.map(renderMemberRow)}</div>
          </>
        )}

        {activeGroupId && !isFull && (
          <button
            type="button"
            className="button chat-members-invite-btn"
            onClick={() => openModal({ kind: 'invite-ticket', groupId: activeGroupId })}
          >
            <UserPlus size={14} />
            <span>Invite Friends</span>
          </button>
        )}
      </div>

      {selectedMember && (
        <div
          ref={popoverRef}
          className="panel chat-member-popover"
          role="dialog"
          aria-label={`${selectedMember.profile.display_name} profile`}
        >
          <div className="chat-member-popover-top">
            <Avatar
              name={selectedMember.profile.display_name}
              size="md"
              status={selectedMember.profile.status}
              avatarBlob={selectedMember.profile.avatar_blob}
            />
            <div className="chat-member-popover-identity">
              <div className="chat-member-name-row">
                <strong>{selectedMember.profile.display_name}</strong>
                {verifiedPeers[selectedMember.peer_id] && (
                  <ShieldCheck
                    size={13}
                    className="chat-verified-icon"
                    aria-label="Verified"
                  />
                )}
                {selectedMember.role !== 'Member' && (
                  <span className={`chat-role-badge is-${selectedMember.role.toLowerCase()}`}>
                    {selectedMember.role}
                  </span>
                )}
              </div>
              <span className="muted" style={{ fontSize: 12 }}>
                {selectedMember.profile.status_text ||
                  (selectedMember.profile.status === 'DoNotDisturb'
                    ? 'Do Not Disturb'
                    : selectedMember.profile.status)}
              </span>
            </div>
            <button
              type="button"
              className="icon-button"
              aria-label="Close member card"
              onClick={() => setSelectedPeerId(null)}
            >
              <X size={13} />
            </button>
          </div>

          {selectedMember.peer_id !== identity?.peer_id && (
            <div className="chat-member-popover-section">
              <div className="row-between" style={{ fontSize: 12 }}>
                <span className="row" style={{ gap: 5 }}>
                  <Volume2 size={13} className="muted" />
                  <span>User Volume</span>
                </span>
                <span className="tabular muted">
                  {memberVolumes[selectedMember.peer_id] ?? 100}%
                </span>
              </div>
              <input
                type="range"
                min={0}
                max={200}
                value={memberVolumes[selectedMember.peer_id] ?? 100}
                aria-label={`Volume for ${selectedMember.profile.display_name}`}
                onChange={(e) =>
                  setMemberVolume(selectedMember.peer_id, Number(e.target.value))
                }
              />
              <button
                type="button"
                className="button button-quiet chat-mini-btn chat-verify-btn"
                onClick={() => {
                  const peerId = selectedMember.peer_id;
                  setSelectedPeerId(null);
                  openSafetyNumber(peerId);
                }}
              >
                <ShieldCheck size={12} />
                <span>Verify Safety Number</span>
              </button>
            </div>
          )}

          {canModerate && selectedMember.peer_id !== identity?.peer_id && activeGroupId && (
            <div className="chat-member-popover-actions">
              <button
                type="button"
                className="button button-quiet chat-mini-btn"
                onClick={() => {
                  const idx = ROLE_ORDER.indexOf(selectedMember.role);
                  const next = ROLE_ORDER[(idx + 1) % ROLE_ORDER.length];
                  void setMemberRole(
                    activeGroupId,
                    selectedMember.peer_id,
                    next === 'Owner' ? 'Admin' : next,
                  );
                }}
              >
                <Shield size={12} />
                <span>Change Role</span>
              </button>
              <button
                type="button"
                className="button button-quiet button-danger-quiet chat-mini-btn"
                onClick={() => {
                  void kickMember(activeGroupId, selectedMember.peer_id, 'Removed by admin');
                  setSelectedPeerId(null);
                }}
              >
                <UserMinus size={12} />
                <span>Kick</span>
              </button>
            </div>
          )}
        </div>
      )}
    </aside>
  );
};
