//! Senders, finders and receivers on this machine, through the real SDK. The
//! SDK reads its configuration as it loads, so `.cargo/config.toml` names the
//! one that keeps discovery on 127.0.0.1, without multicast
//! (`tests/ndi/ndi-config.v1.json`).
//!
//! Its own test program, because `configure`'s tests change the variable that
//! names the configuration.
#![cfg(has_ndi)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meros_ndi::*;

/// Fails a test on Windows before it opens a port, unless `NETWORK_TESTS=1`
/// says that its program may. An NDI sender listens on every interface, so
/// Windows' firewall asks about each new program file, and cargo names every
/// build anew.
fn allowed() {
    assert!(
        !cfg!(windows) || std::env::var("NETWORK_TESTS").is_ok_and(|v| v == "1"),
        "not run: this test listens on the network, and Windows' firewall would ask about this file. Run the \
         tests through a cargo runner that copies each program to one fixed path and sets NETWORK_TESTS=1 \
         (see \"Tests\" in README.md)"
    );
}

/// Within one 16-bit step at a full scale of `peak`: NDI carries sound that
/// finely, scaled to its loudest sample.
fn assert_near(got: &[f32], want: &[f32], peak: f32) {
    assert_eq!(got.len(), want.len());
    for (g, w) in got.iter().zip(want) {
        assert!((g - w).abs() <= peak / 32768.0, "{got:?}, not {want:?}");
    }
}

/// A sender comes up and starts with no receivers.
#[test]
fn a_sender_starts_with_no_receivers() {
    allowed();
    let sender = Sender::new("meros-ndi unit test").unwrap();
    assert_eq!(sender.connections(), 0);
}

fn until(deadline: Duration, ok: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < deadline {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    ok()
}

/// Waiting for a source returns its full name as soon as it's there, and
/// gives up on time for one that never comes.
#[test]
fn a_named_source_is_waited_for() {
    allowed();
    let finder = Finder::new().expect("finder");
    let start = Instant::now();
    assert_eq!(finder.wait_for(300, |s| s.contains("no such source")), None);
    assert!((300..2_000).contains(&start.elapsed().as_millis()));
    let name = format!("finder-wait-{}", std::process::id());
    let _sender = Sender::new(&name).expect("sender");
    let full = finder.wait_for(10_000, |s| s.ends_with(&format!("({name})")));
    assert!(full.is_some());
    // Now listed: no wait at all.
    assert_eq!(finder.wait_for(0, |s| s.contains(&name)), full);
}

/// A local sender appears in the watch, and its removal is reported.
#[test]
fn the_watch_reports_a_sender_coming_and_going() {
    allowed();
    let lists: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let seen = lists.clone();
    let _watch = watch_sources(move |l| seen.lock().unwrap().push(l)).expect("watch");
    let name = format!("finder-test-{}", std::process::id());
    let has = |lists: &[Vec<String>]| {
        lists
            .last()
            .is_some_and(|l| l.iter().any(|s| s.contains(&name)))
    };
    let sender = Sender::new(&name).expect("sender");
    assert!(
        until(Duration::from_secs(10), || has(&lists.lock().unwrap())),
        "the sender never appeared: {:?}",
        lists.lock().unwrap().last()
    );
    drop(sender);
    assert!(
        until(Duration::from_secs(15), || !has(&lists.lock().unwrap())),
        "the sender's removal was never reported"
    );
    // Every report is a change.
    let all = lists.lock().unwrap();
    assert!(all.windows(2).all(|w| w[0] != w[1]), "{all:?}");
}

fn connect_to(sender_name: &str) -> Option<Receiver> {
    let full = Finder::new()
        .ok()?
        .wait_for(15_000, |s| s.ends_with(&format!("({sender_name})")))?;
    Receiver::connect(&full, Bandwidth::Highest).ok()
}

fn uyvy_grey(width: u32, height: u32) -> Vec<u8> {
    [0x80u8, 0x80].repeat((width * height) as usize)
}

/// The caller's timecode reaches the receiver unchanged, padded rows
/// included, instead of a clock the SDK picks.
#[test]
fn a_caller_timecode_reaches_the_receiver() {
    allowed();
    let name = format!("meros-ndi tc {}", std::process::id());
    let mut sender = Sender::new(&name).unwrap();
    let mut recv = connect_to(&name).expect("sender not discovered");
    let (w, h) = (1920u32, 1080u32);
    // 16 bytes of padding per row: the receiver must still see the frame.
    let stride = w * 2 + 16;
    let mut pixels = vec![0u8; (stride * h) as usize];
    for row in pixels.chunks_mut(stride as usize) {
        row[..(w * 2) as usize].copy_from_slice(&uyvy_grey(w, 1));
    }
    let tc = Timecode::from_smpte(10, 0, 0, 5, 30, 1);
    let Timecode::Ticks(want) = tc else {
        unreachable!()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        sender.send_video_frame(&VideoFrame {
            pixels: &pixels,
            width: w,
            height: h,
            stride,
            format: PixelFormat::Uyvy,
            fps_n: 30,
            fps_d: 1,
            timecode: tc,
        });
        if let Capture::Video {
            width, timecode, ..
        } = recv.capture(100)
        {
            assert_eq!(width, w as i32);
            assert_eq!(timecode, want);
            return;
        }
    }
    panic!("no video frame arrived");
}

/// Float audio arrives with its own timecode, and video with the declared
/// frame rate and without the padding it was sent with.
#[test]
fn audio_timecode_and_the_declared_frame_rate_reach_the_receiver() {
    allowed();
    let name = format!("meros-ndi av {}", std::process::id());
    let mut sender = Sender::new(&name).unwrap();
    let mut recv = connect_to(&name).expect("sender not discovered");
    let (w, h, stride) = (1920u32, 1080u32, 3856u32);
    // 0x80 pixels, 0xFF padding.
    let mut pixels = vec![0xFFu8; (stride * h) as usize];
    for row in pixels.chunks_mut(stride as usize) {
        row[..(w * 2) as usize].fill(0x80);
    }
    let tone = [0.25f32, -0.5, 0.0, 0.125].repeat(480);
    let timecode = Timecode::Ticks(36_000_000_123);
    let (mut video, mut audio) = (false, false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(video && audio) && Instant::now() < deadline {
        sender.send_video_frame(&VideoFrame {
            pixels: &pixels,
            width: w,
            height: h,
            stride,
            format: PixelFormat::Uyvy,
            fps_n: 24_000,
            fps_d: 1001,
            timecode,
        });
        sender.send_float_audio_frame(&FloatAudioFrame {
            pcm: &tone,
            channels: 4,
            sample_rate: 44_100,
            timecode,
        });
        for _ in 0..3 {
            match recv.capture(50) {
                Capture::Video { data, stride, frame_rate, .. } => {
                    assert_eq!(frame_rate, (24_000, 1001));
                    assert_eq!((stride, data.len()), (3840, 3840 * 1080));
                    // (NDI is lossy: grey, not the padding's white.)
                    assert!(data.iter().all(|b| b.abs_diff(0x80) < 8));
                    video = true;
                }
                Capture::Audio { pcm, sample_rate, channels, timecode, .. }
                    if !pcm.is_empty() =>
                {
                    assert_eq!((sample_rate, channels), (44_100, 4));
                    assert_eq!(timecode, 36_000_000_123);
                    assert_near(&pcm[..4], &[0.25, -0.5, 0.0, 0.125], 1.0);
                    audio = true;
                }
                _ => {}
            }
        }
    }
    assert!(video && audio, "video {video}, audio {audio}");
}

/// Tally a receiver sets reaches the sender, for program and preview.
#[test]
fn receiver_tally_reaches_the_sender() {
    allowed();
    let name = format!("meros-ndi tally {}", std::process::id());
    let mut sender = Sender::new(&name).unwrap();
    let mut recv = connect_to(&name).expect("sender not discovered");
    // Frames make the connection real before tally travels over it.
    let pixels = uyvy_grey(32, 18);
    let wait_for = |sender: &mut Sender, recv: &mut Receiver, want: Tally| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            sender.send_video(&pixels, 32, 18, false, 30, 1, 0);
            let _ = recv.capture(10);
            recv.set_tally(want);
            if sender.poll_tally(50).tally == want {
                return;
            }
        }
        panic!("sender never saw {want:?}");
    };
    let on_air = Tally {
        program: true,
        preview: false,
    };
    wait_for(&mut sender, &mut recv, on_air);
    let previewed = Tally {
        program: false,
        preview: true,
    };
    wait_for(&mut sender, &mut recv, previewed);
    wait_for(&mut sender, &mut recv, Tally::default());
}

/// A source that starts again has another address. A receiver of it has the
/// picture again at once, a new one as well as one that was connected before;
/// NDI alone takes 4 s.
#[test]
fn a_source_that_starts_again_is_found_at_once() {
    allowed();
    let (w, h) = (1920, 1080);
    let picture = uyvy_grey(w, h);
    let name = format!("again-{}", std::process::id());
    let mut full: Option<String> = None;
    let mut kept: Option<Receiver> = None;
    for round in 0..4 {
        let mut sender = Sender::new(&name).unwrap();
        let full = full.get_or_insert_with(|| {
            let is_it = |s: &str| s.ends_with(&format!("({name})"));
            Finder::new().unwrap().wait_for(15_000, is_it).expect("sender not discovered")
        });
        let started = Instant::now();
        let mut fresh = Receiver::connect(full, Bandwidth::Highest).unwrap();
        let mut waiting: Vec<&mut Receiver> = kept.iter_mut().chain([&mut fresh]).collect();
        while !waiting.is_empty() {
            assert!(started.elapsed() < Duration::from_secs(2), "round {round}: no picture for {}", waiting.len());
            sender.send_video(&picture, w, h, false, 30, 1, 0);
            waiting.retain_mut(|r| !matches!(r.capture(5), Capture::Video { .. }));
        }
        eprintln!("round {round}: {:?}", started.elapsed());
        drop(sender);
        kept = Some(fresh);
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Another source that starts when one ends gets its address. Once discovery
/// knows that the first one is gone, neither who had it nor who asks for it by
/// name sees the other's pictures; and it is there again when it is back.
#[test]
fn a_source_that_takes_the_address_of_another_is_not_taken_for_it() {
    allowed();
    let (w, h) = (1920, 1080);
    let (first, second) = (uyvy_grey(w, h), [0x80u8, 0xEB].repeat((w * h) as usize));
    let names = ["first", "second"].map(|n| format!("{n}-{}", std::process::id()));
    let mut sender = Sender::new(&names[0]).unwrap();
    let is_it = |s: &str| s.ends_with(&format!("({})", names[0]));
    let full = Finder::new().unwrap().wait_for(15_000, is_it).expect("sender not discovered");
    // When each picture came, and whether it is the second source's.
    let receive = |over: Arc<std::sync::atomic::AtomicBool>| {
        let mut recv = Receiver::connect(&full, Bandwidth::Highest).unwrap();
        let got: Arc<Mutex<Vec<(Instant, bool)>>> = Arc::default();
        let all = got.clone();
        let thread = std::thread::spawn(move || {
            while !over.load(std::sync::atomic::Ordering::Relaxed) {
                if let Capture::Video { data, .. } = recv.capture(100) {
                    all.lock().unwrap().push((Instant::now(), data[1] > 0xB0));
                }
            }
        });
        (got, thread)
    };
    let over: Arc<std::sync::atomic::AtomicBool> = Arc::default();
    let (had, had_thread) = receive(over.clone());
    for round in 0..3 {
        let back = Instant::now();
        while had.lock().unwrap().last().is_none_or(|p| p.0 < back) {
            assert!(back.elapsed() < Duration::from_secs(5), "round {round}: no picture");
            sender.send_video(&first, w, h, false, 30, 1, 0);
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(sender);
        let gone = Instant::now();
        let mut other = Sender::new(&names[1]).unwrap();
        let asked_over: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let (asked, asked_thread) = receive(asked_over.clone());
        while gone.elapsed() < Duration::from_secs(4) {
            other.send_video(&second, w, h, false, 30, 1, 0);
            std::thread::sleep(Duration::from_millis(10));
        }
        asked_over.store(true, std::sync::atomic::Ordering::Relaxed);
        asked_thread.join().unwrap();
        let wrong = |got: &Mutex<Vec<(Instant, bool)>>| -> Vec<Duration> {
            let got = got.lock().unwrap();
            got.iter().filter(|p| p.1).map(|p| p.0 - gone).filter(|t| *t > Duration::from_millis(500)).collect()
        };
        let (had, asked) = (wrong(&had), wrong(&asked));
        assert!(had.is_empty(), "round {round}: who had the first source got {} pictures of the second: {had:?}", had.len());
        assert!(asked.is_empty(), "round {round}: who asked for the first source got {} pictures of the second: {asked:?}", asked.len());
        sender = Sender::new(&names[0]).unwrap();
    }
    over.store(true, std::sync::atomic::Ordering::Relaxed);
    had_thread.join().unwrap();
}

/// A receiver has no connection to a source that isn't there, has one to a
/// source that has sent nothing yet, and loses it when the source goes.
#[test]
fn a_receiver_says_whether_it_has_found_its_source() {
    allowed();
    let connected = |recv: &Mutex<Receiver>| {
        let mut recv = recv.lock().unwrap();
        while !matches!(recv.capture(0), Capture::Nothing | Capture::Error) {}
        recv.connections() > 0
    };
    let nowhere = Mutex::new(Receiver::connect("NOWHERE (Nothing)", Bandwidth::Highest).unwrap());
    let name = format!("meros-ndi found {}", std::process::id());
    let sender = Sender::new(&name).unwrap();
    let recv = Mutex::new(connect_to(&name).expect("sender not discovered"));
    assert!(until(Duration::from_secs(10), || connected(&recv)), "never found");
    assert!(!connected(&nowhere), "found a source that isn't there");
    drop(sender);
    assert!(until(Duration::from_secs(10), || !connected(&recv)), "still connected to a source that is gone");
}

/// Sound above full scale arrives as it was sent: 2.0 is 6 dB over.
#[test]
fn sound_above_full_scale_is_not_clamped() {
    allowed();
    let name = format!("meros-ndi over {}", std::process::id());
    let mut sender = Sender::new(&name).unwrap();
    let mut recv = connect_to(&name).expect("sender not discovered");
    let tone = [2.0f32, -1.5].repeat(480);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        sender.send_float_audio_frame(&FloatAudioFrame {
            pcm: &tone,
            channels: 2,
            sample_rate: 48_000,
            timecode: Timecode::Synthesize,
        });
        if let Capture::Audio { pcm, .. } = recv.capture(50)
            && !pcm.is_empty()
        {
            assert_near(&pcm[..4], &[2.0, -1.5, 2.0, -1.5], 2.0);
            return;
        }
    }
    panic!("no sound arrived");
}
