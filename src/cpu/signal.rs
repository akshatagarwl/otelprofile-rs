//! SIGPROF delivery and the signal handler.
//!
//! `setitimer(ITIMER_PROF)` makes the kernel send SIGPROF to whichever thread
//! is running, 100 times per CPU second. The handler unwinds that thread
//! straight into the ring. It takes no lock and allocates nothing: the span
//! context comes from a global table (see `context`), not a thread-local,
//! because the first touch of a thread-local can allocate on macOS and in
//! `dlopen`ed libraries.

use std::ffi::{c_int, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::ring::{MAX_DEPTH, RawSample, Ring, THREAD_NAME_LEN};

pub(crate) static RING: Ring = Ring::new();
// Zero is stopped. A handler retains this identity even if stop/start happens
// before it publishes, rather than borrowing the next sampler's ownership.
static ACTIVE_GENERATION: AtomicU64 = AtomicU64::new(0);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Libraries whose code is not unwound from a signal handler, because the
/// unwinder itself lives there (its caches are not reentrant) or because it
/// has no unwind tables (the vDSO). A sample that lands in one keeps its
/// CPU time under a single `[library]` frame.
#[cfg(target_os = "linux")]
const BLOCKLIST: &[&str] = &["libgcc", "vdso"];
#[cfg(target_os = "macos")]
const BLOCKLIST: &[&str] = &["libunwind"];

struct Segment {
    start: usize,
    end: usize,
    library: u8,
}

static BLOCKED_SEGMENTS: OnceLock<Box<[Segment]>> = OnceLock::new();
static BLOCKED_NAMES: OnceLock<Box<[String]>> = OnceLock::new();

/// The name of blocklisted library `index` (`RawSample::blocked - 1`).
pub(crate) fn blocked_library(index: u8) -> &'static str {
    BLOCKED_NAMES
        .get()
        .and_then(|names| names.get(usize::from(index)))
        .map_or("unknown", String::as_str)
}

fn find_blocked_segments() {
    use findshlibs::{Segment as _, SharedLibrary, TargetSharedLibrary};
    let mut names = Vec::new();
    let mut segments = Vec::new();
    TargetSharedLibrary::each(|library| {
        let path = library.name().to_string_lossy();
        let file = path.rsplit('/').next().unwrap_or(&path).to_string();
        if !BLOCKLIST.iter().any(|blocked| path.contains(blocked)) {
            return;
        }
        let Ok(index) = u8::try_from(names.len()) else {
            return;
        };
        names.push(if file.is_empty() {
            "vdso".to_string()
        } else {
            file
        });
        for segment in library.segments() {
            let start = segment.actual_virtual_memory_address(library).0;
            segments.push(Segment {
                start,
                end: start + segment.len(),
                library: index,
            });
        }
    });
    let _ = BLOCKED_NAMES.set(names.into_boxed_slice());
    let _ = BLOCKED_SEGMENTS.set(segments.into_boxed_slice());
}

fn blocked(pc: usize) -> Option<u8> {
    BLOCKED_SEGMENTS
        .get()?
        .iter()
        .find(|s| s.start <= pc && pc < s.end)
        .map(|s| s.library)
}

/// The interrupted instruction and stack pointer.
///
/// # Safety
/// `ucontext` must be the third argument of an `SA_SIGINFO` handler.
unsafe fn interrupted(ucontext: *mut c_void) -> (usize, usize) {
    if ucontext.is_null() {
        return (0, 0);
    }
    // SAFETY: the kernel passes a valid ucontext_t to SA_SIGINFO handlers.
    unsafe { registers(&*ucontext.cast::<libc::ucontext_t>()) }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe fn registers(ucontext: &libc::ucontext_t) -> (usize, usize) {
    let regs = &ucontext.uc_mcontext.gregs;
    (
        regs[libc::REG_RIP as usize] as usize,
        regs[libc::REG_RSP as usize] as usize,
    )
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
unsafe fn registers(ucontext: &libc::ucontext_t) -> (usize, usize) {
    (
        ucontext.uc_mcontext.pc as usize,
        ucontext.uc_mcontext.sp as usize,
    )
}

#[cfg(target_os = "macos")]
unsafe fn registers(ucontext: &libc::ucontext_t) -> (usize, usize) {
    if ucontext.uc_mcontext.is_null() {
        return (0, 0);
    }
    // SAFETY: non-null mcontext of a signal's ucontext.
    let state = unsafe { &(*ucontext.uc_mcontext).__ss };
    #[cfg(target_arch = "x86_64")]
    let registers = (state.__rip as usize, state.__rsp as usize);
    #[cfg(target_arch = "aarch64")]
    let registers = (state.__pc as usize, state.__sp as usize);
    registers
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
        let (pc, sp) = unsafe { interrupted(ucontext) };
        let (link, labels) = crate::context::current();
        RING.push(|sample| {
            sample.generation = generation;
            // SAFETY: the handler's own ucontext, valid for its duration.
            unsafe { record(sample, ucontext, pc, sp, link, labels) };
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
    sp: usize,
    link: Option<crate::model::SpanLink>,
    labels: u32,
) {
    sample.link = link;
    sample.labels = labels;
    sample.blocked = 0;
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
    if let Some(library) = blocked(pc) {
        sample.blocked = library + 1;
        sample.depth = 0;
        return;
    }
    #[cfg(target_os = "macos")]
    let mut depth = {
        let _ = sp;
        // SAFETY: as this function requires.
        unsafe { interrupted_unwind::unwind(ucontext, &mut sample.addrs) }
    };
    #[cfg(target_os = "linux")]
    let mut depth = {
        let _ = ucontext;
        through_handler(&mut sample.addrs, pc, sp)
    };
    if depth == 0 {
        sample.addrs[0] = pc;
        depth = 1;
    }
    sample.depth = depth as u16;
}

/// Unwinds from inside the handler, through the signal trampoline, which
/// libgcc steps through with the kernel's saved registers.
#[cfg(target_os = "linux")]
fn through_handler(addrs: &mut [usize; MAX_DEPTH], pc: usize, sp: usize) -> usize {
    let mut depth = 0;
    // SAFETY: this unwinds the current thread, which is what the
    // unsynchronized variant permits; nothing else unwinds this thread
    // concurrently because SIGPROF is blocked while its handler runs.
    unsafe {
        backtrace::trace_unsynchronized(|frame| {
            // The handler and the signal trampoline run on the stack below
            // the interrupted stack pointer; the interrupted frames are at
            // or above it.
            if (frame.sp() as usize) <= sp {
                return true;
            }
            let ip = frame.ip() as usize;
            // The first frame above the trampoline is the interrupted
            // function, or its caller when the unwinder skips a leaf; the
            // pc comes first in that case.
            if depth == 0 && ip != pc && pc != 0 {
                addrs[0] = pc;
                depth = 1;
            }
            addrs[depth] = ip;
            depth += 1;
            depth < MAX_DEPTH
        });
    }
    depth
}

/// macOS: unwinds from the interrupted registers rather than through the
/// signal trampoline. libunwind does not restore the interrupted link
/// register when it steps through `_sigtramp`; it follows the frame-pointer
/// chain, which loses the caller of any function that has no frame record
/// of its own (a leaf, or code still in its prologue). Starting from the
/// interrupted registers lets it read that caller from the link register,
/// as its unwind info says.
#[cfg(target_os = "macos")]
mod interrupted_unwind {
    use std::ffi::c_void;

    use super::MAX_DEPTH;

    /// `unw_context_t` (`_LIBUNWIND_CONTEXT_SIZE` words) begins with the
    /// general registers in the order of the kernel's thread state:
    /// arm64 x0–x28, fp, lr, sp, pc; x86-64 rax … r15, rip, rflags, cs, fs,
    /// gs. The rest (arm64's pointer-signing state and vector registers)
    /// stays zero.
    #[cfg(target_arch = "aarch64")]
    const CONTEXT_WORDS: usize = 67;
    #[cfg(target_arch = "aarch64")]
    const STATE_WORDS: usize = 33;
    #[cfg(target_arch = "x86_64")]
    const CONTEXT_WORDS: usize = 21;
    #[cfg(target_arch = "x86_64")]
    const STATE_WORDS: usize = 21;
    /// `UNW_REG_IP`.
    const REG_IP: i32 = -1;

    #[repr(C)]
    struct Context([u64; CONTEXT_WORDS]);

    /// Larger than `unw_cursor_t` on both architectures (79 and 33 words).
    #[repr(C, align(16))]
    struct Cursor([u64; 128]);

    unsafe extern "C" {
        fn unw_getcontext(context: *mut Context) -> i32;
        fn unw_init_local(cursor: *mut Cursor, context: *mut Context) -> i32;
        fn unw_step(cursor: *mut Cursor) -> i32;
        fn unw_get_reg(cursor: *mut Cursor, register: i32, value: *mut u64) -> i32;
    }

    /// The interrupted pc, then return addresses, into `addrs`; the depth.
    ///
    /// # Safety
    /// `ucontext` must be the running `SA_SIGINFO` handler's third argument.
    pub(super) unsafe fn unwind(ucontext: *mut c_void, addrs: &mut [usize; MAX_DEPTH]) -> usize {
        if ucontext.is_null() {
            return 0;
        }
        // SAFETY: the kernel passes a valid ucontext_t to the handler.
        let mcontext = unsafe { (*ucontext.cast::<libc::ucontext_t>()).uc_mcontext };
        if mcontext.is_null() {
            return 0;
        }
        let mut context = Context([0; CONTEXT_WORDS]);
        // SAFETY: the thread state starts with STATE_WORDS u64 registers,
        // in the layout the constants above describe.
        unsafe {
            let state = (&raw const (*mcontext).__ss).cast::<u64>();
            std::ptr::copy_nonoverlapping(state, context.0.as_mut_ptr(), STATE_WORDS);
        }
        // SAFETY: a context holding the interrupted thread's registers, on
        // the thread itself, whose stack is intact below the handler.
        let depth = unsafe { walk(&mut context, addrs) };
        if depth == 1 {
            // SAFETY: the interrupted registers of this thread.
            return unsafe { frame_pointers(&context, addrs) };
        }
        depth
    }

    /// For a leaf with no unwind info, such as a system-call stub, where
    /// libunwind stops at once: the leaf is taken as frameless, so its
    /// caller is the return address it was called with, and the frame
    /// records above it are followed within the thread's stack.
    ///
    /// # Safety
    /// `context` must hold the interrupted registers of the calling thread.
    unsafe fn frame_pointers(context: &Context, addrs: &mut [usize; MAX_DEPTH]) -> usize {
        #[cfg(target_arch = "aarch64")]
        let (fp, sp, ret) = (
            context.0[29] as usize,
            context.0[31] as usize,
            context.0[30] as usize,
        );
        #[cfg(target_arch = "x86_64")]
        let (fp, sp) = (context.0[6] as usize, context.0[7] as usize);
        // SAFETY: the thread's own pthread, read without locking.
        let (top, size) = unsafe {
            let me = libc::pthread_self();
            (
                libc::pthread_get_stackaddr_np(me) as usize,
                libc::pthread_get_stacksize_np(me),
            )
        };
        let bottom = top.saturating_sub(size);
        let on_stack =
            |addr: usize, len: usize| addr >= bottom.max(sp) && addr.saturating_add(len) <= top;
        #[cfg(target_arch = "x86_64")]
        let ret = if on_stack(sp, 8) {
            // SAFETY: an aligned word inside this thread's stack.
            unsafe { *(sp as *const usize) }
        } else {
            0
        };
        let mut depth = 1;
        if ret != 0 && ret != addrs[0] {
            addrs[depth] = ret;
            depth += 1;
        }
        let mut fp = fp;
        while depth < MAX_DEPTH && fp % 8 == 0 && on_stack(fp, 16) {
            // SAFETY: a frame record (saved fp, return address) inside this
            // thread's stack.
            let (next, ret) = unsafe { (*(fp as *const usize), *((fp + 8) as *const usize)) };
            if ret == 0 {
                break;
            }
            addrs[depth] = ret;
            depth += 1;
            if next <= fp {
                break;
            }
            fp = next;
        }
        depth
    }

    /// # Safety
    /// `context` must hold registers of the calling thread's own stack.
    unsafe fn walk(context: &mut Context, addrs: &mut [usize; MAX_DEPTH]) -> usize {
        let mut cursor = Cursor([0; 128]);
        // SAFETY: as this function requires.
        if unsafe { unw_init_local(&mut cursor, context) } != 0 {
            return 0;
        }
        let mut depth = 0;
        while depth < MAX_DEPTH {
            let mut ip = 0u64;
            // SAFETY: an initialized cursor and a valid out pointer.
            if unsafe { unw_get_reg(&mut cursor, REG_IP, &mut ip) } != 0 || ip == 0 {
                break;
            }
            addrs[depth] = ip as usize;
            depth += 1;
            // SAFETY: an initialized cursor.
            if unsafe { unw_step(&mut cursor) } <= 0 {
                break;
            }
        }
        depth
    }

    /// Binds the libunwind symbols and builds its caches outside a handler.
    pub(super) fn warm_up() {
        let mut context = Context([0; CONTEXT_WORDS]);
        let mut addrs = [0; MAX_DEPTH];
        // SAFETY: the calling thread's own registers.
        unsafe {
            if unw_getcontext(&mut context) == 0 {
                walk(&mut context, &mut addrs);
            }
        }
    }
}

/// Installs the handler (once per process) and starts the timer.
pub(crate) fn start(hz: u32) -> Result<u64, String> {
    if !INSTALLED.load(Ordering::Acquire) {
        find_blocked_segments();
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

/// Runs the unwinder and the thread-name call once outside a signal handler
/// so lazy symbol binding and first-use setup happen here, not in it.
fn warm_up() {
    let mut name = [0u8; THREAD_NAME_LEN];
    // SAFETY: buffer of the stated length.
    unsafe {
        libc::pthread_getname_np(libc::pthread_self(), name.as_mut_ptr().cast(), name.len());
        backtrace::trace_unsynchronized(|_| true);
    }
    #[cfg(target_os = "macos")]
    interrupted_unwind::warm_up();
}
