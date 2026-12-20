import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertCircle,
  CornerUpLeft,
  Film,
  Link2,
  PlusCircle,
  RotateCcw,
  SendHorizontal,
  Smile,
  X,
} from 'lucide-react';
import { MAX_MESSAGE_BYTES, type LinkPreview } from '../../types/ipc';
import { useChatStore } from '../../store/useChatStore';
import { daemonRequest, hasVariant, pickAttachmentFiles } from '../../lib/daemonClient';
import { isSafeHttpUrl } from '../../lib/markdown';
import { toast } from '../../store/feedback';
import { Avatar, isSafeRasterMediaUrl } from './Avatar';
import { EmotePicker, STANDARD_EMOJI_SHORTCODES } from './EmotePicker';
import { ImageLightbox } from './ImageLightbox';

const URL_REGEX = /https?:\/\/[^\s<>()]+/i;
const CHAR_COUNTER_THRESHOLD = 13_000;

type AutocompleteState =
  | null
  | { kind: 'mention'; query: string; start: number; end: number }
  | { kind: 'emoji'; query: string; start: number; end: number };

interface AutocompleteItem {
  id: string;
  label: string;
  sublabel?: string;
  insertText: string;
  icon?: React.ReactNode;
}

function detectAutocomplete(value: string, caret: number): AutocompleteState {
  const before = value.slice(0, caret);
  const mentionMatch = before.match(/(?:^|\s)@([a-zA-Z0-9_.\- ]{0,24})$/);
  if (mentionMatch) {
    const query = mentionMatch[1];
    if (!query.includes('  ')) {
      return {
        kind: 'mention',
        query,
        start: caret - query.length - 1,
        end: caret,
      };
    }
  }
  const emojiMatch = before.match(/(?:^|\s):([a-zA-Z0-9_]{2,24})$/);
  if (emojiMatch) {
    const query = emojiMatch[1];
    return {
      kind: 'emoji',
      query,
      start: caret - query.length - 1,
      end: caret,
    };
  }
  return null;
}

export const MessageComposer: React.FC = () => {
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const sendingRef = useRef(false);
  const [sending, setSending] = useState(false);
  const [caretPos, setCaretPos] = useState(0);
  const [acIndex, setAcIndex] = useState(0);
  const [acDismissed, setAcDismissed] = useState(false);
  const [emoteOpen, setEmoteOpen] = useState(false);
  const [dragOver, setDragOver] = useState(false);
  const [preview, setPreview] = useState<LinkPreview | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [retrying, setRetrying] = useState(false);
  const [lightboxImage, setLightboxImage] = useState<{ src: string; filename: string } | null>(
    null,
  );

  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const localPeerId = useChatStore((s) => s.identity?.peer_id ?? null);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const emotesByGroup = useChatStore((s) => s.emotesByGroup);
  const typingByChannel = useChatStore((s) => s.typingByChannel);
  const draft = useChatStore((s) =>
    s.activeChannelId ? (s.draftByChannel[s.activeChannelId] ?? '') : '',
  );
  const sendError = useChatStore((s) =>
    s.activeChannelId ? (s.sendErrorByChannel[s.activeChannelId] ?? null) : null,
  );
  const replyToMessage = useChatStore((s) => s.replyToMessage);
  const pendingAttachments = useChatStore((s) => s.pendingAttachments);
  const attachmentPreviewUrls = useChatStore((s) => s.attachmentPreviewUrls);

  const sendMessage = useChatStore((s) => s.sendMessage);
  const setChannelDraft = useChatStore((s) => s.setChannelDraft);
  const clearSendError = useChatStore((s) => s.clearSendError);
  const setReplyToMessage = useChatStore((s) => s.setReplyToMessage);
  const setEditingMessageId = useChatStore((s) => s.setEditingMessageId);
  const stageAttachmentPaths = useChatStore((s) => s.stageAttachmentPaths);
  const stageAttachmentFiles = useChatStore((s) => s.stageAttachmentFiles);
  const removePendingAttachment = useChatStore((s) => s.removePendingAttachment);

  const setDraft = (next: string | ((prev: string) => string)) => {
    if (!activeChannelId) return;
    const resolved = typeof next === 'function' ? next(useChatStore.getState().draftByChannel[activeChannelId] ?? '') : next;
    setChannelDraft(activeChannelId, resolved);
  };

  useEffect(() => {
    setAcIndex(0);
    setAcDismissed(false);
    setPreview(null);
    setCaretPos(0);
  }, [activeChannelId]);

  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = 'auto';
    const maxHeight = 140;
    const scrollHeight = el.scrollHeight;
    if (draft.length === 0) {
      el.style.height = '';
      el.style.overflowY = 'hidden';
      return;
    }
    const clamped = Math.min(scrollHeight, maxHeight);
    el.style.height = clamped > 0 ? `${clamped}px` : '';
    el.style.overflowY = scrollHeight > maxHeight ? 'auto' : 'hidden';
  }, [draft, activeChannelId]);

  const channel = activeGroupId
    ? (channelsByGroup[activeGroupId] ?? []).find((c) => c.id === activeChannelId)
    : undefined;
  const members = useMemo(
    () => (activeGroupId ? (membersByGroup[activeGroupId] ?? []).filter((m) => !m.revoked) : []),
    [activeGroupId, membersByGroup],
  );
  const customEmotes = useMemo(
    () => (activeGroupId ? (emotesByGroup[activeGroupId] ?? []) : []),
    [activeGroupId, emotesByGroup],
  );
  const typingPeers = activeChannelId ? (typingByChannel[activeChannelId] ?? []) : [];

  const autocomplete = useMemo(
    () => (acDismissed ? null : detectAutocomplete(draft, caretPos)),
    [draft, caretPos, acDismissed],
  );

  const acItems = useMemo<AutocompleteItem[]>(() => {
    if (!autocomplete) return [];
    const q = autocomplete.query.trim().toLowerCase();
    if (autocomplete.kind === 'mention') {
      return members
        .filter((m) => !q || m.profile.display_name.toLowerCase().includes(q))
        .slice(0, 6)
        .map((m) => ({
          id: m.peer_id,
          label: m.profile.display_name,
          sublabel: m.role !== 'Member' ? m.role : undefined,
          insertText: `@${m.profile.display_name} `,
          icon: <Avatar name={m.profile.display_name} size="xs" status={m.profile.status} />,
        }));
    }
    const standard = STANDARD_EMOJI_SHORTCODES.filter((item) => item.name.includes(q)).map(
      (item) => ({
        id: `u-${item.name}`,
        label: `:${item.name}:`,
        insertText: `${item.emoji} `,
        icon: <span className="chat-ac-emoji">{item.emoji}</span>,
      }),
    );
    const custom = customEmotes
      .filter((e) => e.name.toLowerCase().includes(q))
      .map((e) => ({
        id: `c-${e.id}`,
        label: `:${e.name}:`,
        sublabel: 'Group',
        insertText: `:${e.name}: `,
        icon: <span className="chat-ac-emoji">✨</span>,
      }));
    return [...custom, ...standard].slice(0, 7);
  }, [autocomplete, members, customEmotes]);

  const applyAutocomplete = (item: AutocompleteItem) => {
    if (!autocomplete) return;
    const before = draft.slice(0, autocomplete.start);
    const after = draft.slice(autocomplete.end);
    const next = `${before}${item.insertText}${after}`;
    const nextCaret = before.length + item.insertText.length;
    setDraft(next);
    setCaretPos(nextCaret);
    setAcIndex(0);
    setAcDismissed(false);
    window.setTimeout(() => {
      const el = textareaRef.current;
      if (el) {
        el.focus();
        el.setSelectionRange(nextCaret, nextCaret);
      }
    }, 0);
  };

  const detectedUrl = useMemo(() => {
    const match = draft.match(URL_REGEX);
    if (!match) return null;
    return isSafeHttpUrl(match[0]) ? match[0] : null;
  }, [draft]);

  const typingNames = typingPeers
    .map((id) => members.find((m) => m.peer_id === id)?.profile.display_name ?? id.slice(0, 8))
    .join(', ');

  const draftByteLength = useMemo(
    () => (draft.length > 4_000 ? new TextEncoder().encode(draft).length : draft.length),
    [draft],
  );
  const showCharCounter =
    draft.length > CHAR_COUNTER_THRESHOLD || draftByteLength > CHAR_COUNTER_THRESHOLD;
  const isOverLimit = draftByteLength > MAX_MESSAGE_BYTES;
  const bytesOverLimit = isOverLimit ? draftByteLength - MAX_MESSAGE_BYTES : 0;

  const submit = async () => {
    if (!activeChannelId || sendingRef.current || isOverLimit) return;
    if (!draft.trim() && pendingAttachments.length === 0) return;
    sendingRef.current = true;
    setSending(true);
    const text = draft;
    const attachedPreview = preview;
    setPreview(null);
    try {
      const res = await sendMessage(text, attachedPreview);
      if (res.ok) {
        setDraft('');
      }
    } finally {
      sendingRef.current = false;
      setSending(false);
    }
  };

  const handleRetrySend = async () => {
    if (!activeChannelId || !sendError) return;
    setRetrying(true);
    const res = await sendMessage(sendError.content, sendError.linkPreview);
    setRetrying(false);
    if (res.ok && draft === sendError.content) {
      setDraft('');
    }
  };

  const handleDismissSendError = () => {
    if (!activeChannelId || !sendError) return;
    if (!draft.trim() && sendError.content) {
      setDraft(sendError.content);
    }
    clearSendError(activeChannelId);
  };

  const handlePickFiles = async () => {
    const paths = await pickAttachmentFiles();
    if (paths.length > 0) {
      await stageAttachmentPaths(paths);
    }
  };

  const handleGeneratePreview = async () => {
    if (!detectedUrl) return;
    setPreviewLoading(true);
    const res = await daemonRequest({ GenerateLinkPreview: { url: detectedUrl } }).catch(
      () => null,
    );
    setPreviewLoading(false);
    if (hasVariant(res, 'LinkPreview') && res.LinkPreview) {
      setPreview(res.LinkPreview);
    }
  };

  const onDrop = (e: React.DragEvent) => {
    e.preventDefault();
    setDragOver(false);
    const files = Array.from(e.dataTransfer.files);
    if (files.length === 0) return;
    if (typeof FileReader !== 'undefined') {
      void stageAttachmentFiles(files);
    } else {
      void stageAttachmentPaths(files.map((f) => f.name));
    }
  };

  const onPaste = (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
    const items = Array.from(e.clipboardData?.items ?? []);
    const allowedRaster = new Set([
      'image/png',
      'image/jpeg',
      'image/webp',
      'image/gif',
      'image/avif',
    ]);
    const imageFiles: File[] = [];
    let sawSvg = false;
    for (const item of items) {
      if (item.kind !== 'file') continue;
      const mime = item.type.trim().toLowerCase();
      const mimeBase = mime.split(';')[0].trim();
      if (mimeBase === 'image/svg+xml' || mime.includes('svg')) {
        sawSvg = true;
        continue;
      }
      if (allowedRaster.has(mimeBase)) {
        const file = item.getAsFile();
        if (file) imageFiles.push(file);
      }
    }
    if (sawSvg && imageFiles.length === 0) {
      e.preventDefault();
      toast.error('SVG images cannot be pasted for security reasons.');
      return;
    }
    if (imageFiles.length > 0) {
      e.preventDefault();
      if (sawSvg) {
        toast.error('Skipped pasted SVG image for security reasons.');
      }
      void stageAttachmentFiles(imageFiles);
    }
  };

  return (
    <div
      className={`chat-composer-wrap${dragOver ? ' is-drag-over' : ''}`}
      onDragOver={(e) => {
        e.preventDefault();
        setDragOver(true);
      }}
      onDragLeave={() => setDragOver(false)}
      onDrop={onDrop}
    >
      {dragOver && (
        <div className="chat-drop-overlay" aria-live="polite">
          Drop files or video clips to share in #{channel?.name ?? 'chat'}
        </div>
      )}

      {typingPeers.length > 0 && (
        <div className="chat-typing-bar muted">
          <strong>{typingNames}</strong> {typingPeers.length === 1 ? 'is' : 'are'} typing…
        </div>
      )}

      {sendError && (
        <div className="chat-send-error-banner" role="alert">
          <AlertCircle size={13} />
          <span className="chat-send-error-text">
            Couldn&apos;t send{sendError.error ? ` — ${sendError.error}` : ''}
          </span>
          <button
            type="button"
            className="button button-quiet chat-mini-btn"
            disabled={retrying}
            onClick={() => void handleRetrySend()}
          >
            <RotateCcw size={12} />
            <span>{retrying ? 'Retrying…' : 'Retry'}</span>
          </button>
          <button
            type="button"
            className="button button-quiet chat-mini-btn"
            onClick={handleDismissSendError}
          >
            Dismiss
          </button>
        </div>
      )}

      {replyToMessage && (
        <div className="chat-reply-banner">
          <CornerUpLeft size={12} />
          <span>
            Replying to{' '}
            <strong>
              {members.find((m) => m.peer_id === replyToMessage.author_id)?.profile.display_name ??
                replyToMessage.author_id.slice(0, 8)}
            </strong>
          </span>
          <span className="chat-reply-banner-snippet">{replyToMessage.content}</span>
          <button
            type="button"
            className="icon-button"
            aria-label="Cancel reply"
            onClick={() => setReplyToMessage(null)}
          >
            <X size={13} />
          </button>
        </div>
      )}

      {detectedUrl && !preview && (
        <div className="chat-preview-hint">
          <Link2 size={12} />
          <span className="muted" style={{ flex: 1, overflow: 'hidden', textOverflow: 'ellipsis' }}>
            Add a link preview for {detectedUrl}
          </span>
          <button
            type="button"
            className="button button-quiet chat-mini-btn"
            disabled={previewLoading}
            onClick={() => void handleGeneratePreview()}
          >
            {previewLoading ? 'Loading…' : 'Attach preview'}
          </button>
        </div>
      )}

      {preview && (
        <div className="chat-preview-draft-card">
          <div style={{ minWidth: 0, flex: 1 }}>
            <div className="chat-preview-draft-title">
              {preview.title ?? preview.site_name ?? preview.url}
            </div>
            {preview.description && (
              <div className="muted chat-preview-draft-desc">{preview.description}</div>
            )}
          </div>
          <button
            type="button"
            className="icon-button"
            aria-label="Remove link preview"
            onClick={() => setPreview(null)}
          >
            <X size={12} />
          </button>
        </div>
      )}

      {pendingAttachments.length > 0 && (
        <div className="chat-pending-attachments">
          {pendingAttachments.map((att) => {
            const isReplayClip =
              att.mime_type === 'video/mp4' || att.filename.toLowerCase().endsWith('.mp4');
            const previewUrl = attachmentPreviewUrls[att.blob_hash];
            const isRaster =
              /^image\/(?:png|jpeg|webp|gif|avif)$/i.test(att.mime_type) &&
              isSafeRasterMediaUrl(previewUrl);
            return (
              <div key={att.blob_hash} className="chat-pending-chip">
                {isRaster && previewUrl ? (
                  <button
                    type="button"
                    className="chat-pending-thumb-btn"
                    aria-label={`Preview ${att.filename}`}
                    onClick={() => setLightboxImage({ src: previewUrl, filename: att.filename })}
                  >
                    <img
                      src={previewUrl}
                      alt={att.filename}
                      className="chat-pending-thumb-img"
                    />
                  </button>
                ) : isReplayClip ? (
                  <Film size={12} aria-label="Replay clip" />
                ) : null}
                <span>{att.filename}</span>
                <button
                  type="button"
                  className="icon-button"
                  aria-label={`Remove ${att.filename}`}
                  onClick={() => removePendingAttachment(att.blob_hash)}
                >
                  <X size={12} />
                </button>
              </div>
            );
          })}
        </div>
      )}

      <div className="chat-composer-box">
        {acItems.length > 0 && (
          <div
            className="panel chat-autocomplete-popup"
            role="listbox"
            aria-label={autocomplete?.kind === 'mention' ? 'Mention suggestions' : 'Emoji suggestions'}
          >
            {acItems.map((item, idx) => (
              <button
                key={item.id}
                type="button"
                role="option"
                aria-selected={idx === acIndex}
                className={`chat-autocomplete-item${idx === acIndex ? ' is-active' : ''}`}
                onMouseEnter={() => setAcIndex(idx)}
                onMouseDown={(e) => {
                  e.preventDefault();
                  applyAutocomplete(item);
                }}
              >
                {item.icon}
                <span className="chat-autocomplete-label">{item.label}</span>
                {item.sublabel && (
                  <span className="chat-autocomplete-sub muted">{item.sublabel}</span>
                )}
              </button>
            ))}
          </div>
        )}

        <button
          type="button"
          className="icon-button chat-attach-btn"
          aria-label="Upload file"
          title="Upload a file"
          onClick={() => void handlePickFiles()}
        >
          <PlusCircle size={18} />
        </button>

        <textarea
          ref={textareaRef}
          data-chat-composer="true"
          className="chat-composer-input"
          aria-label={channel ? `Message #${channel.name}` : 'Message composer'}
          placeholder={channel ? `Message #${channel.name}` : 'Select a channel'}
          rows={1}
          spellCheck={true}
          disabled={!channel}
          value={draft}
          onPaste={onPaste}
          onChange={(e) => {
            setDraft(e.target.value);
            setCaretPos(e.target.selectionStart ?? e.target.value.length);
            setAcIndex(0);
            setAcDismissed(false);
          }}
          onSelect={(e) => {
            setCaretPos(e.currentTarget.selectionStart ?? draft.length);
          }}
          onKeyDown={(e) => {
            if (acItems.length > 0) {
              if (e.key === 'ArrowDown') {
                e.preventDefault();
                setAcIndex((i) => (i + 1) % acItems.length);
                return;
              }
              if (e.key === 'ArrowUp') {
                e.preventDefault();
                setAcIndex((i) => (i - 1 + acItems.length) % acItems.length);
                return;
              }
              if (e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey)) {
                e.preventDefault();
                applyAutocomplete(acItems[acIndex] ?? acItems[0]);
                return;
              }
              if (e.key === 'Escape') {
                e.preventDefault();
                e.stopPropagation();
                setAcDismissed(true);
                return;
              }
            }

            if (e.key === 'ArrowUp' && draft.length === 0 && activeChannelId && localPeerId) {
              const msgs = useChatStore.getState().messagesByChannel[activeChannelId] ?? [];
              for (let i = msgs.length - 1; i >= 0; i -= 1) {
                if (msgs[i].author_id === localPeerId && !msgs[i].deleted) {
                  e.preventDefault();
                  setEditingMessageId(msgs[i].id);
                  return;
                }
              }
            }

            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              void submit();
            }
          }}
        />

        <div className="chat-composer-actions">
          {showCharCounter && (
            <span
              className={`chat-composer-char-count${isOverLimit ? ' is-over-limit' : ''}`}
              data-testid="composer-char-count"
              aria-live="polite"
            >
              {isOverLimit
                ? `Message too long (${bytesOverLimit.toLocaleString()} ${bytesOverLimit === 1 ? 'byte' : 'bytes'} over limit)`
                : `${draftByteLength.toLocaleString()} / ${MAX_MESSAGE_BYTES.toLocaleString()}`}
            </span>
          )}
          <button
            type="button"
            className={`icon-button${emoteOpen ? ' is-active' : ''}`}
            aria-label="Open emote picker"
            title="Emotes"
            onClick={() => setEmoteOpen((v) => !v)}
          >
            <Smile size={16} />
          </button>

          <button
            type="button"
            className="button button-primary chat-send-btn"
            aria-label="Send message"
            disabled={
              !channel || sending || isOverLimit || (!draft.trim() && pendingAttachments.length === 0)
            }
            onClick={() => void submit()}
          >
            <SendHorizontal size={14} />
          </button>
        </div>

        {emoteOpen && (
          <div className="chat-composer-emote-popover">
            <EmotePicker
              customEmotes={customEmotes}
              onPick={(value) => setDraft((prev) => (prev ? `${prev} ${value}` : value))}
              onClose={() => setEmoteOpen(false)}
            />
          </div>
        )}
      </div>

      <ImageLightbox
        src={lightboxImage?.src ?? null}
        filename={lightboxImage?.filename}
        onClose={() => setLightboxImage(null)}
      />
    </div>
  );
};
