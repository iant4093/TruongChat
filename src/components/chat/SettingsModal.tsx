import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getVersion } from '@tauri-apps/api/app';
import {
  AlertTriangle,
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  HardDrive,
  ImagePlus,
  Info,
  Link2,
  Mic,
  Palette,
  Trash2,
  User,
  X,
} from 'lucide-react';
import type {
  DevicePairingChallenge,
  NoiseSuppressionMode as ProtocolNoiseMode,
  UserStatus,
  VoiceConfig,
} from '../../types/ipc';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { copyText } from '../../lib/clipboard';
import { formatBytes } from '../../lib/format';
import { ThemePicker } from '../../theme/ThemePicker';
import { UpdateSettingsCard } from '../UpdateSettingsCard';
import { AboutCard } from '../AboutCard';
import { Dropdown } from '../Dropdown';
import { SectionTitle, SegmentedControl, ToggleRow } from '../ui';
import { daemonRequest, hasVariant } from '../../lib/daemonClient';
import { toast } from '../../store/feedback';
import {
  getGroupQuotaMb,
  useChatStore,
  type MessageDisplayMode,
  type SettingsTab,
  type VideoCodecPref,
} from '../../store/useChatStore';
import { Avatar, isSafeRasterMediaUrl, ProfileBanner } from './Avatar';

const TABS: ReadonlyArray<{
  id: SettingsTab;
  label: string;
  icon: React.ComponentType<{ size?: number }>;
}> = [
  { id: 'account', label: 'My Account', icon: User },
  { id: 'voice', label: 'Voice & Video', icon: Mic },
  { id: 'appearance', label: 'Appearance', icon: Palette },
  { id: 'storage', label: 'Storage', icon: HardDrive },
  { id: 'updates', label: 'Updates & About', icon: Info },
];

const STATUS_OPTIONS: ReadonlyArray<readonly [UserStatus, string]> = [
  ['Online', 'Online'],
  ['Idle', 'Idle'],
  ['DoNotDisturb', 'Do Not Disturb'],
  ['Offline', 'Invisible'],
];

const MESSAGE_DISPLAY_OPTIONS: ReadonlyArray<readonly [MessageDisplayMode, string]> = [
  ['cozy', 'Cozy'],
  ['compact', 'Compact'],
];

const VIDEO_CODEC_OPTIONS: ReadonlyArray<readonly [VideoCodecPref, string]> = [
  ['av1', 'AV1'],
  ['hevc', 'HEVC'],
  ['h264', 'H.264'],
];

const VIDEO_FPS_OPTIONS: ReadonlyArray<readonly ['30' | '60', string]> = [
  ['30', '30 fps'],
  ['60', '60 fps'],
];

const FALLBACK_MIC_OPTIONS: ReadonlyArray<readonly [string, string]> = [
  ['MacBook Pro Microphone', 'MacBook Pro Microphone'],
  ['USB Microphone', 'USB Microphone'],
];

const FALLBACK_OUTPUT_OPTIONS: ReadonlyArray<readonly [string, string]> = [
  ['Default Speakers / Headphones', 'Default Speakers / Headphones'],
  ['MacBook Pro Speakers', 'MacBook Pro Speakers'],
];

const NOISE_OPTIONS: ReadonlyArray<readonly [ProtocolNoiseMode, string]> = [
  ['RnNoise', 'Standard'],
  ['Studio', 'Strong'],
  ['Off', 'Off'],
];

function statusLabel(status: UserStatus | undefined): string {
  if (status === 'DoNotDisturb') return 'Do Not Disturb';
  if (status === 'Offline') return 'Invisible';
  return status ?? 'Online';
}

function readRasterImageFile(file: File | undefined, onLoaded: (dataUrl: string) => void): void {
  if (!file) return;
  const allowed = new Set(['image/png', 'image/jpeg', 'image/webp', 'image/gif', 'image/avif']);
  if (!allowed.has(file.type.toLowerCase())) {
    toast.error('Please choose a PNG, JPEG, WebP, GIF, or AVIF image.');
    return;
  }
  const reader = new FileReader();
  reader.onload = () => {
    const result = typeof reader.result === 'string' ? reader.result : null;
    if (isSafeRasterMediaUrl(result)) {
      onLoaded(result);
    } else {
      toast.error('That image format is not supported.');
    }
  };
  reader.onerror = () => toast.error('Could not read that image file.');
  reader.readAsDataURL(file);
}

const DEFAULT_VOICE_CONFIG: VoiceConfig = {
  input_device_id: null,
  output_device_id: null,
  input_gain: 1.0,
  output_gain: 1.0,
  bitrate_kbps: 96,
  stereo_music_mode: false,
  noise_suppression: 'RnNoise',
  echo_cancellation: true,
  ptt_enabled: false,
  ptt_keybind: 'Space',
  duck_screen_share_pct: 35,
};

function formatCountdown(msRemaining: number): string {
  const totalSec = Math.max(0, Math.floor(msRemaining / 1000));
  const min = Math.floor(totalSec / 60);
  const sec = totalSec % 60;
  return `${min}:${sec.toString().padStart(2, '0')}`;
}

export const SettingsModal: React.FC<{
  open: boolean;
  onClose: () => void;
}> = ({ open, onClose }) => {
  const [version, setVersion] = useState('1.0.0');
  const [displayName, setDisplayName] = useState('');
  const [nameSaved, setNameSaved] = useState(false);

  const [backupOpen, setBackupOpen] = useState(false);
  const [advancedAudioOpen, setAdvancedAudioOpen] = useState(false);
  const [advancedStorageOpen, setAdvancedStorageOpen] = useState(false);
  const avatarInputRef = useRef<HTMLInputElement>(null);
  const bannerInputRef = useRef<HTMLInputElement>(null);

  const [passphrase, setPassphrase] = useState('');
  const [exportedBundle, setExportedBundle] = useState<string | null>(null);
  const [importText, setImportText] = useState('');
  const [recordingPtt, setRecordingPtt] = useState(false);

  const [pairingChallenge, setPairingChallenge] = useState<DevicePairingChallenge | null>(null);
  const [pairingRemainingMs, setPairingRemainingMs] = useState(0);
  const [pairCodeInput, setPairCodeInput] = useState('');
  const [pairDeviceName, setPairDeviceName] = useState('');

  const [micTesting, setMicTesting] = useState(false);
  const [micStarting, setMicStarting] = useState(false);
  const [micLevel, setMicLevel] = useState(0);
  const [micTestError, setMicTestError] = useState<string | null>(null);
  const micStreamRef = useRef<MediaStream | null>(null);
  const micAudioCtxRef = useRef<AudioContext | null>(null);
  const micRafRef = useRef<number | null>(null);
  const micRequestIdRef = useRef(0);

  const stopMicTest = useCallback(() => {
    // Invalidate any in-flight getUserMedia request so resolved tracks stop immediately.
    micRequestIdRef.current += 1;
    if (micRafRef.current !== null && typeof cancelAnimationFrame === 'function') {
      cancelAnimationFrame(micRafRef.current);
      micRafRef.current = null;
    }
    if (micStreamRef.current) {
      for (const track of micStreamRef.current.getTracks()) {
        track.stop();
      }
      micStreamRef.current = null;
    }
    if (micAudioCtxRef.current) {
      void micAudioCtxRef.current.close().catch(() => {});
      micAudioCtxRef.current = null;
    }
    setMicStarting(false);
    setMicTesting(false);
    setMicLevel(0);
  }, []);

  const settingsTab = useChatStore((s) => s.settingsTab);
  const setSettingsTab = useChatStore((s) => s.setSettingsTab);
  const updateProfile = useChatStore((s) => s.updateProfile);
  const audioDevices = useChatStore((s) => s.audioDevices);
  const voiceConfig = useChatStore((s) => s.voiceConfig);
  const audioPrefs = useChatStore((s) => s.audioPrefs);
  const videoPrefs = useChatStore((s) => s.videoPrefs);
  const messageDisplay = useChatStore((s) => s.messageDisplay);
  const localAvatarUrl = useChatStore((s) => s.localAvatarUrl);
  const localBannerUrl = useChatStore((s) => s.localBannerUrl);
  const loadAudioState = useChatStore((s) => s.loadAudioState);
  const saveVoiceConfig = useChatStore((s) => s.saveVoiceConfig);
  const updateAudioPrefs = useChatStore((s) => s.updateAudioPrefs);
  const updateVideoPrefs = useChatStore((s) => s.updateVideoPrefs);
  const setMessageDisplay = useChatStore((s) => s.setMessageDisplay);
  const setLocalAvatarUrl = useChatStore((s) => s.setLocalAvatarUrl);
  const setLocalBannerUrl = useChatStore((s) => s.setLocalBannerUrl);
  const identity = useChatStore((s) => s.identity);
  const groups = useChatStore((s) => s.groups);
  const storagePrefs = useChatStore((s) => s.storagePrefs);
  const storageQuotasByGroup = useChatStore((s) => s.storageQuotasByGroup);
  const loadStorageQuota = useChatStore((s) => s.loadStorageQuota);
  const updateStorageQuota = useChatStore((s) => s.updateStorageQuota);
  const clearGroupCache = useChatStore((s) => s.clearGroupCache);

  const effectiveConfig: VoiceConfig = voiceConfig ?? {
    ...DEFAULT_VOICE_CONFIG,
    input_device_id: audioPrefs.inputDevice || null,
    output_device_id: audioPrefs.outputDevice || null,
    noise_suppression:
      audioPrefs.noiseSuppression === 'off'
        ? 'Off'
        : audioPrefs.noiseSuppression === 'studio'
          ? 'Studio'
          : 'RnNoise',
    ptt_enabled: audioPrefs.pttEnabled,
    ptt_keybind: audioPrefs.pttKeybind || 'Space',
  };

  useEffect(() => {
    if ('__TAURI_INTERNALS__' in window) {
      void getVersion()
        .then(setVersion)
        .catch(() => {});
    }
  }, []);

  useEffect(() => {
    if (open) {
      setDisplayName(identity?.profile.display_name ?? '');
      setNameSaved(false);
    }
  }, [open, identity?.profile.display_name]);

  useEffect(() => {
    if (!open) return;
    const token = pushEscapeLayer();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        if (recordingPtt) {
          e.preventDefault();
          e.stopPropagation();
          setRecordingPtt(false);
          return;
        }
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
  }, [open, onClose, recordingPtt]);

  useEffect(() => {
    if (!open) return;
    void loadAudioState();
  }, [open, loadAudioState]);

  useEffect(() => {
    if (!open || settingsTab !== 'storage') return;
    for (const grp of groups) {
      void loadStorageQuota(grp.id);
    }
  }, [open, settingsTab, groups, loadStorageQuota]);

  // Immediately stop mic test stream whenever modal closes, user leaves Voice tab, or component unmounts.
  useEffect(() => {
    if (!open || settingsTab !== 'voice') {
      stopMicTest();
    }
  }, [open, settingsTab, stopMicTest]);

  useEffect(() => () => stopMicTest(), [stopMicTest]);

  const toggleMicTest = async () => {
    if (micTesting || micStarting) {
      stopMicTest();
      return;
    }
    setMicTestError(null);
    const getUserMedia = navigator.mediaDevices?.getUserMedia?.bind(navigator.mediaDevices);
    const AudioCtx =
      typeof window !== 'undefined'
        ? (window.AudioContext || (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext)
        : undefined;
    if (!getUserMedia || !AudioCtx) {
      setMicTestError('Mic preview is unavailable in this environment.');
      return;
    }
    const reqId = ++micRequestIdRef.current;
    setMicStarting(true);
    try {
      const stream = await getUserMedia({ audio: true });
      // Guard against modal close, tab switch, unmount, or cancel while permission dialog was open.
      if (reqId !== micRequestIdRef.current) {
        for (const track of stream.getTracks()) {
          track.stop();
        }
        return;
      }
      micStreamRef.current = stream;
      const ctx = new AudioCtx();
      if (reqId !== micRequestIdRef.current) {
        for (const track of stream.getTracks()) {
          track.stop();
        }
        micStreamRef.current = null;
        void ctx.close().catch(() => {});
        return;
      }
      micAudioCtxRef.current = ctx;
      const source = ctx.createMediaStreamSource(stream);
      const analyser = ctx.createAnalyser();
      analyser.fftSize = 256;
      source.connect(analyser);
      const samples = new Uint8Array(analyser.fftSize);
      setMicStarting(false);
      setMicTesting(true);
      const tick = () => {
        if (reqId !== micRequestIdRef.current || !micStreamRef.current) return;
        analyser.getByteTimeDomainData(samples);
        let sumSq = 0;
        for (let i = 0; i < samples.length; i += 1) {
          const norm = (samples[i] - 128) / 128;
          sumSq += norm * norm;
        }
        const rms = Math.sqrt(sumSq / samples.length);
        const pct = Math.min(100, Math.round(rms * 320));
        setMicLevel(pct);
        if (typeof requestAnimationFrame === 'function') {
          micRafRef.current = requestAnimationFrame(tick);
        }
      };
      tick();
    } catch {
      if (reqId === micRequestIdRef.current) {
        stopMicTest();
        setMicTestError('Microphone permission denied or unavailable.');
      }
    }
  };

  useEffect(() => {
    if (!recordingPtt) return;
    const onCapture = (e: KeyboardEvent) => {
      e.preventDefault();
      e.stopPropagation();
      if (e.key === 'Escape') {
        setRecordingPtt(false);
        return;
      }
      const keyName = e.code && e.code !== 'Unidentified' ? e.code : e.key;
      setRecordingPtt(false);
      void saveVoiceConfig({ ...effectiveConfig, ptt_keybind: keyName });
      toast.success(`Push-to-Talk key set to ${keyName}`);
    };
    window.addEventListener('keydown', onCapture, true);
    return () => window.removeEventListener('keydown', onCapture, true);
  });

  useEffect(() => {
    if (!pairingChallenge) return;
    const update = () => {
      setPairingRemainingMs(Math.max(0, pairingChallenge.expires_at_ms - Date.now()));
    };
    update();
    const timer = window.setInterval(update, 1000);
    return () => window.clearInterval(timer);
  }, [pairingChallenge]);

  const inputDevices = useMemo(
    () => audioDevices.filter((d) => d.is_input),
    [audioDevices],
  );
  const outputDevices = useMemo(
    () => audioDevices.filter((d) => !d.is_input),
    [audioDevices],
  );

  const micOptions: ReadonlyArray<readonly [string, string]> = useMemo(() => {
    if (inputDevices.length === 0) return FALLBACK_MIC_OPTIONS;
    return inputDevices.map((d) => [
      d.id,
      d.is_bluetooth_hfp ? `${d.name} (Bluetooth)` : d.name,
    ]);
  }, [inputDevices]);

  const outputOptions: ReadonlyArray<readonly [string, string]> = useMemo(() => {
    if (outputDevices.length === 0) return FALLBACK_OUTPUT_OPTIONS;
    return outputDevices.map((d) => [d.id, d.name]);
  }, [outputDevices]);

  if (!open) return null;

  const selectedMicId = effectiveConfig.input_device_id ?? micOptions[0]?.[0] ?? '';
  const selectedOutputId = effectiveConfig.output_device_id ?? outputOptions[0]?.[0] ?? '';

  const selectedMicInfo = inputDevices.find((d) => d.id === selectedMicId);
  const selectedOutputInfo = outputDevices.find((d) => d.id === selectedOutputId);

  // Only show the Bluetooth warning when a real Bluetooth HFP conflict is detected.
  const micIsBluetoothHfp = Boolean(selectedMicInfo?.is_bluetooth_hfp);
  const outputIsBluetooth = Boolean(
    selectedOutputInfo?.is_bluetooth_hfp ||
      /bluetooth|airpods|sony wh|bose qc|beats/i.test(selectedOutputInfo?.name ?? ''),
  );
  const showBluetoothHfpWarning = micIsBluetoothHfp && (outputIsBluetooth || Boolean(selectedMicInfo?.is_bluetooth_hfp));

  const patchVoice = (patch: Partial<VoiceConfig>) => {
    void saveVoiceConfig({ ...effectiveConfig, ...patch });
  };

  const handleSaveName = async () => {
    const trimmed = displayName.trim();
    if (!trimmed) return;
    const res = await updateProfile({ display_name: trimmed });
    if (!res.ok) {
      toast.error(res.error ?? 'Could not update name.');
      return;
    }
    setNameSaved(true);
    toast.success('Display name saved');
    window.setTimeout(() => setNameSaved(false), 2000);
  };

  const handleExportBundle = async () => {
    if (passphrase.trim().length < 6) {
      toast.error('Use a passphrase of at least 6 characters.');
      return;
    }
    const res = await daemonRequest({ ExportRecoveryBundle: { passphrase } }).catch((err) => {
      toast.error(err, 'Export failed');
      return null;
    });
    if (hasVariant(res, 'RecoveryBundle')) {
      const json = JSON.stringify(res.RecoveryBundle, null, 2);
      setExportedBundle(json);
      toast.success('Recovery backup created');
    }
  };

  const handleImportBundle = async () => {
    try {
      const bundle = JSON.parse(importText);
      const res = await daemonRequest({ ImportRecoveryBundle: { bundle, passphrase } });
      if (hasVariant(res, 'Error')) {
        toast.error(res.Error.message);
      } else {
        toast.success('Account restored from backup');
      }
    } catch {
      toast.error('That backup file does not look valid.');
    }
  };

  const handleCreatePairingChallenge = async () => {
    const res = await daemonRequest('CreateDevicePairingChallenge').catch((err) => {
      toast.error(err, 'Pairing failed');
      return null;
    });
    if (hasVariant(res, 'DevicePairing')) {
      setPairingChallenge(res.DevicePairing);
      toast.success('Pairing code ready');
    }
  };

  const handleCompletePairing = async () => {
    const code = pairCodeInput.trim();
    const device_name = pairDeviceName.trim() || 'Linked Computer';
    if (!code) {
      toast.error('Enter the 6-digit pairing code.');
      return;
    }
    const res = await daemonRequest({
      CompleteDevicePairing: { code, device_name },
    }).catch((err) => {
      toast.error(err, 'Pairing failed');
      return null;
    });
    if (hasVariant(res, 'Error')) {
      toast.error(res.Error.message);
    } else if (res) {
      setPairCodeInput('');
      setPairDeviceName('');
      toast.success(`Linked “${device_name}”`);
    }
  };

  const onError = (err: unknown, title: string) => toast.error(err, title);

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div
        className="panel chat-settings-modal"
        role="dialog"
        aria-modal="true"
        aria-label="Settings"
        onClick={(e) => e.stopPropagation()}
      >
        <nav className="chat-settings-nav" aria-label="Settings sections">
          <div className="chat-settings-nav-title">User Settings</div>
          {TABS.map((tab) => {
            const Icon = tab.icon;
            const active = settingsTab === tab.id;
            return (
              <button
                key={tab.id}
                type="button"
                className={`nav-item${active ? ' is-active' : ''}`}
                onClick={() => setSettingsTab(tab.id)}
              >
                <Icon size={15} />
                <span>{tab.label}</span>
              </button>
            );
          })}
        </nav>

        <div className="chat-settings-content">
          <div className="chat-settings-content-header">
            <h3>{TABS.find((t) => t.id === settingsTab)?.label}</h3>
            <button
              type="button"
              className="icon-button"
              aria-label="Close settings"
              onClick={onClose}
            >
              <X size={16} />
            </button>
          </div>

          <div className="chat-settings-scroll">
            {settingsTab === 'account' && (
              <div className="stack-md">
                <div className="card">
                  <div className="card-body stack-md">
                    <div className="row-between" style={{ gap: 14 }}>
                      <div className="row" style={{ gap: 14 }}>
                        <Avatar
                          name={displayName || identity?.profile.display_name || 'You'}
                          size="lg"
                          status={identity?.profile.status ?? 'Online'}
                          avatarBlob={identity?.profile.avatar_blob}
                          avatarUrl={localAvatarUrl}
                        />
                        <div className="stack" style={{ gap: 2 }}>
                          <strong>{identity?.profile.display_name || 'You'}</strong>
                          <span className="muted" style={{ fontSize: 12 }}>
                            {statusLabel(identity?.profile.status)}
                          </span>
                        </div>
                      </div>
                      <div>
                        <input
                          ref={avatarInputRef}
                          type="file"
                          accept="image/png,image/jpeg,image/webp,image/gif,image/avif"
                          style={{ display: 'none' }}
                          aria-label="Avatar image file"
                          onChange={(e) => {
                            const file = e.target.files?.[0];
                            e.target.value = '';
                            readRasterImageFile(file, (url) => {
                              setLocalAvatarUrl(url);
                              toast.success('Avatar updated');
                            });
                          }}
                        />
                        <button
                          type="button"
                          className="button"
                          onClick={() => avatarInputRef.current?.click()}
                        >
                          <ImagePlus size={14} /> Change Avatar
                        </button>
                      </div>
                    </div>

                    <form
                      className="settings-field"
                      onSubmit={(e) => {
                        e.preventDefault();
                        void handleSaveName();
                      }}
                    >
                      <span>Display Name</span>
                      <div className="row" style={{ gap: 8 }}>
                        <input
                          type="text"
                          className="text-input"
                          aria-label="Display Name"
                          value={displayName}
                          maxLength={48}
                          onChange={(e) => {
                            setDisplayName(e.target.value);
                            setNameSaved(false);
                          }}
                        />
                        <button type="submit" className="button button-primary">
                          {nameSaved ? (
                            <>
                              <Check size={14} /> Saved
                            </>
                          ) : (
                            'Save'
                          )}
                        </button>
                      </div>
                    </form>

                    <div className="settings-field">
                      <span>Status</span>
                      <SegmentedControl
                        value={identity?.profile.status ?? 'Online'}
                        options={STATUS_OPTIONS}
                        onChange={(status) => void updateProfile({ status })}
                      />
                    </div>
                  </div>
                </div>

                <button
                  type="button"
                  className="chat-disclosure-btn"
                  aria-expanded={backupOpen}
                  onClick={() => setBackupOpen((v) => !v)}
                >
                  {backupOpen ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                  <span>Advanced</span>
                </button>

                {backupOpen && (
                  <div className="stack-md" data-testid="account-backup-section">
                    <div className="card">
                      <div className="card-body stack" style={{ gap: 10 }}>
                        <div className="row-between">
                          <strong>Profile Banner</strong>
                          <div className="row" style={{ gap: 6 }}>
                            <input
                              ref={bannerInputRef}
                              type="file"
                              accept="image/png,image/jpeg,image/webp,image/gif,image/avif"
                              style={{ display: 'none' }}
                              aria-label="Banner image file"
                              onChange={(e) => {
                                const file = e.target.files?.[0];
                                e.target.value = '';
                                readRasterImageFile(file, (url) => {
                                  setLocalBannerUrl(url);
                                  toast.success('Profile banner updated');
                                });
                              }}
                            />
                            <button
                              type="button"
                              className="button"
                              onClick={() => bannerInputRef.current?.click()}
                            >
                              <ImagePlus size={13} /> Upload Banner
                            </button>
                            {localBannerUrl && (
                              <button
                                type="button"
                                className="button button-quiet"
                                onClick={() => setLocalBannerUrl(null)}
                              >
                                Remove
                              </button>
                            )}
                          </div>
                        </div>
                        {localBannerUrl && (
                          <ProfileBanner
                            name={displayName || identity?.profile.display_name || 'You'}
                            bannerUrl={localBannerUrl}
                          />
                        )}
                      </div>
                    </div>

                    <div className="card">
                      <div className="card-body stack">
                        <div className="row-between">
                          <strong>User ID</strong>
                          <button
                            type="button"
                            className="button"
                            onClick={() => {
                              if (!identity?.peer_id) return;
                              void copyText(identity.peer_id).then((ok) => {
                                if (ok) toast.success('User ID copied');
                              });
                            }}
                          >
                            <Copy size={13} /> Copy User ID
                          </button>
                        </div>
                        <div className="mono selectable muted" style={{ wordBreak: 'break-all' }}>
                          {identity?.peer_id ?? 'Unavailable'}
                        </div>
                      </div>
                    </div>

                    <SectionTitle>Pair Another Device</SectionTitle>
                    <div className="card">
                      <div className="card-body stack" style={{ gap: 10 }}>
                        <div className="row-between">
                          <span className="muted">
                            Create a one-time code to sign in on another computer.
                          </span>
                          <button
                            type="button"
                            className="button button-primary"
                            onClick={() => void handleCreatePairingChallenge()}
                          >
                            <Link2 size={13} /> Create Code
                          </button>
                        </div>

                        {pairingChallenge && (
                          <div className="chat-ticket-box" data-testid="pairing-challenge">
                            <div className="row-between">
                              <strong className="mono" style={{ fontSize: 20, letterSpacing: '0.18em' }}>
                                {pairingChallenge.code}
                              </strong>
                              <span className="badge badge-info tabular">
                                {pairingRemainingMs > 0
                                  ? `Expires in ${formatCountdown(pairingRemainingMs)}`
                                  : 'Expired'}
                              </span>
                            </div>
                          </div>
                        )}

                        <div className="chat-inline-add-row">
                          <input
                            type="text"
                            className="text-input mono"
                            aria-label="Pairing code"
                            placeholder="6-digit code"
                            value={pairCodeInput}
                            onChange={(e) => setPairCodeInput(e.target.value)}
                          />
                          <input
                            type="text"
                            className="text-input"
                            aria-label="New device name"
                            placeholder="Device name"
                            value={pairDeviceName}
                            onChange={(e) => setPairDeviceName(e.target.value)}
                          />
                          <button
                            type="button"
                            className="button"
                            onClick={() => void handleCompletePairing()}
                          >
                            Link
                          </button>
                        </div>
                      </div>
                    </div>

                    <SectionTitle>Encrypted Recovery Backup</SectionTitle>
                    <div className="card">
                      <div className="card-body stack">
                        <label className="settings-field">
                          <span>Backup Passphrase</span>
                          <input
                            type="password"
                            className="text-input"
                            placeholder="Choose a strong passphrase"
                            value={passphrase}
                            onChange={(e) => setPassphrase(e.target.value)}
                          />
                        </label>
                        <div className="row">
                          <button
                            type="button"
                            className="button button-primary"
                            onClick={() => void handleExportBundle()}
                          >
                            Export Backup
                          </button>
                        </div>
                        {exportedBundle && (
                          <textarea
                            readOnly
                            rows={4}
                            className="text-input mono selectable"
                            value={exportedBundle}
                          />
                        )}
                        <label className="settings-field">
                          <span>Restore from Backup</span>
                          <textarea
                            rows={3}
                            className="text-input mono"
                            placeholder="Paste backup text here"
                            value={importText}
                            onChange={(e) => setImportText(e.target.value)}
                          />
                        </label>
                        <div className="row">
                          <button
                            type="button"
                            className="button"
                            onClick={() => void handleImportBundle()}
                          >
                            Restore
                          </button>
                        </div>
                      </div>
                    </div>

                    <SectionTitle>Linked Devices</SectionTitle>
                    <div className="card">
                      {(identity?.devices ?? []).map((dev) => (
                        <div key={dev.device_id} className="folder-row">
                          <div className="stack" style={{ gap: 2 }}>
                            <strong>{dev.device_name}</strong>
                            <span className="muted">{dev.platform}</span>
                          </div>
                          <span className={`badge ${dev.revoked ? 'badge-danger' : 'badge-ok'}`}>
                            {dev.revoked ? 'Removed' : 'Active'}
                          </span>
                        </div>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}

            {settingsTab === 'voice' && (
              <div className="stack-md">
                {showBluetoothHfpWarning && (
                  <div className="warn-banner" role="alert" data-testid="bluetooth-hfp-warning">
                    <span className="row" style={{ gap: 8 }}>
                      <AlertTriangle size={15} />
                      <span>
                        <strong>Bluetooth Hands-Free active:</strong> Using a Bluetooth headset mic
                        with Bluetooth audio lowers sound quality to mono 16 kHz. Switch your
                        microphone to a built-in or USB mic for clear stereo audio.
                      </span>
                    </span>
                  </div>
                )}

                <label className="settings-field">
                  <span>Microphone</span>
                  <Dropdown
                    label="Input microphone"
                    value={selectedMicId}
                    options={micOptions}
                    onChange={(input_device_id) => patchVoice({ input_device_id })}
                  />
                </label>

                <div className="chat-mic-test-wrap">
                  <div className="chat-mic-test-row">
                    <button
                      type="button"
                      className={`button${micTesting ? ' button-primary' : ''}`}
                      aria-pressed={micTesting || micStarting}
                      onClick={() => void toggleMicTest()}
                    >
                      <Mic size={13} />
                      <span>{micTesting ? 'Stop Test' : micStarting ? 'Cancel' : 'Test Mic'}</span>
                    </button>
                    <div
                      className="chat-mic-meter-track"
                      role="meter"
                      aria-label="Microphone level"
                      aria-valuemin={0}
                      aria-valuemax={100}
                      aria-valuenow={micLevel}
                    >
                      <div
                        className="chat-mic-meter-fill"
                        style={{ width: `${micTesting ? micLevel : 0}%` }}
                      />
                    </div>
                  </div>
                  {micTestError && (
                    <span className="muted chat-mic-test-hint" role="status">
                      {micTestError}
                    </span>
                  )}
                </div>

                <label className="settings-field">
                  <span>Speakers / Headphones</span>
                  <Dropdown
                    label="Output device"
                    value={selectedOutputId}
                    options={outputOptions}
                    onChange={(output_device_id) => patchVoice({ output_device_id })}
                  />
                </label>

                <label className="settings-field">
                  <span>
                    Output Volume:{' '}
                    <strong className="tabular">
                      {Math.round(effectiveConfig.output_gain * 100)}%
                    </strong>
                  </span>
                  <input
                    type="range"
                    aria-label="Output volume"
                    min={0}
                    max={200}
                    step={5}
                    value={Math.round(effectiveConfig.output_gain * 100)}
                    onChange={(e) => patchVoice({ output_gain: Number(e.target.value) / 100 })}
                  />
                </label>

                <div className="settings-field">
                  <span>Noise Suppression</span>
                  <SegmentedControl
                    value={effectiveConfig.noise_suppression}
                    options={NOISE_OPTIONS}
                    onChange={(noise_suppression) => patchVoice({ noise_suppression })}
                  />
                </div>

                <div className="card">
                  <div className="card-body stack" style={{ gap: 10 }}>
                    <ToggleRow
                      label="Push-to-Talk"
                      description="Hold a key to speak instead of always-on mic."
                      checked={effectiveConfig.ptt_enabled}
                      onChange={(ptt_enabled) => patchVoice({ ptt_enabled })}
                    />
                    {effectiveConfig.ptt_enabled && (
                      <div className="settings-field" style={{ marginTop: 4 }}>
                        <span>Shortcut Key</span>
                        <div className="row" style={{ gap: 8 }}>
                          <input
                            type="text"
                            className="text-input mono"
                            aria-label="PTT keybind"
                            readOnly
                            value={
                              recordingPtt
                                ? 'Press any key…'
                                : (effectiveConfig.ptt_keybind ?? 'Space')
                            }
                          />
                          <button
                            type="button"
                            className={`button${recordingPtt ? ' button-primary' : ''}`}
                            onClick={() => setRecordingPtt((v) => !v)}
                          >
                            {recordingPtt ? 'Cancel' : 'Change'}
                          </button>
                        </div>
                      </div>
                    )}
                    <ToggleRow
                      label="Voice Sounds"
                      description="Play subtle cues when joining, leaving, or muting."
                      checked={audioPrefs.voiceSounds}
                      onChange={(voiceSounds) => updateAudioPrefs({ voiceSounds })}
                    />
                  </div>
                </div>

                <button
                  type="button"
                  className="chat-disclosure-btn"
                  aria-expanded={advancedAudioOpen}
                  onClick={() => setAdvancedAudioOpen((v) => !v)}
                >
                  {advancedAudioOpen ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                  <span>Advanced</span>
                </button>

                {advancedAudioOpen && (
                  <div className="card" data-testid="advanced-audio-section">
                    <div className="card-body stack" style={{ gap: 12 }}>
                      <ToggleRow
                        label="Echo Cancellation"
                        description="Keeps audio from your speakers out of your microphone."
                        checked={effectiveConfig.echo_cancellation}
                        onChange={(echo_cancellation) => patchVoice({ echo_cancellation })}
                      />

                      <ToggleRow
                        label="Stereo Music Mode"
                        description="Higher quality stereo sound for music or instruments."
                        checked={effectiveConfig.stereo_music_mode}
                        onChange={(stereo_music_mode) =>
                          patchVoice({
                            stereo_music_mode,
                            bitrate_kbps: stereo_music_mode
                              ? Math.max(256, effectiveConfig.bitrate_kbps)
                              : effectiveConfig.bitrate_kbps,
                          })
                        }
                      />

                      <label className="settings-field">
                        <span>
                          Custom Audio Bitrate:{' '}
                          <strong className="tabular">{effectiveConfig.bitrate_kbps} kbps</strong>
                        </span>
                        <input
                          type="range"
                          aria-label="Audio bitrate kbps"
                          min={32}
                          max={512}
                          step={16}
                          value={effectiveConfig.bitrate_kbps}
                          onChange={(e) => patchVoice({ bitrate_kbps: Number(e.target.value) })}
                        />
                      </label>

                      <label className="settings-field">
                        <span>
                          Screen-Share Audio Ducking:{' '}
                          <strong className="tabular">
                            {effectiveConfig.duck_screen_share_pct}%
                          </strong>
                        </span>
                        <input
                          type="range"
                          aria-label="Screen-share audio ducking percent"
                          min={0}
                          max={100}
                          step={5}
                          value={effectiveConfig.duck_screen_share_pct}
                          onChange={(e) =>
                            patchVoice({ duck_screen_share_pct: Number(e.target.value) })
                          }
                        />
                      </label>

                      <div className="chat-settings-divider" />

                      <div className="settings-field">
                        <span>Default Video Codec</span>
                        <SegmentedControl
                          value={videoPrefs.codec}
                          options={VIDEO_CODEC_OPTIONS}
                          onChange={(codec) => updateVideoPrefs({ codec })}
                        />
                      </div>

                      <div className="settings-field">
                        <span>Default Stream Frame Rate</span>
                        <SegmentedControl
                          value={videoPrefs.fps === 30 ? '30' : '60'}
                          options={VIDEO_FPS_OPTIONS}
                          onChange={(fps) => updateVideoPrefs({ fps: fps === '30' ? 30 : 60 })}
                        />
                      </div>

                      <label className="settings-field">
                        <span>
                          Max Video Bitrate:{' '}
                          <strong className="tabular">
                            {(videoPrefs.maxBitrateKbps / 1000).toFixed(0)} Mbps
                          </strong>
                        </span>
                        <input
                          type="range"
                          aria-label="Max video bitrate"
                          min={4000}
                          max={40000}
                          step={2000}
                          value={videoPrefs.maxBitrateKbps}
                          onChange={(e) =>
                            updateVideoPrefs({ maxBitrateKbps: Number(e.target.value) })
                          }
                        />
                      </label>

                      <ToggleRow
                        label="HDR to SDR Tone Mapping"
                        description="Keep HDR screen shares natural on standard displays."
                        checked={videoPrefs.hdrToSdr}
                        onChange={(hdrToSdr) => updateVideoPrefs({ hdrToSdr })}
                      />
                    </div>
                  </div>
                )}
              </div>
            )}

            {settingsTab === 'appearance' && (
              <div className="stack-md">
                <SectionTitle>Theme</SectionTitle>
                <ThemePicker />

                <SectionTitle>Message Display</SectionTitle>
                <div className="card">
                  <div className="card-body settings-field">
                    <span>Density</span>
                    <SegmentedControl
                      value={messageDisplay}
                      options={MESSAGE_DISPLAY_OPTIONS}
                      onChange={setMessageDisplay}
                    />
                  </div>
                </div>
              </div>
            )}

            {settingsTab === 'storage' && (
              <div className="stack-md">
                <p className="muted" style={{ margin: 0 }}>
                  Clearing cached files frees disk space — your chat messages stay safe.
                </p>

                {groups.length === 0 ? (
                  <div className="card">
                    <div className="card-body muted">
                      Join or create a group to manage its media cache.
                    </div>
                  </div>
                ) : (
                  <>
                    {(() => {
                      const totalUsedBytes = groups.reduce(
                        (sum, grp) =>
                          sum +
                          (storageQuotasByGroup[grp.id]?.used_cache_bytes ??
                            storagePrefs.usedBytesByGroup[grp.id] ??
                            0),
                        0,
                      );
                      const totalQuotaBytes = groups.reduce((sum, grp) => {
                        const q = storageQuotasByGroup[grp.id];
                        const mb = q
                          ? Math.round(q.max_cache_bytes / (1024 * 1024))
                          : getGroupQuotaMb(storagePrefs, grp.id);
                        return sum + mb * 1024 * 1024;
                      }, 0);
                      const pct = Math.min(
                        100,
                        Math.round((totalUsedBytes / Math.max(1, totalQuotaBytes)) * 100),
                      );
                      return (
                        <div className="card">
                          <div className="card-body stack" style={{ gap: 10 }}>
                            <div className="row-between">
                              <strong>Cache Usage</strong>
                              <span className="muted tabular">
                                {formatBytes(totalUsedBytes)} / {formatBytes(totalQuotaBytes)}
                              </span>
                            </div>
                            <div className="progress-bar">
                              <div style={{ width: `${pct}%` }} />
                            </div>
                            <div className="row">
                              <button
                                type="button"
                                className="button button-danger-quiet"
                                onClick={() => {
                                  for (const grp of groups) clearGroupCache(grp.id);
                                  toast.success('Cleared cached files');
                                }}
                              >
                                <Trash2 size={13} /> Clear Cache
                              </button>
                            </div>
                          </div>
                        </div>
                      );
                    })()}

                    <button
                      type="button"
                      className="chat-disclosure-btn"
                      aria-expanded={advancedStorageOpen}
                      onClick={() => setAdvancedStorageOpen((v) => !v)}
                    >
                      {advancedStorageOpen ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                      <span>Advanced</span>
                    </button>

                    {advancedStorageOpen && (
                      <div className="stack-md" data-testid="storage-advanced-section">
                        {groups.map((grp) => {
                          const quota = storageQuotasByGroup[grp.id];
                          const quotaMb = quota
                            ? Math.round(quota.max_cache_bytes / (1024 * 1024))
                            : getGroupQuotaMb(storagePrefs, grp.id);
                          const quotaGb = Math.max(0.5, Math.round((quotaMb / 1024) * 2) / 2);
                          const maxAgeDays = quota?.max_blob_age_days ?? 30;
                          const usedBytes =
                            quota?.used_cache_bytes ?? storagePrefs.usedBytesByGroup[grp.id] ?? 0;
                          return (
                            <div key={grp.id} className="card">
                              <div className="card-body stack">
                                <div className="row-between">
                                  <strong>{grp.name}</strong>
                                  <span className="muted tabular">
                                    {formatBytes(usedBytes)} / {quotaGb} GB
                                  </span>
                                </div>
                                <label className="settings-field">
                                  <span>Max Cache Limit: {quotaGb} GB</span>
                                  <input
                                    type="range"
                                    aria-label={`${grp.name} media cache limit GB`}
                                    min={1}
                                    max={32}
                                    step={1}
                                    value={Math.max(1, Math.round(quotaGb))}
                                    onChange={(e) => {
                                      const nextBytes = Number(e.target.value) * 1024 * 1024 * 1024;
                                      void updateStorageQuota(grp.id, nextBytes, maxAgeDays);
                                    }}
                                  />
                                </label>
                                <label className="settings-field">
                                  <span>Auto-Cleanup After: {maxAgeDays} days</span>
                                  <input
                                    type="range"
                                    aria-label={`${grp.name} keep cached files days`}
                                    min={7}
                                    max={365}
                                    step={7}
                                    value={maxAgeDays}
                                    onChange={(e) => {
                                      const nextDays = Number(e.target.value);
                                      const currentBytes =
                                        quota?.max_cache_bytes ?? quotaMb * 1024 * 1024;
                                      void updateStorageQuota(grp.id, currentBytes, nextDays);
                                    }}
                                  />
                                </label>
                              </div>
                            </div>
                          );
                        })}
                      </div>
                    )}
                  </>
                )}
              </div>
            )}

            {settingsTab === 'updates' && (
              <div className="stack-md">
                <UpdateSettingsCard
                  appName="TruongChat"
                  currentVersion={version}
                  releasesUrl="https://github.com/iant4093/TruongChat/releases"
                  onError={onError}
                />
                <AboutCard onError={onError} />
              </div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
};
