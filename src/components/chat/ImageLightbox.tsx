import React, { useEffect } from 'react';
import { Download, X } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { isSafeRasterMediaUrl } from './Avatar';

export const ImageLightbox: React.FC<{
  src: string | null;
  filename?: string;
  onDownload?: () => void;
  onClose: () => void;
}> = ({ src, filename, onDownload, onClose }) => {
  const isSvg =
    Boolean(filename && /\.svgz?$/i.test(filename.trim())) ||
    Boolean(src && /\.svgz?(?:[?#]|$)/i.test(src.trim()));
  const safeSrc = !isSvg && isSafeRasterMediaUrl(src) ? src : null;

  useEffect(() => {
    if (!safeSrc) return;
    const token = pushEscapeLayer();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
    };
  }, [safeSrc, onClose]);

  if (!safeSrc) return null;

  return (
    <div
      className="chat-lightbox-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label={filename ? `Image preview: ${filename}` : 'Image preview'}
      onClick={onClose}
    >
      <div className="chat-lightbox-toolbar" onClick={(e) => e.stopPropagation()}>
        {filename && <span className="chat-lightbox-filename">{filename}</span>}
        <div className="row" style={{ gap: 6 }}>
          {onDownload && (
            <button
              type="button"
              className="icon-button chat-lightbox-btn"
              aria-label="Download image"
              title="Download"
              onClick={onDownload}
            >
              <Download size={16} />
            </button>
          )}
          <button
            type="button"
            className="icon-button chat-lightbox-btn"
            aria-label="Close image preview"
            title="Close (Esc)"
            onClick={onClose}
          >
            <X size={18} />
          </button>
        </div>
      </div>

      <img
        src={safeSrc}
        alt={filename ?? 'Image attachment'}
        className="chat-lightbox-img"
        decoding="async"
        onClick={(e) => e.stopPropagation()}
      />
    </div>
  );
};
