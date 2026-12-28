//! The list of the crates in a released zan, for security scanners.
//!
//! `installer/build.py` writes the list and gives its file name in
//! `ZAN_CRATE_LIST`. The format is the one of `cargo auditable`: JSON,
//! compressed with zlib, in the section `.dep-v0`. A scanner finds the list
//! by the name of the section, so zan itself does not use it.

#[allow(
    unsafe_code,
    reason = "the list must be in the section that scanners read"
)]
#[used]
// SAFETY: no other code puts data in this section, and nothing runs it.
#[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,.dep-v0"))]
#[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = ".dep-v0"))]
static CRATE_LIST: [u8; include_bytes!(env!("ZAN_CRATE_LIST")).len()] =
    *include_bytes!(env!("ZAN_CRATE_LIST"));
