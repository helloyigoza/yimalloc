//! `tests` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(test)]
use crate::class;

const YIMALLOC_021: ProfileSpec = ProfileSpec {
    name: "yimalloc-default",
    large_slots: 8,
    tcache_bin_budget: 256 * 1024,
    tcache_large_budget: 1024 * 1024,
    cap_bytes_per_class: 10 * 1024,
    max_warm_small_slices: 64,
    max_warm_large_granules: 6144,
    large_bin_max_bytes: 48 * 1024 * 1024,
    large_bin_per_bin_bytes: 8 * 1024 * 1024,
    huge_cache_max_bytes: 56 * 1024 * 1024,
    huge_decay_ns: 200_000_000,
};

#[test]
fn default_profile_matches_0_2_1_constants() {
    assert_eq!(YIMALLOC_SPEC, YIMALLOC_021);
    assert_eq!(<crate::Yimalloc as AllocPolicy>::LARGE_SLOTS, 8);
    assert_eq!(
        <crate::Yimalloc as AllocPolicy>::TCACHE_BIN_BUDGET,
        256 * 1024
    );
    assert_eq!(
        <crate::Yimalloc as AllocPolicy>::TCACHE_LARGE_BUDGET,
        1024 * 1024
    );
    assert_eq!(
        <crate::Yimalloc as AllocPolicy>::CAP_BYTES_PER_CLASS,
        10 * 1024
    );
    assert_eq!(<crate::Yimalloc as AllocPolicy>::MAX_WARM_SMALL_SLICES, 64);
    assert_eq!(
        <crate::Yimalloc as AllocPolicy>::MAX_WARM_LARGE_GRANULES,
        6144
    );
    assert_eq!(
        <crate::Yimalloc as AllocPolicy>::LARGE_BIN_MAX_BYTES,
        48 * 1024 * 1024
    );
    assert_eq!(
        <crate::Yimalloc as AllocPolicy>::LARGE_BIN_PER_BIN_BYTES,
        8 * 1024 * 1024
    );
    assert_eq!(
        <crate::Yimalloc as AllocPolicy>::HUGE_CACHE_MAX_BYTES,
        56 * 1024 * 1024
    );
    assert_eq!(<crate::Yimalloc as AllocPolicy>::HUGE_DECAY_NS, 200_000_000);
}

#[test]
fn app_profile_knob_table_is_distinct_and_matches_specs() {
    let specs = [
        ESCAPE_AGENT_SPEC,
        FUD_CHARTS_APP_SPEC,
        FUD_CHARTS_FOOTPRINT_SPEC,
    ];
    for (i, a) in specs.iter().enumerate() {
        assert_ne!(*a, YIMALLOC_021, "{} equals default", a.name);
        for b in specs.iter().skip(i + 1) {
            assert_ne!(*a, *b, "{} and {} are identical", a.name, b.name);
        }
    }
    assert_eq!(EscapeAgent::SPEC, ESCAPE_AGENT_SPEC);
    assert_eq!(FudChartsApp::SPEC, FUD_CHARTS_APP_SPEC);
    assert_eq!(FudChartsFootprint::SPEC, FUD_CHARTS_FOOTPRINT_SPEC);

    assert_eq!(ESCAPE_AGENT_SPEC.large_slots, 4);
    assert_eq!(ESCAPE_AGENT_SPEC.tcache_bin_budget, 128 * 1024);
    assert_eq!(ESCAPE_AGENT_SPEC.tcache_large_budget, 256 * 1024);
    assert_eq!(ESCAPE_AGENT_SPEC.cap_bytes_per_class, 8 * 1024);
    assert_eq!(ESCAPE_AGENT_SPEC.max_warm_small_slices, 32);
    assert_eq!(ESCAPE_AGENT_SPEC.max_warm_large_granules, 2048);
    assert_eq!(ESCAPE_AGENT_SPEC.large_bin_max_bytes, 24 * 1024 * 1024);
    assert_eq!(ESCAPE_AGENT_SPEC.large_bin_per_bin_bytes, 4 * 1024 * 1024);
    assert_eq!(ESCAPE_AGENT_SPEC.huge_cache_max_bytes, 32 * 1024 * 1024);
    assert_eq!(ESCAPE_AGENT_SPEC.huge_decay_ns, 100_000_000);

    assert_eq!(FUD_CHARTS_APP_SPEC.large_slots, 12);
    assert_eq!(FUD_CHARTS_APP_SPEC.tcache_bin_budget, 384 * 1024);
    assert_eq!(FUD_CHARTS_APP_SPEC.tcache_large_budget, 1024 * 1024);
    assert_eq!(FUD_CHARTS_APP_SPEC.cap_bytes_per_class, 12 * 1024);
    assert_eq!(FUD_CHARTS_APP_SPEC.max_warm_small_slices, 64);
    assert_eq!(FUD_CHARTS_APP_SPEC.max_warm_large_granules, 6144);
    assert_eq!(FUD_CHARTS_APP_SPEC.large_bin_max_bytes, 48 * 1024 * 1024);
    assert_eq!(FUD_CHARTS_APP_SPEC.large_bin_per_bin_bytes, 8 * 1024 * 1024);
    assert_eq!(FUD_CHARTS_APP_SPEC.huge_cache_max_bytes, 48 * 1024 * 1024);
    assert_eq!(FUD_CHARTS_APP_SPEC.huge_decay_ns, 200_000_000);

    assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.large_slots, 16);
    assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.tcache_bin_budget, 512 * 1024);
    assert_eq!(
        FUD_CHARTS_FOOTPRINT_SPEC.tcache_large_budget,
        2 * 1024 * 1024
    );
    assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.cap_bytes_per_class, 12 * 1024);
    assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.max_warm_small_slices, 96);
    assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.max_warm_large_granules, 8192);
    assert_eq!(
        FUD_CHARTS_FOOTPRINT_SPEC.large_bin_max_bytes,
        64 * 1024 * 1024
    );
    assert_eq!(
        FUD_CHARTS_FOOTPRINT_SPEC.large_bin_per_bin_bytes,
        12 * 1024 * 1024
    );
    assert_eq!(
        FUD_CHARTS_FOOTPRINT_SPEC.huge_cache_max_bytes,
        64 * 1024 * 1024
    );
    assert_eq!(FUD_CHARTS_FOOTPRINT_SPEC.huge_decay_ns, 150_000_000);
}

fn check_policy<P: AllocPolicy>(s: ProfileSpec) {
    assert_eq!(P::policy_params().caps, P::CAPS);
    assert_eq!(P::policy_params().large_slots, s.large_slots);
    assert_eq!(P::policy_params().bin_budget, s.tcache_bin_budget);
    assert_eq!(P::policy_params().large_budget, s.tcache_large_budget);
    assert_eq!(P::LARGE_SLOTS, s.large_slots);
    assert_eq!(P::TCACHE_BIN_BUDGET, s.tcache_bin_budget);
    assert_eq!(P::TCACHE_LARGE_BUDGET, s.tcache_large_budget);
    assert_eq!(P::CAP_BYTES_PER_CLASS, s.cap_bytes_per_class);
    assert_eq!(P::MAX_WARM_SMALL_SLICES, s.max_warm_small_slices);
    assert_eq!(P::MAX_WARM_LARGE_GRANULES, s.max_warm_large_granules);
    assert_eq!(P::LARGE_BIN_MAX_BYTES, s.large_bin_max_bytes);
    assert_eq!(P::LARGE_BIN_PER_BIN_BYTES, s.large_bin_per_bin_bytes);
    assert_eq!(P::HUGE_CACHE_MAX_BYTES, s.huge_cache_max_bytes);
    assert_eq!(P::HUGE_DECAY_NS, s.huge_decay_ns);
    assert_eq!(
        P::CAPS,
        class::build_caps_with(s.cap_bytes_per_class),
        "{} CAPS mismatch",
        s.name
    );
    assert_eq!(
        P::MAX_CHAINS,
        class::build_max_chains_with(s.cap_bytes_per_class),
        "{} MAX_CHAINS mismatch",
        s.name
    );
    for (c, &cap) in P::CAPS.iter().enumerate() {
        assert!((4..=128).contains(&cap), "{} class {c}", s.name);
        let batch = (cap / 2) as usize;
        assert!(batch >= 2 && batch < cap as usize);
        assert!((4..=64).contains(&P::MAX_CHAINS[c]));
    }
}

#[test]
fn policy_constants_match_specs_and_caps() {
    check_policy::<crate::Yimalloc>(YIMALLOC_SPEC);
    check_policy::<EscapeAgent>(ESCAPE_AGENT_SPEC);
    check_policy::<FudChartsApp>(FUD_CHARTS_APP_SPEC);
    check_policy::<FudChartsFootprint>(FUD_CHARTS_FOOTPRINT_SPEC);
    if !<crate::Yimalloc as AllocPolicy>::USE_EXPERIMENTS {
        panic!("default profile must keep experimental routes enabled");
    }
    const {
        assert!(!<EscapeAgent as AllocPolicy>::USE_EXPERIMENTS);
    }
    const {
        assert!(!<FudChartsApp as AllocPolicy>::USE_EXPERIMENTS);
    }
    const {
        assert!(!<FudChartsFootprint as AllocPolicy>::USE_EXPERIMENTS);
    }
}

#[test]
fn app_profile_types_are_unit_constructible_and_default() {
    let a: EscapeAgent = EscapeAgent;
    let b = EscapeAgent::new();
    let c: EscapeAgent = Default::default();
    assert_eq!(a, b);
    assert_eq!(b, c);
    let _: FudChartsApp = FudChartsApp;
    let _ = FudChartsApp::new();
    let _: FudChartsApp = Default::default();
    let _: FudChartsFootprint = FudChartsFootprint;
    let _ = FudChartsFootprint::new();
    let _: FudChartsFootprint = Default::default();
    assert_eq!(EscapeAgent::profile_spec(), ESCAPE_AGENT_SPEC);
    assert_eq!(FudChartsApp::profile_spec(), FUD_CHARTS_APP_SPEC);
    assert_eq!(
        FudChartsFootprint::profile_spec(),
        FUD_CHARTS_FOOTPRINT_SPEC
    );
    // Distinct zero-sized types (not aliases of each other/Yimalloc).
    assert_eq!(core::mem::size_of::<EscapeAgent>(), 0);
    assert_eq!(core::mem::size_of::<FudChartsApp>(), 0);
    assert_eq!(core::mem::size_of::<FudChartsFootprint>(), 0);
    assert_eq!(core::mem::size_of::<crate::Yimalloc>(), 0);
}
