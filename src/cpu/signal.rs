//! SIGPROF delivery and the signal handler.
//!
//! `setitimer(ITIMER_PROF)` makes the kernel send SIGPROF to whichever thread
//! is running, 100 times per CPU second. The handler unwinds that thread
//! straight into the ring. It takes no lock and allocates nothing: the span
//! context comes from a global table (see `context`), not a thread-local,
//! because the first touch of a thread-local can allocate on macOS and in
//! `dlopen`ed libraries.

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::ring::{RawSample, Ring, THREAD_NAME_LEN};

pub(crate) static RING: Ring = Ring::new();
// Zero is stopped. A handler retains this identity even if stop/start happens
// before it publishes, rather than borrowing the next sampler's ownership.
static ACTIVE_GENERATION: AtomicU64 = AtomicU64::new(0);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// The interrupted instruction.
///
/// # Safety
/// `ucontext` must be the third argument of an `SA_SIGINFO` handler.
unsafe fn interrupted(ucontext: *mut c_void) -> usize {
    if ucontext.is_null() {
        return 0;
    }
    // SAFETY: the kernel passes a valid ucontext_t to SA_SIGINFO handlers.
    unsafe { pc(&*ucontext.cast::<libc::ucontext_t>()) }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe fn pc(ucontext: &libc::ucontext_t) -> usize {
    ucontext.uc_mcontext.gregs[libc::REG_RIP as usize] as usize
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
unsafe fn pc(ucontext: &libc::ucontext_t) -> usize {
    ucontext.uc_mcontext.pc as usize
}

#[cfg(target_os = "macos")]
unsafe fn pc(ucontext: &libc::ucontext_t) -> usize {
    if ucontext.uc_mcontext.is_null() {
        return 0;
    }
    // SAFETY: non-null mcontext of a signal's ucontext.
    let state = unsafe { &(*ucontext.uc_mcontext).__ss };
    #[cfg(target_arch = "x86_64")]
    let pc = state.__rip as usize;
    #[cfg(target_arch = "aarch64")]
    let pc = state.__pc as usize;
    pc
}

#[cfg(target_os = "linux")]
fn errno_location() -> *mut c_int {
    // SAFETY: returns the calling thread's errno slot.
    unsafe { libc::__errno_location() }
}

#[cfg(target_os = "macos")]
fn errno_location() -> *mut c_int {
    // SAFETY: returns the calling thread's errno slot.
    unsafe { libc::__error() }
}

extern "C" fn on_sigprof(_signal: c_int, _info: *mut libc::siginfo_t, ucontext: *mut c_void) {
    let errno = errno_location();
    // SAFETY: errno_location points at this thread's errno.
    let saved = unsafe { *errno };
    let generation = ACTIVE_GENERATION.load(Ordering::Acquire);
    if generation != 0 {
        // SAFETY: called from the SA_SIGINFO handler with its ucontext.
        let pc = unsafe { interrupted(ucontext) };
        let (link, labels) = crate::context::current();
        RING.push(|sample| {
            sample.generation = generation;
            // SAFETY: the handler's own ucontext, valid for its duration.
            unsafe { record(sample, ucontext, pc, link, labels) };
        });
    }
    // SAFETY: as above.
    unsafe { *errno = saved };
}

/// # Safety
/// `ucontext` must be the running `SA_SIGINFO` handler's third argument.
unsafe fn record(
    sample: &mut RawSample,
    ucontext: *mut c_void,
    pc: usize,
    link: Option<crate::model::SpanLink>,
    labels: u32,
) {
    sample.link = link;
    sample.labels = labels;
    sample.thread_name = [0; THREAD_NAME_LEN];
    // SAFETY: the buffer is THREAD_NAME_LEN bytes; for the calling thread
    // this reads its own name without locking (prctl on Linux, the pthread
    // struct on macOS).
    unsafe {
        libc::pthread_getname_np(
            libc::pthread_self(),
            sample.thread_name.as_mut_ptr().cast(),
            THREAD_NAME_LEN,
        );
    }
    // SAFETY: as this function requires.
    let mut depth = unsafe { super::unwind::unwind(ucontext, &mut sample.addrs) };
    if depth == 0 {
        sample.addrs[0] = pc;
        depth = 1;
    }
    sample.depth = depth as u16;
}

/// Installs the handler (once per process) and starts the timer.
pub(crate) fn start(hz: u32) -> Result<u64, String> {
    if !INSTALLED.load(Ordering::Acquire) {
        warm_up();
        // SAFETY: a zeroed sigaction is valid; we fill the fields we use.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction =
                on_sigprof as extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void) as usize;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            let mut previous: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGPROF, std::ptr::null(), &mut previous) != 0 {
                return Err(format!("sigaction: {}", std::io::Error::last_os_error()));
            }
            if previous.sa_sigaction != libc::SIG_DFL && previous.sa_sigaction != libc::SIG_IGN {
                return Err("another CPU profiler owns SIGPROF".into());
            }
            if libc::sigaction(libc::SIGPROF, &action, std::ptr::null_mut()) != 0 {
                return Err(format!("sigaction: {}", std::io::Error::last_os_error()));
            }
        }
        INSTALLED.store(true, Ordering::Release);
    }
    let mut generation = NEXT_GENERATION.load(Ordering::Relaxed);
    loop {
        let next = generation
            .checked_add(1)
            .ok_or_else(|| "CPU sampler generation exhausted".to_string())?;
        match NEXT_GENERATION.compare_exchange_weak(
            generation,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(current) => generation = current,
        }
    }
    ACTIVE_GENERATION.store(generation, Ordering::Release);
    if let Err(error) = set_timer(1_000_000 / hz.max(1) as i64) {
        ACTIVE_GENERATION.store(0, Ordering::Release);
        return Err(error);
    }
    Ok(generation)
}

/// Stops the timer. The handler stays installed: a SIGPROF still in flight
/// would otherwise hit the default action and end the process.
pub(crate) fn stop() {
    ACTIVE_GENERATION.store(0, Ordering::Release);
    let _ = set_timer(0);
}

fn set_timer(micros: i64) -> Result<(), String> {
    let interval = libc::timeval {
        // `as _`: musl deprecates naming time_t and suseconds_t.
        tv_sec: (micros / 1_000_000) as _,
        tv_usec: (micros % 1_000_000) as _,
    };
    let timer = libc::itimerval {
        it_interval: interval,
        it_value: interval,
    };
    // SAFETY: valid itimerval, null old value.
    if unsafe { libc::setitimer(libc::ITIMER_PROF, &timer, std::ptr::null_mut()) } != 0 {
        return Err(format!("setitimer: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Finds the unwinder's modules and runs the thread-name call once outside
/// a signal handler, so setup and lazy symbol binding happen here, not in it.
fn warm_up() {
    let mut name = [0u8; THREAD_NAME_LEN];
    // SAFETY: buffer of the stated length.
    unsafe {
        libc::pthread_getname_np(libc::pthread_self(), name.as_mut_ptr().cast(), name.len());
    }
    super::unwind::prepare();
}
