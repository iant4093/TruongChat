import React, { useEffect } from 'react';
import { Keyboard, X } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';

const isMac = typeof navigator !== 'undefined' && /Mac/.test(navigator.platform);
const MOD = isMac ? '⌘' : 'Ctrl';

interface ShortcutEntry {
  keys: readonly string[];
  label: string;
}

const SHORTCUTS: ReadonlyArray<ShortcutEntry> = [
  { keys: [MOD, '/'], label: 'Keyboard shortcuts' },
  { keys: [MOD, 'K'], label: 'Quick Switcher' },
  { keys: [MOD, 'F'], label: 'Search messages' },
  { keys: [isMac ? '⌥' : 'Alt', '↑ / ↓'], label: 'Previous / next text channel' },
  { keys: [isMac ? '⌥' : 'Alt', 'Shift', '↑ / ↓'], label: 'Previous / next unread channel' },
  { keys: [MOD, ','], label: 'Open Settings' },
  { keys: ['↑'], label: 'Edit last message' },
  { keys: ['Shift', 'Esc'], label: 'Mark group as read' },
  { keys: [MOD, 'Shift', 'M'], label: 'Toggle mute' },
  { keys: [MOD, 'Shift', 'D'], label: 'Toggle deafen' },
  { keys: [MOD, 'Shift', 'L'], label: 'Lock app' },
  { keys: ['Shift', 'Click'], label: 'Instant delete message' },
];

export interface ShortcutsModalProps {
  open: boolean;
  onClose: () => void;
}

export const ShortcutsModal: React.FC<ShortcutsModalProps> = ({ open, onClose }) => {
  useEffect(() => {
    if (!open) return;
    const prevFocused =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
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
      if (prevFocused && prevFocused.isConnected) {
        prevFocused.focus();
      }
    };
  }, [open, onClose]);

  if (!open) return null;

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div
        className="panel chat-modal chat-shortcuts-modal"
        role="dialog"
        aria-modal="true"
        aria-label="Keyboard Shortcuts"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="chat-modal-header">
          <div className="row" style={{ gap: 8 }}>
            <Keyboard size={16} />
            <h3>Keyboard Shortcuts</h3>
          </div>
          <button
            type="button"
            className="icon-button"
            aria-label="Close keyboard shortcuts"
            onClick={onClose}
          >
            <X size={16} />
          </button>
        </div>

        <div className="chat-shortcuts-grid">
          {SHORTCUTS.map((entry) => (
            <div key={entry.label} className="chat-shortcut-row">
              <span className="chat-shortcut-label">{entry.label}</span>
              <span className="chat-shortcut-keys" aria-hidden="true">
                {entry.keys.map((key, idx) => (
                  <React.Fragment key={`${entry.label}-${key}`}>
                    {idx > 0 && <span className="chat-shortcut-plus">+</span>}
                    <kbd className="chat-kbd">{key}</kbd>
                  </React.Fragment>
                ))}
              </span>
            </div>
          ))}
        </div>

        <div className="chat-shortcuts-footer muted">
          <span>
            Search supports <kbd className="chat-kbd">from:Name</kbd>{' '}
            <kbd className="chat-kbd">has:file</kbd>{' '}
            <kbd className="chat-kbd">has:link</kbd>
          </span>
        </div>
      </div>
    </div>
  );
};
