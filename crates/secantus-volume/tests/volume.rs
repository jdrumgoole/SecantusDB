//! The volume against a plain in-memory model of the same files: every read,
//! after every kind of ending.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use secantus_volume::{
    branch, clean, create, delete, head, join, segment_at_time, serve, Created, DelayedStore,
    Error, FileStore, ObjectStore, Options, Result, SocketStore, Volume,
};

/// A small generator: the seed of a failing run is all it takes to repeat it.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

type Model = BTreeMap<String, Vec<u8>>;

fn options(dir: &Path, head: Option<u64>) -> Options {
    Options {
        cache_dir: dir.to_path_buf(),
        cache_bytes: 64 << 20,
        head,
    }
}

fn check(v: &Volume, model: &Model, rng: &mut Rng, seed: u64) {
    assert_eq!(
        v.list(""),
        model.keys().cloned().collect::<Vec<_>>(),
        "seed {seed}"
    );
    for (name, bytes) in model {
        let f = v.find(name).unwrap();
        assert_eq!(v.size(f).unwrap(), bytes.len() as u64, "seed {seed} {name}");
        let mut out = vec![1; bytes.len()];
        v.read_at(f, 0, &mut out).unwrap();
        assert!(out == *bytes, "seed {seed}: {name} differs");
        if !bytes.is_empty() {
            let from = rng.below(bytes.len() as u64) as usize;
            let len = rng.below((bytes.len() - from) as u64 + 1) as usize;
            let mut out = vec![1; len];
            v.read_at(f, from as u64, &mut out).unwrap();
            assert!(
                out == bytes[from..from + len],
                "seed {seed}: part of {name}"
            );
        }
    }
}

fn step(v: &Volume, model: &mut Model, rng: &mut Rng) {
    let name = format!("f{}", rng.below(5));
    match rng.below(20) {
        0 => {
            v.create_file(&name).unwrap();
            model.insert(name, Vec::new());
        }
        1 if model.contains_key(&name) => {
            v.remove(&name).unwrap();
            model.remove(&name);
        }
        2 if model.contains_key(&name) => {
            let to = format!("f{}", rng.below(5));
            v.rename(&name, &to).unwrap();
            let bytes = model.remove(&name).unwrap();
            model.insert(to, bytes);
        }
        3 if model.contains_key(&name) => {
            let size = rng.below(200_000);
            v.truncate(v.find(&name).unwrap(), size).unwrap();
            model.get_mut(&name).unwrap().resize(size as usize, 0);
        }
        _ => {
            let f = match v.find(&name) {
                Some(f) => f,
                None => {
                    model.insert(name.clone(), Vec::new());
                    v.create_file(&name).unwrap()
                }
            };
            let at = rng.below(150_000) as usize;
            let most = if rng.below(10) == 0 { 90_000 } else { 3_000 };
            let len = rng.below(most) as usize;
            let fill = rng.next() as u8;
            // What packs well, and what does not pack at all.
            let bytes: Vec<u8> = match fill % 3 {
                0 => (0..len).map(|_| rng.next() as u8).collect(),
                _ => (0..len).map(|i| fill.wrapping_add(i as u8)).collect(),
            };
            v.write_at(f, at as u64, &bytes).unwrap();
            let held = model.get_mut(&name).unwrap();
            if len > 0 {
                if held.len() < at + len {
                    held.resize(at + len, 0);
                }
                held[at..at + len].copy_from_slice(&bytes);
            }
        }
    }
}

/// Random work over several lives of a volume, each ending in a clean close, a
/// crash, or an abandon, on this host or a new one, and a branch now and then:
/// after each the volume holds exactly what it held at the last sync.
#[test]
fn holds_what_was_synced_whatever_ends_it() {
    let seeds = std::env::var("VOLUME_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(40);
    for seed in 1..=seeds {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed));
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
        create(&*store, "v0").unwrap();
        let mut volume = "v0".to_string();
        let mut cache = dir.path().join("c0");
        let mut known = None;
        let mut synced = Model::new();
        // Moments to come back to: (volume, segment, what it held).
        let mut past: Vec<(String, u64, Model)> = Vec::new();
        for life in 0..8 {
            let v = Volume::open(store.clone(), &volume, &options(&cache, known)).unwrap();
            check(&v, &synced, &mut rng, seed);
            let mut model = synced.clone();
            for _ in 0..rng.below(80) {
                step(&v, &mut model, &mut rng);
                if rng.below(8) == 0 {
                    v.sync().unwrap();
                    synced = model.clone();
                    if rng.below(4) == 0 {
                        past.push((volume.clone(), v.durable(), synced.clone()));
                    }
                }
            }
            check(&v, &model, &mut rng, seed);
            if rng.below(3) == 0 {
                v.rewrite().unwrap();
                check(&v, &model, &mut rng, seed);
            }
            known = match rng.below(3) {
                0 => {
                    synced = model;
                    Some(v.close().unwrap())
                }
                1 => Some(v.abandon().unwrap()),
                _ => None,
            };
            drop(v);
            if rng.below(3) == 0 {
                cache = dir.path().join(format!("c{}", life + 1));
            }
            if rng.below(3) == 0 {
                let child = format!("v{}", life + 1);
                let at = if past.is_empty() || rng.below(2) == 0 {
                    branch(&*store, &volume, None, &child).unwrap()
                } else {
                    let (of, at, held) = &past[rng.below(past.len() as u64) as usize];
                    synced = held.clone();
                    branch(&*store, of, Some(*at), &child).unwrap()
                };
                assert_eq!(head(&*store, &child).unwrap(), at);
                volume = child;
                known = None;
            }
        }
        for (n, (of, at, held)) in past.iter().enumerate() {
            let name = format!("p{n}");
            branch(&*store, of, Some(*at), &name).unwrap();
            let cache = dir.path().join(&name);
            let v = Volume::open(store.clone(), &name, &options(&cache, None)).unwrap();
            check(&v, held, &mut rng, seed);
        }
    }
}

#[test]
fn a_file_larger_than_one_leaf_and_one_segment_reads_back() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    create(&*store, "big").unwrap();
    let v = Volume::open(store.clone(), "big", &options(&dir.path().join("a"), None)).unwrap();
    let f = v.create_file("data").unwrap();
    let block: Vec<u8> = (0..(20 << 20)).map(|i: u32| (i / 4096 + i) as u8).collect();
    // Across the first leaf's end, at 64 MB.
    let at = (55 << 20) + 123;
    v.write_at(f, at, &block).unwrap();
    v.close().unwrap();
    drop(v);
    let v = Volume::open(store, "big", &options(&dir.path().join("b"), None)).unwrap();
    let f = v.find("data").unwrap();
    let mut out = vec![0; block.len()];
    v.read_at(f, at, &mut out).unwrap();
    assert!(out == block);
    let mut hole = vec![9; 4096];
    v.read_at(f, 1 << 20, &mut hole).unwrap();
    assert!(hole.iter().all(|b| *b == 0));
    v.truncate(f, 60 << 20).unwrap();
    v.truncate(f, 90 << 20).unwrap();
    v.read_at(f, 61 << 20, &mut hole).unwrap();
    assert!(hole.iter().all(|b| *b == 0));
    assert!(v.read_at(f, 90 << 20, &mut hole).is_err());
}

#[test]
fn the_second_writer_is_fenced_and_acknowledges_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    create(&*store, "v").unwrap();
    let open =
        |c: &str| Volume::open(store.clone(), "v", &options(&dir.path().join(c), None)).unwrap();
    let (a, b) = (open("a"), open("b"));
    let fa = a.create_file("x").unwrap();
    a.write_at(fa, 0, b"from a").unwrap();
    a.sync().unwrap();
    let fb = b.create_file("x").unwrap();
    b.write_at(fb, 0, b"from b").unwrap();
    assert!(matches!(b.sync(), Err(Error::Fenced { segment: 1 })));
    assert!(matches!(b.sync(), Err(Error::Fenced { .. })));
    assert!(b.write_at(fb, 0, b"again").is_err());
    assert!(matches!(b.lost(), Some(Error::Fenced { segment: 1 })));
    a.write_at(fa, 0, b"still").unwrap();
    a.sync().unwrap();
    a.close().unwrap();
    assert!(a.lost().is_none(), "closed on purpose");
    let c = open("c");
    let mut out = [0; 6];
    c.read_at(c.find("x").unwrap(), 0, &mut out).unwrap();
    assert_eq!(&out, b"stilla");
}

#[test]
fn a_moment_is_found_by_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    create(&*store, "v").unwrap();
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let before = now();
    std::thread::sleep(Duration::from_millis(5));
    let v = Volume::open(store.clone(), "v", &options(&dir.path().join("a"), None)).unwrap();
    let f = v.create_file("x").unwrap();
    let mut times = Vec::new();
    for i in 0..20u8 {
        v.write_at(f, 0, &[i]).unwrap();
        v.sync().unwrap();
        times.push((now(), v.durable()));
        std::thread::sleep(Duration::from_millis(3));
    }
    for (t, seg) in &times {
        assert_eq!(segment_at_time(&*store, "v", *t).unwrap(), *seg);
    }
    assert!(segment_at_time(&*store, "v", before).is_err());
    // Through a branch, back into the time before it was made.
    branch(&*store, "v", Some(times[9].1), "w").unwrap();
    assert_eq!(
        segment_at_time(&*store, "w", times[4].0).unwrap(),
        times[4].1
    );
    assert_eq!(segment_at_time(&*store, "w", now()).unwrap(), times[9].1);
}

/// A volume written over and over holds little more than what is current,
/// and every branch and every moment kept reads as it did.
#[test]
fn cleaning_removes_only_what_nothing_needs() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    create(&*store, "v").unwrap();
    let mut rng = Rng(7);
    let mut model = Model::new();
    let mut kept: Vec<(String, Model)> = Vec::new();
    let mut moments: Vec<(u64, Model)> = Vec::new();
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let count = |v: &str| {
        store
            .list(&format!("{v}/seg/"), None, 100_000)
            .unwrap()
            .len()
            + store
                .list(&format!("{v}/idx/"), None, 100_000)
                .unwrap()
                .len()
    };
    for life in 0..12 {
        let cache = dir.path().join(format!("c{}", life % 3));
        let v = Volume::open(store.clone(), "v", &options(&cache, None)).unwrap();
        check(&v, &model, &mut rng, 7);
        for _ in 0..150 {
            step(&v, &mut model, &mut rng);
            v.sync().unwrap();
            if rng.below(40) == 0 {
                moments.push((v.durable(), model.clone()));
            }
        }
        if rng.below(2) == 0 {
            v.rewrite().unwrap();
        }
        if life % 4 == 1 {
            let (at, held) = moments.last().unwrap().clone();
            let name = format!("b{life}");
            branch(&*store, "v", Some(at), &name).unwrap();
            kept.push((name, held));
        }
        // Now and then while it is open.
        if life % 3 == 2 {
            clean(&*store, "v", now()).unwrap();
            check(&v, &model, &mut rng, 7);
        }
        v.close().unwrap();
    }
    let before = count("v");
    let v = Volume::open(store.clone(), "v", &options(&dir.path().join("r"), None)).unwrap();
    let f = v.create_file("many").unwrap();
    for i in 0..50 {
        v.write_at(f, i * 10, &[i as u8; 10]).unwrap();
        v.sync().unwrap();
    }
    model.insert("many".into(), (0..500).map(|i| (i / 10) as u8).collect());
    assert!(v.rewrite().unwrap() > 0);
    let last = v.close().unwrap();
    std::thread::sleep(Duration::from_millis(3));
    let done = clean(&*store, "v", now()).unwrap();
    assert!(!done.more, "the volume was closed and nothing follows");
    let gone = done.removed;
    let after = count("v");
    // The segments between an index and a branch made after it stay.
    assert!(
        gone > 100 && after < before,
        "{before} objects, then {after}"
    );
    let again = clean(&*store, "v", now()).unwrap();
    assert_eq!((again.removed, again.more), (0, false));
    assert!(clean(&*store, "v", 0).unwrap().more, "all of it is newer");
    let mut opened = 0;
    for (n, (at, held)) in moments.iter().enumerate() {
        let name = format!("m{n}");
        match branch(&*store, "v", Some(*at), &name) {
            Ok(_) => kept.push((name, held.clone())),
            Err(Error::NotFound(_)) => assert!(*at < last),
            Err(e) => panic!("{e}"),
        }
    }
    kept.push(("v".into(), model));
    for (name, held) in &kept {
        let cache = dir.path().join(format!("k-{name}"));
        let v = Volume::open(store.clone(), name, &options(&cache, None)).unwrap();
        check(&v, held, &mut rng, 7);
        opened += 1;
    }
    assert!(opened > 3);
    assert!(delete(&*store, "v").is_err());
    for (name, _) in kept.iter().filter(|(n, _)| n != "v") {
        delete(&*store, name).unwrap();
    }
    delete(&*store, "v").unwrap();
    assert_eq!(count("v"), 0);
    assert!(head(&*store, "v").is_err());
}

/// A process given one volume through a socket opens it, ancestors and all,
/// and can reach nothing else.
#[test]
fn a_served_volume_is_all_its_process_can_reach() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    let write = |name: &str, bytes: &[u8]| {
        let cache = dir.path().join(format!("w-{name}"));
        let v = Volume::open(store.clone(), name, &options(&cache, None)).unwrap();
        let f = v.find("x").map_or_else(|| v.create_file("x"), Ok).unwrap();
        v.write_at(f, 0, bytes).unwrap();
        if name == "a" && v.find("kept").is_none() {
            let kept = v.create_file("kept").unwrap();
            v.write_at(kept, 0, &[7; 100_000]).unwrap();
        }
        v.close().unwrap()
    };
    create(&*store, "other").unwrap();
    write("other", b"theirs");
    create(&*store, "a").unwrap();
    let at = write("a", b"before");
    branch(&*store, "a", None, "b").unwrap();
    let later = write("a", b"hidden");
    branch(&*store, "b", None, "c").unwrap();

    let path = dir.path().join("sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let serving = serve(listener, store.clone(), "c");
    let through = Arc::new(SocketStore::new(&path));
    // An ancestor is one whatever was read before it, and up to the same segment.
    assert!(through.get(&format!("a/seg/{later:016x}")).is_err());
    assert!(through.get("a/meta").unwrap().is_some());
    let v = Volume::open(through.clone(), "c", &options(&dir.path().join("c"), None)).unwrap();
    let mut out = [0; 6];
    let f = v.find("x").unwrap();
    v.read_at(f, 0, &mut out).unwrap();
    assert_eq!(&out, b"before");
    v.write_at(f, 0, b"mine!!").unwrap();
    let last = v.close().unwrap();
    assert_eq!(head(&*store, "c").unwrap(), last);

    assert!(through.get(&format!("a/seg/{at:016x}")).unwrap().is_some());
    for key in [
        "other/meta".to_string(),
        "other/seg/0000000000000001".to_string(),
        format!("a/seg/{later:016x}"),
        format!("a/idx/{:016x}", u64::MAX - later),
        "c/../other/meta".to_string(),
        "c/seg/../../other/meta".to_string(),
        "/etc/passwd".to_string(),
    ] {
        assert!(through.get(&key).is_err(), "read {key}");
        assert!(through.get_range(&key, 0, 10).is_err(), "read {key}");
        assert!(through.put(&key, b"!").is_err(), "wrote {key}");
        assert!(through.create(&key, b"!").is_err(), "wrote {key}");
    }
    assert!(through.list("other/seg/", None, 10).is_err());
    assert!(through.list("", None, 10).is_err());
    // Its own volume's too, but for a segment and an index: what is joined of
    // several segments, and the marks, are the host's.
    let hosts = [
        join("c", 1, &[Arc::new(b"!".to_vec()), Arc::default()]).0,
        format!("c/seg/z{:016x}d", 1),
        format!("c/seg/z{:016x}-{:016x}-{:032x}", 1, last, 7),
    ];
    let more = ["c/seg/z", "c/idx/1", "c/seg/00000000000000FF"].map(String::from);
    let theirs = ["a/seg/ffffffffffffffff", "c/meta", "b/seg/00000000000000ff"];
    for key in hosts.iter().chain(&more).map(String::as_str).chain(theirs) {
        assert!(through.put(key, b"!").is_err(), "wrote {key}");
        assert!(through.create(key, b"!").is_err(), "wrote {key}");
    }
    drop(serving);

    // Again on a host that has none of it. The volume now has an index of its
    // own, so nothing asks for a `meta` before it asks for what is `a`'s.
    let path = dir.path().join("again");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let _serving = serve(listener, store.clone(), "c");
    let through = Arc::new(SocketStore::new(&path));
    let v = Volume::open(through, "c", &options(&dir.path().join("d"), None)).unwrap();
    for (name, bytes) in [("x", b"mine!!".to_vec()), ("kept", vec![7; 100_000])] {
        let mut out = vec![0; bytes.len()];
        v.read_at(v.find(name).unwrap(), 0, &mut out).unwrap();
        assert!(out == bytes, "{name}");
    }
}

/// What a killed process asked for last is still on its way to the store.
#[test]
fn finishing_waits_for_what_was_asked_of_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let files: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("store")).unwrap());
    let slow = Arc::new(DelayedStore {
        inner: files.clone(),
        write: Duration::from_millis(400),
        read: Duration::ZERO,
    });
    let path = dir.path().join("sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let serving = serve(listener, slow, "v");
    let asking = SocketStore::new(&path);
    let key = "v/seg/0000000000000001";
    std::thread::spawn(move || asking.create(key, b"bytes"));
    std::thread::sleep(Duration::from_millis(100));
    assert!(files.get(key).unwrap().is_none());
    serving.finish();
    assert_eq!(files.get(key).unwrap().as_deref(), Some(&b"bytes"[..]));
}

/// A store that loses answers: the put happens, the caller hears of a failure.
struct Forgetful {
    inner: FileStore,
    every: usize,
    calls: AtomicUsize,
    down: AtomicBool,
}
impl ObjectStore for Forgetful {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Error::Store("down".into()));
        }
        let made = self.inner.create(key, data)?;
        if self
            .calls
            .fetch_add(1, Ordering::SeqCst)
            .is_multiple_of(self.every)
        {
            return Err(Error::Store("the connection was reset".into()));
        }
        Ok(made)
    }
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.inner.put(key, data)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.inner.get_range(key, offset, len)
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        self.inner.list(prefix, after, limit)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key)
    }
}

/// A store that is slow to say that an index was written.
struct SlowIndex(FileStore);
impl SlowIndex {
    fn after<T>(key: &str, done: Result<T>) -> Result<T> {
        if key.contains("/idx/") {
            std::thread::sleep(Duration::from_millis(200));
        }
        done
    }
}
impl ObjectStore for SlowIndex {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        Self::after(key, self.0.create(key, data))
    }
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        Self::after(key, self.0.put(key, data))
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.0.get(key)
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.0.get_range(key, offset, len)
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        self.0.list(prefix, after, limit)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.0.delete(key)
    }
}

/// The index taken every 512 segments is saved after the sync that made it
/// due has returned, so a close can come while it is on its way. Saved a
/// second time, it named leaves only the first had.
#[test]
fn a_close_waits_for_an_index_on_its_way() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SlowIndex(FileStore::new(dir.path().join("s")).unwrap()));
    create(&*store, "v").unwrap();
    let v = Volume::open(store.clone(), "v", &options(&dir.path().join("a"), None)).unwrap();
    let f = v.create_file("x").unwrap();
    let mut model = vec![0; 511 * 100 + 1];
    for i in 0..512usize {
        model[i * 100] = i as u8;
        v.write_at(f, i as u64 * 100, &[i as u8; 1]).unwrap();
        v.sync().unwrap();
    }
    assert_eq!(v.durable(), 512, "a segment for each sync");
    v.close().unwrap();
    let again = Volume::open(store.clone(), "v", &options(&dir.path().join("b"), None)).unwrap();
    let mut out = vec![1; model.len()];
    again
        .read_at(again.find("x").unwrap(), 0, &mut out)
        .unwrap();
    assert!(out == model);
}

/// A branch keeps all of the index it starts from, also when the newest one
/// needs that index for a part of what it says.
#[test]
fn a_branch_keeps_its_index_whole() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    let cache = |name: &str| options(&dir.path().join(name), None);
    create(&*store, "v").unwrap();
    let write = |name: &str, byte: u8| {
        let v = Volume::open(store.clone(), "v", &cache("v")).unwrap();
        let found = v.find(name);
        let f = found.map_or_else(|| v.create_file(name), Ok).unwrap();
        v.write_at(f, 0, &[byte; 100]).unwrap();
        v.close().unwrap();
    };
    write("x", 1);
    write("y", 1);
    branch(&*store, "v", None, "b").unwrap();
    // Its index has `x`, and leaves `y` to the one the branch starts from,
    // which leaves `x` to the first.
    write("x", 2);
    clean(&*store, "v", u64::MAX).unwrap();
    for (volume, x) in [("v", 2), ("b", 1)] {
        let v = Volume::open(store.clone(), volume, &cache("other")).unwrap();
        for (name, byte) in [("x", x), ("y", 1)] {
            let mut out = [0; 100];
            v.read_at(v.find(name).unwrap(), 0, &mut out).unwrap();
            assert_eq!(out, [byte; 100], "{name} of {volume}");
        }
    }
}

/// A store that takes no index until it is told to.
struct HeldIndex {
    inner: FileStore,
    held: AtomicBool,
}
impl ObjectStore for HeldIndex {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        while key.contains("/idx/") && self.held.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.inner.create(key, data)
    }
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.inner.put(key, data)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.inner.get_range(key, offset, len)
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        self.inner.list(prefix, after, limit)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key)
    }
}

/// Commits go on while an index is on its way, past the next one due too,
/// and the volume is whole with either.
#[test]
fn no_sync_waits_for_an_index() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(HeldIndex {
        inner: FileStore::new(dir.path().join("s")).unwrap(),
        held: AtomicBool::new(true),
    });
    create(&*store, "v").unwrap();
    let v = Volume::open(store.clone(), "v", &options(&dir.path().join("a"), None)).unwrap();
    let f = v.create_file("x").unwrap();
    for i in 0..1100u64 {
        v.write_at(f, i, &[i as u8]).unwrap();
        v.sync().unwrap();
    }
    assert_eq!(v.durable(), 1100);
    store.held.store(false, Ordering::SeqCst);
    v.close().unwrap();
    assert_eq!(store.list("v/idx/", None, 10).unwrap().len(), 2);
    let again = Volume::open(store.clone(), "v", &options(&dir.path().join("b"), None)).unwrap();
    let mut out = vec![0; 1100];
    again.read_at(f, 0, &mut out).unwrap();
    assert!(out.iter().enumerate().all(|(i, b)| *b == i as u8));
}

/// An index already there is never replaced: whoever read its root is about
/// to read its leaves.
#[test]
fn an_index_is_written_once() {
    let dir = tempfile::tempdir().unwrap();
    let files = FileStore::new(dir.path().join("s")).unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    let index = |seq: u64| format!("v/idx/{:016x}", u64::MAX - seq);
    let cache = |name: &str| options(&dir.path().join(name), None);
    let write = |v: &Volume, name: &str, byte: u8| {
        let f = v
            .find(name)
            .map_or_else(|| v.create_file(name), Ok)
            .unwrap();
        v.write_at(f, 0, &[byte; 5000]).unwrap();
        v.sync().unwrap();
    };
    create(&*store, "v").unwrap();
    let v = Volume::open(store.clone(), "v", &cache("a")).unwrap();
    write(&v, "x", 1);
    assert_eq!(v.close().unwrap(), 1);
    let v = Volume::open(store.clone(), "v", &cache("b")).unwrap();
    write(&v, "y", 2);
    drop(v);

    // Read from the first segment on, the index at 2 has every leaf in it;
    // read from the index at 1, only the new one.
    let first = files.get(&index(1)).unwrap().unwrap();
    files.delete(&index(1)).unwrap();
    let v = Volume::open(store.clone(), "v", &cache("c")).unwrap();
    assert_eq!(v.close().unwrap(), 2);
    let whole = files.get(&index(2)).unwrap().unwrap();
    files.delete(&index(2)).unwrap();
    files.put(&index(1), &first).unwrap();

    let v = Volume::open(store.clone(), "v", &cache("d")).unwrap();
    files.put(&index(2), &whole).unwrap();
    assert_eq!(v.close().unwrap(), 2);
    assert!(files.get(&index(2)).unwrap().unwrap() == whole);
    // On the same host, from what the close left, and on another.
    for (name, head) in [("d", Some(2)), ("e", None)] {
        let v = Volume::open(store.clone(), "v", &options(&dir.path().join(name), head)).unwrap();
        for (file, byte) in [("x", 1), ("y", 2)] {
            let mut out = [0; 5000];
            v.read_at(v.find(file).unwrap(), 0, &mut out).unwrap();
            assert_eq!(out, [byte; 5000], "{name} {file}");
        }
    }
}

/// A store whose listing passes a name just before it is made.
struct Overlooks {
    inner: FileStore,
    name: String,
}
impl ObjectStore for Overlooks {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        self.inner.create(key, data)
    }
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.inner.put(key, data)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.inner.get_range(key, offset, len)
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        let mut found = self.inner.list(prefix, after, limit)?;
        found.retain(|k| *k != self.name);
        Ok(found)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key)
    }
}

/// A branch lists its parent's segments while the parent writes them, and a
/// listing made then can name a segment and not the one before it. One that
/// is really gone is still damage.
#[test]
fn a_segment_a_listing_overlooked_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let store = Overlooks {
        inner: FileStore::new(dir.path().join("s")).unwrap(),
        name: format!("v/seg/{:016x}", 3),
    };
    let store: Arc<dyn ObjectStore> = Arc::new(store);
    create(&*store, "v").unwrap();
    let v = Volume::open(store.clone(), "v", &options(&dir.path().join("a"), None)).unwrap();
    let f = v.create_file("x").unwrap();
    for i in 1..=5u8 {
        v.write_at(f, u64::from(i), &[i]).unwrap();
        v.sync().unwrap();
    }
    assert_eq!(v.durable(), 5, "a segment for each sync");
    assert_eq!(branch(&*store, "v", None, "b").unwrap(), 5);
    let b = Volume::open(store.clone(), "b", &options(&dir.path().join("b"), None)).unwrap();
    let mut out = [9; 6];
    b.read_at(b.find("x").unwrap(), 0, &mut out).unwrap();
    assert_eq!(out, [0, 1, 2, 3, 4, 5]);

    store.delete(&format!("v/seg/{:016x}", 3)).unwrap();
    assert!(matches!(
        branch(&*store, "v", None, "c"),
        Err(Error::Corrupt(_))
    ));
}

/// The host's cache holds copies. One it has no room for costs a read of the
/// store later, not the volume.
#[test]
#[cfg(target_os = "linux")]
fn a_cache_with_no_room_is_done_without() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    create(&*store, "v").unwrap();
    let cache = dir.path().join("a");
    std::fs::create_dir(&cache).unwrap();
    // Every write to it fails as on a full disk.
    std::os::unix::fs::symlink("/dev/full", cache.join("cache.dat")).unwrap();
    let v = Volume::open(store.clone(), "v", &options(&cache, None)).unwrap();
    let f = v.create_file("x").unwrap();
    let bytes: Vec<u8> = (0..300_000u32).map(|i| (i / 7) as u8).collect();
    v.write_at(f, 0, &bytes).unwrap();
    v.sync().unwrap();
    let mut out = vec![0; bytes.len()];
    v.read_at(f, 0, &mut out).unwrap();
    assert!(out == bytes, "read back from the store");
    assert!(v.lost().is_none());
    assert_eq!(v.close().unwrap(), v.durable());
    let v = Volume::open(store, "v", &options(&dir.path().join("b"), None)).unwrap();
    out.fill(0);
    v.read_at(v.find("x").unwrap(), 0, &mut out).unwrap();
    assert!(out == bytes);
}

#[test]
fn a_put_whose_answer_was_lost_is_not_another_writer() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Forgetful {
        inner: FileStore::new(dir.path().join("s")).unwrap(),
        every: 2,
        calls: AtomicUsize::new(1),
        down: AtomicBool::new(false),
    });
    create(&*store, "v").unwrap();
    let v = Volume::open(store, "v", &options(&dir.path().join("a"), None)).unwrap();
    let f = v.create_file("x").unwrap();
    for i in 0..10u8 {
        v.write_at(f, i as u64, &[i]).unwrap();
        v.sync().unwrap();
    }
}

/// Many threads committing at once share segments, and each returns only
/// once its own write is durable.
#[test]
fn concurrent_syncs_share_segments() {
    let dir = tempfile::tempdir().unwrap();
    let inner = FileStore::new(dir.path().join("s")).unwrap();
    create(&inner, "v").unwrap();
    let store = Arc::new(DelayedStore {
        inner,
        write: Duration::from_millis(20),
        read: Duration::ZERO,
    });
    let v = Volume::open(store.clone(), "v", &options(&dir.path().join("a"), None)).unwrap();
    let f = v.create_file("x").unwrap();
    let started = Instant::now();
    std::thread::scope(|s| {
        for t in 0..16u64 {
            let v = &v;
            s.spawn(move || {
                for i in 0..10u64 {
                    v.write_at(f, (t * 10 + i) * 8, &(t * 10 + i).to_le_bytes())
                        .unwrap();
                    v.sync().unwrap();
                }
            });
        }
    });
    let segments = v.stats().segments_written;
    assert!(segments <= 40, "{segments} segments for 160 commits");
    assert!(started.elapsed() < Duration::from_secs(3));
    drop(v);
    let v = Volume::open(store, "v", &options(&dir.path().join("b"), None)).unwrap();
    let mut out = vec![0; 160 * 8];
    v.read_at(v.find("x").unwrap(), 0, &mut out).unwrap();
    for (n, b) in out.chunks(8).enumerate() {
        assert_eq!(u64::from_le_bytes(b.try_into().unwrap()), n as u64);
    }
}

/// An open after a long life without a close starts from an index saved on the
/// way, and the host that closed the volume opens it without the store.
#[test]
fn an_open_reads_little() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    create(&*store, "v").unwrap();
    let here = dir.path().join("a");
    let v = Volume::open(store.clone(), "v", &options(&here, None)).unwrap();
    let f = v.create_file("x").unwrap();
    for i in 0..1200u64 {
        v.write_at(f, i * 100, &[i as u8; 100]).unwrap();
        v.sync().unwrap();
    }
    drop(v);
    let v = Volume::open(store.clone(), "v", &options(&here, None)).unwrap();
    let reads = v.stats().store_reads;
    assert!(reads < 520, "{reads} reads after 1200 segments");
    let mut out = [0; 1];
    v.read_at(f, 1199 * 100, &mut out).unwrap();
    assert_eq!(out[0], 1199u64 as u8);
    let last = v.close().unwrap();
    drop(v);
    let v = Volume::open(store, "v", &options(&here, Some(last))).unwrap();
    v.read_at(f, 1199 * 100, &mut out).unwrap();
    assert_eq!(v.stats().store_reads, 0);
    assert_eq!(v.abandon().unwrap(), last);
}

/// The store is given little of what repeats and no more than its length of
/// what does not, any part of either is read back alone, and one read brings
/// what lies after it.
#[test]
fn what_repeats_takes_little_room() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    let mut rng = Rng(77);
    let rows: Vec<u8> = (0..200_000u64)
        .flat_map(|i| format!("{{\"_id\": {i}, \"city\": \"Dublin\"}}").into_bytes())
        .collect();
    let noise: Vec<u8> = (0..4 << 20).map(|_| rng.next() as u8).collect();
    for (name, bytes, most) in [
        ("rows", &rows, rows.len() / 4),
        ("noise", &noise, noise.len() * 101 / 100),
    ] {
        create(&*store, name).unwrap();
        let v = Volume::open(store.clone(), name, &options(&dir.path().join("a"), None)).unwrap();
        let f = v.create_file("x").unwrap();
        for (n, page) in bytes.chunks(4096).enumerate() {
            v.write_at(f, n as u64 * 4096, page).unwrap();
        }
        // Read back while it is on its way as well as after.
        let part = |v: &Volume, at: usize| {
            let len = 5000.min(bytes.len() - at);
            let mut out = vec![0; len];
            v.read_at(f, at as u64, &mut out).unwrap();
            assert!(out == bytes[at..at + len], "{name} at {at}");
        };
        for _ in 0..50 {
            part(&v, rng.below(bytes.len() as u64) as usize);
        }
        v.sync().unwrap();
        let sent = v.stats().bytes_written as usize;
        assert!(sent < most, "{name}: {sent} of {}", bytes.len());
        v.close().unwrap();
        drop(v);
        let v = Volume::open(store.clone(), name, &options(&dir.path().join("b"), None)).unwrap();
        for _ in 0..50 {
            part(&v, rng.below(bytes.len() as u64) as usize);
        }
        let before = v.stats().store_reads;
        for at in (0..bytes.len()).step_by(4096) {
            part(&v, at);
        }
        let reads = (v.stats().store_reads - before) as usize;
        assert!(reads <= most / (128 << 10) + 2, "{name}: {reads} reads");
    }
}

/// Bytes the store changed are never handed on as the ones written.
#[test]
fn a_damaged_frame_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> = Arc::new(FileStore::new(dir.path().join("s")).unwrap());
    create(&*store, "v").unwrap();
    let v = Volume::open(store.clone(), "v", &options(&dir.path().join("a"), None)).unwrap();
    let f = v.create_file("x").unwrap();
    let bytes: Vec<u8> = (0..100_000u32)
        .flat_map(|i| (i / 7).to_le_bytes())
        .collect();
    v.write_at(f, 0, &bytes).unwrap();
    v.close().unwrap();
    drop(v);
    let key = store.list("v/seg/", None, 10).unwrap().remove(0);
    let whole = store.get(&key).unwrap().unwrap();
    let mut rng = Rng(5);
    for n in 0..300 {
        let mut bad = whole.clone();
        let at = 40 + rng.below(whole.len() as u64 - 40) as usize;
        bad[at] ^= 1 << rng.below(8);
        store.put(&key, &bad).unwrap();
        let here = dir.path().join(format!("b{n}"));
        let v = Volume::open(store.clone(), "v", &options(&here, None)).unwrap();
        let mut out = vec![0; bytes.len()];
        if v.read_at(f, 0, &mut out).is_ok() {
            assert!(out == bytes, "a changed byte at {at} was handed on");
        }
        v.abandon().unwrap();
        drop(v);
        std::fs::remove_dir_all(&here).unwrap();
    }
}

/// Deleting leaves no empty directory behind, and takes none from under a
/// write to the same place.
#[test]
fn a_file_store_removes_the_directories_it_empties() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("s");
    let store = FileStore::new(&root).unwrap();
    std::thread::scope(|s| {
        for t in 0..4 {
            let store = &store;
            s.spawn(move || {
                for n in 0..200 {
                    let key = format!("v/seg/{t}-{n}");
                    if n % 2 == 0 {
                        store.put(&key, b"x").unwrap();
                    } else {
                        assert_eq!(store.create(&key, b"x").unwrap(), Created::Yes);
                    }
                    assert_eq!(store.get(&key).unwrap().as_deref(), Some(&b"x"[..]));
                    store.delete(&key).unwrap();
                }
            });
        }
    });
    let left: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, [".tmp"]);
    assert_eq!(std::fs::read_dir(root.join(".tmp")).unwrap().count(), 0);
}
