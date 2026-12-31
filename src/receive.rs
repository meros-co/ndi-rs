//! Receiving one NDI source. `capture` blocks up to its timeout, so callers
//! normally run it on a dedicated thread.

#[cfg(has_ndi)]
use crate::{ffi, quietly};

#[cfg(all(has_ndi, any(target_os = "ios", target_os = "tvos")))]
#[used]
static LINKED: &u8 = &crate::apple_link::REQUESTS;

/// NDI bandwidth tier: full quality, or the sender's low-bandwidth preview
/// stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bandwidth {
    /// Full quality (NDI Standard or HX at source rate).
    Highest,
    /// Preview quality stream (lower resolution/bitrate).
    Lowest,
}

/// One result of [`Receiver::capture`].
#[derive(Debug)]
pub enum Capture {
    /// A raw UYVY frame of `stride * height` bytes. Rows arrive unpadded:
    /// `stride` is `width * 2`.
    Video {
        data: Vec<u8>,
        width: i32,
        height: i32,
        stride: usize,
        /// Sender timestamp in microseconds.
        pts_us: i64,
        /// The sender's timecode in 100 ns units (see
        /// [`Timecode`](crate::Timecode)).
        timecode: i64,
        /// The frame rate the sender declares, as numerator and denominator.
        frame_rate: (i32, i32),
    },
    /// Interleaved float samples at the sender's rate and channel count, as
    /// sent: full scale is 1.0, and louder sound isn't clamped. May be empty.
    Audio {
        pcm: Vec<f32>,
        sample_rate: i32,
        channels: i32,
        /// Sender timestamp in microseconds.
        pts_us: i64,
        /// The sender's timecode in 100 ns units, on the video's clock.
        timecode: i64,
    },
    /// Nothing arrived before the timeout (or only metadata/status).
    Nothing,
    /// The SDK reported a receive error; the connection is unusable.
    Error,
}

/// A [`Receiver`]'s frame counts since it connected, from the SDK.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Performance {
    pub video_received: u64,
    /// Frames that came but were lost before [`Receiver::capture`] took
    /// them, because it wasn't called often enough.
    pub video_dropped: u64,
    pub audio_received: u64,
    pub audio_dropped: u64,
}

/// Packs `height` rows of `stride` bytes down to `row` bytes each. Rows
/// without padding are returned as they are.
pub fn packed(data: Vec<u8>, row: usize, stride: usize, height: usize) -> Vec<u8> {
    if stride <= row || height == 0 {
        return data;
    }
    let mut out = Vec::with_capacity(row * height);
    for line in data.chunks(stride).take(height) {
        out.extend_from_slice(&line[..row.min(line.len())]);
    }
    out
}

/// An SDK timestamp (100 ns units) in microseconds. Never overflows: a sender
/// without a clock leaves it undefined, which is `i64::MAX`.
#[cfg(any(has_ndi, test))]
fn micros(timestamp: i64) -> i64 {
    timestamp / 10
}

/// A connection to one NDI source by name.
pub struct Receiver {
    #[cfg(has_ndi)]
    recv: ffi::NDIlib_recv_instance_t,
    #[cfg(has_ndi)]
    name: std::ffi::CString,
    /// Runs while there is no connection.
    #[cfg(has_ndi)]
    finder: Option<crate::Finder>,
    /// The address NDI was told last.
    #[cfg(has_ndi)]
    address: Option<std::ffi::CString>,
    /// Dropped after the SDK's part is gone.
    #[cfg(all(has_ndi, target_os = "android"))]
    _discovery: std::sync::Arc<crate::discovery::Discovery>,
}

// The SDK's receive instance may be used from any one thread at a time.
unsafe impl Send for Receiver {}

impl Receiver {
    /// Connects to `source_name` (as returned by
    /// [`discover_sources`](crate::discover_sources)). The SDK connects in
    /// the background; frames follow from [`capture`](Self::capture).
    pub fn connect(source_name: &str, bandwidth: Bandwidth) -> Result<Self, String> {
        #[cfg(has_ndi)]
        unsafe {
            use std::ffi::CString;
            if !ffi::NDIlib_initialize() {
                return Err("NDIlib_initialize failed".into());
            }
            #[cfg(target_os = "android")]
            let discovery = crate::discovery::Discovery::keep();
            let c_name = CString::new(source_name).unwrap_or_default();
            let source = ffi::NDIlib_source_t {
                p_ndi_name: c_name.as_ptr(),
                __bindgen_anon_1: Default::default(),
            };
            let create = ffi::NDIlib_recv_create_v3_t {
                source_to_connect_to: source,
                color_format: ffi::NDIlib_recv_color_format_fastest,
                bandwidth: match bandwidth {
                    Bandwidth::Highest => ffi::NDIlib_recv_bandwidth_highest,
                    Bandwidth::Lowest => ffi::NDIlib_recv_bandwidth_lowest,
                },
                allow_video_fields: false,
                p_ndi_recv_name: std::ptr::null(),
            };
            let recv = quietly(|| ffi::NDIlib_recv_create_v3(&create));
            if recv.is_null() {
                return Err("NDIlib_recv_create_v3 failed".into());
            }
            Ok(Self {
                recv,
                name: c_name,
                finder: None,
                address: None,
                #[cfg(target_os = "android")]
                _discovery: discovery,
            })
        }
        #[cfg(not(has_ndi))]
        {
            let _ = (source_name, bandwidth);
            Err("NDI is not built for this target".into())
        }
    }

    /// While there is no connection, tells NDI the source's current address.
    /// By the name alone it first tries the address it knew, and when the
    /// source has started again since, the right one only 4 s later.
    #[cfg(has_ndi)]
    fn look_up(&mut self) {
        if self.connections() > 0 {
            self.finder = None;
            return;
        }
        if self.finder.is_none() {
            self.finder = crate::Finder::new().ok();
            self.address = None;
        }
        let found = self.finder.as_ref().and_then(|f| f.address(&self.name));
        if found.is_none() || found == self.address {
            return;
        }
        self.address = found;
        let mut source = ffi::NDIlib_source_t { p_ndi_name: self.name.as_ptr(), __bindgen_anon_1: Default::default() };
        source.__bindgen_anon_1.p_url_address = self.address.as_ref().map_or(std::ptr::null(), |a| a.as_ptr());
        unsafe { ffi::NDIlib_recv_connect(self.recv, &source) };
    }

    /// Waits up to `timeout_ms` for the next video or audio frame.
    pub fn capture(&mut self, timeout_ms: u32) -> Capture {
        #[cfg(has_ndi)]
        self.look_up();
        #[cfg(has_ndi)]
        unsafe {
            let mut video: ffi::NDIlib_video_frame_v2_t = Default::default();
            let mut audio: ffi::NDIlib_audio_frame_v3_t = Default::default();
            let frame_type = ffi::NDIlib_recv_capture_v3(
                self.recv,
                &mut video,
                &mut audio,
                std::ptr::null_mut(),
                timeout_ms,
            );
            if frame_type == ffi::NDIlib_frame_type_audio {
                // NDI delivers planar float; the SDK util converts to
                // interleaved float. Then free the source frame.
                let n = (audio.no_samples.max(0) * audio.no_channels.max(0)) as usize;
                let mut pcm = vec![0f32; n];
                let mut dst = ffi::NDIlib_audio_frame_interleaved_32f_t {
                    sample_rate: audio.sample_rate,
                    no_channels: audio.no_channels,
                    no_samples: audio.no_samples,
                    timecode: audio.timecode,
                    p_data: pcm.as_mut_ptr(),
                };
                ffi::NDIlib_util_audio_to_interleaved_32f_v3(&audio, &mut dst);
                let (sample_rate, channels) = (audio.sample_rate, audio.no_channels);
                let (pts_us, timecode) = (micros(audio.timestamp), audio.timecode);
                ffi::NDIlib_recv_free_audio_v3(self.recv, &audio);
                Capture::Audio {
                    pcm,
                    sample_rate,
                    channels,
                    pts_us,
                    timecode,
                }
            } else if frame_type == ffi::NDIlib_frame_type_video {
                let stride = video.__bindgen_anon_1.line_stride_in_bytes as usize;
                let height = video.yres as usize;
                let row = video.xres as usize * 2;
                let data = std::slice::from_raw_parts(video.p_data, stride * height).to_vec();
                let capture = Capture::Video {
                    data: packed(data, row, stride, height),
                    width: video.xres,
                    height: video.yres,
                    stride: stride.min(row),
                    pts_us: micros(video.timestamp),
                    timecode: video.timecode,
                    frame_rate: (video.frame_rate_N, video.frame_rate_D),
                };
                ffi::NDIlib_recv_free_video_v2(self.recv, &video);
                capture
            } else if frame_type == ffi::NDIlib_frame_type_error {
                Capture::Error
            } else {
                Capture::Nothing
            }
        }
        #[cfg(not(has_ndi))]
        {
            let _ = timeout_ms;
            Capture::Error
        }
    }
}

impl Receiver {
    /// Tells the source whether this receiver has it on program or preview,
    /// as a switcher does. The source reads it with
    /// [`Sender::poll_tally`](crate::Sender::poll_tally).
    pub fn set_tally(&self, tally: crate::Tally) -> bool {
        #[cfg(has_ndi)]
        unsafe {
            let t = ffi::NDIlib_tally_t {
                on_program: tally.program,
                on_preview: tally.preview,
            };
            ffi::NDIlib_recv_set_tally(self.recv, &t)
        }
        #[cfg(not(has_ndi))]
        {
            let _ = tally;
            false
        }
    }

    /// How many connections to the source are open: 0 until the SDK has found
    /// it, and again when it is gone, though a source that sends nothing keeps
    /// them. The SDK goes on looking for it either way. Always 0 without the
    /// SDK.
    pub fn connections(&self) -> i32 {
        #[cfg(has_ndi)]
        unsafe {
            ffi::NDIlib_recv_get_no_connections(self.recv)
        }
        #[cfg(not(has_ndi))]
        0
    }

    /// How many frames came and how many of them were dropped. All zero
    /// without the SDK.
    pub fn performance(&self) -> Performance {
        #[cfg(has_ndi)]
        unsafe {
            let mut total: ffi::NDIlib_recv_performance_t = Default::default();
            let mut dropped: ffi::NDIlib_recv_performance_t = Default::default();
            ffi::NDIlib_recv_get_performance(self.recv, &mut total, &mut dropped);
            let count = |frames: i64| frames.max(0) as u64;
            Performance {
                video_received: count(total.video_frames),
                video_dropped: count(dropped.video_frames),
                audio_received: count(total.audio_frames),
                audio_dropped: count(dropped.audio_frames),
            }
        }
        #[cfg(not(has_ndi))]
        Performance::default()
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        #[cfg(has_ndi)]
        unsafe {
            quietly(|| ffi::NDIlib_recv_destroy(self.recv))
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_is_dropped_from_every_row() {
        // Two rows of 4 bytes, each padded to 6; the last one cut short.
        let data = vec![1, 2, 3, 4, 0, 0, 5, 6, 7, 8];
        assert_eq!(packed(data, 4, 6, 2), [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(packed(vec![1, 2, 3, 4], 4, 4, 1), [1, 2, 3, 4]);
    }

    #[test]
    fn an_undefined_timestamp_does_not_overflow() {
        assert_eq!(micros(15_000), 1_500);
        assert_eq!(micros(i64::MAX), i64::MAX / 10);
    }
}
