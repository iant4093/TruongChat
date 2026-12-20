//! Cross-platform `cpal 0.18.2` live audio stream I/O with strictly lock-free `rtrb` callbacks
//! (zero heap allocations, zero mutex locks, zero network I/O in RT threads), plus platform-gated
//! Windows per-process WASAPI loopback capture helper.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Sample, SampleFormat, Stream, StreamConfig};
use rtrb::{Consumer, Producer};

use crate::AudioEngineError;
use crate::graph::record_xrun;

/// Active OS audio input/output streams pushing/pulling strictly over lock-free `rtrb` rings.
///
/// Dropping this handle cleanly stops and releases the OS audio streams without affecting any
/// active QUIC network sessions.
pub struct LiveAudioStreams {
    input_stream: Option<Stream>,
    output_stream: Option<Stream>,
    input_sample_rate_hz: u32,
    input_channels: u16,
    output_sample_rate_hz: u32,
    output_channels: u16,
}

impl LiveAudioStreams {
    /// Opens live capture and playback streams for the requested device IDs (falling back to OS
    /// default devices when `None` or missing).
    pub fn start(
        input_device_id: Option<&str>,
        output_device_id: Option<&str>,
        capture_tx: Producer<f32>,
        playback_rx: Consumer<f32>,
        xrun_flag: Arc<AtomicBool>,
    ) -> Result<Self, AudioEngineError> {
        let host = cpal::default_host();

        let input_device = resolve_device(&host, input_device_id, true)?;
        let output_device = resolve_device(&host, output_device_id, false)?;

        let (input_stream, input_sample_rate_hz, input_channels) = match input_device {
            Some(dev) => {
                let (s, rate, ch) = build_input_stream(&dev, capture_tx, Arc::clone(&xrun_flag))?;
                s.play().map_err(|e| {
                    AudioEngineError::Backend(format!("failed to start input stream: {e}"))
                })?;
                (Some(s), rate, ch)
            }
            None => (None, crate::AUDIO_SAMPLE_RATE_HZ, 1),
        };

        let (output_stream, output_sample_rate_hz, output_channels) = match output_device {
            Some(dev) => {
                let (s, rate, ch) = build_output_stream(&dev, playback_rx, xrun_flag)?;
                s.play().map_err(|e| {
                    AudioEngineError::Backend(format!("failed to start output stream: {e}"))
                })?;
                (Some(s), rate, ch)
            }
            None => (None, crate::AUDIO_SAMPLE_RATE_HZ, 2),
        };

        Ok(Self {
            input_stream,
            output_stream,
            input_sample_rate_hz,
            input_channels,
            output_sample_rate_hz,
            output_channels,
        })
    }

    /// Returns the actual hardware capture sample rate in Hz.
    #[must_use]
    pub fn input_sample_rate_hz(&self) -> u32 {
        self.input_sample_rate_hz
    }

    /// Returns the hardware capture channel count.
    #[must_use]
    pub fn input_channels(&self) -> u16 {
        self.input_channels
    }

    /// Returns the actual hardware playback sample rate in Hz.
    #[must_use]
    pub fn output_sample_rate_hz(&self) -> u32 {
        self.output_sample_rate_hz
    }

    /// Returns the hardware playback channel count.
    #[must_use]
    pub fn output_channels(&self) -> u16 {
        self.output_channels
    }

    /// Returns whether a capture stream is currently active.
    #[must_use]
    pub fn has_input(&self) -> bool {
        self.input_stream.is_some()
    }

    /// Returns whether a playback stream is currently active.
    #[must_use]
    pub fn has_output(&self) -> bool {
        self.output_stream.is_some()
    }

    /// Stops and drops both OS audio streams.
    pub fn stop(&mut self) {
        self.input_stream = None;
        self.output_stream = None;
    }
}

fn resolve_device(
    host: &cpal::Host,
    preferred_id: Option<&str>,
    is_input: bool,
) -> Result<Option<Device>, AudioEngineError> {
    if let Some(target_id) = preferred_id {
        let devices = host
            .devices()
            .map_err(|e| AudioEngineError::Backend(format!("device lookup failed: {e}")))?;
        for dev in devices {
            let matches_dir = if is_input {
                dev.supports_input()
            } else {
                dev.supports_output()
            };
            if !matches_dir {
                continue;
            }
            if dev.id().ok().map(|id| id.to_string()).as_deref() == Some(target_id) {
                return Ok(Some(dev));
            }
        }
        tracing::warn!(
            target_id,
            is_input,
            "requested audio device not found; falling back to system default"
        );
    }

    Ok(if is_input {
        host.default_input_device()
    } else {
        host.default_output_device()
    })
}

fn build_input_stream(
    device: &Device,
    mut capture_tx: Producer<f32>,
    xrun_flag: Arc<AtomicBool>,
) -> Result<(Stream, u32, u16), AudioEngineError> {
    let supported = device
        .default_input_config()
        .map_err(|e| AudioEngineError::Backend(format!("default input config failed: {e}")))?;
    let sample_rate = supported.sample_rate();
    let channels = supported.channels();
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let err_flag = Arc::clone(&xrun_flag);

    let err_fn = move |_err| {
        record_xrun(&err_flag);
    };

    let ch = usize::from(channels.max(1));
    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _| {
                push_mono_downmix_rt(&mut capture_tx, data, ch, &xrun_flag);
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _| {
                push_mono_downmix_rt(&mut capture_tx, data, ch, &xrun_flag);
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            config,
            move |data: &[u16], _| {
                push_mono_downmix_rt(&mut capture_tx, data, ch, &xrun_flag);
            },
            err_fn,
            None,
        ),
        other => {
            return Err(AudioEngineError::Backend(format!(
                "unsupported input sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioEngineError::Backend(format!("failed to build input stream: {e}")))?;

    Ok((stream, sample_rate, channels))
}

fn build_output_stream(
    device: &Device,
    mut playback_rx: Consumer<f32>,
    xrun_flag: Arc<AtomicBool>,
) -> Result<(Stream, u32, u16), AudioEngineError> {
    let supported = device
        .default_output_config()
        .map_err(|e| AudioEngineError::Backend(format!("default output config failed: {e}")))?;
    let sample_rate = supported.sample_rate();
    let channels = supported.channels();
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let err_flag = Arc::clone(&xrun_flag);

    let err_fn = move |_err| {
        record_xrun(&err_flag);
    };

    let ch = usize::from(channels.max(1));
    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _| {
                pull_stereo_to_device_rt(&mut playback_rx, data, ch, &xrun_flag);
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            config,
            move |data: &mut [i16], _| {
                pull_stereo_to_device_rt(&mut playback_rx, data, ch, &xrun_flag);
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            config,
            move |data: &mut [u16], _| {
                pull_stereo_to_device_rt(&mut playback_rx, data, ch, &xrun_flag);
            },
            err_fn,
            None,
        ),
        other => {
            return Err(AudioEngineError::Backend(format!(
                "unsupported output sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioEngineError::Backend(format!("failed to build output stream: {e}")))?;

    Ok((stream, sample_rate, channels))
}

/// Strictly lock-free, allocation-free capture callback helper converting arbitrary channel counts
/// to mono `f32` and pushing into `rtrb`.
#[inline]
fn push_mono_downmix_rt<T>(
    tx: &mut Producer<f32>,
    data: &[T],
    channels: usize,
    xrun_flag: &AtomicBool,
) where
    T: Sample,
    f32: cpal::FromSample<T>,
{
    let inv = 1.0 / (channels as f32);
    let mut i = 0;
    while i + channels <= data.len() {
        let mut sum = 0.0f32;
        let mut c = 0;
        while c < channels {
            sum += f32::from_sample(data[i + c]);
            c += 1;
        }
        if tx.push(sum * inv).is_err() {
            record_xrun(xrun_flag);
        }
        i += channels;
    }
}

/// Strictly lock-free, allocation-free playback callback helper reading stereo interleaved `f32`
/// samples from `rtrb` and adapting to arbitrary output channel counts.
#[inline]
fn pull_stereo_to_device_rt<T>(
    rx: &mut Consumer<f32>,
    data: &mut [T],
    channels: usize,
    xrun_flag: &AtomicBool,
) where
    T: Sample + cpal::FromSample<f32>,
{
    let mut underrun = false;
    let mut i = 0;
    while i + channels <= data.len() {
        let left = match rx.pop() {
            Ok(s) => s,
            Err(_) => {
                underrun = true;
                0.0
            }
        };
        let right = match rx.pop() {
            Ok(s) => s,
            Err(_) => {
                underrun = true;
                0.0
            }
        };

        let left = if left.is_finite() { left } else { 0.0 };
        let right = if right.is_finite() { right } else { 0.0 };

        if channels == 1 {
            data[i] = T::from_sample((0.5 * (left + right)).clamp(-1.0, 1.0));
        } else {
            data[i] = T::from_sample(left.clamp(-1.0, 1.0));
            data[i + 1] = T::from_sample(right.clamp(-1.0, 1.0));
            let mut c = 2;
            while c < channels {
                data[i + c] = T::EQUILIBRIUM;
                c += 1;
            }
        }
        i += channels;
    }
    if underrun {
        record_xrun(xrun_flag);
    }
}

/// Windows 10 20H1+ per-process WASAPI loopback capture helper so screen shares capture ONLY the
/// target game/application PID (or process tree) without echoing TruongChat/Discord voice.
#[cfg(target_os = "windows")]
pub mod windows_loopback {
    use wasapi::{AudioClient, Direction, SampleType, StreamMode, WaveFormat};

    use crate::{AUDIO_SAMPLE_RATE_HZ, AudioEngineError};

    /// Handle wrapping a WASAPI application loopback capture client bound to a target PID.
    pub struct ProcessLoopbackCapture {
        target_pid: u32,
        include_tree: bool,
        client: AudioClient,
        wave_format: WaveFormat,
    }

    impl ProcessLoopbackCapture {
        /// Initializes a 48 kHz stereo `f32` loopback capture client targeting `target_pid`.
        ///
        /// When `include_tree` is `true`, captures audio from `target_pid` and all child
        /// processes spawned by it (ideal for launchers/games).
        pub fn open(target_pid: u32, include_tree: bool) -> Result<Self, AudioEngineError> {
            let mut client = AudioClient::new_application_loopback_client(target_pid, include_tree)
                .map_err(|e| {
                    AudioEngineError::Backend(format!(
                        "WASAPI process loopback init failed for PID {target_pid}: {e}"
                    ))
                })?;

            let wave_format = WaveFormat::new(
                32,
                32,
                SampleType::Float,
                AUDIO_SAMPLE_RATE_HZ as usize,
                2,
                None,
            );
            let mode = StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: 200_000, // 20 ms
            };
            client
                .initialize_client(&wave_format, Direction::Capture, mode, None)
                .map_err(|e| {
                    AudioEngineError::Backend(format!(
                        "WASAPI process loopback initialize_client failed: {e}"
                    ))
                })?;

            Ok(Self {
                target_pid,
                include_tree,
                client,
                wave_format,
            })
        }

        /// Starts streaming captured loopback frames.
        pub fn start(&self) -> Result<(), AudioEngineError> {
            self.client.start_stream().map_err(|e| {
                AudioEngineError::Backend(format!("WASAPI loopback start_stream failed: {e}"))
            })
        }

        /// Stops the loopback capture stream.
        pub fn stop(&self) -> Result<(), AudioEngineError> {
            self.client.stop_stream().map_err(|e| {
                AudioEngineError::Backend(format!("WASAPI loopback stop_stream failed: {e}"))
            })
        }

        /// Returns the target process ID being captured.
        #[must_use]
        pub fn target_pid(&self) -> u32 {
            self.target_pid
        }

        /// Returns whether child processes are included in capture.
        #[must_use]
        pub fn include_tree(&self) -> bool {
            self.include_tree
        }

        /// Returns the negotiated [`WaveFormat`].
        #[must_use]
        pub fn wave_format(&self) -> &WaveFormat {
            &self.wave_format
        }
    }
}
