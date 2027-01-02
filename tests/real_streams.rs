//! A sender and a receiver in programs of their own, as in use, with
//! detailed, moving, numbered pictures at the sizes and rates of real
//! productions: every picture arrives, in order, with its timecode, and the
//! sound beside it whole. (`.cargo/config.toml` keeps discovery on
//! 127.0.0.1, see `loopback.rs`.)
#![cfg(has_ndi)]

use std::process::{Child, Command};
use std::time::{Duration, Instant};

use meros_ndi::*;
use test_picture::{Clip, Format};

const JOB: &str = "NDI_TEST_SENDER";
const SECS: u64 = 10;
/// What the SDK may lose of the first pictures after joining (s).
const JOINING: u64 = 1;

/// One at a time in one process, as they run in real time.
static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// See `loopback.rs`.
fn allowed() {
    assert!(
        !cfg!(windows) || std::env::var("NETWORK_TESTS").is_ok_and(|v| v == "1"),
        "not run: this test listens on the network, and Windows' firewall would ask about this file. Run the \
         tests through a cargo runner that copies each program to one fixed path and sets NETWORK_TESTS=1 \
         (see \"Tests\" in README.md)"
    );
}

/// How far the test's sound counts, up to nearly full scale.
const COUNT: u64 = 8_000;
/// How far a received sample may be from the one sent, in steps of 16 bits.
/// NDI carries sound as 16 bits, scaled to the loudest sample of each block
/// of 20 ms, and what lies between two steps is lost: up to one step on
/// Windows and one and a half on Linux (measured with 6.3.2 at seven levels,
/// both signs). On macOS it isn't measured yet.
const SOUND_ERROR: f32 = 1.5;

/// Sample `k` of the test's sound: the count, in fours of 16 bits, so that it
/// can be read whatever the transport loses; every other one is negative.
fn sample(k: u64) -> f32 {
    let count = (k % COUNT) as f32 / 8_192.0;
    if k % 2 == 0 { count } else { -count }
}

/// The sound of 20 ms, as stereo.
fn sound(n: u64) -> Vec<f32> {
    (n * 960..(n + 1) * 960).flat_map(|k| [sample(k); 2]).collect()
}

/// The sender's program.
#[test]
fn sender_program() {
    let Ok(job) = std::env::var(JOB) else { return };
    let job: Vec<&str> = job.split(' ').collect();
    let [w, h, num, den] = [0, 1, 2, 3].map(|i| job[i].parse::<u64>().unwrap());
    let mut tx = Sender::new(job[4]).unwrap();
    let clip = Clip::new(w as usize, h as usize, Format::Uyvy);
    let deadline = Instant::now() + Duration::from_secs(30);
    while tx.connections() == 0 {
        assert!(Instant::now() < deadline, "the receiver never came");
        std::thread::sleep(Duration::from_millis(10));
    }
    // One sent while the connection is being made arrives twice: as the latest
    // picture there is, and as the next.
    std::thread::sleep(Duration::from_millis(300));
    let (mut px, start, mut blocks) = (Vec::new(), Instant::now(), 0);
    for n in 0..SECS * num / den {
        clip.draw(n, false, &mut px);
        let at = Duration::from_nanos(n * den * 1_000_000_000 / num);
        std::thread::sleep((start + at).saturating_duration_since(Instant::now()));
        while Duration::from_millis(blocks * 20) <= at {
            let timecode = Timecode::Ticks(blocks as i64 * 200_000);
            tx.send_float_audio_frame(&FloatAudioFrame { pcm: &sound(blocks), channels: 2, sample_rate: 48_000, timecode });
            blocks += 1;
        }
        tx.send_video_frame(&VideoFrame {
            pixels: &px,
            width: w as u32,
            height: h as u32,
            stride: w as u32 * 2,
            format: PixelFormat::Uyvy,
            fps_n: num as _,
            fps_d: den as _,
            timecode: Timecode::Ticks(at.as_nanos() as i64 / 100),
        });
    }
    std::thread::sleep(Duration::from_millis(1000));
}

struct Program(Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn case((w, h): (u32, u32), rate: (u64, u64)) -> Vec<String> {
    allowed();
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let name = format!("real-{}-{h}-{}", std::process::id(), rate.0);
    let mut program = Program(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sender_program"])
            .env(JOB, format!("{w} {h} {} {} {name}", rate.0, rate.1))
            .spawn()
            .unwrap(),
    );
    let full = Finder::new().unwrap().wait_for(20_000, |s| s.ends_with(&format!("({name})"))).expect("never found");
    let mut rx = Receiver::connect(&full, Bandwidth::Highest).unwrap();
    let (mut got, mut samples, mut quiet) = (Vec::new(), Vec::new(), Instant::now());
    let mut wrong = Vec::new();
    while program.0.try_wait().unwrap().is_none() || quiet.elapsed() < Duration::from_millis(300) {
        match rx.capture(50) {
            Capture::Video { data, timecode, .. } => {
                quiet = Instant::now();
                let n = test_picture::number(&data, w as usize, h as usize, Format::Uyvy);
                let due = n.map(|n| (u64::from(n) * rate.1 * 1_000_000_000 / rate.0) as i64 / 100);
                if due != Some(timecode) {
                    wrong.push(format!("picture {n:?} has the timecode {timecode}"));
                }
                got.push(n.unwrap_or(0));
            }
            Capture::Audio { pcm, .. } => samples.extend(pcm.iter().step_by(2).copied()),
            _ => {}
        }
        assert!(got.len() < 10_000);
    }
    let count = SECS * rate.0 / rate.1;
    let from = (JOINING * rate.0 / rate.1) as u16;
    let missing: Vec<u16> = (from..count as u16).filter(|n| !got.contains(n)).collect();
    eprintln!("{w}x{h} at {rate:?}: {} pictures of {count}, missing {missing:?} from {from} on, {} samples", got.len(), samples.len());
    if !missing.is_empty() {
        wrong.push(format!("missing {missing:?}"));
    }
    if !got.is_sorted_by(|a, b| a < b) {
        let back: Vec<_> = got.windows(2).enumerate().filter(|(_, w)| w[1] <= w[0]).map(|(i, w)| (i, w[0], w[1])).collect();
        wrong.push(format!("pictures out of order or twice (the how manieth, before, then): {back:?}"));
    }
    let counts: Vec<u64> = samples.iter().map(|s: &f32| (s.abs() * 8_192.0).round() as u64).collect();
    let breaks = counts.windows(2).filter(|w| w[1] != (w[0] + 1) % COUNT).count();
    if breaks > 0 || (samples.len() as u64) < (SECS - JOINING) * 48_000 {
        wrong.push(format!("{} samples of sound, broken in {breaks} places", samples.len()));
    }
    let error = samples.iter().zip(&counts).map(|(s, k)| (s - sample(*k)).abs() * 32_768.0).fold(0.0, f32::max);
    eprintln!("the sound is at most {error:.2} steps of 16 bits from what was sent");
    if error > SOUND_ERROR {
        wrong.push(format!("the sound is up to {error:.2} steps of 16 bits from what was sent"));
    }
    wrong.into_iter().map(|w| format!("{h}p at {rate:?}: {w}")).collect()
}

/// Says all that is wrong.
fn check(size: (u32, u32), rate: (u64, u64)) {
    let wrong = case(size, rate);
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// A test for each case, so that a runner can run them side by side.
macro_rules! cases {
    ($($name:ident: $run:expr;)*) => {$(
        #[test]
        fn $name() {
            $run;
        }
    )*};
}

cases! {
    every_picture_arrives_at_1080p60: check((1920, 1080), (60, 1));
    every_picture_arrives_at_1080p30: check((1920, 1080), (30, 1));
    every_picture_arrives_at_1080p25: check((1920, 1080), (25, 1));
    every_picture_arrives_at_1080p50: check((1920, 1080), (50, 1));
    every_picture_arrives_at_1080p29_97: check((1920, 1080), (30_000, 1001));
    every_picture_arrives_at_1080p59_94: check((1920, 1080), (60_000, 1001));
    every_picture_arrives_at_2160p30: check((3840, 2160), (30, 1));
    every_picture_arrives_at_2160p60: check((3840, 2160), (60, 1));
}
