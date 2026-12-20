import React, { useMemo, useState } from 'react';
import {
  CornerUpLeft,
  Film,
  Link2,
  Paperclip,
  SendHorizontal,
  Smile,
  X,
} from 'lucide-react';
import type { LinkPreview } from '../../types/ipc';
import { useChatStore } from '../../store/useChatStore';
import { daemonRequest, hasVariant, pickAttachmentFiles } from '../../lib/daemonClient';
import { isSafeHttpUrl } from '../../lib/markdown';
import { EmotePicker } from './EmotePicker';

const URL_REGEX = /https?:\/\/[^\s<>()]+/i;

export const MessageComposer: React.FC = () => {
  const [draft, setDraft] = useState('');
  const [emoteOpen, setEmoteOpen] = useState(false);
  const [dragOver, setDragOver] = useState(false);
  const [preview, setPreview] = useState<LinkPreview | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);

  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const emotesByGroup = useChatStore((s) => s.emotesByGroup);
  const typingByChannel = useChatStore((s) => s.typingByChannel);
  const replyToMessage = useChatStore((s) => s.replyToMessage);
  const pendingAttachments = useChatStore((s) => s.pendingAttachments);

  const sendMessage = useChatStore((s) => s.sendMessage);
  const setReplyToMessage = useChatStore((s) => s.setReplyToMessage);
  const stageAttachmentPaths = useChatStore((s) => s.stageAttachmentPaths);
  const removePendingAttachment = useChatStore((s) => s.removePendingAttachment);

  const channel = activeGroupId
    ? (channelsByGroup[activeGroupId] ?? []).find((c) => c.id === activeChannelId)
    : undefined;
  const members = activeGroupId ? (membersByGroup[activeGroupId] ?? []) : [];
  const customEmotes = activeGroupId ? (emotesByGroup[activeGroupId] ?? []) : [];
  const typingPeers = activeChannelId ? (typingByChannel[activeChannelId] ?? []) : [];

  const detectedUrl = useMemo(() => {
    const match = draft.match(URL_REGEX);
    if (!match) return null;
    return isSafeHttpUrl(match[0]) ? match[0] : null;
  }, [draft]);

  const typingNames = typingPeers
    .map((id) => members.find((m) => m.peer_id === id)?.profile.display_name ?? id.slice(0, 8))
    .join(', ');

  const submit = async () => {
    if (!draft.trim() && pendingAttachments.length === 0) return;
    const text = draft;
    const attachedPreview = preview;
    setDraft('');
    setPreview(null);
    await sendMessage(text, attachedPreview);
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
    // Prioritise .mp4/.mov/.webm instant-replay clips alongside standard BLAKE3 attachments.
    const ordered = files.map((f) => f.name);
    void stageAttachmentPaths(ordered);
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
          Drop files or instant-replay .mp4 clips to hash with BLAKE3 and share peer-to-peer
        </div>
      )}

      {typingPeers.length > 0 && (
        <div className="chat-typing-bar muted">
          <strong>{typingNames}</strong> {typingPeers.length === 1 ? 'is' : 'are'} typing…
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
            Sender-only preview available for {detectedUrl}
          </span>
          <button
            type="button"
            className="button button-quiet chat-mini-btn"
            disabled={previewLoading}
            onClick={() => void handleGeneratePreview()}
          >
            {previewLoading ? 'Fetching…' : 'Attach preview'}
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
            return (
              <div key={att.blob_hash} className="chat-pending-chip">
                {isReplayClip && <Film size={12} aria-label="Replay clip" />}
                <span>{att.filename}</span>
                <span className="mono muted">{att.blob_hash.slice(0, 6)}</span>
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
        <button
          type="button"
          className="icon-button"
          aria-label="Attach files"
          title="Attach files or .mp4 replay clips (BLAKE3 verified)"
          onClick={() => void handlePickFiles()}
        >
          <Paperclip size={16} />
        </button>

        <textarea
          className="chat-composer-input"
          aria-label={channel ? `Message #${channel.name}` : 'Message composer'}
          placeholder={channel ? `Message #${channel.name}…` : 'Select a channel…'}
          rows={1}
          spellCheck={true}
          disabled={!channel}
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              void submit();
            }
          }}
        />

        <div className="chat-composer-actions">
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
            disabled={!channel || (!draft.trim() && pendingAttachments.length === 0)}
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
    </div>
  );
};
