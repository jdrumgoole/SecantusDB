//! `secantus-cloud`: the gateway of a host that serves very many MongoDB and
//! PostgreSQL databases (`tasks/plan-agent-cloud.md`, part 4).
//!
//! A client connects with an ordinary driver and an ordinary connection
//! string. The gateway works out which database it names, authenticates it,
//! wakes that database if it is asleep (a worker process per awake database,
//! `worker`), and relays. What a driver's monitoring asks -- `hello`, `ping`
//! -- it answers itself, so a connected but idle client neither wakes a
//! database nor keeps one awake.
//!
//! - `catalogue`: the databases that exist, on disk; nothing is held in
//!   memory for one that is asleep.
//! - `manager`: the ones that are awake: waking, sleeping, the cap on them.
//! - `limits`: what one of them may take of the host.
//! - `volumes`: the object store. `keepers`: the servers that hold what is on
//!   its way there, if there are any.
//! - `mongo`, `pg`: the two wires. `api`: the HTTP control API.

pub mod api;
pub mod auth;
pub mod catalogue;
pub mod config;
pub mod gate;
pub mod gateway;
pub mod keepers;
pub mod limits;
pub mod manager;
pub mod mongo;
pub mod net;
pub mod pg;
pub mod pool;
pub mod process;
pub mod slow;
pub mod volumes;
pub mod worker;

/// The maps and rings stay whole across a panic elsewhere: every change to
/// them is one insert or remove.
pub(crate) fn locked<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
