//! Shared integration-test suite for app-specific allocator profiles.
//!
//! Included by `tests/profile_escape_agent.rs`,
//! `tests/profile_fud_charts_app.rs`, and
//! `tests/profile_fud_charts_footprint.rs`. Every profile test crate is
//! `#![forbid(unsafe_code)]` and selects its profile with
//! `#[global_allocator]`; this module therefore uses only safe Rust and
//! `std` collections.

macro_rules! define_profile_tests {
    ($profile:ty, $spec:path) => {
        #[test]
        fn profile_spec_metadata_and_construction() {
            assert_eq!(<$profile>::profile_spec(), $spec);
            assert_eq!(<$profile>::SPEC, $spec);
            let _ = <$profile>::new();
            let _ = <$profile>::default();
            // The inherent helper and crate-level helper observe the same
            // per-thread profile cache on the default engine-unused process.
            assert_eq!(
                <$profile>::cached_bytes_current_thread(),
                yimalloc::cached_bytes_current_thread()
            );
        }

        #[test]
        fn small_medium_large_and_overaligned_allocations() {
            let mut v: Vec<u8> = Vec::with_capacity(4096);
            v.extend_from_slice(b"profile-allocator");
            v.resize(4096, 0x5A);
            assert_eq!(&v[..17], b"profile-allocator");
            assert!(v[17..].iter().all(|&b| b == 0x5A));

            let mut s = String::new();
            for i in 0..512u32 {
                use std::fmt::Write as _;
                write!(&mut s, "{i:04},").unwrap();
            }
            assert!(s.starts_with("0000,0001,"));
            assert!(s.ends_with("0511,"));

            let boxed = Box::new([0x3Cu8; 1024]);
            assert_eq!(boxed.len(), 1024);
            assert!(boxed.iter().all(|&b| b == 0x3C));

            #[repr(align(256))]
            struct Align256([u8; 512]);
            #[repr(align(4096))]
            struct Align4096([u8; 8192]);

            let a256 = Box::new(Align256([0x11; 512]));
            assert_eq!((&*a256 as *const Align256 as usize) % 256, 0);
            assert!(a256.0.iter().all(|&b| b == 0x11));

            let a4k = Box::new(Align4096([0x22; 8192]));
            assert_eq!((&*a4k as *const Align4096 as usize) % 4096, 0);
            assert!(a4k.0.iter().all(|&b| b == 0x22));

            // Large pool (> 16 KiB..=1 MiB) and huge-cache (> 1 MiB) paths.
            let large_size = std::hint::black_box(2 * 1024 * 1024 + 4096);
            let mut large = vec![0u8; large_size];
            large[0] = 0xAA;
            large[large_size - 1] = 0xBB;
            assert_eq!(large[0], 0xAA);
            assert_eq!(large[large_size - 1], 0xBB);
            drop(large);

            // 5 MiB snapshot-like allocation with page-strided touches.
            let mut snap = vec![0x5Au8; 5 * 1024 * 1024];
            for off in (0..snap.len()).step_by(4096) {
                snap[off] = (off & 0xFF) as u8;
            }
            assert_eq!(snap[0], 0);
            assert_eq!(snap[5 * 1024 * 1024 - 1], 0x5A);
            drop(snap);
        }

        #[test]
        fn realloc_growth_and_shrink_preserve_prefix() {
            let mut v: Vec<u8> = Vec::new();
            let n = 200_000usize;
            for i in 0..n {
                v.push((i & 0xFF) as u8);
            }
            assert_eq!(v.len(), n);
            for i in 0..n {
                assert_eq!(v[i], (i & 0xFF) as u8, "prefix mismatch at {i}");
            }
            let grown_cap = v.capacity();
            v.shrink_to_fit();
            assert!(v.capacity() <= grown_cap);
            for i in 0..n {
                assert_eq!(v[i], (i & 0xFF) as u8, "shrink prefix mismatch at {i}");
            }
            v.truncate(1024);
            v.shrink_to_fit();
            assert_eq!(v.len(), 1024);
            for i in 0..1024 {
                assert_eq!(v[i], (i & 0xFF) as u8);
            }

            let mut s = String::new();
            for i in 0..2048u32 {
                use std::fmt::Write as _;
                write!(&mut s, "{i:05}").unwrap();
            }
            let original = s.clone();
            s.push_str("tail-growth");
            assert!(s.starts_with(&original));
            s.truncate(original.len());
            s.shrink_to_fit();
            assert_eq!(s, original);

            // Explicit big realloc growth/shrink through Vec reserve.
            let mut big: Vec<u8> = Vec::with_capacity(200_000);
            big.resize(200_000, 0x77);
            big.reserve(400_000);
            big.resize(400_000, 0x88);
            assert!(big[..200_000].iter().all(|&b| b == 0x77));
            assert!(big[200_000..].iter().all(|&b| b == 0x88));
            big.truncate(100_000);
            big.shrink_to_fit();
            assert!(big.iter().all(|&b| b == 0x77));
        }

        #[test]
        fn zeroed_allocations_return_zeroed_memory() {
            let dirty_small: Vec<u8> = vec![0xFF; 4096];
            drop(dirty_small);
            let zero_small: Vec<u8> = vec![0u8; 4096];
            assert!(zero_small.iter().all(|&b| b == 0));

            let dirty_large: Vec<u8> = vec![0xAB; 128 * 1024];
            drop(dirty_large);
            let zero_large: Vec<u8> = vec![0u8; 128 * 1024];
            assert!(zero_large.iter().all(|&b| b == 0));

            let dirty_huge: Vec<u8> = vec![0xCD; 2 * 1024 * 1024];
            drop(dirty_huge);
            let zero_huge: Vec<u8> = vec![0u8; 2 * 1024 * 1024];
            assert!(zero_huge.iter().all(|&b| b == 0));
        }

        #[test]
        fn cross_thread_alloc_free_and_thread_exit() {
            let handles: Vec<_> = (0..4usize)
                .map(|tid| {
                    std::thread::spawn(move || {
                        for round in 0..24u32 {
                            let size = 32 + ((tid * 97 + round as usize * 53) % 20_000);
                            let mut v: Vec<u8> = Vec::with_capacity(size);
                            v.resize(size, (tid as u8).wrapping_add(round as u8));
                            assert_eq!(v[size - 1], (tid as u8).wrapping_add(round as u8));
                            drop(v);
                        }
                        let mut keep: Vec<u8> = Vec::with_capacity(128 * 1024);
                        keep.resize(128 * 1024, 0xA5 ^ tid as u8);
                        keep
                    })
                })
                .collect();
            for (tid, h) in handles.into_iter().enumerate() {
                let v = h.join().expect("worker thread panicked");
                assert!(v.iter().all(|&b| b == (0xA5 ^ tid as u8)));
                // Dropped on this (main) thread: cross-thread free.
                drop(v);
            }

            // Allocate on main, free on a short-lived worker; repeated to
            // exercise thread-exit draining of the profile cache.
            for round in 0..64u32 {
                let v: Vec<u8> = vec![0x5A; 8192 + (round as usize & 0xFF)];
                std::thread::spawn(move || {
                    assert!(v.iter().all(|&b| b == 0x5A));
                    drop(v);
                })
                .join()
                .expect("freeing thread panicked");
            }
        }

        #[test]
        fn cached_bytes_respects_profile_budget() {
            let spec = <$profile>::SPEC;
            let (high, saw_cache) = std::thread::spawn(move || {
                let mut high = 0usize;
                let mut live: Vec<Vec<u8>> = Vec::new();
                for i in 0..4000usize {
                    let size = 16 + (i * 37) % 8192;
                    let mut v = Vec::with_capacity(size);
                    v.resize(size, (i & 0xFF) as u8);
                    live.push(v);
                    if live.len() == 128 {
                        for v in live.drain(..) {
                            drop(v);
                        }
                        high = high.max(<$profile>::cached_bytes_current_thread());
                    }
                }
                for v in live.drain(..) {
                    drop(v);
                }
                high = high.max(<$profile>::cached_bytes_current_thread());
                for i in 0..128usize {
                    let mut v = Vec::with_capacity(64 * 1024);
                    v.resize(64 * 1024, (i & 0xFF) as u8);
                    drop(v);
                    high = high.max(<$profile>::cached_bytes_current_thread());
                }
                (high, high > 0)
            })
            .join()
            .expect("cache budget worker panicked");

            // One class's bin + spare hysteresis can overshoot the budget by up
            // to two largest-class batches; 96 KiB slack is ample for every
            // profile's per-class cap.
            let slack = 96 * 1024;
            let bound = spec.tcache_bin_budget + spec.tcache_large_budget + slack;
            assert!(
                high <= bound,
                "{} cached_bytes {high} exceeds profile bound {bound}",
                spec.name
            );
            assert!(saw_cache, "profile cache never retained any bytes");
        }

        #[test]
        fn purge_is_safe_and_allocator_stays_usable() {
            let mut v: Vec<u8> = Vec::with_capacity(128 * 1024);
            v.resize(128 * 1024, 0x33);
            assert!(v.iter().all(|&b| b == 0x33));
            drop(v);
            let _first = yimalloc::purge();
            let _second = yimalloc::purge();
            let mut after: Vec<u8> = vec![0x42; 64 * 1024];
            assert!(after.iter().all(|&b| b == 0x42));
            after[0] = 7;
            assert_eq!(after[0], 7);
            drop(after);
        }

        #[test]
        fn fork_handlers_are_installed_and_idempotent() {
            let first = yimalloc::install_fork_handlers();
            #[cfg(all(target_os = "linux", not(miri)))]
            {
                assert!(first, "pthread_atfork registration must succeed");
                assert!(yimalloc::fork_handlers_installed());
            }
            for _ in 0..8 {
                assert_eq!(yimalloc::install_fork_handlers(), first);
            }
            #[cfg(all(target_os = "linux", not(miri)))]
            assert!(yimalloc::fork_handlers_installed());
        }

        #[cfg(feature = "profile")]
        #[test]
        fn profile_feature_accounts_profile_global_allocations() {
            yimalloc::reset_profile();
            let before = yimalloc::heap_histogram();
            let want = std::hint::black_box(12_345usize);
            let mut v: Vec<u8> = Vec::with_capacity(want);
            v.push(7);
            let after_alloc = yimalloc::heap_histogram();
            let b = yimalloc::size_bucket(want);
            assert!(
                after_alloc.alloc_counts[b] > before.alloc_counts[b],
                "profile global alloc was not accounted in bucket {b}"
            );
            assert!(
                after_alloc.alloc_bytes[b] >= before.alloc_bytes[b] + want as u64,
                "profile global alloc bytes were not accounted"
            );
            let cap = v.capacity();
            drop(v);
            let after_free = yimalloc::heap_histogram();
            let cap_bucket = yimalloc::size_bucket(cap);
            assert!(
                after_free.dealloc_counts[cap_bucket] > before.dealloc_counts[cap_bucket],
                "profile global dealloc was not accounted"
            );

            let big_want = std::hint::black_box(200_000usize);
            let mut big: Vec<u8> = Vec::with_capacity(big_want);
            big.push(1);
            let bb = yimalloc::size_bucket(big_want);
            let after_big = yimalloc::heap_histogram();
            assert!(after_big.alloc_counts[bb] > after_free.alloc_counts[bb]);
            drop(big);
            let after_big_free = yimalloc::heap_histogram();
            assert!(after_big_free.dealloc_counts[bb] > after_free.dealloc_counts[bb]);

            yimalloc::flush_profile_thread();
            let snap = yimalloc::snapshot_profile();
            assert!(snap.histogram.alloc_counts[b] > before.alloc_counts[b]);
            yimalloc::reset_profile();
        }

        #[cfg(feature = "profile")]
        #[test]
        fn profile_feature_flushes_profile_allocator_thread_on_exit() {
            yimalloc::reset_profile();
            let worker = std::thread::spawn(|| {
                let mut v: Vec<Vec<u8>> = Vec::new();
                for i in 0..300u32 {
                    v.push(vec![i as u8; 128]);
                }
                drop(v);
            });
            worker.join().expect("worker thread panicked");
            let snap = yimalloc::snapshot_profile();
            let b128 = yimalloc::size_bucket(128);
            assert!(
                snap.histogram.alloc_counts[b128] >= 300,
                "thread allocations through the profile were not flushed on exit"
            );
            assert!(snap.histogram.slow.thread_exit_drains >= 1);
            assert!(snap.threads_committed >= 1);
            yimalloc::reset_profile();
        }
    };
}

pub(crate) use define_profile_tests;
