use super::*;
use crate::buffer::PooledBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

#[test]
fn noop_controller_returns_zero_reports() {
    let ctrl = NoopController;
    assert_eq!(ctrl.purge_global(), PurgeReport::default());
    assert_eq!(ctrl.purge_global().total_upper_bound(), 0);
    assert_eq!(
        ctrl.trim_current_thread(TrimPolicy::Aggressive),
        ThreadTrimReport::default()
    );
    assert_eq!(ctrl.thread_budget(), ThreadBudget::default());
}

#[test]
fn trim_policy_respects_preserve_buffers_vs_keep_bytes_and_aggressive() {
    let ctrl = YimallocController;
    let _ = ctrl.trim_current_thread(TrimPolicy::Aggressive);

    // Park one scratch buffer in the calling thread's pool.
    {
        let mut buf = PooledBuf::with_capacity(4096);
        buf.extend_from_slice(b"hello");
    }
    let before = ctrl.thread_budget();
    assert!(before.pooled_buf_count >= 1);
    assert!(before.pooled_buf_bytes >= 4096);

    // PreserveBuffers must leave parked PooledBuf untouched.
    let kept = ctrl.trim_current_thread(TrimPolicy::PreserveBuffers {
        max_allocator_bytes: 256 * 1024,
    });
    assert_eq!(kept.buffer_pool_bytes, 0);
    let mid = ctrl.thread_budget();
    assert_eq!(mid.pooled_buf_count, before.pooled_buf_count);
    assert_eq!(mid.pooled_buf_bytes, before.pooled_buf_bytes);

    // KeepBytes drains the scratch pool and reports exact capacity released.
    let drained = ctrl.trim_current_thread(TrimPolicy::BLOCKING_TASK);
    assert_eq!(drained.buffer_pool_bytes, before.pooled_buf_bytes);
    let after = ctrl.thread_budget();
    assert_eq!(after.pooled_buf_count, 0);
    assert_eq!(after.pooled_buf_bytes, 0);
}

#[derive(Clone)]
struct CountingController(Arc<AtomicUsize>);

impl AllocatorController for CountingController {
    fn purge_global(&self) -> PurgeReport {
        PurgeReport::default()
    }

    fn trim_current_thread(&self, _policy: TrimPolicy) -> ThreadTrimReport {
        self.0.fetch_add(1, Ordering::Relaxed);
        ThreadTrimReport {
            buffer_pool_bytes: 128,
            allocator_bytes: 256,
        }
    }

    fn thread_budget(&self) -> ThreadBudget {
        ThreadBudget::default()
    }
}

#[test]
fn scoped_thread_trim_runs_on_drop_finish_and_unwind_and_respects_disarm() {
    let hits = Arc::new(AtomicUsize::new(0));
    let ctrl = CountingController(Arc::clone(&hits));

    {
        let _g = ScopedThreadTrim::new(ctrl.clone(), TrimPolicy::BLOCKING_TASK);
    }
    assert_eq!(hits.load(Ordering::Relaxed), 1);

    {
        let mut g = ScopedThreadTrim::new(ctrl.clone(), TrimPolicy::BLOCKING_TASK);
        g.disarm();
    }
    assert_eq!(hits.load(Ordering::Relaxed), 1);

    let report = ScopedThreadTrim::new(ctrl.clone(), TrimPolicy::Aggressive).finish();
    assert_eq!(report.total(), 384);
    assert_eq!(hits.load(Ordering::Relaxed), 2);

    let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = ScopedThreadTrim::new(ctrl.clone(), TrimPolicy::WORKER_STOP);
        panic!("boom");
    }));
    assert!(panic_res.is_err());
    assert_eq!(hits.load(Ordering::Relaxed), 3);
}

#[test]
fn purge_report_sums_stages_with_saturation() {
    let report = PurgeReport {
        central_bytes: 10,
        large_bin_bytes: 20,
        warm_pool_bytes: 30,
        cabi_map_bytes: 40,
    };
    assert_eq!(report.total_upper_bound(), 100);
    let sat = PurgeReport {
        central_bytes: usize::MAX,
        warm_pool_bytes: 1,
        ..PurgeReport::default()
    };
    assert_eq!(sat.total_upper_bound(), usize::MAX);
}

#[test]
fn adaptive_controller_scales_across_normal_elevated_and_critical_pressure() {
    let hits = Arc::new(AtomicUsize::new(0));
    #[derive(Clone)]
    struct BudgetMock {
        hits: Arc<AtomicUsize>,
        purges: Arc<AtomicUsize>,
        thread_bytes: Arc<AtomicUsize>,
    }
    impl AllocatorController for BudgetMock {
        fn purge_global(&self) -> PurgeReport {
            self.purges.fetch_add(1, Ordering::Relaxed);
            PurgeReport {
                warm_pool_bytes: 4096,
                ..PurgeReport::default()
            }
        }
        fn trim_current_thread(&self, _policy: TrimPolicy) -> ThreadTrimReport {
            self.hits.fetch_add(1, Ordering::Relaxed);
            ThreadTrimReport {
                allocator_bytes: 512,
                buffer_pool_bytes: 0,
            }
        }
        fn thread_budget(&self) -> ThreadBudget {
            ThreadBudget {
                cached_allocator_bytes: self.thread_bytes.load(Ordering::Relaxed),
                pooled_buf_count: 0,
                pooled_buf_bytes: 0,
            }
        }
    }

    let purges = Arc::new(AtomicUsize::new(0));
    let thread_bytes = Arc::new(AtomicUsize::new(100));
    let policy = BudgetPolicy::LOW_MEMORY.with_process_rss_limits(Some(1_000), Some(2_000));
    let ctrl = AdaptiveController::new(
        BudgetMock {
            hits: Arc::clone(&hits),
            purges: Arc::clone(&purges),
            thread_bytes: Arc::clone(&thread_bytes),
        },
        policy,
    );

    // Normal: zero calls.
    let normal = ctrl.reclaim_with_rss(Some(500));
    assert_eq!(normal.pressure, PressureLevel::Normal);
    assert_eq!(ctrl.maybe_trim_current_thread().total(), 0);
    assert_eq!(hits.load(Ordering::Relaxed), 0);
    assert_eq!(purges.load(Ordering::Relaxed), 0);

    // Thread over soft budget triggers maybe_trim_current_thread without global purge.
    thread_bytes.store(512 * 1024, Ordering::Relaxed);
    assert_eq!(ctrl.maybe_trim_current_thread().total(), 512);
    assert_eq!(hits.load(Ordering::Relaxed), 1);
    assert_eq!(purges.load(Ordering::Relaxed), 0);

    // Process RSS >= soft triggers Elevated trim (no global purge).
    thread_bytes.store(100, Ordering::Relaxed);
    let elevated = ctrl.reclaim_with_rss(Some(1_200));
    assert_eq!(elevated.pressure, PressureLevel::Elevated);
    assert_eq!(hits.load(Ordering::Relaxed), 2);
    assert_eq!(purges.load(Ordering::Relaxed), 0);

    // Process RSS >= hard triggers Critical trim + global purge.
    let critical = ctrl.reclaim_with_rss(Some(2_500));
    assert_eq!(critical.pressure, PressureLevel::Critical);
    assert_eq!(critical.global_purge.warm_pool_bytes, 4096);
    assert_eq!(hits.load(Ordering::Relaxed), 3);
    assert_eq!(purges.load(Ordering::Relaxed), 1);
}
