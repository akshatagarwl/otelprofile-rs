//! Linux: unwinds from the interrupted registers with framehop.
//!
//! Unwinding from inside the handler, through the kernel's signal frame,
//! depends on the C library: musl's restorer and system-call stubs carry no
//! unwind info, so the unwinder stopped there, and a function without a
//! frame record lost its caller, which was only in the link register.
//! framehop starts at the interrupted pc with its registers and reads each
//! module's `.eh_frame`, so it follows the same rules on any C library.
//!
//! Modules are found once, when sampling starts; code loaded later unwinds by
//! frame pointers. Unwind info and code are read where the loader mapped
//! them, so nothing is copied. Stack memory is read only from pages the
//! kernel confirms readable.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ops::{Deref, Range};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use framehop::{
    CacheNative, ExplicitModuleSectionInfo, Module, MustNotAllocateDuringUnwind, UnwindRegsNative,
    Unwinder, UnwinderNative,
};
use object::{Object, ObjectSection};

use super::ring::MAX_DEPTH;

/// Bytes mapped by the loader for the life of the process.
#[derive(Clone, Copy, Default)]
pub(crate) struct Mapped(&'static [u8]);

impl Deref for Mapped {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.0
    }
}

struct Slot {
    busy: AtomicBool,
    cache: UnsafeCell<CacheNative<MustNotAllocateDuringUnwind>>,
}

// SAFETY: a slot's cache is used only by the handler that set `busy`.
unsafe impl Sync for Slot {}

struct State {
    unwinder: UnwinderNative<Mapped, MustNotAllocateDuringUnwind>,
    /// One cache per concurrently running handler; a handler that finds
    /// none free unwinds by frame pointers.
    slots: Box<[Slot]>,
    /// A pipe that a write of stack memory goes through: the kernel reports
    /// an unreadable address as EFAULT instead of a fault.
    probe: [libc::c_int; 2],
}

static STATE: OnceLock<State> = OnceLock::new();

/// Finds the loaded modules and their unwind info. Call outside a handler,
/// before the timer starts; later calls do nothing.
pub(crate) fn prepare() {
    STATE.get_or_init(|| {
        let mut unwinder = UnwinderNative::new();
        for module in modules() {
            unwinder.add_module(module);
        }
        let threads = std::thread::available_parallelism().map_or(8, |n| n.get());
        let slots = (0..threads.clamp(4, 64))
            .map(|_| Slot {
                busy: AtomicBool::new(false),
                cache: UnsafeCell::new(CacheNative::default()),
            })
            .collect();
        let mut probe = [-1; 2];
        // SAFETY: a valid two-element out array.
        if unsafe { libc::pipe2(probe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            probe = [-1; 2];
        }
        State {
            unwinder,
            slots,
            probe,
        }
    });
}

fn modules() -> Vec<Module<Mapped>> {
    use findshlibs::{SharedLibrary, TargetSharedLibrary};
    let mut modules = Vec::new();
    TargetSharedLibrary::each(|library| {
        let base = library.actual_load_addr().0 as u64;
        let bias = library.virtual_memory_bias().0 as u64;
        let name = library.name().to_string_lossy().into_owned();
        let avma = base..base + library.len() as u64;
        if let Some(info) = section_info(&name, avma.clone(), bias) {
            modules.push(Module::new(name, avma, bias, info));
        }
    });
    modules
}

/// Where a module's `.text`, `.eh_frame` and `.eh_frame_hdr` are, from its
/// section headers: the file's, or the vDSO's own, which is mapped whole.
fn section_info(
    name: &str,
    avma: Range<u64>,
    bias: u64,
) -> Option<ExplicitModuleSectionInfo<Mapped>> {
    let file = if name.is_empty() || name.contains("vdso") {
        None
    } else {
        let file = std::fs::File::open(name).ok()?;
        // SAFETY: a read-only map, dropped before this returns; the loaded
        // code it describes is used instead of its bytes.
        Some(unsafe { memmap2::Mmap::map(&file) }.ok()?)
    };
    let image: &[u8] = match &file {
        Some(map) => map,
        // SAFETY: the vDSO is mapped whole and readable for the process's life.
        None => unsafe {
            std::slice::from_raw_parts(avma.start as *const u8, (avma.end - avma.start) as usize)
        },
    };
    let object = object::File::parse(image).ok()?;
    let section = |name: &str| {
        let section = object.section_by_name(name)?;
        let svma = section.address()..section.address() + section.size();
        // SAFETY: an allocated section, mapped by the loader at its address
        // plus the module's bias for the life of the process.
        let data = unsafe {
            std::slice::from_raw_parts((svma.start + bias) as *const u8, section.size() as usize)
        };
        (section.size() > 0).then_some((svma, Mapped(data)))
    };
    let text = section(".text");
    let eh_frame = section(".eh_frame");
    let eh_frame_hdr = section(".eh_frame_hdr");
    eh_frame.as_ref()?;
    Some(ExplicitModuleSectionInfo {
        base_svma: 0,
        text_svma: text.as_ref().map(|(svma, _)| svma.clone()),
        text: text.map(|(_, data)| data),
        eh_frame_svma: eh_frame.as_ref().map(|(svma, _)| svma.clone()),
        eh_frame: eh_frame.map(|(_, data)| data),
        eh_frame_hdr_svma: eh_frame_hdr.as_ref().map(|(svma, _)| svma.clone()),
        eh_frame_hdr: eh_frame_hdr.map(|(_, data)| data),
        ..Default::default()
    })
}

/// The interrupted pc, then return addresses, into `addrs`; the depth.
///
/// # Safety
/// `ucontext` must be the running `SA_SIGINFO` handler's third argument.
pub(crate) unsafe fn unwind(ucontext: *mut c_void, addrs: &mut [usize; MAX_DEPTH]) -> usize {
    let Some(state) = STATE.get() else {
        return 0;
    };
    if ucontext.is_null() {
        return 0;
    }
    // SAFETY: the kernel passes a valid ucontext_t to the handler.
    let (pc, regs) = unsafe { registers(&*ucontext.cast::<libc::ucontext_t>()) };
    let readable = Readable::new(state.probe[1], state.probe[0]);
    let mut read = |addr: u64| readable.read(addr).ok_or(());
    let Some(slot) = state
        .slots
        .iter()
        .find(|slot| !slot.busy.swap(true, Ordering::Acquire))
    else {
        return 0;
    };
    // SAFETY: this handler owns the slot until it clears `busy` below.
    let cache = unsafe { &mut *slot.cache.get() };
    let mut depth = 0;
    let mut frames = state.unwinder.iter_frames(pc, regs, cache, &mut read);
    while depth < MAX_DEPTH {
        match frames.next() {
            Ok(Some(frame)) => {
                addrs[depth] = frame.address() as usize;
                depth += 1;
            }
            Ok(None) | Err(_) => break,
        }
    }
    slot.busy.store(false, Ordering::Release);
    depth
}

#[cfg(target_arch = "aarch64")]
fn registers(ucontext: &libc::ucontext_t) -> (u64, UnwindRegsNative) {
    let m = &ucontext.uc_mcontext;
    (m.pc, UnwindRegsNative::new(m.regs[30], m.sp, m.regs[29]))
}

#[cfg(target_arch = "x86_64")]
fn registers(ucontext: &libc::ucontext_t) -> (u64, UnwindRegsNative) {
    let g = &ucontext.uc_mcontext.gregs;
    let reg = |r: libc::c_int| g[r as usize] as u64;
    let ip = reg(libc::REG_RIP);
    (
        ip,
        UnwindRegsNative::new(ip, reg(libc::REG_RSP), reg(libc::REG_RBP)),
    )
}

/// Reads words of this thread's memory, checking each new page once.
struct Readable {
    write: libc::c_int,
    read: libc::c_int,
    page: std::cell::Cell<u64>,
}

const PAGE: u64 = 4096;

impl Readable {
    fn new(write: libc::c_int, read: libc::c_int) -> Self {
        Self {
            write,
            read,
            page: std::cell::Cell::new(u64::MAX),
        }
    }

    fn read(&self, addr: u64) -> Option<u64> {
        if !addr.is_multiple_of(8) {
            return None;
        }
        let page = addr & !(PAGE - 1);
        if page != self.page.get() {
            if !self.page_readable(page) {
                return None;
            }
            self.page.set(page);
        }
        // SAFETY: an aligned word on a page the kernel could read.
        Some(unsafe { (addr as *const u64).read_volatile() })
    }

    /// Whether the kernel can copy from `page`; a write of it into the pipe
    /// fails with EFAULT rather than faulting this thread.
    fn page_readable(&self, page: u64) -> bool {
        if self.write < 0 {
            return false;
        }
        // SAFETY: the kernel validates the source address; a non-blocking
        // pipe this module owns.
        let written = unsafe { libc::write(self.write, page as *const c_void, 1) };
        if written != 1 {
            return false;
        }
        let mut byte = 0u8;
        // SAFETY: a one-byte buffer; drains what was written (another
        // handler's byte is as good: only the count matters).
        unsafe { libc::read(self.read, (&raw mut byte).cast(), 1) };
        true
    }
}
