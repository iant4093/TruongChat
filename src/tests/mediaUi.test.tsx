import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import type {
  AudioDeviceInfo,
  CaptureSourceInfo,
  DaemonRequest,
  DaemonResponse,
  SoundboardClip,
} from '../types/ipc';
import * as daemonClient from '../lib/daemonClient';
import { probeViewerCodecCapabilities } from '../lib/videoStageClient';
import { SettingsModal } from '../components/chat/SettingsModal';
import { ScreenShareModal } from '../components/chat/ScreenShareModal';
import { SoundboardPopover } from '../components/chat/SoundboardPopover';
import { VoiceStage } from '../components/chat/VoiceStage';
import { Avatar, isSafeRasterMediaUrl } from '../components/chat/Avatar';
import { useChatStore } from '../store/useChatStore';

beforeEach(() => {
  useChatStore.getState().dispose();
  useChatStore.setState({
    activeGroupId: 'grp-lab',
    activeChannelId: 'vc-main',
    joinedVoiceGroupId: 'grp-lab',
    joinedVoiceChannelId: 'vc-main',
    settingsTab: 'voice',
    statsForNerds: false,
    watchingStreamPeerId: null,
    audioDevices: [],
    voiceConfig: null,
    streamStats: null,
    relayTree: null,
    soundboardClipsByGroup: {},
    audioLevelsByPeer: {},
    channelsByGroup: {
      'grp-lab': [
        {
          id: 'vc-main',
          group_id: 'grp-lab',
          name: 'Main Voice',
          topic: '4K60 stage',
          kind: 'Voice',
          position: 0,
          created_at_ms: 1,
          archived: false,
        },
      ],
    },
    membersByGroup: {
      'grp-lab': [
        {
          peer_id: 'peer-sharer',
          x25519_pubkey: 'a'.repeat(64),
          role: 'Owner',
          profile: {
            display_name: 'Maya Chen',
            status: 'Online',
            status_text: null,
            avatar_blob: null,
            banner_blob: null,
            group_nicknames: {},
          },
          joined_at_ms: 1,
          revoked: false,
          revoked_at_ms: null,
          devices: [],
        },
      ],
    },
    voiceByGroup: {
      'grp-lab': [
        {
          group_id: 'grp-lab',
          channel_id: 'vc-main',
          participants: [
            {
              peer_id: 'peer-sharer',
              channel_id: 'vc-main',
              muted: false,
              deafened: false,
              speaking: true,
              screen_sharing: true,
              screen_fps: 60,
              screen_resolution: '3840x2160',
              joined_at_ms: 1,
            },
          ],
          active_screen_sharer: 'peer-sharer',
          loopback_ws_url: null,
          loopback_ws_token: null,
        },
      ],
    },
    identity: {
      peer_id: 'peer-local',
      device_id: 'dev-1',
      x25519_pubkey: 'b'.repeat(64),
      profile: {
        display_name: 'Local User',
        status: 'Online',
        status_text: null,
        avatar_blob: null,
        banner_blob: null,
        group_nicknames: {},
      },
      devices: [],
    },
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  delete (globalThis as { VideoDecoder?: unknown }).VideoDecoder;
});

describe('probeViewerCodecCapabilities', () => {
  it('returns safe fallback defaults when WebCodecs VideoDecoder is unavailable', async () => {
    delete (globalThis as { VideoDecoder?: unknown }).VideoDecoder;
    const caps = await probeViewerCodecCapabilities();
    expect(caps).toEqual({
      supports_av1_hw: false,
      supports_hevc_hw: false,
      supports_h264_hw: true,
      max_width: 3840,
      max_height: 2160,
    });
  });

  it('probes hardware AV1, HEVC, and H.264 High 5.2 via VideoDecoder.isConfigSupported', async () => {
    const isConfigSupported = vi.fn(async (cfg: { codec: string }) => ({
      supported: cfg.codec.startsWith('av01') || cfg.codec.startsWith('avc1'),
    }));
    (globalThis as { VideoDecoder?: unknown }).VideoDecoder = { isConfigSupported };

    const caps = await probeViewerCodecCapabilities();
    expect(isConfigSupported).toHaveBeenCalledTimes(3);
    expect(caps.supports_av1_hw).toBe(true);
    expect(caps.supports_hevc_hw).toBe(false);
    expect(caps.supports_h264_hw).toBe(true);
  });
});

describe('SettingsModal Bluetooth HFP warning', () => {
  it('shows the Bluetooth HFP warning banner when an HFP mic and BT output are selected', async () => {
    const devices: AudioDeviceInfo[] = [
      {
        id: 'mic-airpods-hfp',
        name: 'AirPods Max',
        is_input: true,
        is_default: true,
        is_bluetooth_hfp: true,
        sample_rate_hz: 16000,
        channels: 1,
      },
      {
        id: 'out-airpods-bt',
        name: 'AirPods Max Bluetooth',
        is_input: false,
        is_default: true,
        is_bluetooth_hfp: false,
        sample_rate_hz: 48000,
        channels: 2,
      },
    ];

    vi.spyOn(daemonClient, 'daemonRequest').mockImplementation(
      async (req: DaemonRequest): Promise<DaemonResponse> => {
        if (req === 'ListAudioDevices') return { AudioDevices: devices };
        if (req === 'GetVoiceConfig') {
          return {
            VoiceConfig: {
              input_device_id: 'mic-airpods-hfp',
              output_device_id: 'out-airpods-bt',
              input_gain: 1,
              output_gain: 1,
              bitrate_kbps: 128,
              stereo_music_mode: false,
              noise_suppression: 'RnNoise',
              echo_cancellation: true,
              ptt_enabled: false,
              ptt_keybind: 'Space',
              duck_screen_share_pct: 35,
            },
          };
        }
        return 'Ack';
      },
    );

    render(<SettingsModal open={true} onClose={() => {}} />);

    await waitFor(() => {
      const warning = screen.getByTestId('bluetooth-hfp-warning');
      expect(warning.textContent).toMatch(/Bluetooth Hands-Free active/i);
      expect(warning.textContent).toMatch(/mono 16 kHz/i);
    });
    // Advanced audio stays collapsed by default
    expect(screen.queryByTestId('advanced-audio-section')).toBeNull();
  });
});

describe('ScreenShareModal', () => {
  it('lists capture sources with HDR badge and submits StartScreenShareWithConfig', async () => {
    const sources: CaptureSourceInfo[] = [
      {
        id: 'disp-1',
        name: 'Pro Display XDR',
        kind: 'Display',
        width: 3840,
        height: 2160,
        is_hdr: true,
        pid: null,
      },
      {
        id: 'win-2',
        name: 'Cyberpunk 2077',
        kind: 'Window',
        width: 2560,
        height: 1440,
        is_hdr: false,
        pid: 4242,
      },
    ];

    const spy = vi
      .spyOn(daemonClient, 'daemonRequest')
      .mockImplementation(async (req: DaemonRequest): Promise<DaemonResponse> => {
        if (req === 'ListCaptureSources') return { CaptureSources: sources };
        return 'Ack';
      });

    const onClose = vi.fn();
    render(<ScreenShareModal open={true} onClose={onClose} />);

    await waitFor(() => {
      expect(screen.getByText('Pro Display XDR')).toBeTruthy();
      expect(screen.getByText('HDR')).toBeTruthy();
    });

    // Advanced Settings collapsed by default; expand to verify codec/FPS/bitrate/HDR live inside
    expect(screen.queryByTestId('screen-share-advanced')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: /Advanced Settings/i }));
    expect(screen.getByTestId('screen-share-advanced')).toBeTruthy();

    fireEvent.click(screen.getByRole('option', { name: /Pro Display XDR/i }));
    fireEvent.click(screen.getByRole('button', { name: 'Go Live' }));

    await waitFor(() => {
      expect(spy).toHaveBeenCalledWith({
        StartScreenShareWithConfig: {
          group_id: 'grp-lab',
          channel_id: 'vc-main',
          config: expect.objectContaining({
            source_id: 'disp-1',
            include_app_audio: true,
            target_fps: 60,
            hdr_to_sdr: true,
          }),
        },
      });
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});

describe('SoundboardPopover', () => {
  it('renders group clips and triggers PlaySoundboardClip on click', async () => {
    const clips: SoundboardClip[] = [
      {
        id: 'sb-airhorn',
        group_id: 'grp-lab',
        name: 'Airhorn',
        blob_hash: '0'.repeat(64),
        duration_ms: 1400,
        volume: 1.0,
        is_join_sound: false,
      },
      {
        id: 'sb-chime',
        group_id: 'grp-lab',
        name: 'Join Chime',
        blob_hash: '1'.repeat(64),
        duration_ms: 800,
        volume: 0.9,
        is_join_sound: true,
      },
    ];

    const spy = vi
      .spyOn(daemonClient, 'daemonRequest')
      .mockImplementation(async (req: DaemonRequest): Promise<DaemonResponse> => {
        if (typeof req === 'object' && 'ListSoundboardClips' in req) {
          return { SoundboardClips: clips };
        }
        return 'Ack';
      });

    render(<SoundboardPopover groupId="grp-lab" onClose={() => {}} />);

    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'Play Airhorn' })).toBeTruthy();
      expect(screen.getByRole('button', { name: 'Play Join Chime' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Play Airhorn' }));

    await waitFor(() => {
      expect(spy).toHaveBeenCalledWith({
        PlaySoundboardClip: { group_id: 'grp-lab', clip_id: 'sb-airhorn' },
      });
    });
  });
});

describe('VoiceStage Stats for Nerds', () => {
  it('renders relay hop depth, codec, bitrate, active rung, GPU backend, and dropped GoPs', () => {
    useChatStore.setState({
      statsForNerds: true,
      streamStats: {
        codec: 'Av1',
        width: 3840,
        height: 2160,
        fps: 60,
        bitrate_kbps: 24500,
        hop_depth: 2,
        rtt_ms: 19,
        packet_loss_pct: 0.12,
        jitter_ms: 2.3,
        dropped_gops: 3,
        active_rung: 'Primary4k60',
        decoder_backend: 'webgpu',
      },
      relayTree: {
        streamer_peer_id: 'peer-sharer',
        group_id: 'grp-lab',
        channel_id: 'vc-main',
        generation: 4,
        nodes: [
          {
            peer_id: 'peer-local',
            parent_peer_id: 'peer-sharer',
            backup_parent_id: null,
            hop_depth: 2,
            is_leaf_pinned: false,
            active_rung: 'Primary4k60',
          },
        ],
      },
    });

    render(<VoiceStage />);

    const hud = screen.getByRole('region', { name: 'Stats for Nerds' });
    expect(hud.textContent).toContain('AV1');
    expect(hud.textContent).toContain('3840x2160 @ 60fps');
    expect(hud.textContent).toContain('24.5 Mbps');
    expect(hud.textContent).toContain('2 (k=2 Relay)');
    expect(hud.textContent).toContain('3');
    expect(hud.textContent).toContain('WebGPU');
    expect(hud.textContent).toContain('4K60');
  });
});

describe('Avatar raster safety', () => {
  it('allows animated WebP/GIF data URLs and strictly rejects SVG URLs', () => {
    expect(isSafeRasterMediaUrl('data:image/webp;base64,UklGRh4=')).toBe(true);
    expect(isSafeRasterMediaUrl('data:image/gif;base64,R0lGODlhAQABAIAAAP==')).toBe(true);
    expect(isSafeRasterMediaUrl('data:image/svg+xml;base64,PHN2Zz4=')).toBe(false);
    expect(isSafeRasterMediaUrl('javascript:alert(1)')).toBe(false);

    render(<Avatar name="Ian Truong" avatarUrl="data:image/webp;base64,UklGRh4=" />);
    const img = screen.getByAltText('Ian Truong');
    expect(img.tagName).toBe('IMG');
  });
});
