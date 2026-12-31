//! Volumes whose segments lie several to an object.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use secantus_volume::{
    branch, clean, create, delete, head, join, segment_at_time, Created, Error, FileStore,
    JoinedStore, ObjectStore, Options, Result, Volume,
};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn options(dir: &Path, head: Option<u64>) -> Options {
    Options {
        cache_dir: dir.to_path_buf(),
        cache_bytes: 16 << 20,
        head,
    }
}

fn names(files: &FileStore, volume: &str) -> Vec<String> {
    let prefix = format!("{volume}/seg/");
    let all = files.list(&prefix, None, 100_000).unwrap();
    all.iter().map(|k| k[prefix.len()..].to_string()).collect()
}

/// Join the segments after the last joined one, in runs of random length, as
/// two hosts do that both upload them: now and then one of them is there
/// alone as well, or a run twice.
fn rejoin(files: &FileStore, volume: &str, rng: &mut Rng) {
    let alone: Vec<u64> = names(files, volume)
        .iter()
        .filter(|n| n.len() == 16)
        .map(|n| u64::from_str_radix(n, 16).unwrap())
        .collect();
    let mut at = 0;
    while at < alone.len() {
        let mut run = 1 + rng.below(9) as usize;
        run = run.min(alone.len() - at);
        // Those there are still consecutive numbers?
        run = (1..run)
            .find(|i| alone[at + i] != alone[at] + *i as u64)
            .unwrap_or(run);
        let first = alone[at];
        let held: Vec<Arc<Vec<u8>>> = (first..first + run as u64)
            .map(|n| {
                let key = format!("{volume}/seg/{n:016x}");
                Arc::new(files.get(&key).unwrap().unwrap())
            })
            .collect();
        if run > 1 {
            let (key, bytes) = join(volume, first, &held);
            assert_eq!(files.create(&key, &bytes).unwrap(), Created::Yes);
            let twice = run > 2 && rng.below(2) == 0;
            if twice {
                let (key, bytes) = join(volume, first, &held[..run - 1]);
                files.create(&key, &bytes).unwrap();
            }
            // One is made only when all before it are there.
            let keep = twice && rng.below(2) == 0;
            for n in first..first + run as u64 - u64::from(keep) {
                files.delete(&format!("{volume}/seg/{n:016x}")).unwrap();
            }
        }
        at += run;
    }
}

fn read(v: &Volume) -> BTreeMap<String, Vec<u8>> {
    let whole = |name: &String| {
        let f = v.find(name).unwrap();
        let mut out = vec![0; v.size(f).unwrap() as usize];
        v.read_at(f, 0, &mut out).unwrap();
        out
    };
    v.list("").iter().map(|n| (n.clone(), whole(n))).collect()
}

/// Every moment is what it was, however its segments lie: read from the last
/// index and from none, branched at, found by its time, and after `clean`.
#[test]
fn joined_segments_are_the_segments() {
    for seed in 1..=30 {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed));
        let dir = tempfile::tempdir().unwrap();
        let files = FileStore::new(dir.path().join("s")).unwrap();
        let open = || -> Arc<dyn ObjectStore> {
            // A host that knows nothing yet of what lies where.
            let inner = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
            Arc::new(JoinedStore::new(inner, 0))
        };
        create(&*open(), "v").unwrap();
        let mut moments = vec![BTreeMap::new()];
        for life in 0..5 {
            let cache = dir.path().join(format!("c{life}"));
            let v = Volume::open(open(), "v", &options(&cache, None)).unwrap();
            assert_eq!(read(&v), *moments.last().unwrap(), "seed {seed}");
            for _ in 0..rng.below(30) {
                let name = format!("f{}", rng.below(3));
                let f = v.find(&name).map_or_else(|| v.create_file(&name), Ok);
                let (at, len) = (rng.below(60_000), rng.below(3000) as usize + 1);
                let byte = rng.below(255) as u8;
                v.write_at(f.unwrap(), at, &vec![byte; len]).unwrap();
                v.sync().unwrap();
                moments.push(read(&v));
                assert_eq!(v.durable(), moments.len() as u64 - 1);
            }
            if rng.below(2) == 0 {
                v.close().unwrap();
            }
            drop(v);
            rejoin(&files, "v", &mut rng);
            let last = moments.len() as u64 - 1;
            assert_eq!(head(&*open(), "v").unwrap(), last, "seed {seed}");
        }
        let last = moments.len() as u64 - 1;
        for n in 0..4 {
            let at = rng.below(last + 1);
            let store = open();
            let child = format!("b{n}");
            assert_eq!(branch(&*store, "v", Some(at), &child).unwrap(), at);
            let cache = dir.path().join(&child);
            let v = Volume::open(store, &child, &options(&cache, None));
            let v = v.unwrap_or_else(|e| panic!("seed {seed}: {e}\n{:?}", names(&files, "v")));
            assert_eq!(read(&v), moments[at as usize], "seed {seed} at {at}");
        }
        if last > 0 {
            let at = 1 + rng.below(last);
            let key = format!("v/seg/{at:016x}");
            let header = open().get_range(&key, 8, 8).unwrap();
            let time = u64::from_le_bytes(header.try_into().unwrap());
            let found = segment_at_time(&*open(), "v", time).unwrap();
            assert!(found >= at, "seed {seed}");
        }

        let before = names(&files, "v").len() as u64;
        let removed = clean(&*open(), "v", u64::MAX).unwrap().removed;
        assert!(names(&files, "v").len() as u64 <= before);
        for (n, child) in ["b0", "b1", "b2", "b3"].iter().enumerate() {
            let cache = dir.path().join(format!("again{n}"));
            Volume::open(open(), child, &options(&cache, None)).unwrap();
            delete(&*open(), child).unwrap();
        }
        let more = clean(&*open(), "v", u64::MAX).unwrap().removed;
        let v = Volume::open(open(), "v", &options(&dir.path().join("z"), None)).unwrap();
        assert_eq!(
            read(&v),
            *moments.last().unwrap(),
            "seed {seed}, after {removed} and {more} objects went"
        );
        drop(v);
        delete(&*open(), "v").unwrap();
        assert_eq!(files.list("v/seg", None, 10).unwrap(), Vec::<String>::new());
    }
}

/// An object goes with the last of its segments, and with no segment before.
#[test]
fn a_joined_object_goes_when_none_of_it_is_needed() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(FileStore::new(dir.path()).unwrap());
    let segments: Vec<_> = (1..=6u8).map(|n| Arc::new(vec![n; 10])).collect();
    let (one, bytes) = join("v", 1, &segments[..3]);
    files.create(&one, &bytes).unwrap();
    let (two, bytes) = join("v", 4, &segments[3..]);
    files.create(&two, &bytes).unwrap();
    let store = JoinedStore::new(files.clone(), 0);
    let key = |n: u64| format!("v/seg/{n:016x}");
    assert_eq!(store.list("v/seg/", None, 100).unwrap().len(), 6);
    assert_eq!(store.remove(&[key(1), key(2), key(4)]).unwrap(), 0);
    assert_eq!(store.get(&key(2)).unwrap().unwrap(), [2; 10]);
    assert_eq!(store.get_range(&key(5), 4, 100).unwrap(), [5; 6]);
    assert_eq!(store.get_range(&key(5), 10, 5).unwrap(), []);
    assert_eq!(store.remove(&[key(1), key(2), key(3)]).unwrap(), 1);
    assert_eq!(files.list("v/seg/", None, 100).unwrap(), [two]);
    assert_eq!(store.get(&key(2)).unwrap(), None);
    assert!(matches!(
        store.get_range(&key(3), 0, 1),
        Err(Error::NotFound(_))
    ));
    assert_eq!(
        store.list("v/seg/", Some(&key(4)), 1).unwrap(),
        [key(5)],
        "part of an object"
    );
}

/// A host without log keepers opens no volume one with them writes; and those
/// with them can tell, whoever made the last segment, whether it is out of
/// reach of every other.
#[test]
fn a_mark_stops_a_host_without_keepers() {
    let dir = tempfile::tempdir().unwrap();
    let open = |upto| -> Arc<JoinedStore> {
        let files = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
        Arc::new(JoinedStore::new(files, upto))
    };
    let key = |n: u64| format!("v/seg/{n:016x}");
    let store = open(6);
    create(&*store, "v").unwrap();
    let options = options(&dir.path().join("c"), None);
    let v = Volume::open(store.clone(), "v", &options).unwrap();
    let f = v.create_file("x").unwrap();
    v.sync().unwrap();
    let asked = |head| store.is_marked("v", 7, head).unwrap();
    assert_eq!(asked(Some(1)), Some(false));
    // The next is about to be made by one with keepers; the other is first.
    let mut theirs = store.get(&key(1)).unwrap().unwrap();
    theirs[24] ^= 1;
    store.mark_segment("v", 7, 2, &theirs).unwrap();
    v.write_at(f, 0, b"x").unwrap();
    v.sync().unwrap();
    assert_eq!(asked(Some(1)), Some(false));
    assert_eq!(asked(Some(2)), Some(false));
    // Then it makes the one after.
    store.mark_segment("v", 7, 3, &theirs).unwrap();
    assert_eq!(asked(Some(2)), Some(false));
    assert_eq!(store.create(&key(3), &theirs).unwrap(), Created::Yes);
    assert_eq!(asked(Some(3)), Some(true));
    assert_eq!(store.is_marked("v", 8, Some(3)).unwrap(), Some(false));
    store.mark_done("v", 7).unwrap();
    assert_eq!(asked(None), Some(true));
    assert_eq!(asked(Some(3)), None, "it may have been looked up too early");
    v.write_at(f, 0, b"y").unwrap();
    assert!(matches!(v.sync(), Err(Error::Fenced { .. })));
    drop(v);
    assert!(head(&*open(6), "v").is_err());
    assert!(Volume::open(open(6), "v", &options).is_err());
    assert_eq!(head(&*open(7), "v").unwrap(), 3);
    delete(&*open(7), "v").unwrap();
    assert!(std::fs::read_dir(dir.path().join("s"))
        .unwrap()
        .all(|e| e.unwrap().file_name() == ".tmp"));
}

/// Every request made, in order.
struct Requests {
    inner: FileStore,
    made: Mutex<Vec<String>>,
}
impl Requests {
    fn note(&self, what: &str, key: &str) {
        self.made.lock().unwrap().push(format!("{what} {key}"));
    }
}
impl ObjectStore for Requests {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        self.note("create", key);
        self.inner.create(key, data)
    }
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.note("put", key);
        self.inner.put(key, data)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.note("get", key);
        self.inner.get(key)
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.note("range", &format!("{key} {offset} {len}"));
        self.inner.get_range(key, offset, len)
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        self.note("list", &format!("{prefix} {after:?} {limit}"));
        self.inner.list(prefix, after, limit)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.note("delete", key);
        self.inner.delete(key)
    }
}

/// A volume with one segment to an object costs the requests it did.
#[test]
fn what_is_not_joined_costs_no_request_more() {
    let made = |joined: bool| {
        let dir = tempfile::tempdir().unwrap();
        let requests = Arc::new(Requests {
            inner: FileStore::new(dir.path().join("s")).unwrap(),
            made: Mutex::default(),
        });
        let store: Arc<dyn ObjectStore> = if joined {
            Arc::new(JoinedStore::new(requests.clone(), 0))
        } else {
            requests.clone()
        };
        create(&*store, "v").unwrap();
        for life in 0..3 {
            let cache = dir.path().join(format!("c{life}"));
            let v = Volume::open(store.clone(), "v", &options(&cache, None)).unwrap();
            let f = v.find("x").map_or_else(|| v.create_file("x"), Ok).unwrap();
            for i in 0..20 {
                v.write_at(f, i * 7000, &[i as u8; 7000]).unwrap();
                v.sync().unwrap();
            }
            if life != 1 {
                v.close().unwrap();
            }
            branch(&*store, "v", Some(5), &format!("b{life}")).unwrap();
        }
        delete(&*store, "b0").unwrap();
        clean(&*store, "v", u64::MAX).unwrap();
        let mut made = std::mem::take(&mut *requests.made.lock().unwrap());
        // Those of one batch go out side by side.
        made.sort();
        made
    };
    assert_eq!(made(true), made(false));
}
