//! What a transaction reads of the index catalog once it has changed it:
//! each list and the index names are kept with the transaction while
//! nothing has changed them, as PostgreSQL keeps in its relation cache a
//! relation its own transaction made. Read again on every lookup, a block
//! that makes many tables paid for all of them in each further statement.
//! Kept too long, they would answer without the block's latest change, or
//! without another session's.
//!
//! One test in its own binary: the change numbering is process-wide, so
//! another test's DDL in the same process would drop the lists this one
//! watches.

use bson::{doc, Document};
use secantus_storage::Storage;
use std::sync::Arc;

fn names(list: &[Document]) -> Vec<&str> {
    list.iter().map(|d| d.get_str("name").unwrap()).collect()
}

fn sorted<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = names.map(str::to_string).collect();
    out.sort();
    out
}

#[test]
fn a_transaction_keeps_what_it_read_of_its_own_index_catalog_until_it_changes() {
    let home =
        std::env::temp_dir().join(format!("secantus-own-index-catalog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let st = Storage::open(home.to_str().unwrap()).unwrap();
    st.create_collection("app", "old").unwrap();
    st.create_index("app", "old", "old_a", &doc! {"a": 1}, &doc! {})
        .unwrap();

    let mut txn = st.begin_user_transaction().unwrap();
    let list = st
        .with_user_transaction(&mut txn, || {
            st.create_collection("app", "new").unwrap();
            st.create_index("app", "new", "new_a", &doc! {"a": 1}, &doc! {})
                .unwrap();
            let list = st.list_indexes_shared("app", "new").unwrap();
            assert_eq!(names(&list), ["_id_", "new_a"]);
            assert!(
                Arc::ptr_eq(&list, &st.list_indexes_shared("app", "new").unwrap()),
                "the transaction's own list was read again though nothing changed"
            );
            let seen = st.index_names_now("app").unwrap();
            assert_eq!(seen.owners("new_a"), ["new"]);
            assert_eq!(seen.owners("old_a"), ["old"]);
            assert_eq!(sorted(seen.collections()), ["new", "old"]);
            assert_eq!(
                sorted(st.own_index_changes("app").unwrap().iter().map(|c| &**c)),
                ["new"]
            );
            assert_eq!(st.own_index_changes("other"), Some(Vec::new()));
            list
        })
        .unwrap();
    // No other session sees them.
    assert!(st.index_owners("app", "new_a").unwrap().is_empty());
    assert!(st.list_indexes_shared("app", "new").unwrap().is_empty());

    // The next statements of the block: each change is seen by the next read.
    st.with_user_transaction(&mut txn, || {
        assert!(Arc::ptr_eq(
            &list,
            &st.list_indexes_shared("app", "new").unwrap()
        ));
        st.create_index("app", "new", "new_b", &doc! {"b": 1}, &doc! {})
            .unwrap();
        assert_eq!(
            names(&st.list_indexes_shared("app", "new").unwrap()),
            ["_id_", "new_a", "new_b"]
        );
        assert_eq!(st.index_owners("app", "new_b").unwrap(), ["new"]);
        st.drop_index("app", "new", "new_a").unwrap();
        assert_eq!(
            names(&st.list_indexes_shared("app", "new").unwrap()),
            ["_id_", "new_b"]
        );
        assert!(st.index_owners("app", "new_a").unwrap().is_empty());
        st.drop_index("app", "old", "old_a").unwrap();
        assert!(st.index_owners("app", "old_a").unwrap().is_empty());
        assert_eq!(
            sorted(st.own_index_changes("app").unwrap().iter().map(|c| &**c)),
            ["new", "old"]
        );
    })
    .unwrap();
    assert_eq!(st.index_owners("app", "old_a").unwrap(), ["old"]);

    // Rolled back, none of it is anyone's, the next transaction's included.
    st.rollback_user_transaction(&mut txn).unwrap();
    assert!(st.index_owners("app", "new_b").unwrap().is_empty());
    assert_eq!(
        names(&st.list_indexes_shared("app", "old").unwrap()),
        ["_id_", "old_a"]
    );
    let mut txn = st.begin_user_transaction().unwrap();
    st.with_user_transaction(&mut txn, || {
        st.create_collection("app", "new").unwrap();
        assert_eq!(
            names(&st.list_indexes_shared("app", "new").unwrap()),
            ["_id_"]
        );
        assert!(st.index_owners("app", "new_b").unwrap().is_empty());
        st.create_index("app", "new", "new_c", &doc! {"c": 1}, &doc! {})
            .unwrap();
    })
    .unwrap();
    // Another session's change, and then the block reads its own again.
    st.create_index("app", "old", "old_b", &doc! {"b": 1}, &doc! {})
        .unwrap();
    st.with_user_transaction(&mut txn, || {
        assert_eq!(
            names(&st.list_indexes_shared("app", "new").unwrap()),
            ["_id_", "new_c"]
        );
        assert_eq!(st.index_owners("app", "new_c").unwrap(), ["new"]);
        assert_eq!(st.index_owners("app", "old_a").unwrap(), ["old"]);
    })
    .unwrap();
    st.commit_user_transaction(&mut txn).unwrap();
    assert_eq!(st.index_owners("app", "new_c").unwrap(), ["new"]);
    assert_eq!(st.index_owners("app", "old_b").unwrap(), ["old"]);
    assert_eq!(
        names(&st.list_indexes_shared("app", "old").unwrap()),
        ["_id_", "old_a", "old_b"]
    );

    // mongod's transactions hold their creates until they commit: nothing
    // is kept for one, and the lists are still right.
    let mut txn = st.begin_user_transaction().unwrap();
    txn.set_defer_collection_creates(true);
    st.with_user_transaction(&mut txn, || {
        st.create_collection("app", "held").unwrap();
        let first = st.list_indexes_shared("app", "held").unwrap();
        st.create_index("app", "held", "held_a", &doc! {"a": 1}, &doc! {})
            .unwrap();
        let second = st.list_indexes_shared("app", "held").unwrap();
        assert_eq!(names(&first), ["_id_"]);
        assert_eq!(names(&second), ["_id_", "held_a"]);
    })
    .unwrap();
    st.commit_user_transaction(&mut txn).unwrap();
    assert_eq!(
        names(&st.list_indexes_shared("app", "held").unwrap()),
        ["_id_", "held_a"]
    );
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}
