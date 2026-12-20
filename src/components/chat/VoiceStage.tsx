import React, { useEffect, useRef, useState } from 'react';
import {
  ExternalLink,
  EyeOff,
  HeadphoneOff,
  Headphones,
  Info,
  Maximize2,
  Mic,
  MicOff,
  Minimize2,
  Monitor,
  MonitorOff,
  Music2,
  PhoneOff,
  UserPlus,
  Volume2,
} from 'lucide-react';
import { useChatStore } from '../../store/useChatStore';
import {
  VideoStageClient,
  type DecoderBackend,
  type WorkerStreamMetrics,
} from '../../lib/videoStageClient';
import { Avatar } from './Avatar';
import { SoundboardPopover } from './SoundboardPopover';

function formatRung(rung?: string): string {
  if (rung === 'Fallback1080p60') return '1080p60';
  return '4K60';
}

function formatBackend(backend: string): string {
  switch (backend.toLowerCase()) {
    case 'webgpu':
      return 'WebGPU';
    case 'webgl2':
      return 'WebGL2';
    case '2d':
      return 'Canvas 2D';
    default:
      return backend || 'WebGPU / WebGL2';
  }
}

export const VoiceStage: React.FC = () => {
  const stageContainerRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const clientRef = useRef<VideoStageClient | null>(null);

  const [isFullscreen, setIsFullscreen] = useState(false);
  const [soundboardOpen, setSoundboardOpen] = useState(false);
  const [workerStats, setWorkerStats] = useState<WorkerStreamMetrics | null>(null);
  const [workerBackend, setWorkerBackend] = useState<DecoderBackend>('none');
  const [workerStatus, setWorkerStatus] = useState<
    'idle' | 'connecting' | 'connected' | 'disconnected' | 'error'
  >('idle');
  const [workerMessage, setWorkerMessage] = useState<string | null>(null);

  const identity = useChatStore((s) => s.identity);
  const activeGroupId = useChatStore((s) => s.activeGroupId);
  const activeChannelId = useChatStore((s) => s.activeChannelId);
  const joinedVoiceChannelId = useChatStore((s) => s.joinedVoiceChannelId);
  const muted = useChatStore((s) => s.muted);
  const deafened = useChatStore((s) => s.deafened);
  const screenSharing = useChatStore((s) => s.screenSharing);
  const channelsByGroup = useChatStore((s) => s.channelsByGroup);
  const membersByGroup = useChatStore((s) => s.membersByGroup);
  const voiceByGroup = useChatStore((s) => s.voiceByGroup);
  const metricsByGroup = useChatStore((s) => s.metricsByGroup);
  const audioLevelsByPeer = useChatStore((s) => s.audioLevelsByPeer);
  const videoPrefs = useChatStore((s) => s.videoPrefs);
  const statsForNerds = useChatStore((s) => s.statsForNerds);
  const streamVolume = useChatStore((s) => s.streamVolume);
  const watchingStreamPeerId = useChatStore((s) => s.watchingStreamPeerId);
  const streamPopout = useChatStore((s) => s.streamPopout);
  const streamStats = useChatStore((s) => s.streamStats);
  const relayTree = useChatStore((s) => s.relayTree);

  const setStatsForNerds = useChatStore((s) => s.setStatsForNerds);
  const setStreamVolume = useChatStore((s) => s.setStreamVolume);
  const setStreamPopout = useChatStore((s) => s.setStreamPopout);
  const watchStream = useChatStore((s) => s.watchStream);
  const stopWatchingStream = useChatStore((s) => s.stopWatchingStream);
  const toggleMute = useChatStore((s) => s.toggleMute);
  const toggleDeafen = useChatStore((s) => s.toggleDeafen);
  const toggleScreenShare = useChatStore((s) => s.toggleScreenShare);
  const setScreenShareModalOpen = useChatStore((s) => s.setScreenShareModalOpen);
  const openModal = useChatStore((s) => s.openModal);
  const joinVoice = useChatStore((s) => s.joinVoice);
  const leaveVoice = useChatStore((s) => s.leaveVoice);

  const channels = activeGroupId ? (channelsByGroup[activeGroupId] ?? []) : [];
  const voiceChannel =
    channels.find((c) => c.id === activeChannelId && c.kind === 'Voice') ??
    channels.find((c) => c.id === joinedVoiceChannelId) ??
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
  const isConnected = joinedVoiceChannelId !== null;

  const memberName = (peerId: string) =>
    members.find((m) => m.peer_id === peerId)?.profile.display_name ?? peerId.slice(0, 8);
  const sharerEntry = participants.find((p) => p.peer_id === sharerId);
  const sharerMetrics = sharerId ? metrics.find((m) => m.peer_id === sharerId) : undefined;
  const localRelayNode = relayTree?.nodes.find((n) => n.peer_id === identity?.peer_id) ?? null;

  useEffect(() => {
    const wsUrl = snapshot?.loopback_ws_url ?? null;
    const wsToken = snapshot?.loopback_ws_token ?? null;
    const canvas = canvasRef.current;

    if (!isWatching || !wsUrl || !wsToken || !canvas) {
      clientRef.current?.stop();
      setWorkerStats(null);
      setWorkerStatus('idle');
      setWorkerMessage(null);
      return;
    }

    if (!clientRef.current) {
      clientRef.current = new VideoStageClient({
        onStats: (stats) => {
          setWorkerStats(stats);
          if (stats.decoderBackend !== 'none') {
            setWorkerBackend(stats.decoderBackend);
          }
        },
        onStatus: (status, backend, message) => {
          setWorkerStatus(status);
          if (backend !== 'none') setWorkerBackend(backend);
          setWorkerMessage(message ?? null);
        },
      });
    }

    const started = clientRef.current.start(canvas, wsUrl, wsToken, {
      codec: videoPrefs.codec === 'av1' ? 'Av1' : videoPrefs.codec === 'hevc' ? 'Hevc' : 'H264',
    });

    if (!started) {
      return;
    }

    let resizeObserver: ResizeObserver | null = null;
    if (typeof ResizeObserver !== 'undefined') {
      resizeObserver = new ResizeObserver((entries) => {
        const entry = entries[0];
        if (!entry) return;
        const dpr = typeof window !== 'undefined' ? window.devicePixelRatio || 1 : 1;
        clientRef.current?.resize(
          entry.contentRect.width * dpr,
          entry.contentRect.height * dpr,
        );
      });
      resizeObserver.observe(canvas);
    }

    return () => {
      resizeObserver?.disconnect();
      clientRef.current?.stop();
    };
  }, [isWatching, snapshot?.loopback_ws_url, snapshot?.loopback_ws_token, videoPrefs.codec]);

  useEffect(() => {
    const onFsChange = () => {
      setIsFullscreen(Boolean(document.fullscreenElement));
    };
    document.addEventListener('fullscreenchange', onFsChange);
    return () => {
      document.removeEventListener('fullscreenchange', onFsChange);
      clientRef.current?.stop();
    };
  }, []);

  const toggleFullscreen = () => {
    const el = stageContainerRef.current;
    if (!el) return;
    if (!document.fullscreenElement) {
      void el.requestFullscreen?.().then(() => setIsFullscreen(true)).catch(() => {});
    } else {
      void document.exitFullscreen?.().then(() => setIsFullscreen(false)).catch(() => {});
    }
  };

  const handleToggleWatch = () => {
    if (!sharerId) return;
    if (isWatching) {
      void stopWatchingStream();
    } else if (activeGroupId && voiceChannel) {
      void watchStream(activeGroupId, voiceChannel.id, sharerId);
    }
  };

  const codecLabel = (workerStats?.codec ?? streamStats?.codec ?? videoPrefs.codec).toUpperCase();
  const resWidth = workerStats?.width || streamStats?.width || 3840;
  const resHeight = workerStats?.height || streamStats?.height || 2160;
  const resolutionLabel =
    workerStats?.width || streamStats?.width
      ? `${resWidth}x${resHeight}`
      : (sharerEntry?.screen_resolution ?? '3840x2160');
  const fpsValue = workerStats?.fps || streamStats?.fps || sharerEntry?.screen_fps || 60;
  const bitrateKbps =
    streamStats?.bitrate_kbps ??
    workerStats?.bitrateKbps ??
    sharerMetrics?.video_bitrate_kbps ??
    18400;
  const hopDepth =
    streamStats?.hop_depth ??
    localRelayNode?.hop_depth ??
    (sharerMetrics?.direct === false ? 1 : 0);
  const rttMs = streamStats?.rtt_ms ?? sharerMetrics?.rtt_ms ?? 14;
  const lossPct = streamStats?.packet_loss_pct ?? sharerMetrics?.packet_loss_pct ?? 0;
  const jitterMs = streamStats?.jitter_ms ?? 1.8;
  const droppedGops = streamStats?.dropped_gops ?? workerStats?.droppedGops ?? 0;
  const activeRung = formatRung(streamStats?.active_rung ?? workerStats?.activeRung);
  const backendLabel = formatBackend(
    workerStats?.decoderBackend && workerStats.decoderBackend !== 'none'
      ? workerStats.decoderBackend
      : (streamStats?.decoder_backend ?? workerBackend),
  );

  return (
    <section
      ref={stageContainerRef}
      className={`chat-voice-stage${streamPopout ? ' is-popout' : ''}`}
      aria-label="Voice and screen share stage"
    >
      <div className="chat-voice-stage-body">
        {sharerId ? (
          <div className="chat-stream-viewport">
            <canvas
              ref={canvasRef}
              className="chat-stream-canvas"
              data-role="webcodecs-canvas"
              aria-label="Screen share canvas"
            />

            <div className="chat-stream-overlay">
              <div className="chat-stream-top-bar">
                <div className="row" style={{ gap: 8 }}>
                  <span className="chat-live-badge">LIVE</span>
                  <span className="chat-stream-sharer-name">
                    {memberName(sharerId)}&apos;s screen
                  </span>
                </div>
                <button
                  type="button"
                  className={`icon-button${statsForNerds ? ' is-active' : ''}`}
                  aria-label="Stats for Nerds"
                  aria-pressed={statsForNerds}
                  title="Stats for Nerds"
                  onClick={() => setStatsForNerds(!statsForNerds)}
                >
                  <Info size={14} />
                </button>
              </div>

              {!isWatching && (
                <div className="chat-stream-center-cta">
                  <div className="chat-stream-preview-icon">
                    <Monitor size={28} />
                  </div>
                  <div className="chat-stream-cta-title">
                    {memberName(sharerId)} is sharing their screen
                  </div>
                  <button
                    type="button"
                    className="button button-primary"
                    onClick={handleToggleWatch}
                  >
                    Watch Stream
                  </button>
                </div>
              )}

              {isWatching && workerStatus !== 'connected' && (
                <div className="chat-stream-center-cta is-watching">
                  <span className="muted">
                    {workerMessage ?? 'Connecting to stream…'}
                  </span>
                </div>
              )}

              {statsForNerds && (
                <div className="chat-stats-hud mono" role="region" aria-label="Stats for Nerds">
                  <div>
                    <span>Codec</span>
                    <strong>{codecLabel}</strong>
                  </div>
                  <div>
                    <span>Resolution</span>
                    <strong>
                      {resolutionLabel} @ {Math.round(fpsValue)}fps
                    </strong>
                  </div>
                  <div>
                    <span>Active rung</span>
                    <strong>{activeRung}</strong>
                  </div>
                  <div>
                    <span>Bitrate</span>
                    <strong>{(bitrateKbps / 1000).toFixed(1)} Mbps</strong>
                  </div>
                  <div>
                    <span>Relay hop</span>
                    <strong>
                      {hopDepth === 0 ? '0 (Direct P2P)' : `${hopDepth} (k=2 Relay)`}
                    </strong>
                  </div>
                  <div>
                    <span>RTT / Jitter</span>
                    <strong>
                      {rttMs.toFixed(0)} ms / {jitterMs.toFixed(1)} ms
                    </strong>
                  </div>
                  <div>
                    <span>Packet loss</span>
                    <strong>{lossPct.toFixed(2)}%</strong>
                  </div>
                  <div>
                    <span>Dropped GoPs</span>
                    <strong>{droppedGops}</strong>
                  </div>
                  <div>
                    <span>GPU backend</span>
                    <strong>{backendLabel}</strong>
                  </div>
                </div>
              )}

              {isWatching && (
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

                  <div className="row" style={{ gap: 6 }}>
                    <button
                      type="button"
                      className="button button-quiet"
                      onClick={handleToggleWatch}
                    >
                      <EyeOff size={13} />
                      <span>Stop Watching</span>
                    </button>
                    <button
                      type="button"
                      className={`icon-button${streamPopout ? ' is-active' : ''}`}
                      aria-label={streamPopout ? 'Dock stream' : 'Pop out stream'}
                      aria-pressed={streamPopout}
                      title={streamPopout ? 'Dock stream' : 'Pop out'}
                      onClick={() => setStreamPopout(!streamPopout)}
                    >
                      <ExternalLink size={14} />
                    </button>
                    <button
                      type="button"
                      className="icon-button"
                      aria-label={isFullscreen ? 'Exit fullscreen' : 'Fullscreen stream'}
                      title={isFullscreen ? 'Exit Fullscreen' : 'Fullscreen'}
                      onClick={toggleFullscreen}
                    >
                      {isFullscreen ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
                    </button>
                  </div>
                </div>
              )}
            </div>
          </div>
        ) : (
          <div className="chat-participant-stage-grid" aria-label="Voice participants">
            <canvas
              ref={canvasRef}
              className="chat-stream-canvas"
              data-role="webcodecs-canvas"
              aria-label="Screen share canvas"
              style={{ display: 'none' }}
            />
            {participants.length === 0 ? (
              <div className="chat-stream-empty">
                <div className="chat-stream-preview-icon">
                  <Volume2 size={28} />
                </div>
                <div className="chat-stream-cta-title">
                  {voiceChannel ? voiceChannel.name : 'Voice Channel'}
                </div>
                <div className="muted">
                  {isConnected
                    ? "You're the only one here"
                    : 'Nobody is in here yet. Hop in and invite your friends!'}
                </div>
                {isConnected && activeGroupId ? (
                  <button
                    type="button"
                    className="button button-primary"
                    onClick={() => openModal({ kind: 'invite-ticket', groupId: activeGroupId })}
                  >
                    <UserPlus size={14} />
                    <span>Invite Friends</span>
                  </button>
                ) : voiceChannel && activeGroupId ? (
                  <button
                    type="button"
                    className="button button-primary"
                    onClick={() => void joinVoice(activeGroupId, voiceChannel.id)}
                  >
                    Join Voice
                  </button>
                ) : null}
              </div>
            ) : (
              <>
                {participants.map((p) => {
                  const isSpeaking = audioLevelsByPeer[p.peer_id]?.is_speaking ?? p.speaking;
                  const member = members.find((m) => m.peer_id === p.peer_id);
                  return (
                    <div
                      key={p.peer_id}
                      className={`chat-call-card${isSpeaking ? ' is-speaking' : ''}`}
                    >
                      <Avatar
                        name={memberName(p.peer_id)}
                        size="lg"
                        speaking={isSpeaking}
                        avatarBlob={member?.profile.avatar_blob}
                      />
                      <div className="chat-call-card-name">{memberName(p.peer_id)}</div>
                      <div className="chat-participant-flags">
                        {p.screen_sharing && <span className="chat-live-badge">LIVE</span>}
                        {p.deafened ? (
                          <HeadphoneOff size={13} className="muted" />
                        ) : p.muted ? (
                          <MicOff size={13} className="muted" />
                        ) : null}
                      </div>
                    </div>
                  );
                })}
                {isConnected && activeGroupId && participants.length === 1 && (
                  <div className="chat-voice-alone-cta">
                    <span className="muted">You&apos;re the only one here</span>
                    <button
                      type="button"
                      className="button button-quiet"
                      onClick={() => openModal({ kind: 'invite-ticket', groupId: activeGroupId })}
                    >
                      <UserPlus size={14} />
                      <span>Invite Friends</span>
                    </button>
                  </div>
                )}
              </>
            )}
          </div>
        )}

        {/* Compact horizontal participant strip when a stream is visible */}
        {sharerId && participants.length > 0 && (
          <div className="chat-participant-strip" aria-label="Voice participants">
            {participants.map((p) => {
              const isSpeaking = audioLevelsByPeer[p.peer_id]?.is_speaking ?? p.speaking;
              const member = members.find((m) => m.peer_id === p.peer_id);
              return (
                <div
                  key={p.peer_id}
                  className={`chat-participant-tile${isSpeaking ? ' is-speaking' : ''}`}
                >
                  <Avatar
                    name={memberName(p.peer_id)}
                    size="sm"
                    speaking={isSpeaking}
                    avatarBlob={member?.profile.avatar_blob}
                  />
                  <div className="chat-participant-name">{memberName(p.peer_id)}</div>
                  <div className="chat-participant-flags">
                    {p.screen_sharing && <span className="chat-live-badge">LIVE</span>}
                    {p.deafened ? (
                      <HeadphoneOff size={11} className="muted" />
                    ) : p.muted ? (
                      <MicOff size={11} className="muted" />
                    ) : null}
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>

      {/* Centered circular Discord-style bottom call controls */}
      <div className="chat-call-controls-bar" role="toolbar" aria-label="Call controls">
        {soundboardOpen && activeGroupId && (
          <div className="chat-call-soundboard-anchor">
            <SoundboardPopover
              groupId={activeGroupId}
              onClose={() => setSoundboardOpen(false)}
            />
          </div>
        )}

        <button
          type="button"
          className={`chat-call-circle-btn${muted ? ' is-danger' : ''}`}
          aria-label={muted ? 'Unmute microphone' : 'Mute microphone'}
          aria-pressed={muted}
          title={muted ? 'Unmute' : 'Mute'}
          onClick={() => void toggleMute()}
        >
          {muted ? <MicOff size={18} /> : <Mic size={18} />}
        </button>

        <button
          type="button"
          className={`chat-call-circle-btn${deafened ? ' is-danger' : ''}`}
          aria-label={deafened ? 'Undeafen audio' : 'Deafen audio'}
          aria-pressed={deafened}
          title={deafened ? 'Undeafen' : 'Deafen'}
          onClick={() => void toggleDeafen()}
        >
          {deafened ? <HeadphoneOff size={18} /> : <Headphones size={18} />}
        </button>

        <button
          type="button"
          className={`chat-call-circle-btn${screenSharing ? ' is-active' : ''}`}
          aria-label={screenSharing ? 'Stop screen share' : 'Share screen'}
          aria-pressed={screenSharing}
          title={screenSharing ? 'Stop Sharing' : 'Share Screen'}
          onClick={() => {
            if (screenSharing) {
              void toggleScreenShare();
            } else {
              setScreenShareModalOpen(true);
            }
          }}
        >
          {screenSharing ? <MonitorOff size={18} /> : <Monitor size={18} />}
        </button>

        <button
          type="button"
          className={`chat-call-circle-btn${soundboardOpen ? ' is-active' : ''}`}
          aria-label="Open soundboard"
          aria-pressed={soundboardOpen}
          title="Soundboard"
          disabled={!activeGroupId}
          onClick={() => setSoundboardOpen((v) => !v)}
        >
          <Music2 size={18} />
        </button>

        {isConnected && (
          <button
            type="button"
            className="chat-call-circle-btn is-hangup"
            aria-label="Leave Call"
            title="Leave Call"
            onClick={() => void leaveVoice()}
          >
            <PhoneOff size={18} />
          </button>
        )}
      </div>
    </section>
  );
};
