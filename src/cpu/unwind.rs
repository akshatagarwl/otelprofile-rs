//! Unwinds from the interrupted registers with framehop, on Linux and macOS.
//!
//! The kernel's signal frame is not unwound: musl's restorer has no unwind
//! info, and libunwind on macOS neither restores the interrupted link
//! register through `_sigtramp` nor checks the memory it reads, so a stale
//! frame pointer crashed it inside the handler. framehop starts at the
//! interrupted pc with its registers and each module's unwind info
//! (`.eh_frame` on Linux; `__unwind_info` and `__eh_frame` on macOS), and
//! reads stack memory only through [`Readable`].
//!
//! Modules are found once, when sampling starts, and their unwind info and
//! code are read where the loader mapped them, so nothing is copied. Code
//! loaded later unwinds by frame pointers.

use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;
use std::ops::{Deref, Range};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use framehop::{
    CacheNative, ExplicitModuleSectionInfo, Module, MustNotAllocateDuringUnwind, UnwindRegsNative,
    Unwinder, UnwinderNative,
};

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

/// A loaded section: its stated address range and its bytes in memory.
type Section = Option<(Range<u64>, Mapped)>;

/// # Safety
/// `svma` must be a section the loader mapped at `svma + slide` for the life
/// of the process.
unsafe fn mapped(svma: Range<u64>, slide: u64) -> Section {
    let len = svma.end.checked_sub(svma.start)?;
    if len == 0 {
        return None;
    }
    // SAFETY: as this function requires.
    let data = unsafe {
        std::slice::from_raw_parts(svma.start.wrapping_add(slide) as *const u8, len as usize)
    };
    Some((svma, Mapped(data)))
}

fn split(section: Section) -> (Option<Range<u64>>, Option<Mapped>) {
    section.map_or((None, None), |(svma, data)| (Some(svma), Some(data)))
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
    /// none free keeps only the interrupted pc.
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
        State {
            unwinder,
            slots,
            probe: probe_pipe(),
        }
    });
}

fn probe_pipe() -> [libc::c_int; 2] {
    let mut fds = [-1; 2];
    // SAFETY: a valid two-element out array, then flags on its descriptors.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return [-1; 2];
        }
        for fd in fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
        }
    }
    fds
}

#[cfg(target_os = "linux")]
fn modules() -> Vec<Module<Mapped>> {
    use findshlibs::{SharedLibrary, TargetSharedLibrary};
    let mut modules = Vec::new();
    TargetSharedLibrary::each(|library| {
        let base = library.actual_load_addr().0 as u64;
        let bias = library.virtual_memory_bias().0 as u64;
        let name = library.name().to_string_lossy().into_owned();
        let avma = base..base + library.len() as u64;
        if let Some(info) = elf_sections(&name, &avma, bias) {
            modules.push(Module::new(name, avma, bias, info));
        }
    });
    modules
}

/// Where a module's `.text`, `.eh_frame` and `.eh_frame_hdr` are, from its
/// section headers: the file's, or the vDSO's own, which is mapped whole.
#[cfg(target_os = "linux")]
fn elf_sections(
    name: &str,
    avma: &Range<u64>,
    bias: u64,
) -> Option<ExplicitModuleSectionInfo<Mapped>> {
    use object::{Object, ObjectSection};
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
        // SAFETY: an allocated section, mapped by the loader at its address
        // plus the module's bias for the life of the process.
        unsafe { mapped(section.address()..section.address() + section.size(), bias) }
    };
    let eh_frame = section(".eh_frame");
    eh_frame.as_ref()?;
    let (text_svma, text) = split(section(".text"));
    let (eh_frame_svma, eh_frame) = split(eh_frame);
    let (eh_frame_hdr_svma, eh_frame_hdr) = split(section(".eh_frame_hdr"));
    Some(ExplicitModuleSectionInfo {
        base_svma: 0,
        text_svma,
        text,
        eh_frame_svma,
        eh_frame,
        eh_frame_hdr_svma,
        eh_frame_hdr,
        ..Default::default()
    })
}

/// Every image dyld has loaded, the shared cache's included, read from its
/// load commands in memory: the cache's images have no file of their own.
#[cfg(target_os = "macos")]
fn modules() -> Vec<Module<Mapped>> {
    unsafe extern "C" {
        fn _dyld_image_count() -> u32;
        fn _dyld_get_image_header(index: u32) -> *const c_void;
        fn _dyld_get_image_vmaddr_slide(index: u32) -> isize;
        fn _dyld_get_image_name(index: u32) -> *const libc::c_char;
    }
    let mut modules = Vec::new();
    // SAFETY: dyld's image list, read outside a handler; an image's header
    // and name stay mapped while it is loaded, and these are not unloaded.
    unsafe {
        for index in 0.._dyld_image_count() {
            let header = _dyld_get_image_header(index);
            let name = _dyld_get_image_name(index);
            if header.is_null() || name.is_null() {
                continue;
            }
            let slide = _dyld_get_image_vmaddr_slide(index) as u64;
            let name = std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned();
            if let Some((avma, base_avma, info)) = macho_sections(header, slide) {
                modules.push(Module::new(name, avma, base_avma, info));
            }
        }
    }
    modules
}

/// The `__TEXT` segment's range and base, and its unwind sections.
///
/// # Safety
/// `header` must be a loaded 64-bit image's Mach-O header, mapped with its
/// load commands and segments at their addresses plus `slide`.
#[cfg(target_os = "macos")]
unsafe fn macho_sections(
    header: *const c_void,
    slide: u64,
) -> Option<(Range<u64>, u64, ExplicitModuleSectionInfo<Mapped>)> {
    use object::macho::MachHeader64;
    use object::read::macho::{MachHeader, Section as _, Segment as _};
    let endian = object::NativeEndian;
    let header_size = std::mem::size_of::<MachHeader64<object::NativeEndian>>();
    // SAFETY: as this function requires; the header is read first, then the
    // load commands it sizes.
    let header_bytes = unsafe { std::slice::from_raw_parts(header.cast::<u8>(), header_size) };
    let parsed = MachHeader64::<object::NativeEndian>::parse(header_bytes, 0).ok()?;
    let all = header_size + parsed.sizeofcmds(endian) as usize;
    // SAFETY: the load commands follow the header in the mapped image.
    let bytes = unsafe { std::slice::from_raw_parts(header.cast::<u8>(), all) };
    let parsed = MachHeader64::<object::NativeEndian>::parse(bytes, 0).ok()?;
    let mut commands = parsed.load_commands(endian, bytes, 0).ok()?;
    let mut text_segment = None;
    let mut info = ExplicitModuleSectionInfo::<Mapped>::default();
    while let Ok(Some(command)) = commands.next() {
        let Ok(Some((segment, section_data))) = command.segment_64() else {
            continue;
        };
        let segment_svma = segment.vmaddr(endian)..segment.vmaddr(endian) + segment.vmsize(endian);
        if segment.name() == b"__TEXT" {
            // SAFETY: a loaded segment, mapped at its address plus the slide.
            text_segment = unsafe { mapped(segment_svma, slide) };
        }
        for section in segment.sections(endian, section_data).ok()? {
            let svma = section.addr(endian)..section.addr(endian) + section.size(endian);
            // SAFETY: a section of a loaded segment, mapped with it.
            let loaded = || unsafe { mapped(svma.clone(), slide) };
            match (segment.name(), section.name()) {
                (b"__TEXT", b"__text") => (info.text_svma, info.text) = split(loaded()),
                (b"__TEXT", b"__stubs") => info.stubs_svma = Some(svma.clone()),
                (b"__TEXT", b"__stub_helper") => info.stub_helper_svma = Some(svma.clone()),
                (b"__TEXT", b"__unwind_info") => info.unwind_info = split(loaded()).1,
                (b"__TEXT", b"__eh_frame") => (info.eh_frame_svma, info.eh_frame) = split(loaded()),
                (_, b"__got") => info.got_svma = Some(svma.clone()),
                _ => {}
            }
        }
    }
    let (text_svma, text_data) = text_segment?;
    info.base_svma = text_svma.start;
    info.text_segment_svma = Some(text_svma.clone());
    info.text_segment = Some(text_data);
    let base_avma = text_svma.start.wrapping_add(slide);
    let avma = base_avma..text_svma.end.wrapping_add(slide);
    Some((avma, base_avma, info))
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
    let Some((pc, regs)) = (unsafe { registers(&*ucontext.cast::<libc::ucontext_t>()) }) else {
        return 0;
    };
    let readable = Readable::new(state.probe);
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

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn registers(ucontext: &libc::ucontext_t) -> Option<(u64, UnwindRegsNative)> {
    let m = &ucontext.uc_mcontext;
    Some((m.pc, UnwindRegsNative::new(m.regs[30], m.sp, m.regs[29])))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn registers(ucontext: &libc::ucontext_t) -> Option<(u64, UnwindRegsNative)> {
    let g = &ucontext.uc_mcontext.gregs;
    let reg = |r: libc::c_int| g[r as usize] as u64;
    let ip = reg(libc::REG_RIP);
    Some((
        ip,
        UnwindRegsNative::new(ip, reg(libc::REG_RSP), reg(libc::REG_RBP)),
    ))
}

#[cfg(target_os = "macos")]
fn registers(ucontext: &libc::ucontext_t) -> Option<(u64, UnwindRegsNative)> {
    if ucontext.uc_mcontext.is_null() {
        return None;
    }
    // SAFETY: a signal's non-null mcontext.
    let s = unsafe { &(*ucontext.uc_mcontext).__ss };
    #[cfg(target_arch = "aarch64")]
    let registers = (s.__pc, UnwindRegsNative::new(s.__lr, s.__sp, s.__fp));
    #[cfg(target_arch = "x86_64")]
    let registers = (s.__rip, UnwindRegsNative::new(s.__rip, s.__rsp, s.__rbp));
    Some(registers)
}

/// Reads words of this thread's memory, checking each new page once.
struct Readable {
    probe: [libc::c_int; 2],
    page: Cell<u64>,
}

const PAGE: u64 = 4096;

impl Readable {
    fn new(probe: [libc::c_int; 2]) -> Self {
        Self {
            probe,
            page: Cell::new(u64::MAX),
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
        let [read, write] = self.probe;
        if write < 0 {
            return false;
        }
        // SAFETY: the kernel validates the source address; a non-blocking
        // pipe this module owns.
        if unsafe { libc::write(write, page as *const c_void, 1) } != 1 {
            return false;
        }
        let mut byte = 0u8;
        // SAFETY: a one-byte buffer; drains what was written (another
        // handler's byte is as good: only the count matters).
        unsafe { libc::read(read, (&raw mut byte).cast(), 1) };
        true
    }
}
