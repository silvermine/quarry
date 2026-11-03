//! Test doubles: an in-memory store, wrappers that count or delay store calls, and a
//! clock a test controls.

pub mod counting_blob_store;
pub mod fixed_clock;
pub mod latency_blob_store;
pub mod memory_blob_store;
