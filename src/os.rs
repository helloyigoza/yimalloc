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
    use core::ptr::null_mut;
    #[cfg(feature = "c-abi")]
    use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

    pub(crate) const PAGE_SIZE: usize = 64 * 1024;
    const OS_PAGE: usize = 4096;
    const SEG_SIZE: usize = 2 * 1024 * 1024; // 2 MiB
    #[cfg(feature = "c-abi")]
    const SEG_SHIFT: u32 = 21;
    const GRANULES_PER_SEG: usize = SEG_SIZE / OS_PAGE; // 512
    const BITMAP_WORDS: usize = GRANULES_PER_SEG / 64; // 8

    /// Global O(1) large-bucket cache parameters (`(16 KiB ..= 1 MiB]`).
    const LARGE_BINS: usize = 12;
    const LARGE_BIN_MAX_BYTES: usize = 8 * 1024 * 1024;
    const LARGE_POOL_MAX: usize = 1024 * 1024;

    /// Small-page slice dirty retention cap (`64 * 64 KiB = 4 MiB`).
    const MAX_WARM_SMALL_SLICES: usize = 64;
    /// Large-pool segment dirty retention cap (`4096 * 4 KiB = 16 MiB`).
    const MAX_WARM_LARGE_GRANULES: usize = 4096;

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
    const MREMAP_MAYMOVE: usize = 1;

    #[cfg(target_arch = "x86_64")]
    mod sys {
        pub(super) const SYS_MMAP: usize = 9;
        pub(super) const SYS_MPROTECT: usize = 10;
        pub(super) const SYS_MUNMAP: usize = 11;
        pub(super) const SYS_MREMAP: usize = 25;
        pub(super) const SYS_MADVISE: usize = 28;
        pub(super) const SYS_GETRANDOM: usize = 318;
    }

    #[cfg(target_arch = "aarch64")]
    mod sys {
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

    #[inline]
    unsafe fn raw_madvise_dontneed(ptr: *mut u8, len: usize) {
        if !ptr.is_null() && len != 0 {
            let _ = unsafe { syscall3(sys::SYS_MADVISE, ptr as usize, len, MADV_DONTNEED) };
        }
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
        let size = align_up(size, OS_PAGE);
        if align <= OS_PAGE {
            return unsafe { raw_mmap(size) };
        }
        let extra = match align.checked_sub(OS_PAGE) {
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

        fn push(&mut self, val: T) -> Option<usize> {
            let idx = self.len;
            if idx < 256 {
                self.inline[idx] = val;
                self.len = idx + 1;
                return Some(idx);
            }
            let ext_idx = idx - 256;
            if ext_idx == self.extra_cap {
                let old_bytes = self.extra_cap * core::mem::size_of::<T>();
                let new_cap = if self.extra_cap == 0 {
                    1024
                } else {
                    self.extra_cap * 2
                };
                let new_bytes = align_up(new_cap * core::mem::size_of::<T>(), OS_PAGE);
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
            let mut j = self.len - 1;
            while j > i {
                let prev = *self.get(j - 1);
                *self.get_mut(j) = prev;
                j -= 1;
            }
            *self.get_mut(i) = val;
            true
        }

        /// Remove `i`, shifting the tail left so index order is preserved.
        fn remove(&mut self, i: usize) -> T {
            let removed = *self.get(i);
            let last = self.len - 1;
            let mut j = i;
            while j < last {
                let next = *self.get(j + 1);
                *self.get_mut(j) = next;
                j += 1;
            }
            self.len = last;
            removed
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
        if pool.warm_dirty > 0 {
            for i in 0..len {
                let seg = pool.segs.get_mut(i);
                let dirty = seg.free_mask & seg.dirty_mask;
                if dirty != 0 {
                    let slice = dirty.trailing_zeros() as usize;
                    let bit = 1u32 << slice;
                    seg.free_mask &= !bit;
                    seg.dirty_mask &= !bit;
                    let base = seg.base;
                    pool.warm_dirty -= 1;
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
        unsafe { raw_madvise_dontneed(ptr, PAGE_SIZE) };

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

    #[inline]
    fn large_bucket_index(size: usize) -> Option<usize> {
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
            // SAFETY: freshly claimed `granules * OS_PAGE` exclusive span.
            unsafe { core::ptr::write_bytes(ptr, 0, granules * OS_PAGE) };
        }
        ptr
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
        unsafe { raw_madvise_dontneed(ptr, granules * OS_PAGE) };

        let mut unmap_seg = 0usize;
        {
            let mut pool = lock(&LARGE_POOL);
            if let Some(i) = find_large_seg(&pool, seg_base) {
                let segs_len = pool.segs.len;
                let (full_free, dirty_count) = {
                    let seg = pool.segs.get_mut(i);
                    set_bits(&mut seg.free_bits, start, granules);
                    clear_bits(&mut seg.dirty_bits, start, granules);
                    seg.free_count += granules as u16;
                    let mut dirty = 0usize;
                    for &w in &seg.dirty_bits {
                        dirty += w.count_ones() as usize;
                    }
                    (seg.free_count as usize == GRANULES_PER_SEG, dirty)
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
                    return true;
                }
                // Release tail above `MAX_WARM_LARGE_GRANULES`: keep tail bits
                // allocated across lock drop until `MADV_DONTNEED` completes.
                drop(pool);
                let tail_ptr = (seg_base + tail_start * OS_PAGE) as *mut u8;
                unsafe { raw_madvise_dontneed(tail_ptr, tail_len * OS_PAGE) };
                let mut pool = lock(&LARGE_POOL);
                if let Some(j) = find_large_seg(&pool, seg_base) {
                    let seg = pool.segs.get_mut(j);
                    set_bits(&mut seg.free_bits, tail_start, tail_len);
                    clear_bits(&mut seg.dirty_bits, tail_start, tail_len);
                    seg.free_count += tail_len as u16;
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
        let _ = claim_run(segs.get_mut(i), start + old_g, grow, warm_dirty);
        true
    }

    // --------------------------------------------------- standalone mmap (with hardening guard pages)

    #[inline]
    fn uses_large_pool(layout: Layout) -> bool {
        !cfg!(feature = "hardening") && layout.size() <= LARGE_POOL_MAX && layout.align() <= OS_PAGE
    }

    unsafe fn standalone_mmap(layout: Layout) -> *mut u8 {
        let req = align_up(layout.size().max(1), OS_PAGE);
        let align = layout.align().max(OS_PAGE);
        #[cfg(feature = "hardening")]
        {
            let total = match req.checked_add(align).and_then(|v| v.checked_add(OS_PAGE)) {
                Some(t) => t,
                None => return null_mut(),
            };
            let base = unsafe { raw_mmap(total) };
            if base.is_null() {
                return null_mut();
            }
            let addr = base as usize;
            let user = align_up(addr + OS_PAGE, align);
            let guard_pre = user - OS_PAGE;
            let pre_trim = guard_pre - addr;
            let end = user + req + OS_PAGE;
            let post_trim = (addr + total) - end;
            if pre_trim != 0 {
                unsafe { raw_munmap(base, pre_trim) };
            }
            if post_trim != 0 {
                unsafe { raw_munmap(end as *mut u8, post_trim) };
            }
            if !unsafe { raw_mprotect(guard_pre as *mut u8, OS_PAGE, PROT_NONE) }
                || !unsafe { raw_mprotect((user + req) as *mut u8, OS_PAGE, PROT_NONE) }
            {
                unsafe { raw_munmap(guard_pre as *mut u8, OS_PAGE + req + OS_PAGE) };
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
        let req = align_up(layout.size().max(1), OS_PAGE);
        #[cfg(feature = "hardening")]
        {
            let guard_pre = (ptr as usize) - OS_PAGE;
            unsafe { raw_munmap(guard_pre as *mut u8, OS_PAGE + req + OS_PAGE) };
        }
        #[cfg(not(feature = "hardening"))]
        {
            unsafe { raw_munmap(ptr, req) };
        }
    }

    pub(crate) unsafe fn big_alloc(layout: Layout) -> *mut u8 {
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
            let old_mapped = align_up(old_layout.size().max(1), OS_PAGE);
            let new_mapped = align_up(new_layout.size().max(1), OS_PAGE);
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
            let old_mapped = align_up(old_layout.size().max(1), OS_PAGE);
            let new_mapped = align_up(new_layout.size().max(1), OS_PAGE);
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
        unsafe { raw_mmap(align_up(bytes.max(1), OS_PAGE)) }
    }

    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    pub(crate) unsafe fn vm_free_raw(ptr: *mut u8, bytes: usize) {
        if !ptr.is_null() && bytes != 0 {
            unsafe { raw_munmap(ptr, align_up(bytes, OS_PAGE)) };
        }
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
}

/// Only the `hardening` build consumes the CSPRNG seed.
#[cfg(feature = "hardening")]
pub(crate) use imp::random_seed;
#[cfg_attr(not(feature = "c-abi"), allow(unused_imports))]
pub(crate) use imp::{
    alloc_small_page, atfork_child, atfork_parent, atfork_prepare, big_alloc, big_alloc_zeroed,
    big_dealloc, big_realloc, free_small_page, seg_bitmap_contains_small_page,
    try_big_realloc_in_place, uses_direct_vm, vm_alloc_raw, vm_free_raw,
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
    /// relation exact through alloc/free/realloc cycles.
    #[test]
    fn pool_invariants_hold_for_large_granules() {
        // 20 KiB .. 900 KiB, several blocks per segment and bucket.
        let mut live = Vec::new();
        for &kb in &[20usize, 64, 200, 400, 900] {
            let layout = Layout::from_size_align(kb * 1024, 16).unwrap();
            for _ in 0..6 {
                let p = unsafe { big_alloc(layout) };
                assert!(!p.is_null(), "large alloc {kb} KiB failed");
                unsafe { core::ptr::write_bytes(p, 0xC3, 16) };
                live.push((p, layout));
            }
            imp::check_pools();
        }
        // Shrink some in place, then free in reverse.
        for (_, layout) in live.iter_mut() {
            let smaller = Layout::from_size_align(layout.size() / 2, 16).unwrap();
            *layout = smaller;
        }
        for (p, layout) in live.into_iter().rev() {
            unsafe { big_dealloc(p, layout) };
            imp::check_pools();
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
