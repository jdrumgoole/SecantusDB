//! Vector distances and the approximate nearest neighbour indexes over them,
//! after pgvector 0.6.0, for SecantusDB's servers.
//!
//! Nothing here knows WiredTiger, PostgreSQL or MongoDB: an index reads and
//! writes its nodes through a trait, and a vector is a slice of
//! little-endian `f32` bytes at any alignment, as a stored value holds it.

mod arena;
pub mod build;
pub mod distance;
pub mod hnsw;
