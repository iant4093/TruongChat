//! Cross-platform audio device enumeration via `cpal 0.18.2`, Bluetooth HFP heuristic
//! detection, conflict checking, and hot-swap endpoint watcher.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{DeviceDescription, InterfaceType};
use tokio::sync::mpsc;
use truongchat_protocol::AudioDeviceInfo;

use crate::AudioEngineError;

/// Keywords that indicate a Bluetooth Hands-Free Profile (HFP/HSP) or narrowband AG Audio device.
const BT_HFP_KEYWORDS: &[&str] = &[
    "hands-free",
    "hands free",
    "hfp",
    "ag audio",
    "headset",
    "bluetooth",
    "airpods",
    "bose qc",
    "wh-1000",
    "wf-1000",
    "buds",
];

/// Keywords strongly identifying a Bluetooth audio output device (including A2DP stereo sinks).
const BT_OUTPUT_KEYWORDS: &[&str] = &[
    "bluetooth",
    "airpods",
    "hands-free",
    "hands free",
    "hfp",
    "a2dp",
    "wireless headset",
    "wh-1000",
    "wf-1000",
    "bose qc",
    "buds",
];

/// Heuristic detector flagging Bluetooth Hands-Free Profile (HFP / AG Audio / Headset) devices.
///
/// Pairing a Bluetooth microphone (HFP) with Bluetooth headphones forces the OS to switch the
/// entire headset from stereo A2DP to muffled 8/16 kHz mono HFP.
#[must_use]
pub fn detect_bluetooth_hfp(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    // Explicitly flag obvious HFP/Hands-Free/Headset/AG Audio strings.
    if lower.contains("hands-free")
        || lower.contains("hands free")
        || lower.contains("hfp")
        || lower.contains("ag audio")
        || lower.contains("hsp")
    {
        return true;
    }
    // AirPods / wireless buds exposed as an input or tagged headset use HFP.
    BT_HFP_KEYWORDS.iter().any(|kw| lower.contains(kw)) && !lower.contains("stereo")
}

/// Checks whether a device name looks like a Bluetooth output endpoint.
#[must_use]
pub fn detect_bluetooth_output(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    BT_OUTPUT_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

/// Returns `true` when the selected input/output pair is likely to trigger a Bluetooth HFP
/// quality downgrade (e.g. AirPods mic + AirPods output, or Hands-Free input + BT output).
#[must_use]
pub fn has_bluetooth_hfp_conflict(input: &AudioDeviceInfo, output: &AudioDeviceInfo) -> bool {
    if !input.is_input || output.is_input {
        return false;
    }
    if !input.is_bluetooth_hfp {
        return false;
    }
    if output.is_bluetooth_hfp || detect_bluetooth_output(&output.name) {
        return true;
    }
    // Also detect same-base-name wireless headset pairs (e.g. "WH-1000XM5" + "WH-1000XM5").
    let in_norm = normalize_device_base(&input.name);
    let out_norm = normalize_device_base(&output.name);
    !in_norm.is_empty() && in_norm == out_norm
}

fn normalize_device_base(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let stripped = lower
        .replace("hands-free ag audio", "")
        .replace("hands-free", "")
        .replace("hands free", "")
        .replace("stereo", "")
        .replace("headset", "")
        .replace("headphones", "")
        .replace("microphone", "")
        .replace("mic", "");
    stripped
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn classify_hfp(desc: &DeviceDescription, is_input: bool) -> bool {
    let by_name = detect_bluetooth_hfp(desc.name());
    let is_bt_interface = desc.interface_type() == InterfaceType::Bluetooth;
    if is_input && is_bt_interface {
        return true;
    }
    by_name || (is_bt_interface && desc.name().to_ascii_lowercase().contains("hands"))
}

/// Enumerates all available OS audio capture and playback devices via `cpal 0.18.2`.
pub fn enumerate_audio_devices() -> Result<Vec<AudioDeviceInfo>, AudioEngineError> {
    let host = cpal::default_host();
    let default_in_id = host
        .default_input_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string());
    let default_out_id = host
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string());

    let mut out = Vec::new();
    let devices = host.devices().map_err(|e| {
        AudioEngineError::Backend(format!("failed to enumerate audio devices: {e}"))
    })?;

    for device in devices {
        let Ok(desc) = device.description() else {
            continue;
        };
        let id = device
            .id()
            .map(|id| id.to_string())
            .unwrap_or_else(|_| desc.name().to_owned());
        let name = desc.name().to_owned();

        if device.supports_input() {
            let (sample_rate_hz, channels) = device
                .default_input_config()
                .map(|c| (c.sample_rate(), c.channels()))
                .unwrap_or((48_000, 1));
            out.push(AudioDeviceInfo {
                id: id.clone(),
                name: name.clone(),
                is_input: true,
                is_default: default_in_id.as_deref() == Some(id.as_str()),
                is_bluetooth_hfp: classify_hfp(&desc, true),
                sample_rate_hz,
                channels,
            });
        }

        if device.supports_output() {
            let (sample_rate_hz, channels) = device
                .default_output_config()
                .map(|c| (c.sample_rate(), c.channels()))
                .unwrap_or((48_000, 2));
            out.push(AudioDeviceInfo {
                id: id.clone(),
                name,
                is_input: false,
                is_default: default_out_id.as_deref() == Some(id.as_str()),
                is_bluetooth_hfp: classify_hfp(&desc, false),
                sample_rate_hz,
                channels,
            });
        }
    }

    Ok(out)
}

/// Monitors OS audio-endpoint additions, removals, and default-device changes to trigger
/// seamless mid-call hot-swaps without tearing down QUIC sessions.
pub struct AudioDeviceWatcher {
    stop_flag: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl AudioDeviceWatcher {
    /// Starts polling the OS audio host on a background task (every `poll_interval`).
    /// Emits the full updated device list whenever any device is added, removed, or changes default.
    #[must_use]
    pub fn start(poll_interval: Duration) -> (Self, mpsc::Receiver<Vec<AudioDeviceInfo>>) {
        let (tx, rx) = mpsc::channel(8);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let interval = poll_interval.max(Duration::from_millis(250));

        let task = tokio::spawn(async move {
            let mut last_snapshot = enumerate_audio_devices().unwrap_or_default();
            while !stop_clone.load(Ordering::Relaxed) {
                tokio::time::sleep(interval).await;
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(current) = enumerate_audio_devices() else {
                    continue;
                };
                if current != last_snapshot {
                    last_snapshot = current.clone();
                    if tx.send(current).await.is_err() {
                        break;
                    }
                }
            }
        });

        (
            Self {
                stop_flag,
                task: Some(task),
            },
            rx,
        )
    }

    /// Stops the background watcher task cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

impl Drop for AudioDeviceWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Helper comparing two device lists to detect whether a hot-swap rebuild is needed.
#[must_use]
pub fn did_devices_change(prev: &[AudioDeviceInfo], next: &[AudioDeviceInfo]) -> bool {
    prev != next
}
