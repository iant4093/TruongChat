import React, { useRef, useState } from 'react';
import {
  Activity,
  ExternalLink,
  Eye,
  EyeOff,
  HeadphoneOff,
  Maximize2,
  MicOff,
  Minimize2,
  Monitor,
  Volume2,
} from 'lucide-react';
import { useChatStore } from '../../store/useChatStore';
import { Avatar } from './Avatar';

export const VoiceStage: React.FC = () => {
  const stageContainerRef = useRef<HTMLDivElement>(null);
  const [isFullscreen, setIsFullscreen] = useState(false);

  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const voiceByGroup = useChatStore((s) => s.voiceByGroup);
  const metricsByGroup = useChatStore((s) => s.metricsByGroup);
  const videoPrefs = useChatStore((s) => s.videoPrefs);
  const statsForNerds = useChatStore((s) => s.statsForNerds);
  const streamVolume = useChatStore((s) => s.streamVolume);
  const watchingStreamPeerId = useChatStore((s) => s.watchingStreamPeerId);

  const setStatsForNerds = useChatStore((s) => s.setStatsForNerds);
  const setStreamVolume = useChatStore((s) => s.setStreamVolume);
  const setWatchingStreamPeerId = useChatStore((s) => s.setWatchingStreamPeerId);

  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];
  const voiceChannel =
    channels.find((c) => c.id === activeChannelId && c.kind === 'Voice') ??
    channels.find((c) => c.kind === 'Voice');
  const members = activeGroupId ? (membersByGroup[activeGroupId] ?? []) : [];
  const voiceSnaps = activeGroupId ? (voiceByGroup[activeGroupId] ?? []) : [];
  const metrics = activeGroupId ? (metricsByGroup[activeGroupId] ?? []) : [];

  const snapshot = voiceChannel
    ? voiceSnaps.find((v) => v.channel_id === voiceChannel.id)
    : undefined;
  const participants = snapshot?.participants ?? [];
  const sharerId = snapshot?.active_screen_sharer ?? null;
  const isWatching = sharerId !== null && watchingStreamPeerId === sharerId;

  const memberName = (peerId: string) =>
    members.find((m) => m.peer_id === peerId)?.profile.display_name ?? peerId.slice(0, 8);
  const sharerEntry = participants.find((p) => p.peer_id === sharerId);
  const sharerMetrics = sharerId ? metrics.find((m) => m.peer_id === sharerId) : undefined;

  const toggleFullscreen = () => {
    const el = stageContainerRef.current;
    if (!el) return;
    if (!document.fullscreenElement) {
      void el.requestFullscreen?.().then(() => setIsFullscreen(true)).catch(() => {});
    } else {
      void document.exitFullscreen?.().then(() => setIsFullscreen(false)).catch(() => {});
    }
  };

  return (
    <section ref={stageContainerRef} className="chat-voice-stage" aria-label="Voice and screen share stage">
      {/* Screen-share viewport container ready for Phase 3 WebCodecs OffscreenCanvas */}
      <div className="chat-stream-viewport">
        <canvas
          className="chat-stream-canvas"
          data-role="webcodecs-canvas"
          aria-label="4K60 screen share canvas"
        />

        {sharerId ? (
          <div className="chat-stream-overlay">
            <div className="chat-stream-top-bar">
              <div className="row">
                <span className="chat-live-badge">LIVE 4K60</span>
                <span className="chat-stream-sharer-name">
                  {memberName(sharerId)}&apos;s screen
                </span>
                <span className="muted tabular">
                  {sharerEntry?.screen_resolution ?? '3840x2160'} · {sharerEntry?.screen_fps ?? 60} fps
                </span>
              </div>

              <div className="row">
                <button
                  type="button"
                  className="button button-quiet"
                  aria-pressed={statsForNerds}
                  onClick={() => setStatsForNerds(!statsForNerds)}
                >
                  <Activity size={13} />
                  <span>Stats for Nerds</span>
                </button>
                <button
                  type="button"
                  className="button"
                  onClick={() => setWatchingStreamPeerId(isWatching ? null : sharerId)}
                >
                  {isWatching ? <EyeOff size={13} /> : <Eye size={13} />}
                  <span>{isWatching ? 'Stop Watching' : 'Watch Stream'}</span>
                </button>
                <button
                  type="button"
                  className="icon-button"
                  aria-label="Pop out stream"
                  title="Pop out (Phase 3)"
                  onClick={() => setWatchingStreamPeerId(sharerId)}
                >
                  <ExternalLink size={14} />
                </button>
                <button
                  type="button"
                  className="icon-button"
                  aria-label={isFullscreen ? 'Exit fullscreen' : 'Fullscreen stream'}
                  onClick={toggleFullscreen}
                >
                  {isFullscreen ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
                </button>
              </div>
            </div>

            {!isWatching && (
              <div className="chat-stream-center-cta">
                <Monitor size={30} />
                <div className="chat-stream-cta-title">
                  {memberName(sharerId)} is sharing in {sharerEntry?.screen_resolution ?? '4K'} @{' '}
                  {sharerEntry?.screen_fps ?? 60}fps
                </div>
                <button
                  type="button"
                  className="button button-primary"
                  onClick={() => setWatchingStreamPeerId(sharerId)}
                >
                  Watch Stream
                </button>
              </div>
            )}

            {isWatching && (
              <div className="chat-stream-center-cta is-watching">
                <span className="badge badge-info">
                  WebCodecs zero-copy surface ready · {videoPrefs.codec.toUpperCase()}
                </span>
                <span className="muted">
                  Awaiting Phase 3 loopback NAL stream ({snapshot?.loopback_ws_url ?? 'standby'})
                </span>
              </div>
            )}

            {statsForNerds && (
              <div className="chat-stats-hud mono" role="region" aria-label="Stats for Nerds">
                <div><span>Codec</span><strong>{videoPrefs.codec.toUpperCase()}</strong></div>
                <div><span>Resolution</span><strong>{sharerEntry?.screen_resolution ?? '3840x2160'} @ {sharerEntry?.screen_fps ?? 60}fps</strong></div>
                <div><span>Bitrate</span><strong>{((sharerMetrics?.video_bitrate_kbps ?? 18400) / 1000).toFixed(1)} Mbps</strong></div>
                <div><span>Relay hop</span><strong>{sharerMetrics?.direct === false ? '1 (Relayed)' : '0 (Direct P2P)'}</strong></div>
                <div><span>Packet loss</span><strong>{(sharerMetrics?.packet_loss_pct ?? 0).toFixed(2)}%</strong></div>
                <div><span>RTT / Jitter</span><strong>{sharerMetrics?.rtt_ms ?? 14} ms / 1.8 ms</strong></div>
              </div>
            )}

            <div className="chat-stream-bottom-bar">
              <div className="chat-stream-volume">
                <Volume2 size={14} />
                <input
                  type="range"
                  min={0}
                  max={200}
                  value={streamVolume}
                  aria-label="Stream volume"
                  onChange={(e) => setStreamVolume(Number(e.target.value))}
                />
                <span className="tabular muted">{streamVolume}%</span>
              </div>
            </div>
          </div>
        ) : (
          <div className="chat-stream-empty">
            <Monitor size={28} />
            <div>{voiceChannel ? voiceChannel.name : 'Voice Stage'}</div>
            <div className="muted">
              No active screen share. Click &ldquo;Share screen&rdquo; in the dock to broadcast 4K60.
            </div>
          </div>
        )}
      </div>

      {/* Compact participant grid */}
      <div className="chat-participant-grid" aria-label="Voice participants">
        {participants.length === 0 ? (
          <div className="muted chat-participants-empty">
            Click a Voice Room in the sidebar to join.
          </div>
        ) : (
          participants.map((p) => (
            <div
              key={p.peer_id}
              className={`chat-participant-tile${p.speaking ? ' is-speaking' : ''}`}
            >
              <Avatar name={memberName(p.peer_id)} size="lg" speaking={p.speaking} />
              <div className="chat-participant-name">{memberName(p.peer_id)}</div>
              <div className="chat-participant-flags">
                {p.screen_sharing && <span className="chat-live-badge">LIVE</span>}
                {p.deafened ? (
                  <HeadphoneOff size={12} className="muted" />
                ) : p.muted ? (
                  <MicOff size={12} className="muted" />
                ) : null}
              </div>
            </div>
          ))
        )}
      </div>
    </section>
  );
};
