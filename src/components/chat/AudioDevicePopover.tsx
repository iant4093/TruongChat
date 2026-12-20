import React, { useEffect, useMemo, useRef } from 'react';
import { Check, Headphones, Mic } from 'lucide-react';
import type { VoiceConfig } from '../../types/ipc';
import { useChatStore } from '../../store/useChatStore';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { toast } from '../../store/feedback';

export type AudioDevicePopoverKind = 'input' | 'output';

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

const FALLBACK_INPUT_DEVICES: ReadonlyArray<{ id: string; name: string }> = [
  { id: 'MacBook Pro Microphone', name: 'MacBook Pro Microphone' },
  { id: 'USB Microphone', name: 'USB Microphone' },
];

const FALLBACK_OUTPUT_DEVICES: ReadonlyArray<{ id: string; name: string }> = [
  { id: 'Default Speakers / Headphones', name: 'Default Speakers / Headphones' },
  { id: 'MacBook Pro Speakers', name: 'MacBook Pro Speakers' },
];

export const AudioDevicePopover: React.FC<{
  kind: AudioDevicePopoverKind;
  containerRef: React.RefObject<HTMLElement | null>;
  onClose: (restoreFocus?: boolean) => void;
}> = ({ kind, containerRef, onClose }) => {
  const audioDevices = useChatStore((s) => s.audioDevices);
  const voiceConfig = useChatStore((s) => s.voiceConfig);
  const audioPrefs = useChatStore((s) => s.audioPrefs);
  const lockStatus = useChatStore((s) => s.lockStatus);
  const loadAudioState = useChatStore((s) => s.loadAudioState);
  const saveVoiceConfig = useChatStore((s) => s.saveVoiceConfig);
  const didFetchRef = useRef(false);
  const onCloseRef = useRef(onClose);

  useEffect(() => {
    onCloseRef.current = onClose;
  }, [onClose]);

  const isInput = kind === 'input';

  useEffect(() => {
    if (didFetchRef.current || audioDevices.length > 0) return;
    didFetchRef.current = true;
    void loadAudioState();
  }, [audioDevices.length, loadAudioState]);

  useEffect(() => {
    if (lockStatus.locked) {
      onCloseRef.current(false);
    }
  }, [lockStatus.locked]);

  useEffect(() => {
    const token = pushEscapeLayer();
    const onDown = (e: MouseEvent) => {
      if (containerRef.current && !containerRef.current.contains(e.target as Node)) {
        onCloseRef.current(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isTopEscapeLayer(token)) {
        e.preventDefault();
        e.stopPropagation();
        onCloseRef.current(true);
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(token);
    };
  }, [containerRef]);

  const devices = useMemo(() => {
    const live = audioDevices.filter((d) => d.is_input === isInput);
    if (live.length > 0) {
      return live.map((d) => ({
        id: d.id,
        name: d.name,
        isDefault: d.is_default,
      }));
    }
    const base = isInput ? FALLBACK_INPUT_DEVICES : FALLBACK_OUTPUT_DEVICES;
    const currentFallback = isInput ? audioPrefs.inputDevice : audioPrefs.outputDevice;
    const list = base.map((d) => ({ id: d.id, name: d.name, isDefault: false }));
    if (currentFallback && !list.some((d) => d.id === currentFallback)) {
      list.unshift({ id: currentFallback, name: currentFallback, isDefault: false });
    }
    return list;
  }, [audioDevices, isInput, audioPrefs.inputDevice, audioPrefs.outputDevice]);

  const activeDeviceId = useMemo(() => {
    const configured = isInput ? voiceConfig?.input_device_id : voiceConfig?.output_device_id;
    if (configured && devices.some((d) => d.id === configured)) {
      return configured;
    }
    const pref = isInput ? audioPrefs.inputDevice : audioPrefs.outputDevice;
    if (pref && devices.some((d) => d.id === pref)) {
      return pref;
    }
    return devices.find((d) => d.isDefault)?.id ?? devices[0]?.id ?? null;
  }, [isInput, voiceConfig, audioPrefs.inputDevice, audioPrefs.outputDevice, devices]);

  const handleSelect = async (deviceId: string, deviceName: string) => {
    if (lockStatus.locked) {
      onClose(false);
      return;
    }
    const baseConfig: VoiceConfig = voiceConfig ?? {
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
    const nextConfig: VoiceConfig = isInput
      ? { ...baseConfig, input_device_id: deviceId }
      : { ...baseConfig, output_device_id: deviceId };
    onClose(true);
    try {
      await saveVoiceConfig(nextConfig);
      toast.success(`${isInput ? 'Input' : 'Output'}: ${deviceName}`);
    } catch (err) {
      toast.error(err, 'Could not switch audio device');
    }
  };

  return (
    <div
      className="panel chat-audio-device-popover"
      role="dialog"
      aria-label={isInput ? 'Input devices' : 'Output devices'}
      onClick={(e) => e.stopPropagation()}
    >
      <div className="chat-audio-device-header">
        {isInput ? <Mic size={13} aria-hidden="true" /> : <Headphones size={13} aria-hidden="true" />}
        <span>{isInput ? 'Input Device' : 'Output Device'}</span>
      </div>
      <div className="chat-audio-device-divider" aria-hidden="true" />
      <div
        className="chat-audio-device-list"
        role="radiogroup"
        aria-label={isInput ? 'Select input device' : 'Select output device'}
      >
        {devices.map((device) => {
          const active = device.id === activeDeviceId;
          return (
            <button
              key={device.id}
              type="button"
              role="radio"
              aria-checked={active}
              className={`chat-audio-device-option${active ? ' is-active' : ''}`}
              onClick={() => void handleSelect(device.id, device.name)}
            >
              <span className="chat-audio-device-name" title={device.name}>
                {device.name}
              </span>
              {active && (
                <Check
                  size={13}
                  className="chat-audio-device-check"
                  aria-hidden="true"
                />
              )}
            </button>
          );
        })}
      </div>
    </div>
  );
};
