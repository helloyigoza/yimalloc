//! Global allocator statistics and process RSS helpers.
//!
//! Accounting is a **compile-time** decision: the counters exist only when the
//! `stats` cargo feature is enabled (or under `cfg(test)`, so the crate's own
//! unit tests always exercise the real counters). Without the feature every
//! `note_alloc`/`note_dealloc` call compiles to nothing and `heap_stats()`
//! reports zeros — see [`stats_enabled`].
//!
//! `total_allocated`/`total_deallocated` count *operations*, not bytes.
//!
//! ## `stats` v2: per-thread batched counters
//!
//! When enabled, each thread accumulates deltas in non-atomic thread-local
//! counters and flushes them in batches into cache-line-padded global atomics.
//! A thread flushes once its batch *score* reaches 64, where every operation
//! adds 1 point and every full KiB of touched bytes adds one more point (a
//! single point per operation, so a thread that only moves small blocks flushes
//! every 64 operations; a thread moving 1 KiB blocks flushes every ~32). The
//! score therefore bounds both the buffered operation count and the buffered
//! byte volume at roughly 64 KiB, and any remaining deltas are flushed on
//! thread exit.
//!
//! Visibility semantics:
//!
//! * On the calling thread, `heap_stats()` merges global totals with that
//!   thread's own unflushed local deltas, so same-thread deltas are exact.
//! * Deltas buffered by **other** live threads become visible only after they
//!   flush (at most every 64 score points, and on thread exit). After all
//!   worker threads have exited/been joined, global counters are exact and
//!   balanced churn returns `live_bytes`/`live_allocations` to their pre-churn
//!   values.
//! * A snapshot taken while other threads are actively allocating/freeing is
//!   eventually consistent across fields; other threads' unflushed net gauge
//!   drift is bounded by roughly `threads * 64 KiB` (plus at most one in-flight
//!   hook call) and `threads * 64` operations.
//!
//! Note for integrators: `cfg(test)` is only set for the crate's own unit tests,
//! not for integration tests under `tests/`. Those see accounting disabled
//! unless they are run with `--features stats`; gate assertions on
//! [`stats_enabled`].
//!
//! RSS helpers are deliberately **not** gated: they are diagnostic functions
//! called a handful of times per process (never per allocation), so removing
//! them would only break callers without buying any hot-path speed.

/// True when the per-operation counters are compiled in.
///
/// `const`, so callers can use it in `if` statements that the optimiser folds
/// away entirely in the disabled configuration.
pub const fn stats_enabled() -> bool {
    cfg!(any(feature = "stats", test))
}

/// Snapshot of the global counters. All fields are cumulative operation counts
/// except `live_*`, which are current values. Counters use relaxed wrapping
/// atomics, so a snapshot taken under concurrency may be momentarily
/// inconsistent across fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapStats {
    pub live_bytes: usize,
    pub live_allocations: usize,
    pub total_allocated: usize,
    pub total_deallocated: usize,
}

#[cfg(any(feature = "stats", test))]
mod imp {
    use super::HeapStats;
    use core::cell::UnsafeCell;
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::thread_local;

    /// Flush the thread-local batch once its score reaches this value.
    const FLUSH_SCORE: u32 = 64;

    /// Pad every hot-written global atomic onto its own cache line.
    #[repr(align(64))]
    struct CachePadded(AtomicUsize);

    static LIVE_BYTES: CachePadded = CachePadded(AtomicUsize::new(0));
    static LIVE_ALLOCS: CachePadded = CachePadded(AtomicUsize::new(0));
    static TOTAL_ALLOCS: CachePadded = CachePadded(AtomicUsize::new(0));
    static TOTAL_DEALLOCS: CachePadded = CachePadded(AtomicUsize::new(0));

    /// Current counter epoch (lock-free: no `Mutex` in `stats`, so `fork()`
    /// children never inherit a held stats lock from vanished threads).
    static STATS_EPOCH: AtomicU64 = AtomicU64::new(1);

    /// One point per operation plus one point per KiB of touched bytes. Capped
    /// at 64 so a single absurd size still forces an immediate flush without
    /// overflowing the score.
    #[inline(always)]
    fn score_inc(bytes: usize) -> u32 {
        1 + ((bytes >> 10).min((FLUSH_SCORE - 1) as usize) as u32)
    }

    struct ThreadStats {
        /// Net buffered live-byte delta (may be negative when freeing blocks
        /// allocated before the last flush).
        live_bytes: i64,
        live_allocs: i64,
        total_allocs: u64,
        total_deallocs: u64,
        /// Batch score; the thread flushes once it reaches `FLUSH_SCORE`.
        flush_score: u32,
        local_epoch: u64,
    }

    impl ThreadStats {
        const fn new() -> Self {
            Self {
                live_bytes: 0,
                live_allocs: 0,
                total_allocs: 0,
                total_deallocs: 0,
                flush_score: 0,
                local_epoch: 0,
            }
        }

        #[inline]
        fn reset_local(&mut self, epoch: u64) {
            self.live_bytes = 0;
            self.live_allocs = 0;
            self.total_allocs = 0;
            self.total_deallocs = 0;
            self.flush_score = 0;
            self.local_epoch = epoch;
        }

        /// Flush buffered deltas (cold path). If `reset_stats()` advanced the
        /// epoch since these deltas were buffered, they belong to the previous
        /// epoch and are discarded rather than polluting post-reset counters.
        /// Flush buffered deltas into cache-line-padded global atomics using
        /// only `fetch_add` (Relaxed).
        #[cold]
        #[inline(never)]
        fn flush(&mut self) {
            let epoch = STATS_EPOCH.load(Ordering::Relaxed);
            if self.local_epoch == epoch {
                if self.total_allocs != 0 {
                    TOTAL_ALLOCS
                        .0
                        .fetch_add(self.total_allocs as usize, Ordering::Relaxed);
                }
                if self.total_deallocs != 0 {
                    TOTAL_DEALLOCS
                        .0
                        .fetch_add(self.total_deallocs as usize, Ordering::Relaxed);
                }
                if self.live_bytes != 0 {
                    LIVE_BYTES
                        .0
                        .fetch_add(self.live_bytes as usize, Ordering::Relaxed);
                }
                if self.live_allocs != 0 {
                    LIVE_ALLOCS
                        .0
                        .fetch_add(self.live_allocs as usize, Ordering::Relaxed);
                }
            }
            self.reset_local(epoch);
        }
    }

    // Keep `THREAD_STATS` free of `Drop` so rustc lowers it to a native ELF TLS
    // slot (a single `fs:`-relative load, no lazy-init wrapper on the hot path).
    // A separate tiny guard handles thread-exit flushing, exactly like the
    // allocator's own Tcache exit guard.
    struct StatsExitGuard;

    impl Drop for StatsExitGuard {
        fn drop(&mut self) {
            let _ = THREAD_STATS.try_with(|cell| {
                // SAFETY: this thread's own TLS cell; only atomics are touched
                // by `flush`, never `Mutex`es or TLS initialisers.
                unsafe { &mut *cell.get() }.flush();
            });
        }
    }

    thread_local! {
        static THREAD_STATS: UnsafeCell<ThreadStats> =
            const { UnsafeCell::new(ThreadStats::new()) };
        static STATS_GUARD: StatsExitGuard = const { StatsExitGuard };
    }

    #[inline(always)]
    fn with_local(f: impl FnOnce(&mut ThreadStats)) {
        // Const-initialised `UnsafeCell` in TLS: after first touch this is one
        // TLS pointer load, no lazy-init branch or allocation. `try_with`
        // returns `Err` only during/after TLS teardown; dropping a counter
        // update then is harmless (thread is already exiting).
        let _ = THREAD_STATS.try_with(|cell| {
            // SAFETY: `cell` is this thread's private TLS cell; hooks never
            // allocate, panic, or re-enter, so no other reference is live.
            f(unsafe { &mut *cell.get() });
        });
    }

    /// Cold half of the per-operation epoch check: when `clear()` bumped the
    /// epoch, drop stale pre-reset buffered deltas and re-baseline to the new
    /// epoch. Kept out of line so the hot path only pays one relaxed global
    /// load and a compare.
    #[cold]
    #[inline(never)]
    fn cold_reset_local(t: &mut ThreadStats, epoch: u64) {
        t.reset_local(epoch);
        // Arm the thread-exit guard once so `THREAD_STATS` itself never needs a
        // `Drop` wrapper.
        let _ = STATS_GUARD.try_with(|_| ());
    }

    #[inline(always)]
    pub(crate) fn note_alloc(size: usize) {
        with_local(|t| {
            let epoch = STATS_EPOCH.load(Ordering::Relaxed);
            if t.local_epoch != epoch {
                cold_reset_local(t, epoch);
            }
            t.live_bytes = t.live_bytes.wrapping_add(size as i64);
            t.live_allocs = t.live_allocs.wrapping_add(1);
            t.total_allocs = t.total_allocs.wrapping_add(1);
            t.flush_score = t.flush_score.wrapping_add(score_inc(size));
            if t.flush_score >= FLUSH_SCORE {
                t.flush();
            }
        });
    }

    #[inline(always)]
    pub(crate) fn note_dealloc(size: usize) {
        with_local(|t| {
            let epoch = STATS_EPOCH.load(Ordering::Relaxed);
            if t.local_epoch != epoch {
                cold_reset_local(t, epoch);
            }
            t.live_bytes = t.live_bytes.wrapping_sub(size as i64);
            t.live_allocs = t.live_allocs.wrapping_sub(1);
            t.total_deallocs = t.total_deallocs.wrapping_add(1);
            t.flush_score = t.flush_score.wrapping_add(score_inc(size));
            if t.flush_score >= FLUSH_SCORE {
                t.flush();
            }
        });
    }

    /// In-place resize of a live block (same size class / System realloc):
    /// adjusts buffered `live_bytes` only; operation totals are unchanged.
    #[inline(always)]
    pub(crate) fn note_realloc(old: usize, new: usize) {
        with_local(|t| {
            let epoch = STATS_EPOCH.load(Ordering::Relaxed);
            if t.local_epoch != epoch {
                cold_reset_local(t, epoch);
            }
            if new >= old {
                t.live_bytes = t.live_bytes.wrapping_add((new - old) as i64);
            } else {
                t.live_bytes = t.live_bytes.wrapping_sub((old - new) as i64);
            }
            t.flush_score = t.flush_score.wrapping_add(score_inc(old.abs_diff(new)));
            if t.flush_score >= FLUSH_SCORE {
                t.flush();
            }
        });
    }

    #[inline]
    pub(crate) fn snapshot() -> HeapStats {
        let mut s = HeapStats {
            live_bytes: LIVE_BYTES.0.load(Ordering::Relaxed),
            live_allocations: LIVE_ALLOCS.0.load(Ordering::Relaxed),
            total_allocated: TOTAL_ALLOCS.0.load(Ordering::Relaxed),
            total_deallocated: TOTAL_DEALLOCS.0.load(Ordering::Relaxed),
        };
        let epoch = STATS_EPOCH.load(Ordering::Relaxed);
        let _ = THREAD_STATS.try_with(|cell| {
            // SAFETY: this thread's own TLS cell; `snapshot` does not flush
            // or mutate the cell, so a shared read is sufficient.
            let t = unsafe { &*cell.get() };
            if t.local_epoch == epoch {
                s.live_bytes = (s.live_bytes as i64).wrapping_add(t.live_bytes) as usize;
                s.live_allocations =
                    (s.live_allocations as i64).wrapping_add(t.live_allocs) as usize;
                s.total_allocated = s.total_allocated.wrapping_add(t.total_allocs as usize);
                s.total_deallocated = s.total_deallocated.wrapping_add(t.total_deallocs as usize);
            }
        });
        s
    }

    #[inline]
    pub(crate) fn clear() {
        // Bump epoch first so other live threads stop adding their old-epoch
        // local deltas into the reset generation.
        let epoch = STATS_EPOCH.load(Ordering::Relaxed).wrapping_add(1);
        STATS_EPOCH.store(epoch, Ordering::Release);
        LIVE_BYTES.0.store(0, Ordering::Relaxed);
        LIVE_ALLOCS.0.store(0, Ordering::Relaxed);
        TOTAL_ALLOCS.0.store(0, Ordering::Relaxed);
        TOTAL_DEALLOCS.0.store(0, Ordering::Relaxed);
        let _ = THREAD_STATS.try_with(|cell| {
            // SAFETY: this thread's own TLS cell; no reference escapes.
            unsafe { &mut *cell.get() }.reset_local(epoch);
        });
    }
}

#[cfg(not(any(feature = "stats", test)))]
mod imp {
    use super::HeapStats;

    #[inline(always)]
    pub(crate) fn note_alloc(_size: usize) {}

    #[inline(always)]
    pub(crate) fn note_dealloc(_size: usize) {}

    #[inline(always)]
    pub(crate) fn note_realloc(_old: usize, _new: usize) {}

    #[inline(always)]
    pub(crate) fn snapshot() -> HeapStats {
        HeapStats::default()
    }

    #[inline(always)]
    pub(crate) fn clear() {}
}

pub(crate) use imp::{clear, note_alloc, note_dealloc, note_realloc, snapshot};

/// Current counter snapshot (all zeros when the `stats` feature is disabled).
///
/// Includes the calling thread's unflushed local deltas. Other live threads'
/// deltas become visible in batches (every 64 score points — one point per
/// operation plus one per KiB touched, so at most 64 operations or ~64 KiB of
/// byte churn — and on thread exit). Exact after all worker threads have joined.
pub fn heap_stats() -> HeapStats {
    snapshot()
}

/// Zero the counters. No-op when the `stats` feature is disabled.
///
/// Unflushed local deltas buffered by threads before the reset belong to the
/// previous epoch and are discarded on each thread's next flush/exit, so
/// pre-reset activity cannot pollute post-reset totals.
///
/// Like the pre-v2 counter, this is intended for quiescent/balanced heaps:
/// resetting while blocks are still live makes their later deallocation
/// subtract from a zeroed counter.
pub fn reset_stats() {
    clear()
}

/// Serialises accounting-sensitive tests in one process (stats are global).
#[cfg(test)]
pub(crate) static TEST_STATS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Strictly parse the `value unit` part of a `/proc/self/status` line.
///
/// Accepted shape: optional spaces/tabs, one or more ASCII digits, optional
/// spaces/tabs, the exact case-sensitive unit `kB`, optional spaces/tabs, then
/// end of line. A missing/truncated/mistyped unit (`k`, `kb`, `MB`) or trailing
/// junk is rejected. The digit fold and the final `* 1024` use checked
/// arithmetic, so an absurd value is unparseable rather than saturated.
#[cfg(any(target_os = "linux", test))]
fn parse_kb_value(rest: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\t') {
        i += 1;
    }
    let digits_start = i;
    let mut value: usize = 0;
    while i < rest.len() && rest[i].is_ascii_digit() {
        value = value
            .checked_mul(10)?
            .checked_add((rest[i] - b'0') as usize)?;
        i += 1;
    }
    if i == digits_start {
        return None; // at least one digit is required
    }
    while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\t') {
        i += 1;
    }
    if rest.get(i) != Some(&b'k') || rest.get(i + 1) != Some(&b'B') {
        return None;
    }
    i += 2;
    while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\t') {
        i += 1;
    }
    if i != rest.len() {
        return None; // trailing junk such as "kB extra"
    }
    value.checked_mul(1024)
}

/// Parse "VmRSS:" and "VmHWM:" lines (values are kB) from /proc/self/status.
///
/// Lines whose value does not have the strict `digits kB` shape are ignored
/// (so `Name:`, `VmPeak:` and malformed fields never contribute). If the same
/// key appears more than once (synthetic input only; Linux emits each key
/// exactly once), the **last** occurrence wins, even when that occurrence is
/// malformed and leaves the field `None`.
#[cfg(any(target_os = "linux", test))]
fn parse_status(buf: &[u8]) -> (Option<usize>, Option<usize>) {
    let mut rss = None;
    let mut hwm = None;
    for line in buf.split(|&b| b == b'\n') {
        let (key, rest) = match line.iter().position(|&b| b == b':') {
            Some(i) => (&line[..i], &line[i + 1..]),
            None => continue,
        };
        let slot = match key {
            b"VmRSS" => &mut rss,
            b"VmHWM" => &mut hwm,
            _ => continue,
        };
        *slot = parse_kb_value(rest);
    }
    (rss, hwm)
}

/// Read `/proc/self/status` into a fixed buffer, returning `(bytes_filled, buf)`.
///
/// Loops on `read` until EOF or the buffer is full, retrying `Interrupted`, so a
/// short read never silently truncates. `[u8; 8192]` (not `Vec`) keeps this
/// diagnostic path allocation-free. On Linux `VmRSS`/`VmHWM` live in the first
/// ~1 KiB of the file, so exhausting 8 KiB without EOF is harmless: parsing the
/// filled prefix still sees both fields. Returns `None` on open failure, an
/// error before any byte was read, or an empty file; a read error after some
/// bytes keeps the partial snapshot.
#[cfg(target_os = "linux")]
fn status_bytes() -> Option<(usize, [u8; 8192])> {
    use std::io::Read;
    let mut file = std::fs::File::open("/proc/self/status").ok()?;
    let mut buf = [0u8; 8192];
    let mut off = 0;
    loop {
        if off == buf.len() {
            break; // buffer full: VmRSS/VmHWM are in the first ~1 KiB anyway
        }
        match file.read(&mut buf[off..]) {
            Ok(0) => break, // EOF
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                if off == 0 {
                    return None;
                }
                break;
            }
        }
    }
    if off == 0 {
        None
    } else {
        Some((off, buf))
    }
}

/// Current resident set size in bytes.
///
/// Linux reads `VmRSS` from `/proc/self/status`. Windows reads
/// `WorkingSetSize` from `GetProcessMemoryInfo`. Other platforms return `None`.
/// Available in every feature configuration (never called per allocation).
pub fn current_rss_bytes() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let (n, buf) = status_bytes()?;
        parse_status(&buf[..n]).0
    }
    #[cfg(target_os = "windows")]
    {
        windows_memory_counters().map(|(rss, _)| rss)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Peak resident set size in bytes.
///
/// Linux reads `VmHWM` from `/proc/self/status`. Windows reads
/// `PeakWorkingSetSize` from `GetProcessMemoryInfo`. Other platforms return 0.
/// Available in every feature configuration (never called per allocation).
pub fn peak_rss_bytes() -> usize {
    #[cfg(target_os = "linux")]
    {
        match status_bytes() {
            Some((n, buf)) => parse_status(&buf[..n]).1.unwrap_or(0),
            None => 0,
        }
    }
    #[cfg(target_os = "windows")]
    {
        windows_memory_counters().map(|(_, peak)| peak).unwrap_or(0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        0
    }
}

#[cfg(target_os = "windows")]
fn windows_memory_counters() -> Option<(usize, usize)> {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool: usize,
        quota_paged_pool: usize,
        quota_peak_non_paged_pool: usize,
        quota_non_paged_pool: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let mut counters = ProcessMemoryCounters {
        cb: core::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool: 0,
        quota_paged_pool: 0,
        quota_peak_non_paged_pool: 0,
        quota_non_paged_pool: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
    };
    // SAFETY: `counters` is a valid writable `PROCESS_MEMORY_COUNTERS` whose
    // `cb` field matches the struct size; the pseudo-handle from
    // `GetCurrentProcess` does not need to be closed.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if ok == 0 {
        None
    } else {
        Some((counters.working_set_size, counters.peak_working_set_size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
