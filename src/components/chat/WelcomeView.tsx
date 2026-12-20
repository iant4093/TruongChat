import React, { useEffect, useRef, useState } from 'react';
import { AlertCircle, ArrowRight, Check, MessageSquarePlus, RefreshCw, UserPlus } from 'lucide-react';
import { INVITE_TICKET_PREFIX } from '../../types/ipc';
import { extractInviteTicket } from '../../lib/inviteUtils';
import { useChatStore } from '../../store/useChatStore';
import { toast } from '../../store/feedback';

export const WelcomeView: React.FC = () => {
  const identity = useChatStore((s) => s.identity);
  const daemonConnected = useChatStore((s) => s.daemonConnected);
  const bootstrapError = useChatStore((s) => s.bootstrapError);
  const retryingBootstrap = useChatStore((s) => s.retryingBootstrap);
  const retryBootstrap = useChatStore((s) => s.retryBootstrap);
  const updateProfile = useChatStore((s) => s.updateProfile);
  const createGroup = useChatStore((s) => s.createGroup);
  const joinGroupByTicket = useChatStore((s) => s.joinGroupByTicket);

  const currentName = identity?.profile.display_name ?? '';
  const [displayName, setDisplayName] = useState(currentName);
  const [nameSaved, setNameSaved] = useState(false);
  const [savingName, setSavingName] = useState(false);
  const [nameError, setNameError] = useState<string | null>(null);

  const [groupName, setGroupName] = useState('');
  const [creating, setCreating] = useState(false);
  const [createError, setCreateError] = useState<string | null>(null);

  const [inviteCode, setInviteCode] = useState('');
  const [joining, setJoining] = useState(false);
  const [joinError, setJoinError] = useState<string | null>(null);

  const creatingRef = useRef(false);
  const joiningRef = useRef(false);
  const savingNameRef = useRef(false);

  useEffect(() => {
    if (currentName && !displayName) {
      setDisplayName(currentName);
    }
  }, [currentName, displayName]);

  const showConnectionBanner = Boolean(bootstrapError) || !daemonConnected || !identity;
  const connectionMessage =
    bootstrapError ??
    (!daemonConnected
      ? 'TruongChat is still connecting to its background service. Wait a moment or click Retry.'
      : 'Your profile is still loading. Click Retry to refresh your account.');

  const handleSaveName = async () => {
    if (savingNameRef.current || savingName) return;
    const trimmed = displayName.trim();
    if (!trimmed || trimmed === currentName) return;
    savingNameRef.current = true;
    setNameError(null);
    setSavingName(true);
    try {
      const res = await updateProfile({ display_name: trimmed });
      if (!res.ok) {
        const msg = res.error ?? 'Could not save your name.';
        setNameError(msg);
        toast.error(msg);
        return;
      }
      setNameSaved(true);
      window.setTimeout(() => setNameSaved(false), 2000);
    } finally {
      savingNameRef.current = false;
      setSavingName(false);
    }
  };

  const handleCreateGroup = async (e: React.FormEvent) => {
    e.preventDefault();
    if (creatingRef.current || creating) return;
    const trimmed = groupName.trim();
    if (!trimmed) {
      setCreateError('Give your group a name to get started.');
      return;
    }
    creatingRef.current = true;
    setCreateError(null);
    setCreating(true);
    try {
      const res = await createGroup(trimmed, null);
      if (!res.ok) {
        setCreateError(res.error ?? 'Could not create group. Please try again.');
        return;
      }
      setGroupName('');
      toast.success(`Created ${trimmed}! Invite your friends anytime.`);
    } finally {
      creatingRef.current = false;
      setCreating(false);
    }
  };

  const handleJoinGroup = async (e: React.FormEvent) => {
    e.preventDefault();
    if (joiningRef.current || joining) return;
    const raw = inviteCode.trim();
    if (!raw) {
      setJoinError('Paste an invite code from your friend.');
      return;
    }
    const extracted = extractInviteTicket(raw);
    if (!extracted) {
      setJoinError(`That doesn't look like a valid invite code (it starts with ${INVITE_TICKET_PREFIX}).`);
      return;
    }
    if (extracted !== inviteCode) {
      setInviteCode(extracted);
    }
    joiningRef.current = true;
    setJoinError(null);
    setJoining(true);
    try {
      const res = await joinGroupByTicket(extracted);
      if (!res.ok) {
        setJoinError(res.error ?? 'That invite code may be expired or invalid.');
        return;
      }
      setInviteCode('');
      toast.success('Joined group!');
    } finally {
      joiningRef.current = false;
      setJoining(false);
    }
  };

  return (
    <main className="chat-welcome-screen" aria-label="Welcome to TruongChat">
      <div className="chat-welcome-card">
        <div className="chat-welcome-hero">
          <img
            src="/app-icon.png"
            alt="TruongChat"
            className="chat-welcome-icon"
            onError={(e) => {
              (e.currentTarget as HTMLImageElement).style.display = 'none';
            }}
          />
          <h1 className="chat-welcome-title">Welcome to TruongChat</h1>
          <p className="chat-welcome-subtitle">
            Private voice, chat, and 4K screen sharing directly with your friends — no servers needed.
          </p>
        </div>

        {/* Connection / Profile Retry Banner */}
        {showConnectionBanner && (
          <div className="chat-welcome-status-banner" role="alert">
            <div className="chat-welcome-status-copy">
              <AlertCircle size={16} aria-hidden="true" />
              <span>{connectionMessage}</span>
            </div>
            <button
              type="button"
              className="button"
              disabled={retryingBootstrap}
              onClick={() => void retryBootstrap()}
            >
              <RefreshCw size={14} className={retryingBootstrap ? 'spin' : undefined} aria-hidden="true" />
              <span>{retryingBootstrap ? 'Retrying…' : 'Retry'}</span>
            </button>
          </div>
        )}

        {/* Step 1: Display Name */}
        <section className="chat-welcome-step" aria-labelledby="welcome-step-name">
          <div className="chat-welcome-step-label">
            <span className="chat-welcome-step-num">1</span>
            <h2 id="welcome-step-name">Your Name</h2>
          </div>
          <form
            className="chat-welcome-name-row"
            onSubmit={(e) => {
              e.preventDefault();
              void handleSaveName();
            }}
          >
            <input
              type="text"
              className="text-input"
              aria-label="What should friends call you?"
              placeholder="What should friends call you?"
              value={displayName}
              maxLength={48}
              onChange={(e) => {
                setDisplayName(e.target.value);
                setNameSaved(false);
                setNameError(null);
              }}
              onBlur={() => void handleSaveName()}
            />
            <button
              type="submit"
              className={`button${nameSaved ? ' is-saved' : ''}`}
              disabled={savingName || !displayName.trim()}
            >
              {nameSaved ? (
                <>
                  <Check size={14} />
                  <span>Saved</span>
                </>
              ) : (
                <span>{savingName ? 'Saving…' : 'Save'}</span>
              )}
            </button>
          </form>
          {nameError && (
            <div className="error-banner" role="alert">
              {nameError}
            </div>
          )}
        </section>

        {/* Step 2: Create or Join */}
        <section className="chat-welcome-step" aria-labelledby="welcome-step-start">
          <div className="chat-welcome-step-label">
            <span className="chat-welcome-step-num">2</span>
            <h2 id="welcome-step-start">Jump Right In</h2>
          </div>

          <div className="chat-welcome-actions-grid">
            <form
              className="chat-welcome-action-card"
              onSubmit={(e) => void handleCreateGroup(e)}
            >
              <div className="chat-welcome-action-icon">
                <MessageSquarePlus size={20} />
              </div>
              <h3>Create a Group</h3>
              <p className="muted">
                Start a space for up to 10 friends with text chat and a voice room ready to go.
              </p>
              <input
                type="text"
                className="text-input"
                aria-label="Group name"
                placeholder="Game Night"
                value={groupName}
                maxLength={64}
                onChange={(e) => {
                  setGroupName(e.target.value);
                  setCreateError(null);
                }}
              />
              {createError && (
                <div className="error-banner" role="alert">
                  {createError}
                </div>
              )}
              <button
                type="submit"
                className="button button-primary chat-welcome-cta"
                disabled={creating}
              >
                <span>{creating ? 'Creating…' : 'Create Group'}</span>
                <ArrowRight size={14} />
              </button>
            </form>

            <form
              className="chat-welcome-action-card"
              onSubmit={(e) => void handleJoinGroup(e)}
            >
              <div className="chat-welcome-action-icon is-secondary">
                <UserPlus size={20} />
              </div>
              <h3>Join a Friend&apos;s Group</h3>
              <p className="muted">
                Already have an invite code? Paste it below to join right away.
              </p>
              <input
                type="text"
                className="text-input mono"
                aria-label="Invite code"
                placeholder={`${INVITE_TICKET_PREFIX}...`}
                value={inviteCode}
                onPaste={(e) => {
                  const pasted = e.clipboardData?.getData('text') ?? '';
                  const extracted = extractInviteTicket(pasted);
                  if (extracted) {
                    e.preventDefault();
                    setInviteCode(extracted);
                    setJoinError(null);
                  }
                }}
                onChange={(e) => {
                  setInviteCode(e.target.value);
                  setJoinError(null);
                }}
              />
              {joinError && (
                <div className="error-banner" role="alert">
                  {joinError}
                </div>
              )}
              <button
                type="submit"
                className="button chat-welcome-cta"
                disabled={joining}
              >
                <span>{joining ? 'Joining…' : 'Join Group'}</span>
                <ArrowRight size={14} />
              </button>
            </form>
          </div>
        </section>
      </div>
    </main>
  );
};
