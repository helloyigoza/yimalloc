//! OS virtual-memory backing for small 64 KiB pages and large allocations.
//!
//! Native backends live in sibling modules and share one `imp` surface:
//! - `linux`: direct syscalls on Linux `x86_64` / `aarch64`
//! - `windows`: `VirtualAlloc` / `VirtualFree` / `VirtualProtect` on Windows
//! - `fallback`: `std::alloc::System` for Miri, `system-backing`, and other hosts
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
//! On Windows (`x86_64` and `aarch64`, outside Miri unless `system-backing` is
//! enabled), the same classical engine is backed by `VirtualAlloc` segments,
//! `MEM_DECOMMIT` purge, and a process-local segment tag table.
//!
//! On OOM, native backends release cached extents before retrying the failed
//! mapping. Miri, `--features system-backing`, and remaining targets delegate
//! every operation to `std::alloc::System`.

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri),
    not(feature = "system-backing")
))]
#[path = "linux/mod.rs"]
mod imp;

#[cfg(all(
    target_os = "windows",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri),
    not(feature = "system-backing")
))]
#[path = "windows/mod.rs"]
mod imp;

#[cfg(not(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64"),
        not(miri),
        not(feature = "system-backing")
    ),
    all(
        target_os = "windows",
        any(target_arch = "x86_64", target_arch = "aarch64"),
        not(miri),
        not(feature = "system-backing")
    )
)))]
#[path = "fallback.rs"]
mod imp;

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

#[cfg(all(
    test,
    target_os = "windows",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri),
    not(feature = "system-backing")
))]
mod windows_tests {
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
            assert_eq!(seg_bitmap_tag(usize::MAX), 0);
        }
        unsafe {
            core::ptr::write_bytes(p1, 0xA5, imp::PAGE_SIZE);
            core::ptr::write_bytes(p2, 0x5A, imp::PAGE_SIZE);
            free_small_page(p1);
            free_small_page(p2);
        }
        imp::check_pools();
    }

    #[test]
    fn pool_invariants_hold_across_segment_create_and_destroy() {
        let mut pages: Vec<*mut u8> = (0..96).map(|_| alloc_small_page()).collect();
        assert!(pages.iter().all(|p| !p.is_null()));
        imp::check_pools();
        for &p in &pages[..80] {
            unsafe { free_small_page(p) };
        }
        imp::check_pools();
        for (i, slot) in pages.iter_mut().enumerate().take(80) {
            let p = alloc_small_page();
            assert!(!p.is_null(), "re-acquire {i} failed");
            *slot = p;
        }
        for p in pages {
            unsafe { free_small_page(p) };
        }
        imp::check_pools();
    }

    #[test]
    fn big_alloc_zeroed_and_realloc() {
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
        imp::check_pools();
    }
}
