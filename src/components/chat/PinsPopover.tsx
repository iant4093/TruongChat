import React, { useEffect, useRef } from 'react';
import { Pin, X } from 'lucide-react';
import { useChatStore } from '../../store/useChatStore';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { formatRelativeTime } from '../../lib/format';
import { Avatar } from './Avatar';

export const PinsPopover: React.FC<{
  onClose: () => void;
  onJumpToMessage: (channelId: string, messageId: string) => void;
}> = ({ onClose, onJumpToMessage }) => {
  const ref = useRef<HTMLDivElement>(null);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const messagesByChannel = useChatStore((s) => s.messagesByChannel);
  const membersByGroup = useChatStore((s) => s.membersByGroup);

  useEffect(() => {
    const token = pushEscapeLayer();
    const onDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) {
        onClose();
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
    };
  }, [onClose]);

  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];
  const members = activeGroupId ? (membersByGroup[activeGroupId] ?? []) : [];
  const activeChannel = channels.find((c) => c.id === activeChannelId);
  const channelMessages = activeChannelId ? (messagesByChannel[activeChannelId] ?? []) : [];
  const pinnedMessages = channelMessages.filter((m) => m.pinned && !m.deleted);

  return (
    <div
      ref={ref}
      className="panel chat-pins-popover"
      role="dialog"
      aria-label="Pinned messages"
    >
      <div className="chat-pins-popover-header">
        <div className="row" style={{ gap: 6 }}>
          <Pin size={14} />
          <strong>
            Pinned Messages{activeChannel ? ` · #${activeChannel.name}` : ''}
          </strong>
        </div>
        <button
          type="button"
          className="icon-button"
          aria-label="Close pinned messages"
          onClick={onClose}
        >
          <X size={14} />
        </button>
      </div>

      <div className="chat-pins-popover-body">
        {pinnedMessages.length === 0 ? (
          <div className="chat-inspector-empty muted">
            No pinned messages here yet. Hover any message and click the pin icon to save it.
          </div>
        ) : (
          pinnedMessages.map((msg) => {
            const author = members.find((m) => m.peer_id === msg.author_id);
            const authorName = author?.profile.display_name ?? msg.author_id.slice(0, 8);
            return (
              <button
                key={msg.id}
                type="button"
                className="chat-pin-card"
                onClick={() => {
                  onJumpToMessage(msg.channel_id, msg.id);
                  onClose();
                }}
              >
                <div className="chat-pin-meta">
                  <Avatar name={authorName} size="xs" avatarBlob={author?.profile.avatar_blob} />
                  <strong>{authorName}</strong>
                  <span className="muted">{formatRelativeTime(msg.timestamp_ms)}</span>
                </div>
                <div className="chat-pin-content">{msg.content}</div>
              </button>
            );
          })
        )}
      </div>
    </div>
  );
};
