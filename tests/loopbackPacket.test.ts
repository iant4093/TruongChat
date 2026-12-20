import { expect, it } from 'vitest';
import {
  LOOPBACK_CODEC_AV1,
  LOOPBACK_CODEC_HEVC,
  LOOPBACK_FLAG_FALLBACK_1080P,
  LOOPBACK_FLAG_KEYFRAME,
  LOOPBACK_VIDEO_HEADER_BYTES,
  LOOPBACK_VIDEO_MAGIC,
  LOOPBACK_VIDEO_VERSION,
  parseLoopbackVideoPacket,
} from '../src/types/ipc';

function buildTcv1Frame(opts: {
  codecByte: number;
  flags: number;
  width: number;
  height: number;
  gopId: number;
  ptsUs: bigint;
  audioOffsetUs: bigint;
  payload: number[];
}): ArrayBuffer {
  const buf = new ArrayBuffer(LOOPBACK_VIDEO_HEADER_BYTES + opts.payload.length);
  const bytes = new Uint8Array(buf);
  const view = new DataView(buf);
  bytes.set(LOOPBACK_VIDEO_MAGIC, 0);
  view.setUint8(4, LOOPBACK_VIDEO_VERSION);
  view.setUint8(5, opts.codecByte);
  view.setUint8(6, opts.flags);
  view.setUint8(7, 0);
  view.setUint16(8, opts.width, true);
  view.setUint16(10, opts.height, true);
  view.setUint32(12, opts.gopId, true);
  view.setBigUint64(16, opts.ptsUs, true);
  view.setBigInt64(24, opts.audioOffsetUs, true);
  bytes.set(opts.payload, LOOPBACK_VIDEO_HEADER_BYTES);
  return buf;
}

it('parses TCV1 32-byte little-endian binary frames identically to Rust', () => {
  const frame = buildTcv1Frame({
    codecByte: LOOPBACK_CODEC_HEVC,
    flags: LOOPBACK_FLAG_KEYFRAME,
    width: 3840,
    height: 2160,
    gopId: 42,
    ptsUs: 1_234_567_890n,
    audioOffsetUs: -18_500n,
    payload: [0x00, 0x00, 0x00, 0x01, 0x26, 0x01],
  });

  const parsed = parseLoopbackVideoPacket(frame);
  expect(parsed).not.toBeNull();
  expect(parsed!.version).toBe(1);
  expect(parsed!.codec).toBe('Hevc');
  expect(parsed!.is_keyframe).toBe(true);
  expect(parsed!.is_fallback_1080p).toBe(false);
  expect(parsed!.width).toBe(3840);
  expect(parsed!.height).toBe(2160);
  expect(parsed!.gop_id).toBe(42);
  expect(parsed!.pts_us).toBe(1_234_567_890n);
  expect(parsed!.audio_clock_offset_us).toBe(-18_500n);
  expect(Array.from(parsed!.payload)).toEqual([0x00, 0x00, 0x00, 0x01, 0x26, 0x01]);
});

it('parses fallback 1080p AV1 delta frame and rejects malformed headers', () => {
  const frame = buildTcv1Frame({
    codecByte: LOOPBACK_CODEC_AV1,
    flags: LOOPBACK_FLAG_FALLBACK_1080P,
    width: 1920,
    height: 1080,
    gopId: 99,
    ptsUs: 9_876_543n,
    audioOffsetUs: 420n,
    payload: [0x12, 0x00, 0x0a],
  });

  const parsed = parseLoopbackVideoPacket(frame);
  expect(parsed).not.toBeNull();
  expect(parsed!.codec).toBe('Av1');
  expect(parsed!.is_keyframe).toBe(false);
  expect(parsed!.is_fallback_1080p).toBe(true);
  expect(Array.from(parsed!.payload)).toEqual([0x12, 0x00, 0x0a]);

  // Truncated buffer rejected
  expect(parseLoopbackVideoPacket(new ArrayBuffer(16))).toBeNull();

  // Bad magic rejected
  const bad = new Uint8Array(frame.slice(0));
  bad[0] = 0x00;
  expect(parseLoopbackVideoPacket(bad.buffer)).toBeNull();
});
