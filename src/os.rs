//! OS virtual-memory backing for small 64 KiB pages and large allocations.
//!
//! On Linux (`x86_64` and `aarch64`, outside Miri unless `system-backing` is
//! enabled), `yimalloc` talks directly to the kernel via `mmap` / `munmap` /
//! `madvise(MADV_DONTNEED)` / `mremap` (and `mprotect` under `hardening`) using
//! inline syscalls — zero `libc` crate dependency and zero risk of `GlobalAlloc`
//! or `LD_PRELOAD` recursion.
//!
//! * **Small pages (`64 KiB`):** Sub-allocated from 2 MiB-aligned segments
//!   (`SmallSegmentPool`) with O(1) dirty/free cursors and immediate
//!   `MADV_DONTNEED` decommit above a warm cache (`64 * 64 KiB = 4 MiB`), avoiding
//!   glibc `posix_memalign` metadata overhead (~8 KiB/page).
//! * **Large objects (`16 KiB ..= 1 MiB`, `align <= 4096`):** Backed by a
//!   global O(1) bucket cache (`LargeBins`, capped at 8 MiB warm) over
//!   4 KiB-granular `LargeSegmentPool` segments (`2 MiB`, warm dirty cap 16 MiB),
//!   eliminating `mmap`/`munmap` churn during live workloads and supporting in-place `realloc`.
//! * **Huge / over-aligned objects:** Direct `mmap` / `munmap` / `mremap` (with
//!   optional `PROT_NONE` guard pages under `--features hardening`).
//!
//! On non-Linux targets, Miri, or `--features system-backing`, every operation
//! delegates cleanly to `std::alloc::System`.

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri),
    not(feature = "system-backing")
))]
mod imp {
    use crate::sync::{ForkMutex, ForkMutexGuard};
    use core::alloc::Layout;
    use core::arch::asm;
    use core::cell::Cell;
    use core::ptr::null_mut;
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
    const SEG_SIZE: usize = 2 * 1024 * 1024; // 2 MiB
    #[cfg(feature = "c-abi")]
    const SEG_SHIFT: u32 = 21;
    const GRANULES_PER_SEG: usize = SEG_SIZE / OS_PAGE; // 512
    const BITMAP_WORDS: usize = GRANULES_PER_SEG / 64; // 8

    /// Global O(1) large-bucket cache parameters (`(16 KiB ..= 1 MiB]`).
    pub(crate) const LARGE_BINS: usize = 12;
    const LARGE_BIN_MAX_BYTES: usize = 8 * 1024 * 1024;
    const LARGE_POOL_MAX: usize = 1024 * 1024;

    /// Small-page slice dirty retention cap (`64 * 64 KiB = 4 MiB`).
    const MAX_WARM_SMALL_SLICES: usize = 64;
    /// Large-pool segment dirty retention cap (`4096 * 4 KiB = 16 MiB`).
    const MAX_WARM_LARGE_GRANULES: usize = 4096;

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
        let page = detect_page_size().unwrap_or(FALLBACK_PAGE);
        PAGE_SIZE_CACHE.store(page, Ordering::Release);
        page
    }

    /// Parse `AT_PAGESZ` out of `/proc/self/auxv`.
    fn detect_page_size() -> Option<usize> {
        const O_RDONLY: usize = 0;
        const AT_FDCWD: usize = (-100isize) as usize;
        const AT_NULL: usize = 0;
        const AT_PAGESZ: usize = 6;

        let path = b"/proc/self/auxv\0";
        // SAFETY: NUL-terminated path lives on this stack frame, `O_RDONLY` and
        // a zeroed mode are the documented `openat` arguments.
        let fd = unsafe {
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
        if !is_syscall_ok(fd) {
            return None;
        }

        let mut buf = [0u8; 4096];
        let word = core::mem::size_of::<usize>();
        let pair = 2 * word;
        let mut have = 0usize;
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
            if !is_syscall_ok(n) || n == 0 {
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

    /// 48-bit Linux user-space VA ceiling (`256 TiB`, required on `aarch64`
    /// where `TTBR0` uses bit 47 for top-down `mmap`) -> `2^27` 2 MiB segments
    /// -> 16 MiB virtual bitmap (lazy-faulted, zero RSS until touched).
    #[cfg(feature = "c-abi")]
    const SEG_BITMAP_BITS: usize = 1usize << (48 - SEG_SHIFT);
    #[cfg(feature = "c-abi")]
    const SEG_BITMAP_WORDS: usize = SEG_BITMAP_BITS / 64;
    #[cfg(feature = "c-abi")]
    const SEG_BITMAP_BYTES: usize = SEG_BITMAP_WORDS * 8;

    #[cfg_attr(not(feature = "hardening"), allow(dead_code))]
    const PROT_NONE: usize = 0;
    const PROT_READ: usize = 1;
    const PROT_WRITE: usize = 2;
    const MAP_PRIVATE: usize = 2;
    const MAP_ANONYMOUS: usize = 32;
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
    }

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

    #[inline]
    pub(crate) unsafe fn raw_mmap(len: usize) -> *mut u8 {
        if len == 0 {
            return null_mut();
        }
        let ret = unsafe {
            syscall6(
                sys::SYS_MMAP,
                0,
                len,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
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
    #[cfg_attr(not(feature = "hardening"), allow(dead_code))]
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

    // --------------------------------------------------- lock-free 2 MiB small-segment bitmap (`c-abi`)

    #[cfg(feature = "c-abi")]
    static SEG_BITMAP_PTR: AtomicPtr<AtomicU64> = AtomicPtr::new(null_mut());
    #[cfg(feature = "c-abi")]
    static SEG_BITMAP_INIT_LOCK: ForkMutex<()> = ForkMutex::new(());

    #[cfg(feature = "c-abi")]
    fn ensure_seg_bitmap() -> *const AtomicU64 {
        let p = SEG_BITMAP_PTR.load(Ordering::Acquire);
        if !p.is_null() {
            return p;
        }
        let _g = lock(&SEG_BITMAP_INIT_LOCK);
        let p = SEG_BITMAP_PTR.load(Ordering::Relaxed);
        if !p.is_null() {
            return p;
        }
        let mem = unsafe { raw_mmap(SEG_BITMAP_BYTES) } as *mut AtomicU64;
        if mem.is_null() {
            return null_mut();
        }
        SEG_BITMAP_PTR.store(mem, Ordering::Release);
        mem
    }

    #[inline]
    fn set_seg_bitmap(seg_base: usize, active: bool) -> bool {
        #[cfg(feature = "c-abi")]
        {
            let idx = seg_base >> SEG_SHIFT;
            if idx >= SEG_BITMAP_BITS {
                return false;
            }
            let bmp = ensure_seg_bitmap();
            if bmp.is_null() {
                return false;
            }
            let word_idx = idx >> 6;
            let bit = 1u64 << (idx & 63);
            // SAFETY: `word_idx < SEG_BITMAP_WORDS`, mapped for the process lifetime.
            let word = unsafe { &*bmp.add(word_idx) };
            if active {
                word.fetch_or(bit, Ordering::Release);
            } else {
                word.fetch_and(!bit, Ordering::Release);
            }
            true
        }
        #[cfg(not(feature = "c-abi"))]
        {
            let _ = (seg_base, active);
            true
        }
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    #[inline(always)]
    pub(crate) fn seg_bitmap_contains_small_page(ptr: usize) -> bool {
        #[cfg(feature = "c-abi")]
        {
            let bmp = SEG_BITMAP_PTR.load(Ordering::Acquire);
            if bmp.is_null() {
                return false;
            }
            let idx = ptr >> SEG_SHIFT;
            if idx >= SEG_BITMAP_BITS {
                return false;
            }
            let word_idx = idx >> 6;
            let bit = 1u64 << (idx & 63);
            // SAFETY: `word_idx < SEG_BITMAP_WORDS`.
            let w = unsafe { (&*bmp.add(word_idx)).load(Ordering::Acquire) };
            (w & bit) != 0
        }
        #[cfg(not(feature = "c-abi"))]
        {
            let _ = ptr;
            false
        }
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
                    unsafe { raw_mmap(new_bytes) }
                } else {
                    unsafe { raw_mremap(self.extra as *mut u8, old_bytes, new_bytes, true) }
                } as *mut T;
                if new_mem.is_null() {
                    return None;
                }
                self.extra = new_mem;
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

    pub(crate) fn alloc_small_page() -> *mut u8 {
        #[cfg(feature = "c-abi")]
        if ensure_seg_bitmap().is_null() {
            return null_mut();
        }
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
        let mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
        if mem.is_null() {
            return null_mut();
        }
        // Refuse THP for the segment: one touched 64 KiB slice must not pull in
        // a 2 MiB huge page that inflates idle RSS. Best-effort hint.
        advise_nohugepage(mem, SEG_SIZE);
        let seg_base = mem as usize;
        if !set_seg_bitmap(seg_base, true) {
            unsafe { raw_munmap(mem, SEG_SIZE) };
            return null_mut();
        }
        // Keep `segs` sorted by `base` so `find_small_seg` can binary search.
        let pos = small_insert_pos(&pool, seg_base);
        if pool.segs.insert_at(
            pos,
            SmallSeg {
                base: seg_base,
                free_mask: !1u32, // slice 0 taken
                dirty_mask: 0,
            },
        ) {
            pool.avail_hint = pos;
        } else {
            let _ = set_seg_bitmap(seg_base, false);
            unsafe { raw_munmap(mem, SEG_SIZE) };
            return null_mut();
        }
        mem
    }

    pub(crate) unsafe fn free_small_page(ptr: *mut u8) {
        if ptr.is_null() {
            return;
        }
        let addr = ptr as usize;
        let seg_base = addr & !(SEG_SIZE - 1);
        let slice = (addr - seg_base) / PAGE_SIZE;
        let bit = 1u32 << slice;

        {
            let mut pool = lock(&SMALL_POOL);
            if let Some(i) = find_small_seg(&pool, seg_base) {
                let segs_len = pool.segs.len;
                let will_be_full = {
                    let seg = pool.segs.get(i);
                    (seg.free_mask | bit) == u32::MAX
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
                    set_seg_bitmap(seg_base, false);
                    drop(pool);
                    unsafe { raw_munmap(seg_base as *mut u8, SEG_SIZE) };
                    return;
                }
                if pool.warm_dirty < MAX_WARM_SMALL_SLICES {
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
                        seg.free_mask == u32::MAX,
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
                    set_seg_bitmap(seg_base, false);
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

    struct LargeCacheGlobal {
        bins: [LargeBin; LARGE_BINS],
        total_bytes: usize,
    }

    static LARGE_BINS_GLOBAL: ForkMutex<LargeCacheGlobal> = ForkMutex::new(LargeCacheGlobal {
        bins: [LargeBin { head: 0, count: 0 }; LARGE_BINS],
        total_bytes: 0,
    });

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
        warm_dirty: usize,
        avail_hint: usize,
    }

    unsafe impl Send for LargePool {}

    static LARGE_POOL: ForkMutex<LargePool> = ForkMutex::new(LargePool {
        segs: MetaVec::new(LargeSeg::EMPTY),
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

    fn large_pool_alloc(granules: usize, zeroed: bool) -> *mut u8 {
        let (ptr, needs_zero) = {
            let mut pool = lock(&LARGE_POOL);
            let len = pool.segs.len;
            let mut found: Option<(*mut u8, bool)> = None;
            if len > 0 {
                let hint = pool.avail_hint % len;
                for off in 0..len {
                    let i = (hint + off) % len;
                    let free_cnt = pool.segs.get(i).free_count as usize;
                    if free_cnt < granules {
                        continue;
                    }
                    if let Some(start) = find_contiguous_run(&pool.segs.get(i).free_bits, granules)
                    {
                        let base = pool.segs.get(i).base;
                        let LargePool {
                            segs,
                            warm_dirty,
                            avail_hint,
                        } = &mut *pool;
                        let had_dirty = claim_run(segs.get_mut(i), start, granules, warm_dirty);
                        *avail_hint = i;
                        // `start * OS_PAGE` is a logical granule offset.
                        found = Some(((base + start * OS_PAGE) as *mut u8, had_dirty));
                        break;
                    }
                }
            }
            if let Some(res) = found {
                res
            } else {
                let mem = unsafe { raw_mmap_aligned(SEG_SIZE, SEG_SIZE) };
                if mem.is_null() {
                    return null_mut();
                }
                // Same THP trade-off as the small-segment path: a single live
                // granule must not keep a whole 2 MiB huge page resident.
                advise_nohugepage(mem, SEG_SIZE);
                let mut seg = LargeSeg {
                    base: mem as usize,
                    free_count: (GRANULES_PER_SEG - granules) as u16,
                    free_bits: [u64::MAX; BITMAP_WORDS],
                    dirty_bits: [0; BITMAP_WORDS],
                };
                clear_bits(&mut seg.free_bits, 0, granules);
                // Keep `segs` sorted by `base` so `find_large_seg` can binary
                // search instead of scanning every live segment.
                let pos = large_insert_pos(&pool, seg.base);
                if pool.segs.insert_at(pos, seg) {
                    pool.avail_hint = pos;
                } else {
                    unsafe { raw_munmap(mem, SEG_SIZE) };
                    return null_mut();
                }
                (mem, false)
            }
        };
        if zeroed && needs_zero {
            // SAFETY: freshly claimed exclusive span; `OS_PAGE` here is the
            // logical 4 KiB granule size, so this is exactly `granules * 4 KiB`
            // of owned memory (no pages shared with a neighbour).
            unsafe { core::ptr::write_bytes(ptr, 0, granules * OS_PAGE) };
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

    fn large_pool_free(ptr: *mut u8, granules: usize) {
        let addr = ptr as usize;
        let seg_base = addr & !(SEG_SIZE - 1);
        let start = (addr - seg_base) / OS_PAGE;

        {
            let mut pool = lock(&LARGE_POOL);
            if let Some(i) = find_large_seg(&pool, seg_base) {
                let segs_len = pool.segs.len;
                let will_be_full =
                    (pool.segs.get(i).free_count as usize + granules) == GRANULES_PER_SEG;
                // Same hysteresis as the cold path below: retain one segment.
                if will_be_full && segs_len > 1 {
                    let mut dirty = 0usize;
                    for &w in &pool.segs.get(i).dirty_bits {
                        dirty += w.count_ones() as usize;
                    }
                    pool.warm_dirty -= dirty;
                    // Order-preserving removal: `segs` must stay sorted by base.
                    pool.segs.remove(i);
                    if pool.avail_hint >= pool.segs.len {
                        pool.avail_hint = 0;
                    }
                    drop(pool);
                    unsafe { raw_munmap(seg_base as *mut u8, SEG_SIZE) };
                    return;
                }
                if pool.warm_dirty + granules <= MAX_WARM_LARGE_GRANULES {
                    let seg = pool.segs.get_mut(i);
                    set_bits(&mut seg.free_bits, start, granules);
                    set_bits(&mut seg.dirty_bits, start, granules);
                    seg.free_count += granules as u16;
                    pool.warm_dirty += granules;
                    pool.avail_hint = i;
                    return;
                }
            }
        }

        // Decommit outside lock before releasing bits back into `free_bits`.
        // `madvise_safe` only advises whole kernel pages fully inside the freed
        // granules, so a live neighbour sharing a 16/64 KiB page is untouched;
        // the advised span tells us exactly which granules are now clean.
        let span = madvise_span(ptr as usize, granules * OS_PAGE);
        // A failed `MADV_DONTNEED` leaves every byte resident and stale: treat
        // the whole run as warm-dirty instead of clean, or a later
        // `alloc_zeroed` would not re-zero it.
        let clean = if advise_span(span) != 0 { span } else { (0, 0) };
        let (clean_start, clean_len) = advised_granules(seg_base, start, granules, clean);

        let mut unmap_seg = 0usize;
        {
            let mut pool = lock(&LARGE_POOL);
            if let Some(i) = find_large_seg(&pool, seg_base) {
                let segs_len = pool.segs.len;
                let (full_free, dirty_count, warm_delta) = {
                    let seg = pool.segs.get_mut(i);
                    let warm_delta = free_run(seg, start, granules, clean_start, clean_len);
                    let mut dirty = 0usize;
                    for &w in &seg.dirty_bits {
                        dirty += w.count_ones() as usize;
                    }
                    (
                        seg.free_count as usize == GRANULES_PER_SEG,
                        dirty,
                        warm_delta,
                    )
                };
                if full_free && segs_len > 1 {
                    pool.warm_dirty -= dirty_count;
                    // Order-preserving removal: `segs` must stay sorted by base.
                    pool.segs.remove(i);
                    if pool.avail_hint >= pool.segs.len {
                        pool.avail_hint = 0;
                    }
                    unmap_seg = seg_base;
                } else {
                    // Granules left resident because they share a kernel page
                    // with a live neighbour became warm-dirty without advice.
                    pool.warm_dirty += warm_delta;
                    pool.avail_hint = i;
                }
            }
        }
        if unmap_seg != 0 {
            unsafe { raw_munmap(unmap_seg as *mut u8, SEG_SIZE) };
        }
    }

    fn large_pool_try_realloc_in_place(ptr: *mut u8, old_g: usize, new_g: usize) -> bool {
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
                if pool.warm_dirty + tail_len <= MAX_WARM_LARGE_GRANULES {
                    let seg = pool.segs.get_mut(i);
                    set_bits(&mut seg.free_bits, tail_start, tail_len);
                    set_bits(&mut seg.dirty_bits, tail_start, tail_len);
                    seg.free_count += tail_len as u16;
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
                let mut pool = lock(&LARGE_POOL);
                if let Some(j) = find_large_seg(&pool, seg_base) {
                    let seg = pool.segs.get_mut(j);
                    // Same accounting as `large_pool_free`: granules that were
                    // advised are clean, the rest became warm-dirty.
                    let warm_delta = free_run(seg, tail_start, tail_len, clean_start, clean_len);
                    pool.warm_dirty += warm_delta;
                    pool.avail_hint = j;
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
            segs, warm_dirty, ..
        } = &mut *pool;
        // `claim_run` updates `warm_dirty` itself (one decrement per reclaimed
        // dirty granule); its `had_dirty` result only drives zeroing in
        // `large_pool_alloc`. A growing `realloc` leaves the new tail
        // uninitialised, which is within `realloc`'s contract, so the flag is
        // intentionally unused here.
        let _ = claim_run(segs.get_mut(i), start + old_g, grow, warm_dirty);
        pool.avail_hint = i;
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
            let guard_pre = (ptr as usize) - page;
            unsafe { raw_munmap(guard_pre as *mut u8, page + req + page) };
        }
        #[cfg(not(feature = "hardening"))]
        {
            unsafe { raw_munmap(ptr, req) };
        }
    }

    pub(crate) unsafe fn big_alloc(layout: Layout) -> *mut u8 {
        debug_assert!(
            !(uses_large_pool(layout) && layout.size() > 16384)
                || layout.size() == canonical_large_size(layout.size()),
            "non-canonical large layout"
        );
        if uses_large_pool(layout) {
            if let Some(bin_idx) = large_bucket_index(layout.size()) {
                let mut global = lock(&LARGE_BINS_GLOBAL);
                let head = global.bins[bin_idx].head;
                if head != 0 {
                    let next = unsafe { *(head as *const usize) };
                    global.bins[bin_idx].head = next;
                    global.bins[bin_idx].count -= 1;
                    global.total_bytes -= layout.size();
                    return head as *mut u8;
                }
            }
            let granules = align_up(layout.size(), OS_PAGE) / OS_PAGE;
            return large_pool_alloc(granules, false);
        }
        unsafe { standalone_mmap(layout) }
    }

    pub(crate) unsafe fn big_alloc_zeroed(layout: Layout) -> *mut u8 {
        debug_assert!(
            !(uses_large_pool(layout) && layout.size() > 16384)
                || layout.size() == canonical_large_size(layout.size()),
            "non-canonical large layout"
        );
        if uses_large_pool(layout) {
            if let Some(bin_idx) = large_bucket_index(layout.size()) {
                let mut global = lock(&LARGE_BINS_GLOBAL);
                let head = global.bins[bin_idx].head;
                if head != 0 {
                    let next = unsafe { *(head as *const usize) };
                    global.bins[bin_idx].head = next;
                    global.bins[bin_idx].count -= 1;
                    global.total_bytes -= layout.size();
                    drop(global);
                    unsafe { core::ptr::write_bytes(head as *mut u8, 0, layout.size()) };
                    return head as *mut u8;
                }
            }
            let granules = align_up(layout.size(), OS_PAGE) / OS_PAGE;
            return large_pool_alloc(granules, true);
        }
        unsafe { standalone_mmap(layout) }
    }

    pub(crate) unsafe fn big_dealloc(ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            return;
        }
        debug_assert!(
            !(uses_large_pool(layout) && layout.size() > 16384)
                || layout.size() == canonical_large_size(layout.size()),
            "non-canonical large layout"
        );
        if uses_large_pool(layout) {
            if let Some(bin_idx) = large_bucket_index(layout.size()) {
                let mut global = lock(&LARGE_BINS_GLOBAL);
                if global.total_bytes + layout.size() <= LARGE_BIN_MAX_BYTES {
                    let head = global.bins[bin_idx].head;
                    unsafe { *(ptr as *mut usize) = head };
                    global.bins[bin_idx].head = ptr as usize;
                    global.bins[bin_idx].count += 1;
                    global.total_bytes += layout.size();
                    return;
                }
            }
            let granules = align_up(layout.size(), OS_PAGE) / OS_PAGE;
            large_pool_free(ptr, granules);
        } else {
            unsafe { standalone_munmap(ptr, layout) };
        }
    }

    pub(crate) unsafe fn big_realloc(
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
            if large_pool_try_realloc_in_place(ptr, old_g, new_g) {
                return ptr;
            }
        } else if !old_pool
            && !new_pool
            && !cfg!(feature = "hardening")
            && old_layout.align() <= OS_PAGE
            && new_layout.align() <= OS_PAGE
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
        let new_ptr = unsafe { big_alloc(new_layout) };
        if new_ptr.is_null() {
            return null_mut();
        }
        unsafe { core::ptr::copy_nonoverlapping(ptr, new_ptr, copy_len) };
        unsafe { big_dealloc(ptr, old_layout) };
        new_ptr
    }

    /// Resize `ptr` strictly at the same address (never moving `ptr`).
    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn try_big_realloc_in_place(
        ptr: *mut u8,
        old_layout: Layout,
        new_layout: Layout,
    ) -> bool {
        let old_pool = uses_large_pool(old_layout);
        let new_pool = uses_large_pool(new_layout);
        if old_pool && new_pool {
            let old_g = align_up(old_layout.size(), OS_PAGE) / OS_PAGE;
            let new_g = align_up(new_layout.size(), OS_PAGE) / OS_PAGE;
            return large_pool_try_realloc_in_place(ptr, old_g, new_g);
        }
        if !old_pool
            && !new_pool
            && !cfg!(feature = "hardening")
            && old_layout.align() <= OS_PAGE
            && new_layout.align() <= OS_PAGE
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
            #[cfg(feature = "c-abi")]
            SEG_BITMAP_INIT_LOCK.lock_raw();
            LARGE_BINS_GLOBAL.lock_raw();
            LARGE_POOL.lock_raw();
        }
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn atfork_parent() {
        unsafe {
            LARGE_POOL.unlock_raw();
            LARGE_BINS_GLOBAL.unlock_raw();
            #[cfg(feature = "c-abi")]
            SEG_BITMAP_INIT_LOCK.unlock_raw();
            SMALL_POOL.unlock_raw();
        }
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn atfork_child() {
        unsafe {
            LARGE_POOL.unlock_fork_child();
            LARGE_BINS_GLOBAL.unlock_fork_child();
            #[cfg(feature = "c-abi")]
            SEG_BITMAP_INIT_LOCK.unlock_fork_child();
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

    /// `MADV_DONTNEED` every warm (free and dirty) pool slice/granule and
    /// return the number of bytes advised.
    ///
    /// Only dirty bits that are also free are touched, so no live allocation is
    /// decommitted. Dirty bits are cleared individually as their advice is
    /// issued: a kernel page shared with a neighbouring, still-dirty granule is
    /// dropped for that neighbour too (the data is stale by definition), and
    /// clearing the bit keeps `warm_dirty` consistent with the bitmaps.
    pub(crate) fn purge_warm_pools() -> usize {
        let mut freed = 0usize;
        {
            let mut pool = lock(&SMALL_POOL);
            let len = pool.segs.len;
            for i in 0..len {
                let seg = pool.segs.get_mut(i);
                let dirty = seg.free_mask & seg.dirty_mask;
                if dirty == 0 {
                    continue;
                }
                let base = seg.base;
                let mut advised = 0usize;
                let mut cleared = 0u32;
                for slice in 0..(SEG_SIZE / PAGE_SIZE) {
                    let bit = 1u32 << slice;
                    if dirty & bit != 0 {
                        let bytes = madvise_safe(base + slice * PAGE_SIZE, PAGE_SIZE);
                        if bytes != 0 {
                            // Only a slice whose advice succeeded lost its
                            // backing; a failed `MADV_DONTNEED` leaves it
                            // resident (and stale).
                            advised += bytes;
                            seg.dirty_mask &= !bit;
                            cleared += 1;
                        }
                    }
                }
                pool.warm_dirty -= cleared as usize;
                freed += advised;
            }
        }
        {
            let mut pool = lock(&LARGE_POOL);
            let len = pool.segs.len;
            // Granules per kernel page (>= 1). A granule may only be advised
            // when *every* granule sharing its kernel page is free: on a 16 KiB
            // or 64 KiB page kernel `MADV_DONTNEED` discards the whole kernel
            // page, and a live neighbour granule would lose its bytes.
            // `page_size() / OS_PAGE` is a logical granule count, not a syscall
            // length.
            let per_page = (page_size() / OS_PAGE).max(1);
            for i in 0..len {
                let seg = pool.segs.get_mut(i);
                let base = seg.base;
                let free_bits = seg.free_bits;
                let mut advised = 0usize;
                let mut cleared = 0usize;
                let mut start = 0usize;
                while start < GRANULES_PER_SEG {
                    let count = per_page.min(GRANULES_PER_SEG - start);
                    let mut all_free = true;
                    let mut any_dirty = false;
                    for idx in start..start + count {
                        if !bit_test(&free_bits, idx) {
                            all_free = false;
                            break;
                        }
                        if bit_test(&seg.dirty_bits, idx) {
                            any_dirty = true;
                        }
                    }
                    if all_free && any_dirty {
                        // `start * OS_PAGE` converts granule indices to the
                        // logical byte offset; `madvise_safe` rounds to the
                        // kernel page internally.
                        let bytes = madvise_safe(base + start * OS_PAGE, count * OS_PAGE);
                        if bytes != 0 {
                            advised += bytes;
                            for idx in start..start + count {
                                let w = idx >> 6;
                                let m = 1u64 << (idx & 63);
                                if seg.dirty_bits[w] & m != 0 {
                                    seg.dirty_bits[w] &= !m;
                                    cleared += 1;
                                }
                            }
                        }
                    }
                    start += count;
                }
                pool.warm_dirty -= cleared;
                freed += advised;
            }
        }
        freed
    }

    /// Release every block retained in `LARGE_BINS_GLOBAL` through the normal
    /// large-pool free path; returns the number of bytes released.
    ///
    /// Invariant: a bin node is **always a free block** — only `big_dealloc`
    /// inserts into `bins`, and only `big_alloc` / `big_alloc_zeroed` pop. A
    /// node that is unreachable from any bin is owned by a live allocation or
    /// already back in `LARGE_POOL`. So draining bins never frees live memory.
    ///
    /// Lock order: `LARGE_BINS_GLOBAL` is dropped before `large_pool_free`
    /// takes `LARGE_POOL`; the runtime order (bins -> pool) is never inverted.
    pub(crate) fn purge_large_bins() -> usize {
        let mut drained = [(0usize, 0usize); LARGE_BINS]; // (head, count)
        let mut bytes = 0usize;
        {
            let mut global = lock(&LARGE_BINS_GLOBAL);
            for idx in 0..LARGE_BINS {
                let bin = global.bins[idx];
                drained[idx] = (bin.head, bin.count);
                bytes = bytes.saturating_add(bin.count * bin_canonical_size(idx));
                global.bins[idx] = LargeBin { head: 0, count: 0 };
            }
            debug_assert_eq!(
                bytes, global.total_bytes,
                "large bins: per-bin bytes disagree with total_bytes"
            );
            global.total_bytes = 0;
        }
        for (idx, &(mut node, _count)) in drained.iter().enumerate() {
            // `bin_canonical_size` is the exact inverse of
            // `large_bucket_index`, so this matches the granule count the
            // block was allocated with.
            let granules = align_up(bin_canonical_size(idx), OS_PAGE) / OS_PAGE;
            while node != 0 {
                // SAFETY: a bin node is a free block whose first word is the
                // intrusive `next` link; read it before the release below can
                // make the node eligible for segment unmap.
                let next = unsafe { *(node as *const usize) };
                // SAFETY: the node was exclusively owned by the drained bin
                // and is not reachable from any live allocation.
                large_pool_free(node as *mut u8, granules);
                node = next;
            }
        }
        bytes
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
            let mut prev_base = 0usize;
            let mut dirty_total = 0usize;
            for i in 0..len {
                let seg = pool.segs.get(i);
                assert_eq!(
                    seg.base % SEG_SIZE,
                    0,
                    "large pool: segment base not 2 MiB-aligned"
                );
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
                assert!(
                    free <= GRANULES_PER_SEG,
                    "large pool: free_count exceeds segment size"
                );
                dirty_total += dirty;
            }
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
            let global = lock(&LARGE_BINS_GLOBAL);
            let mut sum = 0usize;
            for idx in 0..LARGE_BINS {
                let bin_size = bin_canonical_size(idx);
                assert_eq!(
                    large_bucket_index(bin_size),
                    Some(idx),
                    "large bins: canonical size does not round-trip to its bin"
                );
                let mut node = global.bins[idx].head;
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
                    walked, global.bins[idx].count,
                    "large bins: count does not match the list length at index {idx}"
                );
                assert!(
                    global.bins[idx].count * bin_size <= LARGE_BIN_MAX_BYTES,
                    "large bins: per-bin bytes exceed the warm cap"
                );
                sum += global.bins[idx].count * bin_size;
            }
            assert_eq!(
                sum, global.total_bytes,
                "large bins: total_bytes does not match the per-bin sums"
            );
            assert!(
                global.total_bytes <= LARGE_BIN_MAX_BYTES,
                "large bins: total_bytes exceeds the warm cap"
            );
        }
    }

    #[cfg(test)]
    mod purge_bin_tests {
        use super::*;

        /// `purge_large_bins` must drain every bin, report the exact byte
        /// total, and leave both caches self-consistent (bins empty, and
        /// `warm_dirty` still equal to the dirty bitmaps as `check_pools`
        /// asserts) so the following `purge_warm_pools` can finish the job.
        // Hardening routes large blocks to standalone mmap/munmap, so the
        // global large-bin cache is never populated (same reason the
        // System-backed path skips this test).
        #[cfg(not(feature = "hardening"))]
        #[test]
        fn purge_large_bins_drains_and_accounts() {
            let layout = Layout::from_size_align(64 * 1024, 16).unwrap();
            let baseline = {
                let global = lock(&LARGE_BINS_GLOBAL);
                global.total_bytes
            };
            let mut ptrs = Vec::new();
            for _ in 0..8 {
                let p = unsafe { big_alloc(layout) };
                assert!(!p.is_null(), "large alloc failed");
                ptrs.push(p);
            }
            for p in ptrs {
                unsafe { big_dealloc(p, layout) };
            }
            let before = {
                let global = lock(&LARGE_BINS_GLOBAL);
                global.total_bytes
            };
            assert!(
                before >= baseline + 8 * layout.size(),
                "bins did not retain the freed blocks: before={before} baseline={baseline}"
            );

            let released = purge_large_bins();
            assert_eq!(
                released, before,
                "purge_large_bins must report all bin bytes"
            );
            {
                let global = lock(&LARGE_BINS_GLOBAL);
                assert_eq!(global.total_bytes, 0, "total_bytes not zeroed");
                assert!(
                    global.bins.iter().all(|b| b.head == 0 && b.count == 0),
                    "a bin still holds blocks after purge"
                );
            }
            // Also validates the `warm_dirty` bookkeeping inherited from
            // `large_pool_free` (big-dealloc fed the bins, so the pool saw
            // only the blocks that overflowed the 8 MiB cache).
            check_pools();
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
    use core::alloc::{GlobalAlloc, Layout};
    use std::alloc::System;

    pub(crate) const PAGE_SIZE: usize = 64 * 1024;

    /// No kernel page detection on the `System`-backed path; callers only use
    /// this for C `valloc`/`pvalloc` rounding, where 4096 is always safe.
    #[inline]
    pub(crate) fn page_size() -> usize {
        4096
    }

    /// No warm OS pools on the `System`-backed path.
    #[inline]
    pub(crate) fn purge_warm_pools() -> usize {
        0
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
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

    pub(crate) fn alloc_small_page() -> *mut u8 {
        let Ok(layout) = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) else {
            return core::ptr::null_mut();
        };
        unsafe { System.alloc(layout) }
    }

    pub(crate) unsafe fn free_small_page(ptr: *mut u8) {
        if let Ok(layout) = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) {
            unsafe { System.dealloc(ptr, layout) };
        }
    }

    pub(crate) unsafe fn big_alloc(layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }

    pub(crate) unsafe fn big_alloc_zeroed(layout: Layout) -> *mut u8 {
        unsafe { System.alloc_zeroed(layout) }
    }

    pub(crate) unsafe fn big_dealloc(ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    pub(crate) unsafe fn big_realloc(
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
    pub(crate) unsafe fn try_big_realloc_in_place(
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
    pub(crate) fn purge_large_bins() -> usize {
        0
    }
}

/// Only the `hardening` build consumes the CSPRNG seed.
#[cfg(feature = "hardening")]
pub(crate) use imp::random_seed;
#[cfg_attr(not(feature = "c-abi"), allow(unused_imports))]
pub(crate) use imp::{
    alloc_small_page, atfork_child, atfork_parent, atfork_prepare, big_alloc, big_alloc_zeroed,
    big_dealloc, big_realloc, free_small_page, page_size, purge_large_bins, purge_warm_pools,
    seg_bitmap_contains_small_page, try_big_realloc_in_place, uses_direct_vm, vm_alloc_raw,
    vm_free_raw,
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
        if cfg!(feature = "c-abi") {
            assert!(seg_bitmap_contains_small_page(p1 as usize));
            assert!(seg_bitmap_contains_small_page((p2 as usize) + 123));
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
        let p = unsafe { big_alloc_zeroed(l1) };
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
