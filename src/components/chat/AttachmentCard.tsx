import React from 'react';
import { Download, FileAudio, FileCode, FileImage, FileText, FileVideo, Radio } from 'lucide-react';
import type { AttachmentMeta, BlobTransferProgress } from '../../types/ipc';
import { formatBytes } from '../../lib/format';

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
  onDownload: (blobHash: string, filename: string) => void;
}> = React.memo(({ attachment, progress, onDownload }) => {
  const seeders = progress?.seeder_count ?? attachment.seeder_count;
  const totalBytes = progress?.total_bytes ?? attachment.size_bytes;
  const transferred = progress?.bytes_transferred ?? 0;
  const pct =
    totalBytes > 0 ? Math.min(100, Math.round((transferred / totalBytes) * 100)) : 0;
  const isOffline = seeders === 0 || progress?.state === 'Unavailable';
  const isTransferring = progress?.state === 'Transferring';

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
          <span className="mono chat-blake-pill" title={`BLAKE3: ${attachment.blob_hash}`}>
            BLAKE3 {attachment.blob_hash.slice(0, 8)}…
          </span>
          <span
            className={`chat-seeder-badge ${isOffline ? 'is-offline' : 'is-online'}`}
          >
            <Radio size={11} />
            <span>
              {isOffline
                ? 'Queued until sender returns'
                : `${seeders} ${seeders === 1 ? 'seeder' : 'seeders'} online`}
            </span>
          </span>
        </div>

        {(isTransferring || progress?.state === 'Completed') && (
          <div className="chat-attachment-progress">
            <div className="progress-bar" role="progressbar" aria-valuenow={pct} aria-valuemin={0} aria-valuemax={100}>
              <div style={{ width: `${progress?.state === 'Completed' ? 100 : pct}%` }} />
            </div>
            <span className="muted tabular">
              {progress?.state === 'Completed' ? 'Verified' : `${pct}%`}
            </span>
          </div>
        )}
      </div>

      <button
        type="button"
        className="icon-button"
        aria-label={`Download ${attachment.filename}`}
        title={isOffline ? 'Queued until sender returns' : 'Download'}
        onClick={() => onDownload(attachment.blob_hash, attachment.filename)}
      >
        <Download size={14} />
      </button>
    </div>
  );
});
AttachmentCard.displayName = 'AttachmentCard';
