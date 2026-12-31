//! Volumes over log keepers: real volumes, real keepers on real sockets, a
//! store of files that can be told to take nothing.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use secantus_volume::{
    branch, clean, create, delete, Created, Error, FileStore, JoinedStore, ObjectStore, Options,
    Result, Volume,
};
use tokio::runtime::Runtime;

use secantus_cloud::keepers::disk::Disk;
use secantus_cloud::keepers::link::{Address, Token};
use secantus_cloud::keepers::server::{Config, Keeper};
use secantus_cloud::keepers::store::{start, without_keepers, LogStore, Settings};

/// A store that can refuse to write segments, and counts them.
struct Store {
    files: FileStore,
    refuses: AtomicBool,
    segments: AtomicU64,
}

impl ObjectStore for Store {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        if key.contains("/seg/") {
            if self.refuses.load(Ordering::SeqCst) {
                return Err(Error::Store("it takes nothing".into()));
            }
            self.segments.fetch_add(1, Ordering::SeqCst);
        }
        self.files.create(key, data)
    }
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.files.put(key, data)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.files.get(key)
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.files.get_range(key, offset, len)
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        self.files.list(prefix, after, limit)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.files.delete(key)
    }
}

struct Host {
    dir: tempfile::TempDir,
    store: Arc<Store>,
    /// Each with its address and, while it runs, all that runs of it.
    keepers: Vec<(SocketAddr, Option<Runtime>)>,
    runtime: Runtime,
    opened: u64,
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

impl Host {
    fn new() -> Host {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("token"),
            "a token of enough characters, 32 or more",
        )
        .unwrap();
        let mut host = Host {
            store: Arc::new(Store {
                files: FileStore::new(dir.path().join("store")).unwrap(),
                refuses: AtomicBool::new(false),
                segments: AtomicU64::new(0),
            }),
            dir,
            keepers: Vec::new(),
            runtime: runtime(),
            opened: 0,
        };
        for k in 0..3 {
            host.keepers.push(("127.0.0.1:0".parse().unwrap(), None));
            host.keeper(k);
        }
        host
    }

    fn token(&self) -> Token {
        Token::read("the token", &self.dir.path().join("token")).unwrap()
    }

    /// Start a keeper, where it was before.
    fn keeper(&mut self, k: usize) {
        let runs = runtime();
        let config = Config {
            data_dir: self.dir.path().join(format!("k{k}")),
            listen: self.keepers[k].0,
            token: self.token(),
            tls: None,
        };
        let until = Instant::now() + Duration::from_secs(10);
        let keeper = loop {
            // The thread of the one before may still have the directory.
            match runs.block_on(Keeper::start(Config {
                data_dir: config.data_dir.clone(),
                listen: config.listen,
                token: config.token.clone(),
                tls: None,
            })) {
                Ok(keeper) => break keeper,
                Err(e) if Instant::now() > until => panic!("{e}"),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        self.keepers[k] = (keeper.address, Some(runs));
    }

    fn stop_keeper(&mut self, k: usize) {
        if let Some(runs) = self.keepers[k].1.take() {
            runs.shutdown_timeout(Duration::from_secs(5));
        }
    }

    /// Its disk is gone, and it starts again with another.
    fn lose(&mut self, k: usize) {
        self.stop_keeper(k);
        let dir = self.dir.path().join(format!("k{k}"));
        let until = Instant::now() + Duration::from_secs(5);
        // Its thread may still have the directory.
        while Disk::open(&dir).is_err() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_dir_all(&dir).unwrap();
        self.keeper(k);
    }

    fn settings(&self, upload_after: Duration) -> Settings {
        let address = |(at, _): &(SocketAddr, Option<Runtime>)| Address {
            at: at.to_string(),
            token: self.token(),
            tls: None,
        };
        Settings {
            keepers: self.keepers.iter().map(address).collect(),
            upload_after,
        }
    }

    fn gateway(&self, upload_after: Duration) -> Arc<LogStore> {
        let settings = self.settings(upload_after);
        Arc::new(start(self.runtime.handle(), self.store.clone(), &settings).unwrap())
    }

    fn open(&mut self, store: Arc<dyn ObjectStore>, volume: &str) -> Result<Volume> {
        self.opened += 1;
        let options = Options {
            cache_dir: self.dir.path().join(format!("c{}", self.opened)),
            cache_bytes: 64 << 20,
            head: None,
        };
        Volume::open(store, volume, &options)
    }
}

const SOON: Duration = Duration::from_millis(30);
const NEVER: Duration = Duration::from_secs(3600);

fn write(v: &Volume, name: &str, at: u64, bytes: &[u8]) -> Result<()> {
    let file = v.find(name).map_or_else(|| v.create_file(name), Ok)?;
    v.write_at(file, at, bytes)?;
    v.sync()
}

fn read(v: &Volume, name: &str) -> Vec<u8> {
    let file = v.find(name).unwrap();
    let mut out = vec![0; v.size(file).unwrap() as usize];
    v.read_at(file, 0, &mut out).unwrap();
    out
}

type Model = BTreeMap<String, Vec<u8>>;

fn check(v: &Volume, model: &Model, why: &str) {
    assert_eq!(
        v.list(""),
        model.keys().cloned().collect::<Vec<_>>(),
        "{why}"
    );
    for (name, bytes) in model {
        assert!(read(v, name) == *bytes, "{why}: {name} differs");
    }
}

/// Volumes and branches of them, at random: gateways are replaced without a
/// word while they still run, keepers stop and come back, history is given up.
#[test]
fn volumes_over_log_keepers_are_what_was_written() {
    let seed = std::env::var("KEEPERS_SEED")
        .ok()
        .map(|s| s.parse().unwrap());
    for seed in seed.map_or(0..4, |s| s..s + 1) {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut host = Host::new();
        let mut gateways = vec![host.gateway(SOON)];
        // What each volume holds as of each of its segments since the last
        // time history was given up.
        let mut models: BTreeMap<String, (Model, BTreeMap<u64, Model>)> = BTreeMap::new();
        let mut open: BTreeMap<String, Volume> = BTreeMap::new();
        create(&*gateways[0], "v0").unwrap();
        models.insert("v0".into(), Default::default());
        let mut down = None;
        for turn in 0..400 {
            let what = rng.random_range(0..100);
            let gateway = gateways.last().unwrap().clone();
            let names: Vec<String> = models.keys().cloned().collect();
            let name = names[rng.random_range(0..names.len())].clone();
            let why = format!("seed {seed}, turn {turn}, {name}");
            match what {
                0..70 => {
                    if !open.contains_key(&name) {
                        let v = host.open(gateway.clone(), &name).expect(&why);
                        check(&v, &models[&name].0, &why);
                        open.insert(name.clone(), v);
                    }
                    let (model, moments) = models.get_mut(&name).unwrap();
                    let file = format!("f{}", rng.random_range(0..4));
                    let mut bytes = vec![0; rng.random_range(1..20_000)];
                    rng.fill(&mut bytes[..]);
                    let held = model.entry(file.clone()).or_default();
                    let at = rng.random_range(0..=held.len());
                    write(&open[&name], &file, at as u64, &bytes).expect(&why);
                    held.resize(held.len().max(at + bytes.len()), 0);
                    held[at..at + bytes.len()].copy_from_slice(&bytes);
                    moments.insert(open[&name].durable(), model.clone());
                }
                70..78 => {
                    if let Some(v) = open.remove(&name) {
                        v.close().expect(&why);
                    }
                }
                // Its process is killed: nothing is said to anybody.
                78..82 => drop(open.remove(&name)),
                82..87 if names.len() < 8 => {
                    let child = format!("v{}", names.len());
                    let (model, moments) = &models[&name];
                    let some: Vec<_> = moments.iter().collect();
                    let (at, held) = match rng.random_bool(0.5) || some.is_empty() {
                        true => (None, model),
                        false => {
                            let (at, held) = some[rng.random_range(0..some.len())];
                            (Some(*at), held)
                        }
                    };
                    let (held, asked) = (held.clone(), at);
                    let at = branch(&*gateway, &name, at, &child).expect(&why);
                    assert!(asked.is_none_or(|asked| asked == at));
                    let moments = BTreeMap::from([(at, held.clone())]);
                    models.insert(child, (held, moments));
                }
                87..90 => {
                    clean(&*gateway, &name, u64::MAX).expect(&why);
                    let (model, moments) = models.get_mut(&name).unwrap();
                    moments.retain(|_, held| held == model);
                    if let Some((last, _)) = moments.pop_last() {
                        *moments = BTreeMap::from([(last, model.clone())]);
                    }
                }
                90..93 => {
                    // It is not told, and what has a volume open there goes on.
                    let left = std::mem::take(&mut open);
                    gateways.push(host.gateway(SOON));
                    for (name, v) in left {
                        let done = write(&v, "late", 0, b"late");
                        assert!(
                            matches!(done, Err(Error::Fenced { .. })),
                            "{why}: {name}: {done:?}"
                        );
                    }
                }
                93..96 => match down.take() {
                    None => {
                        let k = rng.random_range(0..3);
                        host.stop_keeper(k);
                        down = Some(k);
                    }
                    Some(k) => host.keeper(k),
                },
                _ => std::thread::sleep(Duration::from_millis(40)),
            }
        }
        open.clear();
        // Another host again, then one without keepers.
        let last = host.gateway(SOON);
        for (name, (model, _)) in &models {
            check(&host.open(last.clone(), name).unwrap(), model, name);
        }
        last.finish().unwrap();
        let upto = without_keepers(&*host.store).unwrap();
        let plain = Arc::new(JoinedStore::new(host.store.clone(), upto));
        for (name, (model, _)) in &models {
            let v = host.open(plain.clone(), name).unwrap();
            check(&v, model, name);
            write(&v, "plain", 0, b"plain").unwrap();
        }
    }
}

fn segment(n: u64, len: usize) -> Vec<u8> {
    vec![n as u8; len]
}

/// While the store takes nothing commits go on, up to a limit, and what is
/// over it is refused and not there.
#[test]
fn a_store_that_takes_nothing() {
    let host = Host::new();
    let gateway = host.gateway(SOON);
    create(&*gateway, "v").unwrap();
    host.store.refuses.store(true, Ordering::SeqCst);
    let key = |n: u64| format!("v/seg/{n:016x}");
    let mut n = 0;
    let refused = loop {
        n += 1;
        match gateway.create(&key(n), &segment(n, 4 << 20)) {
            Ok(made) => assert_eq!(made, Created::Yes),
            Err(e) => break e,
        }
        assert!(n < 20);
    };
    assert_eq!(n, 9, "{refused}");
    assert_eq!(gateway.stats().bytes_waiting, 32 << 20);
    assert!(matches!(refused, Error::Store(_)), "{refused}");
    assert_eq!(gateway.get(&key(9)).unwrap(), None);
    // An index must not be there before what it covers.
    assert!(gateway.create("v/idx/fffffffffffffff7", b"").is_err());
    host.store.refuses.store(false, Ordering::SeqCst);
    assert_eq!(
        gateway.create(&key(9), &segment(9, 100)).unwrap(),
        Created::Yes
    );
    // Asked again, as when an answer was lost; and asked for another.
    assert_eq!(
        gateway.create(&key(9), &segment(9, 100)).unwrap(),
        Created::Yes
    );
    assert_eq!(
        gateway.create(&key(9), &segment(8, 100)).unwrap(),
        Created::Exists
    );
    gateway.finish().unwrap();
    assert_eq!(gateway.stats().bytes_waiting, 0);
    for n in 1..=9 {
        let len = if n < 9 { 4 << 20 } else { 100 };
        assert!(gateway.get(&key(n)).unwrap() == Some(segment(n, len)));
        assert_eq!(gateway.get_range(&key(n), 90, 5).unwrap(), segment(n, 5));
    }
}

/// With two of three keepers away nothing is acknowledged; what was asked
/// meanwhile is there or not, and the same for everybody, once one is back.
#[test]
fn no_majority() {
    let mut host = Host::new();
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"one").unwrap();
    host.stop_keeper(0);
    write(&v, "f", 3, b"two").unwrap();
    host.stop_keeper(1);
    let asked = Instant::now();
    let back = std::thread::scope(|s| {
        let writing = s.spawn(|| write(&v, "f", 6, b"three"));
        std::thread::sleep(Duration::from_secs(2));
        assert!(!writing.is_finished());
        // The one that missed the second write comes back.
        host.keeper(0);
        writing.join().unwrap()
    });
    back.unwrap();
    assert!(asked.elapsed() < Duration::from_secs(6));
    assert_eq!(host.store.segments.load(Ordering::SeqCst), 0);
    // It has everything by now: another host needs only it and one other.
    host.stop_keeper(2);
    host.keeper(1);
    let next = host.gateway(NEVER);
    let w = host.open(next, "v").unwrap();
    assert_eq!(read(&w, "f"), b"onetwothree");
    assert!(matches!(write(&v, "f", 0, b"x"), Err(Error::Fenced { .. })));
    write(&w, "f", 11, b"four").unwrap();
    assert!(gateway.taken_over().borrow().to_owned());
}

/// Several gateways that start on one store at once: one has it in the end.
#[test]
fn gateways_that_start_together() {
    let host = Host::new();
    let first = host.gateway(SOON);
    create(&*first, "v").unwrap();
    let all: Vec<Arc<LogStore>> = std::thread::scope(|s| {
        let starting: Vec<_> = (0..3).map(|_| s.spawn(|| host.gateway(SOON))).collect();
        starting.into_iter().map(|s| s.join().unwrap()).collect()
    });
    let mut made: Vec<_> = std::thread::scope(|s| {
        let writing = all.iter().enumerate();
        let writing: Vec<_> = writing
            .map(|(i, g)| s.spawn(move || g.create("v/seg/0000000000000001", &[i as u8]).unwrap()))
            .collect();
        writing.into_iter().map(|w| w.join().unwrap()).collect()
    });
    made.retain(|made| *made == Created::Yes);
    assert_eq!(made.len(), 1);
}

/// From a gateway without keepers to one with, while the first still runs, and
/// back.
#[test]
fn with_keepers_and_without() {
    let mut host = Host::new();
    let plain = |host: &Host| -> Result<Arc<JoinedStore>> {
        let upto = without_keepers(&*host.store)?;
        Ok(Arc::new(JoinedStore::new(host.store.clone(), upto)))
    };
    let before = plain(&host).unwrap();
    create(&*before, "v").unwrap();
    let old = host.open(before.clone(), "v").unwrap();
    write(&old, "f", 0, b"one").unwrap();
    let gateway = host.gateway(NEVER);
    // It has not written the volume: the other can, until it does.
    write(&old, "f", 3, b"two").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    assert_eq!(read(&v, "f"), b"onetwo");
    for _ in 0..3 {
        write(&v, "f", 0, b"ONE").unwrap();
    }
    assert!(matches!(
        write(&old, "f", 0, b"x"),
        Err(Error::Fenced { .. })
    ));
    drop(old);
    // Nor can it begin again, on what the store has.
    assert!(host.open(before.clone(), "v").is_err());
    assert!(plain(&host).is_err());
    // One made since is closed to it from the first.
    create(&*gateway, "w").unwrap();
    assert!(host.open(before, "w").is_err());
    // One that only stops has said nothing.
    drop((v, gateway));
    assert!(plain(&host).is_err());
    let gateway = host.gateway(NEVER);
    gateway.finish().unwrap();
    drop(gateway);
    let after = plain(&host).unwrap();
    let v = host.open(after.clone(), "v").unwrap();
    assert_eq!(read(&v, "f"), b"ONEtwo");
    write(&v, "f", 6, b"three").unwrap();
    // And once more: marks from before prove nothing now.
    let gateway = host.gateway(NEVER);
    let w = host.open(gateway, "v").unwrap();
    write(&v, "f", 11, b"four").unwrap();
    let done = write(&w, "f", 0, b"x");
    assert!(matches!(done, Err(Error::Fenced { .. })), "{done:?}");
}

/// Deleted while its last writes are on the way: nothing of it is left, and
/// nothing arrives later.
#[test]
fn a_volume_deleted_before_its_upload() {
    let mut host = Host::new();
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    for i in 0..20 {
        write(&v, "f", i, b"x").unwrap();
    }
    drop(v);
    delete(&*gateway, "v").unwrap();
    gateway.finish().unwrap();
    assert_eq!(
        host.store.list("v/", None, 10).unwrap(),
        Vec::<String>::new()
    );
    let next = host.gateway(NEVER);
    next.finish().unwrap();
    assert_eq!(
        host.store.list("v/", None, 10).unwrap(),
        Vec::<String>::new()
    );
}

/// A keeper whose disk is lost is another one: it counts once a gateway has
/// started with it, and nothing is lost on the way.
#[test]
fn a_keeper_with_a_new_disk() {
    let mut host = Host::new();
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"one").unwrap();
    host.lose(0);
    write(&v, "f", 3, b"two").unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(gateway.stats().connected, 2);
    let gateway = host.gateway(NEVER);
    assert_eq!(host.store.segments.load(Ordering::SeqCst), 1);
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 6, b"three").unwrap();
    // Two at once are too many: they may have had what the store lacks.
    for k in 1..3 {
        host.lose(k);
    }
    let settings = host.settings(NEVER);
    let refused = start(host.runtime.handle(), host.store.clone(), &settings);
    let why = refused.err().unwrap().to_string();
    let name = "log/0000000000000003-drained";
    assert!(why.contains("no majority") && why.contains(name), "{why}");
    // Told to go on without, it does, on all there are. The one that is left
    // may be asked in time to say what it has.
    host.store.put(name, b"").unwrap();
    let gateway = host.gateway(NEVER);
    let v = host.open(gateway, "v").unwrap();
    let there = read(&v, "f");
    assert!(there == b"onetwo" || there == b"onetwothree", "{there:?}");
}

#[test]
fn a_keeper_with_a_new_disk_stands_in_for_another() {
    let mut host = Host::new();
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"onetwothree").unwrap();
    host.lose(0);
    drop(host.gateway(NEVER));
    // Now it can stand in for another.
    host.lose(1);
    let gateway = host.gateway(NEVER);
    let v = host.open(gateway, "v").unwrap();
    assert_eq!(read(&v, "f"), b"onetwothree");
}
