import React, { useState } from 'react';
import type { BlobHash, UserStatus } from '../../types/ipc';

function initialsFor(name: string): string {
  const parts = name.trim().split(/\s+/).filter(Boolean);
  if (parts.length === 0) return '?';
  if (parts.length === 1) return parts[0].slice(0, 2).toUpperCase();
  return `${parts[0][0]}${parts[parts.length - 1][0]}`.toUpperCase();
}

function statusClass(status?: UserStatus): string {
  switch (status) {
    case 'Online':
      return 'is-online';
    case 'Idle':
      return 'is-idle';
    case 'DoNotDisturb':
      return 'is-dnd';
    default:
      return 'is-offline';
  }
}

/**
 * Only allows safe local raster image URLs (animated WebP/GIF/PNG/JPEG) or data:image raster URLs.
 * Explicitly rejects `image/svg+xml` and non-image schemes to guarantee zero SVG/script injection.
 */
export function isSafeRasterMediaUrl(url: string | null | undefined): url is string {
  if (!url) return false;
  const trimmed = url.trim();
  if (/^data:image\/(?:webp|gif|png|jpeg|avif);base64,/i.test(trimmed)) return true;
  if (/^blob:/i.test(trimmed)) return true;
  if (/^https?:\/\/127\.0\.0\.1(?::\d+)?\//i.test(trimmed)) return true;
  if (/^asset:\/\//i.test(trimmed)) return true;
  return false;
}

export const Avatar: React.FC<{
  name: string;
  size?: 'xs' | 'sm' | 'md' | 'lg';
  status?: UserStatus;
  speaking?: boolean;
  square?: boolean;
  avatarBlob?: BlobHash | null;
  avatarUrl?: string | null;
}> = ({ name, size = 'md', status, speaking = false, square = false, avatarBlob, avatarUrl }) => {
  const [imgFailed, setImgFailed] = useState(false);
  const safeSrc = isSafeRasterMediaUrl(avatarUrl) ? avatarUrl : null;
  const showImage = safeSrc !== null && !imgFailed;

  return (
    <span
      className={[
        'chat-avatar',
        `chat-avatar-${size}`,
        speaking ? 'is-speaking' : '',
        square ? 'is-square' : '',
      ]
        .filter(Boolean)
        .join(' ')}
      data-avatar-blob={avatarBlob ?? undefined}
      aria-hidden={showImage ? undefined : true}
    >
      {showImage ? (
        <img
          src={safeSrc}
          alt={name}
          className="chat-avatar-img"
          decoding="async"
          loading="lazy"
          onError={() => setImgFailed(true)}
        />
      ) : (
        <span className="chat-avatar-initials">{initialsFor(name)}</span>
      )}
      {status && <span className={`chat-status-dot ${statusClass(status)}`} />}
    </span>
  );
};

export const ProfileBanner: React.FC<{
  name: string;
  bannerBlob?: BlobHash | null;
  bannerUrl?: string | null;
}> = ({ name, bannerBlob, bannerUrl }) => {
  const [imgFailed, setImgFailed] = useState(false);
  const safeSrc = isSafeRasterMediaUrl(bannerUrl) ? bannerUrl : null;

  if (!safeSrc || imgFailed) return null;

  return (
    <div className="chat-profile-banner" data-banner-blob={bannerBlob ?? undefined}>
      <img
        src={safeSrc}
        alt={`${name}'s profile banner`}
        className="chat-profile-banner-img"
        decoding="async"
        loading="lazy"
        onError={() => setImgFailed(true)}
      />
    </div>
  );
};
