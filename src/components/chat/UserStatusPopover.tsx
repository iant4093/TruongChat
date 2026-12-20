import React, { useEffect, useState } from 'react';
import { Check, X } from 'lucide-react';
import type { UserStatus } from '../../types/ipc';
import { useChatStore } from '../../store/useChatStore';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { toast } from '../../store/feedback';
import { Avatar } from './Avatar';

const STATUS_OPTIONS: ReadonlyArray<{
  value: UserStatus;
  label: string;
  dotClass: string;
}> = [
  { value: 'Online', label: 'Online', dotClass: 'is-online' },
  { value: 'Idle', label: 'Idle', dotClass: 'is-idle' },
  { value: 'DoNotDisturb', label: 'Do Not Disturb', dotClass: 'is-dnd' },
  { value: 'Offline', label: 'Invisible', dotClass: 'is-offline' },
];

export const UserStatusPopover: React.FC<{
  containerRef: React.RefObject<HTMLElement | null>;
  onClose: (restoreFocus?: boolean) => void;
}> = ({ containerRef, onClose }) => {
  const identity = useChatStore((s) => s.identity);
  const localAvatarUrl = useChatStore((s) => s.localAvatarUrl);
  const lockStatus = useChatStore((s) => s.lockStatus);
  const updateProfile = useChatStore((s) => s.updateProfile);

  const currentStatus: UserStatus = identity?.profile.status ?? 'Online';
  const savedStatusText = identity?.profile.status_text ?? '';
  const [customText, setCustomText] = useState(savedStatusText);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    setCustomText(savedStatusText);
  }, [savedStatusText]);

  useEffect(() => {
    if (lockStatus.locked) {
      onClose(false);
    }
  }, [lockStatus.locked, onClose]);

  useEffect(() => {
    const token = pushEscapeLayer();
    const onDown = (e: MouseEvent) => {
      if (containerRef.current && !containerRef.current.contains(e.target as Node)) {
        onClose(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        onClose(true);
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
    };
  }, [containerRef, onClose]);

  const handleSelectStatus = async (status: UserStatus) => {
    if (lockStatus.locked || status === currentStatus) return;
    setSaving(true);
    const res = await updateProfile({ status });
    setSaving(false);
    if (!res.ok) {
      toast.error(res.error ?? 'Could not update status');
    }
  };

  const handleSaveCustomStatus = async (e: React.FormEvent) => {
    e.preventDefault();
    if (lockStatus.locked) {
      onClose(false);
      return;
    }
    const trimmed = customText.trim();
    setSaving(true);
    const res = await updateProfile({ status_text: trimmed || null });
    setSaving(false);
    if (!res.ok) {
      toast.error(res.error ?? 'Could not update custom status');
      return;
    }
    onClose(true);
  };

  const handleClearCustomStatus = async () => {
    if (lockStatus.locked) return;
    setCustomText('');
    if (!savedStatusText) return;
    setSaving(true);
    const res = await updateProfile({ status_text: null });
    setSaving(false);
    if (!res.ok) {
      toast.error(res.error ?? 'Could not clear custom status');
    }
  };

  const myName = identity?.profile.display_name || 'You';
  const showClear = customText.length > 0 || savedStatusText.length > 0;

  return (
    <div
      className="panel chat-status-popover"
      role="dialog"
      aria-label="Quick status menu"
      onClick={(e) => e.stopPropagation()}
    >
      <div className="chat-status-popover-header">
        <Avatar
          name={myName}
          size="md"
          status={currentStatus}
          avatarBlob={identity?.profile.avatar_blob}
          avatarUrl={localAvatarUrl}
        />
        <div className="chat-status-popover-identity">
          <div className="chat-status-popover-name">{myName}</div>
          {savedStatusText && (
            <div className="chat-status-popover-sub muted">{savedStatusText}</div>
          )}
        </div>
      </div>

      <div className="chat-status-popover-divider" aria-hidden="true" />

      <div className="chat-status-popover-list" role="group" aria-label="Availability status">
        {STATUS_OPTIONS.map((opt) => {
          const active = opt.value === currentStatus;
          return (
            <button
              key={opt.value}
              type="button"
              className={`chat-status-option${active ? ' is-active' : ''}`}
              aria-pressed={active}
              disabled={saving}
              onClick={() => void handleSelectStatus(opt.value)}
            >
              <span className={`chat-status-option-dot ${opt.dotClass}`} aria-hidden="true" />
              <span className="chat-status-option-label">{opt.label}</span>
              {active && <Check size={13} className="chat-status-option-check" />}
            </button>
          );
        })}
      </div>

      <div className="chat-status-popover-divider" aria-hidden="true" />

      <form className="chat-status-custom-form" onSubmit={(e) => void handleSaveCustomStatus(e)}>
        <div className="chat-status-custom-row">
          <input
            type="text"
            className="text-input chat-status-custom-input"
            aria-label="Custom status"
            placeholder="Set a custom status…"
            maxLength={64}
            value={customText}
            onChange={(e) => setCustomText(e.target.value)}
          />
          {showClear && (
            <button
              type="button"
              className="icon-button chat-status-clear-btn"
              aria-label="Clear custom status"
              title="Clear custom status"
              disabled={saving}
              onClick={() => void handleClearCustomStatus()}
            >
              <X size={13} />
            </button>
          )}
        </div>
      </form>
    </div>
  );
};
