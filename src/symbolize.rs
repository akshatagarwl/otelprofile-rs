//! Addresses to frames, in-process, with `backtrace`. Results are cached per
//! address: code addresses are finite, so the cache is bounded by the size
//! of the program.

use std::collections::HashMap;
use std::sync::Arc;

use crate::model::Frame;

#[derive(Default)]
pub(crate) struct Symbolizer {
    addresses: HashMap<usize, Arc<[Frame]>>,
    strings: HashMap<String, Arc<str>>,
    #[cfg(test)]
    before_resolve: Option<Box<dyn FnOnce() + Send>>,
}

impl Symbolizer {
    /// A stack from raw addresses, leaf first. The leaf is an exact
    /// instruction when `exact_leaf` (a CPU sample's interrupted pc); every
    /// other address is a return address, so the call is the byte before.
    pub(crate) fn stack(&mut self, addrs: &[usize], exact_leaf: bool) -> Vec<Frame> {
        let mut frames = Vec::with_capacity(addrs.len() * 2);
        for (i, &addr) in addrs.iter().enumerate() {
            let lookup = if i == 0 && exact_leaf {
                addr
            } else {
                addr.saturating_sub(1)
            };
            frames.extend(self.address(lookup).iter().cloned());
        }
        frames
    }

    pub(crate) fn intern(&mut self, s: &str) -> Arc<str> {
        if let Some(interned) = self.strings.get(s) {
            return interned.clone();
        }
        let interned: Arc<str> = Arc::from(s);
        self.strings.insert(s.to_string(), interned.clone());
        interned
    }

    #[cfg(test)]
    pub(crate) fn before_next_resolve(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.before_resolve = Some(Box::new(hook));
    }

    /// The frames at one address: inlined functions first, then the
    /// function they were inlined into.
    fn address(&mut self, addr: usize) -> Arc<[Frame]> {
        if let Some(frames) = self.addresses.get(&addr) {
            return frames.clone();
        }
        #[cfg(test)]
        if let Some(hook) = self.before_resolve.take() {
            hook();
        }
        let mut resolved = Vec::new();
        #[cfg(target_os = "macos")]
        if let Some(frame) = shared_cache::resolve(addr) {
            resolved.push(frame);
        }
        if resolved.is_empty() {
            Self::resolve_with_backtrace(addr, &mut resolved);
        }
        if resolved.is_empty() {
            resolved.push((format!("0x{addr:x}"), String::new(), 0));
        }
        let frames: Arc<[Frame]> = resolved
            .into_iter()
            .map(|(function, file, line)| Frame {
                function: self.intern(&function),
                file: self.intern(&file),
                line,
            })
            .collect();
        self.addresses.insert(addr, frames.clone());
        frames
    }

    fn resolve_with_backtrace(addr: usize, resolved: &mut Vec<(String, String, u32)>) {
        backtrace::resolve(addr as *mut std::ffi::c_void, |symbol| {
            let function = match symbol.name() {
                Some(name) => format!("{name:#}"),
                None => format!("0x{addr:x}"),
            };
            let file = symbol
                .filename()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            resolved.push((function, file, symbol.lineno().unwrap_or(0)));
        });
    }
}

/// macOS system libraries live in the dyld shared cache, not in files on
/// disk, so `backtrace` cannot read their symbols and names their code
/// after an unrelated symbol (`clock_gettime` as `shm_unlink`). dladdr
/// reads the loaded images' own symbol tables. Those hold exported symbols
/// only, so a static function is named after the exported one before it,
/// as `backtrace_symbols(3)` does.
#[cfg(target_os = "macos")]
mod shared_cache {
    use std::ffi::{CStr, c_void};
    use std::sync::OnceLock;

    unsafe extern "C" {
        fn _dyld_get_shared_cache_range(length: *mut usize) -> *const c_void;
    }

    fn range() -> (usize, usize) {
        static RANGE: OnceLock<(usize, usize)> = OnceLock::new();
        *RANGE.get_or_init(|| {
            let mut length = 0;
            // SAFETY: a valid out pointer; null when there is no cache.
            let start = unsafe { _dyld_get_shared_cache_range(&mut length) } as usize;
            (start, start.saturating_add(length))
        })
    }

    /// (function, library path, line 0) for an address in the cache.
    pub(super) fn resolve(addr: usize) -> Option<(String, String, u32)> {
        let (start, end) = range();
        if !(start..end).contains(&addr) {
            return None;
        }
        // SAFETY: an all-zero Dl_info is valid; dladdr fills it.
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: any address may be looked up; a valid out pointer.
        if unsafe { libc::dladdr(addr as *const c_void, &mut info) } == 0 {
            return None;
        }
        // SAFETY: when non-null, dladdr's strings live as long as the image.
        let text = |s: *const libc::c_char| unsafe { CStr::from_ptr(s) }.to_bytes();
        let file = if info.dli_fname.is_null() {
            String::new()
        } else {
            String::from_utf8_lossy(text(info.dli_fname)).into_owned()
        };
        let function = if info.dli_sname.is_null() {
            let library = file.rsplit('/').next().unwrap_or_default();
            format!("{library}+0x{:x}", addr - info.dli_fbase as usize)
        } else {
            format!("{:#}", backtrace::SymbolName::new(text(info.dli_sname)))
        };
        Some((function, file, 0))
    }

    #[cfg(test)]
    mod tests {
        use super::super::Symbolizer;

        /// The cache's functions by their own names, at their entry and
        /// inside them, with the library they come from.
        #[test]
        fn system_library_functions_are_named_by_their_own_symbols() {
            let mut symbolizer = Symbolizer::default();
            for (addr, name) in [
                (libc::qsort as *const () as usize, "qsort"),
                (libc::clock_gettime as *const () as usize, "clock_gettime"),
                (libc::pthread_kill as *const () as usize, "pthread_kill"),
            ] {
                for addr in [addr, addr + 4] {
                    let frames = symbolizer.stack(&[addr], true);
                    assert_eq!(&*frames[0].function, name, "at {addr:#x}");
                    assert!(
                        frames[0].file.starts_with("/usr/lib/"),
                        "{:?}",
                        frames[0].file
                    );
                }
            }
        }
    }
}
