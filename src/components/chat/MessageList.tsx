import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowDown,
  CheckCheck,
  Copy,
  CornerUpLeft,
  Hash,
  Pencil,
  Pin,
  SmilePlus,
  Trash2,
  UserPlus,
  Volume2,
} from 'lucide-react';
import type { AttachmentMeta, ChatMessage, CustomEmote, MemberRecord } from '../../types/ipc';
import { useChatStore } from '../../store/useChatStore';
import { copyText } from '../../lib/clipboard';
import { formatRelativeTime } from '../../lib/format';
import { toast } from '../../store/feedback';
import { Avatar } from './Avatar';
import { AttachmentCard } from './AttachmentCard';
import { ChatContextMenu, type ChatContextMenuEntry } from './ChatContextMenu';
import { ConfirmDialog } from './ConfirmDialog';
import { EmotePicker } from './EmotePicker';
import { ImageLightbox } from './ImageLightbox';
import { MessageContent } from './MessageContent';

const ESTIMATED_ROW_HEIGHT = 86;
const OVERSCAN_COUNT = 6;
const VIRTUALIZE_THRESHOLD = 40;
const TOP_LOAD_THRESHOLD_PX = 160;
const BOTTOM_STICK_THRESHOLD_PX = 120;
const JUMP_TO_PRESENT_THRESHOLD_PX = 180;
const GROUP_WINDOW_MS = 5 * 60_000;
const DEFAULT_VIEWPORT_HEIGHT = 640;
const QUICK_REACT_EMOJIS = ['👍', '❤️', '😂'] as const;

const EMPTY_MESSAGES: ChatMessage[] = [];
const EMPTY_MEMBERS: MemberRecord[] = [];
const EMPTY_EMOTES: CustomEmote[] = [];

function localDayKey(timestampMs: number): string {
  const d = new Date(timestampMs);
  return `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
}

function formatDateDivider(timestampMs: number, nowMs = Date.now()): string {
  const msgDate = new Date(timestampMs);
  const nowDate = new Date(nowMs);
  const todayKey = `${nowDate.getFullYear()}-${nowDate.getMonth()}-${nowDate.getDate()}`;
  const yestDate = new Date(nowDate.getFullYear(), nowDate.getMonth(), nowDate.getDate() - 1);
  const yestKey = `${yestDate.getFullYear()}-${yestDate.getMonth()}-${yestDate.getDate()}`;
  const msgKey = `${msgDate.getFullYear()}-${msgDate.getMonth()}-${msgDate.getDate()}`;
  if (msgKey === todayKey) return 'Today';
  if (msgKey === yestKey) return 'Yesterday';
  return msgDate.toLocaleDateString(undefined, {
    month: 'long',
    day: 'numeric',
    year: 'numeric',
  });
}

function formatShortTime(timestampMs: number): string {
  return new Date(timestampMs).toLocaleTimeString(undefined, {
    hour: 'numeric',
    minute: '2-digit',
  });
}

function formatFullTimestamp(timestampMs: number): string {
  if (!Number.isFinite(timestampMs) || timestampMs <= 0) return '';
  return new Date(timestampMs).toLocaleString(undefined, {
    weekday: 'long',
    month: 'long',
    day: 'numeric',
    year: 'numeric',
    hour: 'numeric',
    minute: '2-digit',
    second: '2-digit',
  });
}

function findFirstVisibleIndex(offsets: Float64Array, count: number, scrollTop: number): number {
  let lo = 0;
  let hi = count;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (offsets[mid + 1] <= scrollTop) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return lo;
}

function findLastVisibleIndex(offsets: Float64Array, count: number, bottomY: number): number {
  let lo = 0;
  let hi = count;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (offsets[mid] < bottomY) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return lo;
}

const AttachmentCardSlot: React.FC<{
  attachment: AttachmentMeta;
  onDownload: (blobHash: string, filename: string) => void;
  onOpenImage: (src: string, filename: string, blobHash: string) => void;
}> = React.memo(({ attachment, onDownload, onOpenImage }) => {
  const progress = useChatStore((s) => s.blobTransfers[attachment.blob_hash]);
  const previewUrl = useChatStore((s) => s.attachmentPreviewUrls[attachment.blob_hash]);
  return (
    <AttachmentCard
      attachment={attachment}
      progress={progress}
      previewUrl={previewUrl}
      onOpenImage={onOpenImage}
      onDownload={onDownload}
    />
  );
});
AttachmentCardSlot.displayName = 'AttachmentCardSlot';

function formatReactionTooltip(emoji: string, reactorNames: readonly string[]): string {
  if (reactorNames.length === 0) return emoji;
  if (reactorNames.length === 1) return `${reactorNames[0]} reacted with ${emoji}`;
  if (reactorNames.length <= 3) return `${reactorNames.join(', ')} reacted with ${emoji}`;
  const remaining = reactorNames.length - 3;
  return `${reactorNames.slice(0, 3).join(', ')} and ${remaining} ${remaining === 1 ? 'other' : 'others'} reacted with ${emoji}`;
}

interface MessageRowProps {
  msg: ChatMessage;
  author: MemberRecord | undefined;
  memberMap: ReadonlyMap<string, MemberRecord>;
  localPeerId: string | null;
  replyTarget: ChatMessage | undefined;
  replyAuthorName: string | null;
  customEmotes: CustomEmote[];
  mentionNames: readonly string[];
  isOwn: boolean;
  isGrouped: boolean;
  dateDividerLabel: string | null;
  showNewDivider: boolean;
  isHighlighted: boolean;
  isEditing: boolean;
  editDraft: string;
  emoteOpen: boolean;
  onMeasureHeight: (messageId: string, height: number) => void;
  onJumpToMessage: (messageId: string) => void;
  onToggleEmoteMenu: (messageId: string) => void;
  onCloseEmoteMenu: () => void;
  onReply: (msg: ChatMessage) => void;
  onStartEdit: (msg: ChatMessage) => void;
  onEditDraftChange: (value: string) => void;
  onSubmitEdit: (messageId: string) => void;
  onCancelEdit: () => void;
  onDelete: (messageId: string, shiftKey: boolean) => void;
  onTogglePin: (messageId: string, pinned: boolean) => void;
  onToggleReaction: (messageId: string, emoji: string, emoteId?: string | null) => void;
  onDownloadBlob: (blobHash: string, filename: string) => void;
  onOpenImage: (src: string, filename: string, blobHash: string) => void;
  onContextMenu: (e: React.MouseEvent, msg: ChatMessage, isOwn: boolean) => void;
}

const MessageRow: React.FC<MessageRowProps> = React.memo(
  ({
    msg,
    author,
    memberMap,
    localPeerId,
    replyTarget,
    replyAuthorName,
    customEmotes,
    mentionNames,
    isOwn,
    isGrouped,
    dateDividerLabel,
    showNewDivider,
    isHighlighted,
    isEditing,
    editDraft,
    emoteOpen,
    onMeasureHeight,
    onJumpToMessage,
    onToggleEmoteMenu,
    onCloseEmoteMenu,
    onReply,
    onStartEdit,
    onEditDraftChange,
    onSubmitEdit,
    onCancelEdit,
    onDelete,
    onTogglePin,
    onToggleReaction,
    onDownloadBlob,
    onOpenImage,
    onContextMenu,
  }) => {
    const rowRef = useRef<HTMLDivElement | null>(null);
    const authorName = author?.profile.display_name ?? msg.author_id.slice(0, 8);
    const shortTime = formatShortTime(msg.timestamp_ms);
    const fullTimestamp = formatFullTimestamp(msg.timestamp_ms);

    useLayoutEffect(() => {
      const el = rowRef.current;
      if (!el) return;
      const height = el.getBoundingClientRect().height;
      if (height > 0) {
        onMeasureHeight(msg.id, height);
      }
    });

    return (
      <div ref={rowRef} className="chat-message-item">
        {dateDividerLabel && (
          <div className="chat-date-divider" role="separator" aria-label={dateDividerLabel}>
            <span>{dateDividerLabel}</span>
          </div>
        )}

        {showNewDivider && (
          <div className="chat-new-divider" role="separator" aria-label="New messages">
            <span>NEW</span>
          </div>
        )}

        <article
          data-message-id={msg.id}
          data-grouped={isGrouped ? 'true' : 'false'}
          className={[
            'chat-message-row',
            isGrouped ? 'is-grouped' : '',
            msg.pinned ? 'is-pinned' : '',
            isHighlighted ? 'is-highlighted' : '',
          ]
            .filter(Boolean)
            .join(' ')}
          onContextMenu={(e) => {
            if (msg.deleted) return;
            onContextMenu(e, msg, isOwn);
          }}
        >
          <div className="chat-message-avatar-col">
            {isGrouped ? (
              <span className="chat-message-gutter-time muted" title={fullTimestamp}>
                {shortTime}
              </span>
            ) : (
              <Avatar name={authorName} size="md" status={author?.profile.status} />
            )}
          </div>

          <div className="chat-message-body-col">
            {!isGrouped && replyTarget && (
              <button
                type="button"
                className="chat-reply-quote"
                onClick={() => onJumpToMessage(replyTarget.id)}
              >
                <CornerUpLeft size={11} />
                <strong>{replyAuthorName}</strong>
                <span className="chat-reply-snippet">
                  {replyTarget.deleted ? 'Message deleted' : replyTarget.content}
                </span>
              </button>
            )}

            {!isGrouped && (
              <div className="chat-message-meta">
                <span className="chat-message-author">{authorName}</span>
                {author && author.role !== 'Member' && (
                  <span className={`chat-role-badge is-${author.role.toLowerCase()}`}>
                    {author.role}
                  </span>
                )}
                <span className="chat-message-time muted" title={fullTimestamp}>
                  {formatRelativeTime(msg.timestamp_ms)}
                </span>
                {msg.edited_at_ms && <span className="muted chat-edited-tag">(edited)</span>}
                {msg.pinned && (
                  <span className="chat-pinned-tag">
                    <Pin size={10} /> Pinned
                  </span>
                )}
              </div>
            )}

            {msg.deleted ? (
              <div className="chat-message-deleted muted">Message deleted</div>
            ) : isEditing ? (
              <form
                className="chat-inline-edit-form"
                onSubmit={(e) => {
                  e.preventDefault();
                  onSubmitEdit(msg.id);
                }}
              >
                <textarea
                  className="text-input chat-inline-edit-input"
                  aria-label="Edit message"
                  rows={2}
                  spellCheck={true}
                  value={editDraft}
                  onChange={(e) => onEditDraftChange(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Escape') {
                      e.preventDefault();
                      e.stopPropagation();
                      onCancelEdit();
                    } else if (e.key === 'Enter' && !e.shiftKey) {
                      e.preventDefault();
                      onSubmitEdit(msg.id);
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
                    onClick={onCancelEdit}
                  >
                    Cancel
                  </button>
                </div>
              </form>
            ) : (
              <>
                {msg.content && (
                  <div className="chat-message-content-line">
                    <MessageContent
                      content={msg.content}
                      customEmotes={customEmotes}
                      linkPreview={msg.link_preview}
                      mentionNames={mentionNames}
                    />
                    {isGrouped && msg.edited_at_ms && (
                      <span className="muted chat-edited-tag">(edited)</span>
                    )}
                    {isGrouped && msg.pinned && (
                      <span className="chat-pinned-tag">
                        <Pin size={10} /> Pinned
                      </span>
                    )}
                  </div>
                )}

                {msg.attachments.length > 0 && (
                  <div className="chat-attachments-stack">
                    {msg.attachments.map((att) => (
                      <AttachmentCardSlot
                        key={att.blob_hash}
                        attachment={att}
                        onDownload={onDownloadBlob}
                        onOpenImage={onOpenImage}
                      />
                    ))}
                  </div>
                )}

                {msg.reactions.length > 0 && (
                  <div className="chat-reactions-row">
                    {msg.reactions.map((r) => {
                      const reactorNames = r.reactors.map(
                        (pid) => memberMap.get(pid)?.profile.display_name ?? pid.slice(0, 8),
                      );
                      return (
                        <ReactionPill
                          key={`${r.emoji}-${r.emote_id ?? 'u'}`}
                          messageId={msg.id}
                          emoji={r.emoji}
                          emoteId={r.emote_id}
                          reactors={r.reactors}
                          reactorNames={reactorNames}
                          localPeerId={localPeerId}
                          onToggle={onToggleReaction}
                        />
                      );
                    })}
                  </div>
                )}
              </>
            )}
          </div>

          {!msg.deleted && !isEditing && (
            <div className="chat-message-actions" role="toolbar" aria-label="Message actions">
              {QUICK_REACT_EMOJIS.map((emoji) => (
                <button
                  key={emoji}
                  type="button"
                  className="icon-button chat-quick-react-btn"
                  aria-label={`Quick react ${emoji}`}
                  title={`React ${emoji}`}
                  onClick={() => onToggleReaction(msg.id, emoji, null)}
                >
                  {emoji}
                </button>
              ))}
              <span className="chat-actions-divider" aria-hidden="true" />
              <button
                type="button"
                className="icon-button"
                aria-label="Add reaction"
                title="Add reaction"
                onClick={() => onToggleEmoteMenu(msg.id)}
              >
                <SmilePlus size={14} />
              </button>
              <button
                type="button"
                className="icon-button"
                aria-label="Reply"
                title="Reply"
                onClick={() => onReply(msg)}
              >
                <CornerUpLeft size={14} />
              </button>
              <button
                type="button"
                className="icon-button"
                aria-label={msg.pinned ? 'Unpin message' : 'Pin message'}
                title={msg.pinned ? 'Unpin' : 'Pin'}
                onClick={() => onTogglePin(msg.id, !msg.pinned)}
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
                    onClick={() => onStartEdit(msg)}
                  >
                    <Pencil size={14} />
                  </button>
                  <button
                    type="button"
                    className="icon-button"
                    aria-label="Delete message"
                    title="Delete (Shift+Click to skip confirmation)"
                    onClick={(e) => onDelete(msg.id, e.shiftKey)}
                  >
                    <Trash2 size={14} />
                  </button>
                </>
              )}

              {emoteOpen && (
                <div className="chat-message-emote-popover">
                  <EmotePicker
                    customEmotes={customEmotes}
                    onPick={(val, emoteId) => onToggleReaction(msg.id, val, emoteId)}
                    onClose={onCloseEmoteMenu}
                  />
                </div>
              )}
            </div>
          )}
        </article>
      </div>
    );
  },
);
MessageRow.displayName = 'MessageRow';

const ReactionPill: React.FC<{
  messageId: string;
  emoji: string;
  emoteId: string | null;
  reactors: string[];
  reactorNames: string[];
  localPeerId: string | null;
  onToggle: (messageId: string, emoji: string, emoteId?: string | null) => void;
}> = React.memo(({ messageId, emoji, emoteId, reactors, reactorNames, localPeerId, onToggle }) => {
  const reacted = localPeerId ? reactors.includes(localPeerId) : false;
  const tooltip = formatReactionTooltip(emoji, reactorNames);
  return (
    <button
      type="button"
      className={`chat-reaction-pill${reacted ? ' is-reacted' : ''}`}
      aria-pressed={reacted}
      aria-label={tooltip}
      title={tooltip}
      onClick={() => onToggle(messageId, emoji, emoteId)}
    >
      <span>{emoji}</span>
      <span className="tabular">{reactors.length}</span>
    </button>
  );
});
ReactionPill.displayName = 'ReactionPill';

export const MessageList: React.FC<{
  highlightedMessageId?: string | null;
}> = ({ highlightedMessageId }) => {
  const containerRef = useRef<HTMLDivElement>(null);
  const measuredHeightsRef = useRef<Map<string, number>>(new Map());
  const measureRafRef = useRef<number | null>(null);
  const wasNearBottomRef = useRef(true);
  const prevChannelIdRef = useRef<string | null>(null);
  const prevFirstMsgIdRef = useRef<string | null>(null);
  const prevLastMsgIdRef = useRef<string | null>(null);
  const prevMsgCountRef = useRef(0);
  const prevScrollHeightRef = useRef(0);

  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(DEFAULT_VIEWPORT_HEIGHT);
  const [measureVersion, setMeasureVersion] = useState(0);
  const [showJumpToPresent, setShowJumpToPresent] = useState(false);
  const [emoteForMessageId, setEmoteForMessageId] = useState<string | null>(null);
  const [editDraft, setEditDraft] = useState('');
  const [contextMenu, setContextMenu] = useState<{
    x: number;
    y: number;
    msg: ChatMessage;
    isOwn: boolean;
  } | null>(null);
  const [lightboxImage, setLightboxImage] = useState<{
    src: string;
    filename: string;
    blobHash: string;
  } | null>(null);
  const [pendingDeleteMessageId, setPendingDeleteMessageId] = useState<string | null>(null);
  const editDraftRef = useRef('');
  editDraftRef.current = editDraft;

  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const localPeerId = useChatStore((s) => s.identity?.peer_id ?? null);
  const messageDisplay = useChatStore((s) => s.messageDisplay);
  const lastReadMessageId = useChatStore((s) =>
    s.activeChannelId ? (s.lastReadMessageIdByChannel[s.activeChannelId] ?? null) : null,
  );
  const unreadCount = useChatStore((s) =>
    s.activeChannelId ? (s.unreadByChannel[s.activeChannelId] ?? 0) : 0,
  );
  const messages = useChatStore((s) =>
    s.activeChannelId ? (s.messagesByChannel[s.activeChannelId] ?? EMPTY_MESSAGES) : EMPTY_MESSAGES,
  );
  const hasMore = useChatStore((s) =>
    s.activeChannelId ? (s.hasMoreByChannel[s.activeChannelId] ?? false) : false,
  );
  const loadingOlder = useChatStore((s) =>
    s.activeChannelId ? (s.loadingOlderByChannel[s.activeChannelId] ?? false) : false,
  );
  const members = useChatStore((s) =>
    s.activeGroupId ? (s.membersByGroup[s.activeGroupId] ?? EMPTY_MEMBERS) : EMPTY_MEMBERS,
  );
  const customEmotes = useChatStore((s) =>
    s.activeGroupId ? (s.emotesByGroup[s.activeGroupId] ?? EMPTY_EMOTES) : EMPTY_EMOTES,
  );
  const editingMessageId = useChatStore((s) => s.editingMessageId);

  const setReplyToMessage = useChatStore((s) => s.setReplyToMessage);
  const setEditingMessageId = useChatStore((s) => s.setEditingMessageId);
  const editMessage = useChatStore((s) => s.editMessage);
  const deleteMessage = useChatStore((s) => s.deleteMessage);
  const toggleReaction = useChatStore((s) => s.toggleReaction);
  const togglePin = useChatStore((s) => s.togglePin);
  const loadOlderMessages = useChatStore((s) => s.loadOlderMessages);
  const downloadBlob = useChatStore((s) => s.downloadBlob);
  const openModal = useChatStore((s) => s.openModal);
  const joinVoice = useChatStore((s) => s.joinVoice);
  const markChannelRead = useChatStore((s) => s.markChannelRead);

  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];
  const activeChannel = channels.find((c) => c.id === activeChannelId);
  const firstVoiceChannel = channels.find((c) => c.kind === 'Voice');
  const activeMembersCount = members.filter((m) => !m.revoked).length;
  const showStarterActions = messages.length <= 2 || activeMembersCount <= 1;

  const memberMap = useMemo(() => {
    const map = new Map<string, MemberRecord>();
    for (const m of members) map.set(m.peer_id, m);
    return map;
  }, [members]);

  const mentionNames = useMemo(
    () => members.filter((m) => !m.revoked).map((m) => m.profile.display_name).filter(Boolean),
    [members],
  );

  const messageIndexAndMap = useMemo(() => {
    const map = new Map<string, ChatMessage>();
    const index = new Map<string, number>();
    for (let i = 0; i < messages.length; i += 1) {
      const m = messages[i];
      map.set(m.id, m);
      index.set(m.id, i);
    }
    return { map, index };
  }, [messages]);

  const messageMap = messageIndexAndMap.map;
  const messageIndex = messageIndexAndMap.index;

  // Sync inline edit draft when editing starts externally (e.g. Up Arrow in composer).
  useEffect(() => {
    if (!editingMessageId) return;
    const target = messageMap.get(editingMessageId);
    if (target) {
      setEditDraft(target.content);
    }
  }, [editingMessageId, messageMap]);

  // Reset measured heights cache when switching channels or Cozy/Compact density.
  useEffect(() => {
    measuredHeightsRef.current.clear();
    setMeasureVersion((v) => v + 1);
  }, [activeChannelId, messageDisplay]);

  useEffect(() => {
    setEmoteForMessageId(null);
    setContextMenu(null);
    setShowJumpToPresent(false);
  }, [activeChannelId]);

  useEffect(
    () => () => {
      if (measureRafRef.current !== null && typeof cancelAnimationFrame === 'function') {
        cancelAnimationFrame(measureRafRef.current);
      }
    },
    [],
  );

  // Build cumulative offset prefix array using measured heights with estimated fallback.
  const offsets = useMemo(() => {
    void measureVersion;
    const arr = new Float64Array(messages.length + 1);
    const heights = measuredHeightsRef.current;
    let total = 0;
    for (let i = 0; i < messages.length; i += 1) {
      arr[i] = total;
      const h = heights.get(messages[i].id);
      total += h !== undefined && h > 0 ? h : ESTIMATED_ROW_HEIGHT;
    }
    arr[messages.length] = total;
    return arr;
  }, [messages, measureVersion]);

  const useWindowing = messages.length > VIRTUALIZE_THRESHOLD;
  const { startIndex, endIndex, topSpacer, bottomSpacer } = useMemo(() => {
    if (!useWindowing) {
      return {
        startIndex: 0,
        endIndex: messages.length,
        topSpacer: 0,
        bottomSpacer: 0,
      };
    }
    const rawStart = findFirstVisibleIndex(offsets, messages.length, scrollTop);
    const rawEnd = findLastVisibleIndex(offsets, messages.length, scrollTop + viewportHeight);
    const start = Math.max(0, rawStart - OVERSCAN_COUNT);
    const end = Math.min(messages.length, Math.max(rawEnd, rawStart + 1) + OVERSCAN_COUNT);
    const totalHeight = offsets[messages.length];
    return {
      startIndex: start,
      endIndex: end,
      topSpacer: offsets[start],
      bottomSpacer: Math.max(0, totalHeight - offsets[end]),
    };
  }, [useWindowing, offsets, messages.length, scrollTop, viewportHeight]);

  const visibleMessages = useMemo(
    () => (useWindowing ? messages.slice(startIndex, endIndex) : messages),
    [useWindowing, messages, startIndex, endIndex],
  );

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    setViewportHeight(el.clientHeight || DEFAULT_VIEWPORT_HEIGHT);
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(() => {
      setViewportHeight(el.clientHeight || DEFAULT_VIEWPORT_HEIGHT);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  // Smart scroll management:
  // - Channel switch: jump to bottom
  // - Prepend (infinite scrollback): preserve viewport scroll position smoothly
  // - Append: stick to bottom only if already near bottom or sent by local user
  useLayoutEffect(() => {
    const el = containerRef.current;
    if (!el) return;

    const channelChanged = prevChannelIdRef.current !== activeChannelId;
    const firstId = messages[0]?.id ?? null;
    const lastMsg = messages[messages.length - 1] ?? null;
    const lastId = lastMsg?.id ?? null;
    const prevFirstId = prevFirstMsgIdRef.current;
    const prevLastId = prevLastMsgIdRef.current;
    const prevCount = prevMsgCountRef.current;
    const prevScrollHeight = prevScrollHeightRef.current;

    if (channelChanged) {
      el.scrollTop = el.scrollHeight;
      setScrollTop(el.scrollTop);
      wasNearBottomRef.current = true;
    } else if (
      messages.length > prevCount &&
      prevFirstId !== null &&
      firstId !== prevFirstId &&
      messageIndex.has(prevFirstId)
    ) {
      // Older messages were prepended: preserve current visual offset.
      const heightDelta = el.scrollHeight - prevScrollHeight;
      const estimatedDelta = (messages.length - prevCount) * ESTIMATED_ROW_HEIGHT;
      const nextScrollTop = el.scrollTop + (heightDelta > 0 ? heightDelta : estimatedDelta);
      el.scrollTop = nextScrollTop;
      setScrollTop(nextScrollTop);
    } else if (
      messages.length > prevCount &&
      lastId !== prevLastId &&
      (wasNearBottomRef.current || (localPeerId !== null && lastMsg?.author_id === localPeerId))
    ) {
      el.scrollTop = el.scrollHeight;
      setScrollTop(el.scrollTop);
      wasNearBottomRef.current = true;
    }

    prevChannelIdRef.current = activeChannelId;
    prevFirstMsgIdRef.current = firstId;
    prevLastMsgIdRef.current = lastId;
    prevMsgCountRef.current = messages.length;
    prevScrollHeightRef.current = el.scrollHeight;
  }, [activeChannelId, messages, messageIndex, localPeerId]);

  const handleMeasureHeight = useCallback((messageId: string, height: number) => {
    const prev = measuredHeightsRef.current.get(messageId);
    if (prev !== undefined && Math.abs(prev - height) <= 1) return;
    measuredHeightsRef.current.set(messageId, height);
    if (measureRafRef.current !== null) return;
    if (typeof requestAnimationFrame === 'function') {
      measureRafRef.current = requestAnimationFrame(() => {
        measureRafRef.current = null;
        setMeasureVersion((v) => v + 1);
      });
    } else {
      setMeasureVersion((v) => v + 1);
    }
  }, []);

  const jumpToMessage = useCallback(
    (id: string) => {
      const container = containerRef.current;
      if (!container) return;
      const escapedId =
        typeof CSS !== 'undefined' && typeof CSS.escape === 'function'
          ? CSS.escape(id)
          : id.replace(/["\\]/g, '\\$&');
      const direct = container.querySelector(`[data-message-id="${escapedId}"]`);
      if (direct instanceof HTMLElement) {
        direct.scrollIntoView({ behavior: 'smooth', block: 'center' });
        return;
      }
      const idx = messageIndex.get(id);
      if (idx !== undefined) {
        const targetTop = Math.max(0, offsets[idx] - viewportHeight / 2);
        container.scrollTop = targetTop;
        setScrollTop(targetTop);
        if (typeof requestAnimationFrame === 'function') {
          requestAnimationFrame(() => {
            const mounted = container.querySelector(`[data-message-id="${escapedId}"]`);
            if (mounted instanceof HTMLElement) {
              mounted.scrollIntoView({ behavior: 'smooth', block: 'center' });
            }
          });
        }
      }
    },
    [messageIndex, offsets, viewportHeight],
  );

  useEffect(() => {
    if (highlightedMessageId) jumpToMessage(highlightedMessageId);
  }, [highlightedMessageId, jumpToMessage]);

  const handleScroll = useCallback(
    (e: React.UIEvent<HTMLDivElement>) => {
      const el = e.currentTarget;
      const nextTop = el.scrollTop;
      setScrollTop(nextTop);

      const distFromBottom = el.scrollHeight - (nextTop + el.clientHeight);
      wasNearBottomRef.current = distFromBottom <= BOTTOM_STICK_THRESHOLD_PX;
      setShowJumpToPresent(distFromBottom > JUMP_TO_PRESENT_THRESHOLD_PX);
      prevScrollHeightRef.current = el.scrollHeight;

      if (
        nextTop <= TOP_LOAD_THRESHOLD_PX &&
        hasMore &&
        !loadingOlder &&
        activeGroupId &&
        activeChannelId &&
        messages.length > 0
      ) {
        void loadOlderMessages(activeGroupId, activeChannelId);
      }
    },
    [hasMore, loadingOlder, activeGroupId, activeChannelId, messages.length, loadOlderMessages],
  );

  const handleStartEdit = useCallback(
    (msg: ChatMessage) => {
      setEditDraft(msg.content);
      setEditingMessageId(msg.id);
    },
    [setEditingMessageId],
  );

  const handleSubmitEdit = useCallback(
    (messageId: string) => {
      const trimmed = editDraftRef.current.trim();
      if (trimmed) void editMessage(messageId, trimmed);
    },
    [editMessage],
  );

  const handleCancelEdit = useCallback(() => {
    setEditingMessageId(null);
  }, [setEditingMessageId]);

  const handleToggleEmoteMenu = useCallback((messageId: string) => {
    setEmoteForMessageId((prev) => (prev === messageId ? null : messageId));
  }, []);

  const handleCloseEmoteMenu = useCallback(() => {
    setEmoteForMessageId(null);
  }, []);

  const handleDelete = useCallback(
    (messageId: string, shiftKey: boolean) => {
      if (shiftKey) {
        void deleteMessage(messageId);
        return;
      }
      setPendingDeleteMessageId(messageId);
    },
    [deleteMessage],
  );

  const handleTogglePin = useCallback(
    (messageId: string, pinned: boolean) => {
      void togglePin(messageId, pinned);
    },
    [togglePin],
  );

  const handleToggleReaction = useCallback(
    (messageId: string, emoji: string, emoteId?: string | null) => {
      void toggleReaction(messageId, emoji, emoteId);
    },
    [toggleReaction],
  );

  const handleDownloadBlob = useCallback(
    (hash: string, name: string) => {
      void downloadBlob(hash, name);
    },
    [downloadBlob],
  );

  const handleOpenImage = useCallback((src: string, filename: string, blobHash: string) => {
    setLightboxImage({ src, filename, blobHash });
  }, []);

  const handleContextMenu = useCallback((e: React.MouseEvent, msg: ChatMessage, isOwn: boolean) => {
    e.preventDefault();
    setContextMenu({ x: e.clientX, y: e.clientY, msg, isOwn });
  }, []);

  const handleJumpToPresent = useCallback(() => {
    const el = containerRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
    setScrollTop(el.scrollTop);
    wasNearBottomRef.current = true;
    setShowJumpToPresent(false);
  }, []);

  const contextMenuItems = useMemo<ChatContextMenuEntry[]>(() => {
    if (!contextMenu) return [];
    const { msg, isOwn } = contextMenu;
    const items: ChatContextMenuEntry[] = [
      {
        label: 'Reply',
        icon: <CornerUpLeft size={14} />,
        onSelect: () => setReplyToMessage(msg),
      },
      {
        label: 'Copy Message',
        icon: <Copy size={14} />,
        disabled: !msg.content,
        onSelect: async () => {
          const ok = await copyText(msg.content);
          if (ok) toast.success('Message copied');
        },
      },
      {
        label: msg.pinned ? 'Unpin Message' : 'Pin Message',
        icon: <Pin size={14} />,
        onSelect: () => void togglePin(msg.id, !msg.pinned),
      },
    ];
    if (isOwn) {
      items.push(
        { type: 'separator' },
        {
          label: 'Edit Message',
          icon: <Pencil size={14} />,
          onSelect: () => handleStartEdit(msg),
        },
        {
          label: 'Delete Message',
          icon: <Trash2 size={14} />,
          danger: true,
          onSelect: (evt) => {
            if (evt?.shiftKey) {
              void deleteMessage(msg.id);
              return;
            }
            setPendingDeleteMessageId(msg.id);
          },
        },
      );
    }
    return items;
  }, [contextMenu, setReplyToMessage, togglePin, handleStartEdit, deleteMessage]);

  const lastReadIndex = lastReadMessageId ? (messageIndex.get(lastReadMessageId) ?? -1) : -1;
  const unreadFromDivider =
    lastReadIndex >= 0 ? Math.max(0, messages.length - 1 - lastReadIndex) : 0;
  const effectiveUnreadCount = Math.max(unreadCount, unreadFromDivider);
  const firstUnreadMsg = lastReadIndex >= 0 ? messages[lastReadIndex + 1] : undefined;

  return (
    <div className="chat-message-list-shell">
      {activeChannelId && effectiveUnreadCount > 0 && (
        <div
          className="chat-unread-banner"
          role="status"
          aria-live="polite"
        >
          {firstUnreadMsg ? (
            <button
              type="button"
              className="chat-unread-banner-label"
              onClick={() => jumpToMessage(firstUnreadMsg.id)}
            >
              {effectiveUnreadCount === 1
                ? '1 unread message'
                : `${effectiveUnreadCount} unread messages`}
            </button>
          ) : (
            <span className="chat-unread-banner-label">
              {effectiveUnreadCount === 1
                ? '1 unread message'
                : `${effectiveUnreadCount} unread messages`}
            </span>
          )}
          <button
            type="button"
            className="chat-unread-banner-btn"
            onClick={() => markChannelRead(activeChannelId)}
          >
            <CheckCheck size={13} aria-hidden="true" />
            <span>Mark as Read</span>
          </button>
        </div>
      )}
      <div
        ref={containerRef}
        className={`chat-message-list${messageDisplay === 'compact' ? ' is-compact' : ''}`}
        role="log"
        aria-label="Message timeline"
        onScroll={handleScroll}
      >
      {!hasMore && activeChannel && (
        <div className="chat-channel-starter" aria-label={`Welcome to #${activeChannel.name}`}>
          <div className="chat-channel-starter-icon">
            <Hash size={28} />
          </div>
          <h3 className="chat-channel-starter-title">Welcome to #{activeChannel.name}!</h3>
          <p className="chat-channel-starter-sub muted">
            {activeChannel.topic || `This is the start of #${activeChannel.name}.`}
          </p>
          {showStarterActions && activeGroupId && (
            <div className="chat-channel-starter-actions">
              <button
                type="button"
                className="button button-primary chat-starter-pill"
                onClick={() => openModal({ kind: 'invite-ticket', groupId: activeGroupId })}
              >
                <UserPlus size={14} />
                <span>Invite Friends</span>
              </button>
              {firstVoiceChannel && (
                <button
                  type="button"
                  className="button chat-starter-pill"
                  onClick={() => void joinVoice(activeGroupId, firstVoiceChannel.id)}
                >
                  <Volume2 size={14} />
                  <span>Join {firstVoiceChannel.name} Voice</span>
                </button>
              )}
            </div>
          )}
        </div>
      )}

      {hasMore ? (
        <div className="chat-load-older-wrap">
          <button
            type="button"
            className="button button-quiet"
            disabled={loadingOlder}
            onClick={() => {
              if (activeGroupId && activeChannelId) {
                void loadOlderMessages(activeGroupId, activeChannelId);
              } else {
                void loadOlderMessages();
              }
            }}
          >
            {loadingOlder ? 'Loading older messages…' : 'Load older messages'}
          </button>
        </div>
      ) : messages.length > 0 ? (
        <div className="chat-load-older-wrap">
          <span className="muted">Beginning of channel history</span>
        </div>
      ) : null}

      {messages.length === 0 ? null : (
        <>
          {topSpacer > 0 && (
            <div style={{ height: topSpacer, flexShrink: 0 }} aria-hidden="true" />
          )}

          {visibleMessages.map((msg, visIdx) => {
            const absIdx = startIndex + visIdx;
            const prevMsg = absIdx > 0 ? messages[absIdx - 1] : undefined;
            const author = memberMap.get(msg.author_id);
            const replyTarget = msg.reply_to ? messageMap.get(msg.reply_to) : undefined;
            const replyAuthorName = replyTarget
              ? (memberMap.get(replyTarget.author_id)?.profile.display_name ??
                replyTarget.author_id.slice(0, 8))
              : null;

            const isNewDay =
              !prevMsg || localDayKey(prevMsg.timestamp_ms) !== localDayKey(msg.timestamp_ms);
            const dateDividerLabel = isNewDay ? formatDateDivider(msg.timestamp_ms) : null;
            const showNewDivider = lastReadIndex >= 0 && absIdx === lastReadIndex + 1;

            const isGrouped =
              !isNewDay &&
              !showNewDivider &&
              !msg.reply_to &&
              Boolean(prevMsg) &&
              prevMsg!.author_id === msg.author_id &&
              !prevMsg!.deleted &&
              !msg.deleted &&
              msg.timestamp_ms - prevMsg!.timestamp_ms >= 0 &&
              msg.timestamp_ms - prevMsg!.timestamp_ms <= GROUP_WINDOW_MS;

            return (
              <MessageRow
                key={msg.id}
                msg={msg}
                author={author}
                memberMap={memberMap}
                localPeerId={localPeerId}
                replyTarget={replyTarget}
                replyAuthorName={replyAuthorName}
                customEmotes={customEmotes}
                mentionNames={mentionNames}
                isOwn={localPeerId !== null && msg.author_id === localPeerId}
                isGrouped={isGrouped}
                dateDividerLabel={dateDividerLabel}
                showNewDivider={showNewDivider}
                isHighlighted={highlightedMessageId === msg.id}
                isEditing={editingMessageId === msg.id}
                editDraft={editingMessageId === msg.id ? editDraft : ''}
                emoteOpen={emoteForMessageId === msg.id}
                onMeasureHeight={handleMeasureHeight}
                onJumpToMessage={jumpToMessage}
                onToggleEmoteMenu={handleToggleEmoteMenu}
                onCloseEmoteMenu={handleCloseEmoteMenu}
                onReply={setReplyToMessage}
                onStartEdit={handleStartEdit}
                onEditDraftChange={setEditDraft}
                onSubmitEdit={handleSubmitEdit}
                onCancelEdit={handleCancelEdit}
                onDelete={handleDelete}
                onTogglePin={handleTogglePin}
                onToggleReaction={handleToggleReaction}
                onDownloadBlob={handleDownloadBlob}
                onOpenImage={handleOpenImage}
                onContextMenu={handleContextMenu}
              />
            );
          })}

          {bottomSpacer > 0 && (
            <div style={{ height: bottomSpacer, flexShrink: 0 }} aria-hidden="true" />
          )}
        </>
      )}
      </div>

      {showJumpToPresent && (
        <button
          type="button"
          className="chat-jump-present-pill"
          onClick={handleJumpToPresent}
        >
          <span>Jump to Present</span>
          <ArrowDown size={13} />
        </button>
      )}

      {contextMenu && (
        <ChatContextMenu
          x={contextMenu.x}
          y={contextMenu.y}
          label="Message actions"
          items={contextMenuItems}
          onClose={() => setContextMenu(null)}
        />
      )}

      <ImageLightbox
        src={lightboxImage?.src ?? null}
        filename={lightboxImage?.filename}
        onDownload={
          lightboxImage
            ? () => handleDownloadBlob(lightboxImage.blobHash, lightboxImage.filename)
            : undefined
        }
        onClose={() => setLightboxImage(null)}
      />

      <ConfirmDialog
        open={pendingDeleteMessageId !== null}
        title="Delete Message"
        description="Are you sure you want to delete this message? This cannot be undone."
        hint="Tip: Hold Shift while clicking Delete to skip this confirmation."
        confirmLabel="Delete"
        onCancel={() => setPendingDeleteMessageId(null)}
        onConfirm={() => {
          const targetId = pendingDeleteMessageId;
          setPendingDeleteMessageId(null);
          if (targetId) void deleteMessage(targetId);
        }}
      />
    </div>
  );
};
