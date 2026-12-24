//! `tests` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(test)]
#[test]
fn synthetic_status_parse() {
    let text = b"Name:\ttest\nVmRSS:\t  1234 kB\nVmHWM: 5678 kB\nVmSize: 9 kB\n";
    assert_eq!(parse_status(text), (Some(1234 * 1024), Some(5678 * 1024)));
    assert_eq!(
        parse_status(b"VmRSS: xyz kB\nVmHWM: 12 kB\n"),
        (None, Some(12 * 1024))
    );
}

#[test]
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn rss_helpers_smoke() {
    let current = current_rss_bytes();
    let peak = peak_rss_bytes();
    assert!(current.is_some(), "current_rss_bytes must be Some");
    assert!(peak > 0, "peak_rss_bytes must be > 0");
    if let Some(c) = current {
        assert!(c > 0);
        assert!(peak >= c, "peak {peak} < current {c}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn real_status_smoke() {
    let (n, buf) = status_bytes().expect("/proc/self/status readable");
    assert!(n > 0);
    let (rss, hwm) = parse_status(&buf[..n]);
    assert!(rss.unwrap_or(0) > 0);
    assert!(hwm.unwrap_or(0) >= rss.unwrap_or(0));
}

#[test]
#[cfg(target_os = "linux")]
fn status_bytes_returns_consistent_snapshot() {
    // Both helpers read /proc/self/status separately, so this is not one
    // atomic snapshot; VmHWM is a monotone high-water mark, hence reading
    // it after VmRSS must still yield peak >= current.
    let current = current_rss_bytes();
    let peak = peak_rss_bytes();
    assert!(current.is_some(), "current_rss_bytes must be Some on Linux");
    assert!(peak > 0, "peak_rss_bytes must be > 0 on Linux");
    if let Some(c) = current {
        assert!(peak >= c, "peak {peak} < current {c}");
    }
}

#[test]
fn parse_status_rejects_bad_units_and_truncation() {
    // (input, expected (rss, hwm))
    type Case<'a> = (&'a [u8], (Option<usize>, Option<usize>));
    let cases: &[Case<'_>] = &[
        (
            b"VmRSS:\t 1234 kB\nVmHWM: 5678 kB\n",
            (Some(1234 * 1024), Some(5678 * 1024)),
        ),
        (b"VmRSS: 1234 MB\n", (None, None)),
        (b"VmRSS: 1234\n", (None, None)),
        (b"VmRSS: 12 k", (None, None)),
        (b"VmRSS: 12 kB", (Some(12 * 1024), None)),
        (b"VmRSS: 999999999999999999999999 kB\n", (None, None)),
        (b"VmRSS: 5 kB extra\n", (None, None)),
        (b"Name:\ttest\n", (None, None)),
    ];
    for (input, expected) in cases {
        assert_eq!(
            parse_status(input),
            *expected,
            "input: {:?}",
            String::from_utf8_lossy(input)
        );
    }
}

#[test]
fn counters_use_operation_semantics() {
    let _guard = TEST_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    assert!(stats_enabled(), "unit tests must always have counters");
    reset_stats();
    note_alloc(64);
    note_alloc(16);
    note_dealloc(64);
    let s = heap_stats();
    assert_eq!(s.total_allocated, 2);
    assert_eq!(s.total_deallocated, 1);
    assert_eq!(s.live_bytes, 16);
    assert_eq!(s.live_allocations, 1);
    reset_stats();
    assert_eq!(heap_stats(), HeapStats::default());
}

#[test]
fn dealloc_after_alloc_never_wraps() {
    let _guard = TEST_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_stats();
    // Balanced churn keeps LIVE_BYTES at zero: fetch_sub cannot wrap.
    for size in [16usize, 32, 4096, 65536] {
        note_alloc(size);
        note_dealloc(size);
    }
    let s = heap_stats();
    assert_eq!(s.live_bytes, 0);
    assert_eq!(s.live_allocations, 0);
    assert_eq!(s.total_allocated, 4);
    assert_eq!(s.total_deallocated, 4);
}
