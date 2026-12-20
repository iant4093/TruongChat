import React, { useEffect, useState } from 'react';
import { Check, Copy, Hash, Plus, Trash2, Volume2, X } from 'lucide-react';
import {
  INVITE_TICKET_PREFIX,
  MAX_GROUP_MEMBERS,
  type ChannelKind,
  type MemberRole,
} from '../../types/ipc';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { copyText } from '../../lib/clipboard';
import { formatDateTime } from '../../lib/format';
import { extractInviteTicket } from '../../lib/inviteUtils';
import { Dropdown } from '../Dropdown';
import { useChatStore } from '../../store/useChatStore';
import { toast } from '../../store/feedback';
import { ConfirmDialog } from './ConfirmDialog';

const TTL_OPTIONS: ReadonlyArray<readonly [number, string]> = [
  [3600, '1 hour'],
  [86400, '24 hours'],
  [604800, '7 days'],
];

const CHANNEL_KIND_OPTIONS: ReadonlyArray<readonly [ChannelKind, string]> = [
  ['Text', 'Text Channel'],
  ['Voice', 'Voice Channel'],
];

const ROLE_OPTIONS: ReadonlyArray<readonly [MemberRole, string]> = [
  ['Member', 'Member'],
  ['Moderator', 'Moderator'],
  ['Admin', 'Admin'],
];

function useEscapeToClose(active: boolean, onClose: () => void) {
  useEffect(() => {
    if (!active) return;
    const token = pushEscapeLayer();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
    };
  }, [active, onClose]);
}

export const GroupModals: React.FC = () => {
  const activeModal = useChatStore((s) => s.activeModal);
  const openModal = useChatStore((s) => s.openModal);
  const groups = useChatStore((s) => s.groups);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const emotesByGroup = useChatStore((s) => s.emotesByGroup);
  const identity = useChatStore((s) => s.identity);

  const createGroup = useChatStore((s) => s.createGroup);
  const joinGroupByTicket = useChatStore((s) => s.joinGroupByTicket);
  const createInviteTicket = useChatStore((s) => s.createInviteTicket);
  const createChannel = useChatStore((s) => s.createChannel);
  const selectChannel = useChatStore((s) => s.selectChannel);
  const deleteChannel = useChatStore((s) => s.deleteChannel);
  const setMemberRole = useChatStore((s) => s.setMemberRole);
  const addCustomEmote = useChatStore((s) => s.addCustomEmote);

  const [groupTab, setGroupTab] = useState<'create' | 'join'>('create');
  const [groupName, setGroupName] = useState('');
  const [ticketInput, setTicketInput] = useState('');
  const [formError, setFormError] = useState<string | null>(null);

  const [ttlSecs, setTtlSecs] = useState<number>(86400);
  const [generatingInvite, setGeneratingInvite] = useState(false);
  const [generatedTicket, setGeneratedTicket] = useState<{
    ticket: string;
    expires_at_ms: number;
  } | null>(null);
  const [copied, setCopied] = useState(false);

  const [newChannelName, setNewChannelName] = useState('');
  const [newChannelKind, setNewChannelKind] = useState<ChannelKind>('Text');
  const [newChannelTopic, setNewChannelTopic] = useState('');
  const [newEmoteName, setNewEmoteName] = useState('');
  const [pendingDeleteChannel, setPendingDeleteChannel] = useState<{
    groupId: string;
    channelId: string;
    name: string;
  } | null>(null);

  const close = () => {
    setFormError(null);
    setGeneratedTicket(null);
    setCopied(false);
    setNewChannelName('');
    setNewChannelTopic('');
    openModal(null);
  };

  useEscapeToClose(activeModal !== null, close);

  useEffect(() => {
    if (activeModal?.kind === 'create-join-group') {
      setGroupTab(activeModal.tab);
      setFormError(null);
    }
    if (activeModal?.kind === 'create-channel') {
      setNewChannelKind(activeModal.defaultKind);
      setNewChannelName('');
      setNewChannelTopic('');
      setFormError(null);
    }
    if (activeModal?.kind === 'invite-ticket') {
      setFormError(null);
      setCopied(false);
      setTtlSecs(86400);
    }
  }, [activeModal]);

  // Auto-generate an invite code immediately when the Invite modal opens or expiry changes.
  useEffect(() => {
    if (activeModal?.kind !== 'invite-ticket') return;
    const members = (membersByGroup[activeModal.groupId] ?? []).filter((m) => !m.revoked);
    if (members.length >= MAX_GROUP_MEMBERS) {
      setGeneratedTicket(null);
      return;
    }
    let cancelled = false;
    setGeneratingInvite(true);
    setFormError(null);
    setCopied(false);
    void createInviteTicket(activeModal.groupId, ttlSecs).then((res) => {
      if (cancelled) return;
      setGeneratingInvite(false);
      if ('error' in res) {
        setFormError(res.error);
        setGeneratedTicket(null);
        return;
      }
      setGeneratedTicket(res);
    });
    return () => {
      cancelled = true;
    };
  }, [activeModal, ttlSecs, createInviteTicket, membersByGroup]);

  if (!activeModal) return null;

  if (activeModal.kind === 'create-join-group') {
    const handleCreate = async (e: React.FormEvent) => {
      e.preventDefault();
      if (!groupName.trim()) {
        setFormError('Give your group a name.');
        return;
      }
      const res = await createGroup(groupName.trim(), null);
      if (!res.ok) {
        setFormError(res.error ?? 'Could not create group.');
        return;
      }
      setGroupName('');
      toast.success('Group created! Invite your friends anytime.');
      close();
    };

    const handleJoin = async (e: React.FormEvent) => {
      e.preventDefault();
      const extracted = extractInviteTicket(ticketInput);
      if (!extracted) {
        setFormError(`Invite codes start with ${INVITE_TICKET_PREFIX}`);
        return;
      }
      if (extracted !== ticketInput) {
        setTicketInput(extracted);
      }
      const res = await joinGroupByTicket(extracted);
      if (!res.ok) {
        setFormError(res.error ?? 'That invite code may be expired or invalid.');
        return;
      }
      setTicketInput('');
      toast.success('Joined group!');
      close();
    };

    return (
      <div className="modal-backdrop" onClick={close}>
        <div
          className="panel chat-modal"
          role="dialog"
          aria-modal="true"
          aria-label="Add a Group"
          onClick={(e) => e.stopPropagation()}
        >
          <div className="chat-modal-header">
            <h3>{groupTab === 'create' ? 'Create a Group' : 'Join a Group'}</h3>
            <button type="button" className="icon-button" aria-label="Close modal" onClick={close}>
              <X size={15} />
            </button>
          </div>

          <div className="segmented-control chat-modal-segment">
            <button
              type="button"
              className="button"
              aria-pressed={groupTab === 'create'}
              onClick={() => {
                setGroupTab('create');
                setFormError(null);
              }}
            >
              Create a Group
            </button>
            <button
              type="button"
              className="button"
              aria-pressed={groupTab === 'join'}
              onClick={() => {
                setGroupTab('join');
                setFormError(null);
              }}
            >
              Join a Group
            </button>
          </div>

          {formError && (
            <div className="error-banner" role="alert">
              {formError}
            </div>
          )}

          {groupTab === 'create' ? (
            <form onSubmit={(e) => void handleCreate(e)} className="stack-md">
              <p className="muted" style={{ margin: 0 }}>
                Starts with a <strong>#general</strong> text channel and a{' '}
                <strong>Lounge</strong> voice room for up to {MAX_GROUP_MEMBERS} friends.
              </p>
              <label className="settings-field">
                <span>Group Name</span>
                <input
                  type="text"
                  className="text-input"
                  placeholder="Game Night"
                  value={groupName}
                  onChange={(e) => {
                    setGroupName(e.target.value);
                    setFormError(null);
                  }}
                  maxLength={64}
                  autoFocus
                />
              </label>
              <div className="confirm-actions">
                <button type="button" className="button" onClick={close}>
                  Cancel
                </button>
                <button type="submit" className="button button-primary">
                  Create Group
                </button>
              </div>
            </form>
          ) : (
            <form onSubmit={(e) => void handleJoin(e)} className="stack-md">
              <p className="muted" style={{ margin: 0 }}>
                Paste the invite code a friend sent you to join their group.
              </p>
              <label className="settings-field">
                <span>Invite Code</span>
                <input
                  type="text"
                  className="text-input mono"
                  placeholder={`${INVITE_TICKET_PREFIX}...`}
                  value={ticketInput}
                  onPaste={(e) => {
                    const pasted = e.clipboardData?.getData('text') ?? '';
                    const extracted = extractInviteTicket(pasted);
                    if (extracted) {
                      e.preventDefault();
                      setTicketInput(extracted);
                      setFormError(null);
                    }
                  }}
                  onChange={(e) => {
                    setTicketInput(e.target.value);
                    setFormError(null);
                  }}
                  aria-invalid={formError !== null}
                  autoFocus
                />
              </label>
              <div className="confirm-actions">
                <button type="button" className="button" onClick={close}>
                  Cancel
                </button>
                <button type="submit" className="button button-primary">
                  Join Group
                </button>
              </div>
            </form>
          )}
        </div>
      </div>
    );
  }

  if (activeModal.kind === 'create-channel') {
    const handleCreateChannel = async (e: React.FormEvent) => {
      e.preventDefault();
      if (!newChannelName.trim()) {
        setFormError('Enter a channel name.');
        return;
      }
      const res = await createChannel(
        activeModal.groupId,
        newChannelName.trim(),
        newChannelKind,
        newChannelTopic.trim() || null,
      );
      if (!res.ok) {
        setFormError(res.error ?? 'Could not create channel.');
        return;
      }
      const created = useChatStore
        .getState()
        .channelsByGroup[activeModal.groupId]?.slice(-1)[0];
      if (created && created.kind === 'Text') {
        void selectChannel(created.id);
      }
      toast.success(`Created ${newChannelKind === 'Voice' ? 'voice' : 'text'} channel`);
      close();
    };

    return (
      <div className="modal-backdrop" onClick={close}>
        <div
          className="panel chat-modal"
          role="dialog"
          aria-modal="true"
          aria-label="Create Channel"
          onClick={(e) => e.stopPropagation()}
        >
          <div className="chat-modal-header">
            <h3>Create Channel</h3>
            <button type="button" className="icon-button" aria-label="Close modal" onClick={close}>
              <X size={15} />
            </button>
          </div>

          {formError && (
            <div className="error-banner" role="alert">
              {formError}
            </div>
          )}

          <form onSubmit={(e) => void handleCreateChannel(e)} className="stack-md">
            <label className="settings-field">
              <span>Channel Type</span>
              <Dropdown
                label="Channel type"
                value={newChannelKind}
                options={CHANNEL_KIND_OPTIONS}
                onChange={setNewChannelKind}
              />
            </label>
            <label className="settings-field">
              <span>Channel Name</span>
              <input
                type="text"
                className="text-input"
                placeholder={newChannelKind === 'Voice' ? 'Hangout' : 'clips'}
                value={newChannelName}
                onChange={(e) => {
                  setNewChannelName(e.target.value);
                  setFormError(null);
                }}
                maxLength={48}
                autoFocus
              />
            </label>
            <label className="settings-field">
              <span>Topic (optional)</span>
              <input
                type="text"
                className="text-input"
                placeholder="What's this channel for?"
                value={newChannelTopic}
                onChange={(e) => setNewChannelTopic(e.target.value)}
                maxLength={120}
              />
            </label>
            <div className="confirm-actions">
              <button type="button" className="button" onClick={close}>
                Cancel
              </button>
              <button type="submit" className="button button-primary">
                Create Channel
              </button>
            </div>
          </form>
        </div>
      </div>
    );
  }

  if (activeModal.kind === 'invite-ticket') {
    const group = groups.find((g) => g.id === activeModal.groupId);
    const members = (membersByGroup[activeModal.groupId] ?? []).filter((m) => !m.revoked);
    const isFull = members.length >= MAX_GROUP_MEMBERS;

    const copy = async () => {
      if (!generatedTicket) return;
      if (await copyText(generatedTicket.ticket)) {
        setCopied(true);
        toast.success('Invite code copied!');
        window.setTimeout(() => setCopied(false), 2000);
      }
    };

    return (
      <div className="modal-backdrop" onClick={close}>
        <div
          className="panel chat-modal"
          role="dialog"
          aria-modal="true"
          aria-label={`Invite friends to ${group?.name ?? 'Group'}`}
          onClick={(e) => e.stopPropagation()}
        >
          <div className="chat-modal-header">
            <h3>Invite friends to {group?.name ?? 'Group'}</h3>
            <button type="button" className="icon-button" aria-label="Close modal" onClick={close}>
              <X size={15} />
            </button>
          </div>

          <p className="muted chat-invite-subtitle">
            Share this invite code with friends (up to {MAX_GROUP_MEMBERS} people). They open
            TruongChat, click <strong>+</strong> on the left bar → <strong>Join a Group</strong>,
            and paste it.
          </p>

          {isFull && (
            <div className="warn-banner">
              This group is full ({MAX_GROUP_MEMBERS}/{MAX_GROUP_MEMBERS} people). Remove someone
              before inviting a new friend.
            </div>
          )}

          {formError && (
            <div className="error-banner" role="alert">
              {formError}
            </div>
          )}

          {!isFull && (
            <div className="stack-md">
              <div className="chat-invite-copy-row">
                <input
                  type="text"
                  readOnly
                  className="text-input mono chat-invite-code-input"
                  aria-label="Invite code"
                  value={
                    generatingInvite
                      ? 'Generating invite code…'
                      : (generatedTicket?.ticket ?? '')
                  }
                  onFocus={(e) => e.currentTarget.select()}
                />
                <button
                  type="button"
                  className={`button button-primary chat-invite-copy-btn${copied ? ' is-copied' : ''}`}
                  disabled={generatingInvite || !generatedTicket}
                  onClick={() => void copy()}
                >
                  {copied ? <Check size={14} /> : <Copy size={14} />}
                  <span>{copied ? 'Copied!' : 'Copy Invite'}</span>
                </button>
              </div>

              <div className="chat-invite-footer-row">
                <label className="chat-invite-expiry">
                  <span className="muted">Expires after</span>
                  <Dropdown
                    label="Invite expiration"
                    value={ttlSecs}
                    options={TTL_OPTIONS}
                    onChange={setTtlSecs}
                  />
                </label>
                {generatedTicket && (
                  <span className="muted" style={{ fontSize: 11 }}>
                    Valid until {formatDateTime(generatedTicket.expires_at_ms)}
                  </span>
                )}
              </div>
            </div>
          )}
        </div>
      </div>
    );
  }

  // Group settings modal
  const group = groups.find((g) => g.id === activeModal.groupId);
  const channels = channelsByGroup[activeModal.groupId] ?? [];
  const members = (membersByGroup[activeModal.groupId] ?? []).filter((m) => !m.revoked);
  const emotes = emotesByGroup[activeModal.groupId] ?? [];

  const handleAddChannel = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!newChannelName.trim()) return;
    const res = await createChannel(activeModal.groupId, newChannelName.trim(), newChannelKind, null);
    if (!res.ok) {
      setFormError(res.error ?? 'Could not create channel.');
      return;
    }
    setNewChannelName('');
    setFormError(null);
  };

  const handleAddEmote = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!newEmoteName.trim()) return;
    await addCustomEmote(activeModal.groupId, newEmoteName.trim());
    setNewEmoteName('');
  };

  return (
    <div className="modal-backdrop" onClick={close}>
      <div
        className="panel chat-modal chat-modal-wide"
        role="dialog"
        aria-modal="true"
        aria-label="Group settings"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="chat-modal-header">
          <div className="chat-modal-title-group">
            <h3>{group?.name ?? 'Group'} Settings</h3>
            {group?.description && (
              <p className="muted chat-modal-subtitle" title={group.description}>
                {group.description}
              </p>
            )}
          </div>
          <button type="button" className="icon-button" aria-label="Close modal" onClick={close}>
            <X size={15} />
          </button>
        </div>

        {formError && (
          <div className="error-banner" role="alert">
            {formError}
          </div>
        )}

        <div className="chat-group-settings-grid">
          <section className="stack">
            <div className="section-title">Channels</div>
            <form className="chat-inline-add-row" onSubmit={(e) => void handleAddChannel(e)}>
              <input
                type="text"
                className="text-input"
                placeholder="new-channel"
                value={newChannelName}
                onChange={(e) => setNewChannelName(e.target.value)}
              />
              <Dropdown
                label="Channel type"
                value={newChannelKind}
                options={CHANNEL_KIND_OPTIONS}
                onChange={setNewChannelKind}
              />
              <button type="submit" className="button button-primary" aria-label="Add channel">
                <Plus size={14} />
              </button>
            </form>

            <div className="card">
              {channels.map((ch) => (
                <div key={ch.id} className="folder-row">
                  <div className="row">
                    {ch.kind === 'Voice' ? <Volume2 size={13} /> : <Hash size={13} />}
                    <span>{ch.name}</span>
                  </div>
                  <button
                    type="button"
                    className="icon-button button-danger-quiet"
                    aria-label={`Delete ${ch.name}`}
                    onClick={(e) => {
                      if (e.shiftKey) {
                        void deleteChannel(activeModal.groupId, ch.id).then(() => {
                          toast.success(`Deleted ${ch.name}`);
                        });
                        return;
                      }
                      setPendingDeleteChannel({
                        groupId: activeModal.groupId,
                        channelId: ch.id,
                        name: ch.name,
                      });
                    }}
                  >
                    <Trash2 size={13} />
                  </button>
                </div>
              ))}
            </div>
          </section>

          <section className="stack">
            <div className="section-title">
              Roles ({members.length}/{MAX_GROUP_MEMBERS})
            </div>
            <div className="card">
              {members.map((m) => (
                <div key={m.peer_id} className="folder-row">
                  <span className="chat-member-name">{m.profile.display_name}</span>
                  {m.role === 'Owner' || m.peer_id === identity?.peer_id ? (
                    <span className="badge">{m.role}</span>
                  ) : (
                    <Dropdown
                      label={`Role for ${m.profile.display_name}`}
                      value={m.role}
                      options={ROLE_OPTIONS}
                      onChange={(role) => void setMemberRole(activeModal.groupId, m.peer_id, role)}
                    />
                  )}
                </div>
              ))}
            </div>

            <div className="section-title">Custom Emoji</div>
            <form className="chat-inline-add-row" onSubmit={(e) => void handleAddEmote(e)}>
              <input
                type="text"
                className="text-input"
                placeholder="emoji_name"
                value={newEmoteName}
                onChange={(e) => setNewEmoteName(e.target.value)}
              />
              <button type="submit" className="button button-primary">
                Add
              </button>
            </form>
            <div className="row-wrap">
              {emotes.map((em) => (
                <span key={em.id} className="badge">
                  :{em.name}:
                </span>
              ))}
            </div>
          </section>
        </div>
      </div>

      <ConfirmDialog
        open={pendingDeleteChannel !== null}
        title="Delete Channel"
        description={
          pendingDeleteChannel
            ? `Are you sure you want to delete #${pendingDeleteChannel.name}? This cannot be undone.`
            : ''
        }
        hint="Tip: Hold Shift while clicking Delete to skip this confirmation."
        confirmLabel="Delete Channel"
        onCancel={() => setPendingDeleteChannel(null)}
        onConfirm={() => {
          const target = pendingDeleteChannel;
          setPendingDeleteChannel(null);
          if (!target) return;
          void deleteChannel(target.groupId, target.channelId).then(() => {
            toast.success(`Deleted ${target.name}`);
          });
        }}
      />
    </div>
  );
};
