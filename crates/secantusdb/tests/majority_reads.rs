//! `readConcern: "majority"` reads show nothing that a crash can take: a
//! server is killed while clients write with `w: 1` and read. The cloud's
//! worker, which journals every write on a slower store, has the same test
//! (`crates/secantus-cloud-worker/tests/majority_reads.rs`).

mod kill;

use secantus_mdb::Server;

#[test]
fn a_kill_takes_nothing_a_majority_read_showed() {
    kill::majority_reads_outlive_a_kill("a_kill_takes_nothing_a_majority_read_showed", 5, |dir| {
        Server::builder().storage_path(dir).start().unwrap()
    });
}
