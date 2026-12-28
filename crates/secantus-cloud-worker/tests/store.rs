//! The storage engine on a volume: what it acknowledged survives the process,
//! on this host or another, and a branch is the store as it was.

use std::path::Path;
use std::sync::Arc;

use bson::{doc, Document};
use secantus_cloud_worker::VolumeFiles;
use secantus_storage::{wt_config, Files, Storage, StorageOptions};
use secantus_volume::{branch, create, FileStore, ObjectStore, Options, Volume};

fn open(store: &Arc<dyn ObjectStore>, name: &str, dir: &Path) -> (Storage, Arc<Volume>) {
    let options = Options {
        cache_dir: dir.join("cache"),
        cache_bytes: 1 << 30,
        head: None,
    };
    let volume = Arc::new(Volume::open(store.clone(), name, &options).unwrap());
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let storage = Storage::open_with_options(
        home.to_str().unwrap(),
        &StorageOptions {
            wt_config: Some(wt_config("32M", 100, true, "128MB")),
            files: Some(Files(Arc::new(VolumeFiles::new(volume.clone())))),
            ..StorageOptions::default()
        },
    )
    .unwrap();
    (storage, volume)
}

fn insert(storage: &Storage, from: i32, n: i32) {
    for i in from..from + n {
        let doc = bson::to_vec(&doc! {"_id": i, "text": "x".repeat(500)}).unwrap();
        storage.insert_one("shop", "orders", &doc).unwrap();
    }
}

fn ids(storage: &Storage) -> Vec<i32> {
    let found = storage
        .find_matching("shop", "orders", &Document::new())
        .unwrap();
    let mut out: Vec<i32> = found
        .iter()
        .map(|raw| {
            bson::from_slice::<Document>(raw)
                .unwrap()
                .get_i32("_id")
                .unwrap()
        })
        .collect();
    out.sort_unstable();
    // The size kept is the size there is, however the store came to be here.
    let kept = storage.collection_sizes("shop", "orders").unwrap();
    assert_eq!(kept.records, out.len() as i64);
    out
}

#[test]
fn a_store_on_a_volume_survives_everything_but_what_was_not_acknowledged() {
    let root = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(root.path().join("s")).unwrap());
    create(&*store, "db").unwrap();
    let here = root.path().join("here");

    let (storage, volume) = open(&store, "db", &here);
    insert(&storage, 0, 200);
    let moment = volume.durable();
    insert(&storage, 200, 100);
    // The machine is lost: nothing is closed, and only the object store is
    // left. What the engine still held is not written by anyone.
    std::mem::forget(storage);
    volume.abandon().unwrap();

    let (storage, volume) = open(&store, "db", &root.path().join("elsewhere"));
    assert_eq!(ids(&storage), (0..300).collect::<Vec<_>>());
    insert(&storage, 300, 50);
    drop(storage);
    volume.close().unwrap();

    // The home was empty each time: nothing of a store is only in it.
    let (storage, volume) = open(&store, "db", &root.path().join("third"));
    assert_eq!(ids(&storage), (0..350).collect::<Vec<_>>());

    branch(&*store, "db", Some(moment), "earlier").unwrap();
    let (old, _) = open(&store, "earlier", &root.path().join("branch"));
    assert_eq!(ids(&old), (0..200).collect::<Vec<_>>());
    insert(&old, 1000, 5);
    assert_eq!(ids(&storage).len(), 350);
    assert_eq!(ids(&old).len(), 205);
    drop(old);
    drop(storage);
    volume.close().unwrap();
}
