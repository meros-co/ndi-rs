//! Source discovery: a long-lived [`Finder`] that keeps the SDK's view of the
//! network current, and [`watch_sources`], which reports the list on its own
//! thread whenever a source appears or goes away.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(has_ndi)]
use crate::{ffi, quietly};

#[cfg(all(has_ndi, any(target_os = "ios", target_os = "tvos")))]
#[used]
static LINKED: &u8 = &crate::apple_link::REQUESTS;

/// Keeps NDI discovery running for as long as it lives, so the list is
/// already current when asked for, rather than after a fresh wait.
pub struct Finder {
    #[cfg(has_ndi)]
    finder: ffi::NDIlib_find_instance_t,
    /// Dropped after the SDK's part is gone.
    #[cfg(all(has_ndi, target_os = "android"))]
    _discovery: std::sync::Arc<crate::discovery::Discovery>,
}

// The SDK's finder may be used from any one thread at a time.
unsafe impl Send for Finder {}

impl Finder {
    /// Starts discovery, local sources included. Fails when NDI is not
    /// available.
    pub fn new() -> Result<Self, String> {
        #[cfg(has_ndi)]
        unsafe {
            if !ffi::NDIlib_initialize() {
                return Err("NDIlib_initialize failed".into());
            }
            #[cfg(target_os = "android")]
            let discovery = crate::discovery::Discovery::keep();
            let create = ffi::NDIlib_find_create_t {
                show_local_sources: true,
                p_groups: std::ptr::null(),
                p_extra_ips: std::ptr::null(),
            };
            let finder = quietly(|| ffi::NDIlib_find_create_v2(&create));
            if finder.is_null() {
                return Err("NDIlib_find_create_v2 failed".into());
            }
            Ok(Self {
                finder,
                #[cfg(target_os = "android")]
                _discovery: discovery,
            })
        }
        #[cfg(not(has_ndi))]
        Err("NDI is not built for this target".into())
    }

    /// The sources seen so far, by name ("MACHINE (Source)"), sorted.
    pub fn sources(&self) -> Vec<String> {
        #[cfg(has_ndi)]
        unsafe {
            use std::ffi::CStr;
            let mut count: u32 = 0;
            let sources = ffi::NDIlib_find_get_current_sources(self.finder, &mut count);
            let mut names = Vec::with_capacity(count as usize);
            for i in 0..count as isize {
                let src = &*sources.offset(i);
                if !src.p_ndi_name.is_null() {
                    names.push(
                        CStr::from_ptr(src.p_ndi_name)
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
            names.sort();
            names
        }
        #[cfg(not(has_ndi))]
        Vec::new()
    }

    /// The current address of the source `name`.
    #[cfg(has_ndi)]
    pub(crate) fn address(&self, name: &std::ffi::CStr) -> Option<std::ffi::CString> {
        unsafe {
            let mut count: u32 = 0;
            let sources = ffi::NDIlib_find_get_current_sources(self.finder, &mut count);
            (0..count as isize).map(|i| &*sources.offset(i)).find_map(|source| {
                let address = source.__bindgen_anon_1.p_url_address;
                let is_it = !source.p_ndi_name.is_null()
                    && !address.is_null()
                    && std::ffi::CStr::from_ptr(source.p_ndi_name) == name;
                is_it.then(|| std::ffi::CStr::from_ptr(address).to_owned())
            })
        }
    }

    /// Waits up to `timeout_ms` for a source whose name `is_it` accepts, and
    /// returns its full name. One already on the list is returned at once.
    pub fn wait_for(&self, timeout_ms: u32, is_it: impl Fn(&str) -> bool) -> Option<String> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        loop {
            if let Some(name) = self.sources().into_iter().find(|s| is_it(s)) {
                return Some(name);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            // In short waits: a change just before one doesn't end it.
            self.wait_for_change((left.as_millis() as u32 + 1).min(WAIT_MS));
        }
    }

    /// Waits up to `timeout_ms` for the list to change; true when it did.
    pub fn wait_for_change(&self, timeout_ms: u32) -> bool {
        #[cfg(has_ndi)]
        unsafe {
            ffi::NDIlib_find_wait_for_sources(self.finder, timeout_ms)
        }
        #[cfg(not(has_ndi))]
        {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms.into()));
            false
        }
    }
}

impl Drop for Finder {
    fn drop(&mut self) {
        #[cfg(has_ndi)]
        unsafe {
            quietly(|| ffi::NDIlib_find_destroy(self.finder));
        }
    }
}

/// A running [`watch_sources`]; dropping it stops the watch.
pub struct SourceWatch {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SourceWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The longest single wait for a change: how often the watch thread checks
/// for a stop, and [`Finder::wait_for`] looks again.
const WAIT_MS: u32 = 250;

/// Calls `on_change` with the full, sorted list of sources whenever a source
/// appears or goes away, on its own thread, until the returned
/// [`SourceWatch`] is dropped. The first call comes once discovery has a
/// first answer, even an empty one. Fails when NDI is not available.
pub fn watch_sources(
    on_change: impl Fn(Vec<String>) + Send + 'static,
) -> Result<SourceWatch, String> {
    let finder = Finder::new()?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::Builder::new()
        .name("ndi-find".into())
        .spawn(move || {
            let mut last: Option<Vec<String>> = None;
            // A first answer after a short settle, then on every change.
            let mut settle = 4;
            while !flag.load(Ordering::Relaxed) {
                let changed = finder.wait_for_change(WAIT_MS);
                if settle > 0 {
                    settle -= 1;
                }
                if !changed && (last.is_some() || settle > 0) {
                    continue;
                }
                let now = finder.sources();
                if last.as_ref() != Some(&now) {
                    on_change(now.clone());
                    last = Some(now);
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(SourceWatch {
        stop,
        thread: Some(thread),
    })
}
