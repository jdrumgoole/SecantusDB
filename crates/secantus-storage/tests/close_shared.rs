//! A store shared by a server's threads closes only when the last lets go
//! (#3813): closing WiredTiger under a thread that still uses it frees what
//! it is using. Against real WiredTiger.

use bson::doc;
use secantus_storage::Storage;
use std::sync::{mpsc, Arc};

#[test]
fn a_store_a_thread_still_uses_is_not_closed() {
    let home = std::env::temp_dir().join(format!("secantus-close-shared-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let path = home.to_str().unwrap();
    let write = |st: &Storage, id: i32| {
        st.insert_one("db", "c", &bson::to_vec(&doc! {"_id": id}).unwrap())
            .unwrap();
    };

    let storage = Arc::new(Storage::open(path).unwrap());
    let (go, wait) = mpsc::channel::<()>();
    let job = {
        let storage = storage.clone();
        std::thread::spawn(move || {
            wait.recv().unwrap();
            write(&storage, 1);
            Storage::close_shared(storage)
        })
    };
    let refused = Storage::close_shared(storage).unwrap_err();
    assert!(
        format!("{refused:?}").contains("1 thread(s) outlived the shutdown"),
        "{refused:?}"
    );
    // The thread's write is not under a closed store, and it closes it.
    go.send(()).unwrap();
    job.join().unwrap().unwrap();

    let st = Storage::open(path).unwrap();
    assert_eq!(st.find_matching("db", "c", &doc! {}).unwrap().len(), 1);
    drop(st);
    let _ = std::fs::remove_dir_all(&home);
}
