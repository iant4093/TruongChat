import React from 'react';
import {
  CheckCircle2,
  Clock,
  Download,
  FileAudio,
  FileCode,
  FileImage,
  FileText,
  FileVideo,
} from 'lucide-react';
import type { AttachmentMeta, BlobTransferProgress } from '../../types/ipc';
import { formatBytes } from '../../lib/format';
import { isSafeRasterMediaUrl } from './Avatar';

function isSvgAttachment(att: AttachmentMeta): boolean {
  const lower = att.filename.trim().toLowerCase();
  return (
    att.mime_type.toLowerCase() === 'image/svg+xml' ||
    lower.endsWith('.svg') ||
    lower.endsWith('.svgz')
  );
}

/**
 * Only allows safe local media URLs (blob:, loopback 127.0.0.1 HTTP(S), or asset://) for inline
 * audio/video. Strictly rejects data:, javascript:, vbscript:, file://, remote HTTP(S), userinfo
 * spoofing, and SVG/HTML payloads so rendering an attachment can never execute scripts or leak
 * the user's IP over the open internet.
 */
export function isSafeLocalMediaUrl(url: string | null | undefined): url is string {
  if (!url) return false;
  const trimmed = url.trim();
  if (/^(?:data|javascript|vbscript|file):/i.test(trimmed)) return false;
  if (/\.svgz?(?:[?#]|$)/i.test(trimmed)) return false;
  if (/^blob:/i.test(trimmed)) {
    const inner = trimmed.slice(5);
    if (/^(?:javascript|vbscript|data|file):/i.test(inner)) return false;
    return true;
  }
  if (/^asset:\/\//i.test(trimmed)) return true;
  try {
    const parsed = new URL(trimmed);
    if (
      (parsed.protocol === 'http:' || parsed.protocol === 'https:') &&
      parsed.hostname === '127.0.0.1' &&
      !parsed.username &&
      !parsed.password
    ) {
      return true;
    }
  } catch {
    return false;
  }
  return false;
}

function isVideoAttachment(att: AttachmentMeta): boolean {
  const mime = att.mime_type.toLowerCase();
  const lower = att.filename.toLowerCase();
  return (
    mime === 'video/mp4' ||
    mime === 'video/webm' ||
    lower.endsWith('.mp4') ||
    lower.endsWith('.webm')
  );
}

function isAudioAttachment(att: AttachmentMeta): boolean {
  const mime = att.mime_type.toLowerCase();
  const lower = att.filename.toLowerCase();
  return (
    mime === 'audio/mpeg' ||
    mime === 'audio/mp3' ||
    mime === 'audio/wav' ||
    mime === 'audio/ogg' ||
    lower.endsWith('.mp3') ||
    lower.endsWith('.wav') ||
    lower.endsWith('.ogg')
  );
}

function iconForMime(mime: string) {
  if (mime.startsWith('video/')) return <FileVideo size={18} />;
  if (mime.startsWith('image/')) return <FileImage size={18} />;
  if (mime.startsWith('audio/')) return <FileAudio size={18} />;
  if (mime.includes('json') || mime.includes('rust') || mime.includes('text/')) {
    return <FileCode size={18} />;
  }
  return <FileText size={18} />;
}

export const AttachmentCard: React.FC<{
  attachment: AttachmentMeta;
  progress?: BlobTransferProgress;
  previewUrl?: string | null;
  onOpenImage?: (src: string, filename: string, blobHash: string) => void;
  onDownload: (blobHash: string, filename: string) => void;
}> = React.memo(({ attachment, progress, previewUrl, onOpenImage, onDownload }) => {
  const seeders = progress?.seeder_count ?? attachment.seeder_count;
  const totalBytes = progress?.total_bytes ?? attachment.size_bytes;
  const transferred = progress?.bytes_transferred ?? 0;
  const pct =
    totalBytes > 0 ? Math.min(100, Math.round((transferred / totalBytes) * 100)) : 0;
  const isOffline = seeders === 0 || progress?.state === 'Unavailable';
  const isTransferring = progress?.state === 'Transferring';
  const isCompleted = progress?.state === 'Completed';
  const isSvg = isSvgAttachment(attachment);
  const isRasterImage =
    !isSvg &&
    /^image\/(?:png|jpeg|webp|gif|avif)$/i.test(attachment.mime_type) &&
    isSafeRasterMediaUrl(previewUrl);
  const safeMediaUrl = !isSvg && isSafeLocalMediaUrl(previewUrl) ? previewUrl : null;
  const showInlineVideo = safeMediaUrl !== null && isVideoAttachment(attachment);
  const showInlineAudio = safeMediaUrl !== null && isAudioAttachment(attachment);

  const statusLabel = isCompleted
    ? 'Downloaded'
    : isTransferring
      ? `Downloading ${pct}%`
      : isOffline
        ? 'Waiting for sender to come online'
        : 'Available';

  if (isRasterImage && previewUrl) {
    return (
      <div className="chat-image-attachment">
        <button
          type="button"
          className="chat-image-preview-btn"
          aria-label={`Preview ${attachment.filename}`}
          onClick={() => onOpenImage?.(previewUrl, attachment.filename, attachment.blob_hash)}
        >
          <img
            src={previewUrl}
            alt={attachment.filename}
            className="chat-image-preview-img"
            decoding="async"
            loading="lazy"
          />
        </button>
        <div className="chat-image-attachment-caption">
          <span className="chat-attachment-name" title={attachment.filename}>
            {attachment.filename}
          </span>
          <button
            type="button"
            className="icon-button"
            aria-label={`Download ${attachment.filename}`}
            title="Download"
            onClick={() => onDownload(attachment.blob_hash, attachment.filename)}
          >
            <Download size={13} />
          </button>
        </div>
      </div>
    );
  }

  if (showInlineVideo && safeMediaUrl) {
    return (
      <div className="chat-media-attachment">
        <video
          src={safeMediaUrl}
          className="chat-video-preview"
          controls
          preload="metadata"
          aria-label={`Video preview: ${attachment.filename}`}
        />
        <div className="chat-image-attachment-caption">
          <span className="chat-attachment-name" title={attachment.filename}>
            {attachment.filename}
          </span>
          <span className="muted tabular" style={{ fontSize: 11 }}>
            {formatBytes(attachment.size_bytes)}
          </span>
          <button
            type="button"
            className="icon-button"
            aria-label={`Download ${attachment.filename}`}
            title="Download"
            onClick={() => onDownload(attachment.blob_hash, attachment.filename)}
          >
            <Download size={13} />
          </button>
        </div>
      </div>
    );
  }

  if (showInlineAudio && safeMediaUrl) {
    return (
      <div className="chat-media-attachment is-audio">
        <div className="chat-image-attachment-caption">
          <span className="chat-attachment-name" title={attachment.filename}>
            {attachment.filename}
          </span>
          <span className="muted tabular" style={{ fontSize: 11 }}>
            {formatBytes(attachment.size_bytes)}
          </span>
          <button
            type="button"
            className="icon-button"
            aria-label={`Download ${attachment.filename}`}
            title="Download"
            onClick={() => onDownload(attachment.blob_hash, attachment.filename)}
          >
            <Download size={13} />
          </button>
        </div>
        <audio
          src={safeMediaUrl}
          className="chat-audio-preview"
          controls
          preload="metadata"
          aria-label={`Audio preview: ${attachment.filename}`}
        />
      </div>
    );
  }

  return (
    <div className="chat-attachment-card">
      <div className="chat-attachment-icon">{iconForMime(attachment.mime_type)}</div>
      <div className="chat-attachment-body">
        <div className="chat-attachment-header">
          <span className="chat-attachment-name" title={attachment.filename}>
            {attachment.filename}
          </span>
          <span className="muted tabular">{formatBytes(attachment.size_bytes)}</span>
        </div>

        <div className="chat-attachment-meta">
          <span
            className={`chat-seeder-badge ${isOffline ? 'is-offline' : 'is-online'}`}
          >
            {isCompleted ? (
              <CheckCircle2 size={11} />
            ) : isOffline ? (
              <Clock size={11} />
            ) : null}
            <span>{statusLabel}</span>
          </span>
        </div>

        {(isTransferring || isCompleted) && (
          <div className="chat-attachment-progress">
            <div
              className="progress-bar"
              role="progressbar"
              aria-valuenow={isCompleted ? 100 : pct}
              aria-valuemin={0}
              aria-valuemax={100}
            >
              <div style={{ width: `${isCompleted ? 100 : pct}%` }} />
            </div>
          </div>
        )}
      </div>

      <button
        type="button"
        className="icon-button"
        aria-label={`Download ${attachment.filename}`}
        title={isOffline ? 'Waiting for sender to come online' : 'Download'}
        onClick={() => onDownload(attachment.blob_hash, attachment.filename)}
      >
        <Download size={14} />
      </button>
    </div>
  );
});
AttachmentCard.displayName = 'AttachmentCard';
