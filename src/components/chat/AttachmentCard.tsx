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
  const isRasterImage =
    /^image\/(?:png|jpeg|webp|gif|avif)$/i.test(attachment.mime_type) &&
    isSafeRasterMediaUrl(previewUrl);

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
