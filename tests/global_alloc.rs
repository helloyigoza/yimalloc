//! Integration test running with Yimalloc installed as the process `#[global_allocator]`.
//!
//! Exercises real Rust `std` allocations (`Vec`, `String`, `HashMap`, `BTreeMap`,
//! `Box`), cross-thread producer-consumer drops, thread exit cache reclamation,
//! `GlobalAlloc::realloc` prefix preservation across size/alignment classes,
//! and allocations from inside TLS destructors.

#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc::new();

use std::alloc::{GlobalAlloc, Layout};
use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc;

#[test]
fn std_collections_and_threads_under_global_allocator() {
    let n_map = if cfg!(miri) { 150u64 } else { 5_000u64 };
    let n_per_prod = if cfg!(miri) { 60usize } else { 2_000usize };
    let mut map: HashMap<String, Vec<u64>> = HashMap::new();
    let mut btree: BTreeMap<u64, String> = BTreeMap::new();
    for i in 0..n_map {
        let k = format!("key-{i:05}");
        let v: Vec<u64> = (0..(i % 64) + 1).map(|j| i ^ j).collect();
        map.insert(k.clone(), v);
        btree.insert(i, k);
    }
    assert_eq!(map.len(), n_map as usize);
    assert_eq!(btree.len(), n_map as usize);
    for i in 0..n_map {
        let k = btree.get(&i).unwrap();
        assert_eq!(map.get(k).unwrap().len(), ((i % 64) + 1) as usize);
    }

    // Producer threads allocate; consumer threads drop on another thread.
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let producers: Vec<_> = (0..4)
        .map(|tid| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                for i in 0..n_per_prod {
                    let size = 16 + ((i * 97 + tid * 31) % 24_000);
                    let mut buf = vec![(tid as u8).wrapping_add(i as u8); size];
                    buf[size - 1] = 0xEE;
                    tx.send(buf).unwrap();
                }
            })
        })
        .collect();
    drop(tx);

    let mut received = 0usize;
    for buf in rx {
        assert_eq!(*buf.last().unwrap(), 0xEE);
        received += 1;
    }
    assert_eq!(received, 4 * n_per_prod);
    for h in producers {
        h.join().unwrap();
    }
}

#[test]
fn global_realloc_across_all_boundaries_and_alignments() {
    let sizes = [
        1usize, 15, 16, 17, 64, 512, 1024, 4096, 16384, 32768, 65536, 131072,
    ];
    for &align in &[1usize, 8, 16, 64, 512, 4096] {
        let mut cur = sizes[0];
        let mut p = unsafe { ALLOC.alloc(Layout::from_size_align(cur, align).unwrap()) };
        assert!(!p.is_null());
        assert_eq!((p as usize) % align, 0);
        unsafe { *p = 0x5A };

        for &next in &sizes[1..] {
            let q = unsafe { ALLOC.realloc(p, Layout::from_size_align(cur, align).unwrap(), next) };
            assert!(!q.is_null(), "grow failed {cur}->{next} align={align}");
            assert_eq!((q as usize) % align, 0);
            assert_eq!(unsafe { *q }, 0x5A, "prefix lost on grow {cur}->{next}");
            if next > cur {
                unsafe { std::ptr::write_bytes(q.add(cur), 0x3C, next - cur) };
            }
            p = q;
            cur = next;
        }
        for &prev in sizes[..sizes.len() - 1].iter().rev() {
            let q = unsafe { ALLOC.realloc(p, Layout::from_size_align(cur, align).unwrap(), prev) };
            assert!(!q.is_null(), "shrink failed {cur}->{prev} align={align}");
            assert_eq!((q as usize) % align, 0);
            assert_eq!(unsafe { *q }, 0x5A, "prefix lost on shrink {cur}->{prev}");
            p = q;
            cur = prev;
        }
        unsafe { ALLOC.dealloc(p, Layout::from_size_align(cur, align).unwrap()) };
    }
}

#[test]
fn allocation_during_tls_teardown_is_safe() {
    struct TlsDrop;
    impl Drop for TlsDrop {
        fn drop(&mut self) {
            // Allocate & deallocate after thread teardown begins.
            let v: Vec<u64> = (0..128).collect();
            assert_eq!(v.iter().sum::<u64>(), 127 * 64);
            let big: Vec<u8> = vec![0xAB; 32 * 1024];
            assert_eq!(big[32 * 1024 - 1], 0xAB);
        }
    }
    thread_local! {
        static DROPPER: TlsDrop = const { TlsDrop };
    }

    std::thread::spawn(|| {
        // Arm both allocator cache and user TLS destructor.
        let mut seed = Vec::<u8>::with_capacity(64);
        seed.push(1);
        std::hint::black_box(&seed);
        DROPPER.with(|_| {});
    })
    .join()
    .unwrap();
}

#[test]
fn allocation_during_tls_teardown_with_early_dropper_is_safe() {
    struct TlsDrop;
    impl Drop for TlsDrop {
        fn drop(&mut self) {
            let v: Vec<u64> = (0..128).collect();
            assert_eq!(v.iter().sum::<u64>(), 127 * 64);
            let big: Vec<u8> = vec![0xCD; 32 * 1024];
            assert_eq!(big[32 * 1024 - 1], 0xCD);
        }
    }
    thread_local! {
        static EARLY_DROPPER: TlsDrop = const { TlsDrop };
    }

    std::thread::spawn(|| {
        // Touch EARLY_DROPPER before any explicit heap allocation in the closure.
        EARLY_DROPPER.with(|_| {});
    })
    .join()
    .unwrap();
}
