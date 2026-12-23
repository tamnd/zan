//! Look up Lean packages in the Reservoir index, as Lake does.
//!
//! A `require` with a scope and no Git URL, such as
//! `require "leanprover-community" / "batteries"`, gets its Git URL, its
//! default branch and its versions from Reservoir. [`Reservoir`] sends the
//! same requests as Lake, with the same headers, and saves each answer in
//! `<store>/index-v1/reservoir/` for one hour.
//!
//! The answers come from the network. zan limits their size and checks
//! each name, URL, ref and path in them before it returns them (see
//! [`check`]).
//!
//! The API URL comes from [`api_url`], which reads `RESERVOIR_API_URL` and
//! `RESERVOIR_API_BASE_URL` as Lake does. `zan-cache-lake` uses the same
//! function for the Reservoir cache service.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod api;
mod cache;
pub mod check;
mod client;
mod error;
mod model;

pub use api::{ApiError, DEFAULT_API, HEADERS, api_url, response_data, uri_encode, with_headers};
pub use client::{MAX_AGE, MAX_PACKAGE, MAX_VERSIONS, Reservoir};
pub use error::Error;
pub use model::{GitSource, Package, Version};
