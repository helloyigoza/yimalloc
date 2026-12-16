#![forbid(unsafe_code)]

//! `FudChartsApp` profile as `#[global_allocator]` in a safe-only test crate.

mod profile_common;

#[global_allocator]
static ALLOC: yimalloc::profiles::FudChartsApp = yimalloc::profiles::FudChartsApp::new();

profile_common::define_profile_tests!(
    yimalloc::profiles::FudChartsApp,
    yimalloc::profiles::FUD_CHARTS_APP_SPEC
);
