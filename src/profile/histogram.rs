//! `histogram` submodule.
#[allow(unused_imports)]
use super::*;

/// Histogram of qualifying allocation traffic. All fields are cumulative
/// since the last reset (merging committed totals with the calling thread's
/// live counters).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapHistogram {
    pub alloc_counts: [u64; PROFILE_SIZE_BUCKETS],
    pub dealloc_counts: [u64; PROFILE_SIZE_BUCKETS],
    pub alloc_bytes: [u64; PROFILE_SIZE_BUCKETS],
    pub dealloc_bytes: [u64; PROFILE_SIZE_BUCKETS],
    pub align_counts: [u64; PROFILE_ALIGN_BUCKETS],
    pub realloc_count: u64,
    pub alloc_zeroed_count: u64,
    pub alloc_fail_count: u64,
    pub slow: SlowCounters,
}

impl HeapHistogram {
    pub(super) const fn zeroed() -> Self {
        Self {
            alloc_counts: [0; PROFILE_SIZE_BUCKETS],
            dealloc_counts: [0; PROFILE_SIZE_BUCKETS],
            alloc_bytes: [0; PROFILE_SIZE_BUCKETS],
            dealloc_bytes: [0; PROFILE_SIZE_BUCKETS],
            align_counts: [0; PROFILE_ALIGN_BUCKETS],
            realloc_count: 0,
            alloc_zeroed_count: 0,
            alloc_fail_count: 0,
            slow: SlowCounters::zeroed(),
        }
    }

    #[cfg(feature = "profile")]
    pub(super) fn add_assign(&mut self, other: &Self) {
        for i in 0..PROFILE_SIZE_BUCKETS {
            self.alloc_counts[i] = self.alloc_counts[i].wrapping_add(other.alloc_counts[i]);
            self.dealloc_counts[i] = self.dealloc_counts[i].wrapping_add(other.dealloc_counts[i]);
            self.alloc_bytes[i] = self.alloc_bytes[i].wrapping_add(other.alloc_bytes[i]);
            self.dealloc_bytes[i] = self.dealloc_bytes[i].wrapping_add(other.dealloc_bytes[i]);
        }
        for i in 0..PROFILE_ALIGN_BUCKETS {
            self.align_counts[i] = self.align_counts[i].wrapping_add(other.align_counts[i]);
        }
        self.realloc_count = self.realloc_count.wrapping_add(other.realloc_count);
        self.alloc_zeroed_count = self
            .alloc_zeroed_count
            .wrapping_add(other.alloc_zeroed_count);
        self.alloc_fail_count = self.alloc_fail_count.wrapping_add(other.alloc_fail_count);
        self.slow.add_assign(&other.slow);
    }

    #[cfg(feature = "profile")]
    pub(super) fn is_zero(&self) -> bool {
        self.alloc_counts.iter().all(|&v| v == 0)
            && self.dealloc_counts.iter().all(|&v| v == 0)
            && self.alloc_bytes.iter().all(|&v| v == 0)
            && self.dealloc_bytes.iter().all(|&v| v == 0)
            && self.align_counts.iter().all(|&v| v == 0)
            && self.realloc_count == 0
            && self.alloc_zeroed_count == 0
            && self.alloc_fail_count == 0
            && self.slow.is_zero()
    }
}

impl Default for HeapHistogram {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// Total number of logged allocations across all size buckets.
pub fn total_alloc_count(h: &HeapHistogram) -> u64 {
    h.alloc_counts.iter().sum()
}

/// Human-readable byte-range label for histogram bucket `b` in
/// `0..PROFILE_SIZE_BUCKETS` (out-of-range indices get `"bucket N"`).
pub fn bucket_range_label(bucket: usize) -> String {
    if bucket < class::NUM_CLASSES {
        let lo = if bucket == 0 {
            1
        } else {
            class::class_size(bucket - 1) + 1
        };
        let hi = class::class_size(bucket);
        format!("{lo}..={hi} B")
    } else if bucket < PROFILE_SIZE_BUCKETS {
        let k = bucket - class::NUM_CLASSES;
        let lo = 65536u64 << k;
        if k < 9 {
            let hi = 65536u64 << (k + 1);
            format!("{}..={} B", lo + 1, hi)
        } else {
            format!(">{} B (clamped)", lo)
        }
    } else {
        format!("bucket {bucket}")
    }
}

/// Internal-fragmentation and rate metrics derived from a [`HeapHistogram`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DerivedMetrics {
    pub alloc_count: u64,
    pub alloc_bytes: u64,
    pub dealloc_count: u64,
    pub dealloc_bytes: u64,
    /// `alloc_bytes - dealloc_bytes` saturating at 0 (cumulative window net).
    pub est_net_bytes: u64,
    pub est_net_allocs: u64,
    /// Class-rounded capacity for class buckets `0..44` plus requested bytes
    /// for the large log2 buckets (`44..54`).
    pub capacity_bytes: u64,
    pub internal_frag_bytes: u64,
    pub internal_frag_pct: f64,
    pub large_cache_hit_rate: f64,
    pub large_bin_hit_rate: f64,
    pub huge_cache_hit_rate: f64,
    pub refills_per_1k_allocs: f64,
    pub central_locks_per_1k_allocs: f64,
    pub alloc_slow_rate: f64,
}

pub(super) fn ratio(num: u64, den: u64) -> f64 {
    if den == 0 {
        0.0
    } else {
        num as f64 / den as f64
    }
}

impl HeapHistogram {
    /// Compute totals, estimated net live bytes, internal fragmentation and
    /// derived slow-path rates. Division by zero yields `0.0`.
    pub fn derived_metrics(&self) -> DerivedMetrics {
        let alloc_count: u64 = self.alloc_counts.iter().sum();
        let dealloc_count: u64 = self.dealloc_counts.iter().sum();
        let alloc_bytes: u64 = self.alloc_bytes.iter().sum();
        let dealloc_bytes: u64 = self.dealloc_bytes.iter().sum();
        let mut capacity_bytes = 0u64;
        for (b, &cnt) in self
            .alloc_counts
            .iter()
            .take(class::NUM_CLASSES.min(PROFILE_SIZE_BUCKETS))
            .enumerate()
        {
            capacity_bytes =
                capacity_bytes.wrapping_add(cnt.saturating_mul(class::class_size(b) as u64));
        }
        for &bytes in self
            .alloc_bytes
            .iter()
            .take(PROFILE_SIZE_BUCKETS)
            .skip(class::NUM_CLASSES)
        {
            capacity_bytes = capacity_bytes.wrapping_add(bytes);
        }
        let internal_frag_bytes = capacity_bytes.saturating_sub(alloc_bytes);
        let s = &self.slow;
        DerivedMetrics {
            alloc_count,
            alloc_bytes,
            dealloc_count,
            dealloc_bytes,
            est_net_bytes: alloc_bytes.saturating_sub(dealloc_bytes),
            est_net_allocs: alloc_count.saturating_sub(dealloc_count),
            capacity_bytes,
            internal_frag_bytes,
            internal_frag_pct: 100.0 * ratio(internal_frag_bytes, capacity_bytes),
            large_cache_hit_rate: ratio(s.large_cache_hit, s.large_cache_hit + s.large_cache_miss),
            large_bin_hit_rate: ratio(s.large_bin_hit, s.large_bin_hit + s.large_bin_miss),
            huge_cache_hit_rate: ratio(s.huge_cache_hit, s.huge_cache_hit + s.huge_cache_miss),
            refills_per_1k_allocs: 1000.0 * ratio(s.refill, alloc_count),
            central_locks_per_1k_allocs: 1000.0 * ratio(s.central_lock, alloc_count),
            alloc_slow_rate: ratio(s.alloc_slow, alloc_count),
        }
    }

    /// Up to 10 hottest buckets as `(bucket_index, alloc_count)` sorted by
    /// descending `alloc_count` (ties broken by ascending bucket index).
    pub fn top_size_classes(&self) -> Vec<(usize, u64)> {
        let mut v: Vec<(usize, u64)> = (0..PROFILE_SIZE_BUCKETS)
            .map(|b| (b, self.alloc_counts[b]))
            .filter(|&(_, c)| c != 0)
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v.truncate(10);
        v
    }

    /// Human-readable multi-line report (see [`ProfileSnapshot::format_summary`]).
    pub fn format_summary(&self) -> String {
        write_summary(self, None)
    }

    /// Write tab-separated `section\tmetric\tvalue` rows with a header line.
    /// Every value column is numeric (integer or decimal) and contains no tabs
    /// or newlines. Pure `std::io`, no external dependencies.
    pub fn write_tsv<W: std::io::Write>(&self, w: &mut W) -> std::io::Result<()> {
        write_tsv(self, None, w)
    }
}

impl core::fmt::Display for HeapHistogram {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.format_summary())
    }
}

pub(super) fn write_summary(h: &HeapHistogram, snap: Option<&ProfileSnapshot>) -> String {
    use std::fmt::Write;
    let m = h.derived_metrics();
    let mut out = String::with_capacity(2048);
    let _ = writeln!(out, "== yimalloc profile summary ==");
    let _ = writeln!(out, "-- totals --");
    let _ = writeln!(out, "alloc_count: {}", m.alloc_count);
    let _ = writeln!(out, "alloc_bytes: {}", m.alloc_bytes);
    let _ = writeln!(out, "dealloc_count: {}", m.dealloc_count);
    let _ = writeln!(out, "dealloc_bytes: {}", m.dealloc_bytes);
    let _ = writeln!(out, "realloc_count: {}", h.realloc_count);
    let _ = writeln!(out, "alloc_zeroed_count: {}", h.alloc_zeroed_count);
    let _ = writeln!(out, "alloc_fail_count: {}", h.alloc_fail_count);
    let _ = writeln!(out, "est_net_live_bytes: {}", m.est_net_bytes);
    let _ = writeln!(out, "est_net_live_allocs: {}", m.est_net_allocs);
    let _ = writeln!(out, "-- fragmentation --");
    let _ = writeln!(out, "capacity_bytes: {}", m.capacity_bytes);
    let _ = writeln!(out, "internal_frag_bytes: {}", m.internal_frag_bytes);
    let _ = writeln!(out, "internal_frag_pct: {:.2}%", m.internal_frag_pct);
    let _ = writeln!(out, "-- rates --");
    let _ = writeln!(out, "large_cache_hit_rate: {:.4}", m.large_cache_hit_rate);
    let _ = writeln!(out, "large_bin_hit_rate: {:.4}", m.large_bin_hit_rate);
    let _ = writeln!(out, "huge_cache_hit_rate: {:.4}", m.huge_cache_hit_rate);
    let _ = writeln!(out, "refills_per_1k_allocs: {:.3}", m.refills_per_1k_allocs);
    let _ = writeln!(
        out,
        "central_locks_per_1k_allocs: {:.3}",
        m.central_locks_per_1k_allocs
    );
    let _ = writeln!(out, "alloc_slow_rate: {:.4}", m.alloc_slow_rate);
    let _ = writeln!(out, "-- top size classes --");
    for (rank, (b, count)) in h.top_size_classes().iter().enumerate() {
        let _ = writeln!(
            out,
            "#{} bucket={} range=\"{}\" allocs={}",
            rank + 1,
            b,
            bucket_range_label(*b),
            count
        );
    }
    let _ = writeln!(out, "-- slow counters --");
    for (name, val) in h.slow.as_pairs() {
        let _ = writeln!(out, "{}: {}", name, val);
    }
    if let Some(s) = snap {
        let _ = writeln!(out, "-- diagnostics --");
        let _ = writeln!(out, "rss_bytes: {}", s.rss_bytes.unwrap_or(0));
        let _ = writeln!(out, "peak_rss_bytes: {}", s.peak_rss_bytes);
        let _ = writeln!(
            out,
            "cached_bytes_current_thread: {}",
            s.cached_bytes_current_thread
        );
        let _ = writeln!(out, "threads_committed: {}", s.threads_committed);
    }
    out
}

pub(super) fn write_tsv<W: std::io::Write>(
    h: &HeapHistogram,
    snap: Option<&ProfileSnapshot>,
    w: &mut W,
) -> std::io::Result<()> {
    let m = h.derived_metrics();
    writeln!(w, "section\tmetric\tvalue")?;
    for (k, v) in [
        ("alloc_count", m.alloc_count),
        ("alloc_bytes", m.alloc_bytes),
        ("dealloc_count", m.dealloc_count),
        ("dealloc_bytes", m.dealloc_bytes),
        ("realloc_count", h.realloc_count),
        ("alloc_zeroed_count", h.alloc_zeroed_count),
        ("alloc_fail_count", h.alloc_fail_count),
        ("est_net_live_bytes", m.est_net_bytes),
        ("est_net_live_allocs", m.est_net_allocs),
        ("capacity_bytes", m.capacity_bytes),
        ("internal_frag_bytes", m.internal_frag_bytes),
    ] {
        writeln!(w, "total\t{k}\t{v}")?;
    }
    writeln!(w, "rate\tinternal_frag_pct\t{:.6}", m.internal_frag_pct)?;
    for (k, v) in [
        ("large_cache_hit_rate", m.large_cache_hit_rate),
        ("large_bin_hit_rate", m.large_bin_hit_rate),
        ("huge_cache_hit_rate", m.huge_cache_hit_rate),
        ("refills_per_1k_allocs", m.refills_per_1k_allocs),
        ("central_locks_per_1k_allocs", m.central_locks_per_1k_allocs),
        ("alloc_slow_rate", m.alloc_slow_rate),
    ] {
        writeln!(w, "rate\t{k}\t{v:.6}")?;
    }
    for (i, &count) in h
        .align_counts
        .iter()
        .take(PROFILE_ALIGN_BUCKETS)
        .enumerate()
    {
        writeln!(w, "align\talign_counts.{i}\t{count}")?;
    }
    for b in 0..PROFILE_SIZE_BUCKETS {
        writeln!(w, "bucket\talloc_count.{b}\t{}", h.alloc_counts[b])?;
        writeln!(w, "bucket\talloc_bytes.{b}\t{}", h.alloc_bytes[b])?;
        writeln!(w, "bucket\tdealloc_count.{b}\t{}", h.dealloc_counts[b])?;
        writeln!(w, "bucket\tdealloc_bytes.{b}\t{}", h.dealloc_bytes[b])?;
    }
    for (rank, (b, count)) in h.top_size_classes().iter().enumerate() {
        writeln!(w, "top\trank{}_b{b}\t{count}", rank + 1)?;
    }
    for (name, val) in h.slow.as_pairs() {
        writeln!(w, "slow\t{name}\t{val}")?;
    }
    if let Some(s) = snap {
        writeln!(w, "diag\trss_bytes\t{}", s.rss_bytes.unwrap_or(0))?;
        writeln!(w, "diag\tpeak_rss_bytes\t{}", s.peak_rss_bytes)?;
        writeln!(
            w,
            "diag\tcached_bytes_current_thread\t{}",
            s.cached_bytes_current_thread
        )?;
        writeln!(w, "diag\tthreads_committed\t{}", s.threads_committed)?;
    }
    Ok(())
}

/// Snapshot returned by [`snapshot_profile`]: histogram totals plus process /
/// thread diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProfileSnapshot {
    pub histogram: HeapHistogram,
    pub rss_bytes: Option<usize>,
    pub peak_rss_bytes: usize,
    pub cached_bytes_current_thread: usize,
    pub threads_committed: u64,
}

impl ProfileSnapshot {
    /// Format a human-readable multi-line report covering totals, estimated
    /// internal fragmentation, derived slow-path rates, the top-10 hottest
    /// size classes (with byte ranges), all slow counters and process/thread
    /// diagnostics.
    pub fn format_summary(&self) -> String {
        write_summary(&self.histogram, Some(self))
    }

    /// Write tab-separated `section\tmetric\tvalue` rows (with header row
    /// `section\tmetric\tvalue`) to `w`. Every value in column 3 is numeric;
    /// no external dependencies are used. Row layout:
    ///
    /// * `total` (11 rows): totals and estimated net live / fragmentation byte counts
    /// * `rate` (7 rows): `internal_frag_pct` plus 6 cache/refill/lock rates
    /// * `align` (`PROFILE_ALIGN_BUCKETS` rows): alignment histogram counts
    /// * `bucket` (`4 * PROFILE_SIZE_BUCKETS` rows): per-bucket alloc/dealloc counts and bytes
    /// * `top` (up to 10 rows): hottest buckets (`rank{R}_b{B}` metric)
    /// * `slow` (one per [`SlowCounters`] field): slow-path counter totals
    /// * `diag` (4 rows): `rss_bytes` (0 if unknown), `peak_rss_bytes`, `cached_bytes_current_thread`, `threads_committed`
    pub fn write_tsv<W: std::io::Write>(&self, w: &mut W) -> std::io::Result<()> {
        write_tsv(&self.histogram, Some(self), w)
    }
}

impl core::fmt::Display for ProfileSnapshot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.format_summary())
    }
}
