//! OBS Studio source plugin for Camera Link.
//!
//! The desktop app owns the ADB connection and republishes the packet
//! stream (H.264 video plus raw PCM audio) on a local TCP socket
//! (127.0.0.1:8766, same length-prefixed protocol). This plugin connects to
//! it, decodes, and exposes the result as an OBS source named "Camera Link"
//! with video and audio. Keeping the phone connection in one process avoids
//! the app and OBS fighting over it.
//!
//! The libobs registration lives behind the `obs` feature because it needs
//! libobs headers for the target OBS version at build time (provided in CI);
//! the receiver/decoder core below builds and tests everywhere.

use link_protocol::{MessageDecoder, Packet};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use std::io::Read;
use std::net::TcpStream;
use std::time::Duration;

pub const COMPANION_SOCKET: &str = "127.0.0.1:8766";

/// One decoded frame in I420, ready for `obs_source_output_video`.
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    /// Row strides of the Y/U/V planes (may exceed the visible width).
    pub strides: [u32; 3],
    pub pts_us: i64,
}

/// One chunk of phone microphone audio: interleaved s16le PCM at
/// `sample_rate` Hz (48 kHz) with `channels` channels (mono or stereo).
pub struct AudioChunk {
    pub sample_rate: u32,
    pub channels: u8,
    pub pts_us: i64,
    pub pcm_s16le: Vec<u8>,
}

pub enum ReceiverEvent {
    Video(VideoFrame),
    Audio(AudioChunk),
}

pub struct FrameReceiver {
    stream: TcpStream,
    decoder: MessageDecoder,
    h264: Option<Decoder>,
    sps_pps: Vec<u8>,
    /// Reused Annex B buffer, so decoding does not allocate per frame.
    annexb: Vec<u8>,
    audio_config: Option<(u32, u8)>,
}

impl FrameReceiver {
    pub fn connect() -> std::io::Result<Self> {
        let stream = TcpStream::connect(COMPANION_SOCKET)?;
        stream.set_read_timeout(Some(Duration::from_millis(250)))?;
        Ok(Self {
            stream,
            decoder: MessageDecoder::new(),
            h264: None,
            sps_pps: Vec::new(),
            annexb: Vec::new(),
            audio_config: None,
        })
    }

    /// Reads until the next decoded video frame or audio chunk is
    /// available. `Ok(None)` means "no data yet" (read timeout): the
    /// connection is still alive and the caller should retry. EOF and
    /// protocol errors return `Err`. Audio frames arriving before their
    /// `AudioConfig` are dropped.
    pub fn next_event(&mut self) -> std::io::Result<Option<ReceiverEvent>> {
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match self.decoder.next_packet() {
                Ok(Some(Packet::Config { sps_pps, .. })) => {
                    self.sps_pps = sps_pps;
                    self.h264 = Decoder::new().ok();
                }
                Ok(Some(Packet::Frame { key, pts_us, data })) => {
                    if let Some(frame) = self.decode(key, pts_us, &data) {
                        return Ok(Some(ReceiverEvent::Video(frame)));
                    }
                }
                Ok(Some(Packet::AudioConfig {
                    sample_rate,
                    channels,
                })) => {
                    self.audio_config = Some((sample_rate, channels));
                }
                Ok(Some(Packet::AudioFrame { pts_us, pcm_s16le })) => {
                    if let Some((sample_rate, channels)) = self.audio_config {
                        if sample_rate > 0 && channels > 0 && !pcm_s16le.is_empty() {
                            return Ok(Some(ReceiverEvent::Audio(AudioChunk {
                                sample_rate,
                                channels,
                                pts_us,
                                pcm_s16le,
                            })));
                        }
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    let read = match self.stream.read(&mut chunk) {
                        Ok(read) => read,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                || e.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            return Ok(None);
                        }
                        Err(e) => return Err(e),
                    };
                    if read == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "Camera Link desktop app closed the stream",
                        ));
                    }
                    self.decoder.feed(&chunk[..read]);
                }
                Err(error) => {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
                }
            }
        }
    }

    fn decode(&mut self, key: bool, pts_us: i64, data: &[u8]) -> Option<VideoFrame> {
        // Take the decoder out so the reused buffer can be borrowed
        // while the decoded frame borrows the decoder.
        let mut decoder = self.h264.take()?;
        self.annexb.clear();
        if key {
            self.annexb.extend_from_slice(&self.sps_pps);
        }
        self.annexb.extend_from_slice(data);
        let decoded = decoder.decode(&self.annexb);
        let frame = match decoded {
            Ok(Some(yuv)) => {
                let (width, height) = yuv.dimensions();
                let strides = yuv.strides();
                Some(VideoFrame {
                    width: width as u32,
                    height: height as u32,
                    y: yuv.y().to_vec(),
                    u: yuv.u().to_vec(),
                    v: yuv.v().to_vec(),
                    strides: [strides.0 as u32, strides.1 as u32, strides.2 as u32],
                    pts_us,
                })
            }
            _ => None,
        };
        self.h264 = Some(decoder);
        frame
    }

}

#[cfg(feature = "obs")]
mod obs;
