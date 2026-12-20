import {
  parseLoopbackVideoPacket,
  type StreamQualityRung,
  type VideoCodec,
} from '../types/ipc';

// Minimal local WebGPU interfaces so TypeScript compiles strictly without @webgpu/types.
interface GpuTextureLike {
  createView: () => unknown;
}
interface GpuCanvasContextLike {
  configure: (config: {
    device: GpuDeviceLike;
    format: string;
    alphaMode?: 'opaque' | 'premultiplied';
  }) => void;
  getCurrentTexture: () => GpuTextureLike;
}
type GpuBindGroupLike = object;
type GpuBindGroupLayoutLike = object;
interface GpuRenderPassEncoderLike {
  setPipeline: (pipeline: unknown) => void;
  setBindGroup: (index: number, group: GpuBindGroupLike) => void;
  draw: (vertexCount: number) => void;
  end: () => void;
}
interface GpuCommandEncoderLike {
  beginRenderPass: (descriptor: {
    colorAttachments: Array<{
      view: unknown;
      clearValue: { r: number; g: number; b: number; a: number };
      loadOp: 'clear';
      storeOp: 'store';
    }>;
  }) => GpuRenderPassEncoderLike;
  finish: () => unknown;
}
interface GpuRenderPipelineLike {
  getBindGroupLayout: (index: number) => GpuBindGroupLayoutLike;
}
interface GpuDeviceLike {
  createShaderModule: (descriptor: { code: string }) => unknown;
  createRenderPipeline: (descriptor: unknown) => GpuRenderPipelineLike;
  createSampler: (descriptor: { magFilter: 'linear'; minFilter: 'linear' }) => unknown;
  importExternalTexture: (descriptor: { source: VideoFrame }) => unknown;
  createBindGroup: (descriptor: {
    layout: GpuBindGroupLayoutLike;
    entries: Array<{ binding: number; resource: unknown }>;
  }) => GpuBindGroupLike;
  createCommandEncoder: () => GpuCommandEncoderLike;
  queue: { submit: (buffers: unknown[]) => void };
  destroy?: () => void;
}
interface GpuAdapterLike {
  requestDevice: () => Promise<GpuDeviceLike>;
}
interface GpuNavigatorLike {
  gpu?: {
    requestAdapter: (opts?: { powerPreference?: string }) => Promise<GpuAdapterLike | null>;
    getPreferredCanvasFormat: () => string;
  };
}

export type DecoderBackend = 'webgpu' | 'webgl2' | '2d' | 'none';

export interface WorkerStreamMetrics {
  codec: VideoCodec;
  width: number;
  height: number;
  fps: number;
  bitrateKbps: number;
  decoderBackend: DecoderBackend;
  droppedFrames: number;
  droppedGops: number;
  activeRung: StreamQualityRung;
  wsConnected: boolean;
  awaitingKeyframe: boolean;
}

export type WorkerInboundMessage =
  | {
      type: 'init';
      canvas: OffscreenCanvas;
      wsUrl: string;
      token: string;
      codec?: VideoCodec;
      width?: number;
      height?: number;
    }
  | { type: 'resize'; width: number; height: number }
  | { type: 'stop' };

export type WorkerOutboundMessage =
  | { type: 'stats'; stats: WorkerStreamMetrics }
  | {
      type: 'status';
      status: 'connecting' | 'connected' | 'disconnected' | 'error';
      backend: DecoderBackend;
      message?: string;
    };

const CODEC_STRING_MAP: Record<VideoCodec, string> = {
  Av1: 'av01.0.12M.08',
  Hevc: 'hvc1.1.6.L153.B0',
  H264: 'avc1.640034',
};

const SYNC_TOLERANCE_US = 25_000n; // ±25 ms pacing window
const MAX_QUEUED_FRAMES = 8;
const MAX_DECODE_QUEUE_SIZE = 3;
const STATS_INTERVAL_MS = 500;
const RECONNECT_BASE_DELAY_MS = 250;
const RECONNECT_MAX_DELAY_MS = 2000;
const MAX_RECONNECT_ATTEMPTS = 5;

function safeCloseFrame(frame: VideoFrame): void {
  try {
    frame.close();
  } catch {
    // Ignore double-close or detached frame errors.
  }
}

const WGSL_SHADER = /* wgsl */ `
struct VertexOutput {
  @builtin(position) pos: vec4<f32>,
  @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOutput {
  var positions = array<vec2<f32>, 3>(
    vec2<f32>(-1.0, -1.0),
    vec2<f32>(3.0, -1.0),
    vec2<f32>(-1.0, 3.0)
  );
  var uvs = array<vec2<f32>, 3>(
    vec2<f32>(0.0, 1.0),
    vec2<f32>(2.0, 1.0),
    vec2<f32>(0.0, -1.0)
  );
  var out: VertexOutput;
  out.pos = vec4<f32>(positions[idx], 0.0, 1.0);
  out.uv = uvs[idx];
  return out;
}

@group(0) @binding(0) var video_sampler: sampler;
@group(0) @binding(1) var video_tex: texture_external;

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
  return textureSampleBaseClampToEdge(video_tex, video_sampler, in.uv);
}
`;

const GL_VERT_SRC = `
attribute vec2 a_pos;
varying vec2 v_uv;
void main() {
  v_uv = vec2((a_pos.x + 1.0) * 0.5, 1.0 - (a_pos.y + 1.0) * 0.5);
  gl_Position = vec4(a_pos, 0.0, 1.0);
}
`;

const GL_FRAG_SRC = `
precision mediump float;
varying vec2 v_uv;
uniform sampler2D u_frame;
void main() {
  gl_FragColor = texture2D(u_frame, v_uv);
}
`;

interface FrameRenderer {
  readonly backend: DecoderBackend;
  render(frame: VideoFrame): void;
  resize(width: number, height: number): void;
  dispose(): void;
}

function createWebGpuRenderer(
  canvas: OffscreenCanvas,
  device: GpuDeviceLike,
  context: GpuCanvasContextLike,
  format: string,
): FrameRenderer {
  context.configure({ device, format, alphaMode: 'opaque' });
  const module = device.createShaderModule({ code: WGSL_SHADER });
  const pipeline = device.createRenderPipeline({
    layout: 'auto',
    vertex: { module, entryPoint: 'vs_main' },
    fragment: {
      module,
      entryPoint: 'fs_main',
      targets: [{ format }],
    },
    primitive: { topology: 'triangle-list' },
  });
  const sampler = device.createSampler({ magFilter: 'linear', minFilter: 'linear' });
  const bindGroupLayout = pipeline.getBindGroupLayout(0);

  return {
    backend: 'webgpu',
    render(frame: VideoFrame) {
      try {
        const externalTexture = device.importExternalTexture({ source: frame });
        const bindGroup = device.createBindGroup({
          layout: bindGroupLayout,
          entries: [
            { binding: 0, resource: sampler },
            { binding: 1, resource: externalTexture },
          ],
        });
        const encoder = device.createCommandEncoder();
        const pass = encoder.beginRenderPass({
          colorAttachments: [
            {
              view: context.getCurrentTexture().createView(),
              clearValue: { r: 0.05, g: 0.05, b: 0.05, a: 1.0 },
              loadOp: 'clear',
              storeOp: 'store',
            },
          ],
        });
        pass.setPipeline(pipeline);
        pass.setBindGroup(0, bindGroup);
        pass.draw(3);
        pass.end();
        device.queue.submit([encoder.finish()]);
      } finally {
        safeCloseFrame(frame);
      }
    },
    resize(width: number, height: number) {
      canvas.width = Math.max(1, width);
      canvas.height = Math.max(1, height);
    },
    dispose() {
      device.destroy?.();
    },
  };
}

function compileShader(gl: WebGL2RenderingContext, type: number, source: string): WebGLShader {
  const shader = gl.createShader(type);
  if (!shader) throw new Error('Unable to create WebGL2 shader');
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    const info = gl.getShaderInfoLog(shader) ?? 'unknown error';
    gl.deleteShader(shader);
    throw new Error(`WebGL2 shader compile failed: ${info}`);
  }
  return shader;
}

function createWebGl2Renderer(canvas: OffscreenCanvas, gl: WebGL2RenderingContext): FrameRenderer {
  const vert = compileShader(gl, gl.VERTEX_SHADER, GL_VERT_SRC);
  const frag = compileShader(gl, gl.FRAGMENT_SHADER, GL_FRAG_SRC);
  const program = gl.createProgram();
  if (!program) throw new Error('Unable to create WebGL2 program');
  gl.attachShader(program, vert);
  gl.attachShader(program, frag);
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    throw new Error(`WebGL2 link failed: ${gl.getProgramInfoLog(program) ?? 'unknown'}`);
  }
  gl.deleteShader(vert);
  gl.deleteShader(frag);

  const posBuf = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, posBuf);
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);

  const posLoc = gl.getAttribLocation(program, 'a_pos');
  gl.enableVertexAttribArray(posLoc);
  gl.vertexAttribPointer(posLoc, 2, gl.FLOAT, false, 0, 0);

  const tex = gl.createTexture();
  gl.bindTexture(gl.TEXTURE_2D, tex);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);

  gl.useProgram(program);
  const uniformLoc = gl.getUniformLocation(program, 'u_frame');
  gl.uniform1i(uniformLoc, 0);

  return {
    backend: 'webgl2',
    render(frame: VideoFrame) {
      try {
        gl.viewport(0, 0, canvas.width, canvas.height);
        gl.activeTexture(gl.TEXTURE0);
        gl.bindTexture(gl.TEXTURE_2D, tex);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, frame);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
      } finally {
        safeCloseFrame(frame);
      }
    },
    resize(width: number, height: number) {
      canvas.width = Math.max(1, width);
      canvas.height = Math.max(1, height);
      gl.viewport(0, 0, canvas.width, canvas.height);
    },
    dispose() {
      gl.deleteTexture(tex);
      gl.deleteBuffer(posBuf);
      gl.deleteProgram(program);
    },
  };
}

function create2dRenderer(
  canvas: OffscreenCanvas,
  ctx: OffscreenCanvasRenderingContext2D,
): FrameRenderer {
  return {
    backend: '2d',
    render(frame: VideoFrame) {
      try {
        ctx.drawImage(frame, 0, 0, canvas.width, canvas.height);
      } finally {
        safeCloseFrame(frame);
      }
    },
    resize(width: number, height: number) {
      canvas.width = Math.max(1, width);
      canvas.height = Math.max(1, height);
    },
    dispose() {
      // Nothing to release for 2D context.
    },
  };
}

async function initRenderer(canvas: OffscreenCanvas): Promise<FrameRenderer | null> {
  // 1) Preferred zero-copy WebGPU path
  const gpuNav = (typeof navigator !== 'undefined' ? navigator : undefined) as
    | GpuNavigatorLike
    | undefined;
  if (gpuNav?.gpu) {
    try {
      const adapter = await gpuNav.gpu.requestAdapter({ powerPreference: 'high-performance' });
      if (adapter) {
        const device = await adapter.requestDevice();
        const context = canvas.getContext('webgpu') as unknown as GpuCanvasContextLike | null;
        if (context) {
          const format = gpuNav.gpu.getPreferredCanvasFormat();
          return createWebGpuRenderer(canvas, device, context, format);
        }
        device.destroy?.();
      }
    } catch {
      // Fall through to WebGL2 automatically (e.g. macOS 14-15 without WebGPU flag).
    }
  }

  // 2) Automatic WebGL2 texImage2D(VideoFrame) fallback
  try {
    const gl = canvas.getContext('webgl2', {
      alpha: false,
      antialias: false,
      desynchronized: true,
      powerPreference: 'high-performance',
    });
    if (gl) {
      return createWebGl2Renderer(canvas, gl);
    }
  } catch {
    // Fall through to 2D canvas.
  }

  // 3) Minimal 2D fallback
  const ctx2d = canvas.getContext('2d');
  if (ctx2d) {
    return create2dRenderer(canvas, ctx2d);
  }
  return null;
}

function isAllowedLoopbackWsUrl(rawUrl: string): boolean {
  try {
    const parsed = new URL(rawUrl);
    return (
      parsed.protocol === 'ws:' &&
      (parsed.hostname === '127.0.0.1' || parsed.hostname === '::1' || parsed.hostname === '[::1]')
    );
  } catch {
    return false;
  }
}

function buildAuthenticatedWsUrl(rawUrl: string, token: string): string {
  const parsed = new URL(rawUrl);
  if (token) {
    parsed.searchParams.set('token', token);
  }
  return parsed.toString();
}

interface QueuedFrame {
  frame: VideoFrame;
  targetPtsUs: bigint;
}

interface WorkerScope {
  onmessage: ((ev: MessageEvent<WorkerInboundMessage>) => void) | null;
  postMessage: (msg: WorkerOutboundMessage) => void;
}

const workerScope = self as unknown as WorkerScope;

let renderer: FrameRenderer | null = null;
let decoder: VideoDecoder | null = null;
let socket: WebSocket | null = null;
let statsTimer: ReturnType<typeof setInterval> | null = null;
let paceTimer: ReturnType<typeof setTimeout> | null = null;
let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
let currentAuthWsUrl: string | null = null;
let reconnectAttempts = 0;
let stoppedByClient = false;

let activeCodec: VideoCodec = 'H264';
let currentWidth = 0;
let currentHeight = 0;
let activeRung: StreamQualityRung = 'Primary4k60';
let awaitingKeyframe = true;
let lastGopId: number | null = null;
let wsConnected = false;

let baseMediaPtsUs: bigint | null = null;
let basePerfUs: bigint | null = null;
let latestAudioClockOffsetUs = 0n;

let renderedSinceStats = 0;
let bytesSinceStats = 0;
let lastStatsAtMs = 0;
let droppedFrames = 0;
let droppedGops = 0;
let currentFps = 0;
let currentBitrateKbps = 0;

const frameQueue: QueuedFrame[] = [];

function nowUs(): bigint {
  return BigInt(Math.round(performance.now() * 1000));
}

function emitStatus(
  status: 'connecting' | 'connected' | 'disconnected' | 'error',
  message?: string,
): void {
  workerScope.postMessage({
    type: 'status',
    status,
    backend: renderer?.backend ?? 'none',
    message,
  });
}

function emitStats(): void {
  const now = performance.now();
  const elapsedSec = Math.max(0.001, (now - lastStatsAtMs) / 1000);
  currentFps = Math.round((renderedSinceStats / elapsedSec) * 10) / 10;
  currentBitrateKbps = Math.round((bytesSinceStats * 8) / (elapsedSec * 1000));
  renderedSinceStats = 0;
  bytesSinceStats = 0;
  lastStatsAtMs = now;

  workerScope.postMessage({
    type: 'stats',
    stats: {
      codec: activeCodec,
      width: currentWidth,
      height: currentHeight,
      fps: currentFps,
      bitrateKbps: currentBitrateKbps,
      decoderBackend: renderer?.backend ?? 'none',
      droppedFrames,
      droppedGops,
      activeRung,
      wsConnected,
      awaitingKeyframe,
    },
  });
}

function flushFrameQueue(): void {
  while (frameQueue.length > 0) {
    const item = frameQueue.shift();
    if (item) safeCloseFrame(item.frame);
  }
  if (paceTimer !== null) {
    clearTimeout(paceTimer);
    paceTimer = null;
  }
}

function drainPacedFrames(): void {
  if (paceTimer !== null) {
    clearTimeout(paceTimer);
    paceTimer = null;
  }
  if (!renderer) {
    flushFrameQueue();
    return;
  }

  while (frameQueue.length > 0) {
    const next = frameQueue[0];
    if (baseMediaPtsUs === null || basePerfUs === null) {
      baseMediaPtsUs = next.targetPtsUs;
      basePerfUs = nowUs();
    }
    const elapsedUs = nowUs() - basePerfUs;
    const expectedPtsUs = baseMediaPtsUs + elapsedUs + latestAudioClockOffsetUs;
    const deltaUs = next.targetPtsUs - expectedPtsUs;

    if (deltaUs < -SYNC_TOLERANCE_US) {
      // Late by >25 ms: drop frame cleanly to stay real-time.
      const late = frameQueue.shift()!;
      safeCloseFrame(late.frame);
      droppedFrames += 1;
      continue;
    }

    if (deltaUs > SYNC_TOLERANCE_US) {
      // Early by >25 ms: hold briefly until playback clock catches up.
      const waitMs = Math.min(40, Math.max(1, Number((deltaUs - SYNC_TOLERANCE_US) / 1000n)));
      paceTimer = setTimeout(drainPacedFrames, waitMs);
      return;
    }

    frameQueue.shift();
    currentWidth = next.frame.displayWidth || currentWidth;
    currentHeight = next.frame.displayHeight || currentHeight;
    try {
      renderer.render(next.frame);
      renderedSinceStats += 1;
    } catch {
      safeCloseFrame(next.frame);
      droppedFrames += 1;
    }
  }
}

function enqueueDecodedFrame(frame: VideoFrame): void {
  if (!renderer) {
    safeCloseFrame(frame);
    return;
  }
  while (frameQueue.length >= MAX_QUEUED_FRAMES) {
    const oldest = frameQueue.shift();
    if (oldest) safeCloseFrame(oldest.frame);
    droppedFrames += 1;
  }
  frameQueue.push({ frame, targetPtsUs: BigInt(Math.max(0, frame.timestamp)) });
  drainPacedFrames();
}

function closeDecoder(): void {
  if (decoder) {
    try {
      if (decoder.state !== 'closed') {
        decoder.close();
      }
    } catch {
      // Ignore close race on teardown.
    }
    decoder = null;
  }
}

function configureDecoder(codec: VideoCodec, width: number, height: number): boolean {
  if (typeof VideoDecoder === 'undefined') {
    emitStatus('error', 'WebCodecs VideoDecoder is unavailable in this environment.');
    return false;
  }
  closeDecoder();
  activeCodec = codec;
  currentWidth = width;
  currentHeight = height;
  awaitingKeyframe = true;
  baseMediaPtsUs = null;
  basePerfUs = null;

  decoder = new VideoDecoder({
    output: enqueueDecodedFrame,
    error: () => {
      awaitingKeyframe = true;
      droppedGops += 1;
      baseMediaPtsUs = null;
      basePerfUs = null;
    },
  });

  decoder.configure({
    codec: CODEC_STRING_MAP[codec],
    codedWidth: width > 0 ? width : undefined,
    codedHeight: height > 0 ? height : undefined,
    hardwareAcceleration: 'prefer-hardware',
    optimizeForLatency: true,
  });
  return true;
}

function handleBinaryPacket(buffer: ArrayBuffer): void {
  const pkt = parseLoopbackVideoPacket(buffer);
  if (!pkt) return;

  bytesSinceStats += buffer.byteLength;
  activeRung = pkt.is_fallback_1080p ? 'Fallback1080p60' : 'Primary4k60';
  latestAudioClockOffsetUs = pkt.audio_clock_offset_us;

  // Track GoP continuity: unexpected jump without a keyframe requires waiting for next IDR.
  if (
    lastGopId !== null &&
    pkt.gop_id !== lastGopId &&
    pkt.gop_id !== lastGopId + 1 &&
    !pkt.is_keyframe
  ) {
    droppedGops += Math.max(1, pkt.gop_id - lastGopId - 1);
    awaitingKeyframe = true;
    lastGopId = pkt.gop_id;
    return;
  }

  const needsReconfigure =
    !decoder ||
    decoder.state === 'closed' ||
    pkt.codec !== activeCodec ||
    (pkt.is_keyframe && (pkt.width !== currentWidth || pkt.height !== currentHeight));

  if (needsReconfigure) {
    if (!pkt.is_keyframe) {
      awaitingKeyframe = true;
      return;
    }
    if (!configureDecoder(pkt.codec, pkt.width, pkt.height)) {
      return;
    }
  }

  if (awaitingKeyframe) {
    if (!pkt.is_keyframe) return;
    awaitingKeyframe = false;
  }

  // Explicit decoder queue backpressure: drop delta frames when GPU/decode falls behind
  // and wait for the next keyframe so transient spikes never cause multi-second drift.
  if (
    decoder &&
    decoder.state !== 'closed' &&
    decoder.decodeQueueSize > MAX_DECODE_QUEUE_SIZE &&
    !pkt.is_keyframe
  ) {
    droppedFrames += 1;
    awaitingKeyframe = true;
    return;
  }

  lastGopId = pkt.gop_id;
  try {
    decoder!.decode(
      new EncodedVideoChunk({
        type: pkt.is_keyframe ? 'key' : 'delta',
        timestamp: Number(pkt.pts_us),
        data: pkt.payload,
      }),
    );
  } catch {
    awaitingKeyframe = true;
    droppedGops += 1;
  }
}

function clearReconnectTimer(): void {
  if (reconnectTimer !== null) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
}

function closeSocket(): void {
  if (!socket) return;
  socket.onopen = null;
  socket.onmessage = null;
  socket.onerror = null;
  socket.onclose = null;
  try {
    socket.close();
  } catch {
    // Ignore close errors.
  }
  socket = null;
  wsConnected = false;
}

function scheduleReconnect(): void {
  if (stoppedByClient || !currentAuthWsUrl) return;
  if (reconnectAttempts >= MAX_RECONNECT_ATTEMPTS) {
    emitStatus('error', `Loopback video reconnect failed after ${MAX_RECONNECT_ATTEMPTS} attempts.`);
    return;
  }
  clearReconnectTimer();
  const delayMs = Math.min(
    RECONNECT_MAX_DELAY_MS,
    RECONNECT_BASE_DELAY_MS * Math.pow(2, reconnectAttempts),
  );
  reconnectAttempts += 1;
  emitStatus('connecting', `Reconnecting video stream (${reconnectAttempts}/${MAX_RECONNECT_ATTEMPTS})…`);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    if (stoppedByClient || !currentAuthWsUrl) return;
    openSocket();
  }, delayMs);
}

function openSocket(): void {
  if (!currentAuthWsUrl || stoppedByClient) return;
  closeSocket();
  const ws = new WebSocket(currentAuthWsUrl);
  ws.binaryType = 'arraybuffer';
  socket = ws;

  ws.onopen = () => {
    if (socket !== ws || stoppedByClient) return;
    wsConnected = true;
    reconnectAttempts = 0;
    awaitingKeyframe = true;
    lastGopId = null;
    baseMediaPtsUs = null;
    basePerfUs = null;
    emitStatus('connected');
  };

  ws.onmessage = (event) => {
    if (socket !== ws || stoppedByClient) return;
    if (event.data instanceof ArrayBuffer) {
      handleBinaryPacket(event.data);
    }
  };

  ws.onerror = () => {
    if (socket !== ws || stoppedByClient) return;
    wsConnected = false;
    emitStatus('error', 'Loopback video WebSocket error.');
  };

  ws.onclose = () => {
    if (socket !== ws) return;
    socket = null;
    wsConnected = false;
    if (stoppedByClient) {
      emitStatus('disconnected');
      return;
    }
    scheduleReconnect();
  };
}

function teardown(): void {
  stoppedByClient = true;
  clearReconnectTimer();
  currentAuthWsUrl = null;
  reconnectAttempts = 0;
  if (statsTimer !== null) {
    clearInterval(statsTimer);
    statsTimer = null;
  }
  closeSocket();
  closeDecoder();
  flushFrameQueue();
  renderer?.dispose();
  renderer = null;
  baseMediaPtsUs = null;
  basePerfUs = null;
  lastGopId = null;
  awaitingKeyframe = true;
}

async function start(msg: Extract<WorkerInboundMessage, { type: 'init' }>): Promise<void> {
  teardown();
  stoppedByClient = false;
  droppedFrames = 0;
  droppedGops = 0;
  renderedSinceStats = 0;
  bytesSinceStats = 0;
  lastStatsAtMs = performance.now();

  if (msg.codec) activeCodec = msg.codec;
  if (msg.width) currentWidth = msg.width;
  if (msg.height) currentHeight = msg.height;

  const initializedRenderer = await initRenderer(msg.canvas);
  if (stoppedByClient) {
    initializedRenderer?.dispose();
    return;
  }
  renderer = initializedRenderer;
  if (!renderer) {
    emitStatus('error', 'No OffscreenCanvas rendering backend (WebGPU/WebGL2/2D) available.');
    return;
  }

  if (!isAllowedLoopbackWsUrl(msg.wsUrl)) {
    emitStatus('error', 'Rejected non-loopback WebSocket URL for video worker.');
    return;
  }

  emitStatus('connecting');
  currentAuthWsUrl = buildAuthenticatedWsUrl(msg.wsUrl, msg.token);
  openSocket();

  statsTimer = setInterval(emitStats, STATS_INTERVAL_MS);
}

workerScope.onmessage = (event: MessageEvent<WorkerInboundMessage>) => {
  const data = event.data;
  if (data.type === 'init') {
    void start(data);
  } else if (data.type === 'resize') {
    renderer?.resize(data.width, data.height);
  } else if (data.type === 'stop') {
    teardown();
    emitStatus('disconnected');
  }
};
