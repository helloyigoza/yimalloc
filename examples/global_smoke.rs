//! Smoke test for using yimalloc as `#[global_allocator]`. The example declares
//! the static itself (integration test binaries and downstream bins do the same);
//! the library remains opt-in and never installs a global allocator on its own.
//! Run with: `cargo run --release --example global_smoke`

#[global_allocator]
static A: yimalloc::Yimalloc = yimalloc::Yimalloc;

use std::collections::HashMap;

fn main() {
    let mut nums: Vec<u64> = Vec::with_capacity(1024);
    for i in 0..1_000_000u64 {
        nums.push(i.wrapping_mul(6364136223846793005).wrapping_add(1) >> 33);
    }
    nums.sort_unstable();
    assert_eq!(nums.len(), 1_000_000);
    assert!(nums.windows(2).all(|w| w[0] <= w[1]), "sort failed");

    let mut map: HashMap<String, Vec<u64>> = HashMap::new();
    for i in 0..10_000u64 {
        let key = format!("key-{i}-{:#x}", i * 7919);
        let value: Vec<u64> = (0..16).map(|j| i.wrapping_mul(j as u64 + 1)).collect();
        map.insert(key, value);
    }
    assert_eq!(map.len(), 10_000);
    let sample = map.get(&format!("key-{}-{:#x}", 42, 42 * 7919)).cloned();
    assert!(sample.is_some(), "HashMap lookup failed");

    let handles: Vec<_> = (0..8)
        .map(|tid| {
            std::thread::spawn(move || {
                let mut local: Vec<Vec<u8>> = Vec::new();
                for i in 0..20_000usize {
                    let mut v = Vec::with_capacity(64 + (i % 256));
                    v.extend(std::iter::repeat((tid as u8).wrapping_add(i as u8)).take(64));
                    local.push(v);
                }
                local.sort_by_key(|v| v.len());
                local.clear();
                local.len()
            })
        })
        .collect();
    for h in handles {
        assert_eq!(h.join().expect("worker panicked"), 0);
    }

    drop(map);
    drop(nums);
    println!(
        "global_smoke OK: RSS={:?} B, peak_RSS={} B",
        yimalloc::current_rss_bytes(),
        yimalloc::peak_rss_bytes()
    );
}
