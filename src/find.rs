//! Source discovery: a long-lived [`Finder`] that keeps the SDK's view of the
//! network current, and [`watch_sources`], which reports the list on its own
//! thread whenever a source appears or goes away.

#[cfg(any(has_ndi, test))]
use std::ffi::CStr;
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

#[cfg(has_ndi)]
use crate::{ffi, quietly};

#[cfg(all(has_ndi, any(target_os = "ios", target_os = "tvos")))]
#[used]
static LINKED: &u8 = &crate::apple_link::REQUESTS;

/// Each source's name ("MACHINE (Source)") and address ("192.168.1.5:5961").
type Listed = Vec<(CString, CString)>;

/// A finder of the SDK.
trait Look: Send {
    /// Waits for a change.
    fn wait(&mut self, timeout_ms: u32);
    fn list(&mut self) -> Listed;
}

#[cfg(has_ndi)]
struct Sdk {
    finder: ffi::NDIlib_find_instance_t,
    /// Dropped after the SDK's part is gone.
    #[cfg(target_os = "android")]
    _discovery: std::sync::Arc<crate::discovery::Discovery>,
}

// The SDK's finder may be used from any one thread at a time.
#[cfg(has_ndi)]
unsafe impl Send for Sdk {}

#[cfg(has_ndi)]
impl Look for Sdk {
    fn wait(&mut self, timeout_ms: u32) {
        unsafe { ffi::NDIlib_find_wait_for_sources(self.finder, timeout_ms) };
    }

    fn list(&mut self) -> Listed {
        let text = |p: *const std::os::raw::c_char| if p.is_null() { CString::default() } else { unsafe { CStr::from_ptr(p) }.to_owned() };
        unsafe {
            let mut count: u32 = 0;
            let sources = ffi::NDIlib_find_get_current_sources(self.finder, &mut count);
            (0..count as isize)
                .map(|i| &*sources.offset(i))
                .filter(|s| !s.p_ndi_name.is_null())
                .map(|s| (text(s.p_ndi_name), text(s.__bindgen_anon_1.p_url_address)))
                .collect()
        }
    }
}

#[cfg(has_ndi)]
impl Drop for Sdk {
    fn drop(&mut self) {
        unsafe { quietly(|| ffi::NDIlib_find_destroy(self.finder)) };
    }
}

fn start() -> Result<Box<dyn Look>, String> {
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
        Ok(Box::new(Sdk {
            finder,
            #[cfg(target_os = "android")]
            _discovery: discovery,
        }))
    }
    #[cfg(not(has_ndi))]
    Err("NDI is not built for this target".into())
}

/// How often the SDK's list is read at least.
const READ_MS: u32 = 100;

/// The SDK's finder can lock itself up: two of its own threads each wait for
/// what the other holds (SDK 6, rarely, with many sources coming and going),
/// and whoever asks it then waits forever. So only a thread of ours asks it,
/// and another takes its place when it doesn't come back for this long.
const STUCK_AFTER: Duration = Duration::from_secs(3);

/// How long a finder in another's place may take until it knows the sources.
const SETTLES_IN: Duration = Duration::from_secs(2);

struct State {
    listed: Listed,
    /// Counts the changes of `listed`.
    version: u64,
    /// The thread that asks the SDK, and when it last had an answer.
    asker: u64,
    answered: Instant,
}

/// The list of sources, for all that need it in this process.
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    start: fn() -> Result<Box<dyn Look>, String>,
}

impl Shared {
    fn new(start: fn() -> Result<Box<dyn Look>, String>) -> Result<Arc<Self>, String> {
        let look = start()?;
        let state = State { listed: Vec::new(), version: 0, asker: 0, answered: Instant::now() };
        let shared = Arc::new(Self { state: Mutex::new(state), changed: Condvar::new(), start });
        shared.ask(look, 0);
        Ok(shared)
    }

    /// Asks `look` on a thread of its own, until nobody needs it or another
    /// thread has its place.
    fn ask(self: &Arc<Self>, mut look: Box<dyn Look>, asker: u64) {
        let shared = Arc::downgrade(self);
        let began = Instant::now();
        let run = move || {
            loop {
                let mut listed = look.list();
                listed.sort();
                let Some(shared) = shared.upgrade() else { return };
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.asker != asker {
                    return;
                }
                state.answered = Instant::now();
                let settles = asker > 0 && listed.len() < state.listed.len() && began.elapsed() < SETTLES_IN;
                if state.version == 0 && !listed.is_empty() || state.listed != listed && !settles {
                    state.listed = listed;
                    state.version += 1;
                    shared.changed.notify_all();
                }
                drop(state);
                drop(shared);
                look.wait(READ_MS);
            }
        };
        if let Err(e) = std::thread::Builder::new().name("ndi-find".into()).spawn(run) {
            log::error!("NDI: no thread for discovery: {e}");
        }
    }

    fn state(self: &Arc<Self>) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.answered.elapsed() > STUCK_AFTER {
            log::warn!("NDI: discovery hangs and is started anew");
            state.asker += 1;
            state.answered = Instant::now();
            let asker = state.asker;
            drop(state);
            match (self.start)() {
                Ok(look) => self.ask(look, asker),
                Err(e) => log::error!("NDI: discovery can't be started anew: {e}"),
            }
            state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        }
        state
    }
}

#[cfg(any(has_ndi, test))]
/// The port of an address ("192.168.1.5:5961").
fn port(address: &CStr) -> Option<&[u8]> {
    address.to_bytes().rsplit(|b| *b == b':').next()
}

#[cfg(any(has_ndi, test))]
/// Whether two sources, by name ("MACHINE (Source)") and address, are at the
/// same port of a machine, which can be listed by any of its addresses.
fn same_place(a: (&CStr, &CStr), b: (&CStr, &CStr)) -> bool {
    let machine = |name: &CStr| name.to_bytes().split(|b| *b == b'(').next().map(<[u8]>::to_ascii_lowercase);
    a.1 == b.1 || (port(a.1) == port(b.1) && machine(a.0) == machine(b.0))
}

#[cfg(any(has_ndi, test))]
/// Who is at the place of a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// Nobody else that is listed.
    Its,
    /// Another source is listed there, too: one of the two has just left.
    Shared,
    /// Another source instead.
    Anothers,
}

#[cfg(any(has_ndi, test))]
/// The address listed under `name`, and who is at the place at `address`.
fn whose(listed: &Listed, name: &CStr, address: Option<&CStr>) -> (Option<CString>, Place) {
    let known = || listed.iter().map(|(n, a)| (n.as_c_str(), a.as_c_str())).filter(|s| !s.1.is_empty());
    let own = known().find(|s| s.0 == name).map(|s| s.1);
    let another = address.is_some_and(|address| known().any(|s| s.0 != name && same_place((name, address), s)));
    let gone = address.is_some_and(|address| own.is_none_or(|own| port(own) != port(address)));
    let place = match (another, gone) {
        (false, _) => Place::Its,
        (true, false) => Place::Shared,
        (true, true) => Place::Anothers,
    };
    (own.map(CStr::to_owned), place)
}

/// Keeps NDI discovery running for as long as it lives, so the list is
/// already current when asked for, rather than after a fresh wait. All
/// finders of a process share one of the SDK's, and never wait for it.
pub struct Finder {
    shared: Arc<Shared>,
    /// The last change seen.
    seen: AtomicU64,
}

impl Finder {
    /// Starts discovery, local sources included. Fails when NDI is not
    /// available.
    pub fn new() -> Result<Self, String> {
        static SHARED: Mutex<Weak<Shared>> = Mutex::new(Weak::new());
        let mut kept = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let shared = match kept.upgrade() {
            Some(shared) => shared,
            None => Shared::new(start)?,
        };
        *kept = Arc::downgrade(&shared);
        Ok(Self { shared, seen: AtomicU64::new(0) })
    }

    /// The sources seen so far, by name ("MACHINE (Source)"), sorted.
    pub fn sources(&self) -> Vec<String> {
        self.shared.state().listed.iter().map(|s| s.0.to_string_lossy().into_owned()).collect()
    }

    /// The address now listed under `name`, and who is at the place at
    /// `address`.
    #[cfg(has_ndi)]
    pub(crate) fn whose(&self, name: &CStr, address: Option<&CStr>) -> (Option<CString>, Place) {
        whose(&self.shared.state().listed, name, address)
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
            self.wait_for_change((left.as_millis() as u32 + 1).min(WAIT_MS));
        }
    }

    /// Waits up to `timeout_ms` for the list to change since the last call;
    /// true when it did.
    pub fn wait_for_change(&self, timeout_ms: u32) -> bool {
        let seen = self.seen.load(Ordering::Relaxed);
        let state = self.shared.state();
        let timeout = Duration::from_millis(timeout_ms.into());
        let (state, _) = self
            .shared
            .changed
            .wait_timeout_while(state, timeout, |s| s.version == seen)
            .unwrap_or_else(|e| e.into_inner());
        self.seen.store(state.version, Ordering::Relaxed);
        state.version != seen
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_a_port_of_a_machine() {
        let here = (c"STUDIO (Camera)", c"192.168.1.5:5961");
        assert!(same_place(here, (c"STUDIO (Slides)", c"192.168.1.5:5961")));
        assert!(same_place(here, (c"studio (Slides)", c"10.0.0.5:5961")));
        assert!(!same_place(here, (c"STUDIO (Slides)", c"192.168.1.5:5962")));
        assert!(!same_place(here, (c"OFFICE (Slides)", c"192.168.1.6:5961")));
    }

    fn listed(of: &[(&CStr, &CStr)]) -> Listed {
        of.iter().map(|s| (s.0.to_owned(), s.1.to_owned())).collect()
    }

    #[test]
    fn another_source_in_the_place_of_one_is_seen() {
        let (camera, at) = (c"STUDIO (Camera)", c"192.168.1.5:5961");
        let slides = (c"STUDIO (Slides)", c"10.0.0.5:5961");
        assert_eq!(whose(&listed(&[(camera, at)]), camera, None), (Some(at.to_owned()), Place::Its));
        assert_eq!(whose(&listed(&[(camera, at)]), camera, Some(at)), (Some(at.to_owned()), Place::Its));
        // Gone, and with another in its place.
        assert_eq!(whose(&listed(&[]), camera, Some(at)), (None, Place::Its));
        assert_eq!(whose(&listed(&[slides]), camera, Some(at)), (None, Place::Anothers));
        // Back elsewhere.
        let back = c"192.168.1.5:5962";
        assert_eq!(whose(&listed(&[slides, (camera, back)]), camera, Some(at)), (Some(back.to_owned()), Place::Anothers));
        // One of them has just left the place, and is still listed.
        assert_eq!(whose(&listed(&[slides, (camera, at)]), camera, Some(at)), (Some(at.to_owned()), Place::Shared));
    }

    /// The first one never answers again after its first list.
    struct Hangs(bool, u32);

    impl Look for Hangs {
        fn wait(&mut self, _: u32) {
            std::thread::sleep(Duration::from_millis(5));
        }
        fn list(&mut self) -> Listed {
            self.1 += 1;
            if self.0 && self.1 > 1 {
                std::thread::park_timeout(Duration::from_secs(60));
            }
            // A new one knows nothing at first.
            match (self.0, self.1) {
                (true, _) => listed(&[(c"A (1)", c"1:1"), (c"A (2)", c"1:2")]),
                (false, ..20) => Vec::new(),
                _ => listed(&[(c"A (2)", c"1:2")]),
            }
        }
    }

    #[test]
    fn a_finder_that_hangs_is_replaced_and_keeps_nobody_waiting() {
        static FIRST: AtomicBool = AtomicBool::new(true);
        let shared = Shared::new(|| Ok(Box::new(Hangs(FIRST.swap(false, Ordering::Relaxed), 0)))).unwrap();
        let finder = Finder { shared, seen: AtomicU64::new(0) };
        assert!(finder.wait_for_change(5_000) && finder.sources() == ["A (1)", "A (2)"]);
        let hangs = Instant::now();
        while finder.sources() != ["A (2)"] {
            assert!(!finder.sources().is_empty(), "the list is kept until the new one knows more");
            assert!(hangs.elapsed() < STUCK_AFTER + SETTLES_IN * 2, "never replaced");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(hangs.elapsed() > STUCK_AFTER - Duration::from_millis(100));
    }
}
