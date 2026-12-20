import React, { useEffect, useMemo, useState } from 'react';
import { AppWindow, Monitor, Sparkles, Volume2, X } from 'lucide-react';
import type { CaptureSourceInfo, CaptureSourceKind, VideoCodec } from '../../types/ipc';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { daemonRequest, hasVariant } from '../../lib/daemonClient';
import { useChatStore } from '../../store/useChatStore';
import { SegmentedControl, ToggleRow } from '../ui';
import { toast } from '../../store/feedback';

const KIND_FILTERS: ReadonlyArray<readonly ['All' | CaptureSourceKind, string]> = [
  ['All', 'All'],
  ['Display', 'Displays'],
  ['Window', 'Windows'],
  ['Application', 'Apps'],
];

const CODEC_OPTIONS: ReadonlyArray<readonly [VideoCodec, string]> = [
  ['Av1', 'AV1'],
  ['Hevc', 'HEVC'],
  ['H264', 'H.264'],
];

const FPS_OPTIONS: ReadonlyArray<readonly ['30' | '60', string]> = [
  ['30', '30 FPS'],
  ['60', '60 FPS'],
];

export const ScreenShareModal: React.FC<{
  open: boolean;
  onClose: () => void;
}> = ({ open, onClose }) => {
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const joinedVoiceGroupId = useChatStore((s) => s.joinedVoiceGroupId);
  const joinedVoiceChannelId = useChatStore((s) => s.joinedVoiceChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const videoPrefs = useChatStore((s) => s.videoPrefs);
  const startScreenShareWithConfig = useChatStore((s) => s.startScreenShareWithConfig);

  const [sources, setSources] = useState<CaptureSourceInfo[]>([]);
  const [loading, setLoading] = useState(false);
  const [filter, setFilter] = useState<'All' | CaptureSourceKind>('All');
  const [selectedSourceId, setSelectedSourceId] = useState<string>('');
  const [includeAppAudio, setIncludeAppAudio] = useState(true);
  const [hdrToSdr, setHdrToSdr] = useState(videoPrefs.hdrToSdr);
  const [preferredCodec, setPreferredCodec] = useState<VideoCodec>(
    videoPrefs.codec === 'av1' ? 'Av1' : videoPrefs.codec === 'hevc' ? 'Hevc' : 'H264',
  );
  const [targetFps, setTargetFps] = useState<'30' | '60'>(videoPrefs.fps === 30 ? '30' : '60');
  const [bitrateMbps, setBitrateMbps] = useState(
    Math.min(50, Math.max(4, Math.round(videoPrefs.maxBitrateKbps / 1000))),
  );
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (!open) return;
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
  }, [open, onClose]);

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    setLoading(true);
    void daemonRequest('ListCaptureSources')
      .then((res) => {
        if (cancelled) return;
        const list = hasVariant(res, 'CaptureSources') ? res.CaptureSources : [];
        setSources(list);
        if (list.length > 0) {
          setSelectedSourceId((prev) =>
            list.some((s) => s.id === prev) ? prev : list[0].id,
          );
        }
      })
      .catch(() => {
        if (!cancelled) setSources([]);
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [open]);

  const filteredSources = useMemo(
    () => (filter === 'All' ? sources : sources.filter((s) => s.kind === filter)),
    [filter, sources],
  );

  if (!open) return null;

  const selectedSource = sources.find((s) => s.id === selectedSourceId) ?? filteredSources[0];

  const resolveVoiceTarget = (): { groupId: string; channelId: string } | null => {
    if (joinedVoiceGroupId && joinedVoiceChannelId) {
      return { groupId: joinedVoiceGroupId, channelId: joinedVoiceChannelId };
    }
    if (!activeGroupId) return null;
    const channels = channelsByGroup[activeGroupId] ?? [];
    const activeVoice = channels.find((c) => c.id === activeChannelId && c.kind === 'Voice');
    const fallbackVoice = channels.find((c) => c.kind === 'Voice');
    const target = activeVoice ?? fallbackVoice;
    return target ? { groupId: activeGroupId, channelId: target.id } : null;
  };

  const handleStart = async () => {
    const voiceTarget = resolveVoiceTarget();
    if (!voiceTarget) {
      toast.error('Join or create a Voice Room before sharing your screen.');
      return;
    }
    const sourceId = selectedSource?.id || 'primary-display';
    setSubmitting(true);
    const result = await startScreenShareWithConfig(
      voiceTarget.groupId,
      voiceTarget.channelId,
      {
        source_id: sourceId,
        include_app_audio: includeAppAudio,
        target_fps: Number(targetFps),
        max_bitrate_kbps: bitrateMbps * 1000,
        preferred_codec: preferredCodec,
        hdr_to_sdr: hdrToSdr,
      },
    );
    setSubmitting(false);
    if (!result.ok) {
      toast.error(result.error ?? 'Failed to start screen share.');
      return;
    }
    onClose();
  };

  const iconForKind = (kind: CaptureSourceKind) => {
    if (kind === 'Display') return <Monitor size={18} />;
    if (kind === 'Application') return <Volume2 size={18} />;
    return <AppWindow size={18} />;
  };

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div
        className="panel chat-modal chat-modal-wide"
        role="dialog"
        aria-modal="true"
        aria-label="Share Screen"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="chat-modal-header">
          <div>
            <h3>Share Screen (4K60)</h3>
            <span className="muted" style={{ fontSize: 12 }}>
              Hardware-encoded zero-copy stream via P2P k=2 relay tree
            </span>
          </div>
          <button
            type="button"
            className="icon-button"
            aria-label="Close screen share picker"
            onClick={onClose}
          >
            <X size={16} />
          </button>
        </div>

        <div className="chat-modal-segment">
          <SegmentedControl
            value={filter}
            options={KIND_FILTERS}
            onChange={(next) => setFilter(next)}
          />
        </div>

        <div className="chat-capture-grid" role="listbox" aria-label="Capture sources">
          {loading ? (
            <div className="muted chat-capture-empty">Enumerating displays and windows…</div>
          ) : filteredSources.length === 0 ? (
            <div className="muted chat-capture-empty">
              No capture sources reported by the daemon. You can still start with the primary
              display fallback.
            </div>
          ) : (
            filteredSources.map((src) => {
              const selected = selectedSource?.id === src.id;
              return (
                <button
                  key={src.id}
                  type="button"
                  role="option"
                  aria-selected={selected}
                  className={`chat-capture-card${selected ? ' is-selected' : ''}`}
                  onClick={() => setSelectedSourceId(src.id)}
                >
                  <div className="chat-capture-thumb">
                    {iconForKind(src.kind)}
                    {src.is_hdr && (
                      <span className="badge badge-warn chat-hdr-badge">
                        <Sparkles size={10} /> HDR
                      </span>
                    )}
                  </div>
                  <div className="chat-capture-meta">
                    <strong className="chat-capture-name" title={src.name}>
                      {src.name}
                    </strong>
                    <span className="muted tabular">
                      {src.kind} · {src.width}×{src.height}
                    </span>
                  </div>
                </button>
              );
            })
          )}
        </div>

        <div className="chat-share-options">
          <div className="chat-share-options-grid">
            <div className="settings-field">
              <span>Preferred Codec</span>
              <SegmentedControl
                value={preferredCodec}
                options={CODEC_OPTIONS}
                onChange={(next) => setPreferredCodec(next)}
              />
            </div>

            <div className="settings-field">
              <span>Target Frame Rate</span>
              <SegmentedControl
                value={targetFps}
                options={FPS_OPTIONS}
                onChange={(next) => setTargetFps(next)}
              />
            </div>
          </div>

          <label className="settings-field" style={{ marginTop: 12 }}>
            <span>
              Max Bitrate:{' '}
              <strong className="tabular">{bitrateMbps} Mbps</strong>
            </span>
            <input
              type="range"
              aria-label="Max bitrate Mbps"
              min={4}
              max={50}
              step={1}
              value={bitrateMbps}
              onChange={(e) => setBitrateMbps(Number(e.target.value))}
            />
          </label>

          <div className="card" style={{ marginTop: 12 }}>
            <div className="card-body stack" style={{ gap: 10 }}>
              <ToggleRow
                label="Per-App System Audio"
                description="Capture isolated audio from the selected window/app without echo."
                checked={includeAppAudio}
                onChange={setIncludeAppAudio}
              />
              <ToggleRow
                label="HDR → SDR Tone Mapping"
                description="Map 10-bit HDR captures cleanly for viewers on SDR displays."
                checked={hdrToSdr}
                onChange={setHdrToSdr}
              />
            </div>
          </div>
        </div>

        <div className="row" style={{ justifyContent: 'flex-end', marginTop: 16, gap: 8 }}>
          <button type="button" className="button button-quiet" onClick={onClose}>
            Cancel
          </button>
          <button
            type="button"
            className="button button-primary"
            disabled={submitting}
            onClick={() => void handleStart()}
          >
            {submitting ? 'Starting…' : 'Start Sharing'}
          </button>
        </div>
      </div>
    </div>
  );
};
