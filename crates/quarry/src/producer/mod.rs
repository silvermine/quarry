//! The producer side of the write path (docs/producers.md): the typed transaction API, and
//! the part and commit-record format it writes and builders read.

pub mod format;
#[allow(clippy::module_inception)]
pub mod producer;
