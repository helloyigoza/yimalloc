//! Allocation dispatch.
mod big;
mod global;
mod route;
pub(crate) use big::*;
pub use global::*;
pub use route::Yimalloc;
pub(crate) use route::*;
