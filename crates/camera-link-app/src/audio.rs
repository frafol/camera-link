//! Local playback of the phone microphone stream (raw PCM s16le, 48 kHz,
//! mono or stereo as announced by `AudioConfig`).
//!
//! Playback runs on a dedicated thread that owns the cpal output stream
//! (cpal streams are not `Send` on every platform). A missing or failing
//! audio device only sets an error string for the UI: it never crashes the
//! app and never blocks the video path. Samples are converted to the output
//! device's channel count and sample rate (linear interpolation) and queued
//! in a bounded buffer; when the phone runs ahead, the oldest audio is
//! dropped instead of growing latency without bound.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

enum AudioCommand {
    Config { sample_rate: u32, channels: u8 },
    Pcm(Vec<u8>),
    SetEnabled(bool),
    Stop,
}

/// Handle used by the UI thread; the actual stream lives on the audio thread.
pub struct AudioPlayer {
    tx: std::sync::mpsc::Sender<AudioCommand>,
    error: Arc<Mutex<Option<String>>>,
}

impl AudioPlayer {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<AudioCommand>();
        let error = Arc::new(Mutex::new(None));
        let thread_error = Arc::clone(&error);
        std::thread::spawn(move || audio_thread(rx, thread_error));
        Self { tx, error }
    }

    pub fn configure(&self, sample_rate: u32, channels: u8) {
        let _ = self.tx.send(AudioCommand::Config {
            sample_rate,
            channels,
        });
    }

    pub fn push_pcm(&self, pcm_s16le: Vec<u8>) {
        let _ = self.tx.send(AudioCommand::Pcm(pcm_s16le));
    }

    pub fn set_enabled(&self, enabled: bool) {
        let _ = self.tx.send(AudioCommand::SetEnabled(enabled));
    }

    /// Ends the current session's playback (stream dropped, queue cleared).
    pub fn stop(&self) {
        let _ = self.tx.send(AudioCommand::Stop);
    }

    /// Last playback problem as an i18n key, if any (e.g. no output device).
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|slot| slot.clone())
    }
}

fn set_error(slot: &Arc<Mutex<Option<String>>>, error: Option<String>) {
    if let Ok(mut slot) = slot.lock() {
        *slot = error;
    }
}

struct Playback {
    _stream: cpal::Stream,
    queue: Arc<Mutex<VecDeque<f32>>>,
    device_rate: u32,
    device_channels: usize,
    input: (u32, u8),
    resampler: Resampler,
}

fn audio_thread(rx: std::sync::mpsc::Receiver<AudioCommand>, error: Arc<Mutex<Option<String>>>) {
    let mut playback: Option<Playback> = None;
    let mut enabled = true;
    while let Ok(command) = rx.recv() {
        match command {
            AudioCommand::Config {
                sample_rate,
                channels,
            } => {
                if sample_rate == 0 || channels == 0 {
                    set_error(&error, Some("Invalid audio format from phone".into()));
                    continue;
                }
                if playback
                    .as_ref()
                    .is_some_and(|p| p.input == (sample_rate, channels))
                {
                    continue;
                }
                playback = None;
                match start_playback(sample_rate, channels) {
                    Ok(started) => {
                        link_core::log(&format!(
                            "audio playback {} Hz {} ch -> device {} Hz {} ch",
                            sample_rate, channels, started.device_rate, started.device_channels
                        ));
                        playback = Some(started);
                        set_error(&error, None);
                    }
                    Err(message) => {
                        link_core::log(&format!("audio playback unavailable: {message}"));
                        set_error(&error, Some(message));
                    }
                }
            }
            AudioCommand::Pcm(pcm) => {
                if !enabled {
                    continue;
                }
                if let Some(playback) = &mut playback {
                    let frames = decode_frames(&pcm, playback.input.1 as usize);
                    let mapped: Vec<Vec<f32>> = frames
                        .iter()
                        .map(|frame| map_channels(frame, playback.device_channels))
                        .collect();
                    let samples = playback.resampler.process(&mapped);
                    if let Ok(mut queue) = playback.queue.lock() {
                        queue.extend(samples);
                        // Bound latency to about one second of audio.
                        let cap = (playback.device_rate as usize)
                            .saturating_mul(playback.device_channels)
                            .max(1);
                        if queue.len() > cap {
                            let excess = queue.len() - cap / 2;
                            queue.drain(..excess);
                        }
                    }
                }
            }
            AudioCommand::SetEnabled(value) => {
                enabled = value;
                if !enabled {
                    if let Some(playback) = &playback {
                        if let Ok(mut queue) = playback.queue.lock() {
                            queue.clear();
                        }
                    }
                }
            }
            AudioCommand::Stop => {
                playback = None;
                set_error(&error, None);
            }
        }
    }
}

fn start_playback(sample_rate: u32, channels: u8) -> Result<Playback, String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "No audio output device found".to_string())?;
    let supported = device
        .default_output_config()
        .map_err(|_| "No audio output device found".to_string())?;
    let device_rate = supported.sample_rate().0;
    let device_channels = supported.channels() as usize;
    let sample_format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let queue = Arc::new(Mutex::new(VecDeque::<f32>::new()));
    let stream = match sample_format {
        cpal::SampleFormat::F32 => build_stream::<f32>(&device, &config, Arc::clone(&queue)),
        cpal::SampleFormat::I16 => build_stream::<i16>(&device, &config, Arc::clone(&queue)),
        cpal::SampleFormat::U16 => build_stream::<u16>(&device, &config, Arc::clone(&queue)),
        _ => Err("Unsupported audio output format".to_string()),
    }?;
    stream
        .play()
        .map_err(|_| "Could not start audio playback".to_string())?;
    Ok(Playback {
        _stream: stream,
        queue,
        device_rate,
        device_channels,
        input: (sample_rate, channels),
        resampler: Resampler::new(sample_rate, device_rate),
    })
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    queue: Arc<Mutex<VecDeque<f32>>>,
) -> Result<cpal::Stream, String>
where
    T: cpal::Sample + cpal::FromSample<f32> + cpal::SizedSample,
{
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                if let Ok(mut queue) = queue.lock() {
                    for sample in data.iter_mut() {
                        *sample = T::from_sample(queue.pop_front().unwrap_or(0.0));
                    }
                } else {
                    for sample in data.iter_mut() {
                        *sample = T::from_sample(0.0);
                    }
                }
            },
            |error| {
                link_core::log(&format!("audio output error: {error}"));
            },
            None,
        )
        .map_err(|_| "Could not start audio playback".to_string())
}

/// Splits interleaved s16le bytes into per-frame f32 samples in [-1, 1].
/// A trailing partial sample or frame is ignored.
fn decode_frames(pcm_s16le: &[u8], channels: usize) -> Vec<Vec<f32>> {
    if channels == 0 {
        return Vec::new();
    }
    pcm_s16le
        .chunks_exact(2 * channels)
        .map(|frame| {
            frame
                .as_chunks::<2>()
                .0
                .iter()
                .map(|bytes| i16::from_le_bytes(*bytes) as f32 / 32768.0)
                .collect()
        })
        .collect()
}

/// Maps one input frame to the output channel count: mono is duplicated,
/// extra input channels are dropped, missing ones repeat the last channel.
fn map_channels(frame: &[f32], out_channels: usize) -> Vec<f32> {
    if frame.is_empty() || out_channels == 0 {
        return vec![0.0; out_channels];
    }
    (0..out_channels)
        .map(|index| frame[index.min(frame.len() - 1)])
        .collect()
}

/// Streaming linear-interpolation resampler over mapped frames. State is
/// kept across chunks so chunk boundaries do not click.
struct Resampler {
    step: f64,
    buffer: VecDeque<Vec<f32>>,
    position: f64,
}

impl Resampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            step: if out_rate == 0 {
                1.0
            } else {
                in_rate as f64 / out_rate as f64
            },
            buffer: VecDeque::new(),
            position: 0.0,
        }
    }

    fn process(&mut self, frames: &[Vec<f32>]) -> Vec<f32> {
        self.buffer.extend(frames.iter().cloned());
        let mut out = Vec::new();
        while self.position + 1.0 < self.buffer.len() as f64 {
            let index = self.position.floor() as usize;
            let fraction = (self.position - index as f64) as f32;
            let current = &self.buffer[index];
            let next = &self.buffer[index + 1];
            for (a, b) in current.iter().zip(next.iter()) {
                out.push(a + (b - a) * fraction);
            }
            self.position += self.step;
        }
        let consumed = (self.position.floor() as usize).min(self.buffer.len());
        self.buffer.drain(..consumed);
        self.position -= consumed as f64;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_s16le_frames() {
        let pcm = [0x00, 0x40, 0x00, 0xC0, 0xFF, 0x7F, 0x00];
        let frames = decode_frames(&pcm, 2);
        assert_eq!(frames.len(), 1);
        assert!((frames[0][0] - 0.5).abs() < 0.001);
        assert!((frames[0][1] + 0.5).abs() < 0.001);
        assert!(decode_frames(&pcm, 0).is_empty());
    }

    #[test]
    fn maps_mono_to_stereo_and_drops_extra_channels() {
        assert_eq!(map_channels(&[0.25], 2), vec![0.25, 0.25]);
        assert_eq!(map_channels(&[0.1, 0.2, 0.3], 2), vec![0.1, 0.2]);
        assert_eq!(map_channels(&[], 2), vec![0.0, 0.0]);
    }

    #[test]
    fn resampler_keeps_rate_and_upsamples() {
        let frames: Vec<Vec<f32>> = (0..100).map(|i| vec![i as f32]).collect();
        let mut same = Resampler::new(48_000, 48_000);
        let out = same.process(&frames);
        assert_eq!(out.len(), 99);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[98], 98.0);

        let mut up = Resampler::new(24_000, 48_000);
        let out = up.process(&frames);
        assert_eq!(out.len(), 198);
        assert!((out[1] - 0.5).abs() < 0.001);
    }
}
