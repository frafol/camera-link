//! Manual libobs FFI registration: async video source "Camera Link".
//!
//! Layouts follow libobs `obs-source.h` / `obs.h` (OBS 30-31). Passing the exact
//! `sizeof(struct obs_source_info)` is critical because `obs_register_source_s`
//! rejects any struct larger than libobs expects.

use super::{FrameReceiver, ReceiverEvent};
use std::ffi::{c_char, c_int, c_long, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

const OBS_SOURCE_VIDEO: u32 = 1 << 0;
const OBS_SOURCE_AUDIO: u32 = 1 << 1;
const OBS_SOURCE_ASYNC: u32 = 1 << 2;
const OBS_SOURCE_DO_NOT_DUPLICATE: u32 = 1 << 7;
const VIDEO_FORMAT_I420: c_int = 1;
/// libobs `audio_format`: AUDIO_FORMAT_16BIT (interleaved s16).
const AUDIO_FORMAT_16BIT: c_int = 2;
/// libobs `speaker_layout` values.
const SPEAKERS_MONO: c_int = 1;
const SPEAKERS_STEREO: c_int = 2;
const VIDEO_CS_709: c_int = 2;
const VIDEO_RANGE_PARTIAL: c_int = 1;
const OBS_ICON_TYPE_CAMERA: c_int = 9;

type Callback = Option<unsafe extern "C" fn(*mut c_void)>;
type Callback2 = Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>;

#[repr(C)]
struct ObsSourceInfo {
    id: *const c_char,
    type_: c_int,
    output_flags: u32,
    get_name: Option<unsafe extern "C" fn(*mut c_void) -> *const c_char>,
    create: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    destroy: Callback,
    get_width: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
    get_height: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
    get_defaults: Callback,
    get_properties: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    update: Callback2,
    activate: Callback,
    deactivate: Callback,
    show: Callback,
    hide: Callback,
    video_tick: Option<unsafe extern "C" fn(*mut c_void, f32)>,
    video_render: Callback2,
    filter_video: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    filter_audio: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    enum_active_sources: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void)>,
    save: Callback2,
    load: Callback2,
    mouse_click: Option<unsafe extern "C" fn(*mut c_void, *const c_void, i32, bool, u32)>,
    mouse_move: Option<unsafe extern "C" fn(*mut c_void, *const c_void, bool)>,
    mouse_wheel: Option<unsafe extern "C" fn(*mut c_void, *const c_void, c_int, c_int)>,
    focus: Option<unsafe extern "C" fn(*mut c_void, bool)>,
    key_click: Option<unsafe extern "C" fn(*mut c_void, *const c_void, bool)>,
    filter_remove: Callback2,
    type_data: *mut c_void,
    free_type_data: Callback,
    audio_render:
        Option<unsafe extern "C" fn(*mut c_void, *mut u64, *mut c_void, u32, usize, usize) -> bool>,
    enum_all_sources: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void)>,
    transition_start: Callback,
    transition_stop: Callback,
    get_defaults2: Callback2,
    get_properties2: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    audio_mix:
        Option<unsafe extern "C" fn(*mut c_void, *mut u64, *mut c_void, usize, usize) -> bool>,
    icon_type: c_int,
    media_play_pause: Option<unsafe extern "C" fn(*mut c_void, bool)>,
    media_restart: Callback,
    media_stop: Callback,
    media_next: Callback,
    media_previous: Callback,
    media_get_duration: Option<unsafe extern "C" fn(*mut c_void) -> i64>,
    media_get_time: Option<unsafe extern "C" fn(*mut c_void) -> i64>,
    media_set_time: Option<unsafe extern "C" fn(*mut c_void, i64)>,
    media_get_state: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    // Order verified against libobs obs-source.h (OBS 31.0.0): version and
    // unversioned_id come before missing_files/video_get_color_space, and
    // filter_add is the last callback.
    version: u32,
    unversioned_id: *const c_char,
    missing_files: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    video_get_color_space: Option<unsafe extern "C" fn(*mut c_void, usize, *const c_int) -> c_int>,
    filter_add: Callback2,
}

// SAFETY: static, only read by libobs after registration.
unsafe impl Sync for ObsSourceInfo {}

#[repr(C)]
struct ObsSourceFrame {
    data: [*mut u8; 8],
    linesize: [u32; 8],
    width: u32,
    height: u32,
    timestamp: u64,
    format: c_int,
    color_matrix: [f32; 16],
    full_range: bool,
    max_luminance: u16,
    color_range_min: [f32; 3],
    color_range_max: [f32; 3],
    flip: bool,
    flags: u8,
    trc: u8,
    refs: c_long,
    prev_frame: bool,
}

/// libobs `struct obs_source_audio` (obs.h). Field order matters:
/// data, frames, speakers, format, samples_per_sec, timestamp.
#[repr(C)]
struct ObsSourceAudio {
    data: [*const u8; 8],
    frames: u32,
    speakers: c_int,
    format: c_int,
    samples_per_sec: u32,
    timestamp: u64,
}

extern "C" {
    // obs_register_source is a static inline in obs-source.h; the exported
    // symbol is obs_register_source_s(info, sizeof(info)).
    fn obs_register_source_s(info: *mut ObsSourceInfo, size: usize);
    fn obs_source_output_video(source: *mut c_void, frame: *const ObsSourceFrame);
    fn obs_source_output_audio(source: *mut c_void, audio: *const ObsSourceAudio);
    fn video_format_get_parameters(
        space: c_int,
        range: c_int,
        matrix: *mut f32,
        range_min: *mut f32,
        range_max: *mut f32,
    );
    fn os_gettime_ns() -> u64;
}

struct SourceData {
    stop: Arc<AtomicBool>,
    width: Arc<AtomicU32>,
    height: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

unsafe extern "C" fn get_name(_type_data: *mut c_void) -> *const c_char {
    b"Camera Link\0".as_ptr().cast()
}

unsafe extern "C" fn create(_settings: *mut c_void, source: *mut c_void) -> *mut c_void {
    let stop = Arc::new(AtomicBool::new(false));
    let width = Arc::new(AtomicU32::new(0));
    let height = Arc::new(AtomicU32::new(0));
    let thread = {
        let stop = Arc::clone(&stop);
        let width = Arc::clone(&width);
        let height = Arc::clone(&height);
        let source_addr = source as usize;
        std::thread::spawn(move || {
            let source = source_addr as *mut c_void;
            while !stop.load(Ordering::Relaxed) {
                match FrameReceiver::connect() {
                    Ok(mut receiver) => loop {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        match receiver.next_event() {
                            Ok(Some(ReceiverEvent::Audio(chunk))) => {
                                // libobs resamples/remixes to the OBS
                                // output format; timestamps use arrival
                                // time like video (phone pts has no shared
                                // epoch with libobs).
                                let speakers = match chunk.channels {
                                    1 => SPEAKERS_MONO,
                                    2 => SPEAKERS_STEREO,
                                    _ => continue,
                                };
                                let frames = (chunk.pcm_s16le.len()
                                    / (2 * chunk.channels as usize))
                                    as u32;
                                if frames == 0 {
                                    continue;
                                }
                                let audio = ObsSourceAudio {
                                    data: [
                                        chunk.pcm_s16le.as_ptr(),
                                        std::ptr::null(),
                                        std::ptr::null(),
                                        std::ptr::null(),
                                        std::ptr::null(),
                                        std::ptr::null(),
                                        std::ptr::null(),
                                        std::ptr::null(),
                                    ],
                                    frames,
                                    speakers,
                                    format: AUDIO_FORMAT_16BIT,
                                    samples_per_sec: chunk.sample_rate,
                                    timestamp: os_gettime_ns(),
                                };
                                obs_source_output_audio(source, &audio);
                            }
                            Ok(Some(ReceiverEvent::Video(frame))) => {
                                // Rotation changes frame dimensions: clear
                                // the async source first so OBS adopts the
                                // new aspect ratio instead of stretching
                                // into the old (e.g. 9:16) bounds.
                                if width.load(Ordering::Relaxed) != frame.width
                                    || height.load(Ordering::Relaxed) != frame.height
                                {
                                    obs_source_output_video(source, std::ptr::null());
                                }
                                width.store(frame.width, Ordering::Relaxed);
                                height.store(frame.height, Ordering::Relaxed);
                                let mut obs_frame = ObsSourceFrame {
                                    data: [
                                        frame.y.as_ptr().cast_mut(),
                                        frame.u.as_ptr().cast_mut(),
                                        frame.v.as_ptr().cast_mut(),
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                    ],
                                    linesize: [
                                        frame.strides[0],
                                        frame.strides[1],
                                        frame.strides[2],
                                        0,
                                        0,
                                        0,
                                        0,
                                        0,
                                    ],
                                    width: frame.width,
                                    height: frame.height,
                                    timestamp: os_gettime_ns(),
                                    format: VIDEO_FORMAT_I420,
                                    color_matrix: [0.0; 16],
                                    full_range: false,
                                    max_luminance: 0,
                                    color_range_min: [0.0; 3],
                                    color_range_max: [0.0; 3],
                                    flip: false,
                                    flags: 0,
                                    trc: 0,
                                    refs: 0,
                                    prev_frame: false,
                                };
                                video_format_get_parameters(
                                    VIDEO_CS_709,
                                    VIDEO_RANGE_PARTIAL,
                                    obs_frame.color_matrix.as_mut_ptr(),
                                    obs_frame.color_range_min.as_mut_ptr(),
                                    obs_frame.color_range_max.as_mut_ptr(),
                                );
                                obs_source_output_video(source, &obs_frame);
                            }
                            // Read timeout: stream still alive, keep waiting.
                            Ok(None) => continue,
                            Err(_) => break,
                        }
                    },
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
                if !stop.load(Ordering::Relaxed) {
                    // Desktop app went away: clear the texture, then retry.
                    width.store(0, Ordering::Relaxed);
                    height.store(0, Ordering::Relaxed);
                    obs_source_output_video(source, std::ptr::null());
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        })
    };
    Box::into_raw(Box::new(SourceData {
        stop,
        width,
        height,
        thread: Some(thread),
    }))
    .cast()
}

unsafe extern "C" fn destroy(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let mut data = Box::from_raw(data.cast::<SourceData>());
    data.stop.store(true, Ordering::Relaxed);
    if let Some(thread) = data.thread.take() {
        // Receiver read timeout is 250 ms, so this join is bounded.
        let _ = thread.join();
    }
}

unsafe extern "C" fn get_width(data: *mut c_void) -> u32 {
    if data.is_null() {
        0
    } else {
        (*data.cast::<SourceData>()).width.load(Ordering::Relaxed)
    }
}

unsafe extern "C" fn get_height(data: *mut c_void) -> u32 {
    if data.is_null() {
        0
    } else {
        (*data.cast::<SourceData>()).height.load(Ordering::Relaxed)
    }
}

static mut SOURCE_INFO: ObsSourceInfo = ObsSourceInfo {
    id: b"camera_link_source\0".as_ptr().cast(),
    type_: 0, // OBS_SOURCE_TYPE_INPUT
    output_flags: OBS_SOURCE_VIDEO | OBS_SOURCE_AUDIO | OBS_SOURCE_ASYNC | OBS_SOURCE_DO_NOT_DUPLICATE,
    get_name: Some(get_name),
    create: Some(create),
    destroy: Some(destroy),
    get_width: Some(get_width),
    get_height: Some(get_height),
    get_defaults: None,
    get_properties: None,
    update: None,
    activate: None,
    deactivate: None,
    show: None,
    hide: None,
    video_tick: None,
    video_render: None,
    filter_video: None,
    filter_audio: None,
    enum_active_sources: None,
    save: None,
    load: None,
    mouse_click: None,
    mouse_move: None,
    mouse_wheel: None,
    focus: None,
    key_click: None,
    filter_remove: None,
    type_data: std::ptr::null_mut(),
    free_type_data: None,
    audio_render: None,
    enum_all_sources: None,
    transition_start: None,
    transition_stop: None,
    get_defaults2: None,
    get_properties2: None,
    audio_mix: None,
    icon_type: OBS_ICON_TYPE_CAMERA,
    media_play_pause: None,
    media_restart: None,
    media_stop: None,
    media_next: None,
    media_previous: None,
    media_get_duration: None,
    media_get_time: None,
    media_set_time: None,
    media_get_state: None,
    version: 1,
    // Set internally by libobs; must not be set manually (obs-source.h).
    unversioned_id: std::ptr::null(),
    missing_files: None,
    video_get_color_space: None,
    filter_add: None,
};

static mut MODULE_POINTER: *mut c_void = std::ptr::null_mut();

#[no_mangle]
pub unsafe extern "C" fn obs_module_set_pointer(module: *mut c_void) {
    MODULE_POINTER = module;
}

#[no_mangle]
pub unsafe extern "C" fn obs_current_module() -> *mut c_void {
    MODULE_POINTER
}

#[no_mangle]
pub extern "C" fn obs_module_ver() -> u32 {
    // Set by build.rs from OBS_API_VER (e.g. "31.0.0"); libobs refuses
    // modules whose major API version does not match.
    env!("OBS_API_VER_PACKED").parse().unwrap_or(30 << 24)
}

#[no_mangle]
pub unsafe extern "C" fn obs_module_load() -> bool {
    obs_register_source_s(
        std::ptr::addr_of_mut!(SOURCE_INFO),
        std::mem::size_of::<ObsSourceInfo>(),
    );
    true
}

#[no_mangle]
pub extern "C" fn obs_module_unload() {}

#[no_mangle]
pub extern "C" fn obs_module_name() -> *const c_char {
    b"Camera Link\0".as_ptr().cast()
}

#[no_mangle]
pub extern "C" fn obs_module_description() -> *const c_char {
    b"Phone camera and microphone over USB (ADB) via the Camera Link desktop app\0"
        .as_ptr()
        .cast()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn source_info_layout_matches_obs31_header() {
        let ptr = std::mem::size_of::<usize>();
        assert_eq!(offset_of!(ObsSourceInfo, id), 0);
        // version/unversioned_id sit after the media callbacks, before
        // missing_files (obs-source.h, OBS 31.0.0).
        assert!(offset_of!(ObsSourceInfo, version) < offset_of!(ObsSourceInfo, unversioned_id));
        assert!(
            offset_of!(ObsSourceInfo, unversioned_id) < offset_of!(ObsSourceInfo, missing_files)
        );
        assert!(
            offset_of!(ObsSourceInfo, missing_files)
                < offset_of!(ObsSourceInfo, video_get_color_space)
        );
        assert!(
            offset_of!(ObsSourceInfo, video_get_color_space)
                < offset_of!(ObsSourceInfo, filter_add)
        );
        assert_eq!(
            offset_of!(ObsSourceInfo, filter_add) + ptr,
            std::mem::size_of::<ObsSourceInfo>()
        );
        assert_eq!(OBS_SOURCE_DO_NOT_DUPLICATE, 1 << 7);
        assert_eq!(OBS_SOURCE_AUDIO, 1 << 1);
        // obs_source_audio layout (obs.h): data[8], frames, speakers, format,
        // samples_per_sec, timestamp (8-byte aligned at the end).
        assert_eq!(offset_of!(ObsSourceAudio, frames), 8 * ptr);
        assert_eq!(offset_of!(ObsSourceAudio, speakers), 8 * ptr + 4);
        assert_eq!(offset_of!(ObsSourceAudio, format), 8 * ptr + 8);
        assert_eq!(offset_of!(ObsSourceAudio, samples_per_sec), 8 * ptr + 12);
        assert_eq!(offset_of!(ObsSourceAudio, timestamp), 8 * ptr + 16);
    }
}
