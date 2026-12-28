//! Which commits wait for the log, in a store whose every commit does.

use bson::{doc, Document};
use secantus_storage::{without_commit_sync, wt_config, Storage, StorageOptions};

fn syncs(st: &Storage) -> i64 {
    let (_, all) = st.wt_statistics().unwrap();
    let (_, n) = all
        .iter()
        .find(|(name, _)| name == "log: log sync operations")
        .unwrap();
    *n
}

/// A commit a transaction made outside itself, as `nextval` does, is synced
/// with the transaction and not before.
#[test]
fn a_transaction_syncs_for_what_was_committed_beside_it() {
    let home = tempfile::tempdir().unwrap();
    let st = Storage::open_with_options(
        home.path().to_str().unwrap(),
        &StorageOptions {
            wt_config: Some(wt_config("32M", 100, true, "16MB")),
            ..StorageOptions::default()
        },
    )
    .unwrap();
    let insert = |coll: &str, id: i32| {
        let doc = bson::to_vec(&doc! {"_id": id}).unwrap();
        st.insert_one("app", coll, &doc).unwrap();
    };
    insert("beside", 0);
    insert("rows", 0);
    for (n, writes) in [(1, true), (2, false)] {
        let mut txn = st.begin_user_transaction().unwrap();
        let before = syncs(&st);
        st.with_user_transaction(&mut txn, || {
            without_commit_sync(|| st.outside_user_transaction(|| insert("beside", n)));
            if writes {
                insert("rows", n);
            }
        })
        .unwrap();
        assert_eq!(syncs(&st), before, "nothing was promised yet");
        // On another thread, as a server's pool of them may.
        std::thread::scope(|s| {
            s.spawn(|| st.commit_user_transaction(&mut txn).unwrap());
        });
        assert_eq!(syncs(&st), before + 1, "the transaction wrote: {writes}");
    }
    // On its own a commit waits.
    let before = syncs(&st);
    insert("beside", 3);
    assert_eq!(syncs(&st), before + 1);
    let all = st.find_matching("app", "beside", &Document::new()).unwrap();
    assert_eq!(all.len(), 4);
}
