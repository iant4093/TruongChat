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
import { Dropdown } from '../Dropdown';
import { useChatStore } from '../../store/useChatStore';
import { toast } from '../../store/feedback';

const TTL_OPTIONS: ReadonlyArray<readonly [number, string]> = [
  [3600, '1 hour'],
  [86400, '24 hours'],
  [604800, '7 days'],
];

const CHANNEL_KIND_OPTIONS: ReadonlyArray<readonly [ChannelKind, string]> = [
  ['Text', 'Text Channel'],
  ['Voice', 'Voice Room'],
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
  const deleteChannel = useChatStore((s) => s.deleteChannel);
  const setMemberRole = useChatStore((s) => s.setMemberRole);
  const addCustomEmote = useChatStore((s) => s.addCustomEmote);

  const [groupTab, setGroupTab] = useState<'create' | 'join'>('create');
  const [groupName, setGroupName] = useState('');
  const [groupDesc, setGroupDesc] = useState('');
  const [ticketInput, setTicketInput] = useState('');
  const [formError, setFormError] = useState<string | null>(null);

  const [ttlSecs, setTtlSecs] = useState<number>(86400);
  const [generatedTicket, setGeneratedTicket] = useState<{
    ticket: string;
    expires_at_ms: number;
  } | null>(null);
  const [copied, setCopied] = useState(false);

  const [newChannelName, setNewChannelName] = useState('');
  const [newChannelKind, setNewChannelKind] = useState<ChannelKind>('Text');
  const [newEmoteName, setNewEmoteName] = useState('');

  const close = () => {
    setFormError(null);
    setGeneratedTicket(null);
    setCopied(false);
    openModal(null);
  };

  useEscapeToClose(activeModal !== null, close);

  useEffect(() => {
    if (activeModal?.kind === 'create-join-group') {
      setGroupTab(activeModal.tab);
      setFormError(null);
    }
    if (activeModal?.kind === 'invite-ticket') {
      setGeneratedTicket(null);
      setFormError(null);
      setCopied(false);
    }
  }, [activeModal]);

  if (!activeModal) return null;

  if (activeModal.kind === 'create-join-group') {
    const handleCreate = async (e: React.FormEvent) => {
      e.preventDefault();
      if (!groupName.trim()) {
        setFormError('Enter a group name.');
        return;
      }
      const res = await createGroup(groupName.trim(), groupDesc.trim() || null);
      if (!res.ok) {
        setFormError(res.error ?? 'Could not create group.');
        return;
      }
      setGroupName('');
      setGroupDesc('');
      toast.success('Created encrypted P2P group');
      close();
    };

    const handleJoin = async (e: React.FormEvent) => {
      e.preventDefault();
      const trimmed = ticketInput.trim();
      if (!trimmed.startsWith(INVITE_TICKET_PREFIX) || trimmed.length <= INVITE_TICKET_PREFIX.length + 6) {
        setFormError(`Ticket must start with ${INVITE_TICKET_PREFIX}`);
        return;
      }
      const res = await joinGroupByTicket(trimmed);
      if (!res.ok) {
        setFormError(res.error ?? 'Invalid invite ticket.');
        return;
      }
      setTicketInput('');
      toast.success('Joined group via invite ticket');
      close();
    };

    return (
      <div className="modal-backdrop" onClick={close}>
        <div
          className="panel chat-modal"
          role="dialog"
          aria-modal="true"
          aria-label="Create or join group"
          onClick={(e) => e.stopPropagation()}
        >
          <div className="chat-modal-header">
            <h3>{groupTab === 'create' ? 'Create Group' : 'Join via Invite Ticket'}</h3>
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
              Create Group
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
              Join Ticket
            </button>
          </div>

          {formError && (
            <div className="error-banner" role="alert">
              {formError}
            </div>
          )}

          {groupTab === 'create' ? (
            <form onSubmit={(e) => void handleCreate(e)} className="stack-md">
              <label className="settings-field">
                <span>Group Name</span>
                <input
                  type="text"
                  className="text-input"
                  placeholder="Late Night Crew"
                  value={groupName}
                  onChange={(e) => setGroupName(e.target.value)}
                  maxLength={64}
                  autoFocus
                />
              </label>
              <label className="settings-field">
                <span>Description (optional)</span>
                <input
                  type="text"
                  className="text-input"
                  placeholder="Up to 10 peers · E2E encrypted"
                  value={groupDesc}
                  onChange={(e) => setGroupDesc(e.target.value)}
                  maxLength={140}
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
              <label className="settings-field">
                <span>Invite Ticket</span>
                <input
                  type="text"
                  className="text-input mono"
                  placeholder={`${INVITE_TICKET_PREFIX}v1/...`}
                  value={ticketInput}
                  onChange={(e) => {
                    setTicketInput(e.target.value);
                    setFormError(null);
                  }}
                  aria-invalid={formError !== null}
                  autoFocus
                />
              </label>
              <div className="muted">
                Signed multi-peer tickets include bootstrap addresses and expire automatically.
              </div>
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

  if (activeModal.kind === 'invite-ticket') {
    const group = groups.find((g) => g.id === activeModal.groupId);
    const members = (membersByGroup[activeModal.groupId] ?? []).filter((m) => !m.revoked);
    const isFull = members.length >= MAX_GROUP_MEMBERS;

    const generate = async () => {
      setFormError(null);
      const res = await createInviteTicket(activeModal.groupId, ttlSecs);
      if ('error' in res) {
        setFormError(res.error);
        return;
      }
      setGeneratedTicket(res);
    };

    const copy = async () => {
      if (!generatedTicket) return;
      if (await copyText(generatedTicket.ticket)) {
        setCopied(true);
        toast.success('Invite ticket copied');
      }
    };

    return (
      <div className="modal-backdrop" onClick={close}>
        <div
          className="panel chat-modal"
          role="dialog"
          aria-modal="true"
          aria-label="Create invite ticket"
          onClick={(e) => e.stopPropagation()}
        >
          <div className="chat-modal-header">
            <h3>Invite to {group?.name ?? 'Group'}</h3>
            <button type="button" className="icon-button" aria-label="Close modal" onClick={close}>
              <X size={15} />
            </button>
          </div>

          {isFull && (
            <div className="warn-banner">
              Group has reached the {MAX_GROUP_MEMBERS}/{MAX_GROUP_MEMBERS} member cap. Remove a
              member before inviting someone new.
            </div>
          )}

          {formError && (
            <div className="error-banner" role="alert">
              {formError}
            </div>
          )}

          <div className="stack-md">
            <label className="settings-field">
              <span>Expiration</span>
              <Dropdown
                label="Invite expiration"
                value={ttlSecs}
                options={TTL_OPTIONS}
                onChange={setTtlSecs}
              />
            </label>

            {generatedTicket && (
              <div className="chat-ticket-box">
                <div className="mono selectable chat-ticket-text">{generatedTicket.ticket}</div>
                <div className="row-between">
                  <span className="muted">
                    Expires {formatDateTime(generatedTicket.expires_at_ms)}
                  </span>
                  <button type="button" className="button button-primary" onClick={() => void copy()}>
                    {copied ? <Check size={13} /> : <Copy size={13} />}
                    <span>{copied ? 'Copied' : 'Copy Ticket'}</span>
                  </button>
                </div>
              </div>
            )}

            <div className="confirm-actions">
              <button type="button" className="button" onClick={close}>
                Close
              </button>
              <button
                type="button"
                className="button button-primary"
                disabled={isFull}
                onClick={() => void generate()}
              >
                Generate Signed Ticket
              </button>
            </div>
          </div>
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
          <h3>{group?.name ?? 'Group'} Settings</h3>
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
                    onClick={() => void deleteChannel(activeModal.groupId, ch.id)}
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

            <div className="section-title">Custom Emotes</div>
            <form className="chat-inline-add-row" onSubmit={(e) => void handleAddEmote(e)}>
              <input
                type="text"
                className="text-input"
                placeholder="emote_name"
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
    </div>
  );
};
