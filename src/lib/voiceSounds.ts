/**
 * Subtle Discord-style Voice UI sound cues synthesized purely with the Web Audio API.
 * Zero external audio asset files needed. Gracefully no-ops in headless/test environments
 * where AudioContext is unavailable or blocked by autoplay policy.
 */

export type VoiceSoundKind = 'join' | 'leave' | 'mute' | 'unmute';

interface AudioContextLike {
  state: string;
  currentTime: number;
  destination: AudioNode;
  createOscillator: () => OscillatorNode;
  createGain: () => GainNode;
  resume?: () => Promise<void>;
}

let sharedCtx: AudioContextLike | null = null;

function getAudioContext(): AudioContextLike | null {
  if (typeof window === 'undefined') return null;
  if (sharedCtx) return sharedCtx;
  const win = window as unknown as {
    AudioContext?: new () => AudioContextLike;
    webkitAudioContext?: new () => AudioContextLike;
  };
  const Ctor = win.AudioContext ?? win.webkitAudioContext;
  if (typeof Ctor !== 'function') return null;
  try {
    sharedCtx = new Ctor();
    return sharedCtx;
  } catch {
    return null;
  }
}

function playTone(
  ctx: AudioContextLike,
  freqStart: number,
  freqEnd: number,
  startOffsetSec: number,
  durationSec: number,
  peakGain: number,
  type: OscillatorType = 'sine',
): void {
  const osc = ctx.createOscillator();
  const gain = ctx.createGain();
  const t0 = ctx.currentTime + startOffsetSec;
  const t1 = t0 + durationSec;

  osc.type = type;
  osc.frequency.setValueAtTime(freqStart, t0);
  if (freqEnd !== freqStart) {
    osc.frequency.exponentialRampToValueAtTime(Math.max(40, freqEnd), t1);
  }

  gain.gain.setValueAtTime(0.0001, t0);
  gain.gain.linearRampToValueAtTime(peakGain, t0 + 0.012);
  gain.gain.exponentialRampToValueAtTime(0.0001, t1);

  osc.connect(gain);
  gain.connect(ctx.destination);
  osc.start(t0);
  osc.stop(t1 + 0.02);
}

/**
 * Plays a gentle, low-volume synth cue for voice UI events.
 * Safe to call anywhere — completely no-op if `enabled` is false or AudioContext is missing.
 */
export function playVoiceSound(kind: VoiceSoundKind, enabled = true): void {
  if (!enabled) return;
  const ctx = getAudioContext();
  if (!ctx) return;

  try {
    if (ctx.state === 'suspended' && typeof ctx.resume === 'function') {
      void ctx.resume().catch(() => {});
    }

    switch (kind) {
      case 'join':
        // Warm rising two-note chime
        playTone(ctx, 440, 440, 0, 0.09, 0.045, 'sine');
        playTone(ctx, 587.33, 659.25, 0.075, 0.14, 0.05, 'sine');
        break;
      case 'leave':
        // Soft descending two-note chime
        playTone(ctx, 523.25, 493.88, 0, 0.09, 0.04, 'sine');
        playTone(ctx, 392, 329.63, 0.075, 0.15, 0.035, 'sine');
        break;
      case 'mute':
        // Subtle low muted tap
        playTone(ctx, 360, 260, 0, 0.08, 0.035, 'triangle');
        break;
      case 'unmute':
        // Subtle crisp upward tap
        playTone(ctx, 320, 480, 0, 0.08, 0.035, 'triangle');
        break;
    }
  } catch {
    // Ignore synth/audio errors in restricted environments.
  }
}
