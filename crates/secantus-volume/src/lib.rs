//! A log-structured volume over object storage.
//!
//! A [`Volume`] is a set of files. Every change to them is an operation in one
//! ordered stream; [`Volume::sync`] makes the stream so far durable as one
//! immutable segment object and returns once it is. After a crash the volume
//! holds some prefix of the stream, never a later write without an earlier
//! one, and never less than the last `sync` that returned.
//!
//! Segments are numbered, and each is created only if its number is free. Two
//! processes that open one volume therefore cannot both go on writing it: the
//! second to write a number is told so ([`Error::Fenced`]) before it has
//! acknowledged anything.
//!
//! A branch ([`branch`]) is a new volume that names a parent and one of its
//! segments. It copies nothing, so its cost does not depend on the parent's
//! size, and it needs nothing of a process that has the parent open.

mod cache;
mod clean;
mod codec;
pub mod disk;
mod error;
mod index;
mod joined;
mod proxy;
mod s3;
mod segment;
mod store;
mod volume;

pub use clean::{clean, delete, Cleaned};
pub use error::{Error, Result};
pub use joined::{join, JoinedStore};
pub use proxy::{serve, Serving, SocketStore};
pub use s3::{S3Config, S3Store};
pub use store::{Created, DelayedStore, FileStore, ObjectStore};
pub use volume::{branch, create, head, segment_at_time, FileId, Options, Stats, Volume};
