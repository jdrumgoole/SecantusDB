//! A process held to a limit refuses a commit that would take it past the
//! limit, while the transaction can still be rolled back. In a file of its
//! own: a limit is for the life of its process.
#![cfg(target_os = "linux")]

use bson::{doc, Bson};
use secantus_core::process_memory;
use secantus_storage::{Storage, StorageError, StorageOptions};

#[test]
fn a_commit_that_does_not_fit_the_memory_left_is_refused_whole() {
    let home = tempfile::tempdir().unwrap();
    let config = secantus_storage::wt_config("64M", 1000, false, "10MB").replace(
        "statistics=(fast)",
        "statistics=(fast),eviction_dirty_trigger=50,eviction_updates_trigger=50",
    );
    let st = Storage::open_with_options(
        home.path().to_str().unwrap(),
        &StorageOptions {
            wt_config: Some(config),
            transaction_memory: Some(1 << 30),
            ..StorageOptions::default()
        },
    )
    .unwrap();
    st.create_collection("app", "c").unwrap();
    let write = |from: i64, n: i64| {
        let mut txn = st.begin_user_transaction().unwrap();
        for i in from..from + n {
            let row = doc! {"_id": i, "pad": "x".repeat(1 << 20)};
            let row = secantus_core::bsondoc::to_vec(&row).unwrap();
            st.with_user_transaction(&mut txn, || st.insert("app", "c", vec![row], true))
                .unwrap()
                .unwrap();
        }
        st.commit_user_transaction(&mut txn)
    };
    // What 40 MB hold before their commit fits; the 140 of the commit do not.
    process_memory::watch(220 << 20, || {}).unwrap();
    assert!(matches!(
        write(0, 40),
        Err(StorageError::TransactionTooLargeForCache)
    ));
    assert!(process_memory::take_refused());
    write(100, 10).unwrap();
    for (id, found) in [(0, false), (39, false), (100, true), (109, true)] {
        let row = st.find_by_id("app", "c", &Bson::Int64(id)).unwrap();
        assert_eq!(row.is_some(), found, "{id}");
    }
}
