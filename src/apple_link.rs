//! What this library needs from Apple's systems, asked of the linker by the
//! library itself, so an app that links it as a static library names none of
//! it. Cargo's and `#[link]`'s requests don't survive into a `.a`; a linker
//! option in an object file does, and Xcode's linker follows those of every
//! object it loads. [`REQUESTS`] makes sure it loads this one: each module that
//! calls the system refers to it.
//!
//! iOS and tvOS only, where libndi is a static library too. On macOS the app
//! links and ships the SDK's libndi.dylib, which brings its own.

core::arch::global_asm!(
    r#".linker_option "-framework", "Accelerate""#,
    r#".linker_option "-framework", "AudioToolbox""#,
    r#".linker_option "-framework", "AVFoundation""#,
    r#".linker_option "-framework", "Foundation""#,
    r#".linker_option "-framework", "Network""#,
    r#".linker_option "-lc++""#,
);

/// Refer to this from a `#[used]` static in every module that calls the system.
pub(crate) static REQUESTS: u8 = 0;
