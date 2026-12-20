import type { VideoCodec, ViewerCodecCapabilities } from '../types/ipc';
import type {
  DecoderBackend,
  WorkerOutboundMessage,
  WorkerStreamMetrics,
} from '../workers/videoDecoderWorker';

export type { DecoderBackend, WorkerStreamMetrics };

const DEFAULT_FALLBACK_CAPABILITIES: ViewerCodecCapabilities = {
  supports_av1_hw: false,
  supports_hevc_hw: false,
  supports_h264_hw: true,
  max_width: 3840,
  max_height: 2160,
};

const CODEC_PROBE_CONFIGS = {
  av1: 'av01.0.12M.08',
  hevc: 'hvc1.1.6.L153.B0',
  h264: 'avc1.640034',
} as const;

/**
 * Probes hardware-accelerated WebCodecs VideoDecoder support for AV1, HEVC, and H.264 High 5.2.
 * Safely returns fallback defaults in environments without WebCodecs (e.g. jsdom / Vitest).
 */
export async function probeViewerCodecCapabilities(): Promise<ViewerCodecCapabilities> {
  if (typeof VideoDecoder === 'undefined' || typeof VideoDecoder.isConfigSupported !== 'function') {
    return { ...DEFAULT_FALLBACK_CAPABILITIES };
  }

  const probe = async (codec: string): Promise<boolean> => {
    try {
      const res = await VideoDecoder.isConfigSupported({
        codec,
        hardwareAcceleration: 'prefer-hardware',
        codedWidth: 3840,
        codedHeight: 2160,
      });
      return Boolean(res.supported);
    } catch {
      return false;
    }
  };

  const [supportsAv1, supportsHevc, supportsH264] = await Promise.all([
    probe(CODEC_PROBE_CONFIGS.av1),
    probe(CODEC_PROBE_CONFIGS.hevc),
    probe(CODEC_PROBE_CONFIGS.h264),
  ]);

  return {
    supports_av1_hw: supportsAv1,
    supports_hevc_hw: supportsHevc,
    supports_h264_hw: supportsH264 || (!supportsAv1 && !supportsHevc),
    max_width: 3840,
    max_height: 2160,
  };
}

export interface VideoStageCallbacks {
  onStats?: (stats: WorkerStreamMetrics) => void;
  onStatus?: (
    status: 'connecting' | 'connected' | 'disconnected' | 'error',
    backend: DecoderBackend,
    message?: string,
  ) => void;
}

/**
 * Main-thread lifecycle wrapper for the dedicated WebCodecs OffscreenCanvas worker.
 * Never decodes frames on the main thread; transfers canvas control once and forwards
 * only resize commands and throttled stats snapshots.
 */
export class VideoStageClient {
  private worker: Worker | null = null;
  private transferredCanvas: WeakSet<HTMLCanvasElement> = new WeakSet();
  private callbacks: VideoStageCallbacks;
  private active = false;

  constructor(callbacks: VideoStageCallbacks = {}) {
    this.callbacks = callbacks;
  }

  setCallbacks(callbacks: VideoStageCallbacks): void {
    this.callbacks = callbacks;
  }

  start(
    canvas: HTMLCanvasElement,
    wsUrl: string,
    token: string,
    options?: { codec?: VideoCodec; width?: number; height?: number },
  ): boolean {
    this.stop();
    if (typeof Worker === 'undefined' || typeof canvas.transferControlToOffscreen !== 'function') {
      this.callbacks.onStatus?.(
        'error',
        'none',
        'OffscreenCanvas Web Worker is unavailable in this environment.',
      );
      return false;
    }

    if (this.transferredCanvas.has(canvas)) {
      // A canvas element can only transfer control once in its lifetime.
      return false;
    }

    try {
      const offscreen = canvas.transferControlToOffscreen();
      this.transferredCanvas.add(canvas);

      const rect = canvas.getBoundingClientRect();
      const dpr = typeof window !== 'undefined' ? window.devicePixelRatio || 1 : 1;
      offscreen.width = Math.max(1, Math.round((rect.width || 1280) * dpr));
      offscreen.height = Math.max(1, Math.round((rect.height || 720) * dpr));

      const worker = new Worker(new URL('../workers/videoDecoderWorker.ts', import.meta.url), {
        type: 'module',
      });
      worker.onmessage = (event: MessageEvent<WorkerOutboundMessage>) => {
        if (this.worker !== worker || !this.active) return;
        const msg = event.data;
        if (msg.type === 'stats') {
          this.callbacks.onStats?.(msg.stats);
        } else if (msg.type === 'status') {
          this.callbacks.onStatus?.(msg.status, msg.backend, msg.message);
        }
      };
      worker.onerror = () => {
        if (this.worker !== worker || !this.active) return;
        this.callbacks.onStatus?.('error', 'none', 'Video decoder worker encountered an error.');
      };

      worker.postMessage(
        {
          type: 'init',
          canvas: offscreen,
          wsUrl,
          token,
          codec: options?.codec,
          width: options?.width,
          height: options?.height,
        },
        [offscreen],
      );
      this.worker = worker;
      this.active = true;
      return true;
    } catch (err) {
      const message = err instanceof Error ? err.message : 'Failed to initialize video worker.';
      this.callbacks.onStatus?.('error', 'none', message);
      return false;
    }
  }

  resize(width: number, height: number): void {
    if (!this.worker || !this.active) return;
    this.worker.postMessage({
      type: 'resize',
      width: Math.max(1, Math.round(width)),
      height: Math.max(1, Math.round(height)),
    });
  }

  stop(): void {
    const worker = this.worker;
    if (!worker) return;
    this.worker = null;
    this.active = false;
    worker.onmessage = null;
    worker.onerror = null;
    try {
      worker.postMessage({ type: 'stop' });
      worker.terminate();
    } catch {
      // Ignore teardown race.
    }
  }

  isRunning(): boolean {
    return this.active;
  }
}
