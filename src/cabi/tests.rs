//! `tests` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(test)]
#[test]
fn large_map_shards_shrink_on_remove_and_purge() {
    let keys: Vec<usize> = (1usize..)
        .map(|i| i << 4)
        .filter(|&k| shard_of(k) == 0)
        .take(512)
        .collect();
    for &k in &keys {
        assert!(map_insert(k, 4096, 16));
    }
    let peak_cap = {
        let shard = lock(&LARGE_MAP[0].0);
        shard.cap
    };
    assert!(peak_cap >= 512, "expected shard growth, got {peak_cap}");
    for &k in &keys[..500] {
        assert_eq!(map_remove(k), Some((4096, 16)));
    }
    let shrunk_cap = {
        let shard = lock(&LARGE_MAP[0].0);
        shard.cap
    };
    assert!(
        shrunk_cap < peak_cap,
        "expected shard shrink below {peak_cap}, got {shrunk_cap}"
    );
    for &k in &keys[500..] {
        assert_eq!(map_remove(k), Some((4096, 16)));
    }
    let _ = purge_shards();
    let final_cap = {
        let shard = lock(&LARGE_MAP[0].0);
        shard.cap
    };
    assert_eq!(final_cap, 0, "empty shard should be freed after purge");
}

#[test]
fn shard_rehash_oom_leaves_shard_intact() {
    let k = (1usize..)
        .map(|i| i << 4)
        .find(|&k| shard_of(k) == 1)
        .unwrap();
    assert!(map_insert(k, 8192, 64));
    {
        let mut shard = lock(&LARGE_MAP[1].0);
        let old_cap = shard.cap;
        let old_entries = shard.entries;
        // Overflow / absurd rehash size must return false without clobbering shard.
        assert!(!shard_rehash(&mut shard, 1usize << 58));
        assert_eq!(shard.cap, old_cap);
        assert_eq!(shard.entries, old_entries);
    }
    assert_eq!(map_remove(k), Some((8192, 64)));
    let _ = purge_shards();
}
