//! Tests for semantic preset aliases and (on Nightly) `allocator-api` impls.

#![cfg_attr(feature = "allocator-api", allow(stable_features))]
#![cfg_attr(feature = "allocator-api", feature(allocator_api))]

mod safe_construction {
    #![forbid(unsafe_code)]

    use yimalloc::profiles::{
        Balanced, EscapeAgent, FudChartsApp, FudChartsFootprint, HighThroughput, LowRss,
        ESCAPE_AGENT_SPEC, FUD_CHARTS_APP_SPEC, FUD_CHARTS_FOOTPRINT_SPEC,
    };

    #[test]
    fn presets_are_unit_constructible_in_safe_code() {
        let low: LowRss = LowRss::new();
        let bal: Balanced = Balanced::new();
        let hi: HighThroughput = HighThroughput::new();
        assert_eq!(LowRss::profile_spec(), ESCAPE_AGENT_SPEC);
        assert_eq!(Balanced::profile_spec(), FUD_CHARTS_APP_SPEC);
        assert_eq!(HighThroughput::profile_spec(), FUD_CHARTS_FOOTPRINT_SPEC);
        assert_eq!(LowRss::profile_spec(), ESCAPE_AGENT_SPEC);
        assert_eq!(Balanced::profile_spec(), FUD_CHARTS_APP_SPEC);
        assert_eq!(HighThroughput::profile_spec(), FUD_CHARTS_FOOTPRINT_SPEC);
        let _ = (low, bal, hi);
        assert_eq!(LowRss::SPEC, EscapeAgent::SPEC);
        assert_eq!(Balanced::SPEC, FudChartsApp::SPEC);
        assert_eq!(HighThroughput::SPEC, FudChartsFootprint::SPEC);

        let root_low: yimalloc::LowRss = yimalloc::LowRss::new();
        let root_bal: yimalloc::Balanced = Default::default();
        let root_hi: yimalloc::HighThroughput = yimalloc::HighThroughput::new();
        assert_eq!(yimalloc::LowRss::profile_spec(), ESCAPE_AGENT_SPEC);
        assert_eq!(yimalloc::Balanced::profile_spec(), FUD_CHARTS_APP_SPEC);
        assert_eq!(
            yimalloc::HighThroughput::profile_spec(),
            FUD_CHARTS_FOOTPRINT_SPEC
        );
        let _ = (root_low, root_bal, root_hi);
        assert_eq!(core::mem::size_of::<LowRss>(), 0);
        assert_eq!(core::mem::size_of::<Balanced>(), 0);
        assert_eq!(core::mem::size_of::<HighThroughput>(), 0);
    }
}

use core::alloc::{GlobalAlloc, Layout};
use yimalloc::profiles::{
    Balanced, EscapeAgent, FudChartsApp, FudChartsFootprint, HighThroughput, LowRss,
    ESCAPE_AGENT_SPEC, FUD_CHARTS_APP_SPEC, FUD_CHARTS_FOOTPRINT_SPEC,
};

fn exercise_global_alloc<P: GlobalAlloc + Copy>(alloc: P) {
    unsafe {
        let layout = Layout::from_size_align(137, 8).unwrap();
        let p = alloc.alloc(layout);
        assert!(!p.is_null());
        assert_eq!(p as usize % 8, 0);
        core::ptr::write_bytes(p, 0xA5, 137);

        let zlayout = Layout::from_size_align(64, 16).unwrap();
        let z = alloc.alloc_zeroed(zlayout);
        assert!(!z.is_null());
        assert!((0..64).all(|i| *z.add(i) == 0));

        let grown = Layout::from_size_align(8192, 8).unwrap();
        let q = alloc.realloc(p, layout, 8192);
        assert!(!q.is_null());
        assert!((0..137).all(|i| *q.add(i) == 0xA5));
        core::ptr::write_bytes(q.add(137), 0x5A, 8192 - 137);

        let r = alloc.realloc(q, grown, 17);
        assert!(!r.is_null());
        assert!((0..17).all(|i| *r.add(i) == 0xA5));

        alloc.dealloc(r, Layout::from_size_align(17, 8).unwrap());
        alloc.dealloc(z, zlayout);
    }
}

#[test]
fn presets_global_alloc_works_and_matches_underlying_policy() {
    assert_eq!(LowRss::SPEC, ESCAPE_AGENT_SPEC);
    assert_eq!(Balanced::SPEC, FUD_CHARTS_APP_SPEC);
    assert_eq!(HighThroughput::SPEC, FUD_CHARTS_FOOTPRINT_SPEC);
    assert_eq!(LowRss::profile_spec(), EscapeAgent::profile_spec());
    assert_eq!(Balanced::profile_spec(), FudChartsApp::profile_spec());
    assert_eq!(
        HighThroughput::profile_spec(),
        FudChartsFootprint::profile_spec()
    );
    exercise_global_alloc(LowRss::new());
    exercise_global_alloc(Balanced::new());
    exercise_global_alloc(HighThroughput::new());
}

#[cfg(feature = "allocator-api")]
mod allocator_api_tests {
    #![forbid(unsafe_code)]

    use yimalloc::profiles::{
        Balanced, EscapeAgent, FudChartsApp, FudChartsFootprint, HighThroughput, LowRss,
    };

    fn check_vec_with_allocator<A: core::alloc::Allocator>(alloc: A) {
        let mut v: Vec<u8, &A> = Vec::new_in(&alloc);
        assert!(v.is_empty());
        for i in 0..10_000usize {
            v.push((i % 251) as u8);
        }
        v.reserve(32_000);
        assert_eq!(v.len(), 10_000);
        for (i, &b) in v.iter().enumerate() {
            assert_eq!(b, (i % 251) as u8);
        }
        v.shrink_to_fit();
        for (i, &b) in v.iter().enumerate() {
            assert_eq!(b, (i % 251) as u8);
        }
        v.clear();
        drop(v);

        let mut z: Vec<u8, &A> = Vec::new_in(&alloc);
        z.resize(4096, 0);
        assert!(z.iter().all(|&b| b == 0));
        z.fill(0x7C);
        assert!(z.iter().all(|&b| b == 0x7C));
        drop(z);
    }

    #[test]
    fn allocator_api_all_four_types_drive_vec() {
        check_vec_with_allocator(yimalloc::Yimalloc::new());
        check_vec_with_allocator(LowRss::new());
        check_vec_with_allocator(Balanced::new());
        check_vec_with_allocator(HighThroughput::new());
        check_vec_with_allocator(EscapeAgent::new());
        check_vec_with_allocator(FudChartsApp::new());
        check_vec_with_allocator(FudChartsFootprint::new());
    }
}
