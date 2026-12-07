//! SQL queries and index-analysis detectors, split by concern.
//!
//! - [`unused`] — unused-index detection and per-index observation windows,
//! - [`fragmentation`] — B-tree fragmentation / bloat scoring,
//! - [`sargable`] — missing-index detection on SARGable predicates,
//! - [`index_state`] — existence / validity checks and invalid-index cleanup,
//! - [`shared`] — helpers shared between detectors.
//!
//! The public API is unchanged: the detector modules are re-exported here,
//! so the `crate::db::queries::X` paths keep working exactly as before.

pub mod fragmentation;
pub mod index_state;
pub mod sargable;
pub mod shared;
pub mod unused;

// Public API unchanged: glob re-exports keep every name reachable as
// `crate::db::queries::X` exactly as before the split (this is a binary
// crate, so a `pub use` of a name nobody references would warn as unused;
// globs avoid that and preserve the whole surface).
// `shared` is not re-exported: its only name, `extension_schema`, is
// consumed through `super::shared::` by the sibling modules, and no
// caller uses the `crate::db::queries::` path for it.
pub use fragmentation::*;
pub use index_state::*;
pub use sargable::*;
pub use unused::*;

#[cfg(test)]
mod testutil {
    /// Database targeted by the live tests below: overridable via
    /// `PGINDEXAI_TEST_DB` so CI or any machine can point at another
    /// database without a source edit; falls back to the demo database
    /// created by `install.sh`.
    pub fn test_db() -> String {
        std::env::var("PGINDEXAI_TEST_DB").unwrap_or_else(|_| "pgindexai_demo".to_string())
    }
}
