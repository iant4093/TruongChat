import React, { useEffect, useState } from 'react';
import { LogIn, Music2, Plus, Volume2, X } from 'lucide-react';
import { useChatStore } from '../../store/useChatStore';
import { toast } from '../../store/feedback';

const EMPTY_CLIPS: never[] = [];

export const SoundboardPopover: React.FC<{
  groupId: string;
  onClose: () => void;
}> = ({ groupId, onClose }) => {
  const clips = useChatStore((s) => s.soundboardClipsByGroup[groupId] ?? EMPTY_CLIPS);
  const lastSoundboardEvent = useChatStore((s) => s.lastSoundboardEvent);
  const loadSoundboardClips = useChatStore((s) => s.loadSoundboardClips);
  const playSoundboardClip = useChatStore((s) => s.playSoundboardClip);
  const addSoundboardClip = useChatStore((s) => s.addSoundboardClip);

  const [adding, setAdding] = useState(false);
  const [clipName, setClipName] = useState('');
  const [clipPath, setClipPath] = useState('');
  const [isJoinSound, setIsJoinSound] = useState(false);

  useEffect(() => {
    void loadSoundboardClips(groupId);
  }, [groupId, loadSoundboardClips]);

  const handleAdd = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!clipName.trim()) {
      toast.error('Enter a clip name.');
      return;
    }
    const filePath = clipPath.trim() || `${clipName.trim().toLowerCase().replace(/\s+/g, '-')}.wav`;
    await addSoundboardClip(groupId, clipName.trim(), filePath, isJoinSound);
    setClipName('');
    setClipPath('');
    setIsJoinSound(false);
    setAdding(false);
    toast.success(`Added “${clipName.trim()}” to soundboard`);
  };

  return (
    <div
      className="panel chat-soundboard-popover"
      role="dialog"
      aria-label="Soundboard"
      onClick={(e) => e.stopPropagation()}
    >
      <div className="chat-soundboard-header">
        <span className="row" style={{ gap: 6 }}>
          <Music2 size={14} />
          <strong>Soundboard</strong>
        </span>
        <div className="row" style={{ gap: 4 }}>
          <button
            type="button"
            className="icon-button"
            aria-label="Add soundboard clip"
            title="Add clip"
            onClick={() => setAdding((v) => !v)}
          >
            <Plus size={14} />
          </button>
          <button
            type="button"
            className="icon-button"
            aria-label="Close soundboard"
            onClick={onClose}
          >
            <X size={14} />
          </button>
        </div>
      </div>

      {adding && (
        <form className="chat-soundboard-form" onSubmit={(e) => void handleAdd(e)}>
          <input
            type="text"
            className="text-input"
            aria-label="Clip name"
            placeholder="Clip name (e.g. Airhorn)"
            value={clipName}
            onChange={(e) => setClipName(e.target.value)}
          />
          <input
            type="text"
            className="text-input mono"
            aria-label="Clip file path"
            placeholder="/path/to/sound.wav"
            value={clipPath}
            onChange={(e) => setClipPath(e.target.value)}
          />
          <label className="chat-soundboard-check">
            <input
              type="checkbox"
              checked={isJoinSound}
              onChange={(e) => setIsJoinSound(e.target.checked)}
            />
            <span>Set as VC Join Sound</span>
          </label>
          <button type="submit" className="button button-primary">
            Add Clip
          </button>
        </form>
      )}

      <div className="chat-soundboard-list">
        {clips.length === 0 ? (
          <div className="muted chat-soundboard-empty">
            No soundboard clips yet. Click + to upload a short sound or VC join chime.
          </div>
        ) : (
          clips.map((clip) => {
            const recentlyPlayed =
              lastSoundboardEvent?.group_id === groupId &&
              lastSoundboardEvent.clip_id === clip.id;
            return (
              <button
                key={clip.id}
                type="button"
                className={`chat-soundboard-tile${recentlyPlayed ? ' is-playing' : ''}`}
                aria-label={`Play ${clip.name}`}
                onClick={() => void playSoundboardClip(groupId, clip.id)}
              >
                <div className="chat-soundboard-tile-top">
                  <Volume2 size={13} />
                  <span className="chat-soundboard-tile-name" title={clip.name}>
                    {clip.name}
                  </span>
                </div>
                <div className="chat-soundboard-tile-meta muted tabular">
                  <span>{(clip.duration_ms / 1000).toFixed(1)}s</span>
                  {clip.is_join_sound && (
                    <span className="badge badge-ok" title="VC Join Sound">
                      <LogIn size={9} /> Join
                    </span>
                  )}
                </div>
              </button>
            );
          })
        )}
      </div>
    </div>
  );
};
