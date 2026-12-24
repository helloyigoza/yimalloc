//! Pure-Rust 7-application allocation benchmark suite (Platform E).
//!
//! Output lines per workload (one warmup + 3 timed rounds, median reported):
//!   APP|workload=<name>|impl=<label>|ns_per_op=<f64>|checksum=<u64>|ops=<usize>
//!   BENCH|suite=app|workload=<name>|impl=<label>|ns_op=<f64>|metric=ns_per_op|value=<f64>|stat=median
//!
//! Scale knob: `BENCH_APPS_SCALE` (default 1.0) or `--scale <f64>`.
//! Selector arg: `all` (default) or one of:
//!   vec_churn, json_build, hashmap_strings, sort_strings,
//!   live_eviction, box_tree, snapshot_clone

use std::collections::{BTreeMap, HashMap};
use std::hint::black_box;
use std::time::Instant;

// ---------------- Global allocator selection ----------------
#[cfg(feature = "alloc-yimalloc")]
#[global_allocator]
static GLOBAL: yimalloc::Yimalloc = yimalloc::Yimalloc;

#[cfg(all(not(feature = "alloc-yimalloc"), feature = "alloc-escape-agent"))]
#[global_allocator]
static GLOBAL: yimalloc::EscapeAgent = yimalloc::EscapeAgent;

#[cfg(all(
    not(feature = "alloc-yimalloc"),
    not(feature = "alloc-escape-agent"),
    feature = "alloc-fud-charts-app"
))]
#[global_allocator]
static GLOBAL: yimalloc::FudChartsApp = yimalloc::FudChartsApp;

#[cfg(all(
    not(feature = "alloc-yimalloc"),
    not(feature = "alloc-escape-agent"),
    not(feature = "alloc-fud-charts-app"),
    feature = "alloc-fud-charts-footprint"
))]
#[global_allocator]
static GLOBAL: yimalloc::FudChartsFootprint = yimalloc::FudChartsFootprint;

#[cfg(all(
    not(feature = "alloc-yimalloc"),
    not(feature = "alloc-escape-agent"),
    not(feature = "alloc-fud-charts-app"),
    not(feature = "alloc-fud-charts-footprint"),
    feature = "alloc-mimalloc"
))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(
    not(feature = "alloc-yimalloc"),
    not(feature = "alloc-escape-agent"),
    not(feature = "alloc-fud-charts-app"),
    not(feature = "alloc-fud-charts-footprint"),
    not(feature = "alloc-mimalloc")
))]
#[global_allocator]
static GLOBAL: std::alloc::System = std::alloc::System;

// Keep `yimalloc` referenced in every feature combination so cargo's
// `unused_dependencies` manifest lint stays quiet on pure-System/mimalloc builds.
#[allow(dead_code)]
fn _link_yimalloc_dep() -> usize {
    std::mem::size_of::<yimalloc::Yimalloc>()
}

fn impl_label() -> &'static str {
    if cfg!(feature = "alloc-yimalloc") {
        "yimalloc"
    } else if cfg!(feature = "alloc-escape-agent") {
        "EscapeAgent"
    } else if cfg!(feature = "alloc-fud-charts-app") {
        "FudChartsApp"
    } else if cfg!(feature = "alloc-fud-charts-footprint") {
        "FudChartsFootprint"
    } else if cfg!(feature = "alloc-mimalloc") {
        "mimalloc"
    } else {
        "System"
    }
}

// ---------------- Deterministic PRNG ----------------
struct Rng(u64);
impl Rng {
    #[inline]
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    #[inline]
    fn range(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// ---------------- 1. vec_churn ----------------
// Many Vec<u8> / Vec<u64> create -> extend -> push -> reserve -> truncate -> clear
// -> shrink_to_fit cycles in the 256 B .. 4 KiB size band.
fn vec_churn(scale: f64) -> (f64, u64) {
    let ops = ((12_000.0 * scale) as usize).max(200);
    let mut rng = Rng(0x1234_5678_9abc_def0);
    let mut checksum = 0u64;

    let run = |rng: &mut Rng, ops: usize, checksum: &mut u64| {
        let mut pool: Vec<Vec<u8>> = Vec::with_capacity(256);
        for step in 0..ops {
            // Retire one older buffer and recycle its slot in place: the live
            // set stays bounded at 96 `Vec<u8>`s for the whole run.
            let mut slot: Option<usize> = None;
            if pool.len() >= 96 {
                let idx = step % pool.len();
                let mut v = std::mem::take(&mut pool[idx]);
                *checksum = checksum.wrapping_add(v.len() as u64 ^ fnv1a(v.get(0..16).unwrap_or(&[])));
                v.clear();
                v.shrink_to_fit();
                slot = Some(idx);
            }
            let size = 256 + rng.range(3840); // 256 B .. 4 KiB
            let mut v: Vec<u8> = Vec::with_capacity(size);
            v.resize(size / 2, (size & 0xff) as u8);
            v.reserve(size / 4);
            v.extend((0..(size / 8)).map(|i| (i & 0xff) as u8));
            if v.len() > size / 4 {
                v.truncate(size / 4 + (step & 63));
            }
            if let Some(idx) = slot {
                pool[idx] = v;
            } else {
                pool.push(v);
            }

            // Interleave Vec<u64> push/reserve/clear cycles (64 B .. 1 KiB u64 spans).
            if step % 4 == 0 {
                let n64 = 32 + rng.range(96);
                let mut v64: Vec<u64> = Vec::new();
                v64.reserve(n64);
                for i in 0..n64 {
                    v64.push((i as u64) ^ rng.next());
                }
                v64.truncate(n64 / 2);
                *checksum = checksum.wrapping_add(v64.iter().fold(0u64, |a, &b| a ^ b));
                v64.clear();
                v64.shrink_to_fit();
            }
            black_box(&pool);
        }
        *checksum ^ (pool.len() as u64)
    };

    // Warmup
    checksum = run(&mut rng, ops / 3, &mut checksum);
    let mut rounds = Vec::with_capacity(3);
    for _ in 0..3 {
        let mut r_local = Rng(0xdead_beef_cafe_babe);
        let t0 = Instant::now();
        let c = run(&mut r_local, ops, &mut checksum);
        rounds.push(t0.elapsed().as_secs_f64() * 1e9 / ops as f64);
        black_box(c);
    }
    rounds.sort_by(|a, b| a.total_cmp(b));
    (rounds[1], checksum)
}

// ---------------- 2. json_build ----------------
// Nested JSON-like serialization with small String keys, escaping, format!
// and Vec<String> arrays; mostly 32 B .. 4 KiB allocations.
fn json_escape_into(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
}

fn json_build(scale: f64) -> (f64, u64) {
    let docs = ((4_000.0 * scale) as usize).max(100);
    const WORDS: [&str; 16] = [
        "alpha", "beta", "gamma", "delta", "quote\"inside", "line\nbreak",
        "user_session", "payload_blob", "telemetry_event", "config_flag",
        "region_us_west", "instance_id", "trace_span_id", "latency_bucket",
        "cache_status", "request_headers",
    ];

    let run = |seed: u64| -> u64 {
        let mut rng = Rng(seed);
        let mut hash_acc = 0u64;
        for d in 0..docs {
            let mut tags: Vec<String> = Vec::with_capacity(4 + rng.range(8));
            for _ in 0..tags.capacity() {
                let mut s = String::with_capacity(16);
                s.push_str(WORDS[rng.range(WORDS.len())]);
                s.push('-');
                s.push_str(&(rng.next() % 10_000).to_string());
                tags.push(s);
            }
            let mut out = String::with_capacity(256 + rng.range(2048));
            out.push_str("{\"id\":");
            out.push_str(&d.to_string());
            out.push_str(",\"kind\":\"");
            json_escape_into(&mut out, WORDS[rng.range(WORDS.len())]);
            out.push_str("\",\"meta\":{\"owner\":\"");
            json_escape_into(&mut out, WORDS[rng.range(WORDS.len())]);
            out.push_str("\",\"note\":\"");
            for _ in 0..(4 + rng.range(24)) {
                json_escape_into(&mut out, WORDS[rng.range(WORDS.len())]);
                out.push(' ');
            }
            out.push_str("\"},\"tags\":[");
            for (i, t) in tags.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('"');
                json_escape_into(&mut out, t);
                out.push('"');
            }
            out.push_str("],\"extra\":\"");
            let target_pad = 32 + rng.range(1800);
            while out.len() < target_pad {
                out.push_str("abcdefgh");
            }
            out.push_str("\"}");
            hash_acc = hash_acc.wrapping_add(fnv1a(out.as_bytes()));
            black_box(&out);
        }
        hash_acc
    };

    let _ = run(1);
    let mut rounds = Vec::with_capacity(3);
    let mut checksum = 0u64;
    for _ in 0..3 {
        let t0 = Instant::now();
        checksum = run(0x5555_aaaa_1234_9999);
        rounds.push(t0.elapsed().as_secs_f64() * 1e9 / docs as f64);
    }
    rounds.sort_by(|a, b| a.total_cmp(b));
    (rounds[1], checksum)
}

// ---------------- 3. hashmap_strings ----------------
// HashMap<String, String> insert / get / remove churn.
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
fn live_eviction(scale: f64) -> (f64, u64) {
    let steps = ((15_000.0 * scale) as usize).max(500);
    let cap_slots = 1024usize;
    let run = |seed: u64| -> u64 {
        let mut rng = Rng(seed);
        let mut cache: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut next_key = 0u64;
        let mut acc = 0u64;
        for _ in 0..steps {
            if cache.len() >= cap_slots {
                // Evict a random-ish subset (deterministic keys via rng).
                let evict_n = 1 + rng.range(8);
                let mut keys: Vec<u64> = cache.keys().take(16).copied().collect();
                for _ in 0..evict_n {
                    if keys.is_empty() {
                        break;
                    }
                    let k = keys[rng.range(keys.len())];
                    if let Some(v) = cache.remove(&k) {
                        acc = acc.wrapping_add(v.len() as u64);
                    }
                    keys.retain(|&x| x != k);
                }
            }
            let size = 64 + rng.range(16 * 1024 - 64); // 64 B .. 16 KiB
            let mut buf = vec![(next_key & 0xff) as u8; size];
            buf[size - 1] = (size >> 8) as u8;
            cache.insert(next_key, black_box(buf));
            next_key = next_key.wrapping_add(1);
        }
        acc ^ (cache.len() as u64) ^ fnv1a(&next_key.to_le_bytes())
    };
    let _ = run(11);
    let mut rounds = Vec::with_capacity(3);
    let mut checksum = 0u64;
    for _ in 0..3 {
        let t0 = Instant::now();
        checksum = run(0xabcd_ef01_2345_6789);
        rounds.push(t0.elapsed().as_secs_f64() * 1e9 / steps as f64);
    }
    rounds.sort_by(|a, b| a.total_cmp(b));
    (rounds[1], checksum)
}

// ---------------- 6. box_tree ----------------
// Recursive AST/DOM-like tree of Box nodes (24..96 B each), built and dropped
// with varying depth/width, plus partial pruning churn.
#[allow(dead_code)] // fields model AST layout; allocator churn is what we time
struct Node {
    tag: u32,
    value: u32,
    left: Option<Box<Node>>,
    right: Option<Box<Node>>,
    extra: Option<Box<Node>>,
    label: [u8; 8],
}

fn build_tree(rng: &mut Rng, depth: usize, width_budget: usize) -> Box<Node> {
    let has_left = depth > 0 && rng.range(100) < 78;
    let has_right = depth > 0 && rng.range(100) < width_budget.min(100);
    let has_extra = depth > 1 && rng.range(100) < 35;
    Box::new(Node {
        tag: rng.next() as u32,
        value: rng.next() as u32,
        left: if has_left { Some(build_tree(rng, depth - 1, width_budget)) } else { None },
        right: if has_right { Some(build_tree(rng, depth - 1, width_budget)) } else { None },
        extra: if has_extra { Some(build_tree(rng, depth.saturating_sub(2), width_budget)) } else { None },
        label: [rng.next() as u8; 8],
    })
}

fn prune_tree(node: &mut Node, rng: &mut Rng, acc: &mut u64) {
    *acc = acc.wrapping_add(node.tag as u64 ^ node.label[0] as u64);
    if rng.range(100) < 40 {
        node.left = None; // drop subtree (recursive dealloc)
    }
    if rng.range(100) < 40 {
        node.right = None;
    }
    if let Some(l) = node.left.as_deref_mut() {
        prune_tree(l, rng, acc);
    }
    if let Some(r) = node.right.as_deref_mut() {
        prune_tree(r, rng, acc);
    }
}

fn box_tree(scale: f64) -> (f64, u64) {
    let trees = ((220.0 * scale) as usize).max(8);
    let run = |seed: u64| -> u64 {
        let mut rng = Rng(seed);
        let mut acc = 0u64;
        for t in 0..trees {
            let depth = 5 + rng.range(5);
            let width = 35 + rng.range(50);
            let mut root = build_tree(&mut rng, depth, width);
            if t % 2 == 0 {
                prune_tree(&mut root, &mut rng, &mut acc);
            }
            drop(root);
        }
        acc
    };
    let _ = run(99);
    let mut rounds = Vec::with_capacity(3);
    let mut checksum = 0u64;
    for _ in 0..3 {
        let t0 = Instant::now();
        checksum = run(0x7777_1234_8888_5678);
        rounds.push(t0.elapsed().as_secs_f64() * 1e9 / trees as f64);
    }
    rounds.sort_by(|a, b| a.total_cmp(b));
    (rounds[1], checksum)
}

// ---------------- 7. snapshot_clone ----------------
// Build and clone/mutate sets of snapshot buffers (16 KiB .. 256 KiB) alongside
// small header HashMaps.
fn snapshot_clone(scale: f64) -> (f64, u64) {
    let snaps = ((600.0 * scale) as usize).max(20);
    let run = |seed: u64| -> u64 {
        let mut rng = Rng(seed);
        let mut live: Vec<(HashMap<String, u64>, Vec<u8>)> = Vec::with_capacity(16);
        let mut acc = 0u64;
        for i in 0..snaps {
            let size = 16 * 1024 + rng.range(240 * 1024); // 16 KiB .. 256 KiB
            let mut hdr = HashMap::with_capacity(16);
            hdr.insert("generation".to_string(), i as u64);
            hdr.insert("epoch".to_string(), rng.next() % 1024);
            hdr.insert("kind".to_string(), rng.next() % 7);

            if live.len() >= 8 {
                let idx = rng.range(live.len());
                // Clone existing snapshot and mutate part of it (copy-on-write pattern).
                let (mut ch, mut cv) = live[idx].clone();
                ch.insert("clone_of".to_string(), idx as u64);
                let patch = (rng.range(size / 2)).min(cv.len() - 1);
                cv[patch] = cv[patch].wrapping_add(1);
                acc = acc.wrapping_add(fnv1a(&cv[..64]));
                live.push((ch, cv));
            } else {
                let mut buf = vec![0u8; size];
                // Touch every page so buffers become resident.
                for off in (0..size).step_by(4096) {
                    buf[off] = (off >> 12) as u8;
                }
                live.push((hdr, buf));
            }
            if live.len() >= 32 {
                let old = live.remove(rng.range(live.len()));
                acc = acc.wrapping_add(old.1.len() as u64);
            }
        }
        acc ^ (live.len() as u64)
    };
    let _ = run(5);
    let mut rounds = Vec::with_capacity(3);
    let mut checksum = 0u64;
    for _ in 0..3 {
        let t0 = Instant::now();
        checksum = run(0x2468_1357_9bdf_0246);
        rounds.push(t0.elapsed().as_secs_f64() * 1e9 / snaps as f64);
    }
    rounds.sort_by(|a, b| a.total_cmp(b));
    (rounds[1], checksum)
}

const WORKLOADS: [(&str, fn(f64) -> (f64, u64)); 7] = [
    ("vec_churn", vec_churn),
    ("json_build", json_build),
    ("hashmap_strings", hashmap_strings),
    ("sort_strings", sort_strings),
    ("live_eviction", live_eviction),
    ("box_tree", box_tree),
    ("snapshot_clone", snapshot_clone),
];

fn main() {
    let mut selector = String::from("all");
    let mut scale: f64 = std::env::var("BENCH_APPS_SCALE")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(1.0)
        .max(0.001);

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--scale" if i + 1 < args.len() => {
                scale = args[i + 1].parse::<f64>().unwrap_or(scale).max(0.001);
                i += 2;
            }
            s => {
                selector = s.to_string();
                i += 1;
            }
        }
    }

    let label = impl_label();
    for (name, f) in WORKLOADS {
        if selector != "all" && selector != name {
            continue;
        }
        let (ns, checksum) = f(scale);
        let mops = if ns > 0.0 { 1000.0 / ns } else { 0.0 };
        println!(
            "APP|workload={name}|impl={label}|ns_per_op={ns:.4}|checksum={checksum}|mops={mops:.4}"
        );
        println!(
            "BENCH|suite=app|workload={name}|impl={label}|ns_op={ns:.4}|metric=ns_per_op|value={ns:.4}|stat=median"
        );
    }
}
