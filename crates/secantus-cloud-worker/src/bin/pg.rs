//! `secantus-cloud-worker-pg`: one awake PostgreSQL database.

use std::process::ExitCode;

use secantus_cloud_worker::{run, Allocator, Server, Start};

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

struct Pg {
    _server: secantus_pg::PgServer,
}

impl Server for Pg {
    /// The gateway sees both: a PostgreSQL cursor lives in a transaction, and
    /// every answer says whether one is open.
    fn open_work(&self) -> (u64, u64) {
        (0, 0)
    }
}

/// The one user of a database the gateway knows (its `api::OWNER`).
const OWNER: &str = "app";

fn main() -> ExitCode {
    // As `initdb --username app`: the owner is a role its catalogues list.
    secantus_pg::name_bootstrap_superuser(OWNER);
    let prepare = || secantus_pg::prepare().map_err(|e| e.to_string());
    run(prepare, secantus_pg::just_forked, |start: Start| {
        secantus_pg::PgServer::builder()
            .storage_path(start.home)
            .files(start.files)
            .unix_listener(start.listener)
            .preallocate_log(false)
            .cache_size(start.cache_size)
            .transaction_memory(start.transaction_memory)
            .trust_unknown_users(true)
            .start()
            .map(|s| Box::new(Pg { _server: s }) as Box<dyn Server>)
            .map_err(|e| e.to_string())
    })
}
