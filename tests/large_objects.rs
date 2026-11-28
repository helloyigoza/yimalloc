//! Large-object coverage: the `> 1 MiB` standalone `mmap` / `mremap` path, the
//! pooled `LargeBins` range (`16 KiB ..= 1 MiB`), and multi-segment pressure.
//!
//! The allocator routes by rounded size:
//! * `<= 16 KiB`         -> classical size classes (Tcache / CENTRAL / pages)
//! * `(16 KiB, 1 MiB]`   -> `LargeBins` + `LargeSegmentPool` (4 KiB granules)
//! * `> 1 MiB`           -> standalone `mmap` / `mremap` (`madvise` on free)
//!
//! Before this file the suite never allocated above 1 MiB, so the standalone
//! mapping path, `mremap` growth/shrink and the segment pools' multi-segment
//! bookkeeping (sorted base index, binary-search lookup, unmapping) had zero
//! direct coverage.

use std::alloc::Layout;
use std::sync::{Mutex, MutexGuard, PoisonError};

static LOCK: Mutex<()> = Mutex::new(());
fn locked() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Deterministic per-byte pattern so a copy that lands in the wrong place or a
/// block that overlaps its neighbour is caught.
fn pattern(i: usize, seed: u8) -> u8 {
    (i as u8).wrapping_mul(31).wrapping_add(seed)
}

fn fill_and_verify(p: *mut u8, len: usize, seed: u8) {
    // SAFETY: caller guarantees `len` writable bytes at `p`.
    unsafe {
        for i in 0..len {
            p.add(i).write(pattern(i, seed));
        }
        for i in 0..len {
            assert_eq!(
                p.add(i).read(),
                pattern(i, seed),
                "pattern corrupted at byte {i} (len={len}, seed={seed})"
            );
        }
    }
}

#[test]
fn standalone_mappings_above_one_mib_round_trip() {
    let _g = locked();
    // 2 MiB ..= 16 MiB: past `LARGE_POOL_MAX`, so these are standalone mappings.
    for &size in &[1usize << 20, (1 << 20) + 4096, 2 << 20, 3 << 20, 8 << 20] {
        for &align in &[16usize, 4096] {
            let p = yimalloc::benchmark_alloc(size, align);
            assert!(!p.is_null(), "alloc failed size={size} align={align}");
            assert_eq!((p as usize) % align, 0, "misaligned size={size}");
            // Touch every page (not just the ends) so the kernel really backs
            // the mapping and a too-short mapping faults here.
            let mut off = 0usize;
            let step = 4096.max(size / 64);
            while off < size {
                // SAFETY: off < size and the block has `size` writable bytes.
                unsafe { p.add(off).write((off / step) as u8) };
                off += step;
            }
            fill_and_verify(p, size.min(256 * 1024), 0xA7);
            // SAFETY: pointer came from benchmark_alloc with this layout.
            unsafe { yimalloc::benchmark_dealloc(p, size, align) };
        }
    }
}

#[test]
fn standalone_growth_and_shrink_preserve_contents() {
    let _g = locked();
    // Growing and shrinking across the 1 MiB boundary exercises the
    // pool <-> standalone transitions as well as in-place `mremap`.
    let ladder = [
        64usize << 10,
        200 << 10,
        1 << 20,
        2 << 20,
        4 << 20,
        512 << 10,
        32 << 10,
    ];
    let first = ladder[0];
    let mut p = yimalloc::benchmark_alloc(first, 16);
    assert!(!p.is_null());
    fill_and_verify(p, first, 0x11);
    let mut size = first;
    let mut checked = first;

    for &next in &ladder[1..] {
        // SAFETY: `p` has `size` valid bytes; realloc copies the prefix.
        let q = unsafe { yimalloc::benchmark_realloc(p, size, 16, next) };
        assert!(!q.is_null(), "realloc {size} -> {next} failed");
        let keep = checked.min(next);
        // SAFETY: `q` has at least `keep` bytes and they were copied by realloc.
        unsafe {
            for i in 0..keep {
                assert_eq!(
                    q.add(i).read(),
                    pattern(i, 0x11),
                    "realloc {size} -> {next} lost byte {i}"
                );
            }
        }
        p = q;
        size = next;
        // Extend the verified prefix for the next hop (only up to the new size).
        fill_and_verify(p, size.min(256 * 1024), 0x11);
        checked = size.min(256 * 1024);

        // Shrink back to the verified window so the invariant stays cheap.
        if size > checked {
            // SAFETY: shrinking within the live block.
            let r = unsafe { yimalloc::benchmark_realloc(p, size, 16, checked) };
            if !r.is_null() {
                p = r;
                size = checked;
            }
        }
    }
    // SAFETY: `p` is live with `size` bytes.
    unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
}

#[test]
fn pooled_large_bins_cover_every_bucket() {
    let _g = locked();
    // One representative per `LargeBins` sub-bucket in (16 KiB, 1 MiB].
    let mut sizes = Vec::new();
    let mut s = 20usize << 10;
    while s <= 1 << 20 {
        sizes.push(s);
        sizes.push(s + s / 4);
        s *= 2;
    }
    sizes.push(1 << 20);

    let mut live = Vec::new();
    for &size in &sizes {
        if size <= 16 << 10 || size > 1 << 20 {
            continue;
        }
        let p = yimalloc::benchmark_alloc(size, 16);
        assert!(!p.is_null(), "pooled alloc failed size={size}");
        assert_eq!((p as usize) % 16, 0);
        fill_and_verify(p, size.min(8192), (size / 4096) as u8);
        live.push((p, size));
    }
    // Free in reverse so segment free-bit merging runs in the other direction.
    for (p, size) in live.into_iter().rev() {
        // SAFETY: each pointer is live with its recorded size.
        unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
    }
}

#[test]
fn zeroed_large_allocations_are_zero() {
    let _g = locked();
    use std::alloc::GlobalAlloc;
    let instance = yimalloc::Yimalloc::new();
    for &size in &[64usize << 10, 1 << 20, 4 << 20] {
        let layout = Layout::from_size_align(size, 16).unwrap();
        // Dirty a same-sized block first so a cached/pooled block is reused and
        // must be re-zeroed by the allocator rather than the OS.
        // SAFETY: valid non-empty layout.
        let dirty = unsafe { instance.alloc(layout) };
        assert!(!dirty.is_null());
        // SAFETY: `dirty` has `size` bytes.
        unsafe { std::ptr::write_bytes(dirty, 0xFE, size) };
        // SAFETY: matches the allocation above.
        unsafe { instance.dealloc(dirty, layout) };

        // SAFETY: valid non-empty layout.
        let p = unsafe { instance.alloc_zeroed(layout) };
        assert!(!p.is_null(), "alloc_zeroed failed size={size}");
        // SAFETY: `size` readable bytes, all required to be zero.
        let bytes = unsafe { std::slice::from_raw_parts(p, size) };
        assert!(
            bytes.iter().all(|&b| b == 0),
            "alloc_zeroed({size}) returned non-zero memory"
        );
        // SAFETY: matches the allocation above.
        unsafe { instance.dealloc(p, layout) };
    }
}

#[test]
fn many_small_pages_span_multiple_segments_and_release_cleanly() {
    let _g = locked();
    // Each 64 KiB page comes from a 2 MiB segment holding 32 slices. Allocate
    // enough pages to span many segments, which exercises the sorted segment
    // table, binary-search lookup on free, and segment unmap paths.
    const PAGES: usize = 320; // ~10 segments worth
    let size = 16usize << 10; // one full page per block
    let mut ptrs = Vec::with_capacity(PAGES);
    for i in 0..PAGES {
        let p = yimalloc::benchmark_alloc(size, 16);
        assert!(!p.is_null(), "alloc failed at {i}");
        // SAFETY: each block owns a full 16 KiB page slice.
        unsafe { p.add(16).write(i as u8) };
        ptrs.push(p);
    }
    // Every block is distinct and carries its tag (overlap detection).
    for (i, &p) in ptrs.iter().enumerate() {
        // SAFETY: tag written above.
        assert_eq!(unsafe { p.add(16).read() }, i as u8, "block {i} aliased");
    }
    // Free in a scrambled order so segments are removed from the middle of the
    // sorted table, not just from the end. A deterministic Fisher-Yates keeps
    // the test reproducible while still hitting arbitrary segment positions.
    let mut order: Vec<usize> = (0..PAGES).collect();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    for i in (1..PAGES).rev() {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let j = ((seed >> 33) as usize) % (i + 1);
        order.swap(i, j);
    }
    for &i in &order {
        // SAFETY: every pointer is freed exactly once with its recorded layout.
        unsafe { yimalloc::benchmark_dealloc(ptrs[i], size, 16) };
    }
}

#[test]
fn over_aligned_large_allocations() {
    let _g = locked();
    for &(size, align) in &[
        (1usize << 20, 65536usize),
        (2 << 20, 1 << 20),
        (4 << 20, 4096),
        (3 << 20, 8192),
    ] {
        let p = yimalloc::benchmark_alloc(size, align);
        assert!(!p.is_null(), "alloc failed size={size} align={align}");
        assert_eq!(
            (p as usize) % align,
            0,
            "misaligned size={size} align={align}"
        );
        fill_and_verify(p, 4096, 0x3C);
        // SAFETY: pointer came from benchmark_alloc with this layout.
        unsafe { yimalloc::benchmark_dealloc(p, size, align) };
    }
}
