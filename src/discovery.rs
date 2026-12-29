//! Keeps the SDK's discovery working on Android.
//!
//! The SDK for Android brings its own mDNS responder. It starts on a thread
//! of its own with the first finder, sender or receiver, and ends with the
//! last (SDK 6.3). Three things go wrong in it:
//!
//! - That thread isn't woken for a new finder or sender. It can sleep on
//!   until some mDNS packet arrives, on a quiet network for minutes.
//! - Nothing keeps a request from another thread apart from its work, or
//!   from another request. When they meet, as they often do at the start, it
//!   takes itself for busy from then on. It neither searches nor announces,
//!   or stops after its first question, until it is started anew.
//! - Very rarely it never ends, and whoever drops the last user waits for it
//!   forever.
//!
//! Together they left one start in four without any discovery. So the first
//! user here starts it with a finder that nobody else sees, hears whether it
//! searches, sees whether it then rests, and starts it again if not. That finder stays for good, so that
//! discovery doesn't end; it is made anew only for a user that comes when
//! there is none and the device has other addresses, which the SDK may not
//! have noticed.
//!
//! The thread waits for its work in `select`, which a signal interrupts. So
//! while something is requested, a signal's handler holds it there
//! ([`quietly`]), and lets it go to work afterwards. Another signal wakes it
//! twice a second while there is a user, for what the SDK requests by itself.

use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::ffi;

const EVERY: Duration = Duration::from_millis(500);

/// How long a start may take until its first question, which comes at once
/// when it comes, and how many are tried.
const SEARCHES_WITHIN: Duration = Duration::from_millis(600);
const STARTS: u32 = 5;

/// How long a request goes on in the SDK after its call.
const GOES_ON: Duration = Duration::from_millis(50);

/// From one request to the next: they don't mix with each other either.
const APART: Duration = Duration::from_millis(10);

/// The longest the SDK's thread is held at once, should a request wait for it.
const HELD_MS: u32 = 250;

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;

/// What each finder, sender and receiver holds.
pub(crate) struct Discovery {
    /// Ends the thread that wakes the SDK's.
    ended: Arc<AtomicBool>,
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let mut pace = PACE.lock().unwrap();
        self.ended.store(true, Ordering::SeqCst);
        pace.due = pace.due.min(Some(Instant::now() + GOES_ON));
        DUE.notify_all();
    }
}

/// The discovery of this process, once it has been started.
struct Running {
    finder: ffi::NDIlib_find_instance_t,
    /// The device's when it was started.
    addresses: Vec<Ipv4Addr>,
    users: Weak<Discovery>,
}

// The finder is only made and destroyed, by one thread at a time.
unsafe impl Send for Running {}

impl Discovery {
    /// To be called before the SDK makes a finder, sender or receiver, after
    /// `NDIlib_initialize`. The first call waits until discovery works.
    pub(crate) fn keep() -> Arc<Self> {
        static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
        let mut running = RUNNING.lock().unwrap();
        if let Some(discovery) = running.as_ref().and_then(|r| r.users.upgrade()) {
            return discovery;
        }
        let now = addresses();
        if let Some(old) = running.take_if(|r| r.addresses != now) {
            end(old.finder);
        }
        let running = running.get_or_insert_with(|| Running {
            finder: start(),
            addresses: now,
            users: Weak::new(),
        });
        let ended = Arc::new(AtomicBool::new(false));
        let end = ended.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("ndi-wake".into())
            .spawn(move || keep_awake(&end))
        {
            log::warn!("NDI: discovery may be slow: {e}");
        }
        let discovery = Arc::new(Discovery { ended });
        running.users = Arc::downgrade(&discovery);
        discovery
    }
}

/// When the SDK's thread is let go or woken next.
struct Pace {
    due: Option<Instant>,
    /// When the last request was made.
    made: Option<Instant>,
}

static PACE: Mutex<Pace> = Mutex::new(Pace {
    due: None,
    made: None,
});
static DUE: Condvar = Condvar::new();

/// Makes or ends something in the SDK with `request`, while its thread is
/// held. It goes on once no other request has followed for a moment.
pub(crate) fn quietly<T>(request: impl FnOnce() -> T) -> T {
    let mut pace = PACE.lock().unwrap();
    hold();
    if let Some(last) = pace.made {
        std::thread::sleep(APART.saturating_sub(last.elapsed()));
    }
    let made = request();
    let now = Instant::now();
    (pace.due, pace.made) = (Some(now + GOES_ON), Some(now));
    DUE.notify_all();
    made
}

/// Lets the SDK's thread go on or wakes it when that is due, and once `ended`
/// is set a few times more, for what the last user's end leaves to be told.
fn keep_awake(ended: &AtomicBool) {
    let mut last = 3;
    let mut pace = PACE.lock().unwrap();
    while last > 0 {
        let left = pace.due.map_or(Duration::ZERO, |due| {
            due.saturating_duration_since(Instant::now())
        });
        if !left.is_zero() {
            pace = DUE.wait_timeout(pace, left).unwrap().0;
            continue;
        }
        wake();
        let ending = ended.load(Ordering::SeqCst);
        last -= u32::from(ending);
        pace.due = Some(Instant::now() + if ending { EVERY / 2 } else { EVERY });
    }
}

/// The SDK's thread, or 0.
static THREAD: AtomicI32 = AtomicI32::new(0);

/// What the handler is to do, or did.
static ORDER: AtomicU32 = AtomicU32::new(GO_ON);
const GO_ON: u32 = 0;
const HOLD: u32 = 1;
const HELD: u32 = 2;
const AT_WORK: u32 = 3;

/// Holds the SDK's thread in its `select`, unless it is held already.
fn hold() {
    if THREAD.load(Ordering::SeqCst) == 0 {
        return;
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(HELD_MS as u64) {
        match ORDER.load(Ordering::SeqCst) {
            HELD => return,
            HOLD => std::thread::sleep(Duration::from_micros(50)),
            order => {
                if order == AT_WORK {
                    std::thread::sleep(Duration::from_millis(1));
                }
                ORDER.store(HOLD, Ordering::SeqCst);
                if !interrupt() {
                    break;
                }
            }
        }
    }
    ORDER.store(GO_ON, Ordering::SeqCst);
    log::warn!("NDI: a request isn't kept apart from discovery");
}

/// Lets the SDK's thread go to work.
fn wake() {
    if ORDER.swap(GO_ON, Ordering::SeqCst) != HELD {
        interrupt();
    }
}

/// Sends the SDK's thread the signal.
fn interrupt() -> bool {
    let thread = THREAD.load(Ordering::SeqCst);
    // SAFETY: the thread lives as long as the finder that started it, and the
    // handler is set.
    thread != 0
        && signal().is_some_and(|n| unsafe {
            libc::syscall(libc::SYS_tgkill, libc::getpid(), thread, n) == 0
        })
}

/// The signal, one that nobody else in the process had a handler for.
fn signal() -> Option<i32> {
    static SIGNAL: OnceLock<Option<i32>> = OnceLock::new();
    *SIGNAL.get_or_init(|| {
        let free = |n: &i32| unsafe {
            let mut now: libc::sigaction = std::mem::zeroed();
            libc::sigaction(*n, std::ptr::null(), &mut now) == 0
                && now.sa_sigaction == libc::SIG_DFL
        };
        let found = (libc::SIGRTMIN()..=libc::SIGRTMAX())
            .rev()
            .find(free)
            .filter(|n| unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as *const () as usize;
                action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                libc::sigaction(*n, &action, std::ptr::null_mut()) == 0
            });
        if found.is_none() {
            log::warn!("NDI: no signal is free, discovery may fail");
        }
        found
    })
}

/// Runs on the SDK's thread. Only what is safe in a signal handler.
extern "C" fn on_signal(_: i32, _: *mut libc::siginfo_t, context: *mut libc::c_void) {
    // SAFETY: the context is the interrupted thread's.
    let order = if unsafe { in_select(context) } {
        HELD
    } else {
        AT_WORK
    };
    if ORDER
        .compare_exchange(HOLD, order, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
        || order != HELD
    {
        return;
    }
    // SAFETY: errno is this thread's.
    let errno = unsafe { *libc::__errno() };
    for _ in 0..HELD_MS {
        if ORDER.load(Ordering::SeqCst) != HELD {
            break;
        }
        let ms = libc::timespec {
            tv_sec: 0,
            tv_nsec: 1_000_000,
        };
        // SAFETY: as above.
        unsafe { libc::nanosleep(&ms, std::ptr::null_mut()) };
    }
    let _ = ORDER.compare_exchange(HELD, GO_ON, Ordering::SeqCst, Ordering::SeqCst);
    // SAFETY: as above.
    unsafe { *libc::__errno() = errno };
}

/// Whether the signal interrupted `select` while it waited: its system call,
/// `pselect6`, then gives EINTR.
#[allow(clippy::unnecessary_cast)] // some are 32 bits wide elsewhere
unsafe fn in_select(context: *mut libc::c_void) -> bool {
    const EINTR: i64 = -(libc::EINTR as i64);
    // SAFETY: the caller's.
    let registers = unsafe { &(*context.cast::<libc::ucontext_t>()).uc_mcontext };
    #[cfg(target_arch = "aarch64")]
    return registers.regs[0] as i64 == EINTR
        && registers.regs[8] as i64 == libc::SYS_pselect6 as i64;
    #[cfg(target_arch = "arm")]
    return registers.arm_r0 as i32 as i64 == EINTR
        && registers.arm_r7 as i64 == libc::SYS_pselect6 as i64;
    // These don't keep the call's number; its first argument is a count.
    #[cfg(target_arch = "x86_64")]
    return registers.gregs[libc::REG_RAX as usize] == EINTR
        && (0..=1024).contains(&registers.gregs[libc::REG_RDI as usize]);
    #[cfg(target_arch = "x86")]
    return registers.gregs[libc::REG_EAX as usize] as i64 == EINTR
        && (0..=1024).contains(&registers.gregs[libc::REG_EBX as usize]);
}

/// Makes a finder on a thread of its own, whose name the SDK's thread then
/// has too, and finds that.
fn find_with_name(create: impl FnOnce() -> Finder + Send) -> Finder {
    const NAME: &str = "ndi-discovery";
    let made = std::thread::scope(|scope| {
        let maker = std::thread::Builder::new()
            .name(NAME.into())
            .spawn_scoped(scope, move || {
                // SAFETY: gettid takes nothing.
                (unsafe { libc::gettid() }, create())
            });
        maker.ok().and_then(|m| m.join().ok())
    });
    let Some((maker, finder)) = made else {
        return Finder(std::ptr::null_mut());
    };
    let tasks = std::fs::read_dir("/proc/self/task")
        .into_iter()
        .flatten()
        .flatten();
    let thread = tasks
        .filter(|t| {
            std::fs::read_to_string(t.path().join("comm")).is_ok_and(|name| name.trim() == NAME)
        })
        .filter_map(|t| t.file_name().to_str()?.parse().ok())
        .find(|&t: &i32| t != maker);
    if thread.is_none() {
        log::warn!("NDI: the discovery's thread isn't found, it may fail");
    }
    THREAD.store(thread.unwrap_or(0), Ordering::SeqCst);
    finder
}

/// To take it from one thread to another.
struct Finder(ffi::NDIlib_find_instance_t);
unsafe impl Send for Finder {}

fn end(finder: ffi::NDIlib_find_instance_t) {
    // The SDK takes no null.
    if !finder.is_null() {
        // Its end waits for the thread.
        THREAD.store(0, Ordering::SeqCst);
        wake();
        // SAFETY: `start` made it.
        unsafe { ffi::NDIlib_find_destroy(finder) };
    }
}

/// A finder whose search has been heard, or the last one tried.
fn start() -> ffi::NDIlib_find_instance_t {
    let create = || {
        let create = ffi::NDIlib_find_create_t {
            show_local_sources: true,
            p_groups: std::ptr::null(),
            p_extra_ips: std::ptr::null(),
        };
        // SAFETY: the settings outlive the call; `end` destroys the finder.
        Finder(unsafe { ffi::NDIlib_find_create_v2(&create) })
    };
    let mut tries = 0;
    loop {
        tries += 1;
        let ears = listen();
        let finder = find_with_name(create).0;
        let deaf = match &ears {
            Ok(ears) if !finder.is_null() => !searches(ears) || spins(),
            Ok(_) => false,
            // Nothing to be heard, as without any network.
            Err(e) => {
                log::warn!("NDI: discovery is not checked: {e}");
                false
            }
        };
        if !deaf {
            return finder;
        }
        if tries == STARTS {
            log::warn!("NDI: discovery didn't start in {STARTS} tries");
            return finder;
        }
        log::info!("NDI: discovery didn't start, again");
        end(finder);
    }
}

/// Whether the SDK's thread goes round and round, every 2 ms, with something
/// due that it never does. One that works sleeps for tens of milliseconds,
/// even while others on the network talk.
fn spins() -> bool {
    let rounds = || {
        let status = format!("/proc/self/task/{}/status", THREAD.load(Ordering::SeqCst));
        let status = std::fs::read_to_string(status).unwrap_or_default();
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"));
        line.and_then(|n| n.trim().parse::<u64>().ok()).unwrap_or(0)
    };
    let before = rounds();
    std::thread::sleep(Duration::from_millis(60));
    rounds() - before >= 12
}

/// Whether a question for NDI sources goes out.
fn searches(ears: &UdpSocket) -> bool {
    std::thread::sleep(GOES_ON);
    let start = Instant::now();
    let mut packet = [0; 9000];
    while start.elapsed() < SEARCHES_WITHIN {
        wake();
        // Until its time is up.
        while let Ok(n) = ears.recv(&mut packet) {
            let packet = &packet[..n];
            let question = n > 12 && packet[2] & 0x80 == 0;
            if question && packet.windows(10).any(|w| w == b"\x04_ndi\x04_tcp") {
                return true;
            }
            if start.elapsed() >= SEARCHES_WITHIN {
                break;
            }
        }
    }
    false
}

/// Hears the mDNS packets of this device on each of its networks.
fn listen() -> std::io::Result<UdpSocket> {
    // SAFETY: plain calls; the socket is owned from the start, and the
    // address outlives its call.
    let socket = unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let socket = UdpSocket::from_raw_fd(fd);
        // The port has other users: the SDK, and Android itself.
        set(&socket, libc::SOL_SOCKET, libc::SO_REUSEADDR, &1i32)?;
        set(&socket, libc::SOL_SOCKET, libc::SO_REUSEPORT, &1i32)?;
        let mut address: libc::sockaddr_in = std::mem::zeroed();
        address.sin_family = libc::AF_INET as libc::sa_family_t;
        address.sin_port = PORT.to_be();
        // Only what is sent to the group: packets to the device itself are
        // for the others.
        address.sin_addr.s_addr = u32::from_ne_bytes(GROUP.octets());
        if libc::bind(
            fd,
            (&raw const address).cast(),
            size_of_val(&address) as libc::socklen_t,
        ) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        socket
    };
    let joined = addresses()
        .iter()
        .filter(|ip| socket.join_multicast_v4(&GROUP, ip).is_ok())
        .count();
    if joined == 0 {
        return Err(std::io::Error::other("no network"));
    }
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    Ok(socket)
}

fn set<T>(socket: &UdpSocket, level: i32, option: i32, value: &T) -> std::io::Result<()> {
    // SAFETY: the value outlives the call, and its size is given.
    let done = unsafe {
        let size = size_of::<T>() as libc::socklen_t;
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            option,
            std::ptr::from_ref(value).cast(),
            size,
        )
    };
    if done == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// The IPv4 addresses of the interfaces that are up, 127.0.0.1 included.
fn addresses() -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    let mut first = std::ptr::null_mut();
    // SAFETY: the list is read before it is freed, and only when there is one.
    unsafe {
        if libc::getifaddrs(&mut first) != 0 {
            return found;
        }
        let mut next = first;
        while let Some(interface) = next.as_ref() {
            next = interface.ifa_next;
            let up = interface.ifa_flags & libc::IFF_UP as libc::c_uint != 0;
            if up
                && interface
                    .ifa_addr
                    .as_ref()
                    .is_some_and(|a| i32::from(a.sa_family) == libc::AF_INET)
            {
                let address = &*interface.ifa_addr.cast::<libc::sockaddr_in>();
                found.push(Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()));
            }
        }
        libc::freeifaddrs(first);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every start searches, and one thread serves all users, until the last
    /// is gone. (One test: a process has one discovery.)
    #[test]
    fn every_start_searches_and_is_woken_while_there_is_a_user() {
        assert!(unsafe { ffi::NDIlib_initialize() });
        for n in 0..30 {
            let finder = start();
            // It asks again after 1 s, and at 3 s.
            let ears = listen().unwrap();
            let end_by = Instant::now() + Duration::from_secs(4);
            while !searches(&ears) {
                assert!(Instant::now() < end_by, "start {n} doesn't search");
            }
            assert!(!spins(), "start {n}");
            end(finder);
        }
        let threads = || {
            let tasks = std::fs::read_dir("/proc/self/task").unwrap();
            let names =
                tasks.filter_map(|t| std::fs::read_to_string(t.unwrap().path().join("comm")).ok());
            names.filter(|n| n.trim() == "ndi-wake").count()
        };
        for _ in 0..2 {
            let (first, second) = (Discovery::keep(), Discovery::keep());
            drop(first);
            std::thread::sleep(EVERY * 2);
            assert_eq!(threads(), 1);
            drop(second);
            std::thread::sleep(EVERY * 2);
            assert_eq!(threads(), 0);
        }
    }

    #[test]
    fn it_knows_the_devices_addresses() {
        let all = addresses();
        assert!(all.contains(&Ipv4Addr::LOCALHOST), "{all:?}");
    }
}
