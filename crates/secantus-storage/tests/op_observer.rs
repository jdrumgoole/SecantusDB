//! The op observer reports each committed write to its collection, in
//! order, and nothing else (RM-418). Against real WiredTiger, with the oplog
//! on (a replica set) and off (a standalone).

use bson::{doc, Bson, Document};
use secantus_storage::{ObservedOp, Storage, StorageOptions};
use std::sync::{Arc, Mutex};

fn enc(d: &Document) -> Vec<u8> {
    bson::to_vec(d).unwrap()
}

fn check(oplog: bool) {
    let home = std::env::temp_dir().join(format!(
        "secantus-op-observer-{}-{oplog}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    {
        let mut st =
            Storage::open_with_options(home.to_str().unwrap(), &StorageOptions::default()).unwrap();
        st.set_enable_oplog(oplog);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        assert!(st.set_op_observer(
            "app",
            "c",
            Box::new(move |op| sink.lock().unwrap().push(op.clone()))
        ));
        assert!(!st.set_op_observer("app", "d", Box::new(|_| {})));
        let take = || std::mem::take(&mut *seen.lock().unwrap());

        let (one, two) = (doc! {"_id": 1, "x": 1}, doc! {"_id": 1, "x": 2});
        st.insert_one("app", "other", &enc(&one)).unwrap();
        st.insert_one("app", "c", &enc(&one)).unwrap();
        assert_eq!(take(), [ObservedOp::Put(enc(&one))]);
        // A statement that fails rolls back, and is not reported.
        assert!(st.insert_one("app", "c", &enc(&one)).is_err());
        assert_eq!(take(), []);
        st.replace_by_id("app", "c", &Bson::Int32(1), &enc(&two))
            .unwrap();
        st.delete_by_id("app", "c", &Bson::Int32(1)).unwrap();
        assert_eq!(
            take(),
            [ObservedOp::Put(enc(&two)), ObservedOp::Delete(enc(&two))]
        );
        // A rename is reported only as the drop of the target it replaces.
        st.rename_collection("app", "c", "app", "away", false)
            .unwrap();
        st.rename_collection("app", "away", "app", "c", false)
            .unwrap();
        assert_eq!(take(), []);
        st.rename_collection("app", "other", "app", "c", true)
            .unwrap();
        assert_eq!(take(), [ObservedOp::Drop]);
        st.drop_collection("app", "c").unwrap();
        st.drop_collection("app", "c").unwrap();
        assert_eq!(take(), [ObservedOp::Drop]);
        st.insert_one("app", "c", &enc(&one)).unwrap();
        st.drop_database("app").unwrap();
        assert_eq!(take(), [ObservedOp::Put(enc(&one)), ObservedOp::Drop]);
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn committed_writes_are_reported_with_an_oplog() {
    check(true);
}

#[test]
fn committed_writes_are_reported_without_an_oplog() {
    check(false);
}
