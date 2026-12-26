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
}

/// Handle used by the UI thread; the actual stream lives on the audio thread.
pub struct AudioPlayer {
    tx: std::sync::mpsc::SyncSender<AudioCommand>,
    error: Arc<Mutex<Option<String>>>,
}

impl AudioPlayer {
    pub fn new() -> Self {
        // Bounded: if playback stalls, audio chunks are dropped instead of
        // queueing seconds of stale sound (and RAM).
        let (tx, rx) = std::sync::mpsc::sync_channel::<AudioCommand>(32);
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
        let _ = self.tx.try_send(AudioCommand::Pcm(pcm_s16le));
    }

    pub fn set_enabled(&self, enabled: bool) {
        let _ = self.tx.send(AudioCommand::SetEnabled(enabled));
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
    /// Reused flat buffer of channel-mapped frames for the current chunk.
    mapped: Vec<f32>,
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
                    // Flat buffers reused across chunks: the old path
                    // allocated one Vec per audio frame (960 allocations
                    // per 20 ms chunk) plus clones in the resampler.
                    decode_and_map(
                        &pcm,
                        playback.input.1 as usize,
                        playback.device_channels,
                        &mut playback.mapped,
                    );
                    let samples = playback.resampler.process(&playback.mapped);
                    if let Ok(mut queue) = playback.queue.lock() {
                        queue.extend(samples.iter().copied());
                        let excess = excess_samples(
                            queue.len(),
                            playback.device_rate,
                            playback.device_channels,
                        );
                        queue.drain(..excess);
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
        }
    }
}

/// Upper bound on queued audio.
const MAX_LATENCY_MS: usize = 120;

/// Oldest samples to drop once the queue exceeds the latency bound: it is
/// trimmed to half the bound, always by whole frames.
fn excess_samples(queued: usize, rate: u32, channels: usize) -> usize {
    let cap_frames = rate as usize * MAX_LATENCY_MS / 1000;
    let queued_frames = queued / channels.max(1);
    if queued_frames <= cap_frames {
        return 0;
    }
    (queued_frames - cap_frames / 2) * channels.max(1)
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
        resampler: Resampler::new(sample_rate, device_rate, device_channels),
        mapped: Vec::new(),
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

/// Decodes interleaved s16le PCM and maps it to the output channel count
/// (mono duplicated, extra channels dropped, missing ones repeat the last)
/// into a reused flat buffer. A trailing partial frame is ignored.
fn decode_and_map(pcm_s16le: &[u8], channels: usize, out_channels: usize, out: &mut Vec<f32>) {
    out.clear();
    if channels == 0 || out_channels == 0 {
        return;
    }
    out.reserve(pcm_s16le.len() / (2 * channels) * out_channels);
    for frame in pcm_s16le.chunks_exact(2 * channels) {
        let mut last = 0.0f32;
        for index in 0..out_channels {
            if index < channels {
                let bytes = [frame[index * 2], frame[index * 2 + 1]];
                last = i16::from_le_bytes(bytes) as f32 / 32768.0;
            }
            out.push(last);
        }
    }
}

/// Streaming linear-interpolation resampler over flat interleaved frames.
/// State is kept across chunks so chunk boundaries do not click. Buffers
/// are reused: no per-frame allocation.
struct Resampler {
    step: f64,
    channels: usize,
    buffer: VecDeque<f32>,
    position: f64,
    out: Vec<f32>,
}

impl Resampler {
    fn new(in_rate: u32, out_rate: u32, channels: usize) -> Self {
        Self {
            step: if out_rate == 0 {
                1.0
            } else {
                in_rate as f64 / out_rate as f64
            },
            channels: channels.max(1),
            buffer: VecDeque::new(),
            position: 0.0,
            out: Vec::new(),
        }
    }

    fn process(&mut self, frames: &[f32]) -> &[f32] {
        self.buffer.extend(frames.iter().copied());
        self.out.clear();
        let total_frames = self.buffer.len() / self.channels;
        while self.position + 1.0 < total_frames as f64 {
            let index = self.position.floor() as usize;
            let fraction = (self.position - index as f64) as f32;
            for channel in 0..self.channels {
                let current = self.buffer[index * self.channels + channel];
                let next = self.buffer[(index + 1) * self.channels + channel];
                self.out.push(current + (next - current) * fraction);
            }
            self.position += self.step;
        }
        let consumed = (self.position.floor() as usize).min(total_frames);
        self.buffer.drain(..consumed * self.channels);
        self.position -= consumed as f64;
        &self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_queue_beyond_latency_bound() {
        assert_eq!(excess_samples(11_520, 48_000, 2), 0);
        assert_eq!(excess_samples(11_522, 48_000, 2), 11_522 - 5_760);
    }

    #[test]
    fn decodes_and_maps_s16le_frames() {
        let pcm = [0x00, 0x40, 0x00, 0xC0, 0xFF, 0x7F, 0x00];
        let mut out = Vec::new();
        decode_and_map(&pcm, 2, 2, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 0.001);
        assert!((out[1] + 0.5).abs() < 0.001);
        decode_and_map(&pcm, 0, 2, &mut out);
        assert!(out.is_empty());
        // Mono duplicated to stereo, extra channels dropped.
        decode_and_map(&[0x00, 0x40], 1, 2, &mut out);
        assert_eq!(out, vec![0.5, 0.5]);
        decode_and_map(&pcm, 2, 1, &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn resampler_keeps_rate_and_upsamples() {
        let frames: Vec<f32> = (0..100).map(|i| i as f32).collect();
        let mut same = Resampler::new(48_000, 48_000, 1);
        let out = same.process(&frames).to_vec();
        assert_eq!(out.len(), 99);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[98], 98.0);

        let mut up = Resampler::new(24_000, 48_000, 1);
        let out = up.process(&frames).to_vec();
        assert_eq!(out.len(), 198);
        assert!((out[1] - 0.5).abs() < 0.001);
    }
}
