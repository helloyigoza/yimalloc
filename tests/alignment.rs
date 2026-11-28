//! Exhaustive size x alignment grid on the internal instance (sizes up to
//! 4096, all power-of-two alignments up to 4096, plus a few 64 KiB alignments).
//! Every pointer must satisfy the requested alignment and the 16-byte minimum.

use yimalloc::benchmark_alloc;

fn alignments_up_to(max: usize) -> Vec<usize> {
    (0..)
        .map(|i| 1usize << i)
        .take_while(|&a| a <= max)
        .collect()
}

#[test]
fn exhaustive_small_alignment_grid() {
    yimalloc::with_allocator(|| {
        let aligns = alignments_up_to(4096);
        for size in 1usize..=256 {
            for &align in &aligns {
                // SAFETY: matching dealloc immediately below.
                let p = benchmark_alloc(size, align);
                assert!(!p.is_null(), "alloc failed size={size} align={align}");
                assert_eq!(
                    (p as usize) % align,
                    0,
                    "align={align} size={size} ptr={p:?}"
                );
                assert_eq!(
                    (p as usize) % 16,
                    0,
                    "sub-16 alignment size={size} align={align}"
                );
                // SAFETY: block has >= size bytes writable.
                unsafe { std::ptr::write_bytes(p, 0x5a, size) };
                // SAFETY: pointer allocated above.
                unsafe { yimalloc::benchmark_dealloc(p, size, align) };
            }
        }
    });
}

#[test]
fn sampled_large_alignment_grid() {
    yimalloc::with_allocator(|| {
        let sizes = [
            512usize, 1024, 2048, 4096, 8192, 16384, 65536, 65537, 1048576,
        ];
        let aligns = alignments_up_to(4096);
        for &size in &sizes {
            for &align in &aligns {
                // SAFETY: matching dealloc immediately below.
                let p = benchmark_alloc(size, align);
                assert!(!p.is_null(), "alloc failed size={size} align={align}");
                assert_eq!(
                    (p as usize) % align,
                    0,
                    "align={align} size={size} ptr={p:?}"
                );
                assert_eq!(
                    (p as usize) % 16,
                    0,
                    "sub-16 alignment size={size} align={align}"
                );
                // SAFETY: >= size bytes writable.
                unsafe { std::ptr::write_bytes(p, 0x33, size.min(4096)) };
                // SAFETY: pointer allocated above.
                unsafe { yimalloc::benchmark_dealloc(p, size, align) };
            }
        }
    });
}

#[test]
fn sixty_four_kib_alignments() {
    yimalloc::with_allocator(|| {
        for &size in &[1usize, 64, 4096, 65536] {
            for &align in &[8192usize, 16384, 32768, 65536] {
                // SAFETY: matching dealloc below; pathological alignment uses big path.
                let p = benchmark_alloc(size, align);
                assert!(!p.is_null(), "alloc failed size={size} align={align}");
                assert_eq!(
                    (p as usize) % align,
                    0,
                    "align={align} size={size} ptr={p:?}"
                );
                // SAFETY: >= size bytes writable.
                unsafe { std::ptr::write_bytes(p, 0x77, size) };
                // SAFETY: pointer allocated above.
                unsafe { yimalloc::benchmark_dealloc(p, size, align) };
            }
        }
    });
}
