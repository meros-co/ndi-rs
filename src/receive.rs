//! Receiving one NDI source. `capture` blocks up to its timeout, so callers
//! normally run it on a dedicated thread.

#[cfg(has_ndi)]
use crate::find::Place;
#[cfg(has_ndi)]
use crate::{ffi, quietly};
#[cfg(has_ndi)]
use std::time::{Duration, Instant};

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

/// How long a source has to stay on the list after a lost connection for what
/// answers at its address to be taken for it: one that has just gone is still
/// on it for a moment, on Linux for longer than half a second. (One that went
/// and is listed anew is taken at once.)
#[cfg(has_ndi)]
const LISTED_FOR: Duration = Duration::from_secs(2);
/// The same while another source is listed at the same place.
#[cfg(has_ndi)]
const SHARED_FOR: Duration = Duration::from_secs(5);

/// A connection to one NDI source by name.
pub struct Receiver {
    #[cfg(has_ndi)]
    recv: ffi::NDIlib_recv_instance_t,
    #[cfg(has_ndi)]
    name: std::ffi::CString,
    /// Says which source is where.
    #[cfg(has_ndi)]
    finder: crate::Finder,
    /// The address NDI was told last.
    #[cfg(has_ndi)]
    address: Option<std::ffi::CString>,
    /// When the connection to it was lost, until what answers there is known
    /// to be the source.
    #[cfg(has_ndi)]
    lost: Option<Instant>,
    #[cfg(has_ndi)]
    connected: bool,
    /// Dropped after the SDK's part is gone.
    #[cfg(all(has_ndi, target_os = "android"))]
    _discovery: std::sync::Arc<crate::discovery::Discovery>,
}

// The SDK's receive instance may be used from any one thread at a time.
unsafe impl Send for Receiver {}

impl Receiver {
    /// Connects to `source_name` (as returned by
    /// [`discover_sources`](crate::discover_sources)). It is looked for and
    /// connected to by [`capture`](Self::capture), which then has its frames.
    pub fn connect(source_name: &str, bandwidth: Bandwidth) -> Result<Self, String> {
        #[cfg(has_ndi)]
        unsafe {
            use std::ffi::CString;
            if !ffi::NDIlib_initialize() {
                return Err("NDIlib_initialize failed".into());
            }
            #[cfg(target_os = "android")]
            let discovery = crate::discovery::Discovery::keep();
            let create = ffi::NDIlib_recv_create_v3_t {
                // `look_up` names it.
                source_to_connect_to: Default::default(),
                color_format: ffi::NDIlib_recv_color_format_fastest,
                bandwidth: match bandwidth {
                    Bandwidth::Highest => ffi::NDIlib_recv_bandwidth_highest,
                    Bandwidth::Lowest => ffi::NDIlib_recv_bandwidth_lowest,
                },
                allow_video_fields: false,
                p_ndi_recv_name: std::ptr::null(),
            };
            let finder = crate::Finder::new()?;
            let recv = quietly(|| ffi::NDIlib_recv_create_v3(&create));
            if recv.is_null() {
                return Err("NDIlib_recv_create_v3 failed".into());
            }
            Ok(Self {
                recv,
                name: CString::new(source_name).unwrap_or_default(),
                finder,
                address: None,
                lost: None,
                connected: false,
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

    /// Has NDI connect to where the source is now, and only there. By its name
    /// alone NDI first tries the address it knew: when the source has started
    /// again since, it takes 4 s to find the right one, and when another
    /// source has that address now, NDI takes it for this one.
    #[cfg(has_ndi)]
    fn look_up(&mut self) {
        let connected = self.open_connections() > 0;
        let (listed, place) = self.finder.whose(&self.name, self.address.as_deref());
        if self.connected && !connected {
            self.lost = Some(Instant::now());
        }
        self.connected = connected;
        let other = listed != self.address;
        if place == Place::Anothers || (other && (!connected || self.lost.is_some())) {
            self.go_to(listed);
        } else if connected && self.lost.is_some_and(|l| l.elapsed() >= if place == Place::Shared { SHARED_FOR } else { LISTED_FOR }) {
            self.lost = None;
        }
    }

    /// Connects to an address, or to none.
    #[cfg(has_ndi)]
    fn go_to(&mut self, address: Option<std::ffi::CString>) {
        self.address = address;
        (self.lost, self.connected) = (None, false);
        let mut source = ffi::NDIlib_source_t { p_ndi_name: self.name.as_ptr(), __bindgen_anon_1: Default::default() };
        match &self.address {
            Some(address) => {
                source.__bindgen_anon_1.p_url_address = address.as_ptr();
                unsafe { ffi::NDIlib_recv_connect(self.recv, &source) };
            }
            None => unsafe { ffi::NDIlib_recv_connect(self.recv, std::ptr::null()) },
        }
    }

    #[cfg(has_ndi)]
    fn open_connections(&self) -> i32 {
        unsafe { ffi::NDIlib_recv_get_no_connections(self.recv) }
    }

    /// Waits up to `timeout_ms` for the next video or audio frame.
    pub fn capture(&mut self, timeout_ms: u32) -> Capture {
        #[cfg(has_ndi)]
        {
            let end = Instant::now() + Duration::from_millis(timeout_ms.into());
            loop {
                self.look_up();
                let left = end.saturating_duration_since(Instant::now()).as_millis() as u32;
                // In short waits, as NDI doesn't say when a connection ends.
                let wait = left.min(10);
                match self.next(wait) {
                    Capture::Nothing if left > wait => {}
                    got => return got,
                }
            }
        }
        #[cfg(not(has_ndi))]
        {
            let _ = timeout_ms;
            Capture::Error
        }
    }

    #[cfg(has_ndi)]
    fn next(&mut self, timeout_ms: u32) -> Capture {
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
            if self.lost.is_some() {
                // Not known to be the source's.
                if frame_type == ffi::NDIlib_frame_type_audio {
                    ffi::NDIlib_recv_free_audio_v3(self.recv, &audio);
                } else if frame_type == ffi::NDIlib_frame_type_video {
                    ffi::NDIlib_recv_free_video_v2(self.recv, &video);
                }
                return Capture::Nothing;
            }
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

    /// How many connections to the source are open: 0 until it has been found,
    /// and again when it is gone, though a source that sends nothing keeps
    /// them. [`capture`](Self::capture) goes on looking for it either way.
    /// Always 0 without the SDK.
    pub fn connections(&self) -> i32 {
        #[cfg(has_ndi)]
        if self.lost.is_some() { 0 } else { self.open_connections() }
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
