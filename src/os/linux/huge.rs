//! `huge` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(not(feature = "hardening"))]
pub(super) mod huge_extents {
    use super::*;

    #[derive(Clone, Copy)]
    pub(in super::super) struct HugeSlot {
        ptr: usize,
        mapped: usize,
        freed_ns: u64,
    }

    pub(in super::super) struct HugeCache {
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

    pub(in super::super) static HUGE_CACHE: ForkMutex<HugeCache> = ForkMutex::new(HugeCache {
        slots: [EMPTY_HUGE; HUGE_CACHE_SLOTS],
        len: 0,
        total_bytes: 0,
        clock_ns: 0,
        ops_until_sample: 0,
    });
    pub(in super::super) static HUGE_CACHE_NONEMPTY: AtomicBool = AtomicBool::new(false);

    /// Amortise the opportunistic small-page decay check so an allocation
    /// burst does not pay a coarse clock syscall or contend on `HUGE_CACHE`
    /// on every 64 KiB page request.
    const DECAY_CHECK_STRIDE: usize = 64;
    pub(in super::super) static DECAY_TICK: AtomicUsize = AtomicUsize::new(0);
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
    pub(in super::super) fn uses_huge_cache(layout: Layout) -> bool {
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

    pub(in super::super) fn pop<P: AllocPolicy>(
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

    pub(in super::super) fn push<P: AllocPolicy>(ptr: *mut u8, mapped: usize) {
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

    pub(in super::super) fn maybe_decay<P: AllocPolicy>() {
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
    pub(in super::super) fn cached_len() -> usize {
        let cache = lock(&HUGE_CACHE);
        cache.len
    }

    pub(in super::super) fn purge() -> usize {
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

#[inline]
pub(super) fn purge_huge_cache() -> usize {
    #[cfg(not(feature = "hardening"))]
    {
        huge_extents::purge()
    }
    #[cfg(feature = "hardening")]
    {
        guarded_large_cache::purge()
    }
}
