fn hashmap_strings(scale: f64) -> (f64, u64) {
    let ops = ((30_000.0 * scale) as usize).max(500);
    let run = |seed: u64, ops: usize| -> u64 {
        let mut rng = Rng(seed);
        let mut map: HashMap<String, String> = HashMap::with_capacity(2048);
        let mut acc = 0u64;
        for i in 0..ops {
            let key = format!("user:{}:field:{}", rng.range(16_384), rng.range(32));
            match i % 4 {
                0 | 1 => {
                    let val = format!("val-{}-{}", rng.next() % 100_000, rng.range(999));
                    map.insert(key, val);
                }
                2 => {
                    if let Some(v) = map.get(&key) {
                        acc = acc.wrapping_add(v.len() as u64);
                    }
                }
                _ => {
                    if let Some(v) = map.remove(&key) {
                        acc = acc.wrapping_add(v.len() as u64 ^ 0x55);
                    }
                }
            }
            black_box(&map);
        }
        acc ^ (map.len() as u64)
    };
    let _ = run(7, ops / 3);
    let mut rounds = Vec::with_capacity(3);
    let mut checksum = 0u64;
    for _ in 0..3 {
        let t0 = Instant::now();
        checksum = run(0x7777_8888_9999_0000, ops);
        rounds.push(t0.elapsed().as_secs_f64() * 1e9 / ops as f64);
    }
    rounds.sort_by(|a, b| a.total_cmp(b));
    (rounds[1], checksum)
}

// ---------------- 4. sort_strings ----------------
// Allocate N random strings (8..64 B) in Vec<String>, sort, dedup, drop repeatedly.
fn sort_strings(scale: f64) -> (f64, u64) {
    let batches = ((60.0 * scale) as usize).max(4);
    const N: usize = 4096;
    let run = |seed: u64| -> u64 {
        let mut rng = Rng(seed);
        let mut total = 0u64;
        for b in 0..batches {
            let mut v: Vec<String> = Vec::with_capacity(N);
            for _ in 0..N {
                let len = 8 + rng.range(57); // 8..=64 B
                let mut s = String::with_capacity(len);
                for _ in 0..len {
                    s.push((b'a' + (rng.next() % 26) as u8) as char);
                }
                v.push(s);
            }
            v.sort_unstable();
            v.dedup();
            total = total.wrapping_add(v.len() as u64) ^ v[0].len() as u64 ^ (b as u64);
            drop(v);
        }
        total
    };
    let _ = run(42);
    let mut rounds = Vec::with_capacity(3);
    let mut checksum = 0u64;
    for _ in 0..3 {
        let t0 = Instant::now();
        checksum = run(0x3141_5926_5358_9793);
        rounds.push(t0.elapsed().as_secs_f64() * 1e9 / (batches * N) as f64);
    }
    rounds.sort_by(|a, b| a.total_cmp(b));
    (rounds[1], checksum)
}

// ---------------- 5. live_eviction ----------------
// Bounded live cache (BTreeMap) of Vec<u8> payloads (64 B .. 16 KiB), random
// eviction + insert under a live-cap budget.
