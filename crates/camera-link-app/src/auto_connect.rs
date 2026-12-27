//! Silent ADB auto-connect while the window is minimized or hidden in
//! the system tray (Settings toggle, default OFF).
//!
//! A supervisor thread does the work, not the UI update loop: while
//! the window is hidden the OS may deliver no paint messages, so
//! `update()` can stall for hours and anything queued for it (the old
//! tray design) would never run. The supervisor therefore runs the
//! whole attempt itself through the existing ADB connect path
//! (platform-tools check/download, then `adb::connect`), spawns the
//! stream worker, and only hands the session to the UI once the phone
//! actually connected. Failures are logged and otherwise silent: no
//! error banner, no status spam, retry after [`RETRY_INTERVAL`].
//! The one exception is a pairing rejection (HTTP 401/429: this
//! computer is not paired yet, its token is no longer trusted, or
//! pairing is locked): silent retries stop instead of hammering the
//! phone with rejected credentials, and the notice is surfaced once
//! when the window is opened so the user can enter the code. Auto-
//! connect authenticates with the stored trusted token when there
//! is one, and with no code otherwise (older phones connect as
//! before; a newer phone answers pairing_required).
//!
//! While a connected session waits for the UI to adopt it (window
//! still hidden), the supervisor keeps draining its UI events,
//! coalescing stats, so the queue cannot grow unbounded; if that
//! session drops before adoption it is discarded silently and the
//! retry cycle resumes. OBS/virtual-webcam/audio already work during
//! that time because the stream worker is fully running.

use crate::stream::{self, StreamHandle, UiEvent};
use link_core::adb;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Delay between silent attempts.
pub const RETRY_INTERVAL: Duration = Duration::from_secs(15);
/// How long one attempt may take to reach the phone's Connected event
/// before it is abandoned (ADB startup plus the 5 s handshake budget
/// in link-core, with slack). Prevents a wedged `adb` from blocking
/// every later attempt and manual connects.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(25);
/// After a platform-tools download failure, wait longer before trying
/// to download again instead of hammering the network every 15 s.
const DOWNLOAD_RETRY_INTERVAL: Duration = Duration::from_secs(300);

/// Gating predicate for one silent attempt. Pure, so the exact
/// conditions are unit-tested: enabled AND window in the background
/// (minimized or hidden in the tray) AND nothing connected/connecting
/// AND no attempt already running AND no connected session waiting
/// for adoption AND pairing not rejected AND the retry interval has
/// elapsed.
pub fn should_attempt(
    enabled: bool,
    window_background: bool,
    busy_or_connected: bool,
    attempt_in_progress: bool,
    has_pending_session: bool,
    pairing_blocked: bool,
    retry_due: bool,
) -> bool {
    enabled
        && window_background
        && !busy_or_connected
        && !attempt_in_progress
        && !has_pending_session
        && !pairing_blocked
        && retry_due
}

/// Settings snapshot the supervisor needs to spawn a stream exactly
/// like a manual connect would. The UI refreshes it every frame.
#[derive(Clone, Copy)]
pub struct AutoSettings {
    pub audio_enabled: bool,
    pub quality: stream::StreamQuality,
    pub virtual_webcam: bool,
}

/// A connected session plus the UI events buffered while it waited
/// for adoption (Connected first, then latest stats/audio state).
pub struct PendingSession {
    pub handle: StreamHandle,
    pub buffered: Vec<UiEvent>,
}

/// State shared between the UI thread and the supervisor thread.
pub struct AutoConnectShared {
    enabled: AtomicBool,
    window_background: AtomicBool,
    /// UI mirror: a session exists or a manual connect is in flight.
    busy_or_connected: AtomicBool,
    /// Set by the stream worker when its session ends, so the
    /// supervisor can retry after a drop even if the UI update loop
    /// is stalled while hidden and never cleared the busy mirror.
    session_ended: Arc<AtomicBool>,
    attempt_in_progress: AtomicBool,
    /// Set when the phone rejected pairing (401/429): silent
    /// retries stop until the user pairs manually, forgets pairing,
    /// or re-enables auto-connect.
    pairing_blocked: AtomicBool,
    /// The pairing rejection to surface once when the window opens.
    pairing_notice: Mutex<Option<String>>,
    settings: Mutex<AutoSettings>,
    pending: Mutex<Option<PendingSession>>,
}

impl AutoConnectShared {
    pub fn new(enabled: bool, settings: AutoSettings) -> Arc<Self> {
        Arc::new(Self {
            enabled: AtomicBool::new(enabled),
            window_background: AtomicBool::new(false),
            busy_or_connected: AtomicBool::new(false),
            session_ended: Arc::new(AtomicBool::new(false)),
            attempt_in_progress: AtomicBool::new(false),
            pairing_blocked: AtomicBool::new(false),
            pairing_notice: Mutex::new(None),
            settings: Mutex::new(settings),
            pending: Mutex::new(None),
        })
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            // Turning auto-connect on is an explicit retry request.
            self.clear_pairing_block();
        }
    }

    pub fn pairing_blocked(&self) -> bool {
        self.pairing_blocked.load(Ordering::Relaxed)
    }

    /// Records a pairing rejection: stop silent retries and keep
    /// the message for the UI to surface when the window opens.
    fn note_pairing_rejection(&self, message: String) {
        self.pairing_blocked.store(true, Ordering::Relaxed);
        *self
            .pairing_notice
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(message);
    }

    /// Takes the pending pairing notice, if any (shown once).
    pub fn take_pairing_notice(&self) -> Option<String> {
        self.pairing_notice
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Pairing state changed (manual connect succeeded, token
    /// stored, pairing forgotten, auto-connect re-enabled): silent
    /// retries may resume.
    pub fn clear_pairing_block(&self) {
        self.pairing_blocked.store(false, Ordering::Relaxed);
        *self
            .pairing_notice
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Mirrors UI state into the supervisor's view. Called every UI
    /// frame, and once at startup for the `--minimized` case.
    pub fn mirror_ui(
        &self,
        window_background: bool,
        busy_or_connected: bool,
        settings: AutoSettings,
    ) {
        self.window_background
            .store(window_background, Ordering::Relaxed);
        self.busy_or_connected
            .store(busy_or_connected, Ordering::Relaxed);
        *self.settings.lock().unwrap_or_else(PoisonError::into_inner) = settings;
    }

    /// The flag handed to every stream spawn (manual and automatic):
    /// the worker sets it when the session ends.
    pub fn session_ended_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.session_ended)
    }

    pub fn session_ended(&self) -> bool {
        self.session_ended.load(Ordering::Relaxed)
    }

    /// A silent attempt is running right now; manual connects wait
    /// for it instead of fighting over the same ADB forward.
    pub fn attempt_in_progress(&self) -> bool {
        self.attempt_in_progress.load(Ordering::Relaxed)
    }

    pub fn has_pending_session(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Takes the connected session waiting for adoption, if any.
    pub fn take_pending_session(&self) -> Option<PendingSession> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn settings(&self) -> AutoSettings {
        *self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn busy_effective(&self) -> bool {
        self.busy_or_connected.load(Ordering::Relaxed) && !self.session_ended()
    }
}

/// Spawns the supervisor thread. It runs for the whole process; when
/// the toggle is off it only wakes once a second to re-check.
pub fn spawn_supervisor(
    shared: Arc<AutoConnectShared>,
    ctx: egui::Context,
    obs: stream::ObsHandles,
    planes: bool,
    pool: stream::FramePool,
) {
    std::thread::spawn(move || {
        let mut next_attempt = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(1));
            // Keep a not-yet-adopted session drained (and notice if
            // it dropped) even while no new attempt is due.
            if drain_pending(&shared) {
                next_attempt = Instant::now() + RETRY_INTERVAL;
            }
            let due = Instant::now() >= next_attempt;
            if !should_attempt(
                shared.enabled.load(Ordering::Relaxed),
                shared.window_background.load(Ordering::Relaxed),
                shared.busy_effective(),
                shared.attempt_in_progress(),
                shared.has_pending_session(),
                shared.pairing_blocked(),
                due,
            ) {
                continue;
            }
            shared.attempt_in_progress.store(true, Ordering::Relaxed);
            let started = Instant::now();
            let outcome = attempt(&shared, &ctx, &obs, planes, &pool);
            shared.attempt_in_progress.store(false, Ordering::Relaxed);
            next_attempt = match outcome {
                AttemptOutcome::Connected => started + RETRY_INTERVAL,
                AttemptOutcome::Failed => {
                    // Every ~15 s, but never in a tight loop when an
                    // attempt itself took longer than the interval.
                    (started + RETRY_INTERVAL).max(Instant::now() + Duration::from_secs(2))
                }
                AttemptOutcome::DownloadFailed => Instant::now() + DOWNLOAD_RETRY_INTERVAL,
                // Blocked by the pairing gate until the user acts;
                // the schedule itself no longer matters.
                AttemptOutcome::PairingRejected => Instant::now() + DOWNLOAD_RETRY_INTERVAL,
            };
        }
    });
}

enum AttemptOutcome {
    Connected,
    Failed,
    DownloadFailed,
    PairingRejected,
}

/// One silent attempt through the existing ADB path. On success the
/// running stream is left in the pending slot for the UI to adopt;
/// every failure is only logged.
fn attempt(
    shared: &AutoConnectShared,
    ctx: &egui::Context,
    obs: &stream::ObsHandles,
    planes: bool,
    pool: &stream::FramePool,
) -> AttemptOutcome {
    // Same platform-tools handling as the manual Connect button:
    // system ADB if present, otherwise the downloaded copy (fetched
    // now if this is the first connect ever).
    if !adb::adb_available() {
        let i18n = crate::i18n::I18n::new();
        match crate::platform_tools::download(&i18n) {
            Ok(path) => adb::set_adb_path(path),
            Err(error) => {
                link_core::log(&format!(
                    "auto-connect: platform-tools unavailable, staying silent: {error}"
                ));
                return AttemptOutcome::DownloadFailed;
            }
        }
    }
    // The window may have been restored (or the toggle turned off)
    // while ADB was being prepared: stop instead of connecting.
    if !shared.enabled.load(Ordering::Relaxed)
        || !shared.window_background.load(Ordering::Relaxed)
        || shared.busy_effective()
    {
        return AttemptOutcome::Failed;
    }
    // Token first when this computer is trusted; no code otherwise
    // (older phones connect as before, a newer phone answers 401
    // pairing_required and the rejection path below stops retries).
    let identity = match crate::config::pairing_identity(None) {
        Ok(identity) => identity,
        Err(error) => {
            link_core::log(&format!("auto-connect attempt failed silently: {error}"));
            return AttemptOutcome::Failed;
        }
    };
    let session = match adb::connect(8765, identity) {
        Ok(session) => session,
        Err(error) => {
            link_core::log(&format!("auto-connect attempt failed silently: {error}"));
            return AttemptOutcome::Failed;
        }
    };
    let settings = shared.settings();
    shared.session_ended.store(false, Ordering::Relaxed);
    let handle = stream::spawn(
        session,
        obs,
        settings.audio_enabled,
        settings.quality,
        ctx.clone(),
        planes,
        pool.clone(),
        shared.session_ended_flag(),
    );
    if settings.virtual_webcam {
        handle.set_virtual_webcam(true);
    }
    // Wait for the phone to actually connect. adb::connect returns
    // immediately; success/failure arrives as the first UI event.
    let mut buffered: Vec<UiEvent> = Vec::new();
    let deadline = Instant::now() + ATTEMPT_TIMEOUT;
    loop {
        match handle.ui_rx.recv_timeout(Duration::from_millis(250)) {
            Ok(UiEvent::Connected { kind, device_name }) => {
                buffered.push(UiEvent::Connected { kind, device_name });
                break;
            }
            Ok(UiEvent::Error(error)) => {
                if link_core::pairing::is_pairing_error(&error) {
                    // Not paired / token no longer trusted / locked:
                    // stop silent retries, surface once on open.
                    link_core::log(
                        "auto-connect: pairing rejected by the phone, silent retries stopped until pairing is fixed",
                    );
                    shared.note_pairing_rejection(error);
                    return AttemptOutcome::PairingRejected;
                }
                link_core::log(&format!("auto-connect attempt failed silently: {error}"));
                return AttemptOutcome::Failed;
            }
            Ok(UiEvent::Disconnected(reason)) => {
                link_core::log(&format!("auto-connect attempt failed silently: {reason}"));
                return AttemptOutcome::Failed;
            }
            Ok(event) => buffer_event(&mut buffered, event),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    link_core::log("auto-connect attempt timed out silently");
                    return AttemptOutcome::Failed;
                }
                // Restored/disabled mid-attempt: stop, do not connect
                // behind the user's back.
                if !shared.enabled.load(Ordering::Relaxed)
                    || !shared.window_background.load(Ordering::Relaxed)
                {
                    link_core::log("auto-connect attempt abandoned: window restored");
                    return AttemptOutcome::Failed;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                link_core::log("auto-connect attempt stopped unexpectedly, staying silent");
                return AttemptOutcome::Failed;
            }
        }
    }
    // Connected. If the user came back in the meantime, still hand the
    // session over: the UI adopts it on the next frame and shows the
    // live preview instead of making them connect again by hand. Only
    // a disabled toggle discards it.
    if !shared.enabled.load(Ordering::Relaxed) {
        return AttemptOutcome::Failed;
    }
    link_core::log("auto-connect: phone connected in the background");
    *shared
        .pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(PendingSession { handle, buffered });
    ctx.request_repaint();
    AttemptOutcome::Connected
}

/// Buffers one UI event for adoption, coalescing repeat stats/audio
/// state so a long-hidden window cannot accumulate an unbounded queue.
fn buffer_event(buffered: &mut Vec<UiEvent>, event: UiEvent) {
    match event {
        UiEvent::Stats(_) => {
            buffered.retain(|e| !matches!(e, UiEvent::Stats(_)));
            buffered.push(event);
        }
        UiEvent::AudioError(_) => {
            buffered.retain(|e| !matches!(e, UiEvent::AudioError(_)));
            buffered.push(event);
        }
        other => buffered.push(other),
    }
}

/// Drains the pending session's events. Returns true when the pending
/// session had dropped and was discarded (caller reschedules retry).
fn drain_pending(shared: &AutoConnectShared) -> bool {
    let mut slot = shared
        .pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(pending) = slot.as_mut() else {
        return false;
    };
    loop {
        match pending.handle.ui_rx.try_recv() {
            Ok(UiEvent::Disconnected(reason)) => {
                link_core::log(&format!(
                    "auto-connect: background session dropped before adoption: {reason}"
                ));
                *slot = None;
                return true;
            }
            Ok(UiEvent::Error(error)) => {
                link_core::log(&format!(
                    "auto-connect: background session errored before adoption: {error}"
                ));
                *slot = None;
                return true;
            }
            Ok(event) => buffer_event(&mut pending.buffered, event),
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::should_attempt;

    #[test]
    fn gating_requires_every_condition() {
        // The one combination that attempts: enabled, background,
        // idle, nothing running or pending, pairing fine, retry due.
        assert!(should_attempt(true, true, false, false, false, false, true));
        // Toggle off.
        assert!(!should_attempt(
            false, true, false, false, false, false, true
        ));
        // Window visible: never auto-connect in the user's face.
        assert!(!should_attempt(
            true, false, false, false, false, false, true
        ));
        // Already connected or connecting.
        assert!(!should_attempt(true, true, true, false, false, false, true));
        // Overlapping attempts are impossible.
        assert!(!should_attempt(true, true, false, true, false, false, true));
        // A connected session already waits for adoption.
        assert!(!should_attempt(true, true, false, false, true, false, true));
        // Pairing was rejected: no silent retries until fixed.
        assert!(!should_attempt(true, true, false, false, false, true, true));
        // Retry interval not elapsed yet.
        assert!(!should_attempt(
            true, true, false, false, false, false, false
        ));
    }
}
