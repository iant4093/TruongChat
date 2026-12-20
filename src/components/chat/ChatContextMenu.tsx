import React, { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';

export type ChatContextMenuEntry =
  | {
      type?: 'item';
      label: string;
      icon?: React.ReactNode;
      danger?: boolean;
      disabled?: boolean;
      onSelect: (event?: { shiftKey: boolean }) => void | Promise<void>;
    }
  | { type: 'separator' };

export const ChatContextMenu: React.FC<{
  x: number;
  y: number;
  items: ChatContextMenuEntry[];
  label?: string;
  onClose: () => void;
}> = ({ x, y, items, label = 'Context menu', onClose }) => {
  const listRef = useRef<HTMLUListElement>(null);
  const [highlight, setHighlight] = useState(-1);

  useLayoutEffect(() => {
    const list = listRef.current;
    if (!list) return;
    const rect = list.getBoundingClientRect();
    const clampedX = Math.max(4, Math.min(x, window.innerWidth - rect.width - 4));
    const clampedY = Math.max(4, Math.min(y, window.innerHeight - rect.height - 4));
    list.style.left = `${clampedX}px`;
    list.style.top = `${clampedY}px`;
    list.focus();
  }, [x, y]);

  useEffect(() => {
    const token = pushEscapeLayer();
    const onPointerDown = (e: PointerEvent) => {
      if (!listRef.current?.contains(e.target as Node)) onClose();
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('keydown', onKeyDown, true);
    window.addEventListener('blur', onClose);
    window.addEventListener('resize', onClose);
    document.addEventListener('scroll', onClose, true);
    return () => {
      window.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('keydown', onKeyDown, true);
      window.removeEventListener('blur', onClose);
      window.removeEventListener('resize', onClose);
      document.removeEventListener('scroll', onClose, true);
      popEscapeLayer(token);
    };
  }, [onClose]);

  const enabledIndices = items
    .map((entry, idx) => (entry.type !== 'separator' && !entry.disabled ? idx : -1))
    .filter((idx) => idx >= 0);

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (['ArrowDown', 'ArrowUp', 'Enter', ' '].includes(e.key)) {
      e.stopPropagation();
    }
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      if (enabledIndices.length === 0) return;
      const at = enabledIndices.indexOf(highlight);
      const step = e.key === 'ArrowDown' ? 1 : -1;
      setHighlight(enabledIndices[(at + step + enabledIndices.length) % enabledIndices.length]);
    }
    if ((e.key === 'Enter' || e.key === ' ') && highlight >= 0) {
      e.preventDefault();
      const entry = items[highlight];
      if (entry && entry.type !== 'separator' && !entry.disabled) {
        onClose();
        void entry.onSelect();
      }
    }
  };

  return (
    <ul
      ref={listRef}
      role="menu"
      aria-label={label}
      tabIndex={-1}
      className="dropdown-menu context-menu chat-context-menu"
      style={{ left: x, top: y }}
      onKeyDown={handleKeyDown}
    >
      {items.map((entry, idx) => {
        if (entry.type === 'separator') {
          return <li key={`sep-${idx}`} role="separator" className="context-menu-separator" />;
        }
        return (
          <li
            key={`${idx}-${entry.label}`}
            role="menuitem"
            aria-disabled={entry.disabled || undefined}
            className={[
              idx === highlight ? 'is-highlighted' : '',
              entry.disabled ? 'is-disabled' : '',
              entry.danger ? 'is-danger' : '',
            ]
              .filter(Boolean)
              .join(' ')}
            onMouseEnter={() => setHighlight(entry.disabled ? -1 : idx)}
            onClick={(e) => {
              if (entry.disabled) return;
              const shiftKey = e.shiftKey;
              onClose();
              void entry.onSelect({ shiftKey });
            }}
          >
            <span className="context-menu-label">
              {entry.icon}
              <span>{entry.label}</span>
            </span>
          </li>
        );
      })}
    </ul>
  );
};
