import React, { useEffect, useMemo, useState } from 'react';
import { getVersion } from '@tauri-apps/api/app';
import {
  AlertTriangle,
  Copy,
  HardDrive,
  Info,
  KeyRound,
  Link2,
  Mic,
  Palette,
  RefreshCw,
  Trash2,
  Video,
  X,
} from 'lucide-react';
import type {
  DevicePairingChallenge,
  NoiseSuppressionMode as ProtocolNoiseMode,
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
  type SettingsTab,
  type VideoCodecPref,
} from '../../store/useChatStore';

const TABS: ReadonlyArray<{
  id: SettingsTab;
  label: string;
  icon: React.ComponentType<{ size?: number }>;
}> = [
  { id: 'appearance', label: 'Appearance & Themes', icon: Palette },
  { id: 'audio', label: 'Audio & Voice', icon: Mic },
  { id: 'video', label: 'Video & 4K60', icon: Video },
  { id: 'identity', label: 'Identity & Recovery', icon: KeyRound },
  { id: 'storage', label: 'Storage & Quotas', icon: HardDrive },
  { id: 'updates', label: 'Updates', icon: RefreshCw },
  { id: 'about', label: 'About', icon: Info },
];

const FALLBACK_MIC_OPTIONS: ReadonlyArray<readonly [string, string]> = [
  ['MacBook Pro Microphone', 'MacBook Pro Microphone'],
  ['Shure MV7 USB', 'Shure MV7 USB'],
  ['AirPods Max (Bluetooth HFP)', 'AirPods Max (Bluetooth HFP)'],
];

const FALLBACK_OUTPUT_OPTIONS: ReadonlyArray<readonly [string, string]> = [
  ['Studio Headphones (AirPods Max · Bluetooth)', 'Studio Headphones (AirPods Max · Bluetooth)'],
  ['MacBook Pro Speakers', 'MacBook Pro Speakers'],
  ['External DAC (48 kHz)', 'External DAC (48 kHz)'],
];

const NOISE_OPTIONS: ReadonlyArray<readonly [ProtocolNoiseMode, string]> = [
  ['RnNoise', 'RNNoise (AI)'],
  ['Studio', 'Studio Gate'],
  ['Off', 'Off'],
];

const CODEC_OPTIONS: ReadonlyArray<readonly [VideoCodecPref, string]> = [
  ['av1', 'AV1 (Hardware)'],
  ['hevc', 'HEVC / H.265'],
  ['h264', 'H.264 (Fallback)'],
];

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
  const [passphrase, setPassphrase] = useState('');
  const [exportedBundle, setExportedBundle] = useState<string | null>(null);
  const [importText, setImportText] = useState('');
  const [recordingPtt, setRecordingPtt] = useState(false);

  // Device pairing state
  const [pairingChallenge, setPairingChallenge] = useState<DevicePairingChallenge | null>(null);
  const [pairingRemainingMs, setPairingRemainingMs] = useState(0);
  const [pairCodeInput, setPairCodeInput] = useState('');
  const [pairDeviceName, setPairDeviceName] = useState('');

  const settingsTab = useChatStore((s) => s.settingsTab);
  const setSettingsTab = useChatStore((s) => s.setSettingsTab);
  const audioDevices = useChatStore((s) => s.audioDevices);
  const voiceConfig = useChatStore((s) => s.voiceConfig);
  const audioPrefs = useChatStore((s) => s.audioPrefs);
  const loadAudioState = useChatStore((s) => s.loadAudioState);
  const saveVoiceConfig = useChatStore((s) => s.saveVoiceConfig);
  const videoPrefs = useChatStore((s) => s.videoPrefs);
  const updateVideoPrefs = useChatStore((s) => s.updateVideoPrefs);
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

  // Fetch live audio devices and voice config when modal opens on audio tab (or on open).
  useEffect(() => {
    if (!open) return;
    void loadAudioState();
  }, [open, loadAudioState]);

  // Fetch live per-group storage quotas when Storage tab is viewed.
  useEffect(() => {
    if (!open || settingsTab !== 'storage') return;
    for (const grp of groups) {
      void loadStorageQuota(grp.id);
    }
  }, [open, settingsTab, groups, loadStorageQuota]);

  // PTT keybind interactive recorder.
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
      toast.success(`PTT keybind set to ${keyName}`);
    };
    window.addEventListener('keydown', onCapture, true);
    return () => window.removeEventListener('keydown', onCapture, true);
  });

  // Device pairing expiry countdown timer.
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
      d.is_bluetooth_hfp ? `${d.name} (Bluetooth HFP)` : d.name,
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

  const micIsBluetoothHfp = Boolean(
    selectedMicInfo?.is_bluetooth_hfp || /hfp|bluetooth/i.test(selectedMicId),
  );
  const outputIsBluetooth = Boolean(
    selectedOutputInfo?.is_bluetooth_hfp ||
      /bluetooth|airpods|sony wh|bose qc|beats/i.test(selectedOutputInfo?.name ?? '') ||
      /bluetooth|airpods/i.test(selectedOutputId),
  );
  const showBluetoothHfpWarning =
    (micIsBluetoothHfp && outputIsBluetooth) || Boolean(selectedMicInfo?.is_bluetooth_hfp);

  const patchVoice = (patch: Partial<VoiceConfig>) => {
    void saveVoiceConfig({ ...effectiveConfig, ...patch });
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
      toast.success('Argon2id recovery bundle generated');
    }
  };

  const handleImportBundle = async () => {
    try {
      const bundle = JSON.parse(importText);
      const res = await daemonRequest({ ImportRecoveryBundle: { bundle, passphrase } });
      if (hasVariant(res, 'Error')) {
        toast.error(res.Error.message);
      } else {
        toast.success('Identity recovery bundle imported');
      }
    } catch {
      toast.error('Invalid recovery bundle JSON.');
    }
  };

  const handleCreatePairingChallenge = async () => {
    const res = await daemonRequest('CreateDevicePairingChallenge').catch((err) => {
      toast.error(err, 'Pairing challenge failed');
      return null;
    });
    if (hasVariant(res, 'DevicePairing')) {
      setPairingChallenge(res.DevicePairing);
      toast.success('Device pairing code ready');
    }
  };

  const handleCompletePairing = async () => {
    const code = pairCodeInput.trim();
    const device_name = pairDeviceName.trim() || 'Linked Device';
    if (!code) {
      toast.error('Enter the 6-digit pairing code.');
      return;
    }
    const res = await daemonRequest({
      CompleteDevicePairing: { code, device_name },
    }).catch((err) => {
      toast.error(err, 'Device pairing failed');
      return null;
    });
    if (hasVariant(res, 'Error')) {
      toast.error(res.Error.message);
    } else if (res) {
      setPairCodeInput('');
      setPairDeviceName('');
      toast.success(`Paired “${device_name}”`);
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
          <div className="chat-settings-nav-title">Settings</div>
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
            {settingsTab === 'appearance' && (
              <div className="stack-md">
                <SectionTitle>Theme</SectionTitle>
                <ThemePicker />
              </div>
            )}

            {settingsTab === 'audio' && (
              <div className="stack-md">
                {showBluetoothHfpWarning && (
                  <div className="warn-banner" role="alert" data-testid="bluetooth-hfp-warning">
                    <span className="row" style={{ gap: 8 }}>
                      <AlertTriangle size={15} />
                      <span>
                        <strong>Bluetooth HFP detected:</strong> Using a Bluetooth microphone with
                        Bluetooth headphones drops audio quality to mono 16 kHz. Select a separate
                        built-in or USB microphone for full-band 48 kHz voice &amp; stereo audio.
                      </span>
                    </span>
                  </div>
                )}

                <label className="settings-field">
                  <span>Input Microphone</span>
                  <Dropdown
                    label="Input microphone"
                    value={selectedMicId}
                    options={micOptions}
                    onChange={(input_device_id) => patchVoice({ input_device_id })}
                  />
                </label>

                <label className="settings-field">
                  <span>Output Headphones / Speakers</span>
                  <Dropdown
                    label="Output device"
                    value={selectedOutputId}
                    options={outputOptions}
                    onChange={(output_device_id) => patchVoice({ output_device_id })}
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

                <label className="settings-field">
                  <span>
                    Opus Bitrate:{' '}
                    <strong className="tabular">{effectiveConfig.bitrate_kbps} kbps</strong>
                  </span>
                  <input
                    type="range"
                    aria-label="Opus bitrate kbps"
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
                    <strong className="tabular">{effectiveConfig.duck_screen_share_pct}%</strong>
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

                <div className="card">
                  <div className="card-body stack" style={{ gap: 10 }}>
                    <ToggleRow
                      label="High-Bitrate Stereo Music Mode"
                      description="Disables speech DTX/mono downmix for up to 512 kbps lossless-feel stereo."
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
                    <ToggleRow
                      label="Echo Cancellation (AEC3)"
                      description="Prevents speaker and screen-share audio from feeding back into your mic."
                      checked={effectiveConfig.echo_cancellation}
                      onChange={(echo_cancellation) => patchVoice({ echo_cancellation })}
                    />
                    <ToggleRow
                      label="Push-to-Talk (PTT)"
                      description="Hold your keybind to transmit instead of voice activity detection."
                      checked={effectiveConfig.ptt_enabled}
                      onChange={(ptt_enabled) => patchVoice({ ptt_enabled })}
                    />
                    {effectiveConfig.ptt_enabled && (
                      <div className="settings-field" style={{ marginTop: 4 }}>
                        <span>PTT Keybind</span>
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
                            {recordingPtt ? 'Cancel' : 'Record'}
                          </button>
                        </div>
                      </div>
                    )}
                  </div>
                </div>
              </div>
            )}

            {settingsTab === 'video' && (
              <div className="stack-md">
                <div className="settings-field">
                  <span>Codec Preference</span>
                  <SegmentedControl
                    value={videoPrefs.codec}
                    options={CODEC_OPTIONS}
                    onChange={(codec) => updateVideoPrefs({ codec })}
                  />
                </div>

                <label className="settings-field">
                  <span>
                    Max Stream Bitrate:{' '}
                    <strong className="tabular">
                      {(videoPrefs.maxBitrateKbps / 1000).toFixed(0)} Mbps
                    </strong>
                  </span>
                  <input
                    type="range"
                    min={4000}
                    max={50000}
                    step={1000}
                    value={videoPrefs.maxBitrateKbps}
                    onChange={(e) => updateVideoPrefs({ maxBitrateKbps: Number(e.target.value) })}
                  />
                </label>

                <div className="card">
                  <div className="card-body">
                    <ToggleRow
                      label="HDR → SDR Tone Mapping"
                      description="Convert 10-bit HDR captures smoothly for SDR monitors."
                      checked={videoPrefs.hdrToSdr}
                      onChange={(hdrToSdr) => updateVideoPrefs({ hdrToSdr })}
                    />
                  </div>
                </div>
              </div>
            )}

            {settingsTab === 'identity' && (
              <div className="stack-md">
                <div className="card">
                  <div className="card-body stack">
                    <div className="row-between">
                      <strong>Your PeerId (Ed25519)</strong>
                      <button
                        type="button"
                        className="button"
                        onClick={() => {
                          if (!identity?.peer_id) return;
                          void copyText(identity.peer_id).then((ok) => {
                            if (ok) toast.success('PeerId copied');
                          });
                        }}
                      >
                        <Copy size={13} /> Copy
                      </button>
                    </div>
                    <div className="mono selectable muted" style={{ wordBreak: 'break-all' }}>
                      {identity?.peer_id ?? 'Unavailable'}
                    </div>
                  </div>
                </div>

                <SectionTitle>Device Pairing (PAKE)</SectionTitle>
                <div className="card">
                  <div className="card-body stack" style={{ gap: 10 }}>
                    <div className="row-between">
                      <span className="muted">
                        Generate a short-lived code to link a second computer securely.
                      </span>
                      <button
                        type="button"
                        className="button button-primary"
                        onClick={() => void handleCreatePairingChallenge()}
                      >
                        <Link2 size={13} /> Generate Code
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
                        placeholder="Device name (e.g. Steam Deck)"
                        value={pairDeviceName}
                        onChange={(e) => setPairDeviceName(e.target.value)}
                      />
                      <button
                        type="button"
                        className="button"
                        onClick={() => void handleCompletePairing()}
                      >
                        Pair
                      </button>
                    </div>
                  </div>
                </div>

                <SectionTitle>Argon2id Encrypted Recovery Bundle</SectionTitle>
                <div className="card">
                  <div className="card-body stack">
                    <label className="settings-field">
                      <span>Recovery Passphrase</span>
                      <input
                        type="password"
                        className="text-input"
                        placeholder="Enter passphrase to encrypt/decrypt bundle"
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
                        Export Bundle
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
                      <span>Import Recovery Bundle JSON</span>
                      <textarea
                        rows={3}
                        className="text-input mono"
                        placeholder='{"version":1,"peer_id":"..."}'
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
                        Import Bundle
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
                        <span className="muted">
                          {dev.platform} · {dev.device_id}
                        </span>
                      </div>
                      <span className={`badge ${dev.revoked ? 'badge-danger' : 'badge-ok'}`}>
                        {dev.revoked ? 'Revoked' : 'Active'}
                      </span>
                    </div>
                  ))}
                </div>
              </div>
            )}

            {settingsTab === 'storage' && (
              <div className="stack-md">
                {groups.map((grp) => {
                  const quota = storageQuotasByGroup[grp.id];
                  const quotaMb = quota
                    ? Math.round(quota.max_cache_bytes / (1024 * 1024))
                    : getGroupQuotaMb(storagePrefs, grp.id);
                  const quotaGb = Math.max(0.5, Math.round((quotaMb / 1024) * 2) / 2);
                  const maxAgeDays = quota?.max_blob_age_days ?? 30;
                  const usedBytes = quota?.used_cache_bytes ?? storagePrefs.usedBytesByGroup[grp.id] ?? 0;
                  const pinnedBytes = quota?.pinned_bytes ?? 0;
                  const pct = Math.min(
                    100,
                    Math.round((usedBytes / Math.max(1, quotaMb * 1024 * 1024)) * 100),
                  );
                  return (
                    <div key={grp.id} className="card">
                      <div className="card-body stack">
                        <div className="row-between">
                          <strong>{grp.name}</strong>
                          <span className="muted tabular">
                            {formatBytes(usedBytes)} / {quotaGb} GB ({pct}%)
                          </span>
                        </div>
                        <div className="progress-bar">
                          <div style={{ width: `${pct}%` }} />
                        </div>
                        {pinnedBytes > 0 && (
                          <div className="muted" style={{ fontSize: 11 }}>
                            {formatBytes(pinnedBytes)} pinned (protected during LRU cleanup)
                          </div>
                        )}
                        <label className="settings-field">
                          <span>Cache Quota: {quotaGb} GB</span>
                          <input
                            type="range"
                            aria-label={`${grp.name} cache quota GB`}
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
                          <span>Max Cache Age: {maxAgeDays} days</span>
                          <input
                            type="range"
                            aria-label={`${grp.name} cache retention days`}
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
                        <div className="row">
                          <button
                            type="button"
                            className="button button-danger-quiet"
                            onClick={() => {
                              clearGroupCache(grp.id);
                              toast.success(
                                `Cleared LRU cache for ${grp.name} (text history & pins preserved)`,
                              );
                            }}
                          >
                            <Trash2 size={13} /> Clear LRU Cache
                          </button>
                        </div>
                      </div>
                    </div>
                  );
                })}
              </div>
            )}

            {settingsTab === 'updates' && (
              <UpdateSettingsCard
                appName="TruongChat"
                currentVersion={version}
                releasesUrl="https://github.com/iant4093/TruongChat/releases"
                onError={onError}
                autoUpdate
              />
            )}

            {settingsTab === 'about' && <AboutCard onError={onError} />}
          </div>
        </div>
      </div>
    </div>
  );
};
