//! Extracts a zip while consuming it: entries are unpacked last to first and the zip is cut
//! back after each one, so the disk only needs room for the largest entry, not a second copy.

pub mod archive;
pub mod extract;
pub mod parts;
pub mod plan;
mod spanned;

pub use extract::{Outcome, Progress, extract};
pub use plan::{Plan, inspect};

/// Kept free on top of what the extraction needs, so a big file never fills the disk to the brim.
pub const MARGIN: u64 = 2 << 30;
