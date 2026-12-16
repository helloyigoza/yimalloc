#![forbid(unsafe_code)]

//! `FudChartsFootprint` profile as `#[global_allocator]` in a safe-only test crate.

mod profile_common;

#[global_allocator]
static ALLOC: yimalloc::profiles::FudChartsFootprint = yimalloc::profiles::FudChartsFootprint;

profile_common::define_profile_tests!(
    yimalloc::profiles::FudChartsFootprint,
    yimalloc::profiles::FUD_CHARTS_FOOTPRINT_SPEC
);
