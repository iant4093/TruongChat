import React, { useEffect, useState } from 'react';
import { getVersion } from '@tauri-apps/api/app';
import {
  AlertTriangle,
  Copy,
  HardDrive,
  Info,
  KeyRound,
  Mic,
  Palette,
  RefreshCw,
  Trash2,
  Video,
  X,
} from 'lucide-react';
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
  type NoiseSuppressionMode,
  type SettingsTab,
  type VideoCodecPref,
} from '../../store/useChatStore';

const TABS: ReadonlyArray<{ id: SettingsTab; label: string; icon: React.ComponentType<{ size?: number }> }> = [
  { id: 'appearance', label: 'Appearance & Themes', icon: Palette },
  { id: 'audio', label: 'Audio & Voice', icon: Mic },
  { id: 'video', label: 'Video & 4K60', icon: Video },
  { id: 'identity', label: 'Identity & Recovery', icon: KeyRound },
  { id: 'storage', label: 'Storage & Quotas', icon: HardDrive },
  { id: 'updates', label: 'Updates', icon: RefreshCw },
  { id: 'about', label: 'About', icon: Info },
];

const MIC_OPTIONS: ReadonlyArray<readonly [string, string]> = [
  ['MacBook Pro Microphone', 'MacBook Pro Microphone'],
  ['Shure MV7 USB', 'Shure MV7 USB'],
  ['AirPods Max (Bluetooth HFP)', 'AirPods Max (Bluetooth HFP)'],
];

const OUTPUT_OPTIONS: ReadonlyArray<readonly [string, string]> = [
  ['Studio Headphones (AirPods Max · Bluetooth)', 'Studio Headphones (AirPods Max · Bluetooth)'],
  ['MacBook Pro Speakers', 'MacBook Pro Speakers'],
  ['External DAC (48 kHz)', 'External DAC (48 kHz)'],
];

const NOISE_OPTIONS: ReadonlyArray<readonly [NoiseSuppressionMode, string]> = [
  ['rnnoise', 'RNNoise (AI)'],
  ['studio', 'Studio Gate'],
  ['off', 'Off'],
];

const CODEC_OPTIONS: ReadonlyArray<readonly [VideoCodecPref, string]> = [
  ['av1', 'AV1 (Hardware)'],
  ['hevc', 'HEVC / H.265'],
  ['h264', 'H.264 (Fallback)'],
];

export const SettingsModal: React.FC<{
  open: boolean;
  onClose: () => void;
}> = ({ open, onClose }) => {
  const [version, setVersion] = useState('1.0.0');
  const [passphrase, setPassphrase] = useState('');
  const [exportedBundle, setExportedBundle] = useState<string | null>(null);
  const [importText, setImportText] = useState('');

  const settingsTab = useChatStore((s) => s.settingsTab);
  const setSettingsTab = useChatStore((s) => s.setSettingsTab);
  const audioPrefs = useChatStore((s) => s.audioPrefs);
  const updateAudioPrefs = useChatStore((s) => s.updateAudioPrefs);
  const videoPrefs = useChatStore((s) => s.videoPrefs);
  const updateVideoPrefs = useChatStore((s) => s.updateVideoPrefs);
  const identity = useChatStore((s) => s.identity);
  const groups = useChatStore((s) => s.groups);
  const storagePrefs = useChatStore((s) => s.storagePrefs);
  const setGroupQuotaMb = useChatStore((s) => s.setGroupQuotaMb);
  const clearGroupCache = useChatStore((s) => s.clearGroupCache);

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

  if (!open) return null;

  const isBluetoothWarning =
    audioPrefs.bluetoothHfpDetected ||
    /bluetooth/i.test(audioPrefs.inputDevice) ||
    /bluetooth/i.test(audioPrefs.outputDevice);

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
                {isBluetoothWarning && (
                  <div className="warn-banner" role="status">
                    <span className="row">
                      <AlertTriangle size={14} />
                      <span>
                        Bluetooth output detected. Avoid pairing a Bluetooth mic to prevent HFP
                        mono/8–16 kHz audio degradation.
                      </span>
                    </span>
                  </div>
                )}

                <label className="settings-field">
                  <span>Input Microphone</span>
                  <Dropdown
                    label="Input microphone"
                    value={audioPrefs.inputDevice}
                    options={MIC_OPTIONS}
                    onChange={(inputDevice) => updateAudioPrefs({ inputDevice })}
                  />
                </label>

                <label className="settings-field">
                  <span>Output Device</span>
                  <Dropdown
                    label="Output device"
                    value={audioPrefs.outputDevice}
                    options={OUTPUT_OPTIONS}
                    onChange={(outputDevice) => updateAudioPrefs({ outputDevice })}
                  />
                </label>

                <div className="settings-field">
                  <span>Noise Suppression</span>
                  <SegmentedControl
                    value={audioPrefs.noiseSuppression}
                    options={NOISE_OPTIONS}
                    onChange={(noiseSuppression) => updateAudioPrefs({ noiseSuppression })}
                  />
                </div>

                <div className="card">
                  <div className="card-body">
                    <ToggleRow
                      label="Push-to-Talk (PTT)"
                      description="Hold your keybind to transmit instead of voice activity detection."
                      checked={audioPrefs.pttEnabled}
                      onChange={(pttEnabled) => updateAudioPrefs({ pttEnabled })}
                    />
                    {audioPrefs.pttEnabled && (
                      <label className="settings-field" style={{ marginTop: 10 }}>
                        <span>PTT Keybind</span>
                        <input
                          type="text"
                          className="text-input mono"
                          value={audioPrefs.pttKeybind}
                          onChange={(e) => updateAudioPrefs({ pttKeybind: e.target.value })}
                        />
                      </label>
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
                    max={45000}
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
                  const quotaMb = getGroupQuotaMb(storagePrefs, grp.id);
                  const usedBytes = storagePrefs.usedBytesByGroup[grp.id] ?? 0;
                  const pct = Math.min(
                    100,
                    Math.round((usedBytes / (quotaMb * 1024 * 1024)) * 100),
                  );
                  return (
                    <div key={grp.id} className="card">
                      <div className="card-body stack">
                        <div className="row-between">
                          <strong>{grp.name}</strong>
                          <span className="muted tabular">
                            {formatBytes(usedBytes)} / {quotaMb} MB ({pct}%)
                          </span>
                        </div>
                        <div className="progress-bar">
                          <div style={{ width: `${pct}%` }} />
                        </div>
                        <label className="settings-field">
                          <span>Cache Quota (MB)</span>
                          <input
                            type="range"
                            min={256}
                            max={16384}
                            step={256}
                            value={quotaMb}
                            onChange={(e) => setGroupQuotaMb(grp.id, Number(e.target.value))}
                          />
                        </label>
                        <div className="row">
                          <button
                            type="button"
                            className="button button-danger-quiet"
                            onClick={() => {
                              clearGroupCache(grp.id);
                              toast.success(`Cleared LRU cache for ${grp.name}`);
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
