//! `secantus-cloud-worker-mdb`: one awake MongoDB database.

use std::process::ExitCode;

use secantus_cloud_worker::{run, Allocator, Server, Start};

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

struct Mdb(secantus_mdb::Server);

impl Server for Mdb {
    fn open_work(&self) -> (u64, u64) {
        let (cursors, transactions) = self.0.open_work();
        (cursors as u64, transactions.max(0) as u64)
    }
}

fn main() -> ExitCode {
    let prepare = || secantus_mdb::prepare().map_err(|e| e.to_string());
    run(prepare, secantus_mdb::just_forked, |start: Start| {
        secantus_mdb::Server::builder()
            .storage_path(start.home)
            .files(start.files)
            .unix_listener(start.listener)
            .preallocate_log(false)
            .spill_at_start(false)
            .cache_size(start.cache_size)
            .journal_every_write(true)
            .test_commands(false)
            .diagnostic_data(false)
            // A database awake for less than a minute at a time would never
            // come to the monitor's first pass.
            .ttl_sweep_at_start(true)
            .start()
            .map(|s| Box::new(Mdb(s)) as Box<dyn Server>)
            .map_err(|e| e.to_string())
    })
}
