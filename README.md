# meros-ndi

NDI for Android (arm64-v8a, armeabi-v7a, x86, x86_64), iOS, tvOS, macOS,
Windows and Linux through direct FFI against the NDI SDK:
SDK linking, configuration, discovery, receive and send.

```rust
meros_ndi::configure(&config_dir, "Stage-Left-iPad", "", None)?; // before any NDI call
let names = meros_ndi::discover_sources(2000);
let mut rx = meros_ndi::Receiver::connect(&names[0], meros_ndi::Bandwidth::Highest)?;
let mut tx = meros_ndi::Sender::new("My Output")?;
```

Discovery can also stay running: `Finder` keeps the SDK's list current
(`Finder::wait_for` waits for one source by name), and
`watch_sources` reports the full list on its own thread whenever a source
appears or goes away, until the returned handle is dropped:

```rust
let watch = meros_ndi::watch_sources(|names| println!("{names:?}"))?;
```

A sender takes each frame's timecode from the caller (`Timecode::from_smpte`,
`Timecode::from_micros`, or `Timecode::Synthesize` to let the SDK pick), padded
UYVY rows and audio of any channel count and rate, 16-bit
(`send_audio_frame`) or float (`send_float_audio_frame`). A receiver reads the
timecodes back, with the declared frame rate, and gets rows without padding:

```rust
tx.send_video_frame(&meros_ndi::VideoFrame {
    pixels: &uyvy, width: 1920, height: 1080, stride: 0,
    format: meros_ndi::PixelFormat::Uyvy, fps_n: 30000, fps_d: 1001,
    timecode: meros_ndi::Timecode::from_smpte(10, 0, 0, 0, 30000, 1001),
});
let tally = tx.poll_tally(0).tally; // program/preview set by receivers
```

`Receiver::set_tally` sets it from the receiving side, as a switcher does.

`Receiver::performance` counts the frames that came, and those lost because
`Receiver::capture` wasn't called often enough.

A receiver that connects to a source that has only just started can wait
seconds for its first picture: about 2 or 4 s, 4.5 s at most so far. Waits over
1 s came as often with the SDK's own example sender as with this crate's. With
a source that had been up for 2 s it took 0.6 s at most.

On Android the SDK's own discovery often doesn't start, sleeps through a new
finder or sender, or stops for good when two requests meet in it. The first
finder, sender or receiver therefore waits until discovery works, about 0.1 s,
and starts it again if it doesn't. For later ones this crate holds the SDK's
discovery thread for a moment, and as long as there is one it wakes that thread
twice a second. Both take a real-time signal that nothing else in the process
handles.

When the SDK is not linked for the target, `AVAILABLE` is `false` and calls
report NDI as unavailable rather than failing to build.

## SDKs

| Target | SDK | Environment variable (default) |
|---|---|---|
| Android | NDI 6 SDK (Android) | `NDI_SDK_ANDROID_DIR` (`C:/Program Files/NDI/NDI 6 SDK (Android)`); needs `ANDROID_NDK_HOME` |
| iOS (device) | NDI SDK for Apple | `NDI_SDK_APPLE_DIR` (`/Library/NDI SDK for Apple`) |
| Windows x64/x86 | NDI 6 SDK | `NDI_SDK_DIR` (`C:/Program Files/NDI/NDI 6 SDK`) |

On Windows a missing SDK builds without NDI and warns; set
`NDI_REQUIRE_SDK=1` in release builds to make it an error. The iOS simulator
has no NDI slice and always builds without NDI.

## Linking into a final artifact

Cargo applies `rustc-link-arg` only to the package whose build script
emits it, so the crate that produces the final library or executable must
forward this crate's linker arguments. Add to its build script:

```rust
if let Ok(args) = std::env::var("DEP_NDI_LINK_ARGS") {
    for arg in args.split(';').filter(|a| !a.is_empty()) {
        println!("cargo:rustc-link-arg={arg}");
    }
}
```

and depend on `meros-ndi` directly (`DEP_` variables reach direct dependents
only). This carries:

- **Windows:** `/DELAYLOAD` of the NDI DLL. Without it the DLL loads at
  process start, before `configure` has written its config, and the machine
  name and adapter settings are silently ignored.
- **iOS and tvOS:** clang's compiler-rt, which libndi needs and rustc does not
  link. (Xcode adds it itself.)

An iOS or tvOS app that links the static library lists no frameworks and no
libc++ for NDI: the library asks the linker for them itself
(`src/apple_link.rs`). A macOS app links and ships the SDK's `libndi.dylib`.

`DEP_NDI_HAS_NDI=1` tells a dependent's build script that the SDK is linked.

Windows applications also ship `Processing.NDI.Lib.x64.dll` beside the
executable.

## Tests

`cargo test`. The tests in `tests/loopback.rs` send, find and receive through
the real SDK on this machine: `.cargo/config.toml` points the SDK at a
configuration that keeps discovery on 127.0.0.1, without multicast. On Linux
that needs the Avahi daemon.

An NDI sender listens on every interface, whatever its configuration says, so
Windows' firewall asks about each new program file that has one, and cargo
gives every build of a test program a new name. On Windows those tests
therefore fail, before they open a port, unless `NETWORK_TESTS=1` is set. Set
it only where nobody is asked, as on CI, or together with a cargo runner
(`CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER`) that copies each test program
to one fixed path and runs it from there, so that the firewall asks once. The
folder of the SDK's DLL (`Bin\x64`) has to be on `PATH`.

CI installs the SDK on Linux, macOS and Windows and for the Android and iOS
builds (see `.github/workflows/ci.yml`). Another repository's CI can install it
the same way:

```yaml
- uses: meros-co/ndi-rs/.github/actions/ndi-sdk@main
  with:
    platform: linux # or apple, android
```

The action downloads the SDK from NDI's public site, which accepts the NDI
SDK license, caches the download, and sets `NDI_SDK_LINUX_DIR`,
`NDI_SDK_APPLE_DIR` or `NDI_SDK_ANDROID_DIR` and `NDI_REQUIRE_SDK=1`.

## License

MIT (see LICENSE). This crate contains no NDI SDK files: it generates
bindings from, and links against, an SDK you install yourself. NDI® is a
registered trademark of Vizrt NDI AB; use of the SDK is subject to its
licence, and every application must meet NDI's branding and licence terms
itself.
