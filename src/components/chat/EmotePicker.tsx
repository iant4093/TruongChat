import React from 'react';
import type { CustomEmote } from '../../types/ipc';

const QUICK_UNICODE = [
  '👍', '🔥', '🚀', '✅', '👀', '❤️', '😂', '🎉',
  '🎧', '🎬', '💡', '⚡', '🛠️', '🙏', '👏', '🍿',
];

export const EmotePicker: React.FC<{
  customEmotes: CustomEmote[];
  onPick: (value: string, emoteId: string | null) => void;
  onClose: () => void;
}> = ({ customEmotes, onPick, onClose }) => {
  return (
    <div className="chat-emote-picker" role="dialog" aria-label="Emote picker">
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
