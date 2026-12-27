//! Dedicated stream worker threads.
//!
//! Two threads, deliberately separated:
//!  - the forwarder owns the session: it republishes packets to OBS,
//!    plays audio, counts the *received* stream rate and sends the
//!    encoder bitrate for the announced format. It never decodes, so
//!    preview work can never delay OBS, audio or packet draining.
//!  - the preview decoder owns OpenH264: it decodes only while a
//!    preview surface is visible and converts at up to the stream frame
//!    rate (60 FPS included). Frames reach it through a small bounded
//!    queue; when decode falls behind, excess *preview* frames are
//!    dropped and the decoder resynchronises on the next keyframe
//!    (requested immediately, throttled), while the stream itself and
//!    the OBS feed keep running untouched.
//!
//! Before this split a single worker decoded on the forwarding path:
//! a slow 4K decode backed the batch up, the "behind" handling then
//! marked the preview *and every OBS client* as awaiting a keyframe,
//! and the whole picture stalled until the next keyframe (the phone
//! ignored keyframe requests, so that meant up to the 2 s GOP). The
//! FPS counter also counted decoded preview frames, so a 60 FPS
//! stream capped by the 30 FPS preview conversion read as ~33 FPS.

use crate::audio::AudioPlayer;
use crate::virtual_webcam::VirtualWebcam;
use link_core::{LinkEvent, LinkSession, TransportKind};
use link_protocol::{encode_message, Packet};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One preview frame ready for upload. `data` holds tightly packed Y, U and
/// V planes for the GPU renderer, or RGB for the CPU fallback.
pub struct PreviewFrame {
    pub width: usize,
    pub height: usize,
    /// Aspect the frame must be displayed at. Equals width/height
    /// normally; after a phone rotation whose encoder kept sending
    /// squeezed frames it is the announced Config size, so the
    /// preview unsqueezes instead of stretching (see
    /// `virtual_webcam::display_dims`).
    pub display_width: usize,
    pub display_height: usize,
    pub data: Vec<u8>,
}

/// Buffers handed back after upload, so steady streaming never allocates.
pub type FramePool = Arc<Mutex<Vec<Vec<u8>>>>;

const POOL_SIZE: usize = 3;

pub fn recycle(pool: &FramePool, frame: PreviewFrame) {
    if let Ok(mut pool) = pool.lock() {
        if pool.len() < POOL_SIZE {
            pool.push(frame.data);
        }
    }
}

/// Appends a `width` x `height` plane to `out`, dropping the row padding.
fn pack_plane(out: &mut Vec<u8>, plane: &[u8], stride: usize, width: usize, height: usize) {
    for row in plane.chunks(stride).take(height) {
        out.extend_from_slice(&row[..width]);
    }
}

#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub frame_size: (u32, u32),
    /// Size of the frames actually decoded. Differs from the
    /// announced `frame_size` when the phone rotated but its encoder
    /// kept the old orientation (Wi-Fi); shown in the UI then.
    pub decoded_size: (u32, u32),
    /// Target frame rate announced by the phone in the Config packet.
    pub stream_fps: u8,
    pub frames_received: u64,
    /// Frames the preview decoder actually decoded.
    pub frames_decoded: u64,
    /// Preview frames dropped because decode could not keep up. The
    /// stream and OBS are unaffected by these.
    pub preview_dropped: u64,
    pub decode_errors: u64,
    /// Received stream frame rate, counted on arrival (not on decode).
    pub received_fps: f32,
    /// Converted preview frame rate shown on screen.
    pub preview_fps: f32,
    /// Received video bitrate in bits per second.
    pub bitrate_bps: f32,
}

/// Encoder quality sent to the phone as `SetBitrate` for the announced
/// format. The values mirror the phone's own bitrate options per
/// resolution/frame rate, so Balanced is exactly the phone's
/// recommended bitrate for the format.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum StreamQuality {
    Saver,
    #[default]
    Balanced,
    High,
}

impl StreamQuality {
    pub fn from_config(value: Option<&str>) -> Self {
        match value {
            Some("saver") => Self::Saver,
            Some("high") => Self::High,
            _ => Self::Balanced,
        }
    }

    pub fn as_config(self) -> &'static str {
        match self {
            Self::Saver => "saver",
            Self::Balanced => "balanced",
            Self::High => "high",
        }
    }

    /// Bitrate for a format, by pixel count and frame rate (portrait
    /// formats have the same pixel count as landscape ones).
    pub fn bitrate_for(self, width: u32, height: u32, fps: u8) -> u32 {
        let pixels = u64::from(width) * u64::from(height);
        let high_frame_rate = fps >= 60;
        // (saver, balanced, high), same table as the phone app.
        let options = if pixels > 1920 * 1080 {
            // 4K class.
            if high_frame_rate {
                (24_000_000, 36_000_000, 50_000_000)
            } else {
                (14_000_000, 24_000_000, 36_000_000)
            }
        } else if pixels > 1280 * 720 {
            // 1080p class.
            if high_frame_rate {
                (10_000_000, 16_000_000, 24_000_000)
            } else {
                (6_000_000, 10_000_000, 16_000_000)
            }
        } else {
            // 720p class and below.
            if high_frame_rate {
                (6_000_000, 9_000_000, 13_000_000)
            } else {
                (4_000_000, 6_000_000, 9_000_000)
            }
        };
        match self {
            Self::Saver => options.0,
            Self::Balanced => options.1,
            Self::High => options.2,
        }
    }
}

pub enum UiEvent {
    Connected {
        kind: TransportKind,
        device_name: String,
    },
    /// The phone issued a trusted pairing token and the worker has
    /// already stored it in the local config (the token itself never
    /// travels to the UI). The UI only refreshes its paired state.
    PairingStored,
    Disconnected(String),
    Error(String),
    Stats(Stats),
    AudioError(Option<String>),
}

enum Command {
    SetPreviewVisible(bool),
    SetVirtualWebcam(bool),
    SetAudioEnabled(bool),
    SetQuality(StreamQuality),
    Stop,
}

/// Handle used by the UI thread. Dropping it stops the workers, which
/// drop the session and with it the ADB forward.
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

    pub fn set_virtual_webcam(&self, enabled: bool) {
        let _ = self.commands.send(Command::SetVirtualWebcam(enabled));
    }

    pub fn set_audio_enabled(&self, enabled: bool) {
        let _ = self.commands.send(Command::SetAudioEnabled(enabled));
    }

    pub fn set_quality(&self, quality: StreamQuality) {
        let _ = self.commands.send(Command::SetQuality(quality));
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
#[derive(Clone)]
pub struct ObsHandles {
    pub republisher: Arc<Mutex<ObsRepublisher>>,
    pub keyframe_requested: Arc<AtomicBool>,
    pub bind_error: Arc<Mutex<Option<String>>>,
}

/// Throttles keyframe requests: asking on every dropped frame makes the
/// phone emit a stream of huge keyframes, which starves the very queue
/// that is already behind. One request per interval is plenty because
/// the encoder answers with a sync frame right away.
struct KeyframeThrottle {
    last: Option<Instant>,
}

impl KeyframeThrottle {
    fn new() -> Self {
        Self { last: None }
    }

    fn try_acquire(&mut self) -> bool {
        let now = Instant::now();
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(600))
        {
            return false;
        }
        self.last = Some(now);
        true
    }

    /// Unconditional request (connect, preview resume, OBS join): these
    /// are rare, user-visible moments where waiting for the throttle
    /// would leave a black picture.
    fn acquire_forced(&mut self) {
        self.last = Some(Instant::now());
    }
}

/// Preview-side counters shared with the forwarder for the stats line.
#[derive(Default)]
struct PreviewStats {
    frames_decoded: u64,
    decoded_size: (u32, u32),
    decode_errors: u64,
    preview_fps: f32,
}

enum PreviewMsg {
    Config {
        width: u16,
        height: u16,
        fps: u8,
        sps_pps: Vec<u8>,
    },
    Frame {
        key: bool,
        pts_us: i64,
        data: Vec<u8>,
    },
    SetVisible(bool),
    SetVirtualWebcam(bool),
}

/// Frames waiting for the preview decoder. Small on purpose: a deep
/// queue only adds preview latency; excess frames are dropped and the
/// decoder resyncs on a keyframe instead.
const PREVIEW_QUEUE_CAPACITY: usize = 10;

#[allow(clippy::too_many_arguments)]
pub fn spawn(
    session: LinkSession,
    obs: &ObsHandles,
    audio_enabled: bool,
    quality: StreamQuality,
    ctx: egui::Context,
    planes: bool,
    pool: FramePool,
    session_ended: Arc<AtomicBool>,
) -> StreamHandle {
    let control = session.control.clone();
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let preview_slot = Arc::new(Mutex::new(None));
    let (preview_tx, preview_rx) =
        std::sync::mpsc::sync_channel::<PreviewMsg>(PREVIEW_QUEUE_CAPACITY);
    // Set by the forwarder when a preview frame had to be dropped: the
    // reference chain is broken, so the decoder must wait for a keyframe.
    let preview_gap = Arc::new(AtomicBool::new(false));
    let preview_dropped = Arc::new(AtomicU64::new(0));
    let preview_stats = Arc::new(Mutex::new(PreviewStats::default()));
    let decoder = PreviewDecoder {
        messages: preview_rx,
        control: session.control.clone(),
        preview_slot: Arc::clone(&preview_slot),
        gap: Arc::clone(&preview_gap),
        dropped: Arc::clone(&preview_dropped),
        stats: Arc::clone(&preview_stats),
        ctx: ctx.clone(),
        visible: false,
        vcam: VirtualWebcam::new(),
        decoder: None,
        sps_pps: Vec::new(),
        annexb: Vec::new(),
        planes,
        pool,
        awaiting_keyframe: true,
        stream_fps: 0,
        announced: (0, 0),
        mismatch_logged: (0, 0),
        last_convert: Instant::now() - Duration::from_secs(1),
        convert_interval: Duration::from_millis(33),
        last_drop_seen: 0,
        last_drop_at: Instant::now() - Duration::from_secs(10),
        last_pts_us: None,
        keyframes: KeyframeThrottle::new(),
        fps_window_start: Instant::now(),
        fps_window_frames: 0,
    };
    std::thread::spawn(move || decoder.run());
    let worker = Worker {
        session,
        republisher: Arc::clone(&obs.republisher),
        keyframe_requested: Arc::clone(&obs.keyframe_requested),
        commands: cmd_rx,
        ui_tx,
        ctx,
        audio_enabled,
        quality,
        preview_visible: false,
        vcam_enabled: false,
        preview_tx,
        preview_gap,
        preview_dropped,
        preview_stats,
        stats: Stats::default(),
        session_ended,
        format: None,
        last_bitrate_sent: None,
        keyframes: KeyframeThrottle::new(),
        rate_window_start: Instant::now(),
        rate_window_frames: 0,
        rate_window_bytes: 0,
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
    ctx: egui::Context,
    audio_enabled: bool,
    quality: StreamQuality,
    preview_visible: bool,
    vcam_enabled: bool,
    preview_tx: std::sync::mpsc::SyncSender<PreviewMsg>,
    preview_gap: Arc<AtomicBool>,
    preview_dropped: Arc<AtomicU64>,
    preview_stats: Arc<Mutex<PreviewStats>>,
    stats: Stats,
    /// Set when this session ends (disconnect/error/stop), so the
    /// auto-connect supervisor can retry even while the UI loop is
    /// stalled with the window hidden in the tray.
    session_ended: Arc<AtomicBool>,
    /// Last announced format (width, height, fps).
    format: Option<(u32, u32, u8)>,
    last_bitrate_sent: Option<u32>,
    keyframes: KeyframeThrottle,
    rate_window_start: Instant,
    rate_window_frames: u64,
    rate_window_bytes: u64,
    last_stats_sent: Instant,
    audio: AudioPlayer,
    last_audio_error: Option<String>,
}

impl Worker {
    fn run(mut self) {
        self.audio.set_enabled(self.audio_enabled);
        loop {
            // Commands first: visibility/audio/quality toggles and stop.
            loop {
                match self.commands.try_recv() {
                    Ok(Command::SetPreviewVisible(visible)) => {
                        self.preview_visible = visible;
                        // Ordered with the frames that follow it.
                        let _ = self.preview_tx.send(PreviewMsg::SetVisible(visible));
                    }
                    Ok(Command::SetVirtualWebcam(enabled)) => {
                        self.vcam_enabled = enabled;
                        let _ = self.preview_tx.send(PreviewMsg::SetVirtualWebcam(enabled));
                    }
                    Ok(Command::SetAudioEnabled(enabled)) => {
                        self.audio_enabled = enabled;
                        self.audio.set_enabled(enabled);
                    }
                    Ok(Command::SetQuality(quality)) => {
                        self.quality = quality;
                        self.send_bitrate_for_format();
                    }
                    Ok(Command::Stop) => {
                        self.session_ended.store(true, Ordering::Relaxed);
                        return;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            // A late OBS client (or an OBS queue overflow) asked for a
            // fresh keyframe. Leave the flag set while throttled so the
            // request goes out as soon as the interval allows.
            if self.keyframe_requested.load(Ordering::Relaxed) && self.keyframes.try_acquire() {
                self.keyframe_requested.store(false, Ordering::Relaxed);
                let _ = self.session.control.send(Packet::RequestKeyframe);
            }
            let first = match self.session.events.recv_timeout(Duration::from_millis(100)) {
                Ok(event) => event,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    self.maybe_send_stats();
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.send_ui(UiEvent::Disconnected("Connection closed.".into()));
                    return;
                }
            };
            // Drain what is already queued. Forwarding is cheap (no
            // decode here), so a batch is just forwarded in order; it
            // must never poison OBS or the preview into a keyframe wait.
            let mut batch = vec![first];
            while batch.len() < 256 {
                match self.session.events.try_recv() {
                    Ok(event) => batch.push(event),
                    Err(_) => break,
                }
            }
            for event in batch {
                match event {
                    LinkEvent::Connected { kind, device_name } => {
                        let _ = self
                            .session
                            .control
                            .send(Packet::SetAudioEnabled(self.audio_enabled));
                        self.keyframes.acquire_forced();
                        let _ = self.session.control.send(Packet::RequestKeyframe);
                        self.send_ui(UiEvent::Connected { kind, device_name });
                    }
                    LinkEvent::Packet(packet) => self.on_packet(packet),
                    LinkEvent::PairingToken(token) => {
                        // Stored here, on the worker, not by the UI:
                        // the window may be hidden in the tray and
                        // its update loop stalled, and the token must
                        // survive even if the app is quit before the
                        // window is reopened.
                        if crate::config::store_pairing_token(&token) {
                            link_core::log("pairing token stored for this computer");
                            self.send_ui(UiEvent::PairingStored);
                        } else {
                            link_core::log("pairing token from phone was malformed, not stored");
                        }
                    }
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
            self.maybe_send_stats();
        }
    }

    fn maybe_send_stats(&mut self) {
        if self.last_stats_sent.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.last_stats_sent = Instant::now();
        // Received rate over the elapsed window, including empty
        // windows: a stalled stream must read 0 FPS, not freeze at the
        // last good value.
        let elapsed = self.rate_window_start.elapsed().as_secs_f32();
        if elapsed > 0.0 {
            self.stats.received_fps = self.rate_window_frames as f32 / elapsed;
            self.stats.bitrate_bps = self.rate_window_bytes as f32 * 8.0 / elapsed;
        }
        self.rate_window_start = Instant::now();
        self.rate_window_frames = 0;
        self.rate_window_bytes = 0;
        self.stats.preview_dropped = self.preview_dropped.load(Ordering::Relaxed);
        if let Ok(preview) = self.preview_stats.lock() {
            self.stats.frames_decoded = preview.frames_decoded;
            self.stats.decoded_size = preview.decoded_size;
            self.stats.decode_errors = preview.decode_errors;
            self.stats.preview_fps = preview.preview_fps;
        }
        self.send_ui(UiEvent::Stats(self.stats));
        let audio_error = self.audio.error();
        if audio_error != self.last_audio_error {
            self.last_audio_error = audio_error.clone();
            self.send_ui(UiEvent::AudioError(audio_error));
        }
    }

    fn send_ui(&self, event: UiEvent) {
        if matches!(event, UiEvent::Disconnected(_) | UiEvent::Error(_)) {
            self.session_ended.store(true, Ordering::Relaxed);
        }
        let _ = self.ui_tx.send(event);
        self.ctx.request_repaint();
    }

    /// Sends the encoder bitrate for the announced format and quality.
    /// Rotation re-announces the same format: skip resending the same
    /// value so the encoder is not churned for nothing.
    fn send_bitrate_for_format(&mut self) {
        let Some((width, height, fps)) = self.format else {
            return;
        };
        let bitrate = self.quality.bitrate_for(width, height, fps);
        if self.last_bitrate_sent == Some(bitrate) {
            return;
        }
        self.last_bitrate_sent = Some(bitrate);
        link_core::log(&format!(
            "set bitrate {} Mbps for {width}x{height}@{fps} ({:?})",
            bitrate / 1_000_000,
            self.quality
        ));
        let _ = self.session.control.send(Packet::SetBitrate(bitrate));
    }

    fn on_packet(&mut self, packet: Packet) {
        // Republish for the OBS plugin before anything else. The encoded
        // message is shared between clients with Arc instead of cloned
        // per client, and encoding is skipped entirely when no OBS
        // client is connected (only Configs are cached for late joiners).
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
                self.format = Some((width as u32, height as u32, fps));
                link_core::log(&format!("video config {width}x{height}@{fps}"));
                self.send_bitrate_for_format();
                // Configs are rare and must not be dropped: blocking here
                // is bounded by one in-flight decode.
                let _ = self.preview_tx.send(PreviewMsg::Config {
                    width,
                    height,
                    fps,
                    sps_pps,
                });
            }
            Packet::Frame { key, pts_us, data } => {
                self.stats.frames_received += 1;
                self.rate_window_frames += 1;
                self.rate_window_bytes += data.len() as u64;
                if self.stats.frames_received == 1 {
                    link_core::log(&format!("first frame: key={key} bytes={}", data.len()));
                }
                if !self.preview_visible && !self.vcam_enabled {
                    return; // OBS-only / hidden: no decode at all.
                }
                // Never block forwarding on the decoder: a full preview
                // queue drops this frame for the preview only, marks the
                // reference chain broken and asks for a keyframe so the
                // preview resyncs promptly instead of at the next GOP.
                match self
                    .preview_tx
                    .try_send(PreviewMsg::Frame { key, pts_us, data })
                {
                    Ok(()) => {}
                    Err(std::sync::mpsc::TrySendError::Full(_)) => {
                        self.preview_gap.store(true, Ordering::Relaxed);
                        self.preview_dropped.fetch_add(1, Ordering::Relaxed);
                        if self.keyframes.try_acquire() {
                            let _ = self.session.control.send(Packet::RequestKeyframe);
                        }
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {}
                }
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
            // Pairing tokens arrive as their own LinkEvent and are
            // stored by the worker; one reaching on_packet is never
            // republished towards OBS (kind is None above) or shown.
            Packet::PairingToken(_) => {}
            _ => {}
        }
    }
}

struct PreviewDecoder {
    messages: std::sync::mpsc::Receiver<PreviewMsg>,
    control: std::sync::mpsc::Sender<Packet>,
    preview_slot: Arc<Mutex<Option<PreviewFrame>>>,
    gap: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    stats: Arc<Mutex<PreviewStats>>,
    ctx: egui::Context,
    visible: bool,
    vcam: VirtualWebcam,
    decoder: Option<Decoder>,
    sps_pps: Vec<u8>,
    /// Reused Annex B buffer (SPS/PPS + access unit) for the decoder.
    annexb: Vec<u8>,
    /// Emit YUV planes (GPU renderer) instead of converting to RGB.
    planes: bool,
    pool: FramePool,
    /// Preview decode is paused until the next keyframe (preview was
    /// hidden, or frames were dropped): deltas cannot be decoded alone.
    awaiting_keyframe: bool,
    stream_fps: u8,
    /// Size announced by the last Config packet.
    announced: (usize, usize),
    /// Last decoded size logged as mismatching the announcement,
    /// so the rotation diagnostic logs once per format, not per frame.
    mismatch_logged: (usize, usize),
    last_convert: Instant,
    /// Current conversion cadence: the stream frame interval, doubled
    /// (up to 250 ms) while drops show decode cannot keep up, so
    /// conversion stops competing with decode. Decoding itself always
    /// runs for every queued frame; skipping a delta would break the
    /// reference chain.
    convert_interval: Duration,
    last_drop_seen: u64,
    last_drop_at: Instant,
    last_pts_us: Option<i64>,
    keyframes: KeyframeThrottle,
    fps_window_start: Instant,
    fps_window_frames: u64,
}

impl PreviewDecoder {
    fn run(mut self) {
        loop {
            let message = match self.messages.recv_timeout(Duration::from_millis(250)) {
                Ok(message) => message,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // Keep virtual-webcam frames flowing while the
                    // phone encoder restarts (rotation/reconnect):
                    // a stalled device gets dropped by consumer
                    // apps and must be reselected.
                    self.vcam.tick();
                    // Decay the preview rate when nothing is converting.
                    if self.fps_window_start.elapsed() >= Duration::from_secs(1) {
                        self.fps_window_start = Instant::now();
                        self.fps_window_frames = 0;
                        if let Ok(mut stats) = self.stats.lock() {
                            stats.preview_fps = 0.0;
                        }
                    }
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            };
            match message {
                PreviewMsg::Config {
                    width,
                    height,
                    fps,
                    sps_pps,
                } => {
                    self.stream_fps = fps;
                    self.announced = (width as usize, height as usize);
                    self.mismatch_logged = (0, 0);
                    self.vcam
                        .set_announced_dims(width as usize, height as usize);
                    // Rotation sends a new Config; keep the last
                    // canvas frame flowing until the new keyframe.
                    self.vcam.tick();
                    self.sps_pps = sps_pps;
                    // Note: OpenH264's num_threads option is documented
                    // by the crate as likely to segfault, and the phone
                    // emits single-slice frames that slice threading
                    // cannot split anyway, so decode stays single
                    // threaded and overload is shed as preview drops.
                    self.decoder = Decoder::new().ok();
                    self.awaiting_keyframe = true;
                    self.last_pts_us = None;
                    self.convert_interval = self.target_convert_interval();
                }
                PreviewMsg::SetVisible(visible) => {
                    if visible && !self.visible {
                        // Resume cleanly from a keyframe.
                        self.awaiting_keyframe = true;
                        self.keyframes.acquire_forced();
                        let _ = self.control.send(Packet::RequestKeyframe);
                    }
                    self.visible = visible;
                }
                PreviewMsg::SetVirtualWebcam(enabled) => {
                    if enabled && !self.vcam.enabled() {
                        self.awaiting_keyframe = true;
                        self.keyframes.acquire_forced();
                        let _ = self.control.send(Packet::RequestKeyframe);
                    }
                    self.vcam.set_enabled(enabled);
                }
                PreviewMsg::Frame { key, pts_us, data } => self.on_frame(key, pts_us, &data),
            }
        }
    }

    fn target_convert_interval(&self) -> Duration {
        // Convert at up to the stream rate (60 FPS streams get a 60 FPS
        // preview), never faster than the stream itself.
        let fps = u32::from(self.stream_fps).clamp(1, 60);
        Duration::from_micros(1_000_000 / u64::from(fps))
    }

    fn request_keyframe(&mut self) {
        if self.keyframes.try_acquire() {
            let _ = self.control.send(Packet::RequestKeyframe);
        }
    }

    fn on_frame(&mut self, key: bool, pts_us: i64, data: &[u8]) {
        if !self.visible && !self.vcam.enabled() {
            return;
        }
        // A forwarder-side drop broke the reference chain.
        if self.gap.swap(false, Ordering::Relaxed) && !key {
            self.awaiting_keyframe = true;
        }
        // A pts jump means frames were dropped upstream (phone or ADB
        // queue): resync on a keyframe, requested immediately.
        if let Some(last) = self.last_pts_us {
            let frame_interval = if self.stream_fps > 0 {
                1_000_000 / i64::from(self.stream_fps)
            } else {
                33_333
            };
            if pts_us - last > frame_interval * 3 && !key {
                self.awaiting_keyframe = true;
                self.request_keyframe();
            }
        }
        self.last_pts_us = Some(pts_us);
        if self.awaiting_keyframe && !key {
            return;
        }
        if key {
            self.awaiting_keyframe = false;
        }
        // Adapt the conversion cadence to observed overload: fresh
        // drops halve the conversion rate (decode keeps priority);
        // two quiet seconds restore the stream-rate cadence.
        let dropped = self.dropped.load(Ordering::Relaxed);
        if dropped != self.last_drop_seen {
            self.last_drop_seen = dropped;
            self.last_drop_at = Instant::now();
            self.convert_interval = (self.convert_interval * 2).min(Duration::from_millis(250));
        } else if self.last_drop_at.elapsed() >= Duration::from_secs(2)
            && self.convert_interval > self.target_convert_interval()
        {
            self.convert_interval = self.target_convert_interval();
        }
        // Take the decoder out so convert_preview can borrow self while
        // the decoded frame borrows the decoder.
        let Some(mut decoder) = self.decoder.take() else {
            return;
        };
        self.annexb.clear();
        if key {
            self.annexb.extend_from_slice(&self.sps_pps);
        }
        self.annexb.extend_from_slice(data);
        let decoded = decoder.decode(&self.annexb);
        match &decoded {
            Ok(Some(yuv)) => {
                let (decoded_w, decoded_h) = yuv.dimensions();
                if (decoded_w, decoded_h) != self.announced
                    && self.announced != (0, 0)
                    && self.mismatch_logged != (decoded_w, decoded_h)
                {
                    // Evidence for the Wi-Fi rotation stretch: the
                    // desktop transports (ADB and Wi-Fi share
                    // run_companion) and preview/OBS/vcam all use
                    // decoded dimensions, so a mismatch here means
                    // the phone announced one format and encoded
                    // another. Display aspect follows the
                    // announcement (display_dims) to unsqueeze.
                    self.mismatch_logged = (decoded_w, decoded_h);
                    link_core::log(&format!(
                        "video size mismatch: phone announced {}x{} but frames decode as {}x{}",
                        self.announced.0, self.announced.1, decoded_w, decoded_h
                    ));
                }
                if let Ok(mut stats) = self.stats.lock() {
                    stats.frames_decoded += 1;
                    stats.decoded_size = (decoded_w as u32, decoded_h as u32);
                }
                if self.vcam.enabled() {
                    let (w, h) = yuv.dimensions();
                    let (ys, us, vs) = yuv.strides();
                    self.vcam
                        .write_i420(w, h, yuv.y(), ys, yuv.u(), us, yuv.v(), vs);
                }
                if self.visible {
                    self.convert_preview(yuv);
                }
            }
            Ok(None) => {}
            Err(error) => {
                let first = if let Ok(mut stats) = self.stats.lock() {
                    stats.decode_errors += 1;
                    stats.decode_errors == 1
                } else {
                    false
                };
                if first {
                    link_core::log(&format!("decode error: {error}"));
                }
                // Corrupt reference chain: wait for a keyframe.
                self.awaiting_keyframe = true;
                self.request_keyframe();
            }
        }
        self.decoder = Some(decoder);
    }

    /// Converts the decoded frame for the preview at the current
    /// conversion cadence, and only when the UI consumed the previous
    /// frame.
    fn convert_preview(&mut self, yuv: &openh264::decoder::DecodedYUV) {
        if self.last_convert.elapsed() < self.convert_interval {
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
        let mut data = self
            .pool
            .lock()
            .ok()
            .and_then(|mut pool| pool.pop())
            .unwrap_or_default();
        let (out_w, out_h) = if self.planes {
            // Full resolution: the GPU scales, the CPU only copies rows.
            let (ys, us, vs) = yuv.strides();
            let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
            data.clear();
            data.reserve(width * height + 2 * cw * ch);
            pack_plane(&mut data, yuv.y(), ys, width, height);
            pack_plane(&mut data, yuv.u(), us, cw, ch);
            pack_plane(&mut data, yuv.v(), vs, cw, ch);
            (width, height)
        } else {
            convert_rgb(yuv, self.stream_fps, &mut data)
        };
        let (display_width, display_height) =
            crate::virtual_webcam::display_dims(self.announced, (width, height));
        // Only the aspect matters for display; when no correction
        // applies keep the (possibly downscaled) output size.
        let (display_width, display_height) = if (display_width, display_height) == (width, height)
        {
            (out_w, out_h)
        } else {
            (display_width, display_height)
        };
        let frame = PreviewFrame {
            width: out_w,
            height: out_h,
            display_width,
            display_height,
            data,
        };
        if let Ok(mut slot) = self.preview_slot.lock() {
            *slot = Some(frame);
        }
        self.ctx.request_repaint();
        self.fps_window_frames += 1;
        let elapsed = self.fps_window_start.elapsed();
        if elapsed >= Duration::from_millis(500) {
            if let Ok(mut stats) = self.stats.lock() {
                stats.preview_fps = self.fps_window_frames as f32 / elapsed.as_secs_f32();
            }
            self.fps_window_start = Instant::now();
            self.fps_window_frames = 0;
        }
    }
}

/// CPU fallback: BT.709 conversion with downscaling, used only when the video
/// shader is unavailable. Returns the output size.
fn convert_rgb(
    yuv: &openh264::decoder::DecodedYUV,
    stream_fps: u8,
    rgb: &mut Vec<u8>,
) -> (usize, usize) {
    let (width, height) = yuv.dimensions();
    // Cap the preview width: the window is at most ~1120 px wide.
    // 60 FPS streams cap lower (1280) because every converted frame
    // is also a full RGB texture upload on the UI thread; at 30 FPS
    // and below 1920 keeps fullscreen sharp.
    let cap = if stream_fps > 30 { 1280 } else { 1920 };
    let step = (width.div_ceil(cap)).max(1);
    let (out_w, out_h) = (width / step, height / step);
    let (ys, us, vs) = yuv.strides();
    let (yp, up, vp) = (yuv.y(), yuv.u(), yuv.v());
    rgb.resize(out_w * out_h * 3, 0);
    for oy in 0..out_h {
        let y = oy * step;
        let out = &mut rgb[oy * out_w * 3..(oy + 1) * out_w * 3];
        for ox in 0..out_w {
            let x = ox * step;
            // Box-average the luma block instead of picking one
            // pixel: nearest-neighbour downscaling of 4K aliased
            // into visible grain. Chroma is already subsampled, so
            // its centre sample is enough.
            let mut luma = 0u32;
            for dy in 0..step {
                let row = &yp[(y + dy) * ys + x..(y + dy) * ys + x + step];
                luma += row.iter().map(|&p| u32::from(p)).sum::<u32>();
            }
            let yy = (luma / (step * step) as u32) as i32;
            let cx = (x + step / 2) / 2;
            let cy = (y + step / 2) / 2;
            let uu = i32::from(up[cy * us + cx]) - 128;
            let vv = i32::from(vp[cy * vs + cx]) - 128;
            let (r, g, b) = yuv_to_rgb(yy, uu, vv);
            let i = ox * 3;
            out[i] = r;
            out[i + 1] = g;
            out[i + 2] = b;
        }
    }
    (out_w, out_h)
}

/// BT.709 limited-range YUV to RGB, integer math. The phone encoder
/// emits limited-range BT.709; treating the luma as full range (the old
/// conversion) compressed contrast and shifted colours.
fn yuv_to_rgb(y: i32, u: i32, v: i32) -> (u8, u8, u8) {
    let yy = 298 * (y - 16) + 128;
    let r = (yy + 459 * v) >> 8;
    let g = (yy - 55 * u - 136 * v) >> 8;
    let b = (yy + 541 * u) >> 8;
    (
        r.clamp(0, 255) as u8,
        g.clamp(0, 255) as u8,
        b.clamp(0, 255) as u8,
    )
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
pub struct ObsRepublisher {
    pub clients: Vec<ObsClient>,
    pub last_config: Option<Arc<[u8]>>,
    pub last_audio_config: Option<Arc<[u8]>>,
    /// Set when a client queue overflows, so the forwarder asks the
    /// phone for a keyframe right away instead of leaving OBS frozen
    /// until the next natural one.
    keyframe_requested: Arc<AtomicBool>,
}

impl Default for ObsRepublisher {
    fn default() -> Self {
        Self {
            clients: Vec::new(),
            last_config: None,
            last_audio_config: None,
            keyframe_requested: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ObsRepublisher {
    fn publish(&mut self, message: &Arc<[u8]>, is_config: bool, is_key: bool, is_audio: bool) {
        let keyframe_requested = Arc::clone(&self.keyframe_requested);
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
                    if !client.awaiting_keyframe {
                        keyframe_requested.store(true, Ordering::Relaxed);
                    }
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
    let keyframe_requested = Arc::new(AtomicBool::new(false));
    let republisher = Arc::new(Mutex::new(ObsRepublisher {
        keyframe_requested: Arc::clone(&keyframe_requested),
        ..ObsRepublisher::default()
    }));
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
            // 90 messages is 1.5 s of 60 FPS video plus audio: enough
            // for a momentary OBS stall (scene switch, encoder spike)
            // without a keyframe resync, small enough to bound RAM.
            // Messages are Arc-shared between clients.
            let (tx, rx) = std::sync::mpsc::sync_channel::<Arc<[u8]>>(90);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_scales_with_format_and_quality() {
        // Balanced is the phone's recommended bitrate for the format.
        assert_eq!(
            StreamQuality::Balanced.bitrate_for(3840, 2160, 30),
            24_000_000
        );
        assert_eq!(
            StreamQuality::Balanced.bitrate_for(3840, 2160, 60),
            36_000_000
        );
        assert_eq!(
            StreamQuality::Balanced.bitrate_for(1920, 1080, 60),
            16_000_000
        );
        assert_eq!(
            StreamQuality::Balanced.bitrate_for(1920, 1080, 30),
            10_000_000
        );
        assert_eq!(
            StreamQuality::Balanced.bitrate_for(1280, 720, 30),
            6_000_000
        );
        // Portrait has the same pixel count as landscape.
        assert_eq!(
            StreamQuality::Balanced.bitrate_for(2160, 3840, 60),
            36_000_000
        );
        assert_eq!(StreamQuality::High.bitrate_for(3840, 2160, 60), 50_000_000);
        assert_eq!(StreamQuality::Saver.bitrate_for(3840, 2160, 30), 14_000_000);
        assert_eq!(
            StreamQuality::from_config(Some("high")),
            StreamQuality::High
        );
        assert_eq!(
            StreamQuality::from_config(Some("bogus")),
            StreamQuality::Balanced
        );
        assert_eq!(StreamQuality::from_config(None), StreamQuality::Balanced);
    }

    #[test]
    fn pack_plane_drops_row_padding() {
        let plane = [1, 2, 9, 3, 4, 9];
        let mut out = Vec::new();
        pack_plane(&mut out, &plane, 3, 2, 2);
        assert_eq!(out, [1, 2, 3, 4]);
    }

    #[test]
    fn frame_pool_is_bounded() {
        let pool = FramePool::default();
        for _ in 0..10 {
            recycle(
                &pool,
                PreviewFrame {
                    width: 1,
                    height: 1,
                    display_width: 1,
                    display_height: 1,
                    data: vec![0],
                },
            );
        }
        assert_eq!(pool.lock().map(|p| p.len()).ok(), Some(POOL_SIZE));
    }

    #[test]
    fn bt709_limited_range_conversion() {
        // Limited-range black and white map to full-range extremes.
        assert_eq!(yuv_to_rgb(16, 0, 0), (0, 0, 0));
        assert_eq!(yuv_to_rgb(235, 0, 0), (255, 255, 255));
        // Mid grey stays neutral.
        let (r, g, b) = yuv_to_rgb(126, 0, 0);
        assert_eq!((r, g, b), (128, 128, 128));
        // Saturated red (BT.709 limited: Y=63, U=-58, V=112 approx).
        let (r, g, b) = yuv_to_rgb(63, -58, 112);
        assert!(r > 240 && g < 20 && b < 20, "got ({r}, {g}, {b})");
    }
}
