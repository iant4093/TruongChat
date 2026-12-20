//! Soundboard mixer track supporting decoded `f32` 48 kHz mono/stereo clips and Ogg Opus blobs,
//! injecting simultaneously into local playback and the outbound voice stream.

use std::io::Cursor;

use opus_pure::{MAX_PACKET_SAMPLES, OggOpusReader, Trim};

use crate::graph::soft_clip_tanh;
use crate::{AUDIO_SAMPLE_RATE_HZ, AudioEngineError};

/// Decoded 48 kHz stereo-interleaved soundboard clip ready for simultaneous local playback
/// and outbound voice injection.
#[derive(Debug, Clone)]
pub struct DecodedSoundboardClip {
    pub id: String,
    pub pcm_stereo_48k: Vec<f32>,
    pub volume: f32,
}

#[inline]
fn sanitize_clip_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 2.0)
    } else {
        1.0
    }
}

impl DecodedSoundboardClip {
    /// Creates a clip from mono 48 kHz PCM samples (upmixed to interleaved stereo).
    #[must_use]
    pub fn from_mono_48k(id: impl Into<String>, mono: &[f32], volume: f32) -> Self {
        let mut stereo = Vec::with_capacity(mono.len() * 2);
        for &s in mono {
            let clean = if s.is_finite() { s } else { 0.0 };
            stereo.push(clean);
            stereo.push(clean);
        }
        Self {
            id: id.into(),
            pcm_stereo_48k: stereo,
            volume: sanitize_clip_volume(volume),
        }
    }

    /// Creates a clip from interleaved stereo 48 kHz PCM samples.
    #[must_use]
    pub fn from_stereo_48k(id: impl Into<String>, stereo: &[f32], volume: f32) -> Self {
        Self {
            id: id.into(),
            pcm_stereo_48k: stereo
                .iter()
                .map(|&s| if s.is_finite() { s } else { 0.0 })
                .collect(),
            volume: sanitize_clip_volume(volume),
        }
    }

    /// Decodes an Ogg Opus (`.opus`) byte blob into 48 kHz stereo-interleaved PCM.
    pub fn from_ogg_opus_bytes(
        id: impl Into<String>,
        bytes: &[u8],
        volume: f32,
    ) -> Result<Self, AudioEngineError> {
        let mut reader = OggOpusReader::new(Cursor::new(bytes)).map_err(|e| {
            AudioEngineError::Codec(format!("invalid Ogg Opus soundboard clip: {e}"))
        })?;
        let head = reader.head().clone();
        let channels = usize::from(head.channel_count.max(1));
        let mut decoder = head.decoder(AUDIO_SAMPLE_RATE_HZ as i32).map_err(|e| {
            AudioEngineError::Codec(format!("soundboard Opus decoder init failed: {e}"))
        })?;
        let mut trim = Trim::new(&head, AUDIO_SAMPLE_RATE_HZ as i32, channels).map_err(|e| {
            AudioEngineError::Codec(format!("soundboard Opus trim init failed: {e}"))
        })?;

        let mut block = vec![0.0f32; MAX_PACKET_SAMPLES * channels];
        let mut pcm_stereo = Vec::new();
        for pkt_res in reader.packets() {
            let pkt = pkt_res
                .map_err(|e| AudioEngineError::Codec(format!("Ogg Opus packet read error: {e}")))?;
            let n = decoder
                .decode(&pkt.data, MAX_PACKET_SAMPLES, &mut block)
                .map_err(|e| AudioEngineError::Codec(format!("Ogg Opus decode error: {e}")))?;
            let kept = trim.keep(&pkt, &block[..n * channels]);
            if channels == 1 {
                for &s in kept {
                    let clean = if s.is_finite() { s } else { 0.0 };
                    pcm_stereo.push(clean);
                    pcm_stereo.push(clean);
                }
            } else {
                for frame in kept.chunks_exact(channels) {
                    pcm_stereo.push(if frame[0].is_finite() { frame[0] } else { 0.0 });
                    pcm_stereo.push(if frame[1].is_finite() { frame[1] } else { 0.0 });
                }
            }
        }

        Ok(Self {
            id: id.into(),
            pcm_stereo_48k: pcm_stereo,
            volume: sanitize_clip_volume(volume),
        })
    }

    /// Approximate duration in milliseconds.
    #[must_use]
    pub fn duration_ms(&self) -> u32 {
        let frames = self.pcm_stereo_48k.len() / 2;
        ((frames as u64 * 1000) / u64::from(AUDIO_SAMPLE_RATE_HZ)) as u32
    }
}

struct ActiveClip {
    clip: DecodedSoundboardClip,
    local_cursor: usize,
    outbound_cursor: usize,
}

/// Manages active overlapping soundboard clips for simultaneous local playback and outbound
/// voice stream injection.
#[derive(Default)]
pub struct SoundboardTrack {
    active: Vec<ActiveClip>,
    master_volume: f32,
}

impl SoundboardTrack {
    /// Creates a new empty [`SoundboardTrack`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: Vec::with_capacity(8),
            master_volume: 0.8,
        }
    }

    /// Sets global soundboard volume (`0.0..=2.0`).
    pub fn set_master_volume(&mut self, volume: f32) {
        self.master_volume = if volume.is_finite() {
            volume.clamp(0.0, 2.0)
        } else {
            0.8
        };
    }

    /// Returns global soundboard volume.
    #[must_use]
    pub fn master_volume(&self) -> f32 {
        self.master_volume
    }

    /// Enqueues a decoded clip for simultaneous local playback and outbound voice mix.
    pub fn trigger(&mut self, clip: DecodedSoundboardClip) {
        // Bound concurrent overlapping clips to avoid runaway CPU/clipping.
        if self.active.len() >= 8 {
            self.active.remove(0);
        }
        self.active.push(ActiveClip {
            clip,
            local_cursor: 0,
            outbound_cursor: 0,
        });
    }

    /// Returns the number of clips still playing locally or outbound.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Immediately stops all playing soundboard clips.
    pub fn stop_all(&mut self) {
        self.active.clear();
    }

    /// Sums active clips into `out_stereo` (48 kHz interleaved stereo) for local speaker playback.
    /// Returns the number of active clips mixed.
    pub fn mix_local_stereo(&mut self, out_stereo: &mut [f32]) -> usize {
        let mut mixed = 0;
        for entry in &mut self.active {
            let src = &entry.clip.pcm_stereo_48k;
            if entry.local_cursor >= src.len() {
                continue;
            }
            let gain = entry.clip.volume * self.master_volume;
            let count = (src.len() - entry.local_cursor).min(out_stereo.len());
            for (dst, &s) in out_stereo[..count]
                .iter_mut()
                .zip(&src[entry.local_cursor..entry.local_cursor + count])
            {
                *dst += s * gain;
            }
            entry.local_cursor += count;
            mixed += 1;
        }
        for s in out_stereo.iter_mut() {
            *s = soft_clip_tanh(*s);
        }
        self.prune_finished();
        mixed
    }

    /// Sums active clips (downmixed to mono) into `out_mono` (48 kHz) for outbound voice injection.
    /// Returns the number of active clips mixed.
    pub fn mix_outbound_mono(&mut self, out_mono: &mut [f32]) -> usize {
        let mut mixed = 0;
        for entry in &mut self.active {
            let src = &entry.clip.pcm_stereo_48k;
            let avail_frames = src.len().saturating_sub(entry.outbound_cursor) / 2;
            if avail_frames == 0 {
                continue;
            }
            let gain = entry.clip.volume * self.master_volume;
            let frames = avail_frames.min(out_mono.len());
            for (i, dst) in out_mono.iter_mut().take(frames).enumerate() {
                let idx = entry.outbound_cursor + i * 2;
                let mono = 0.5 * (src[idx] + src[idx + 1]);
                *dst += mono * gain;
            }
            entry.outbound_cursor += frames * 2;
            mixed += 1;
        }
        for s in out_mono.iter_mut() {
            *s = soft_clip_tanh(*s);
        }
        self.prune_finished();
        mixed
    }

    /// Sums active clips (stereo interleaved) into `out_stereo` for outbound stereo music mode.
    pub fn mix_outbound_stereo(&mut self, out_stereo: &mut [f32]) -> usize {
        let mut mixed = 0;
        for entry in &mut self.active {
            let src = &entry.clip.pcm_stereo_48k;
            if entry.outbound_cursor >= src.len() {
                continue;
            }
            let gain = entry.clip.volume * self.master_volume;
            let count = (src.len() - entry.outbound_cursor).min(out_stereo.len());
            for (dst, &s) in out_stereo[..count]
                .iter_mut()
                .zip(&src[entry.outbound_cursor..entry.outbound_cursor + count])
            {
                *dst += s * gain;
            }
            entry.outbound_cursor += count;
            mixed += 1;
        }
        for s in out_stereo.iter_mut() {
            *s = soft_clip_tanh(*s);
        }
        self.prune_finished();
        mixed
    }

    fn prune_finished(&mut self) {
        self.active.retain(|entry| {
            let len = entry.clip.pcm_stereo_48k.len();
            entry.local_cursor < len || entry.outbound_cursor < len
        });
    }
}
