//! OS virtual-memory backing for small 64 KiB pages and large allocations.
//!
//! On Linux (`x86_64` and `aarch64`, outside Miri unless `system-backing` is
//! enabled), `yimalloc` talks directly to the kernel via `mmap` / `munmap` /
//! `madvise(MADV_DONTNEED)` / `mremap` (and `mprotect` under `hardening`) using
//! inline syscalls — zero `libc` crate dependency and zero risk of `GlobalAlloc`
//! or `LD_PRELOAD` recursion. Syscall lengths/alignments are derived from the
//! runtime kernel page size (`AT_PAGESZ`) while 4 KiB remains the logical
//! bookkeeping granule, so 16 KiB / 64 KiB page kernels never clobber a live
//! neighbour sharing a kernel page.
//!
//! * **Small pages (`64 KiB`):** Sub-allocated from 2 MiB-aligned segments
//!   (`SmallSegmentPool`) with O(1) dirty/free cursors and immediate
//!   `MADV_DONTNEED` decommit above a warm cache (`64 * 64 KiB = 4 MiB`), avoiding
//!   glibc `posix_memalign` metadata overhead (~8 KiB/page). Sketch:
//!   `MetaVec` segment tables live inline up to 256 entries and release their
//!   external mapping once the table shrinks back into the inline array.
//! * **Large objects (`16 KiB ..= 1 MiB`, `align <= 4096`):** Backed by
//!   `LARGE_BINS_ARR` (12 per-bin buckets, 8 MiB per-bin and 48 MiB total warm
//!   cap) over 4 KiB-granular `LargeSegmentPool` segments (`2 MiB`, warm dirty
//!   cap `6144` granules = 24 MiB, up to `8` full-free segments retained as
//!   hysteresis), supporting in-place realloc and trailing decommit.
//! * **Huge objects (`1 ..= 8 MiB`, `align <= kernel page`):** Retained in the
//!   global `HugeCache` (48 slots / 56 MiB cap) with lazy 200 ms coarse decay
//!   driven by allocation activity and sampled timestamps (no background
//!   thread); allocations above 8 MiB (and hardening builds) use standalone
//!   `mmap` / `munmap` / `mremap`, with optional `PROT_NONE` guard pages under
//!   `hardening`.
//!
//! On OOM, `purge_cached_va_on_oom` releases `HugeCache`, `LARGE_BINS_ARR`,
//! fully empty large segments, and fully empty small segments before retrying
//! the failed mapping. On non-Linux targets, Miri, or `--features
//! system-backing`, every operation delegates cleanly to `std::alloc::System`.

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri),
    not(feature = "system-backing")
))]
mod imp {
    use crate::profiles::AllocPolicy;
    use crate::sync::{ForkMutex, ForkMutexGuard};
    use core::alloc::Layout;
    use core::arch::asm;
    use core::cell::Cell;
    use core::ptr::null_mut;
    #[cfg(not(feature = "hardening"))]
    use core::sync::atomic::AtomicBool;
    #[cfg(feature = "c-abi")]
    use core::sync::atomic::{AtomicPtr, AtomicU64};
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::thread_local;

    pub(crate) const PAGE_SIZE: usize = 64 * 1024;
    /// 4 KiB **logical granule** used for pool bookkeeping (`GRANULES_PER_SEG`,
    /// granule indexing, `uses_large_pool` policy). This is *not* the kernel
    /// page size: every syscall length or address alignment must be derived
    /// from [`page_size`], otherwise a partial `munmap` / `mprotect` /
    /// `madvise` on a 16 KiB or 64 KiB page kernel would clobber a live
    /// neighbour that shares the kernel page.
    const OS_PAGE: usize = 4096;
    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    const OS_PAGE_SHIFT: u32 = 12;
    const _: () = assert!(1usize << OS_PAGE_SHIFT == OS_PAGE);
    const SEG_SIZE: usize = 2 * 1024 * 1024; // 2 MiB
    #[cfg(feature = "c-abi")]
    const SEG_SHIFT: u32 = 21;
    const GRANULES_PER_SEG: usize = SEG_SIZE / OS_PAGE; // 512
    const BITMAP_WORDS: usize = GRANULES_PER_SEG / 64; // 8
    /// Slice 0 of every `SmallSeg` stores `[PageFull; 32]` out-of-line metadata;
    /// slices `1..32` (`SMALL_USER_MASK`) serve user 64 KiB pages with 0% header waste.
    const SMALL_USER_MASK: u32 = !1u32;
    /// Under `c-abi`, granule 0 of every `LargeSeg` stores `[AtomicU64; 512]`
    /// lock-free size/align metadata so `16 KiB..1 MiB` bypasses `LARGE_MAP`.
    const LARGE_META_GRANULES: usize = if cfg!(feature = "c-abi") { 1 } else { 0 };
    const SEG_TAG_UNKNOWN: u8 = 0;
    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) const SEG_TAG_SMALL: u8 = 1;
    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) const SEG_TAG_LARGE: u8 = 2;

    /// Global O(1) large-bucket cache parameters (`(16 KiB ..= 1 MiB]`).
    pub(crate) const LARGE_BINS: usize = 12;
    #[cfg(test)]
    const LARGE_BIN_MAX_BYTES: usize = <crate::Yimalloc as AllocPolicy>::LARGE_BIN_MAX_BYTES;
    #[cfg(test)]
    const LARGE_BIN_PER_BIN_BYTES: usize =
        <crate::Yimalloc as AllocPolicy>::LARGE_BIN_PER_BIN_BYTES;
    const LARGE_POOL_MAX: usize = 1024 * 1024;
    /// Cached `(1 MiB ..= 8 MiB]` extent retention with 200 ms lazy decay.
    #[cfg(not(feature = "hardening"))]
    const HUGE_CACHE_MAX_SIZE: usize = 8 * 1024 * 1024;
    #[cfg(not(feature = "hardening"))]
    const HUGE_CACHE_SLOTS: usize = 48;

    /// Small-page slice dirty retention cap (`64 * 64 KiB = 4 MiB`).
    #[cfg(test)]
    #[allow(dead_code)]
    const MAX_WARM_SMALL_SLICES: usize = <crate::Yimalloc as AllocPolicy>::MAX_WARM_SMALL_SLICES;
    /// Large-pool segment dirty retention cap (`6144 * 4 KiB = 24 MiB`).
    #[cfg(test)]
    const MAX_WARM_LARGE_GRANULES: usize =
        <crate::Yimalloc as AllocPolicy>::MAX_WARM_LARGE_GRANULES;
    /// Retained full-free 2 MiB segments inside `LARGE_POOL` (drained on `purge()` / OOM).
    const MAX_EMPTY_LARGE_SEGS: usize = 8;

    /// Safe assumption when `AT_PAGESZ` cannot be read: 4 KiB is a divisor of
    /// every kernel page size Linux supports, so rounding to it never splits a
    /// live kernel page (it can only make a syscall range too small).
    const FALLBACK_PAGE: usize = 4096;

    /// Cached kernel page size; `0` until the first successful detection.
    static PAGE_SIZE_CACHE: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        /// Re-entrancy guard: `page_size` must never recurse through an
        /// allocation performed by its own detection path.
        static IN_DETECT: Cell<bool> = const { Cell::new(false) };
    }

    /// Resets `IN_DETECT` even if detection panics.
    struct DetectGuard;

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
    fn getauxval_pagesz() -> Option<usize> {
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
    fn getauxval_pagesz() -> Option<usize> {
        None
    }

    /// Parse `AT_PAGESZ` via `getauxval`, falling back to `/proc/self/auxv`.
    fn detect_page_size() -> Option<usize> {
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
                if a_type == AT_PAGESZ && a_val.is_power_of_two() && (4096..=65536).contains(&a_val)
                {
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
    fn madvise_span(ptr: usize, len: usize) -> (usize, usize) {
        let p = page_size();
        (align_up(ptr, p), (ptr + len) & !(p - 1))
    }

    /// Issue `MADV_DONTNEED` for a span from [`madvise_span`]; returns bytes
    /// actually advised (`0` if the syscall failed, e.g. `ENOMEM`).
    #[inline]
    fn advise_span((start, end): (usize, usize)) -> usize {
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
    fn madvise_safe(ptr: usize, len: usize) -> usize {
        advise_span(madvise_span(ptr, len))
    }

    /// 2-level (48-bit) + 3-level (`LA57` 57-bit) lazy radix map: 16 KiB static
    /// L1 directory (`SEG_ROOT_LEN = 2048`), with 16 KiB leaves each covering
    /// `65,536` 2 MiB segments (`128 GiB` VA) x 2 bits/segment (`00` unknown,
    /// `01` small, `10` large). Only 16 KiB per touched 128 GiB arena is mapped.
    #[cfg(feature = "c-abi")]
    const SEG_RADIX_LEAF_SEGS: usize = 1usize << 16;
    #[cfg(feature = "c-abi")]
    const SEG_RADIX_LEAF_WORDS: usize = SEG_RADIX_LEAF_SEGS / 32;
    #[cfg(feature = "c-abi")]
    const SEG_RADIX_LEAF_BYTES: usize = SEG_RADIX_LEAF_WORDS * 8;
    #[cfg(feature = "c-abi")]
    const SEG_ROOT_LEN: usize = 1usize << (48 - SEG_SHIFT - 16); // 2048
    #[cfg(feature = "c-abi")]
    const SEG_HIGH_SLOTS: usize = 1usize << (57 - 48); // 512 LA57 slices

    #[cfg_attr(not(feature = "hardening"), allow(dead_code))]
    const PROT_NONE: usize = 0;
    const PROT_READ: usize = 1;
    const PROT_WRITE: usize = 2;
    const MAP_PRIVATE: usize = 2;
    const MAP_ANONYMOUS: usize = 32;
    const MAP_NORESERVE: usize = 0x4000;
    const MADV_DONTNEED: usize = 4;
    /// Refuse transparent huge pages for a mapping (Linux `MADV_NOHUGEPAGE`).
    const MADV_NOHUGEPAGE: usize = 15;
    const MREMAP_MAYMOVE: usize = 1;

    #[cfg(target_arch = "x86_64")]
    mod sys {
        pub(super) const SYS_READ: usize = 0;
        pub(super) const SYS_CLOSE: usize = 3;
        pub(super) const SYS_OPENAT: usize = 257;
        pub(super) const SYS_MMAP: usize = 9;
        pub(super) const SYS_MPROTECT: usize = 10;
        pub(super) const SYS_MUNMAP: usize = 11;
        pub(super) const SYS_MREMAP: usize = 25;
        pub(super) const SYS_MADVISE: usize = 28;
        pub(super) const SYS_GETRANDOM: usize = 318;
        #[cfg_attr(feature = "hardening", allow(dead_code))]
        pub(super) const SYS_CLOCK_GETTIME: usize = 228;
    }

    #[cfg(target_arch = "aarch64")]
    mod sys {
        pub(super) const SYS_READ: usize = 63;
        pub(super) const SYS_CLOSE: usize = 57;
        pub(super) const SYS_OPENAT: usize = 56;
        pub(super) const SYS_MMAP: usize = 222;
        pub(super) const SYS_MPROTECT: usize = 226;
        pub(super) const SYS_MUNMAP: usize = 215;
        pub(super) const SYS_MREMAP: usize = 216;
        pub(super) const SYS_MADVISE: usize = 233;
        pub(super) const SYS_GETRANDOM: usize = 278;
        #[cfg_attr(feature = "hardening", allow(dead_code))]
        pub(super) const SYS_CLOCK_GETTIME: usize = 113;
    }
    #[cfg_attr(feature = "hardening", allow(dead_code))]
    const CLOCK_MONOTONIC_COARSE: usize = 6;

    #[inline(always)]
    unsafe fn syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> usize {
        let ret: usize;
        #[cfg(target_arch = "x86_64")]
        // SAFETY: caller upholds Linux x86_64 syscall contract.
        unsafe {
            asm!(
                "syscall",
                in("rax") nr,
                in("rdi") a0,
                in("rsi") a1,
                in("rdx") a2,
                lateout("rax") ret,
                out("rcx") _,
                out("r11") _,
                options(nostack),
            );
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: caller upholds Linux aarch64 syscall contract.
        unsafe {
            asm!(
                "svc #0",
                in("x8") nr,
                in("x0") a0,
                in("x1") a1,
                in("x2") a2,
                lateout("x0") ret,
                options(nostack),
            );
        }
        ret
    }

    #[inline(always)]
    unsafe fn syscall5(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> usize {
        let ret: usize;
        #[cfg(target_arch = "x86_64")]
        // SAFETY: caller upholds Linux x86_64 syscall contract.
        unsafe {
            asm!(
                "syscall",
                in("rax") nr,
                in("rdi") a0,
                in("rsi") a1,
                in("rdx") a2,
                in("r10") a3,
                in("r8") a4,
                lateout("rax") ret,
                out("rcx") _,
                out("r11") _,
                options(nostack),
            );
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: caller upholds Linux aarch64 syscall contract.
        unsafe {
            asm!(
                "svc #0",
                in("x8") nr,
                in("x0") a0,
                in("x1") a1,
                in("x2") a2,
                in("x3") a3,
                in("x4") a4,
                lateout("x0") ret,
                options(nostack),
            );
        }
        ret
    }

    #[inline(always)]
    unsafe fn syscall6(
        nr: usize,
        a0: usize,
        a1: usize,
        a2: usize,
        a3: usize,
        a4: usize,
        a5: usize,
    ) -> usize {
        let ret: usize;
        #[cfg(target_arch = "x86_64")]
        // SAFETY: caller upholds Linux x86_64 syscall contract.
        unsafe {
            asm!(
                "syscall",
                in("rax") nr,
                in("rdi") a0,
                in("rsi") a1,
                in("rdx") a2,
                in("r10") a3,
                in("r8") a4,
                in("r9") a5,
                lateout("rax") ret,
                out("rcx") _,
                out("r11") _,
                options(nostack),
            );
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: caller upholds Linux aarch64 syscall contract.
        unsafe {
            asm!(
                "svc #0",
                in("x8") nr,
                in("x0") a0,
                in("x1") a1,
                in("x2") a2,
                in("x3") a3,
                in("x4") a4,
                in("x5") a5,
                lateout("x0") ret,
                options(nostack),
            );
        }
        ret
    }

    #[inline(always)]
    fn is_syscall_ok(ret: usize) -> bool {
        // Linux reports -errno as a value in the last 4095 bytes of the address
        // space; this is the MAX_ERRNO band, not a page size.
        ret <= (usize::MAX - 4096)
    }

    #[inline(always)]
    fn is_eintr(ret: usize) -> bool {
        ret == (-4isize) as usize
    }

    #[cfg(test)]
    static TEST_FAIL_MMAP: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    #[cfg(test)]
    static TEST_FAIL_MADVISE: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    #[cfg(test)]
    static TEST_FAIL_MPROTECT: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    #[inline]
    unsafe fn raw_mmap_flags(len: usize, extra_flags: usize) -> *mut u8 {
        if len == 0 {
            return null_mut();
        }
        #[cfg(test)]
        if TEST_FAIL_MMAP.load(Ordering::Relaxed) {
            return null_mut();
        }
        let ret = unsafe {
            syscall6(
                sys::SYS_MMAP,
                0,
                len,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | extra_flags,
                usize::MAX, // -1 fd
                0,
            )
        };
        if is_syscall_ok(ret) {
            ret as *mut u8
        } else {
            null_mut()
        }
    }

    #[inline]
    pub(crate) unsafe fn raw_mmap(len: usize) -> *mut u8 {
        unsafe { raw_mmap_flags(len, 0) }
    }

    #[inline]
    pub(crate) unsafe fn raw_mmap_noreserve(len: usize) -> *mut u8 {
        unsafe { raw_mmap_flags(len, MAP_NORESERVE) }
    }

    #[inline]
    pub(crate) unsafe fn raw_munmap(ptr: *mut u8, len: usize) {
        if !ptr.is_null() && len != 0 {
            let _ = unsafe { syscall3(sys::SYS_MUNMAP, ptr as usize, len, 0) };
        }
    }

    /// `MADV_DONTNEED`; `false` on failure (the range keeps its backing).
    #[inline]
    unsafe fn raw_madvise_dontneed(ptr: *mut u8, len: usize) -> bool {
        if ptr.is_null() || len == 0 {
            return false;
        }
        #[cfg(test)]
        if TEST_FAIL_MADVISE.load(Ordering::Relaxed) {
            return false;
        }
        let ret = unsafe { syscall3(sys::SYS_MADVISE, ptr as usize, len, MADV_DONTNEED) };
        is_syscall_ok(ret)
    }

    /// Compile-time switch for [`advise_nohugepage`] (set to `false` to opt
    /// back into THP for pool mappings).
    const ADVISE_NOHUGEPAGE: bool = true;

    /// Best-effort `MADV_NOHUGEPAGE` for a freshly mapped pool segment
    /// (`SmallSeg`, `LargeSeg`, or a `c-abi` `LARGE_MAP` chunk).
    ///
    /// Trade-off: THP can back a whole 2 MiB pool segment with one 2 MiB page
    /// as soon as a single 64 KiB slice is touched, pinning far more resident
    /// memory than the workload allocated (idle-RSS bloat). Refusing THP costs
    /// TLB coverage on large, densely-used heaps. Failures (unsupported
    /// advice, older kernels) are ignored: this is only a hint and the mapping
    /// remains valid.
    #[inline]
    fn advise_nohugepage(ptr: *mut u8, len: usize) {
        if !ADVISE_NOHUGEPAGE || ptr.is_null() || len == 0 {
            return;
        }
        // SAFETY: callers pass a mapped, kernel-page-aligned span; an
        // unsupported advice fails with EINVAL and is deliberately ignored.
        let _ = unsafe { syscall3(sys::SYS_MADVISE, ptr as usize, len, MADV_NOHUGEPAGE) };
    }

    /// Kernel CSPRNG sample used to seed the `hardening` freelist cookie.
    ///
    /// `None` when the syscall is unavailable (pre-3.17 kernels, seccomp
    /// filters) so callers can mix whatever other entropy they have instead of
    /// failing hardening entirely.
    #[cfg_attr(not(feature = "hardening-light"), allow(dead_code))]
    pub(crate) fn random_seed() -> Option<u64> {
        let mut out: u64 = 0;
        // SAFETY: `out` is a valid, aligned, writable 8-byte buffer and the
        // kernel writes at most `8` bytes into it.
        let ret = unsafe { syscall3(sys::SYS_GETRANDOM, &mut out as *mut u64 as usize, 8, 0) };
        if ret == 8 {
            Some(out)
        } else {
            None
        }
    }

    #[cfg_attr(not(feature = "hardening"), allow(dead_code))]
    #[inline]
    unsafe fn raw_mprotect(ptr: *mut u8, len: usize, prot: usize) -> bool {
        #[cfg(test)]
        if TEST_FAIL_MPROTECT.load(Ordering::Relaxed) {
            return false;
        }
        let ret = unsafe { syscall3(sys::SYS_MPROTECT, ptr as usize, len, prot) };
        is_syscall_ok(ret)
    }

    #[inline]
    unsafe fn raw_mremap(ptr: *mut u8, old_len: usize, new_len: usize, may_move: bool) -> *mut u8 {
        let flags = if may_move { MREMAP_MAYMOVE } else { 0 };
        let ret = unsafe { syscall5(sys::SYS_MREMAP, ptr as usize, old_len, new_len, flags, 0) };
        if is_syscall_ok(ret) {
            ret as *mut u8
        } else {
            null_mut()
        }
    }

    #[inline]
    const fn align_up(v: usize, align: usize) -> usize {
        (v + align - 1) & !(align - 1)
    }

    unsafe fn raw_mmap_aligned(size: usize, align: usize) -> *mut u8 {
        let page = page_size();
        let size = align_up(size, page);
        let align = align.max(page);
        if align <= page {
            return unsafe { raw_mmap(size) };
        }
        let extra = match align.checked_sub(page) {
            Some(e) => e,
            None => return null_mut(),
        };
        let total = match size.checked_add(extra) {
            Some(t) => t,
            None => return null_mut(),
        };
        let base = unsafe { raw_mmap(total) };
        if base.is_null() {
            return null_mut();
        }
        let addr = base as usize;
        let aligned = align_up(addr, align);
        let prefix = aligned - addr;
        let suffix = (addr + total) - (aligned + size);
        if prefix != 0 {
            unsafe { raw_munmap(base, prefix) };
        }
        if suffix != 0 {
            unsafe { raw_munmap((aligned + size) as *mut u8, suffix) };
        }
        aligned as *mut u8
    }

    fn lock<T>(m: &ForkMutex<T>) -> ForkMutexGuard<'_, T> {
        m.lock()
    }

    // --------------------------------------------------- lock-free 2 MiB segment radix bitmap (`c-abi`)

    /// Static L1 directory for 48-bit VA (`2048 * 65536` segments x 2 MiB = 256 TiB),
    /// occupying 16 KiB in `.bss` with zero startup `mmap`. Each populated 128 GiB
    /// region lazily faults a single 16 KiB leaf.
    #[cfg(feature = "c-abi")]
    static SEG_ROOT_LOW: [AtomicPtr<AtomicU64>; SEG_ROOT_LEN] =
        [const { AtomicPtr::new(null_mut()) }; SEG_ROOT_LEN];
    /// Sparse upper directory extending coverage to 57-bit Linux VA (`LA57`).
    #[cfg(feature = "c-abi")]
    static SEG_ROOT_HIGH: [AtomicPtr<AtomicPtr<AtomicU64>>; SEG_HIGH_SLOTS] =
        [const { AtomicPtr::new(null_mut()) }; SEG_HIGH_SLOTS];
    #[cfg(feature = "c-abi")]
    static SEG_BITMAP_INIT_LOCK: ForkMutex<()> = ForkMutex::new(());

    #[cfg(feature = "c-abi")]
    #[inline(always)]
    fn radix_leaf_get(idx: usize) -> *const AtomicU64 {
        let top = idx >> 16;
        if top < SEG_ROOT_LEN {
            return SEG_ROOT_LOW[top].load(Ordering::Acquire);
        }
        let hi = top >> 11;
        if hi >= SEG_HIGH_SLOTS {
            return null_mut();
        }
        let dir = SEG_ROOT_HIGH[hi].load(Ordering::Acquire);
        if dir.is_null() {
            return null_mut();
        }
        let lo = top & (SEG_ROOT_LEN - 1);
        // SAFETY: `dir` holds `SEG_ROOT_LEN` initialized `AtomicPtr` slots.
        unsafe { (&*dir.add(lo)).load(Ordering::Acquire) }
    }

    #[cfg(feature = "c-abi")]
    fn alloc_zeroed_radix_table(bytes: usize) -> *mut u8 {
        let sz = align_up(bytes, page_size());
        let raw = unsafe { raw_mmap(sz) };
        if !raw.is_null() {
            advise_nohugepage(raw, sz);
        }
        raw
    }

    #[cfg(feature = "c-abi")]
    fn radix_leaf_get_or_alloc(idx: usize) -> *const AtomicU64 {
        let existing = radix_leaf_get(idx);
        if !existing.is_null() {
            return existing;
        }
        let top = idx >> 16;
        let hi = top >> 11;
        if hi >= SEG_HIGH_SLOTS {
            return null_mut();
        }
        let _g = lock(&SEG_BITMAP_INIT_LOCK);
        let slot: &AtomicPtr<AtomicU64> = if top < SEG_ROOT_LEN {
            &SEG_ROOT_LOW[top]
        } else {
            let mut dir = SEG_ROOT_HIGH[hi].load(Ordering::Relaxed);
            if dir.is_null() {
                let raw_dir =
                    alloc_zeroed_radix_table(SEG_ROOT_LEN * core::mem::size_of::<usize>());
                if raw_dir.is_null() {
                    return null_mut();
                }
                dir = raw_dir as *mut AtomicPtr<AtomicU64>;
                SEG_ROOT_HIGH[hi].store(dir, Ordering::Release);
            }
            let lo = top & (SEG_ROOT_LEN - 1);
            // SAFETY: `dir` has `SEG_ROOT_LEN` zeroed `AtomicPtr` slots.
            unsafe { &*dir.add(lo) }
        };
        let leaf = slot.load(Ordering::Relaxed);
        if !leaf.is_null() {
            return leaf;
        }
        let raw_leaf = alloc_zeroed_radix_table(SEG_RADIX_LEAF_BYTES);
        if raw_leaf.is_null() {
            return null_mut();
        }
        let mem = raw_leaf as *mut AtomicU64;
        slot.store(mem, Ordering::Release);
        mem
    }

    #[inline]
    fn set_seg_bitmap(seg_base: usize, tag: u8) -> bool {
        #[cfg(feature = "c-abi")]
        {
            let idx = seg_base >> SEG_SHIFT;
            let leaf = if tag == SEG_TAG_UNKNOWN {
                let p = radix_leaf_get(idx);
                if p.is_null() {
                    return true;
                }
                p
            } else {
                let p = radix_leaf_get_or_alloc(idx);
                if p.is_null() {
                    return false;
                }
                p
            };
            let sub = idx & (SEG_RADIX_LEAF_SEGS - 1);
            let word_idx = sub >> 5;
            let shift = (sub & 31) << 1;
            let mask = 3u64 << shift;
            let bits = (u64::from(tag) & 3) << shift;
            // SAFETY: `word_idx < SEG_RADIX_LEAF_WORDS`, mapped for the process lifetime.
            let word = unsafe { &*leaf.add(word_idx) };
            let mut cur = word.load(Ordering::Relaxed);
            loop {
                let next = (cur & !mask) | bits;
                match word.compare_exchange_weak(cur, next, Ordering::Release, Ordering::Relaxed) {
                    Ok(_) => return true,
                    Err(actual) => cur = actual,
                }
            }
        }
        #[cfg(not(feature = "c-abi"))]
        {
            let _ = (seg_base, tag);
            true
        }
    }

    #[cfg(feature = "c-abi")]
    #[inline(always)]
    pub(crate) fn seg_bitmap_tag(ptr: usize) -> u8 {
        let idx = ptr >> SEG_SHIFT;
        let leaf = radix_leaf_get(idx);
        if leaf.is_null() {
            return SEG_TAG_UNKNOWN;
        }
        let sub = idx & (SEG_RADIX_LEAF_SEGS - 1);
        let word_idx = sub >> 5;
        let shift = (sub & 31) << 1;
        // SAFETY: `word_idx < SEG_RADIX_LEAF_WORDS`.
        let w = unsafe { (&*leaf.add(word_idx)).load(Ordering::Acquire) };
        ((w >> shift) & 3) as u8
    }

    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn seg_bitmap_contains_small_page(ptr: usize) -> bool {
        #[cfg(feature = "c-abi")]
        {
            seg_bitmap_tag(ptr) == SEG_TAG_SMALL
        }
        #[cfg(not(feature = "c-abi"))]
        {
            let _ = ptr;
            false
        }
    }

    #[cfg(feature = "c-abi")]
    #[inline(always)]
    fn large_seg_slot(addr: usize) -> Option<&'static AtomicU64> {
        let seg_base = addr & !(SEG_SIZE - 1);
        let offset = addr - seg_base;
        if offset < LARGE_META_GRANULES * OS_PAGE || (offset & (OS_PAGE - 1)) != 0 {
            return None;
        }
        let granule = offset >> OS_PAGE_SHIFT;
        debug_assert!(granule < GRANULES_PER_SEG);
        // SAFETY: caller verified `SEG_TAG_LARGE` in `SEG_BITMAP` so `seg_base` is a live
        // 2 MiB `LargeSeg` whose granule 0 stores `[AtomicU64; GRANULES_PER_SEG]`.
        Some(unsafe { &*(seg_base as *const AtomicU64).add(granule) })
    }

    #[cfg(feature = "c-abi")]
    #[inline]
    pub(crate) unsafe fn large_seg_set_meta(addr: usize, req_size: usize, align: usize) {
        if let Some(slot) = large_seg_slot(addr) {
            let align_shift = align.max(1).trailing_zeros() as u64;
            let packed = (req_size as u64) | (align_shift << 32);
            slot.store(packed, Ordering::Release);
        }
    }

    #[cfg(feature = "c-abi")]
    #[inline]
    pub(crate) unsafe fn large_seg_lookup_meta(addr: usize) -> Option<(usize, usize)> {
        let slot = large_seg_slot(addr)?;
        let v = slot.load(Ordering::Acquire);
        if v == 0 {
            return None;
        }
        let req_size = (v & 0xFFFF_FFFF) as usize;
        let align = 1usize << ((v >> 32) & 0x3F);
        Some((req_size, align))
    }

    #[cfg(feature = "c-abi")]
    #[inline]
    pub(crate) unsafe fn large_seg_usable_size(addr: usize) -> Option<usize> {
        let (req_size, _) = unsafe { large_seg_lookup_meta(addr)? };
        Some(canonical_large_size(req_size))
    }

    #[cfg(feature = "c-abi")]
    #[inline]
    pub(crate) unsafe fn large_seg_take_meta(addr: usize) -> Option<(usize, usize)> {
        let slot = large_seg_slot(addr)?;
        let v = slot.swap(0, Ordering::AcqRel);
        if v == 0 {
            return None;
        }
        let req_size = (v & 0xFFFF_FFFF) as usize;
        let align = 1usize << ((v >> 32) & 0x3F);
        Some((req_size, align))
    }

    // --------------------------------------------------- growable mmap metadata array

    struct MetaVec<T: Copy> {
        inline: [T; 256],
        extra: *mut T,
        extra_cap: usize,
        len: usize,
    }

    impl<T: Copy> MetaVec<T> {
        const fn new(zero: T) -> Self {
            Self {
                inline: [zero; 256],
                extra: null_mut(),
                extra_cap: 0,
                len: 0,
            }
        }

        #[inline]
        fn get(&self, i: usize) -> &T {
            if i < 256 {
                &self.inline[i]
            } else {
                // SAFETY: `i < self.len <= 256 + self.extra_cap`.
                unsafe { &*self.extra.add(i - 256) }
            }
        }

        #[inline]
        fn get_mut(&mut self, i: usize) -> &mut T {
            if i < 256 {
                &mut self.inline[i]
            } else {
                // SAFETY: `i < self.len <= 256 + self.extra_cap`.
                unsafe { &mut *self.extra.add(i - 256) }
            }
        }

        /// Raw pointer to slot `i` (same split as [`get`](Self::get)).
        ///
        /// `inline` and `extra` are **separate allocations**: a bulk copy must
        /// never straddle index 256, so callers split at that boundary.
        #[inline]
        fn ptr_at(&self, i: usize) -> *const T {
            if i < 256 {
                self.inline.as_ptr().wrapping_add(i)
            } else {
                // SAFETY-free offset: `i < self.len <= 256 + self.extra_cap`.
                unsafe { self.extra.add(i - 256) as *const T }
            }
        }

        /// Raw mutable pointer to slot `i` (same split as [`get_mut`](Self::get_mut)).
        ///
        /// Like [`ptr_at`](Self::ptr_at), valid only within one allocation.
        #[inline]
        fn ptr_at_mut(&mut self, i: usize) -> *mut T {
            if i < 256 {
                self.inline.as_mut_ptr().wrapping_add(i)
            } else {
                // SAFETY: `i < self.len <= 256 + self.extra_cap`.
                unsafe { self.extra.add(i - 256) }
            }
        }

        fn push(&mut self, val: T) -> Option<usize> {
            let idx = self.len;
            if idx < 256 {
                self.inline[idx] = val;
                self.len = idx + 1;
                return Some(idx);
            }
            let ext_idx = idx - 256;
            if ext_idx == self.extra_cap {
                // `extra_cap` was derived from a page-rounded `new_bytes`, so
                // rounding the capacity-derived length recovers the exact
                // mapping length `mremap` was given.
                let old_bytes = align_up(self.extra_cap * core::mem::size_of::<T>(), page_size());
                let new_cap = if self.extra_cap == 0 {
                    1024
                } else {
                    self.extra_cap * 2
                };
                // Mapping length (not logical bookkeeping): round to the
                // kernel page size, matching `raw_mremap`'s `old_bytes` above.
                let new_bytes = align_up(new_cap * core::mem::size_of::<T>(), page_size());
                let actual_cap = new_bytes / core::mem::size_of::<T>();
                let new_mem = if self.extra.is_null() {
                    unsafe { raw_mmap_noreserve(new_bytes) }
                } else {
                    unsafe { raw_mremap(self.extra as *mut u8, old_bytes, new_bytes, true) }
                };
                if new_mem.is_null() {
                    return None;
                }
                advise_nohugepage(new_mem, new_bytes);
                self.extra = new_mem as *mut T;
                self.extra_cap = actual_cap;
            }
            // SAFETY: `ext_idx < self.extra_cap`.
            unsafe { self.extra.add(ext_idx).write(val) };
            self.len = idx + 1;
            Some(idx)
        }

        /// Insert `val` at `i`, shifting the tail right. `i <= self.len`.
        fn insert_at(&mut self, i: usize, val: T) -> bool {
            debug_assert!(i <= self.len);
            // Grow first so a failed allocation leaves the vector untouched.
            if self.push(val).is_none() {
                return false;
            }
            // `push` wrote `val` at `len - 1`, so slots `[i, len - 1)` move right
            // by one. `inline` and `extra` are SEPARATE allocations, so a single
            // bulk copy would run off the end of `inline` through the
            // `extra`/`extra_cap`/`len` fields; the move is split at index 256.
            let last = self.len - 1;
            // 1) High side first: the `extra` portion shifts up within `extra`.
            if last > 256 {
                let s = i.max(256);
                if s < last {
                    unsafe {
                        core::ptr::copy(self.ptr_at(s), self.ptr_at_mut(s + 1), last - s);
                    }
                }
            }
            // 2) Boundary handoff: old `inline[255]` becomes `extra[0]`. Read it
            // before the inline shift overwrites slot 255, and write it after
            // the extra shift above has freed `extra[0]`.
            if i <= 255 && last >= 256 {
                let boundary = self.inline[255];
                // SAFETY: `last >= 256` means `extra` holds at least one slot.
                unsafe { self.extra.write(boundary) };
            }
            // 3) Inline portion shifts up; destinations stay <= 255.
            let inline_hi = last.min(255);
            if i < inline_hi {
                unsafe {
                    core::ptr::copy(self.ptr_at(i), self.ptr_at_mut(i + 1), inline_hi - i);
                }
            }
            *self.get_mut(i) = val;
            true
        }

        /// Remove `i`, shifting the tail left so index order is preserved.
        fn remove(&mut self, i: usize) -> T {
            let removed = *self.get(i);
            let last = self.len - 1;
            // Slots `(i, last]` move left by one, split at index 256 because
            // `inline` and `extra` are separate allocations.
            // 1) Low side first: the inline portion shifts down within `inline`.
            let inline_hi = last.min(255);
            if i < inline_hi {
                unsafe {
                    core::ptr::copy(self.ptr_at(i + 1), self.ptr_at_mut(i), inline_hi - i);
                }
            }
            // 2) Boundary handoff: `extra[0]` becomes `inline[255]`. Read it
            // before the extra shift below overwrites `extra[0]`.
            if i <= 255 && last >= 256 {
                // SAFETY: `last >= 256` means `extra` holds at least one slot.
                let boundary = unsafe { self.extra.read() };
                self.inline[255] = boundary;
            }
            // 3) Extra portion shifts down within `extra`.
            if last > 256 {
                let s = i.max(256);
                if s < last {
                    unsafe {
                        core::ptr::copy(self.ptr_at(s + 1), self.ptr_at_mut(s), last - s);
                    }
                }
            }
            self.len = last;
            // Drop the external mapping once the inline array can hold every
            // live element again, so a one-off segment burst does not pin its
            // metadata mapping for the process lifetime.
            if last <= 256 && !self.extra.is_null() {
                let bytes = align_up(self.extra_cap * core::mem::size_of::<T>(), page_size());
                // SAFETY: `extra` was mapped by `raw_mmap_noreserve`/`raw_mremap`
                // with exactly this page-rounded length and no live element
                // remains in it (`last <= 256`).
                unsafe { raw_munmap(self.extra as *mut u8, bytes) };
                self.extra = null_mut();
                self.extra_cap = 0;
            }
            removed
        }
    }

    #[cfg(test)]
    mod meta_vec_tests {
        use super::MetaVec;

        fn contents(v: &MetaVec<usize>) -> Vec<usize> {
            (0..v.len).map(|i| *v.get(i)).collect()
        }

        /// `inline` and `extra` are separate allocations, so a shift that
        /// crosses index 256 must be split at the boundary. A single bulk copy
        /// would run off `inline` through the `extra`/`extra_cap`/`len` fields
        /// and corrupt the table; this test fails on that version.
        #[test]
        fn removing_below_inline_boundary_releases_extra_mapping() {
            let mut v: MetaVec<usize> = MetaVec::new(0);
            for i in 0..400usize {
                assert_eq!(v.push(i), Some(i));
            }
            assert!(!v.extra.is_null());
            for _ in 0..200usize {
                let last = v.len - 1;
                assert_eq!(v.remove(last), last);
            }
            assert!(
                v.extra.is_null(),
                "extra mapping retained after shrink to inline"
            );
            assert_eq!(v.extra_cap, 0);
            assert_eq!(v.len, 200);
            // Must be able to grow across the boundary again after release.
            for i in 200..500usize {
                assert_eq!(v.push(i), Some(i));
            }
            assert_eq!(
                (0..500).map(|i| *v.get(i)).collect::<Vec<_>>(),
                (0..500).collect::<Vec<_>>()
            );
        }

        #[test]
        fn shifts_across_inline_extra_boundary_preserve_order() {
            let mut v: MetaVec<usize> = MetaVec::new(0);
            let mut model: Vec<usize> = Vec::new();
            for i in 0..300usize {
                assert_eq!(v.push(i), Some(i));
                model.push(i);
            }
            assert_eq!(v.len, 300);

            // Below the boundary (inline -> extra handoff), at the very front,
            // and on both exact boundary slots.
            assert!(v.insert_at(5, 1005));
            model.insert(5, 1005);
            assert!(v.insert_at(0, 2005));
            model.insert(0, 2005);
            assert!(v.insert_at(255, 1255));
            model.insert(255, 1255);
            assert!(v.insert_at(256, 1256));
            model.insert(256, 1256);

            // Removals below, at, and above the boundary.
            assert_eq!(v.remove(3), model.remove(3));
            assert_eq!(v.remove(256), model.remove(256));
            assert_eq!(v.remove(258), model.remove(258));
            assert_eq!(v.len, model.len());
            assert_eq!(
                contents(&v),
                model,
                "order corrupted across the 256 boundary"
            );

            let mut sorted = model.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(sorted.len(), model.len(), "duplicate or dropped element");
        }
    }

    // --------------------------------------------------- SmallSegmentPool (32 x 64 KiB slices)

    #[derive(Clone, Copy)]
    struct SmallSeg {
        base: usize,
        free_mask: u32,
        dirty_mask: u32,
    }

    impl SmallSeg {
        const EMPTY: Self = Self {
            base: 0,
            free_mask: 0,
            dirty_mask: 0,
        };
    }

    struct SmallPool {
        segs: MetaVec<SmallSeg>,
        warm_dirty: usize,
        avail_hint: usize,
    }

    unsafe impl Send for SmallPool {}

    static SMALL_POOL: ForkMutex<SmallPool> = ForkMutex::new(SmallPool {
        segs: MetaVec::new(SmallSeg::EMPTY),
        warm_dirty: 0,
        avail_hint: 0,
    });

    /// Binary search over segments sorted by `base`.
    ///
    /// `segs` is kept in ascending `base` order (`insert_at` / `remove`), so a
    /// free only costs O(log n) instead of scanning every live segment. The old
    /// linear scan made page frees O(n) and dominated large heaps.
    fn find_small_seg(pool: &SmallPool, seg_base: usize) -> Option<usize> {
        let mut lo = 0usize;
        let mut hi = pool.segs.len;
        while lo < hi {
            let mid = (lo + hi) / 2;
            match pool.segs.get(mid).base.cmp(&seg_base) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    /// Position at which a segment with `base` must be inserted to keep `segs`
    /// sorted (also the position of an existing equal base).
    fn small_insert_pos(pool: &SmallPool, base: usize) -> usize {
        let mut lo = 0usize;
        let mut hi = pool.segs.len;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if pool.segs.get(mid).base < base {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    pub(crate) fn alloc_small_page_for<P: AllocPolicy>() -> *mut u8 {
        #[cfg(feature = "profile")]
        crate::profile::note_small_page_alloc();
        maybe_decay_huge_cache::<P>();
        let mut pool = lock(&SMALL_POOL);
        let len = pool.segs.len;
        // 1) Prefer already-faulted dirty free slice (0 page faults, 0 syscalls).
        if pool.warm_dirty > 0 && len > 0 {
            let start = pool.avail_hint % len;
            for offset in 0..len {
                let i = (start + offset) % len;
                let seg = pool.segs.get_mut(i);
                let dirty = seg.free_mask & seg.dirty_mask;
                if dirty != 0 {
                    let slice = dirty.trailing_zeros() as usize;
                    let bit = 1u32 << slice;
                    seg.free_mask &= !bit;
                    seg.dirty_mask &= !bit;
                    let base = seg.base;
                    pool.warm_dirty -= 1;
                    pool.avail_hint = i;
                    return (base + slice * PAGE_SIZE) as *mut u8;
                }
            }
        }
        // 2) Take clean free slice starting at `avail_hint` to skip full segments in O(1).
        if len > 0 {
            let start = pool.avail_hint % len;
            for offset in 0..len {
                let i = (start + offset) % len;
                let seg = pool.segs.get_mut(i);
                if seg.free_mask != 0 {
                    let slice = seg.free_mask.trailing_zeros() as usize;
                    let bit = 1u32 << slice;
                    seg.free_mask &= !bit;
                    let addr = seg.base + slice * PAGE_SIZE;
                    pool.avail_hint = i;
                    return addr as *mut u8;
                }
            }
        }
        // 3) Map a new 2 MiB-aligned segment.
        let mut mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
        if mem.is_null() {
            drop(pool);
            if purge_cached_va_on_oom() {
                mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
            }
            if mem.is_null() {
                return null_mut();
            }
            pool = lock(&SMALL_POOL);
        }
        // Refuse THP for the segment: one touched 64 KiB slice must not pull in
        // a 2 MiB huge page that inflates idle RSS. Best-effort hint.
        advise_nohugepage(mem, SEG_SIZE);
        let seg_base = mem as usize;
        if !set_seg_bitmap(seg_base, SEG_TAG_SMALL) {
            unsafe { raw_munmap(mem, SEG_SIZE) };
            return null_mut();
        }
        // Keep `segs` sorted by `base` so `find_small_seg` can binary search.
        // Slice 0 stores `[PageFull; 32]` out-of-line metadata; slices 1..32
        // are user-allocatable pages (`SMALL_USER_MASK`), starting by handing
        // out slice 1.
        let pos = small_insert_pos(&pool, seg_base);
        if pool.segs.insert_at(
            pos,
            SmallSeg {
                base: seg_base,
                free_mask: SMALL_USER_MASK & !(1u32 << 1),
                dirty_mask: 0,
            },
        ) {
            pool.avail_hint = pos;
        } else {
            let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
            unsafe { raw_munmap(mem, SEG_SIZE) };
            return null_mut();
        }
        unsafe { mem.add(PAGE_SIZE) }
    }

    pub(crate) unsafe fn free_small_page_for<P: AllocPolicy>(ptr: *mut u8) {
        if ptr.is_null() {
            return;
        }
        #[cfg(feature = "profile")]
        crate::profile::note_small_page_free();
        let addr = ptr as usize;
        let seg_base = addr & !(SEG_SIZE - 1);
        let slice = (addr - seg_base) / PAGE_SIZE;
        if slice == 0 || slice >= 32 {
            return;
        }
        let bit = 1u32 << slice;

        {
            let mut pool = lock(&SMALL_POOL);
            if let Some(i) = find_small_seg(&pool, seg_base) {
                let segs_len = pool.segs.len;
                let will_be_full = {
                    let seg = pool.segs.get(i);
                    (seg.free_mask | bit) == SMALL_USER_MASK
                };
                // Keep at most one fully empty segment resident, matching the
                // cold path below. The two paths used to disagree (>2 here,
                // >1 below), so whether a segment was unmapped depended on
                // which path freed its last slice.
                if will_be_full && segs_len > 1 {
                    let dirty_count = pool.segs.get(i).dirty_mask.count_ones() as usize;
                    pool.warm_dirty -= dirty_count;
                    // Order-preserving removal: `segs` must stay sorted by base.
                    pool.segs.remove(i);
                    if pool.avail_hint >= pool.segs.len {
                        pool.avail_hint = 0;
                    }
                    let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                    drop(pool);
                    unsafe { raw_munmap(seg_base as *mut u8, SEG_SIZE) };
                    return;
                }
                if pool.warm_dirty < <P as AllocPolicy>::MAX_WARM_SMALL_SLICES {
                    let seg = pool.segs.get_mut(i);
                    seg.free_mask |= bit;
                    seg.dirty_mask |= bit;
                    pool.warm_dirty += 1;
                    pool.avail_hint = i;
                    return;
                }
            }
        }

        // Decommit physical backing outside lock before returning the slice to `free_mask`.
        // A 64 KiB slice spans whole kernel pages at every supported page size.
        madvise_safe(ptr as usize, PAGE_SIZE);

        let mut unmap_seg = 0usize;
        {
            let mut pool = lock(&SMALL_POOL);
            if let Some(i) = find_small_seg(&pool, seg_base) {
                let segs_len = pool.segs.len;
                let (full_free, dirty_count) = {
                    let seg = pool.segs.get_mut(i);
                    seg.free_mask |= bit;
                    seg.dirty_mask &= !bit;
                    (
                        seg.free_mask == SMALL_USER_MASK,
                        seg.dirty_mask.count_ones() as usize,
                    )
                };
                if full_free && segs_len > 1 {
                    pool.warm_dirty -= dirty_count;
                    // Order-preserving removal: `segs` must stay sorted by base.
                    pool.segs.remove(i);
                    if pool.avail_hint >= pool.segs.len {
                        pool.avail_hint = 0;
                    }
                    let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                    unmap_seg = seg_base;
                } else {
                    pool.avail_hint = i;
                }
            }
        }
        if unmap_seg != 0 {
            unsafe { raw_munmap(unmap_seg as *mut u8, SEG_SIZE) };
        }
    }

    // --------------------------------------------------- LargeBins + LargeSegmentPool

    /// Canonical size for a request above `16 KiB` that is served from the
    /// large-object path. Mirrors `big_sys_layout` in `src/lib.rs`: two
    /// sub-buckets per power of two, exact powers of two unchanged, sizes above
    /// `1 MiB` left alone. Keeping the two formulas identical is what lets bins,
    /// granule counts and the `Layout` handed to `big_dealloc` agree.
    pub(crate) const fn canonical_large_size(size: usize) -> usize {
        if size > 16384 && size <= 1024 * 1024 {
            let bits = usize::BITS - 1 - (size - 1).leading_zeros();
            let step = 1usize << (bits - 1);
            (size + step - 1) & !(step - 1)
        } else {
            size
        }
    }

    /// Canonical size held by large bin `idx`, inverse ring of
    /// [`large_bucket_index`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn bin_canonical_size(idx: usize) -> usize {
        let b = 14 + idx / 2;
        let half = 1usize << (b - 1);
        if idx % 2 == 0 {
            3 * half
        } else {
            4 * half
        }
    }

    #[inline]
    pub(crate) fn large_bucket_index(size: usize) -> Option<usize> {
        if size <= 16384 || size > LARGE_POOL_MAX {
            return None;
        }
        let bits = (usize::BITS - 1 - (size - 1).leading_zeros()) as usize; // 14..=19
        let half = 1usize << (bits - 1);
        let sub = usize::from(size > (half * 3));
        // sizes in (16K..32K]: bits=14, half=8192 -> 24K (sub=0) or 32K (sub=1)
        let idx = (bits - 14) * 2 + sub;
        if idx < LARGE_BINS {
            Some(idx)
        } else {
            None
        }
    }

    #[derive(Clone, Copy)]
    struct LargeBin {
        head: usize, // intrusive word-0 stack of free blocks
        count: usize,
    }

    #[repr(align(64))]
    struct PaddedLargeBin(ForkMutex<LargeBin>);

    static LARGE_BINS_ARR: [PaddedLargeBin; LARGE_BINS] =
        [const { PaddedLargeBin(ForkMutex::new(LargeBin { head: 0, count: 0 })) }; LARGE_BINS];
    static LARGE_BIN_TOTAL_BYTES: AtomicUsize = AtomicUsize::new(0);

    #[inline]
    fn try_reserve_bin_bytes<P: AllocPolicy>(bytes: usize) -> bool {
        let mut cur = LARGE_BIN_TOTAL_BYTES.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_add(bytes);
            if next > <P as AllocPolicy>::LARGE_BIN_MAX_BYTES {
                return false;
            }
            match LARGE_BIN_TOTAL_BYTES.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    #[derive(Clone, Copy)]
    struct LargeSeg {
        base: usize,
        free_count: u16,
        free_bits: [u64; BITMAP_WORDS],
        dirty_bits: [u64; BITMAP_WORDS],
    }

    impl LargeSeg {
        const EMPTY: Self = Self {
            base: 0,
            free_count: 0,
            free_bits: [0; BITMAP_WORDS],
            dirty_bits: [0; BITMAP_WORDS],
        };
    }

    struct LargePool {
        segs: MetaVec<LargeSeg>,
        free_counts: MetaVec<u16>,
        max_runs: MetaVec<u16>,
        empty_segs: usize,
        warm_dirty: usize,
        avail_hint: usize,
    }

    impl LargePool {
        fn insert_seg(&mut self, pos: usize, seg: LargeSeg) -> bool {
            let fc = seg.free_count;
            if !self.segs.insert_at(pos, seg) {
                return false;
            }
            if !self.free_counts.insert_at(pos, fc) {
                self.segs.remove(pos);
                return false;
            }
            if !self.max_runs.insert_at(pos, fc) {
                self.free_counts.remove(pos);
                self.segs.remove(pos);
                return false;
            }
            true
        }

        fn remove_seg(&mut self, i: usize) {
            self.segs.remove(i);
            self.free_counts.remove(i);
            self.max_runs.remove(i);
        }
    }

    unsafe impl Send for LargePool {}

    static LARGE_POOL: ForkMutex<LargePool> = ForkMutex::new(LargePool {
        segs: MetaVec::new(LargeSeg::EMPTY),
        free_counts: MetaVec::new(0),
        max_runs: MetaVec::new(0),
        empty_segs: 0,
        warm_dirty: 0,
        avail_hint: 0,
    });

    /// Position at which a large segment with `base` must be inserted to keep
    /// `segs` sorted by base (also the position of an existing equal base).
    fn large_insert_pos(pool: &LargePool, base: usize) -> usize {
        let mut lo = 0usize;
        let mut hi = pool.segs.len;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if pool.segs.get(mid).base < base {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Binary search over large segments sorted by `base`.
    fn find_large_seg(pool: &LargePool, seg_base: usize) -> Option<usize> {
        let mut lo = 0usize;
        let mut hi = pool.segs.len;
        while lo < hi {
            let mid = (lo + hi) / 2;
            match pool.segs.get(mid).base.cmp(&seg_base) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    #[inline]
    fn bit_test(words: &[u64; BITMAP_WORDS], bit_idx: usize) -> bool {
        (words[bit_idx >> 6] & (1u64 << (bit_idx & 63))) != 0
    }

    /// Fast word-level scan for `count` contiguous `1` bits in `free`.
    fn find_contiguous_run(free: &[u64; BITMAP_WORDS], count: usize) -> Option<usize> {
        let mut run_start = 0usize;
        let mut run_len = 0usize;
        let mut word_idx = 0usize;
        while word_idx < BITMAP_WORDS {
            let mut w = free[word_idx];
            if w == 0 {
                run_len = 0;
                word_idx += 1;
                run_start = word_idx * 64;
                continue;
            }
            if w == u64::MAX {
                if run_len == 0 {
                    run_start = word_idx * 64;
                }
                run_len += 64;
                if run_len >= count {
                    return Some(run_start);
                }
                word_idx += 1;
                continue;
            }
            // If continuing a run from the previous word, count trailing ones at bit 0.
            if run_len > 0 {
                let lead_ones = (!w).trailing_zeros() as usize;
                if run_len + lead_ones >= count {
                    return Some(run_start);
                }
                if lead_ones == 64 {
                    run_len += 64;
                    word_idx += 1;
                    continue;
                }
                run_len = 0;
            }
            let mut pos = 0usize;
            while pos < 64 {
                let skip0 = w.trailing_zeros() as usize;
                pos += skip0;
                if pos >= 64 {
                    break;
                }
                w >>= skip0;
                let ones = (!w).trailing_zeros() as usize;
                if ones >= count {
                    return Some(word_idx * 64 + pos);
                }
                if pos + ones == 64 {
                    run_start = word_idx * 64 + pos;
                    run_len = ones;
                    break;
                }
                pos += ones;
                w >>= ones;
            }
            word_idx += 1;
        }
        None
    }

    fn clear_bits(words: &mut [u64; BITMAP_WORDS], start: usize, count: usize) {
        for idx in start..(start + count) {
            words[idx >> 6] &= !(1u64 << (idx & 63));
        }
    }

    fn set_bits(words: &mut [u64; BITMAP_WORDS], start: usize, count: usize) {
        for idx in start..(start + count) {
            words[idx >> 6] |= 1u64 << (idx & 63);
        }
    }

    fn claim_run(seg: &mut LargeSeg, start: usize, count: usize, warm_dirty: &mut usize) -> bool {
        let mut had_dirty = false;
        for idx in start..(start + count) {
            let w = idx >> 6;
            let m = 1u64 << (idx & 63);
            seg.free_bits[w] &= !m;
            if (seg.dirty_bits[w] & m) != 0 {
                had_dirty = true;
                seg.dirty_bits[w] &= !m;
                *warm_dirty -= 1;
            }
        }
        seg.free_count -= count as u16;
        had_dirty
    }

    fn large_pool_alloc(granules: usize, zeroed: bool, zero_len: usize) -> *mut u8 {
        let (ptr, needs_zero) = {
            let mut pool = lock(&LARGE_POOL);
            let len = pool.segs.len;
            let mut found: Option<(*mut u8, bool)> = None;
            if len > 0 {
                let hint = pool.avail_hint % len;
                for off in 0..len {
                    let i = (hint + off) % len;
                    if (*pool.max_runs.get(i) as usize) < granules {
                        continue;
                    }
                    if let Some(start) = find_contiguous_run(&pool.segs.get(i).free_bits, granules)
                    {
                        let base = pool.segs.get(i).base;
                        let LargePool {
                            segs,
                            free_counts,
                            max_runs,
                            empty_segs,
                            warm_dirty,
                            avail_hint,
                        } = &mut *pool;
                        let was_full =
                            *free_counts.get(i) as usize == GRANULES_PER_SEG - LARGE_META_GRANULES;
                        let had_dirty = claim_run(segs.get_mut(i), start, granules, warm_dirty);
                        let fc = segs.get(i).free_count;
                        *free_counts.get_mut(i) = fc;
                        if *max_runs.get(i) > fc {
                            *max_runs.get_mut(i) = fc;
                        }
                        if was_full {
                            *empty_segs -= 1;
                        }
                        *avail_hint = i;
                        // `start * OS_PAGE` is a logical granule offset.
                        found = Some(((base + start * OS_PAGE) as *mut u8, had_dirty));
                        break;
                    } else {
                        *pool.max_runs.get_mut(i) = (granules - 1) as u16;
                    }
                }
            }
            if let Some(res) = found {
                res
            } else {
                let mut mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
                if mem.is_null() {
                    drop(pool);
                    if purge_cached_va_on_oom() {
                        mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
                    }
                    if mem.is_null() {
                        return null_mut();
                    }
                    pool = lock(&LARGE_POOL);
                }
                // Same THP trade-off as the small-segment path: a single live
                // granule must not keep a whole 2 MiB huge page resident.
                advise_nohugepage(mem, SEG_SIZE);
                let seg_base = mem as usize;
                if !set_seg_bitmap(seg_base, SEG_TAG_LARGE) {
                    unsafe { raw_munmap(mem, SEG_SIZE) };
                    return null_mut();
                }
                let mut seg = LargeSeg {
                    base: seg_base,
                    free_count: (GRANULES_PER_SEG - LARGE_META_GRANULES - granules) as u16,
                    free_bits: [u64::MAX; BITMAP_WORDS],
                    dirty_bits: [0; BITMAP_WORDS],
                };
                clear_bits(&mut seg.free_bits, 0, LARGE_META_GRANULES + granules);
                // Keep `segs` sorted by `base` so `find_large_seg` can binary
                // search instead of scanning every live segment.
                let pos = large_insert_pos(&pool, seg.base);
                if pool.insert_seg(pos, seg) {
                    pool.avail_hint = pos;
                } else {
                    let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                    unsafe { raw_munmap(mem, SEG_SIZE) };
                    return null_mut();
                }
                (unsafe { mem.add(LARGE_META_GRANULES * OS_PAGE) }, false)
            }
        };
        if zeroed && needs_zero {
            let zlen = zero_len.min(granules * OS_PAGE);
            if zlen != 0 {
                // SAFETY: freshly claimed exclusive span within `[ptr, ptr + granules * OS_PAGE)`.
                unsafe { core::ptr::write_bytes(ptr, 0, zlen) };
            }
        }
        ptr
    }

    /// Granule run of a freed block that a page-rounded `MADV_DONTNEED`
    /// (span `[adv_start, adv_end)`) actually covered.
    ///
    /// Only these granules may lose their dirty bit: a granule left resident
    /// because it shares a 16/64 KiB kernel page with a live neighbour must stay
    /// dirty, otherwise a later `alloc_zeroed` would trust stale bytes.
    ///
    /// The `/ OS_PAGE` divisions here are pure granule-index bookkeeping (both
    /// bounds are 4 KiB-granule offsets), not kernel-page reasoning.
    #[inline]
    fn advised_granules(
        seg_base: usize,
        start: usize,
        granules: usize,
        span: (usize, usize),
    ) -> (usize, usize) {
        let (adv_start, adv_end) = span;
        if adv_end <= adv_start {
            return (start, 0);
        }
        let first = (adv_start - seg_base) / OS_PAGE;
        let count = (adv_end - adv_start) / OS_PAGE;
        debug_assert!(first >= start && first + count <= start + granules);
        (first, count)
    }

    /// Mark `granules` free and set their dirty bits, except for the
    /// `[clean_start, clean_start + clean_len)` sub-run whose backing was just
    /// decommitted (and therefore reads back as zero). Returns the number of
    /// granules that became dirty but were NOT decommitted, for `warm_dirty`
    /// accounting.
    ///
    /// Used only on the regenerating paths (a freed block or a released tail),
    /// where "dirty" means "may hold stale non-zero bytes".
    fn free_run(
        seg: &mut LargeSeg,
        start: usize,
        granules: usize,
        clean_start: usize,
        clean_len: usize,
    ) -> usize {
        set_bits(&mut seg.free_bits, start, granules);
        set_bits(&mut seg.dirty_bits, start, granules);
        clear_bits(&mut seg.dirty_bits, clean_start, clean_len);
        seg.free_count += granules as u16;
        granules - clean_len
    }

    fn large_pool_free_for<P: AllocPolicy>(ptr: *mut u8, granules: usize) {
        let addr = ptr as usize;
        let seg_base = addr & !(SEG_SIZE - 1);
        let start = (addr - seg_base) / OS_PAGE;
        #[cfg(feature = "c-abi")]
        if start < LARGE_META_GRANULES {
            return;
        }
        if start + granules > GRANULES_PER_SEG {
            return;
        }
        let mut need_sweep = false;

        {
            let mut pool = lock(&LARGE_POOL);
            if let Some(i) = find_large_seg(&pool, seg_base) {
                let segs_len = pool.segs.len;
                let will_be_full = (*pool.free_counts.get(i) as usize + granules)
                    == (GRANULES_PER_SEG - LARGE_META_GRANULES);
                // Keep up to MAX_EMPTY_LARGE_SEGS full-free segments cached so
                // mixed-size churn avoids tearing down & remapping 2 MiB VMAs.
                if will_be_full && pool.empty_segs >= MAX_EMPTY_LARGE_SEGS && segs_len > 1 {
                    let mut dirty = 0usize;
                    for &w in &pool.segs.get(i).dirty_bits {
                        dirty += w.count_ones() as usize;
                    }
                    pool.warm_dirty -= dirty;
                    // Order-preserving removal: `segs`, `free_counts`, `max_runs` stay lockstep.
                    pool.remove_seg(i);
                    if pool.avail_hint >= pool.segs.len {
                        pool.avail_hint = 0;
                    }
                    let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                    drop(pool);
                    unsafe { raw_munmap(seg_base as *mut u8, SEG_SIZE) };
                    return;
                }
                let span = madvise_span(ptr as usize, granules * OS_PAGE);
                // Fast warm return if within budget, OR if the block itself spans
                // strictly less than one kernel page (`span` is empty: defer
                // advice to the whole-kernel-page sweep below so sub-page blocks
                // do not inflate `warm_dirty` without bound on 16K/64K kernels).
                if pool.warm_dirty + granules <= <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES
                    || span.1 <= span.0
                {
                    let over_budget =
                        pool.warm_dirty + granules > <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES;
                    let fc = {
                        let seg = pool.segs.get_mut(i);
                        set_bits(&mut seg.free_bits, start, granules);
                        set_bits(&mut seg.dirty_bits, start, granules);
                        seg.free_count += granules as u16;
                        seg.free_count
                    };
                    *pool.free_counts.get_mut(i) = fc;
                    *pool.max_runs.get_mut(i) = fc;
                    if will_be_full {
                        pool.empty_segs += 1;
                    }
                    pool.warm_dirty += granules;
                    pool.avail_hint = i;
                    if !over_budget {
                        return;
                    }
                    need_sweep = true;
                }
            } else {
                return;
            }
        }

        if need_sweep {
            let _ = drain_large_dirty_pages(<P as AllocPolicy>::MAX_WARM_LARGE_GRANULES);
            return;
        }
        // Check again if we fell through because `warm_dirty` exceeded budget and
        // `span` covers at least one kernel page.
        let span = madvise_span(ptr as usize, granules * OS_PAGE);
        if span.1 > span.0 {
            let clean = if advise_span(span) != 0 { span } else { (0, 0) };
            let (clean_start, clean_len) = advised_granules(seg_base, start, granules, clean);
            let mut unmap_seg = 0usize;
            let mut extra_sweep = false;
            {
                let mut pool = lock(&LARGE_POOL);
                if let Some(i) = find_large_seg(&pool, seg_base) {
                    let segs_len = pool.segs.len;
                    let will_be_full = (*pool.free_counts.get(i) as usize + granules)
                        == GRANULES_PER_SEG - LARGE_META_GRANULES;
                    if will_be_full && pool.empty_segs >= MAX_EMPTY_LARGE_SEGS && segs_len > 1 {
                        // Whole segment is being unmapped: subtract only the
                        // dirty granules already accounted in `warm_dirty` and
                        // drop the segment without regenerating its bits. Adding
                        // `warm_delta` and then subtracting it in one step was
                        // the cold-path warm_dirty underflow.
                        let mut dirty = 0usize;
                        for &w in &pool.segs.get(i).dirty_bits {
                            dirty += w.count_ones() as usize;
                        }
                        pool.warm_dirty -= dirty;
                        pool.remove_seg(i);
                        if pool.avail_hint >= pool.segs.len {
                            pool.avail_hint = 0;
                        }
                        let _ = set_seg_bitmap(seg_base, SEG_TAG_UNKNOWN);
                        unmap_seg = seg_base;
                    } else {
                        let (fc, warm_delta) = {
                            let seg = pool.segs.get_mut(i);
                            let warm_delta = free_run(seg, start, granules, clean_start, clean_len);
                            (seg.free_count, warm_delta)
                        };
                        *pool.free_counts.get_mut(i) = fc;
                        *pool.max_runs.get_mut(i) = fc;
                        if will_be_full {
                            pool.empty_segs += 1;
                        }
                        // Granules left resident because they share a kernel page
                        // with a live neighbour became warm-dirty without advice.
                        pool.warm_dirty += warm_delta;
                        pool.avail_hint = i;
                        if warm_delta > 0
                            && pool.warm_dirty > <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES
                        {
                            extra_sweep = true;
                        }
                    }
                }
            }
            if unmap_seg != 0 {
                unsafe { raw_munmap(unmap_seg as *mut u8, SEG_SIZE) };
            }
            if extra_sweep {
                let _ = drain_large_dirty_pages(<P as AllocPolicy>::MAX_WARM_LARGE_GRANULES);
            }
        }
    }

    fn large_pool_try_realloc_in_place_for<P: AllocPolicy>(
        ptr: *mut u8,
        old_g: usize,
        new_g: usize,
    ) -> bool {
        let addr = ptr as usize;
        let seg_base = addr & !(SEG_SIZE - 1);
        let start = (addr - seg_base) / OS_PAGE;
        let mut pool = lock(&LARGE_POOL);
        let Some(i) = find_large_seg(&pool, seg_base) else {
            return false;
        };
        if new_g <= old_g {
            let tail_start = start + new_g;
            let tail_len = old_g - new_g;
            if tail_len != 0 {
                if pool.warm_dirty + tail_len <= <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES {
                    let fc = {
                        let seg = pool.segs.get_mut(i);
                        set_bits(&mut seg.free_bits, tail_start, tail_len);
                        set_bits(&mut seg.dirty_bits, tail_start, tail_len);
                        seg.free_count += tail_len as u16;
                        seg.free_count
                    };
                    *pool.free_counts.get_mut(i) = fc;
                    *pool.max_runs.get_mut(i) = fc;
                    pool.warm_dirty += tail_len;
                    pool.avail_hint = i;
                    return true;
                }
                // Release tail above `MAX_WARM_LARGE_GRANULES`: keep tail bits
                // allocated across lock drop until `MADV_DONTNEED` completes.
                drop(pool);
                let tail_ptr = seg_base + tail_start * OS_PAGE;
                let span = madvise_span(tail_ptr, tail_len * OS_PAGE);
                // Failed advice => still resident and stale => warm-dirty.
                let clean = if advise_span(span) != 0 { span } else { (0, 0) };
                let (clean_start, clean_len) =
                    advised_granules(seg_base, tail_start, tail_len, clean);
                let mut need_sweep = false;
                {
                    let mut pool = lock(&LARGE_POOL);
                    if let Some(j) = find_large_seg(&pool, seg_base) {
                        let (warm_delta, fc) = {
                            let seg = pool.segs.get_mut(j);
                            // Same accounting as `large_pool_free`: granules that were
                            // advised are clean, the rest became warm-dirty.
                            let warm_delta =
                                free_run(seg, tail_start, tail_len, clean_start, clean_len);
                            (warm_delta, seg.free_count)
                        };
                        *pool.free_counts.get_mut(j) = fc;
                        *pool.max_runs.get_mut(j) = fc;
                        pool.warm_dirty += warm_delta;
                        pool.avail_hint = j;
                        if warm_delta > 0
                            && pool.warm_dirty > <P as AllocPolicy>::MAX_WARM_LARGE_GRANULES
                        {
                            need_sweep = true;
                        }
                    }
                }
                if need_sweep {
                    let _ = drain_large_dirty_pages(<P as AllocPolicy>::MAX_WARM_LARGE_GRANULES);
                }
            }
            return true;
        }
        let grow = new_g - old_g;
        if start + new_g > GRANULES_PER_SEG {
            return false;
        }
        let seg = pool.segs.get(i);
        for idx in (start + old_g)..(start + new_g) {
            if !bit_test(&seg.free_bits, idx) {
                return false;
            }
        }
        let LargePool {
            segs,
            free_counts,
            max_runs,
            warm_dirty,
            avail_hint,
            ..
        } = &mut *pool;
        // `claim_run` updates `warm_dirty` itself (one decrement per reclaimed
        // dirty granule); its `had_dirty` result only drives zeroing in
        // `large_pool_alloc`. A growing `realloc` leaves the new tail
        // uninitialised, which is within `realloc`'s contract, so the flag is
        // intentionally unused here.
        let _ = claim_run(segs.get_mut(i), start + old_g, grow, warm_dirty);
        let fc = segs.get(i).free_count;
        *free_counts.get_mut(i) = fc;
        if *max_runs.get(i) > fc {
            *max_runs.get_mut(i) = fc;
        }
        *avail_hint = i;
        true
    }

    // --------------------------------------------------- standalone mmap (with hardening guard pages)

    #[inline]
    fn uses_large_pool(layout: Layout) -> bool {
        // `LARGE_POOL_MAX` / `OS_PAGE` are the pool's *logical* 4 KiB granule
        // contract (granule count and block alignment), not a kernel page size.
        !cfg!(feature = "hardening") && layout.size() <= LARGE_POOL_MAX && layout.align() <= OS_PAGE
    }

    unsafe fn standalone_mmap(layout: Layout) -> *mut u8 {
        let page = page_size();
        let req = align_up(layout.size().max(1), page);
        let align = layout.align().max(page);
        #[cfg(feature = "hardening")]
        {
            let cached = guarded_large_cache::pop(req, align);
            if !cached.is_null() {
                return cached;
            }
            let total = match req.checked_add(align).and_then(|v| v.checked_add(page)) {
                Some(t) => t,
                None => return null_mut(),
            };
            let base = unsafe { raw_mmap(total) };
            if base.is_null() {
                return null_mut();
            }
            let addr = base as usize;
            let user = align_up(addr + page, align);
            let guard_pre = user - page;
            let pre_trim = guard_pre - addr;
            let end = user + req + page;
            let post_trim = (addr + total) - end;
            if pre_trim != 0 {
                unsafe { raw_munmap(base, pre_trim) };
            }
            if post_trim != 0 {
                unsafe { raw_munmap(end as *mut u8, post_trim) };
            }
            if !unsafe { raw_mprotect(guard_pre as *mut u8, page, PROT_NONE) }
                || !unsafe { raw_mprotect((user + req) as *mut u8, page, PROT_NONE) }
            {
                unsafe { raw_munmap(guard_pre as *mut u8, page + req + page) };
                return null_mut();
            }
            user as *mut u8
        }
        #[cfg(not(feature = "hardening"))]
        {
            unsafe { raw_mmap_aligned(req, align) }
        }
    }

    unsafe fn standalone_munmap(ptr: *mut u8, layout: Layout) {
        let page = page_size();
        let req = align_up(layout.size().max(1), page);
        #[cfg(feature = "hardening")]
        {
            let addr = ptr as usize;
            let guard_pre = addr - page;
            if guarded_large_cache::push(addr, req, page) {
                return;
            }
            unsafe { raw_munmap(guard_pre as *mut u8, page + req + page) };
        }
        #[cfg(not(feature = "hardening"))]
        {
            unsafe { raw_munmap(ptr, req) };
        }
    }

    // ------------------------------------------- Guarded Large Cache (hardening)
    // Retains standalone `PROT_NONE`-guarded extents without unmapping them.
    // Payload is `mprotect(PROT_NONE)` on free (so dangling access faults with
    // SIGSEGV and guard pages remain intact) and `mprotect(RW)` on exact hit.
    // Guard pages stay `PROT_NONE` at all times. Capacity and total bytes are
    // bounded and drained by `purge()` / OOM recovery.
    #[cfg(feature = "hardening")]
    mod guarded_large_cache {
        use super::*;
        use core::sync::atomic::AtomicBool;

        pub(super) const SLOTS: usize = 16;
        pub(super) const MAX_TOTAL_BYTES: usize = 2 * 1024 * 1024;
        const MAX_ENTRY_BYTES: usize = 256 * 1024;

        #[derive(Clone, Copy)]
        pub(super) struct Entry {
            pub user: usize,
            pub req: usize,
            pub align: usize,
            pub total_span: usize, // page + req + page from guard_pre
        }

        const EMPTY: Entry = Entry {
            user: 0,
            req: 0,
            align: 0,
            total_span: 0,
        };

        pub(super) struct Cache {
            pub entries: [Entry; SLOTS],
            pub len: usize,
            pub bytes: usize,
            pub cursor: usize,
        }

        pub(super) static CACHE: ForkMutex<Cache> = ForkMutex::new(Cache {
            entries: [EMPTY; SLOTS],
            len: 0,
            bytes: 0,
            cursor: 0,
        });
        static NONEMPTY: AtomicBool = AtomicBool::new(false);

        pub(super) fn pop(req: usize, align: usize) -> *mut u8 {
            if !NONEMPTY.load(Ordering::Relaxed) {
                return null_mut();
            }
            let hit = {
                let mut c = lock(&CACHE);
                let mut found = null_mut();
                let mut i = 0usize;
                while i < c.len {
                    let e = c.entries[i];
                    if e.req == req && e.align == align {
                        let new_len = c.len - 1;
                        c.len = new_len;
                        c.bytes -= e.req;
                        let last = c.entries[new_len];
                        c.entries[i] = last;
                        c.entries[new_len] = EMPTY;
                        found = e.user as *mut u8;
                        break;
                    }
                    i += 1;
                }
                NONEMPTY.store(c.len > 0, Ordering::Relaxed);
                found
            };
            if !hit.is_null() {
                if unsafe { raw_mprotect(hit, req, PROT_READ | PROT_WRITE) } {
                    return hit;
                }
                let page = page_size();
                unsafe { raw_munmap((hit as usize - page) as *mut u8, page + req + page) };
                return null_mut();
            }
            null_mut()
        }

        /// Try to retain a guarded standalone extent in the cache. Returns
        /// `true` if cached (ownership transferred); on `false` caller unmaps.
        pub(super) fn push(user: usize, req: usize, align: usize) -> bool {
            let page = page_size();
            let total_span = page + req + page;
            if req > MAX_ENTRY_BYTES || align != page {
                return false;
            }
            let mut evict = [(0usize, 0usize); SLOTS + 1];
            let mut n_evict = 0usize;
            let mut pushed = false;
            {
                let mut c = lock(&CACHE);
                while c.len == SLOTS || (c.len > 0 && c.bytes + req > MAX_TOTAL_BYTES) {
                    let cur_len = c.len;
                    if cur_len == 0 {
                        break;
                    }
                    let idx = c.cursor % cur_len;
                    c.cursor = c.cursor.wrapping_add(1);
                    let old = c.entries[idx];
                    let last = c.entries[cur_len - 1];
                    c.entries[idx] = last;
                    c.entries[cur_len - 1] = EMPTY;
                    c.len = cur_len - 1;
                    c.bytes -= old.req;
                    evict[n_evict] = (old.user - page, old.total_span);
                    n_evict += 1;
                }
                let cur_len = c.len;
                if cur_len < SLOTS
                    && c.bytes + req <= MAX_TOTAL_BYTES
                    && unsafe { raw_mprotect(user as *mut u8, req, PROT_NONE) }
                {
                    c.entries[cur_len] = Entry {
                        user,
                        req,
                        align,
                        total_span,
                    };
                    c.len = cur_len + 1;
                    c.bytes += req;
                    NONEMPTY.store(true, Ordering::Relaxed);
                    pushed = true;
                }
            }
            for &(p, l) in &evict[..n_evict] {
                unsafe { raw_munmap(p as *mut u8, l) };
            }
            pushed
        }

        pub(super) fn purge() -> usize {
            if !NONEMPTY.load(Ordering::Relaxed) {
                return 0;
            }
            let mut unmap = [(0usize, 0usize); SLOTS];
            let mut n = 0usize;
            let freed;
            {
                let mut c = lock(&CACHE);
                freed = c.bytes;
                let cur_len = c.len;
                for slot in c.entries.iter_mut().take(cur_len) {
                    let e = *slot;
                    unmap[n] = (e.user - page_size(), e.total_span);
                    n += 1;
                    *slot = EMPTY;
                }
                c.len = 0;
                c.bytes = 0;
                NONEMPTY.store(false, Ordering::Relaxed);
            }
            for &(p, l) in &unmap[..n] {
                unsafe { raw_munmap(p as *mut u8, l) };
            }
            freed
        }
    }

    #[cfg(not(feature = "hardening"))]
    mod huge_extents {
        use super::*;

        #[derive(Clone, Copy)]
        pub(super) struct HugeSlot {
            ptr: usize,
            mapped: usize,
            freed_ns: u64,
        }

        pub(super) struct HugeCache {
            slots: [HugeSlot; HUGE_CACHE_SLOTS],
            len: usize,
            total_bytes: usize,
            /// Last coarse timestamp read on a sampling tick. All slots pushed
            /// between ticks share it; the 200 ms decay window is coarse too,
            /// so a sub-microsecond timestamp skew is immaterial.
            clock_ns: u64,
            /// Remaining pop/push operations before the next coarse clock read.
            ops_until_sample: u16,
        }

        const EMPTY_HUGE: HugeSlot = HugeSlot {
            ptr: 0,
            mapped: 0,
            freed_ns: 0,
        };

        pub(super) static HUGE_CACHE: ForkMutex<HugeCache> = ForkMutex::new(HugeCache {
            slots: [EMPTY_HUGE; HUGE_CACHE_SLOTS],
            len: 0,
            total_bytes: 0,
            clock_ns: 0,
            ops_until_sample: 0,
        });
        pub(super) static HUGE_CACHE_NONEMPTY: AtomicBool = AtomicBool::new(false);

        /// Amortise the opportunistic small-page decay check so an allocation
        /// burst does not pay a coarse clock syscall or contend on `HUGE_CACHE`
        /// on every 64 KiB page request.
        const DECAY_CHECK_STRIDE: usize = 64;
        static DECAY_TICK: AtomicUsize = AtomicUsize::new(0);
        /// Sample the coarse clock once per this many HugeCache pop/push ops.
        const CLOCK_SAMPLE_INTERVAL: u16 = 16;

        /// Return a coarse timestamp, refreshing it only every
        /// `CLOCK_SAMPLE_INTERVAL` pop/push operations. The first operation
        /// after a cache reset always samples.
        #[inline]
        fn sampled_now(cache: &mut HugeCache) -> u64 {
            if cache.ops_until_sample == 0 || cache.clock_ns == 0 {
                cache.ops_until_sample = CLOCK_SAMPLE_INTERVAL - 1;
                let now = raw_clock_coarse_ns();
                if now != 0 {
                    cache.clock_ns = now;
                }
            } else {
                cache.ops_until_sample -= 1;
            }
            cache.clock_ns
        }

        #[inline]
        fn raw_clock_coarse_ns() -> u64 {
            #[repr(C)]
            struct Timespec {
                tv_sec: i64,
                tv_nsec: i64,
            }
            let mut ts = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            #[cfg(target_arch = "x86_64")]
            let rc = unsafe {
                let r: isize;
                // SAFETY: raw SYS_clock_gettime on a writable stack Timespec;
                // `options(nostack)` is valid because the kernel writes only
                // through the `rsi` pointer, and the default memory clobber
                // keeps the compiler from reordering reads/writes of `ts`.
                asm!(
                    "syscall",
                    in("rax") sys::SYS_CLOCK_GETTIME,
                    in("rdi") CLOCK_MONOTONIC_COARSE,
                    in("rsi") &mut ts as *mut Timespec,
                    lateout("rax") r,
                    out("rcx") _,
                    out("r11") _,
                    options(nostack)
                );
                r
            };
            #[cfg(target_arch = "aarch64")]
            let rc = unsafe {
                let r: isize;
                // SAFETY: raw SYS_clock_gettime on a writable stack Timespec;
                // see the x86_64 arm for the memory-clobber rationale.
                asm!(
                    "svc #0",
                    in("x8") sys::SYS_CLOCK_GETTIME,
                    in("x0") CLOCK_MONOTONIC_COARSE,
                    in("x1") &mut ts as *mut Timespec,
                    lateout("x0") r,
                    options(nostack)
                );
                r
            };
            if rc == 0 {
                (ts.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(ts.tv_nsec.max(0) as u64)
            } else {
                0
            }
        }

        #[inline]
        pub(super) fn uses_huge_cache(layout: Layout) -> bool {
            if uses_large_pool(layout) || layout.align() > page_size() {
                return false;
            }
            align_up(layout.size().max(1), page_size()) <= HUGE_CACHE_MAX_SIZE
        }

        fn evict_expired_locked<P: AllocPolicy>(
            cache: &mut HugeCache,
            now_ns: u64,
            unmap: &mut [(usize, usize)],
            n_unmap: &mut usize,
        ) {
            if now_ns == 0 || cache.len == 0 {
                return;
            }
            let mut i = 0usize;
            while i < cache.len {
                let slot = cache.slots[i];
                if now_ns.saturating_sub(slot.freed_ns) >= <P as AllocPolicy>::HUGE_DECAY_NS {
                    cache.len -= 1;
                    cache.total_bytes -= slot.mapped;
                    cache.slots[i] = cache.slots[cache.len];
                    unmap[*n_unmap] = (slot.ptr, slot.mapped);
                    *n_unmap += 1;
                    #[cfg(feature = "profile")]
                    crate::profile::note_huge_cache_evict();
                } else {
                    i += 1;
                }
            }
        }

        pub(super) fn pop<P: AllocPolicy>(
            mapped: usize,
            align: usize,
            zeroed: bool,
            zero_len: usize,
        ) -> *mut u8 {
            if !HUGE_CACHE_NONEMPTY.load(Ordering::Relaxed) {
                #[cfg(feature = "profile")]
                crate::profile::note_huge_cache_miss();
                return null_mut();
            }
            let mut hit = 0usize;
            let mut unmap = [(0usize, 0usize); HUGE_CACHE_SLOTS];
            let mut n_unmap = 0usize;
            {
                let mut cache = lock(&HUGE_CACHE);
                let sample = cache.ops_until_sample == 0 || cache.clock_ns == 0;
                let now = sampled_now(&mut cache);
                if sample {
                    evict_expired_locked::<P>(&mut cache, now, &mut unmap, &mut n_unmap);
                }
                let align_mask = align.max(1) - 1;
                // Newest slot is at the end (push appends), so scan backward to
                // prefer the hottest extent on a hit.
                for i in (0..cache.len).rev() {
                    let s = cache.slots[i];
                    if s.mapped == mapped && (s.ptr & align_mask) == 0 {
                        hit = s.ptr;
                        cache.len -= 1;
                        cache.total_bytes -= mapped;
                        cache.slots[i] = cache.slots[cache.len];
                        break;
                    }
                }
                HUGE_CACHE_NONEMPTY.store(cache.len > 0, Ordering::Relaxed);
            }
            for &(p, len) in &unmap[..n_unmap] {
                unsafe { raw_munmap(p as *mut u8, len) };
            }
            if hit != 0 {
                #[cfg(feature = "profile")]
                crate::profile::note_huge_cache_hit();
                if zeroed {
                    let zlen = zero_len.min(mapped);
                    if zlen != 0 {
                        // SAFETY: freshly popped exclusive mapping of `mapped` bytes.
                        unsafe { core::ptr::write_bytes(hit as *mut u8, 0, zlen) };
                    }
                }
                hit as *mut u8
            } else {
                #[cfg(feature = "profile")]
                crate::profile::note_huge_cache_miss();
                null_mut()
            }
        }

        pub(super) fn push<P: AllocPolicy>(ptr: *mut u8, mapped: usize) {
            #[cfg(feature = "profile")]
            crate::profile::note_huge_cache_push();
            // Sized for an expiry sweep plus capacity/byte-budget evictions.
            let mut unmap = [(0usize, 0usize); HUGE_CACHE_SLOTS * 2 + 1];
            let mut n_unmap = 0usize;
            {
                let mut cache = lock(&HUGE_CACHE);
                let sample = cache.ops_until_sample == 0 || cache.clock_ns == 0;
                let now = sampled_now(&mut cache);
                if sample {
                    evict_expired_locked::<P>(&mut cache, now, &mut unmap, &mut n_unmap);
                }
                while cache.len == HUGE_CACHE_SLOTS
                    || (cache.len > 0
                        && cache.total_bytes + mapped > <P as AllocPolicy>::HUGE_CACHE_MAX_BYTES)
                {
                    let mut oldest_i = 0usize;
                    let mut oldest_ts = cache.slots[0].freed_ns;
                    for (i, slot) in cache.slots.iter().enumerate().take(cache.len).skip(1) {
                        if slot.freed_ns < oldest_ts {
                            oldest_ts = slot.freed_ns;
                            oldest_i = i;
                        }
                    }
                    let old = cache.slots[oldest_i];
                    cache.len -= 1;
                    cache.total_bytes -= old.mapped;
                    cache.slots[oldest_i] = cache.slots[cache.len];
                    unmap[n_unmap] = (old.ptr, old.mapped);
                    n_unmap += 1;
                    #[cfg(feature = "profile")]
                    crate::profile::note_huge_cache_evict();
                }
                let idx = cache.len;
                cache.slots[idx] = HugeSlot {
                    ptr: ptr as usize,
                    mapped,
                    freed_ns: now,
                };
                cache.len += 1;
                cache.total_bytes += mapped;
                HUGE_CACHE_NONEMPTY.store(true, Ordering::Relaxed);
            }
            for &(p, len) in &unmap[..n_unmap] {
                unsafe { raw_munmap(p as *mut u8, len) };
            }
        }

        pub(super) fn maybe_decay<P: AllocPolicy>() {
            if !HUGE_CACHE_NONEMPTY.load(Ordering::Relaxed) {
                return;
            }
            // Amortised maintenance: skip the global lock and coarse clock on
            // all but every 64th small-page allocation. If another thread is
            // already decaying, skip without blocking.
            let tick = DECAY_TICK.fetch_add(1, Ordering::Relaxed);
            if tick % DECAY_CHECK_STRIDE != 0 {
                return;
            }
            let Some(mut cache) = HUGE_CACHE.try_lock() else {
                return;
            };
            if cache.len == 0 {
                HUGE_CACHE_NONEMPTY.store(false, Ordering::Relaxed);
                return;
            }
            let now = raw_clock_coarse_ns();
            if now == 0 {
                return;
            }
            cache.clock_ns = now;
            cache.ops_until_sample = CLOCK_SAMPLE_INTERVAL - 1;
            let mut unmap = [(0usize, 0usize); HUGE_CACHE_SLOTS];
            let mut n_unmap = 0usize;
            evict_expired_locked::<P>(&mut cache, now, &mut unmap, &mut n_unmap);
            HUGE_CACHE_NONEMPTY.store(cache.len > 0, Ordering::Relaxed);
            drop(cache);
            for &(p, len) in &unmap[..n_unmap] {
                unsafe { raw_munmap(p as *mut u8, len) };
            }
        }

        #[cfg(test)]
        pub(super) fn cached_len() -> usize {
            let cache = lock(&HUGE_CACHE);
            cache.len
        }

        pub(super) fn purge() -> usize {
            if !HUGE_CACHE_NONEMPTY.load(Ordering::Relaxed) {
                return 0;
            }
            let mut unmap = [(0usize, 0usize); HUGE_CACHE_SLOTS];
            let n_unmap: usize;
            let freed_bytes;
            {
                let mut cache = lock(&HUGE_CACHE);
                n_unmap = cache.len;
                for (dst, src) in unmap[..n_unmap].iter_mut().zip(&cache.slots[..n_unmap]) {
                    *dst = (src.ptr, src.mapped);
                }
                freed_bytes = cache.total_bytes;
                cache.len = 0;
                cache.total_bytes = 0;
                cache.clock_ns = 0;
                cache.ops_until_sample = 0;
                HUGE_CACHE_NONEMPTY.store(false, Ordering::Relaxed);
            }
            for &(p, len) in &unmap[..n_unmap] {
                #[cfg(feature = "profile")]
                crate::profile::note_huge_cache_evict();
                unsafe { raw_munmap(p as *mut u8, len) };
            }
            freed_bytes
        }
    }

    #[cfg(not(feature = "hardening"))]
    use huge_extents::HUGE_CACHE;

    #[inline]
    fn purge_huge_cache() -> usize {
        #[cfg(not(feature = "hardening"))]
        {
            huge_extents::purge()
        }
        #[cfg(feature = "hardening")]
        {
            guarded_large_cache::purge()
        }
    }

    #[inline]
    fn maybe_decay_huge_cache<P: AllocPolicy>() {
        #[cfg(not(feature = "hardening"))]
        huge_extents::maybe_decay::<P>();
    }

    unsafe fn alloc_standalone(layout: Layout) -> *mut u8 {
        let p = unsafe { standalone_mmap(layout) };
        if !p.is_null() {
            return p;
        }
        if purge_cached_va_on_oom() {
            return unsafe { standalone_mmap(layout) };
        }
        null_mut()
    }

    pub(crate) unsafe fn big_alloc_for<P: AllocPolicy>(layout: Layout) -> *mut u8 {
        #[cfg(feature = "profile")]
        crate::profile::note_big_alloc();
        debug_assert!(
            !(uses_large_pool(layout) && layout.size() > 16384)
                || layout.size() == canonical_large_size(layout.size()),
            "non-canonical large layout"
        );
        if uses_large_pool(layout) {
            if let Some(bin_idx) = large_bucket_index(layout.size()) {
                let mut bin = lock(&LARGE_BINS_ARR[bin_idx].0);
                let head = bin.head;
                if head != 0 {
                    let next = unsafe { *(head as *const usize) };
                    bin.head = next;
                    bin.count -= 1;
                    LARGE_BIN_TOTAL_BYTES.fetch_sub(layout.size(), Ordering::Release);
                    #[cfg(feature = "profile")]
                    crate::profile::note_large_bin_hit();
                    return head as *mut u8;
                }
                #[cfg(feature = "profile")]
                crate::profile::note_large_bin_miss();
            }
            let granules = align_up(layout.size(), OS_PAGE) / OS_PAGE;
            return large_pool_alloc(granules, false, 0);
        }
        maybe_decay_huge_cache::<P>();
        #[cfg(not(feature = "hardening"))]
        if huge_extents::uses_huge_cache(layout) {
            let mapped = align_up(layout.size().max(1), page_size());
            let hit = huge_extents::pop::<P>(mapped, layout.align(), false, 0);
            if !hit.is_null() {
                return hit;
            }
        }
        unsafe { alloc_standalone(layout) }
    }

    pub(crate) unsafe fn big_alloc_zeroed_for<P: AllocPolicy>(
        layout: Layout,
        zero_len: usize,
    ) -> *mut u8 {
        #[cfg(feature = "profile")]
        crate::profile::note_big_alloc_zeroed();
        debug_assert!(
            !(uses_large_pool(layout) && layout.size() > 16384)
                || layout.size() == canonical_large_size(layout.size()),
            "non-canonical large layout"
        );
        let zlen = zero_len.min(layout.size());
        if uses_large_pool(layout) {
            if let Some(bin_idx) = large_bucket_index(layout.size()) {
                let mut bin = lock(&LARGE_BINS_ARR[bin_idx].0);
                let head = bin.head;
                if head != 0 {
                    let next = unsafe { *(head as *const usize) };
                    bin.head = next;
                    bin.count -= 1;
                    LARGE_BIN_TOTAL_BYTES.fetch_sub(layout.size(), Ordering::Release);
                    drop(bin);
                    if zlen != 0 {
                        unsafe { core::ptr::write_bytes(head as *mut u8, 0, zlen) };
                    }
                    #[cfg(feature = "profile")]
                    crate::profile::note_large_bin_hit();
                    return head as *mut u8;
                }
                #[cfg(feature = "profile")]
                crate::profile::note_large_bin_miss();
            }
            let granules = align_up(layout.size(), OS_PAGE) / OS_PAGE;
            return large_pool_alloc(granules, true, zlen);
        }
        maybe_decay_huge_cache::<P>();
        #[cfg(not(feature = "hardening"))]
        if huge_extents::uses_huge_cache(layout) {
            let mapped = align_up(layout.size().max(1), page_size());
            let hit = huge_extents::pop::<P>(mapped, layout.align(), true, zlen);
            if !hit.is_null() {
                return hit;
            }
        }
        #[cfg(feature = "hardening")]
        {
            let p = unsafe { alloc_standalone(layout) };
            if !p.is_null() && zlen != 0 {
                unsafe { core::ptr::write_bytes(p, 0, zlen) };
            }
            p
        }
        #[cfg(not(feature = "hardening"))]
        unsafe {
            alloc_standalone(layout)
        }
    }

    pub(crate) unsafe fn big_dealloc_for<P: AllocPolicy>(ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            return;
        }
        #[cfg(feature = "profile")]
        crate::profile::note_big_dealloc();
        debug_assert!(
            !(uses_large_pool(layout) && layout.size() > 16384)
                || layout.size() == canonical_large_size(layout.size()),
            "non-canonical large layout"
        );
        if uses_large_pool(layout) {
            if let Some(bin_idx) = large_bucket_index(layout.size()) {
                if LARGE_BIN_TOTAL_BYTES.load(Ordering::Relaxed) + layout.size()
                    <= <P as AllocPolicy>::LARGE_BIN_MAX_BYTES
                {
                    let mut bin = lock(&LARGE_BINS_ARR[bin_idx].0);
                    if (bin.count + 1) * layout.size()
                        <= <P as AllocPolicy>::LARGE_BIN_PER_BIN_BYTES
                        && try_reserve_bin_bytes::<P>(layout.size())
                    {
                        let head = bin.head;
                        unsafe { *(ptr as *mut usize) = head };
                        bin.head = ptr as usize;
                        bin.count += 1;
                        return;
                    }
                }
            }
            let granules = align_up(layout.size(), OS_PAGE) / OS_PAGE;
            large_pool_free_for::<P>(ptr, granules);
        } else {
            maybe_decay_huge_cache::<P>();
            #[cfg(not(feature = "hardening"))]
            if huge_extents::uses_huge_cache(layout) {
                let mapped = align_up(layout.size().max(1), page_size());
                huge_extents::push::<P>(ptr, mapped);
                return;
            }
            unsafe { standalone_munmap(ptr, layout) };
        }
    }

    pub(crate) unsafe fn big_realloc_for<P: AllocPolicy>(
        ptr: *mut u8,
        old_layout: Layout,
        new_layout: Layout,
        copy_len: usize,
    ) -> *mut u8 {
        let old_pool = uses_large_pool(old_layout);
        let new_pool = uses_large_pool(new_layout);
        if old_pool && new_pool {
            let old_g = align_up(old_layout.size(), OS_PAGE) / OS_PAGE;
            let new_g = align_up(new_layout.size(), OS_PAGE) / OS_PAGE;
            if large_pool_try_realloc_in_place_for::<P>(ptr, old_g, new_g) {
                return ptr;
            }
        } else if !old_pool
            && !new_pool
            && !cfg!(feature = "hardening")
            // mremap preserves kernel-page alignment, so any request whose
            // alignment is <= the runtime page size keeps its guarantee after
            // a move. Using the hardcoded 4 KiB granule would wrongly disable
            // the optimization on 16/64 KiB-page kernels.
            && old_layout.align() <= page_size()
            && new_layout.align() <= page_size()
        {
            let old_mapped = align_up(old_layout.size().max(1), page_size());
            let new_mapped = align_up(new_layout.size().max(1), page_size());
            if old_mapped == new_mapped {
                return ptr;
            }
            let p = unsafe { raw_mremap(ptr, old_mapped, new_mapped, true) };
            if !p.is_null() {
                return p;
            }
        }
        let new_ptr = unsafe { big_alloc_for::<P>(new_layout) };
        if new_ptr.is_null() {
            return null_mut();
        }
        unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy_len) };
        unsafe { big_dealloc_for::<P>(ptr, old_layout) };
        new_ptr
    }

    /// Resize `ptr` strictly at the same address (never moving `ptr`).
    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn try_big_realloc_in_place_for<P: AllocPolicy>(
        ptr: *mut u8,
        old_layout: Layout,
        new_layout: Layout,
    ) -> bool {
        let old_pool = uses_large_pool(old_layout);
        let new_pool = uses_large_pool(new_layout);
        if old_pool && new_pool {
            let old_g = align_up(old_layout.size(), OS_PAGE) / OS_PAGE;
            let new_g = align_up(new_layout.size(), OS_PAGE) / OS_PAGE;
            return large_pool_try_realloc_in_place_for::<P>(ptr, old_g, new_g);
        }
        if !old_pool
            && !new_pool
            && !cfg!(feature = "hardening")
            && old_layout.align() <= page_size()
            && new_layout.align() <= page_size()
        {
            let old_mapped = align_up(old_layout.size().max(1), page_size());
            let new_mapped = align_up(new_layout.size().max(1), page_size());
            if old_mapped == new_mapped {
                return true;
            }
            let p = unsafe { raw_mremap(ptr, old_mapped, new_mapped, false) };
            return p == ptr;
        }
        false
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn atfork_prepare() {
        unsafe {
            SMALL_POOL.lock_raw();
            for b in &LARGE_BINS_ARR {
                b.0.lock_raw();
            }
            LARGE_POOL.lock_raw();
            #[cfg(not(feature = "hardening"))]
            HUGE_CACHE.lock_raw();
            #[cfg(feature = "hardening")]
            guarded_large_cache::CACHE.lock_raw();
            #[cfg(feature = "c-abi")]
            SEG_BITMAP_INIT_LOCK.lock_raw();
        }
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn atfork_parent() {
        unsafe {
            #[cfg(feature = "c-abi")]
            SEG_BITMAP_INIT_LOCK.unlock_raw();
            #[cfg(feature = "hardening")]
            guarded_large_cache::CACHE.unlock_raw();
            #[cfg(not(feature = "hardening"))]
            HUGE_CACHE.unlock_raw();
            LARGE_POOL.unlock_raw();
            for b in LARGE_BINS_ARR.iter().rev() {
                b.0.unlock_raw();
            }
            SMALL_POOL.unlock_raw();
        }
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn atfork_child() {
        unsafe {
            #[cfg(feature = "c-abi")]
            SEG_BITMAP_INIT_LOCK.unlock_fork_child();
            #[cfg(feature = "hardening")]
            guarded_large_cache::CACHE.unlock_fork_child();
            #[cfg(not(feature = "hardening"))]
            HUGE_CACHE.unlock_fork_child();
            LARGE_POOL.unlock_fork_child();
            for b in LARGE_BINS_ARR.iter().rev() {
                b.0.unlock_fork_child();
            }
            SMALL_POOL.unlock_fork_child();
        }
    }

    #[allow(dead_code)]
    pub(crate) const fn uses_direct_vm() -> bool {
        true
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn vm_alloc_raw(bytes: usize) -> *mut u8 {
        // Kernel-page rounding: `vm_free_raw` munmaps with the same rounding,
        // so both must agree on a 16/64 KiB-page host.
        let ptr = unsafe { raw_mmap(align_up(bytes.max(1), page_size())) };
        // `c-abi` grows its `LARGE_MAP` with this mapping; keep THP from
        // inflating it (best-effort, same trade-off as pool segments).
        advise_nohugepage(ptr, align_up(bytes.max(1), page_size()));
        ptr
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn vm_free_raw(ptr: *mut u8, bytes: usize) {
        if !ptr.is_null() && bytes != 0 {
            unsafe { raw_munmap(ptr, align_up(bytes, page_size())) };
        }
    }

    fn drain_small_dirty_pages() -> usize {
        #[derive(Clone, Copy)]
        struct SmallRun {
            seg_base: usize,
            mask: u32,
            start_slice: u8,
            len_slices: u8,
        }
        const EMPTY_RUN: SmallRun = SmallRun {
            seg_base: 0,
            mask: 0,
            start_slice: 0,
            len_slices: 0,
        };
        const BATCH_RUNS: usize = 64;

        let mut total_freed = 0usize;
        let max_rounds = {
            let pool = lock(&SMALL_POOL);
            pool.segs.len.saturating_mul(4).max(16)
        };
        for _ in 0..max_rounds {
            let mut runs = [EMPTY_RUN; BATCH_RUNS];
            let mut n_runs = 0usize;
            {
                let mut pool = lock(&SMALL_POOL);
                if pool.warm_dirty == 0 {
                    break;
                }
                let SmallPool {
                    segs, warm_dirty, ..
                } = &mut *pool;
                let len = segs.len;
                'seg_loop: for i in 0..len {
                    let seg = segs.get_mut(i);
                    let mut todo = seg.free_mask & seg.dirty_mask;
                    if todo == 0 {
                        continue;
                    }
                    let base = seg.base;
                    while todo != 0 {
                        if n_runs == BATCH_RUNS {
                            break 'seg_loop;
                        }
                        let start = todo.trailing_zeros() as usize;
                        let shifted = todo >> start;
                        let count = (!shifted).trailing_zeros() as usize;
                        let mask = if count == 32 {
                            u32::MAX
                        } else {
                            ((1u32 << count) - 1) << start
                        };
                        // Claim slices across lock drop so concurrent allocations cannot
                        // reuse a slice while `MADV_DONTNEED` is in flight.
                        seg.free_mask &= !mask;
                        seg.dirty_mask &= !mask;
                        *warm_dirty -= count;
                        runs[n_runs] = SmallRun {
                            seg_base: base,
                            mask,
                            start_slice: start as u8,
                            len_slices: count as u8,
                        };
                        n_runs += 1;
                        todo &= !mask;
                    }
                }
            }
            if n_runs == 0 {
                break;
            }
            let mut failed = [false; BATCH_RUNS];
            for r in 0..n_runs {
                let run = runs[r];
                let ptr = run.seg_base + (run.start_slice as usize) * PAGE_SIZE;
                let bytes = (run.len_slices as usize) * PAGE_SIZE;
                let advised = madvise_safe(ptr, bytes);
                if advised != 0 {
                    total_freed += advised;
                } else {
                    failed[r] = true;
                }
            }
            let mut unmap_addrs = [0usize; BATCH_RUNS];
            let mut n_unmap = 0usize;
            {
                let mut pool = lock(&SMALL_POOL);
                for r in 0..n_runs {
                    let run = runs[r];
                    if let Some(idx) = find_small_seg(&pool, run.seg_base) {
                        {
                            let seg = pool.segs.get_mut(idx);
                            seg.free_mask |= run.mask;
                            if failed[r] {
                                seg.dirty_mask |= run.mask;
                                pool.warm_dirty += run.len_slices as usize;
                            }
                        }
                        if pool.segs.get(idx).free_mask == SMALL_USER_MASK && pool.segs.len > 1 {
                            let dirty = pool.segs.get(idx).dirty_mask.count_ones() as usize;
                            pool.warm_dirty -= dirty;
                            pool.segs.remove(idx);
                            if pool.avail_hint >= pool.segs.len {
                                pool.avail_hint = 0;
                            }
                            let _ = set_seg_bitmap(run.seg_base, SEG_TAG_UNKNOWN);
                            unmap_addrs[n_unmap] = run.seg_base;
                            n_unmap += 1;
                        }
                    }
                }
            }
            for &addr in unmap_addrs.iter().take(n_unmap) {
                unsafe { raw_munmap(addr as *mut u8, SEG_SIZE) };
            }
        }
        total_freed
    }

    fn drain_large_dirty_pages(max_warm: usize) -> usize {
        drain_large_dirty_pages_with_page(max_warm, page_size())
    }

    fn drain_large_dirty_pages_with_page(max_warm: usize, kern_page: usize) -> usize {
        #[derive(Clone, Copy)]
        struct ClaimedSeg {
            seg_base: usize,
            prev_dirty: [u64; BITMAP_WORDS],
        }
        #[derive(Clone, Copy)]
        struct LargeRun {
            seg_idx: u8,
            start: u16,
            len: u16,
        }
        const EMPTY_SEG: ClaimedSeg = ClaimedSeg {
            seg_base: 0,
            prev_dirty: [0; BITMAP_WORDS],
        };
        const EMPTY_RUN: LargeRun = LargeRun {
            seg_idx: 0,
            start: 0,
            len: 0,
        };
        const BATCH_SEGS: usize = 8;
        const BATCH_RUNS: usize = 32;

        #[allow(clippy::too_many_arguments)]
        fn push_run(
            pool: &mut LargePool,
            seg_table_idx: usize,
            base: usize,
            run_start: usize,
            run_len: usize,
            csegs: &mut [ClaimedSeg; BATCH_SEGS],
            n_segs: &mut usize,
            seg_claimed_slot: &mut Option<usize>,
            runs: &mut [LargeRun; BATCH_RUNS],
            n_runs: &mut usize,
        ) -> bool {
            if *n_runs == BATCH_RUNS {
                return false;
            }
            let sidx = match *seg_claimed_slot {
                Some(s) => s,
                None => {
                    if *n_segs == BATCH_SEGS {
                        return false;
                    }
                    let s = *n_segs;
                    *n_segs += 1;
                    csegs[s].seg_base = base;
                    *seg_claimed_slot = Some(s);
                    s
                }
            };
            let (was_full, fc) = {
                let seg = pool.segs.get_mut(seg_table_idx);
                let was_full = seg.free_count as usize == GRANULES_PER_SEG - LARGE_META_GRANULES;
                let mut cleared = 0usize;
                for idx in run_start..(run_start + run_len) {
                    let w = idx >> 6;
                    let m = 1u64 << (idx & 63);
                    seg.free_bits[w] &= !m;
                    if seg.dirty_bits[w] & m != 0 {
                        csegs[sidx].prev_dirty[w] |= m;
                        seg.dirty_bits[w] &= !m;
                        cleared += 1;
                    }
                }
                seg.free_count -= run_len as u16;
                pool.warm_dirty -= cleared;
                (was_full, seg.free_count)
            };
            *pool.free_counts.get_mut(seg_table_idx) = fc;
            if *pool.max_runs.get(seg_table_idx) > fc {
                *pool.max_runs.get_mut(seg_table_idx) = fc;
            }
            if was_full {
                pool.empty_segs -= 1;
            }
            runs[*n_runs] = LargeRun {
                seg_idx: sidx as u8,
                start: run_start as u16,
                len: run_len as u16,
            };
            *n_runs += 1;
            true
        }

        let per_page = (kern_page / OS_PAGE).max(1);
        let mut total_freed = 0usize;
        let max_rounds = {
            let pool = lock(&LARGE_POOL);
            pool.segs.len.saturating_mul(4).max(16)
        };

        for _ in 0..max_rounds {
            let mut csegs = [EMPTY_SEG; BATCH_SEGS];
            let mut n_segs = 0usize;
            let mut runs = [EMPTY_RUN; BATCH_RUNS];
            let mut n_runs = 0usize;

            {
                let mut pool = lock(&LARGE_POOL);
                if pool.warm_dirty <= max_warm {
                    break;
                }
                let len = pool.segs.len;
                'outer: for i in 0..len {
                    if n_segs == BATCH_SEGS || n_runs == BATCH_RUNS || pool.warm_dirty <= max_warm {
                        break;
                    }
                    let base = pool.segs.get(i).base;
                    let mut cur_start = 0usize;
                    let mut cur_len = 0usize;
                    let mut seg_claimed_slot: Option<usize> = None;
                    let mut kstart = 0usize;
                    while kstart < GRANULES_PER_SEG {
                        let kcount = per_page.min(GRANULES_PER_SEG - kstart);
                        let (all_free, any_dirty) = {
                            let seg = pool.segs.get(i);
                            let mut af = true;
                            let mut ad = false;
                            for idx in kstart..(kstart + kcount) {
                                if !bit_test(&seg.free_bits, idx) {
                                    af = false;
                                    break;
                                }
                                if bit_test(&seg.dirty_bits, idx) {
                                    ad = true;
                                }
                            }
                            (af, ad)
                        };
                        if all_free && any_dirty {
                            if cur_len == 0 {
                                cur_start = kstart;
                            }
                            cur_len += kcount;
                        } else if cur_len != 0 {
                            if !push_run(
                                &mut pool,
                                i,
                                base,
                                cur_start,
                                cur_len,
                                &mut csegs,
                                &mut n_segs,
                                &mut seg_claimed_slot,
                                &mut runs,
                                &mut n_runs,
                            ) {
                                break 'outer;
                            }
                            cur_len = 0;
                            if pool.warm_dirty <= max_warm {
                                break 'outer;
                            }
                        }
                        kstart += kcount;
                    }
                    if cur_len != 0
                        && pool.warm_dirty > max_warm
                        && !push_run(
                            &mut pool,
                            i,
                            base,
                            cur_start,
                            cur_len,
                            &mut csegs,
                            &mut n_segs,
                            &mut seg_claimed_slot,
                            &mut runs,
                            &mut n_runs,
                        )
                    {
                        break 'outer;
                    }
                }
            }

            if n_runs == 0 {
                break;
            }

            let mut failed = [false; BATCH_RUNS];
            for r in 0..n_runs {
                let run = runs[r];
                let base = csegs[run.seg_idx as usize].seg_base;
                let ptr = base + (run.start as usize) * OS_PAGE;
                let len = (run.len as usize) * OS_PAGE;
                let end = (ptr + len) & !(kern_page - 1);
                let start = align_up(ptr, kern_page);
                let advised = advise_span((start, end));
                if advised != 0 {
                    total_freed += advised;
                } else {
                    failed[r] = true;
                }
            }

            let mut unmap_addrs = [0usize; BATCH_SEGS];
            let mut n_unmap = 0usize;
            {
                let mut pool = lock(&LARGE_POOL);
                for r in 0..n_runs {
                    let run = runs[r];
                    let sidx = run.seg_idx as usize;
                    let base = csegs[sidx].seg_base;
                    if let Some(i) = find_large_seg(&pool, base) {
                        let start = run.start as usize;
                        let len = run.len as usize;
                        let (now_full, fc) = {
                            let seg = pool.segs.get_mut(i);
                            set_bits(&mut seg.free_bits, start, len);
                            seg.free_count += len as u16;
                            (
                                seg.free_count as usize == GRANULES_PER_SEG - LARGE_META_GRANULES,
                                seg.free_count,
                            )
                        };
                        *pool.free_counts.get_mut(i) = fc;
                        *pool.max_runs.get_mut(i) = fc;
                        if now_full {
                            pool.empty_segs += 1;
                        }
                        if failed[r] {
                            let seg = pool.segs.get_mut(i);
                            let mut restored = 0usize;
                            for idx in start..(start + len) {
                                let w = idx >> 6;
                                let m = 1u64 << (idx & 63);
                                if csegs[sidx].prev_dirty[w] & m != 0
                                    && (seg.dirty_bits[w] & m == 0)
                                {
                                    seg.dirty_bits[w] |= m;
                                    restored += 1;
                                }
                            }
                            pool.warm_dirty += restored;
                        }
                    }
                }
                let empty_keep = if max_warm == 0 {
                    0
                } else {
                    MAX_EMPTY_LARGE_SEGS
                };
                for claimed in csegs.iter().take(n_segs) {
                    let base = claimed.seg_base;
                    if let Some(i) = find_large_seg(&pool, base) {
                        if *pool.free_counts.get(i) as usize
                            == GRANULES_PER_SEG - LARGE_META_GRANULES
                            && pool.empty_segs > empty_keep
                            && pool.segs.len > 1
                        {
                            let mut dirty = 0usize;
                            for &w in &pool.segs.get(i).dirty_bits {
                                dirty += w.count_ones() as usize;
                            }
                            pool.warm_dirty -= dirty;
                            pool.empty_segs -= 1;
                            pool.remove_seg(i);
                            if pool.avail_hint >= pool.segs.len {
                                pool.avail_hint = 0;
                            }
                            let _ = set_seg_bitmap(base, SEG_TAG_UNKNOWN);
                            unmap_addrs[n_unmap] = base;
                            n_unmap += 1;
                        }
                    }
                }
            }
            for &addr in unmap_addrs.iter().take(n_unmap) {
                unsafe { raw_munmap(addr as *mut u8, SEG_SIZE) };
            }
        }

        if max_warm == 0 {
            drain_empty_large_segs(false);
        }
        total_freed
    }

    fn drain_empty_large_segs(allow_zero: bool) -> bool {
        const FULL: usize = GRANULES_PER_SEG - LARGE_META_GRANULES;
        let min_keep_segs = usize::from(!allow_zero);
        let mut unmapped_any = false;
        loop {
            let mut unmap_addrs = [0usize; 16];
            let mut n_unmap = 0usize;
            {
                let mut pool = lock(&LARGE_POOL);
                if pool.empty_segs == 0 || pool.segs.len <= min_keep_segs {
                    break;
                }
                let mut i = pool.segs.len;
                while i > 0 && pool.segs.len > min_keep_segs && n_unmap < unmap_addrs.len() {
                    i -= 1;
                    if *pool.free_counts.get(i) as usize == FULL {
                        let base = pool.segs.get(i).base;
                        let mut dirty = 0usize;
                        for &w in &pool.segs.get(i).dirty_bits {
                            dirty += w.count_ones() as usize;
                        }
                        pool.warm_dirty -= dirty;
                        pool.empty_segs -= 1;
                        pool.remove_seg(i);
                        if pool.avail_hint >= pool.segs.len {
                            pool.avail_hint = 0;
                        }
                        let _ = set_seg_bitmap(base, SEG_TAG_UNKNOWN);
                        unmap_addrs[n_unmap] = base;
                        n_unmap += 1;
                    }
                }
            }
            if n_unmap == 0 {
                break;
            }
            unmapped_any = true;
            for &base in &unmap_addrs[..n_unmap] {
                unsafe { raw_munmap(base as *mut u8, SEG_SIZE) };
            }
        }
        unmapped_any
    }

    /// Unmap fully empty small segments (all 32 user slices free). Under OOM
    /// (`allow_zero = true`) the last retained segment is released too.
    fn drain_empty_small_segs(allow_zero: bool) -> bool {
        let min_keep = usize::from(!allow_zero);
        let mut unmapped_any = false;
        loop {
            let mut unmap_addrs = [0usize; 16];
            let mut n_unmap = 0usize;
            {
                let mut pool = lock(&SMALL_POOL);
                if pool.segs.len <= min_keep {
                    break;
                }
                let mut i = 0usize;
                while i < pool.segs.len && pool.segs.len > min_keep && n_unmap < unmap_addrs.len() {
                    if pool.segs.get(i).free_mask == SMALL_USER_MASK {
                        let seg = pool.segs.get(i);
                        let base = seg.base;
                        let dirty = seg.dirty_mask.count_ones() as usize;
                        pool.warm_dirty -= dirty;
                        pool.segs.remove(i);
                        if pool.avail_hint >= pool.segs.len {
                            pool.avail_hint = 0;
                        }
                        let _ = set_seg_bitmap(base, SEG_TAG_UNKNOWN);
                        unmap_addrs[n_unmap] = base;
                        n_unmap += 1;
                    } else {
                        i += 1;
                    }
                }
            }
            if n_unmap == 0 {
                break;
            }
            unmapped_any = true;
            for &base in &unmap_addrs[..n_unmap] {
                unsafe { raw_munmap(base as *mut u8, SEG_SIZE) };
            }
        }
        unmapped_any
    }

    /// Reclaim cached virtual segments/extents on OOM before failing `mmap`.
    ///
    /// Called only after the caller has dropped every pool lock; each helper
    /// takes its own lock and releases it before the next, so no lock order is
    /// inverted and `CENTRAL[c]` (possibly held by `alloc_small_page`) is never
    /// touched here.
    fn purge_cached_va_on_oom() -> bool {
        #[cfg(feature = "profile")]
        crate::profile::note_oom_purge();
        let mut freed = purge_huge_cache() != 0;
        if crate::active_purge_large_bins() != 0 {
            freed = true;
        }
        if drain_empty_large_segs(true) {
            freed = true;
        }
        if drain_empty_small_segs(true) {
            freed = true;
        }
        freed
    }

    /// `MADV_DONTNEED` every warm (free and dirty) pool slice/granule and
    /// return the number of bytes advised.
    ///
    /// Runs completely outside `SMALL_POOL` / `LARGE_POOL` locks during
    /// `MADV_DONTNEED` by temporarily claiming the slices/granules under lock,
    /// and coalesces contiguous free dirty ranges into single `madvise` syscalls.
    pub(crate) fn purge_warm_pools() -> usize {
        #[cfg(feature = "profile")]
        crate::profile::note_purge_warm_call();
        drain_small_dirty_pages() + drain_large_dirty_pages(0) + purge_huge_cache()
    }

    /// Release every block retained in per-bucket `LARGE_BINS_ARR` through the
    /// normal large-pool free path; returns the number of bytes released.
    ///
    /// Lock order: each `LARGE_BINS_ARR[idx]` lock is dropped before
    /// `large_pool_free` takes `LARGE_POOL`; runtime order is never inverted.
    pub(crate) fn purge_large_bins_for<P: AllocPolicy>() -> usize {
        #[cfg(feature = "profile")]
        crate::profile::note_purge_large_bin_call();
        let mut drained = [(0usize, 0usize); LARGE_BINS]; // (head, count)
        let mut bytes = 0usize;
        for idx in 0..LARGE_BINS {
            let mut bin = lock(&LARGE_BINS_ARR[idx].0);
            drained[idx] = (bin.head, bin.count);
            let bin_bytes = bin.count * bin_canonical_size(idx);
            *bin = LargeBin { head: 0, count: 0 };
            if bin_bytes != 0 {
                LARGE_BIN_TOTAL_BYTES.fetch_sub(bin_bytes, Ordering::AcqRel);
                bytes = bytes.saturating_add(bin_bytes);
            }
        }
        for (idx, &(mut node, _count)) in drained.iter().enumerate() {
            let granules = align_up(bin_canonical_size(idx), OS_PAGE) / OS_PAGE;
            while node != 0 {
                // SAFETY: a bin node is a free block whose first word is the
                // intrusive `next` link; read it before release makes it unmap-eligible.
                let next = unsafe { *(node as *const usize) };
                // SAFETY: the node was exclusively owned by the drained bin.
                large_pool_free_for::<P>(node as *mut u8, granules);
                node = next;
            }
        }
        bytes
    }

    #[cfg(test)]
    unsafe fn big_alloc(layout: Layout) -> *mut u8 {
        unsafe { big_alloc_for::<crate::Yimalloc>(layout) }
    }

    #[cfg(test)]
    #[cfg_attr(feature = "hardening", allow(dead_code))]
    unsafe fn big_dealloc(ptr: *mut u8, layout: Layout) {
        unsafe { big_dealloc_for::<crate::Yimalloc>(ptr, layout) }
    }

    #[cfg(test)]
    fn large_pool_free(ptr: *mut u8, granules: usize) {
        large_pool_free_for::<crate::Yimalloc>(ptr, granules)
    }

    #[cfg(test)]
    #[cfg_attr(feature = "hardening", allow(dead_code))]
    fn purge_large_bins() -> usize {
        purge_large_bins_for::<crate::Yimalloc>()
    }

    /// Test-only structural audit of both segment tables.
    ///
    /// The tables are the allocator's slowest-moving state and the part the
    /// production pass rewrote (sorted order + `insert_at`/`remove`). These
    /// checks assert the identities the rest of the code relies on but never
    /// states in one place: sort order, alignment, dirty ⊆ free, the dirty
    /// counters, and the `avail_hint` range.
    #[cfg(test)]
    pub(crate) fn check_pools() {
        {
            let pool = lock(&SMALL_POOL);
            let len = pool.segs.len;
            let mut prev_base = 0usize;
            let mut dirty_total = 0usize;
            for i in 0..len {
                let seg = pool.segs.get(i);
                assert_eq!(
                    seg.base % SEG_SIZE,
                    0,
                    "small pool: segment base not 2 MiB-aligned"
                );
                assert_eq!(
                    seg.free_mask & 1,
                    0,
                    "small pool: metadata slice 0 marked free"
                );
                assert_eq!(
                    seg.dirty_mask & 1,
                    0,
                    "small pool: metadata slice 0 marked dirty"
                );
                assert_eq!(
                    seg.free_mask & seg.dirty_mask,
                    seg.dirty_mask,
                    "small pool: dirty slice that is not free"
                );
                if i > 0 {
                    assert!(
                        seg.base > prev_base,
                        "small pool: segment bases not strictly ascending"
                    );
                }
                prev_base = seg.base;
                dirty_total += seg.dirty_mask.count_ones() as usize;
            }
            assert_eq!(
                dirty_total, pool.warm_dirty,
                "small pool: warm_dirty does not match the dirty bitmaps"
            );
            assert!(
                len == 0 || pool.avail_hint < len,
                "small pool: avail_hint out of range"
            );
        }
        {
            let pool = lock(&LARGE_POOL);
            let len = pool.segs.len;
            assert_eq!(
                pool.free_counts.len, len,
                "large pool: free_counts length mismatch"
            );
            assert_eq!(
                pool.max_runs.len, len,
                "large pool: max_runs length mismatch"
            );
            let mut prev_base = 0usize;
            let mut dirty_total = 0usize;
            let mut empty_total = 0usize;
            for i in 0..len {
                let seg = pool.segs.get(i);
                assert_eq!(
                    seg.base % SEG_SIZE,
                    0,
                    "large pool: segment base not 2 MiB-aligned"
                );
                #[cfg(feature = "c-abi")]
                {
                    assert_eq!(
                        seg.free_bits[0] & ((1u64 << LARGE_META_GRANULES) - 1),
                        0,
                        "large pool: metadata granule marked free"
                    );
                    assert_eq!(
                        seg.dirty_bits[0] & ((1u64 << LARGE_META_GRANULES) - 1),
                        0,
                        "large pool: metadata granule marked dirty"
                    );
                }
                if i > 0 {
                    assert!(
                        seg.base > prev_base,
                        "large pool: segment bases not strictly ascending"
                    );
                }
                prev_base = seg.base;
                let mut free = 0usize;
                let mut dirty = 0usize;
                for w in 0..BITMAP_WORDS {
                    assert_eq!(
                        seg.dirty_bits[w] & !seg.free_bits[w],
                        0,
                        "large pool: dirty granule that is not free"
                    );
                    free += seg.free_bits[w].count_ones() as usize;
                    dirty += seg.dirty_bits[w].count_ones() as usize;
                }
                assert_eq!(
                    free, seg.free_count as usize,
                    "large pool: free_count does not match free_bits"
                );
                assert_eq!(
                    *pool.free_counts.get(i),
                    seg.free_count,
                    "large pool: free_counts mirror does not match seg.free_count"
                );
                assert!(
                    *pool.max_runs.get(i) <= seg.free_count,
                    "large pool: max_runs hint exceeds seg.free_count"
                );
                assert!(
                    free <= GRANULES_PER_SEG - LARGE_META_GRANULES,
                    "large pool: free_count exceeds user granule capacity"
                );
                if free == GRANULES_PER_SEG - LARGE_META_GRANULES {
                    empty_total += 1;
                }
                dirty_total += dirty;
            }
            assert_eq!(
                empty_total, pool.empty_segs,
                "large pool: empty_segs does not match full-free segment count"
            );
            assert_eq!(
                dirty_total, pool.warm_dirty,
                "large pool: warm_dirty does not match the dirty bitmaps"
            );
            assert!(
                len == 0 || pool.avail_hint < len,
                "large pool: avail_hint out of range"
            );
        }
        {
            // Hold every bin lock in ascending index order (the same order as
            // `atfork_prepare`) so the sum and the global counter are one
            // consistent snapshot.
            let bins: [ForkMutexGuard<'_, LargeBin>; LARGE_BINS] =
                std::array::from_fn(|idx| lock(&LARGE_BINS_ARR[idx].0));
            let mut sum = 0usize;
            for (idx, bin) in bins.iter().enumerate() {
                let bin_size = bin_canonical_size(idx);
                assert_eq!(
                    large_bucket_index(bin_size),
                    Some(idx),
                    "large bins: canonical size does not round-trip to its bin"
                );
                let mut node = bin.head;
                let mut walked = 0usize;
                while node != 0 {
                    assert_eq!(node % OS_PAGE, 0, "large bins: block not granule-aligned");
                    walked += 1;
                    assert!(
                        walked <= 100_000,
                        "large bins: bin cycle (or runaway list) at index {idx}"
                    );
                    // SAFETY: every bin node is a free block whose first word is
                    // the intrusive `next` link; the cap above bounds the walk.
                    node = unsafe { *(node as *const usize) };
                }
                assert_eq!(
                    walked, bin.count,
                    "large bins: count does not match the list length at index {idx}"
                );
                assert!(
                    bin.count * bin_size <= LARGE_BIN_PER_BIN_BYTES,
                    "large bins: per-bin bytes exceed the per-bin warm cap"
                );
                sum += bin.count * bin_size;
            }
            let total = LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire);
            assert!(
                total <= LARGE_BIN_MAX_BYTES,
                "large bins: total_bytes exceeds the warm cap"
            );
            assert_eq!(
                sum, total,
                "large bins: total_bytes does not match sum of bin counts"
            );
        }
    }

    #[cfg(all(test, not(feature = "hardening")))]
    mod huge_decay_tests {
        use super::*;

        #[test]
        fn huge_cache_decays_on_large_only_workload() {
            let _ = purge_huge_cache();
            let cached_layout = Layout::from_size_align(3 * 1024 * 1024, 16).unwrap();
            let uncached_layout = Layout::from_size_align(10 * 1024 * 1024, 16).unwrap();
            let mut ptrs = Vec::new();
            for _ in 0..4 {
                let p = unsafe { big_alloc_for::<crate::Yimalloc>(cached_layout) };
                assert!(!p.is_null());
                ptrs.push(p);
            }
            for p in ptrs.drain(..) {
                unsafe { big_dealloc_for::<crate::Yimalloc>(p, cached_layout) };
            }
            assert!(
                huge_extents::cached_len() > 0,
                "HugeCache must retain cached extents before decay"
            );
            std::thread::sleep(std::time::Duration::from_millis(260));
            // Pure large-only traffic on >8 MiB extents (never enter HugeCache).
            for _ in 0..80 {
                let p = unsafe { big_alloc_for::<crate::Yimalloc>(uncached_layout) };
                assert!(!p.is_null());
                unsafe { big_dealloc_for::<crate::Yimalloc>(p, uncached_layout) };
            }
            assert_eq!(
                huge_extents::cached_len(),
                0,
                "stale HugeCache entries were not decayed by large-only traffic"
            );
            let _ = purge_huge_cache();
        }
    }

    #[cfg(all(test, not(feature = "hardening")))]
    mod purge_bin_tests {
        use super::*;

        /// `purge_large_bins` must drain every bin, report the exact byte
        /// total, and leave both caches self-consistent (bins empty, and
        /// `warm_dirty` still equal to the dirty bitmaps as `check_pools`
        /// asserts) so the following `purge_warm_pools` can finish the job.
        // Hardening routes large blocks to standalone mmap/munmap, so the
        // global large-bin cache is never populated (same reason the
        // System-backed path skips this test).
        #[test]
        fn purge_large_bins_drains_and_accounts() {
            let layout = Layout::from_size_align(64 * 1024, 16).unwrap();
            let baseline = LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire);
            let mut ptrs = Vec::new();
            for _ in 0..8 {
                let p = unsafe { big_alloc(layout) };
                assert!(!p.is_null(), "large alloc failed");
                ptrs.push(p);
            }
            for p in ptrs {
                unsafe { big_dealloc(p, layout) };
            }
            let before = LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire);
            assert!(
                before >= baseline + 8 * layout.size(),
                "bins did not retain the freed blocks: before={before} baseline={baseline}"
            );

            let released = purge_large_bins();
            assert_eq!(
                released, before,
                "purge_large_bins must report all bin bytes"
            );
            assert_eq!(
                LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire),
                0,
                "total_bytes not zeroed"
            );
            for (idx, slot) in LARGE_BINS_ARR.iter().enumerate() {
                let b = lock(&slot.0);
                assert!(
                    b.head == 0 && b.count == 0,
                    "bin {idx} still holds blocks after purge"
                );
            }
            // Also validates the `warm_dirty` bookkeeping inherited from
            // `large_pool_free` (big-dealloc fed the bins, so the pool saw
            // only the blocks that overflowed the warm bin cache).
            check_pools();
        }
    }

    #[cfg(test)]
    mod page_64k_tests {
        use super::*;

        /// Simulate a 64 KiB kernel page size (`per_page = 16` granules) when
        /// freeing blocks smaller than one kernel page (`16 KiB` = 4 granules).
        /// Coalescing adjacent free granules across whole 64 KiB pages must
        /// drop `warm_dirty` back below `MAX_WARM_LARGE_GRANULES`.
        #[test]
        fn large_pool_64k_subpage_warm_dirty_stays_bounded() {
            let mut ptrs = Vec::new();
            // Allocate > MAX_WARM_LARGE_GRANULES worth of 16 KiB (`4` granule) blocks.
            let n_blocks = (MAX_WARM_LARGE_GRANULES / 4) + 32;
            for _ in 0..n_blocks {
                let p = large_pool_alloc(4, false, 0);
                assert!(!p.is_null());
                unsafe { core::ptr::write_bytes(p, 0xA5, 4 * OS_PAGE) };
                ptrs.push(p);
            }
            for &p in &ptrs {
                let addr = p as usize;
                let seg_base = addr & !(SEG_SIZE - 1);
                let start = (addr - seg_base) / OS_PAGE;
                let mut pool = lock(&LARGE_POOL);
                if let Some(i) = find_large_seg(&pool, seg_base) {
                    let was_full =
                        *pool.free_counts.get(i) as usize == GRANULES_PER_SEG - LARGE_META_GRANULES;
                    let fc = {
                        let seg = pool.segs.get_mut(i);
                        set_bits(&mut seg.free_bits, start, 4);
                        set_bits(&mut seg.dirty_bits, start, 4);
                        seg.free_count += 4;
                        seg.free_count
                    };
                    *pool.free_counts.get_mut(i) = fc;
                    *pool.max_runs.get_mut(i) = fc;
                    if !was_full && fc as usize == GRANULES_PER_SEG - LARGE_META_GRANULES {
                        pool.empty_segs += 1;
                    }
                    pool.warm_dirty += 4;
                }
            }
            let before = lock(&LARGE_POOL).warm_dirty;
            assert!(before > MAX_WARM_LARGE_GRANULES);
            let freed = drain_large_dirty_pages_with_page(MAX_WARM_LARGE_GRANULES, 64 * 1024);
            assert!(freed > 0, "simulated 64K sweep must coalesce & advise");
            let after = lock(&LARGE_POOL).warm_dirty;
            assert!(
                after <= MAX_WARM_LARGE_GRANULES,
                "warm_dirty after 64K coalesced sweep ({after}) still exceeds cap ({MAX_WARM_LARGE_GRANULES})"
            );
            check_pools();
            let _ = drain_large_dirty_pages_with_page(0, 64 * 1024);
            check_pools();
        }
    }

    #[cfg(test)]
    mod fault_injection_tests {
        use super::*;

        struct FaultGuard;
        impl Drop for FaultGuard {
            fn drop(&mut self) {
                TEST_FAIL_MMAP.store(false, Ordering::SeqCst);
                TEST_FAIL_MPROTECT.store(false, Ordering::SeqCst);
                TEST_FAIL_MADVISE.store(false, Ordering::SeqCst);
            }
        }

        #[test]
        fn oom_mmap_fault_leaves_pools_and_live_blocks_intact() {
            let _g = FaultGuard;
            // Anchor a live block in LargePool first, then drain/clean caches so
            // allocations below hit the mmap path.
            let live = large_pool_alloc(16, true, 16 * OS_PAGE);
            assert!(!live.is_null());
            unsafe { core::ptr::write_bytes(live, 0x55, 16 * OS_PAGE) };
            let _ = purge_huge_cache();
            drain_empty_large_segs(false);

            TEST_FAIL_MMAP.store(true, Ordering::SeqCst);
            let fail_huge = unsafe {
                alloc_standalone(Layout::from_size_align(10 * 1024 * 1024, OS_PAGE).unwrap())
            };
            assert!(fail_huge.is_null(), "standalone OOM must return null");
            // Request an entire segment minus metadata so existing partial seg cannot satisfy.
            let fail_large = large_pool_alloc(GRANULES_PER_SEG - LARGE_META_GRANULES, false, 0);
            assert!(fail_large.is_null(), "large pool OOM must return null");
            // Request via big_alloc for a >8M huge layout as well.
            let fail_big =
                unsafe { big_alloc(Layout::from_size_align(12 * 1024 * 1024, 16).unwrap()) };
            assert!(fail_big.is_null(), "big_alloc OOM must return null");

            TEST_FAIL_MMAP.store(false, Ordering::SeqCst);
            // Live allocation preserved intact; pool invariants intact; allocator recovers.
            for off in 0..(16 * OS_PAGE) {
                assert_eq!(unsafe { *live.add(off) }, 0x55);
            }
            large_pool_free(live, 16);
            check_pools();

            let ok = unsafe { crate::raw_alloc(Layout::from_size_align(128, 16).unwrap()) };
            assert!(
                !ok.is_null(),
                "allocator must recover after OOM fault clears"
            );
            unsafe { crate::raw_dealloc(ok, Layout::from_size_align(128, 16).unwrap()) };
        }

        #[test]
        fn madvise_failure_preserves_dirty_accounting_conservatively() {
            let _g = FaultGuard;
            let mut ptrs = Vec::new();
            let count = (MAX_WARM_LARGE_GRANULES / 16) + 12;
            for _ in 0..count {
                let p = large_pool_alloc(16, false, 0);
                assert!(!p.is_null());
                unsafe { core::ptr::write_bytes(p, 0xAA, 16 * OS_PAGE) };
                ptrs.push(p);
            }
            TEST_FAIL_MADVISE.store(true, Ordering::SeqCst);
            for p in ptrs {
                large_pool_free(p, 16);
            }
            let _ = drain_large_dirty_pages(0);
            TEST_FAIL_MADVISE.store(false, Ordering::SeqCst);

            // Failed madvise must never drop dirty_bits; check_pools verifies exact invariants,
            // and subsequent zeroed allocation must still hand back all zeros.
            check_pools();
            let z = large_pool_alloc(16, true, 16 * OS_PAGE);
            assert!(!z.is_null());
            for off in 0..(16 * OS_PAGE) {
                assert_eq!(unsafe { *z.add(off) }, 0, "stale non-zero byte at {off}");
            }
            large_pool_free(z, 16);
            let _ = drain_large_dirty_pages(0);
            check_pools();
        }

        /// Regression: the cold path in `large_pool_free` used to add
        /// `warm_delta` to `seg.dirty_bits` and then subtract a `dirty_count`
        /// that included it from `pool.warm_dirty` without ever adding it. A
        /// fragmented segment that becomes full while `empty_segs` is at its
        /// cap and `madvise` fails underflowed/corrupted `warm_dirty`.
        #[test]
        fn warm_dirty_cold_unmap_branch_stays_exact_on_madvise_failure() {
            let _g = FaultGuard;
            const G: usize = 16;
            let full = GRANULES_PER_SEG - LARGE_META_GRANULES;
            let per_seg = full / G;

            // 1) Pre-populate partial segments first (allocating after the
            //    empty segments below would consume their free space).
            let partial_segs = 6usize;
            let mut blocks = Vec::new();
            for _ in 0..(partial_segs * per_seg) {
                let p = large_pool_alloc(G, false, 0);
                assert!(!p.is_null());
                unsafe { core::ptr::write_bytes(p, 0xA5, G * OS_PAGE) };
                blocks.push(p);
            }

            // 2) Create MAX_EMPTY_LARGE_SEGS full-free segments retained as
            //    hysteresis.
            let mut full_blocks = Vec::new();
            for _ in 0..MAX_EMPTY_LARGE_SEGS {
                let p = large_pool_alloc(full, false, 0);
                assert!(!p.is_null());
                unsafe { core::ptr::write_bytes(p, 0x5A, 4096) };
                full_blocks.push(p);
            }
            for p in full_blocks {
                large_pool_free(p, full);
            }
            {
                let pool = lock(&LARGE_POOL);
                assert_eq!(pool.empty_segs, MAX_EMPTY_LARGE_SEGS);
            }

            // 3) Free all but the last block of each partial segment with
            //    madvise failing so their dirty granules stay resident and
            //    `warm_dirty` climbs above the cap without being drained.
            TEST_FAIL_MADVISE.store(true, Ordering::SeqCst);
            let mut leftovers = Vec::new();
            for seg in 0..partial_segs {
                let base_idx = seg * per_seg;
                // Keep the last allocation of each group live as the segment's
                // final live block.
                for i in 0..(per_seg - 1) {
                    let p = blocks[base_idx + i];
                    large_pool_free(p, G);
                }
                leftovers.push(blocks[base_idx + per_seg - 1]);
            }
            {
                let pool = lock(&LARGE_POOL);
                assert!(
                    pool.warm_dirty > MAX_WARM_LARGE_GRANULES,
                    "setup did not exceed warm-dirty cap: {}",
                    pool.warm_dirty
                );
            }
            check_pools();

            // 4) Free the leftover block of one partial segment: this is the
            //    full-free cold path with warm_dirty + granules > cap and
            //    madvise failing (so warm_delta == granules). The buggy code
            //    subtracted the newly dirtied granules from warm_dirty.
            let target = leftovers.pop().unwrap();
            large_pool_free(target, G);
            check_pools();

            // Cleanup with madvise working again.
            TEST_FAIL_MADVISE.store(false, Ordering::SeqCst);
            for p in leftovers {
                large_pool_free(p, G);
            }
            let _ = drain_large_dirty_pages(0);
            let _ = drain_empty_large_segs(false);
            check_pools();
        }

        /// Fragmented dirty runs within one segment exercise multiple
        /// `push_run` calls for the same segment in a single drain batch.
        #[test]
        fn fragmented_dirty_runs_drain_preserves_invariants() {
            let _g = FaultGuard;
            const G: usize = 16;
            let full = GRANULES_PER_SEG - LARGE_META_GRANULES;
            let per_seg = full / G;
            let segs = 28usize; // >= half of ~28 segments exceeds the 24 MiB cap
            let mut blocks = Vec::new();
            for _ in 0..(segs * per_seg) {
                let p = large_pool_alloc(G, false, 0);
                assert!(!p.is_null());
                unsafe { core::ptr::write_bytes(p, 0x77, G * OS_PAGE) };
                blocks.push(p);
            }
            TEST_FAIL_MADVISE.store(true, Ordering::SeqCst);
            for (i, &p) in blocks.iter().enumerate() {
                if i % 2 == 0 {
                    large_pool_free(p, G);
                }
            }
            {
                let pool = lock(&LARGE_POOL);
                assert!(pool.warm_dirty > MAX_WARM_LARGE_GRANULES);
            }
            check_pools();
            let _ = drain_large_dirty_pages(MAX_WARM_LARGE_GRANULES);
            check_pools();
            TEST_FAIL_MADVISE.store(false, Ordering::SeqCst);
            for (i, &p) in blocks.iter().enumerate() {
                if i % 2 == 1 {
                    large_pool_free(p, G);
                }
            }
            let _ = drain_large_dirty_pages(0);
            let _ = drain_empty_large_segs(false);
            check_pools();
        }

        /// OOM purge must reclaim retained large-bin blocks and empty segments
        /// from both OS pools.
        #[cfg(not(feature = "hardening"))]
        #[test]
        fn oom_purge_drains_large_bins_and_empty_segments() {
            let _g = FaultGuard;
            let layout = Layout::from_size_align(64 * 1024, 16).unwrap();
            // Populate LARGE_BINS_ARR.
            let mut ptrs = Vec::new();
            for _ in 0..12 {
                let p = unsafe { big_alloc(layout) };
                assert!(!p.is_null());
                ptrs.push(p);
            }
            for p in ptrs {
                unsafe { big_dealloc(p, layout) };
            }
            assert!(LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire) > 0);
            let freed = purge_cached_va_on_oom();
            assert!(freed);
            assert_eq!(LARGE_BIN_TOTAL_BYTES.load(Ordering::Acquire), 0);
            check_pools();
        }

        #[cfg(feature = "hardening")]
        #[test]
        fn hardening_mprotect_failure_unmaps_cleanly_and_returns_null() {
            let _g = FaultGuard;
            TEST_FAIL_MPROTECT.store(true, Ordering::SeqCst);
            let p = unsafe { standalone_mmap(Layout::from_size_align(64 * 1024, 16).unwrap()) };
            assert!(
                p.is_null(),
                "mprotect failure must abort allocation cleanly"
            );
            TEST_FAIL_MPROTECT.store(false, Ordering::SeqCst);
        }
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri),
    not(feature = "system-backing")
)))]
mod imp {
    use crate::profiles::AllocPolicy;
    use core::alloc::{GlobalAlloc, Layout};
    use std::alloc::System;

    pub(crate) const PAGE_SIZE: usize = 64 * 1024;

    /// Kernel page size for C `valloc`/`pvalloc` rounding on the `System`-backed
    /// path (non-Linux, Miri, or `--features system-backing`). Linux 16/64 KiB
    /// kernels running with `system-backing` must still report the real
    /// `AT_PAGESZ` so `valloc`/`pvalloc` honour the platform page alignment.
    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    #[inline]
    pub(crate) fn page_size() -> usize {
        #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
        {
            const AT_PAGESZ: core::ffi::c_ulong = 6;
            extern "C" {
                fn getauxval(type_: core::ffi::c_ulong) -> core::ffi::c_ulong;
            }
            // SAFETY: `getauxval` reads loader state without allocating.
            let v = unsafe { getauxval(AT_PAGESZ) } as usize;
            if v.is_power_of_two() && (4096..=65536).contains(&v) {
                return v;
            }
        }
        4096
    }

    /// No warm OS pools on the `System`-backed path.
    #[inline]
    pub(crate) fn purge_warm_pools() -> usize {
        #[cfg(feature = "profile")]
        crate::profile::note_purge_warm_call();
        0
    }

    #[cfg(feature = "c-abi")]
    pub(crate) const SEG_TAG_SMALL: u8 = 1;
    #[cfg(feature = "c-abi")]
    pub(crate) const SEG_TAG_LARGE: u8 = 2;

    #[cfg(feature = "c-abi")]
    #[inline(always)]
    pub(crate) fn seg_bitmap_tag(_ptr: usize) -> u8 {
        0
    }

    #[cfg(feature = "c-abi")]
    #[inline(always)]
    pub(crate) unsafe fn large_seg_set_meta(_addr: usize, _req_size: usize, _align: usize) {}

    #[cfg(feature = "c-abi")]
    #[inline(always)]
    pub(crate) unsafe fn large_seg_lookup_meta(_addr: usize) -> Option<(usize, usize)> {
        None
    }

    #[cfg(feature = "c-abi")]
    #[inline(always)]
    pub(crate) unsafe fn large_seg_usable_size(_addr: usize) -> Option<usize> {
        None
    }

    #[cfg(feature = "c-abi")]
    #[inline(always)]
    pub(crate) unsafe fn large_seg_take_meta(_addr: usize) -> Option<(usize, usize)> {
        None
    }

    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn seg_bitmap_contains_small_page(_ptr: usize) -> bool {
        false
    }

    /// No `getrandom` on the `System`-backed path (non-Linux, Miri, or
    /// `system-backing`); the hardening cookie falls back to address mixing.
    #[cfg_attr(not(feature = "hardening"), allow(dead_code))]
    #[inline(always)]
    pub(crate) fn random_seed() -> Option<u64> {
        None
    }

    pub(crate) fn alloc_small_page_for<P: AllocPolicy>() -> *mut u8 {
        #[cfg(feature = "profile")]
        crate::profile::note_small_page_alloc();
        let Ok(layout) = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) else {
            return core::ptr::null_mut();
        };
        unsafe { System.alloc(layout) }
    }

    pub(crate) unsafe fn free_small_page_for<P: AllocPolicy>(ptr: *mut u8) {
        #[cfg(feature = "profile")]
        crate::profile::note_small_page_free();
        if let Ok(layout) = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) {
            unsafe { System.dealloc(ptr, layout) };
        }
    }

    pub(crate) unsafe fn big_alloc_for<P: AllocPolicy>(layout: Layout) -> *mut u8 {
        #[cfg(feature = "profile")]
        crate::profile::note_big_alloc();
        unsafe { System.alloc(layout) }
    }

    pub(crate) unsafe fn big_alloc_zeroed_for<P: AllocPolicy>(
        layout: Layout,
        _zero_len: usize,
    ) -> *mut u8 {
        #[cfg(feature = "profile")]
        crate::profile::note_big_alloc_zeroed();
        unsafe { System.alloc_zeroed(layout) }
    }

    pub(crate) unsafe fn big_dealloc_for<P: AllocPolicy>(ptr: *mut u8, layout: Layout) {
        #[cfg(feature = "profile")]
        crate::profile::note_big_dealloc();
        unsafe { System.dealloc(ptr, layout) };
    }

    pub(crate) unsafe fn big_realloc_for<P: AllocPolicy>(
        ptr: *mut u8,
        old_layout: Layout,
        new_layout: Layout,
        copy_len: usize,
    ) -> *mut u8 {
        if old_layout == new_layout {
            return ptr;
        }
        if old_layout.align() <= 16 && new_layout.align() <= 16 {
            let p = unsafe { System.realloc(ptr, old_layout, new_layout.size()) };
            if !p.is_null() {
                return p;
            }
        }
        let new_ptr = unsafe { System.alloc(new_layout) };
        if new_ptr.is_null() {
            return core::ptr::null_mut();
        }
        unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy_len) };
        unsafe { System.dealloc(ptr, old_layout) };
        new_ptr
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn try_big_realloc_in_place_for<P: AllocPolicy>(
        _ptr: *mut u8,
        old_layout: Layout,
        new_layout: Layout,
    ) -> bool {
        old_layout == new_layout
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn atfork_prepare() {}
    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn atfork_parent() {}
    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn atfork_child() {}

    #[allow(dead_code)]
    pub(crate) const fn uses_direct_vm() -> bool {
        false
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn vm_alloc_raw(bytes: usize) -> *mut u8 {
        let Ok(l) = Layout::from_size_align(bytes.max(1), 16) else {
            return core::ptr::null_mut();
        };
        unsafe { System.alloc(l) }
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn vm_free_raw(ptr: *mut u8, bytes: usize) {
        if !ptr.is_null() && bytes != 0 {
            if let Ok(l) = Layout::from_size_align(bytes, 16) {
                unsafe { System.dealloc(ptr, l) };
            }
        }
    }

    /// No retained large-bin blocks on the `System`-backed path.
    #[inline]
    pub(crate) fn purge_large_bins_for<P: AllocPolicy>() -> usize {
        #[cfg(feature = "profile")]
        crate::profile::note_purge_large_bin_call();
        0
    }
}

/// Only the `hardening-light` (and above) builds consume the CSPRNG seed.
#[cfg(feature = "hardening-light")]
pub(crate) use imp::random_seed;
#[allow(unused_imports)]
pub(crate) use imp::{
    alloc_small_page_for, atfork_child, atfork_parent, atfork_prepare, big_alloc_for,
    big_alloc_zeroed_for, big_dealloc_for, big_realloc_for, free_small_page_for, page_size,
    purge_large_bins_for, purge_warm_pools, seg_bitmap_contains_small_page,
    try_big_realloc_in_place_for, uses_direct_vm, vm_alloc_raw, vm_free_raw,
};

/// Default-profile wrapper: allocate one 64 KiB small page.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn alloc_small_page() -> *mut u8 {
    imp::alloc_small_page_for::<crate::Yimalloc>()
}

/// Default-profile wrapper: free one 64 KiB small page.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) unsafe fn free_small_page(ptr: *mut u8) {
    unsafe { imp::free_small_page_for::<crate::Yimalloc>(ptr) }
}

/// Default-profile wrapper: allocate a big object.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) unsafe fn big_alloc(layout: core::alloc::Layout) -> *mut u8 {
    unsafe { imp::big_alloc_for::<crate::Yimalloc>(layout) }
}

/// Default-profile wrapper: allocate a zeroed big object.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) unsafe fn big_alloc_zeroed(layout: core::alloc::Layout, zero_len: usize) -> *mut u8 {
    unsafe { imp::big_alloc_zeroed_for::<crate::Yimalloc>(layout, zero_len) }
}

/// Default-profile wrapper: free a big object.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) unsafe fn big_dealloc(ptr: *mut u8, layout: core::alloc::Layout) {
    unsafe { imp::big_dealloc_for::<crate::Yimalloc>(ptr, layout) }
}

/// Default-profile wrapper: reallocate a big object.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) unsafe fn big_realloc(
    ptr: *mut u8,
    old_layout: core::alloc::Layout,
    new_layout: core::alloc::Layout,
    copy_len: usize,
) -> *mut u8 {
    unsafe { imp::big_realloc_for::<crate::Yimalloc>(ptr, old_layout, new_layout, copy_len) }
}

/// Default-profile wrapper: in-place big realloc probe.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) unsafe fn try_big_realloc_in_place(
    ptr: *mut u8,
    old_layout: core::alloc::Layout,
    new_layout: core::alloc::Layout,
) -> bool {
    unsafe { imp::try_big_realloc_in_place_for::<crate::Yimalloc>(ptr, old_layout, new_layout) }
}

/// Default-profile wrapper: purge sharded large bins.
#[allow(dead_code)]
pub(crate) fn purge_large_bins() -> usize {
    imp::purge_large_bins_for::<crate::Yimalloc>()
}
#[cfg(feature = "c-abi")]
pub(crate) use imp::{
    large_seg_lookup_meta, large_seg_set_meta, large_seg_take_meta, large_seg_usable_size,
    seg_bitmap_tag, SEG_TAG_LARGE, SEG_TAG_SMALL,
};

#[cfg(all(
    test,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri),
    not(feature = "system-backing")
))]
mod tests {
    use super::*;
    use core::alloc::Layout;

    #[test]
    fn small_pool_round_trip_and_bitmap() {
        let p1 = alloc_small_page();
        let p2 = alloc_small_page();
        assert!(!p1.is_null() && !p2.is_null());
        assert_ne!(p1, p2);
        assert_eq!((p1 as usize) % imp::PAGE_SIZE, 0);
        assert_eq!((p2 as usize) % imp::PAGE_SIZE, 0);
        #[cfg(feature = "c-abi")]
        {
            assert!(seg_bitmap_contains_small_page(p1 as usize));
            assert!(seg_bitmap_contains_small_page((p2 as usize) + 123));
            assert_eq!(seg_bitmap_tag(p1 as usize), SEG_TAG_SMALL);
            // Unmapped 48-bit & 57-bit (LA57) pointers must safely resolve to 0 (unknown).
            assert_eq!(seg_bitmap_tag(0x0000_7F00_0000_0000usize), 0);
            assert_eq!(seg_bitmap_tag(0x0080_0000_0000_0000usize), 0);
            assert_eq!(seg_bitmap_tag(usize::MAX), 0);

            #[cfg(not(feature = "hardening"))]
            {
                let llayout = Layout::from_size_align(64 * 1024, 16).unwrap();
                let lp = unsafe { big_alloc(llayout) };
                assert!(!lp.is_null());
                assert_eq!(seg_bitmap_tag(lp as usize), SEG_TAG_LARGE);
                unsafe {
                    large_seg_set_meta(lp as usize, 50_000, 16);
                    assert_eq!(large_seg_lookup_meta(lp as usize), Some((50_000, 16)));
                    assert_eq!(large_seg_usable_size(lp as usize), Some(65_536));
                    assert_eq!(large_seg_take_meta(lp as usize), Some((50_000, 16)));
                    assert_eq!(large_seg_take_meta(lp as usize), None);
                    big_dealloc(lp, llayout);
                }
            }
        }
        unsafe {
            core::ptr::write_bytes(p1, 0xA5, imp::PAGE_SIZE);
            core::ptr::write_bytes(p2, 0x5A, imp::PAGE_SIZE);
            free_small_page(p1);
            free_small_page(p2);
        }
    }

    /// The segment tables must satisfy their structural identities at rest.
    #[test]
    fn pool_invariants_hold_on_clean_state() {
        imp::check_pools();
    }

    /// Sorted order and the dirty counters must survive segments being added
    /// and removed from arbitrary positions (the `insert_at` / `remove` path
    /// that replaced `swap_remove`).
    #[test]
    fn pool_invariants_hold_across_segment_create_and_destroy() {
        // 96 pages => 3 segments; release and re-acquire in a shuffled order.
        let mut pages: Vec<*mut u8> = (0..96).map(|_| alloc_small_page()).collect();
        assert!(pages.iter().all(|p| !p.is_null()));
        imp::check_pools();

        let mut order: Vec<usize> = (0..pages.len()).collect();
        let mut seed = 0x5EED_1234_ABCD_0001u64;
        for i in (1..order.len()).rev() {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let j = ((seed >> 33) as usize) % (i + 1);
            order.swap(i, j);
        }
        // Free most of them, keeping a few alive so segments are partially used.
        for &i in &order[..80] {
            unsafe { free_small_page(pages[i]) };
            pages[i] = core::ptr::null_mut();
        }
        imp::check_pools();

        // Re-acquire into the holes; the table must stay sorted and exact.
        for i in 0..80 {
            let p = alloc_small_page();
            assert!(!p.is_null(), "re-acquire {i} failed");
            imp::check_pools();
        }
        for p in pages {
            if !p.is_null() {
                unsafe { free_small_page(p) };
            }
        }
        imp::check_pools();
    }

    /// Large-pool free-bit merging must keep `free_count` and the dirty subset
    /// relation exact through alloc/up-realloc/down-realloc cycles.
    ///
    /// Every layout is a *canonical* large bucket size (the real caller contract
    /// from `big_sys_layout`), so the granule counts requested at alloc and
    /// returned at dealloc agree, and in-place resize exercises `claim_run` /
    /// tail release rather than raw-size bin injection.
    #[test]
    fn pool_invariants_hold_for_large_granules() {
        // 20 KiB .. 900 KiB; each request maps to an exact bucket canonical size.
        for &kb in &[20usize, 64, 200, 400, 900] {
            let base = imp::canonical_large_size(kb * 1024);
            let Some(idx) = imp::large_bucket_index(base) else {
                panic!("{base} B is not a large-pool size");
            };
            let base_layout = Layout::from_size_align(base, 16).unwrap();
            // Stay inside the pool: skip the grow step for the largest bucket.
            let up = if idx + 1 < imp::LARGE_BINS {
                Some(imp::bin_canonical_size(idx + 1))
            } else {
                None
            };
            let down = if idx > 0 {
                Some(imp::bin_canonical_size(idx - 1))
            } else {
                None
            };

            let mut live = Vec::new();
            for _ in 0..6 {
                let p = unsafe { big_alloc(base_layout) };
                assert!(!p.is_null(), "large alloc {base} B failed");
                unsafe { core::ptr::write_bytes(p, 0xC3, 16) };
                live.push(p);
            }
            imp::check_pools();

            for &p in &live {
                let mut cur = p;
                let mut cur_layout = base_layout;
                if let Some(up) = up {
                    let up_layout = Layout::from_size_align(up, 16).unwrap();
                    let q = unsafe { big_realloc(cur, cur_layout, up_layout, cur_layout.size()) };
                    assert!(!q.is_null(), "large grow {base} -> {up} failed");
                    let head = unsafe { core::slice::from_raw_parts(q, 16) };
                    assert!(head.iter().all(|&b| b == 0xC3), "grow lost prefix bytes");
                    cur = q;
                    cur_layout = up_layout;
                }
                // Shrink back to the original bucket, verifying the prefix.
                let r = unsafe { big_realloc(cur, cur_layout, base_layout, base_layout.size()) };
                assert!(!r.is_null(), "large shrink -> {base} failed");
                let head = unsafe { core::slice::from_raw_parts(r, 16) };
                assert!(head.iter().all(|&b| b == 0xC3), "shrink lost prefix bytes");
                cur = r;
                cur_layout = base_layout;
                if let Some(down) = down {
                    let down_layout = Layout::from_size_align(down, 16).unwrap();
                    let s =
                        unsafe { big_realloc(cur, cur_layout, down_layout, down_layout.size()) };
                    assert!(!s.is_null(), "large shrink {base} -> {down} failed");
                    let head = unsafe { core::slice::from_raw_parts(s, 16) };
                    assert!(
                        head.iter().all(|&b| b == 0xC3),
                        "down-shrink lost prefix bytes"
                    );
                    cur = s;
                    cur_layout = down_layout;
                }
                // SAFETY: `cur` is live with exactly `cur_layout`.
                unsafe { big_dealloc(cur, cur_layout) };
                imp::check_pools();
            }
            assert_eq!(live.len(), 6);
        }
    }

    /// Bins only hold blocks whose layout buckets them; the bin stacks must
    /// stay disjoint from the pool free bits.
    #[test]
    fn pool_invariants_hold_when_blocks_go_through_bins() {
        let layout = Layout::from_size_align(64 * 1024, 16).unwrap();
        // Free enough blocks to populate the bin, then re-allocate them.
        let mut ptrs = Vec::new();
        for _ in 0..8 {
            let p = unsafe { big_alloc(layout) };
            assert!(!p.is_null());
            ptrs.push(p);
        }
        for p in ptrs {
            unsafe { big_dealloc(p, layout) };
        }
        imp::check_pools();
        let mut again = Vec::new();
        for _ in 0..8 {
            let p = unsafe { big_alloc(layout) };
            assert!(!p.is_null());
            again.push(p);
        }
        imp::check_pools();
        for p in again {
            unsafe { big_dealloc(p, layout) };
        }
        imp::check_pools();
    }

    #[test]
    fn big_alloc_zeroed_and_realloc_in_place() {
        let l1 = Layout::from_size_align(32 * 1024, 16).unwrap();
        let l2 = Layout::from_size_align(64 * 1024, 16).unwrap();
        let l3 = Layout::from_size_align(24 * 1024, 16).unwrap();
        let p = unsafe { big_alloc_zeroed(l1, l1.size()) };
        assert!(!p.is_null());
        let slice = unsafe { core::slice::from_raw_parts(p, l1.size()) };
        assert!(slice.iter().all(|&b| b == 0));
        unsafe { core::ptr::write_bytes(p, 0x77, l1.size()) };
        let q = unsafe { big_realloc(p, l1, l2, l1.size()) };
        assert!(!q.is_null());
        assert!(unsafe { core::slice::from_raw_parts(q, l1.size()) }
            .iter()
            .all(|&b| b == 0x77));
        let r = unsafe { big_realloc(q, l2, l3, l3.size()) };
        assert!(!r.is_null());
        assert!(unsafe { core::slice::from_raw_parts(r, l3.size()) }
            .iter()
            .all(|&b| b == 0x77));
        unsafe { big_dealloc(r, l3) };
    }
}
