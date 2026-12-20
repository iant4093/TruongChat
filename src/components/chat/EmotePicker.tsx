import React, { useEffect, useRef } from 'react';
import type { CustomEmote } from '../../types/ipc';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';

const QUICK_UNICODE = [
  '👍', '🔥', '🚀', '✅', '👀', '❤️', '😂', '🎉',
  '🎧', '🎬', '💡', '⚡', '🛠️', '🙏', '👏', '🍿',
];

export const STANDARD_EMOJI_SHORTCODES: ReadonlyArray<{ name: string; emoji: string }> = [
  { name: 'thumbsup', emoji: '👍' },
  { name: 'fire', emoji: '🔥' },
  { name: 'rocket', emoji: '🚀' },
  { name: 'check', emoji: '✅' },
  { name: 'eyes', emoji: '👀' },
  { name: 'heart', emoji: '❤️' },
  { name: 'joy', emoji: '😂' },
  { name: 'laugh', emoji: '😂' },
  { name: 'tada', emoji: '🎉' },
  { name: 'party', emoji: '🎉' },
  { name: 'headphones', emoji: '🎧' },
  { name: 'movie', emoji: '🎬' },
  { name: 'bulb', emoji: '💡' },
  { name: 'zap', emoji: '⚡' },
  { name: 'tools', emoji: '🛠️' },
  { name: 'pray', emoji: '🙏' },
  { name: 'clap', emoji: '👏' },
  { name: 'popcorn', emoji: '🍿' },
  { name: 'smile', emoji: '😄' },
  { name: 'wave', emoji: '👋' },
  { name: 'thinking', emoji: '🤔' },
  { name: 'hundred', emoji: '💯' },
  { name: 'star', emoji: '⭐' },
  { name: 'sparkles', emoji: '✨' },
];

export const EmotePicker: React.FC<{
  customEmotes: CustomEmote[];
  onPick: (value: string, emoteId: string | null) => void;
  onClose: () => void;
}> = ({ customEmotes, onPick, onClose }) => {
  const ref = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const token = pushEscapeLayer();
    const onDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) {
        onClose();
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
    };
  }, [onClose]);

  return (
    <div ref={ref} className="chat-emote-picker" role="dialog" aria-label="Emote picker">
      <div className="chat-emote-section-title">Standard</div>
      <div className="chat-emote-grid">
        {QUICK_UNICODE.map((emoji) => (
          <button
            key={emoji}
            type="button"
            className="chat-emote-cell"
            aria-label={`React ${emoji}`}
            onClick={() => {
              onPick(emoji, null);
              onClose();
            }}
          >
            {emoji}
          </button>
        ))}
      </div>

      {customEmotes.length > 0 && (
        <>
          <div className="chat-emote-section-title">Group Emotes</div>
          <div className="chat-emote-custom-list">
            {customEmotes.map((emote) => (
              <button
                key={emote.id}
                type="button"
                className="chat-emote-custom-chip"
                onClick={() => {
                  onPick(`:${emote.name}:`, emote.id);
                  onClose();
                }}
              >
                <span>:{emote.name}:</span>
                {emote.animated && <span className="chat-emote-anim-tag">GIF</span>}
              </button>
            ))}
          </div>
        </>
      )}
    </div>
  );
};
