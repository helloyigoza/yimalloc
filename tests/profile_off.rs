#![cfg(not(feature = "profile"))]

//! Default (feature-off) profile API must be available, panic-free, and zero.

use yimalloc::profile::{
    align_bucket, flush_profile_thread, heap_histogram, profile_enabled, reset_profile,
    size_bucket, snapshot_profile, HeapHistogram, ProfileSnapshot,
};

#[test]
fn profile_stubs_return_zeros_and_noop_when_feature_off() {
    assert!(!profile_enabled());
    assert_eq!(heap_histogram(), HeapHistogram::default());
    assert_eq!(snapshot_profile(), ProfileSnapshot::default());

    // Calling browser-intended allocator ops must not populate profile state
    // when the feature is compiled out.
    let p = yimalloc::benchmark_alloc(64, 16);
    assert!(!p.is_null());
    unsafe { yimalloc::benchmark_dealloc(p, 64, 16) };

    flush_profile_thread();
    reset_profile();
    assert_eq!(heap_histogram(), HeapHistogram::default());
    assert_eq!(snapshot_profile(), ProfileSnapshot::default());

    // Bucket helpers remain safe and deterministic with the feature off.
    assert_eq!(size_bucket(0), 0);
    assert_eq!(size_bucket(64), 3);
    assert_eq!(size_bucket(usize::MAX), 53);
    assert_eq!(align_bucket(16), 0);
    assert_eq!(align_bucket(17), 1);
    assert_eq!(align_bucket(usize::MAX), 5);
}
