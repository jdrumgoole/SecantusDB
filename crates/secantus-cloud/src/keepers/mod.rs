//! Log keepers: a commit is durable once a majority of them hold it, and the
//! store gets it a little later (`tasks/plan-agent-cloud.md`, "Log keepers").
//!
//! - `wire`: what a gateway and a keeper say to each other.
//! - `log`: what a keeper decides. `disk`: what one holds and how it survives a
//!   crash. `server` puts it on the network.
//! - `quorum`: the gateway's side of the protocol, with no network, thread or
//!   clock in it, so a test can choose what happens in which order. `link`
//!   connects it to the keepers.
//! - `store`: the object store a gateway with keepers gives its volumes.

pub mod disk;
pub mod link;
mod log;
pub mod quorum;
pub mod server;
pub mod store;
pub mod wire;
