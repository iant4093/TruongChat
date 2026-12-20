import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  CornerUpLeft,
  Pencil,
  Pin,
  Smile,
  Trash2,
} from 'lucide-react';
import type { ChatMessage } from '../../types/ipc';
import { useChatStore } from '../../store/useChatStore';
import { formatRelativeTime } from '../../lib/format';
import { Avatar } from './Avatar';
import { AttachmentCard } from './AttachmentCard';
import { EmotePicker } from './EmotePicker';
import { MessageContent } from './MessageContent';

const ESTIMATED_ROW_HEIGHT = 86;
const OVERSCAN_COUNT = 8;

export const MessageList: React.FC<{
  highlightedMessageId?: string | null;
}> = ({ highlightedMessageId }) => {
  const containerRef = useRef<HTMLDivElement>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(640);
  const [emoteForMessageId, setEmoteForMessageId] = useState<string | null>(null);
  const [editDraft, setEditDraft] = useState('');

  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const identity = useChatStore((s) => s.identity);
  const messagesByChannel = useChatStore((s) => s.messagesByChannel);
  const hasMoreByChannel = useChatStore((s) => s.hasMoreByChannel);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const emotesByGroup = useChatStore((s) => s.emotesByGroup);
  const blobTransfers = useChatStore((s) => s.blobTransfers);
  const editingMessageId = useChatStore((s) => s.editingMessageId);

  const setReplyToMessage = useChatStore((s) => s.setReplyToMessage);
  const setEditingMessageId = useChatStore((s) => s.setEditingMessageId);
  const editMessage = useChatStore((s) => s.editMessage);
  const deleteMessage = useChatStore((s) => s.deleteMessage);
  const toggleReaction = useChatStore((s) => s.toggleReaction);
  const togglePin = useChatStore((s) => s.togglePin);
  const loadOlderMessages = useChatStore((s) => s.loadOlderMessages);
  const downloadBlob = useChatStore((s) => s.downloadBlob);

  const messages = useMemo(
    () => (activeChannelId ? (messagesByChannel[activeChannelId] ?? []) : []),
    [activeChannelId, messagesByChannel],
  );
  const hasMore = activeChannelId ? (hasMoreByChannel[activeChannelId] ?? false) : false;
  const members = useMemo(
    () => (activeGroupId ? (membersByGroup[activeGroupId] ?? []) : []),
    [activeGroupId, membersByGroup],
  );
  const customEmotes = useMemo(
    () => (activeGroupId ? (emotesByGroup[activeGroupId] ?? []) : []),
    [activeGroupId, emotesByGroup],
  );

  const memberMap = useMemo(() => {
    const map = new Map<string, (typeof members)[number]>();
    for (const m of members) map.set(m.peer_id, m);
    return map;
  }, [members]);

  const messageMap = useMemo(() => {
    const map = new Map<string, ChatMessage>();
    for (const m of messages) map.set(m.id, m);
    return map;
  }, [messages]);

  // Windowing calculations (activates cleanly for long timelines, keeps small lists crisp)
  const useWindowing = messages.length > 60;
  const startIndex = useWindowing
    ? Math.max(0, Math.floor(scrollTop / ESTIMATED_ROW_HEIGHT) - OVERSCAN_COUNT)
    : 0;
  const visibleCount = useWindowing
    ? Math.ceil(viewportHeight / ESTIMATED_ROW_HEIGHT) + OVERSCAN_COUNT * 2
    : messages.length;
  const endIndex = useWindowing ? Math.min(messages.length, startIndex + visibleCount) : messages.length;
  const topSpacer = useWindowing ? startIndex * ESTIMATED_ROW_HEIGHT : 0;
  const bottomSpacer = useWindowing
    ? Math.max(0, (messages.length - endIndex) * ESTIMATED_ROW_HEIGHT)
    : 0;

  const visibleMessages = useWindowing ? messages.slice(startIndex, endIndex) : messages;

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    setViewportHeight(el.clientHeight || 640);
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(() => {
      setViewportHeight(el.clientHeight || 640);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
  }, [activeChannelId, messages.length]);

  const jumpToMessage = (id: string) => {
    const el = containerRef.current?.querySelector(`[data-message-id="${id}"]`);
    if (el instanceof HTMLElement) {
      el.scrollIntoView({ behavior: 'smooth', block: 'center' });
    }
  };

  useEffect(() => {
    if (highlightedMessageId) jumpToMessage(highlightedMessageId);
  }, [highlightedMessageId]);

  const startEdit = (msg: ChatMessage) => {
    setEditDraft(msg.content);
    setEditingMessageId(msg.id);
  };

  return (
    <div
      ref={containerRef}
      className="chat-message-list"
      role="log"
      aria-label="Message timeline"
      onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)}
    >
      {hasMore && (
        <div className="chat-load-older-wrap">
          <button
            type="button"
            className="button button-quiet"
            onClick={() => void loadOlderMessages()}
          >
            Load earlier messages
          </button>
        </div>
      )}

      {messages.length === 0 ? (
        <div className="chat-empty-timeline">
          <div className="empty-state-title">No messages yet</div>
          <div className="empty-state-description">
            Messages are encrypted end-to-end and synced peer-to-peer across your group mesh.
          </div>
        </div>
      ) : (
        <>
          {topSpacer > 0 && <div style={{ height: topSpacer }} aria-hidden="true" />}

          {visibleMessages.map((msg) => {
            const author = memberMap.get(msg.author_id);
            const authorName = author?.profile.display_name ?? msg.author_id.slice(0, 8);
            const replyTarget = msg.reply_to ? messageMap.get(msg.reply_to) : undefined;
            const replyAuthor = replyTarget
              ? memberMap.get(replyTarget.author_id)?.profile.display_name ??
                replyTarget.author_id.slice(0, 8)
              : null;
            const isOwn = msg.author_id === identity?.peer_id;
            const isEditing = editingMessageId === msg.id;

            return (
              <article
                key={msg.id}
                data-message-id={msg.id}
                className={[
                  'chat-message-row',
                  msg.pinned ? 'is-pinned' : '',
                  highlightedMessageId === msg.id ? 'is-highlighted' : '',
                ]
                  .filter(Boolean)
                  .join(' ')}
              >
                <div className="chat-message-avatar-col">
                  <Avatar name={authorName} size="md" status={author?.profile.status} />
                </div>

                <div className="chat-message-body-col">
                  {replyTarget && (
                    <button
                      type="button"
                      className="chat-reply-quote"
                      onClick={() => jumpToMessage(replyTarget.id)}
                    >
                      <CornerUpLeft size={11} />
                      <strong>{replyAuthor}</strong>
                      <span className="chat-reply-snippet">
                        {replyTarget.deleted ? 'Message deleted' : replyTarget.content}
                      </span>
                    </button>
                  )}

                  <div className="chat-message-meta">
                    <span className="chat-message-author">{authorName}</span>
                    {author && author.role !== 'Member' && (
                      <span className={`chat-role-badge is-${author.role.toLowerCase()}`}>
                        {author.role}
                      </span>
                    )}
                    <span className="chat-message-time muted">
                      {formatRelativeTime(msg.timestamp_ms)}
                    </span>
                    {msg.edited_at_ms && <span className="muted chat-edited-tag">(edited)</span>}
                    {msg.pinned && (
                      <span className="chat-pinned-tag">
                        <Pin size={10} /> Pinned
                      </span>
                    )}
                  </div>

                  {msg.deleted ? (
                    <div className="chat-message-deleted muted">Message deleted</div>
                  ) : isEditing ? (
                    <form
                      className="chat-inline-edit-form"
                      onSubmit={(e) => {
                        e.preventDefault();
                        if (editDraft.trim()) void editMessage(msg.id, editDraft.trim());
                      }}
                    >
                      <textarea
                        className="text-input chat-inline-edit-input"
                        rows={2}
                        spellCheck={true}
                        value={editDraft}
                        onChange={(e) => setEditDraft(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === 'Escape') {
                            e.preventDefault();
                            setEditingMessageId(null);
                          }
                        }}
                      />
                      <div className="row">
                        <button type="submit" className="button button-primary">
                          Save
                        </button>
                        <button
                          type="button"
                          className="button button-quiet"
                          onClick={() => setEditingMessageId(null)}
                        >
                          Cancel
                        </button>
                      </div>
                    </form>
                  ) : (
                    <>
                      {msg.content && (
                        <MessageContent
                          content={msg.content}
                          customEmotes={customEmotes}
                          linkPreview={msg.link_preview}
                        />
                      )}

                      {msg.attachments.length > 0 && (
                        <div className="chat-attachments-stack">
                          {msg.attachments.map((att) => (
                            <AttachmentCard
                              key={att.blob_hash}
                              attachment={att}
                              progress={blobTransfers[att.blob_hash]}
                              onDownload={(hash, name) => void downloadBlob(hash, name)}
                            />
                          ))}
                        </div>
                      )}

                      {msg.reactions.length > 0 && (
                        <div className="chat-reactions-row">
                          {msg.reactions.map((r) => {
                            const reacted = identity
                              ? r.reactors.includes(identity.peer_id)
                              : false;
                            return (
                              <button
                                key={`${r.emoji}-${r.emote_id ?? 'u'}`}
                                type="button"
                                className={`chat-reaction-pill${reacted ? ' is-reacted' : ''}`}
                                aria-pressed={reacted}
                                onClick={() =>
                                  void toggleReaction(msg.id, r.emoji, r.emote_id)
                                }
                              >
                                <span>{r.emoji}</span>
                                <span className="tabular">{r.reactors.length}</span>
                              </button>
                            );
                          })}
                        </div>
                      )}
                    </>
                  )}
                </div>

                {!msg.deleted && !isEditing && (
                  <div className="chat-message-actions" role="toolbar" aria-label="Message actions">
                    <button
                      type="button"
                      className="icon-button"
                      aria-label="Add reaction"
                      title="Add reaction"
                      onClick={() =>
                        setEmoteForMessageId((prev) => (prev === msg.id ? null : msg.id))
                      }
                    >
                      <Smile size={14} />
                    </button>
                    <button
                      type="button"
                      className="icon-button"
                      aria-label="Reply"
                      title="Reply"
                      onClick={() => setReplyToMessage(msg)}
                    >
                      <CornerUpLeft size={14} />
                    </button>
                    <button
                      type="button"
                      className="icon-button"
                      aria-label={msg.pinned ? 'Unpin message' : 'Pin message'}
                      title={msg.pinned ? 'Unpin' : 'Pin'}
                      onClick={() => void togglePin(msg.id, !msg.pinned)}
                    >
                      <Pin size={14} />
                    </button>
                    {isOwn && (
                      <>
                        <button
                          type="button"
                          className="icon-button"
                          aria-label="Edit message"
                          title="Edit"
                          onClick={() => startEdit(msg)}
                        >
                          <Pencil size={14} />
                        </button>
                        <button
                          type="button"
                          className="icon-button"
                          aria-label="Delete message"
                          title="Delete"
                          onClick={() => void deleteMessage(msg.id)}
                        >
                          <Trash2 size={14} />
                        </button>
                      </>
                    )}

                    {emoteForMessageId === msg.id && (
                      <div className="chat-message-emote-popover">
                        <EmotePicker
                          customEmotes={customEmotes}
                          onPick={(val, emoteId) => void toggleReaction(msg.id, val, emoteId)}
                          onClose={() => setEmoteForMessageId(null)}
                        />
                      </div>
                    )}
                  </div>
                )}
              </article>
            );
          })}

          {bottomSpacer > 0 && <div style={{ height: bottomSpacer }} aria-hidden="true" />}
        </>
      )}
    </div>
  );
};
