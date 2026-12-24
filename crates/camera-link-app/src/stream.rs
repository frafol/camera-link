//! Dedicated stream worker thread.
//!
//! Everything per-frame used to run on the UI thread: OBS republishing,
//! H.264 decode, YUV->RGB conversion and texture upload. At 4K60 the
//! conversion alone measured ~9 ms/frame, so the UI (and with it packet
//! draining) fell behind, the unbounded event queue grew, and both the
//! app and the stream lagged.
//!
//! Now a worker thread owns the session: it forwards packets to OBS
//! first (never blocked by preview work), plays audio, and decodes for
//! the preview only when the preview is actually visible. Conversion is
//! integer math, capped at 1920 px wide and 30 FPS, and the finished
//! frame is handed to the UI through a one-slot mailbox: if the UI has
//! not taken the previous frame, conversion is skipped instead of
//! queueing. When the worker falls behind (batch of queued packets),
//! preview decode is dropped until the next keyframe while OBS
//! forwarding keeps running in real time.

use crate::audio::AudioPlayer;
use link_core::{LinkEvent, LinkSession, TransportKind};
use link_protocol::{encode_message, Packet};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One converted preview frame ready for texture upload.
pub struct PreviewFrame {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
}

#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub frame_size: (u32, u32),
    pub stream_fps: u8,
    pub frames_received: u64,
    pub frames_decoded: u64,
    pub decode_errors: u64,
    pub measured_fps: f32,
}

pub enum UiEvent {
    Connected {
        kind: TransportKind,
        device_name: String,
    },
    Disconnected(String),
    Error(String),
    Stats(Stats),
    AudioError(Option<String>),
}

enum Command {
    SetPreviewVisible(bool),
    SetAudioEnabled(bool),
    Stop,
}

/// Handle used by the UI thread. Dropping it stops the worker, which
/// drops the session and with it the ADB forward.
pub struct StreamHandle {
    pub control: std::sync::mpsc::Sender<Packet>,
    commands: std::sync::mpsc::Sender<Command>,
    pub ui_rx: std::sync::mpsc::Receiver<UiEvent>,
    preview_slot: Arc<Mutex<Option<PreviewFrame>>>,
    _worker: std::thread::JoinHandle<()>,
}

impl StreamHandle {
    pub fn set_preview_visible(&self, visible: bool) {
        let _ = self.commands.send(Command::SetPreviewVisible(visible));
    }

    pub fn set_audio_enabled(&self, enabled: bool) {
        let _ = self.commands.send(Command::SetAudioEnabled(enabled));
    }

    /// Takes the newest converted preview frame, if any.
    pub fn take_preview_frame(&self) -> Option<PreviewFrame> {
        self.preview_slot
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
    }
}

/// Shared OBS republisher state, created once at startup (the listening
/// socket outlives individual phone sessions).
pub struct ObsHandles {
    pub republisher: Arc<Mutex<ObsRepublisher>>,
    pub keyframe_requested: Arc<AtomicBool>,
    pub bind_error: Arc<Mutex<Option<String>>>,
}

pub fn spawn(
    session: LinkSession,
    obs: &ObsHandles,
    audio_enabled: bool,
    ctx: egui::Context,
) -> StreamHandle {
    let control = session.control.clone();
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let preview_slot = Arc::new(Mutex::new(None));
    let worker = Worker {
        session,
        republisher: Arc::clone(&obs.republisher),
        keyframe_requested: Arc::clone(&obs.keyframe_requested),
        commands: cmd_rx,
        ui_tx,
        preview_slot: Arc::clone(&preview_slot),
        ctx,
        audio_enabled,
        preview_visible: false,
        decoder: None,
        sps_pps: Vec::new(),
        annexb: Vec::new(),
        rgb_buf: Vec::new(),
        awaiting_keyframe: true,
        last_convert: Instant::now() - Duration::from_secs(1),
        last_pts_us: None,
        stats: Stats::default(),
        fps_window_start: Instant::now(),
        fps_window_frames: 0,
        last_stats_sent: Instant::now(),
        audio: AudioPlayer::new(),
        last_audio_error: None,
    };
    let join = std::thread::spawn(move || worker.run());
    StreamHandle {
        control,
        commands: cmd_tx,
        ui_rx,
        preview_slot,
        _worker: join,
    }
}

struct Worker {
    session: LinkSession,
    republisher: Arc<Mutex<ObsRepublisher>>,
    keyframe_requested: Arc<AtomicBool>,
    commands: std::sync::mpsc::Receiver<Command>,
    ui_tx: std::sync::mpsc::Sender<UiEvent>,
    preview_slot: Arc<Mutex<Option<PreviewFrame>>>,
    ctx: egui::Context,
    audio_enabled: bool,
    preview_visible: bool,
    decoder: Option<Decoder>,
    sps_pps: Vec<u8>,
    /// Reused Annex B buffer (SPS/PPS + access unit) for the decoder.
    annexb: Vec<u8>,
    rgb_buf: Vec<u8>,
    /// Preview decode is paused until the next keyframe (preview was
    /// hidden, or packets were dropped): deltas cannot be decoded alone.
    awaiting_keyframe: bool,
    last_convert: Instant,
    last_pts_us: Option<i64>,
    stats: Stats,
    fps_window_start: Instant,
    fps_window_frames: u64,
    last_stats_sent: Instant,
    audio: AudioPlayer,
    last_audio_error: Option<String>,
}

impl Worker {
    fn run(mut self) {
        self.audio.set_enabled(self.audio_enabled);
        loop {
            // Commands first: visibility/audio toggles and stop.
            loop {
                match self.commands.try_recv() {
                    Ok(Command::SetPreviewVisible(visible)) => {
                        if visible && !self.preview_visible {
                            // Resume cleanly from a keyframe.
                            self.awaiting_keyframe = true;
                            let _ = self.session.control.send(Packet::RequestKeyframe);
                        }
                        self.preview_visible = visible;
                    }
                    Ok(Command::SetAudioEnabled(enabled)) => {
                        self.audio_enabled = enabled;
                        self.audio.set_enabled(enabled);
                    }
                    Ok(Command::Stop) => return,
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            // A late OBS client asked for a fresh keyframe.
            if self.keyframe_requested.swap(false, Ordering::Relaxed) {
                let _ = self.session.control.send(Packet::RequestKeyframe);
            }
            let first = match self.session.events.recv_timeout(Duration::from_millis(100)) {
                Ok(event) => event,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.send_ui(UiEvent::Disconnected("Connection closed.".into()));
                    return;
                }
            };
            // Drain what is already queued. A large batch means decode
            // fell behind: forward everything to OBS, but skip preview
            // decode for this batch instead of adding more latency.
            let mut batch = vec![first];
            while batch.len() < 256 {
                match self.session.events.try_recv() {
                    Ok(event) => batch.push(event),
                    Err(_) => break,
                }
            }
            let behind = batch.len() > 12;
            if behind && !self.awaiting_keyframe {
                self.awaiting_keyframe = true;
                let _ = self.session.control.send(Packet::RequestKeyframe);
                if let Ok(mut republisher) = self.republisher.lock() {
                    for client in &mut republisher.clients {
                        client.awaiting_keyframe = true;
                    }
                }
            }
            for event in batch {
                match event {
                    LinkEvent::Connected { kind, device_name } => {
                        let _ = self
                            .session
                            .control
                            .send(Packet::SetAudioEnabled(self.audio_enabled));
                        let _ = self.session.control.send(Packet::RequestKeyframe);
                        self.send_ui(UiEvent::Connected { kind, device_name });
                    }
                    LinkEvent::Packet(packet) => self.on_packet(packet),
                    LinkEvent::Disconnected(reason) => {
                        link_core::log(&format!("disconnected: {reason}"));
                        self.send_ui(UiEvent::Disconnected(reason));
                        return;
                    }
                    LinkEvent::Error(error) => {
                        link_core::log(&format!("session error: {error}"));
                        self.send_ui(UiEvent::Error(error));
                        return;
                    }
                }
            }
            if self.last_stats_sent.elapsed() >= Duration::from_millis(500) {
                self.last_stats_sent = Instant::now();
                self.send_ui(UiEvent::Stats(self.stats));
                let audio_error = self.audio.error();
                if audio_error != self.last_audio_error {
                    self.last_audio_error = audio_error.clone();
                    self.send_ui(UiEvent::AudioError(audio_error));
                }
            }
        }
    }

    fn send_ui(&self, event: UiEvent) {
        let _ = self.ui_tx.send(event);
        self.ctx.request_repaint();
    }

    fn on_packet(&mut self, packet: Packet) {
        // Republish for the OBS plugin before anything else, so preview
        // work can never delay the OBS feed. The encoded message is
        // shared between clients with Arc instead of cloned per client,
        // and encoding is skipped entirely when no OBS client is
        // connected (only Configs are cached for late joiners).
        let kind = match &packet {
            Packet::Config { .. } => Some((true, false, false)),
            Packet::Frame { key, .. } => Some((false, *key, false)),
            Packet::AudioConfig { .. } => Some((true, false, true)),
            Packet::AudioFrame { .. } => Some((false, false, true)),
            _ => None,
        };
        if let Some((is_config, is_key, is_audio)) = kind {
            if let Ok(mut republisher) = self.republisher.lock() {
                if is_config || !republisher.clients.is_empty() {
                    let message: Arc<[u8]> = encode_message(&packet).into();
                    if matches!(packet, Packet::Config { .. }) {
                        republisher.last_config = Some(Arc::clone(&message));
                    }
                    if matches!(packet, Packet::AudioConfig { .. }) {
                        republisher.last_audio_config = Some(Arc::clone(&message));
                    }
                    republisher.publish(&message, is_config, is_key, is_audio);
                }
            }
        }
        match packet {
            Packet::Config {
                width,
                height,
                fps,
                sps_pps,
            } => {
                self.stats.frame_size = (width as u32, height as u32);
                self.stats.stream_fps = fps;
                self.sps_pps = sps_pps;
                self.decoder = Decoder::new().ok();
                self.awaiting_keyframe = true;
                self.last_pts_us = None;
                link_core::log(&format!("video config {width}x{height}@{fps}"));
            }
            Packet::Frame { key, pts_us, data } => {
                self.stats.frames_received += 1;
                if self.stats.frames_received == 1 {
                    link_core::log(&format!("first frame: key={key} bytes={}", data.len()));
                }
                // A pts jump means the bounded queue dropped deltas:
                // preview and OBS resync on the next keyframe.
                if let Some(last) = self.last_pts_us {
                    let frame_interval = if self.stats.stream_fps > 0 {
                        1_000_000 / i64::from(self.stats.stream_fps)
                    } else {
                        33_333
                    };
                    if pts_us - last > frame_interval * 3 && !key {
                        self.awaiting_keyframe = true;
                        let _ = self.session.control.send(Packet::RequestKeyframe);
                    }
                }
                self.last_pts_us = Some(pts_us);
                if !self.preview_visible {
                    return; // OBS-only / hidden: no decode at all.
                }
                if self.awaiting_keyframe && !key {
                    return;
                }
                if key {
                    self.awaiting_keyframe = false;
                }
                // Take the decoder out so convert_preview can borrow
                // self while the decoded frame borrows the decoder.
                let Some(mut decoder) = self.decoder.take() else {
                    return;
                };
                self.annexb.clear();
                if key {
                    self.annexb.extend_from_slice(&self.sps_pps);
                }
                self.annexb.extend_from_slice(&data);
                let decoded = decoder.decode(&self.annexb);
                if let Ok(Some(yuv)) = &decoded {
                    self.convert_preview(yuv);
                }
                match decoded {
                    Ok(Some(_yuv)) => {
                        self.stats.frames_decoded += 1;
                        self.fps_window_frames += 1;
                        let elapsed = self.fps_window_start.elapsed();
                        if elapsed >= Duration::from_millis(500) {
                            self.stats.measured_fps =
                                self.fps_window_frames as f32 / elapsed.as_secs_f32();
                            self.fps_window_start = Instant::now();
                            self.fps_window_frames = 0;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.stats.decode_errors += 1;
                        if self.stats.decode_errors == 1 {
                            link_core::log(&format!("decode error: {error}"));
                        }
                        // Corrupt reference chain: wait for a keyframe.
                        self.awaiting_keyframe = true;
                        let _ = self.session.control.send(Packet::RequestKeyframe);
                    }
                }
                self.decoder = Some(decoder);
            }
            Packet::AudioConfig {
                sample_rate,
                channels,
            } => {
                link_core::log(&format!("audio config {sample_rate} Hz {channels} ch"));
                self.audio.configure(sample_rate, channels);
            }
            Packet::AudioFrame { pcm_s16le, .. } if self.audio_enabled => {
                self.audio.push_pcm(pcm_s16le);
            }
            _ => {}
        }
    }

    /// Converts the decoded frame for the preview, at most 30 times per
    /// second and only when the UI consumed the previous frame.
    fn convert_preview(&mut self, yuv: &openh264::decoder::DecodedYUV) {
        if self.last_convert.elapsed() < Duration::from_millis(33) {
            return;
        }
        if self
            .preview_slot
            .lock()
            .map(|slot| slot.is_some())
            .unwrap_or(true)
        {
            return;
        }
        self.last_convert = Instant::now();
        let (width, height) = yuv.dimensions();
        // Cap preview width at 1920: the window is at most ~1120 px wide
        // and fullscreen rarely needs more; converting full 4K RGB was
        // the single biggest CPU cost. Integer BT.709 limited-range math
        // instead of per-pixel f32.
        let step = (width.div_ceil(1920)).max(1);
        let (out_w, out_h) = (width / step, height / step);
        let (ys, us, vs) = yuv.strides();
        let (yp, up, vp) = (yuv.y(), yuv.u(), yuv.v());
        self.rgb_buf.resize(out_w * out_h * 3, 0);
        let rgb = &mut self.rgb_buf;
        for oy in 0..out_h {
            let y = oy * step;
            let yrow = &yp[y * ys..y * ys + width];
            let urow = &up[(y / 2) * us..(y / 2) * us + width / 2];
            let vrow = &vp[(y / 2) * vs..(y / 2) * vs + width / 2];
            let out = &mut rgb[oy * out_w * 3..(oy + 1) * out_w * 3];
            for ox in 0..out_w {
                let x = ox * step;
                let yy = i32::from(yrow[x]);
                let uu = i32::from(urow[x / 2]) - 128;
                let vv = i32::from(vrow[x / 2]) - 128;
                let i = ox * 3;
                out[i] = (yy + ((359 * vv) >> 8)).clamp(0, 255) as u8;
                out[i + 1] = (yy - ((88 * uu + 183 * vv) >> 8)).clamp(0, 255) as u8;
                out[i + 2] = (yy + ((454 * uu) >> 8)).clamp(0, 255) as u8;
            }
        }
        let frame = PreviewFrame {
            width: out_w,
            height: out_h,
            rgb: std::mem::take(&mut self.rgb_buf),
        };
        if let Ok(mut slot) = self.preview_slot.lock() {
            *slot = Some(frame);
        }
        self.ctx.request_repaint();
    }
}

/// One OBS plugin client with its own bounded queue of shared messages.
pub struct ObsClient {
    tx: std::sync::mpsc::SyncSender<Arc<[u8]>>,
    /// True after a queue overflow: drop deltas until the next keyframe
    /// instead of expelling the client for a momentary stall.
    pub awaiting_keyframe: bool,
}

/// Shared OBS republisher state: clients plus the last video/audio Config,
/// so a source added mid-stream can start decoding immediately.
#[derive(Default)]
pub struct ObsRepublisher {
    pub clients: Vec<ObsClient>,
    pub last_config: Option<Arc<[u8]>>,
    pub last_audio_config: Option<Arc<[u8]>>,
}

impl ObsRepublisher {
    fn publish(&mut self, message: &Arc<[u8]>, is_config: bool, is_key: bool, is_audio: bool) {
        self.clients.retain_mut(|client| {
            // Audio never depends on video keyframes: always forward it.
            if client.awaiting_keyframe && !is_config && !is_key && !is_audio {
                return true; // drop delta, keep client
            }
            match client.tx.try_send(Arc::clone(message)) {
                Ok(()) => {
                    if is_key || is_config {
                        client.awaiting_keyframe = false;
                    }
                    true
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    client.awaiting_keyframe = true;
                    true
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
            }
        });
    }

    /// Clears cached configs at session end; clients wait for a keyframe.
    pub fn reset(&mut self) {
        self.last_config = None;
        self.last_audio_config = None;
        for client in &mut self.clients {
            client.awaiting_keyframe = true;
        }
    }
}

/// Local socket the OBS plugin connects to (127.0.0.1:8766). The desktop
/// app owns the ADB connection; OBS only receives the republished packet
/// stream (video and audio). New clients immediately get the cached
/// Config and AudioConfig and trigger a keyframe request.
pub fn spawn_obs_republisher() -> ObsHandles {
    let republisher = Arc::new(Mutex::new(ObsRepublisher::default()));
    let keyframe_requested = Arc::new(AtomicBool::new(false));
    let bind_error = Arc::new(Mutex::new(None));
    let shared = Arc::clone(&republisher);
    let flag = Arc::clone(&keyframe_requested);
    let error_slot = Arc::clone(&bind_error);
    std::thread::spawn(move || {
        let listener = match std::net::TcpListener::bind(("127.0.0.1", 8766)) {
            Ok(listener) => listener,
            Err(error) => {
                if let Ok(mut slot) = error_slot.lock() {
                    *slot = Some(error.to_string());
                }
                return;
            }
        };
        for stream in listener.incoming().flatten() {
            let _ = stream.set_nodelay(true);
            // 32 messages is about half a second of 60 FPS video: enough
            // for a momentary OBS stall, small enough to bound RAM.
            let (tx, rx) = std::sync::mpsc::sync_channel::<Arc<[u8]>>(32);
            if let Ok(mut state) = shared.lock() {
                if let Some(config) = &state.last_config {
                    let _ = tx.try_send(Arc::clone(config));
                }
                if let Some(config) = &state.last_audio_config {
                    let _ = tx.try_send(Arc::clone(config));
                }
                state.clients.push(ObsClient {
                    tx,
                    awaiting_keyframe: true,
                });
            }
            flag.store(true, Ordering::Relaxed);
            std::thread::spawn(move || {
                use std::io::Write;
                let mut stream = stream;
                while let Ok(message) = rx.recv() {
                    if stream.write_all(&message).is_err() {
                        break;
                    }
                }
            });
        }
    });
    ObsHandles {
        republisher,
        keyframe_requested,
        bind_error,
    }
}
