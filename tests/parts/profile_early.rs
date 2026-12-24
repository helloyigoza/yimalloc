static TEST_LOCK: Mutex<()> = Mutex::new(());

fn locked() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn alloc_layout(size: usize, align: usize) -> Layout {
    Layout::from_size_align(size, align).unwrap()
}

#[test]
fn bucket_boundaries_are_clamped_and_panic_free() {
    assert!(profile_enabled());
    assert!(profile::profile_enabled());
    assert_eq!(PROFILE_SIZE_BUCKETS, 54);
    assert_eq!(PROFILE_ALIGN_BUCKETS, 6);
    assert_eq!(size_bucket(0), 0);
    assert_eq!(size_bucket(1), 0);
    assert_eq!(size_bucket(16), 0);
    assert_eq!(size_bucket(17), 1);
    assert_eq!(size_bucket(32), 1);
    assert_eq!(size_bucket(33), 2);
    assert_eq!(size_bucket(64), 3);
    assert_eq!(size_bucket(128), 7);
    assert_eq!(size_bucket(16384), 35);
    assert_eq!(size_bucket(65536), 43);
    // 10 log2 buckets above 64 KiB; >64 MiB clamps into the last bucket.
    assert_eq!(size_bucket(65537), 44);
    assert_eq!(size_bucket(128 * 1024), 44);
    assert_eq!(size_bucket(128 * 1024 + 1), 45);
    assert_eq!(size_bucket(64 * 1024 * 1024), 53);
    assert_eq!(size_bucket(64 * 1024 * 1024 + 1), 53);
    assert_eq!(size_bucket(usize::MAX), 53);
    for sz in [
        0usize,
        1,
        17,
        255,
        256,
        257,
        4096,
        16385,
        65535,
        65536,
        65537,
        1 << 20,
        8 << 20,
        64 << 20,
        usize::MAX,
    ] {
        assert!(size_bucket(sz) < PROFILE_SIZE_BUCKETS, "size {sz}");
    }

    assert_eq!(align_bucket(0), 0);
    assert_eq!(align_bucket(1), 0);
    assert_eq!(align_bucket(16), 0);
    assert_eq!(align_bucket(17), 1);
    assert_eq!(align_bucket(64), 1);
    assert_eq!(align_bucket(65), 2);
    assert_eq!(align_bucket(256), 2);
    assert_eq!(align_bucket(257), 3);
    assert_eq!(align_bucket(1024), 3);
    assert_eq!(align_bucket(1025), 4);
    assert_eq!(align_bucket(4096), 4);
    assert_eq!(align_bucket(4097), 5);
    assert_eq!(align_bucket(usize::MAX), 5);
    for a in [
        0usize,
        1,
        16,
        17,
        64,
        65,
        256,
        257,
        1024,
        1025,
        4096,
        4097,
        usize::MAX,
    ] {
        assert!(align_bucket(a) < PROFILE_ALIGN_BUCKETS, "align {a}");
    }
}
