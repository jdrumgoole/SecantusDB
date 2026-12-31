//! A worker of a MongoDB database is killed while clients write and read:
//! nothing a `majority` read showed is missing when the database wakes
//! again, elsewhere, from what the object store has.
#![cfg(feature = "mdb")]

#[path = "../../secantusdb/tests/kill/mod.rs"]
mod kill;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use secantus_cloud_worker::VolumeFiles;
use secantus_mdb::Server;
use secantus_storage::Files;
use secantus_volume::{create, DelayedStore, FileStore, ObjectStore, Options, Volume};

/// A server as `src/bin/mdb.rs` starts one, on a volume in a store as slow
/// as a remote one, with nothing of its own on this host.
fn serve(dir: &Path) -> Server {
    let objects = dir.join("objects");
    let new = !objects.exists();
    let store: Arc<dyn ObjectStore> = Arc::new(DelayedStore {
        inner: FileStore::new(objects).unwrap(),
        write: Duration::from_millis(10),
        read: Duration::from_millis(5),
    });
    if new {
        create(&*store, "db").unwrap();
    }
    let here = dir.join(std::process::id().to_string());
    let home = here.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let options = Options {
        cache_dir: here.join("cache"),
        cache_bytes: 1 << 30,
        head: None,
    };
    let volume = Arc::new(Volume::open(store, "db", &options).unwrap());
    volume.set_lazy(true);
    let server = Server::builder()
        .storage_path(home)
        .files(Files(Arc::new(VolumeFiles::new(volume.clone()))))
        .preallocate_log(false)
        .spill_at_start(false)
        .journal_every_write(true)
        .test_commands(false)
        .diagnostic_data(false)
        .start()
        .unwrap();
    volume.set_lazy(false);
    server
}

#[test]
fn a_killed_worker_takes_nothing_a_majority_read_showed() {
    kill::majority_reads_outlive_a_kill(
        "a_killed_worker_takes_nothing_a_majority_read_showed",
        5,
        serve,
    );
}
