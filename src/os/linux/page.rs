//! `page` submodule.
#[allow(unused_imports)]
use super::*;

/// Cached kernel page size; `0` until the first successful detection.
pub(super) static PAGE_SIZE_CACHE: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Re-entrancy guard: `page_size` must never recurse through an
    /// allocation performed by its own detection path.
    pub(super) static IN_DETECT: Cell<bool> = const { Cell::new(false) };
}

/// Resets `IN_DETECT` even if detection panics.
pub(super) struct DetectGuard;

impl Drop for DetectGuard {
    fn drop(&mut self) {
        // `try_with`: never panic if TLS is already torn down.
        let _ = IN_DETECT.try_with(|f| f.set(false));
    }
}

/// Kernel page size (`AT_PAGESZ`), cached for the process lifetime.
///
/// `mmap` / `munmap` / `mprotect` / `madvise` require addresses and lengths
/// that are multiples of this value. The 4 KiB `OS_PAGE` above is only a
/// bookkeeping granule: on a 16 KiB or 64 KiB page kernel, a syscall rounded
/// to 4 KiB could clobber a live neighbour sharing that kernel page.
///
/// Detection uses raw `openat`/`read` syscalls and a stack buffer — never
/// `std::fs::read` or `Vec` — so it cannot re-enter this allocator.
pub(crate) fn page_size() -> usize {
    let cached = PAGE_SIZE_CACHE.load(Ordering::Acquire);
    if cached != 0 {
        return cached;
    }
    if IN_DETECT.with(|f| f.replace(true)) {
        return FALLBACK_PAGE;
    }
    let _guard = DetectGuard;
    if let Some(page) = detect_page_size() {
        PAGE_SIZE_CACHE.store(page, Ordering::Release);
        return page;
    }
    // Keep `PAGE_SIZE_CACHE` unset when detection failed transiently so a
    // signal interruption or startup sandbox race never pins 4096 forever.
    FALLBACK_PAGE
}

#[cfg(any(target_env = "gnu", target_env = "musl"))]
#[inline]
pub(super) fn getauxval_pagesz() -> Option<usize> {
    const AT_PAGESZ_ULONG: core::ffi::c_ulong = 6;
    extern "C" {
        fn getauxval(type_: core::ffi::c_ulong) -> core::ffi::c_ulong;
    }
    // SAFETY: libc's `getauxval(AT_PAGESZ)` reads the process auxiliary
    // vector directly from static loader state without allocating.
    let val = unsafe { getauxval(AT_PAGESZ_ULONG) } as usize;
    if val.is_power_of_two() && (4096..=65536).contains(&val) {
        Some(val)
    } else {
        None
    }
}

#[cfg(not(any(target_env = "gnu", target_env = "musl")))]
#[inline]
pub(super) fn getauxval_pagesz() -> Option<usize> {
    None
}

/// Parse `AT_PAGESZ` via `getauxval`, falling back to `/proc/self/auxv`.
pub(super) fn detect_page_size() -> Option<usize> {
    if let Some(val) = getauxval_pagesz() {
        return Some(val);
    }

    const O_RDONLY: usize = 0;
    const AT_FDCWD: usize = (-100isize) as usize;
    const AT_NULL: usize = 0;
    const AT_PAGESZ: usize = 6;
    const MAX_EINTR_RETRIES: usize = 16;

    let path = b"/proc/self/auxv\0";
    let mut fd = usize::MAX;
    for _ in 0..MAX_EINTR_RETRIES {
        // SAFETY: NUL-terminated path lives on this stack frame, `O_RDONLY`
        // and a zeroed mode are the documented `openat` arguments.
        let ret = unsafe {
            syscall6(
                sys::SYS_OPENAT,
                AT_FDCWD,
                path.as_ptr() as usize,
                O_RDONLY,
                0,
                0,
                0,
            )
        };
        if is_syscall_ok(ret) {
            fd = ret;
            break;
        }
        if !is_eintr(ret) {
            return None;
        }
    }
    if !is_syscall_ok(fd) {
        return None;
    }

    let mut buf = [0u8; 4096];
    let word = core::mem::size_of::<usize>();
    let pair = 2 * word;
    let mut have = 0usize;
    let mut eintr_left = MAX_EINTR_RETRIES;
    let result = loop {
        if have == buf.len() {
            break None;
        }
        // SAFETY: `buf[have..]` is writable for its whole length.
        let n = unsafe {
            syscall3(
                sys::SYS_READ,
                fd,
                buf[have..].as_mut_ptr() as usize,
                buf.len() - have,
            )
        };
        if !is_syscall_ok(n) {
            if is_eintr(n) && eintr_left > 0 {
                eintr_left -= 1;
                continue;
            }
            break None;
        }
        if n == 0 {
            break None;
        }
        have += n;
        let mut off = 0usize;
        let mut found = None;
        while off + pair <= have {
            let mut t_arr = [0u8; core::mem::size_of::<usize>()];
            let mut v_arr = [0u8; core::mem::size_of::<usize>()];
            t_arr.copy_from_slice(&buf[off..off + word]);
            v_arr.copy_from_slice(&buf[off + word..off + pair]);
            let a_type = usize::from_ne_bytes(t_arr);
            let a_val = usize::from_ne_bytes(v_arr);
            off += pair;
            if a_type == AT_NULL {
                break;
            }
            if a_type == AT_PAGESZ && a_val.is_power_of_two() && (4096..=65536).contains(&a_val) {
                found = Some(a_val);
                break;
            }
        }
        if found.is_some() {
            break found;
        }
        // Keep the trailing partial pair for the next read.
        have -= off;
        if have != 0 {
            buf.copy_within(off..off + have, 0);
        }
    };
    // SAFETY: closing the descriptor opened above; a close failure is
    // irrelevant to the detected value.
    let _ = unsafe { syscall3(sys::SYS_CLOSE, fd, 0, 0) };
    result
}

/// Byte span `[start, end)` that a page-rounded `MADV_DONTNEED` may cover
/// for the logical range `[ptr, ptr + len)`. Both bounds are kernel-page
/// aligned, so a shared edge page is excluded rather than clobbered.
#[inline]
pub(super) fn madvise_span(ptr: usize, len: usize) -> (usize, usize) {
    let p = page_size();
    (align_up(ptr, p), (ptr + len) & !(p - 1))
}

/// Issue `MADV_DONTNEED` for a span from [`madvise_span`]; returns bytes
/// actually advised (`0` if the syscall failed, e.g. `ENOMEM`).
#[inline]
pub(super) fn advise_span((start, end): (usize, usize)) -> usize {
    if end <= start {
        return 0;
    }
    // SAFETY: `start` is page-aligned, `end - start` is a whole number of
    // kernel pages, and both lie inside the mapped logical range.
    if unsafe { raw_madvise_dontneed(start as *mut u8, end - start) } {
        end - start
    } else {
        0
    }
}

/// Page-rounded `MADV_DONTNEED`; returns the number of bytes actually
/// advised (`0` on failure, so callers must not treat the range as clean).
#[inline]
pub(super) fn madvise_safe(ptr: usize, len: usize) -> usize {
    advise_span(madvise_span(ptr, len))
}
