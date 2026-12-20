import React from 'react';
import type { UserStatus } from '../../types/ipc';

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

export const Avatar: React.FC<{
  name: string;
  size?: 'xs' | 'sm' | 'md' | 'lg';
  status?: UserStatus;
  speaking?: boolean;
  square?: boolean;
}> = ({ name, size = 'md', status, speaking = false, square = false }) => {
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
      aria-hidden="true"
    >
      <span className="chat-avatar-initials">{initialsFor(name)}</span>
      {status && <span className={`chat-status-dot ${statusClass(status)}`} />}
    </span>
  );
};
