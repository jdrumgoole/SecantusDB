//! Volumes over log keepers: real volumes, real keepers on real sockets, a
//! store of files that can be told to take nothing.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use secantus_volume::{
    branch, clean, create, delete, head, Created, Error, FileStore, JoinedStore, ObjectStore,
    Options, Result, Volume,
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
    /// Every read waits for as long as this is set.
    slow: AtomicBool,
    segments: AtomicU64,
    /// Objects whose making waits, once.
    held: Mutex<BTreeMap<String, Arc<Pause>>>,
}

/// Somebody who is stopped just before he does something.
#[derive(Default)]
struct Pause {
    there: AtomicBool,
    goes: AtomicBool,
    /// It is done then, and he is not told.
    unsaid: AtomicBool,
}

impl Pause {
    fn until(flag: &AtomicBool) {
        let until = Instant::now() + Duration::from_secs(20);
        while !flag.load(Ordering::SeqCst) {
            assert!(Instant::now() < until, "nobody came");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn reached(&self) {
        Pause::until(&self.there);
    }

    fn go(&self) {
        self.goes.store(true, Ordering::SeqCst);
    }
}

impl Store {
    /// Whoever is the next to make `key` stops before that.
    fn hold(&self, key: &str) -> Arc<Pause> {
        let pause = Arc::new(Pause::default());
        self.held.lock().unwrap().insert(key.into(), pause.clone());
        pause
    }

    fn wait(&self) {
        while self.slow.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl ObjectStore for Store {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        let held = self.held.lock().unwrap().remove(key);
        if let Some(pause) = held {
            pause.there.store(true, Ordering::SeqCst);
            Pause::until(&pause.goes);
            if pause.unsaid.load(Ordering::SeqCst) {
                self.files.create(key, data)?;
                return Err(Error::Store("no answer".into()));
            }
        }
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
        if !prefix.starts_with("log/") {
            self.wait();
        }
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
                slow: AtomicBool::new(false),
                segments: AtomicU64::new(0),
                held: Mutex::default(),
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

/// Between a gateway and a keeper: it can hold back what the gateway says, as
/// a network does that is about to break, or a host that has stopped.
struct Relay {
    at: SocketAddr,
    held: Arc<AtomicBool>,
}

impl Relay {
    fn to(keeper: SocketAddr) -> Relay {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = Relay {
            at: listener.local_addr().unwrap(),
            held: Arc::default(),
        };
        let held = relay.held.clone();
        let copy = |mut from: std::net::TcpStream, mut to: std::net::TcpStream, held| {
            let held: Option<Arc<AtomicBool>> = held;
            std::thread::spawn(move || {
                let mut bytes = vec![0; 64 << 10];
                while let Ok(n @ 1..) = from.read(&mut bytes) {
                    while held.as_ref().is_some_and(|h| h.load(Ordering::SeqCst)) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    if to.write_all(&bytes[..n]).is_err() {
                        break;
                    }
                }
                // Whoever was at the other end has gone, and so does this one.
                let _ = to.shutdown(std::net::Shutdown::Both);
                let _ = from.shutdown(std::net::Shutdown::Both);
            });
        };
        std::thread::spawn(move || {
            for near in listener.incoming() {
                let near = near.unwrap();
                let Ok(far) = std::net::TcpStream::connect(keeper) else {
                    continue;
                };
                near.set_nodelay(true).unwrap();
                far.set_nodelay(true).unwrap();
                let (n, f) = (near.try_clone().unwrap(), far.try_clone().unwrap());
                copy(n, f, Some(held.clone()));
                copy(far, near, None);
            }
        });
        relay
    }
}

/// The store's own copy of a volume, as a gateway without keepers reads it.
fn plainly(host: &mut Host, volume: &str) -> Result<Volume> {
    let upto = without_keepers(&*host.store)?;
    let plain = Arc::new(JoinedStore::new(host.store.clone(), upto));
    host.open(plain, volume)
}

/// A gateway that took over began to settle a volume, and lost its majority
/// for a while before that was done. What the keepers hold of the volume must
/// not be forgotten: a gateway that ends says that the store has everything.
#[test]
fn a_volume_whose_settling_was_cut_short() {
    let mut host = Host::new();
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"one").unwrap();
    // Only the first has the second write as the next gateway starts, so it
    // is asked for it.
    host.stop_keeper(1);
    write(&v, "f", 3, b"two").unwrap();
    drop((v, gateway));
    host.stop_keeper(2);
    host.keeper(1);
    let relay = Relay::to(host.keepers[1].0);
    let mut settings = host.settings(NEVER);
    settings.keepers[1].at = relay.at.to_string();
    let next = start(host.runtime.handle(), host.store.clone(), &settings).unwrap();
    // It has promised, and hears no more for now.
    relay.held.store(true, Ordering::SeqCst);
    // Longer than settling waits.
    std::thread::sleep(Duration::from_millis(7000));
    relay.held.store(false, Ordering::SeqCst);
    next.finish().unwrap();
    drop(next);
    assert_eq!(read(&plainly(&mut host, "v").unwrap(), "f"), b"onetwo");
}

/// The store was away for so long that much waits. A keeper that missed it all
/// comes back and is brought up to date, however much that is, so that another
/// can be lost; and so can the gateway.
#[test]
fn a_keeper_that_missed_much() {
    let mut host = Host::new();
    let gateway = host.gateway(SOON);
    host.store.refuses.store(true, Ordering::SeqCst);
    host.stop_keeper(0);
    let key = |v: &str, n: u64| format!("{v}/seg/{n:016x}");
    let volumes: Vec<String> = (0..7).map(|v| format!("v{v}")).collect();
    for v in &volumes {
        create(&*gateway, v).unwrap();
        for n in 1..=3 {
            let made = gateway.create(&key(v, n), &segment(n, 9 << 20)).unwrap();
            assert_eq!(made, Created::Yes);
        }
    }
    host.keeper(0);
    std::thread::sleep(Duration::from_secs(8));
    host.stop_keeper(1);
    for v in &volumes {
        let made = gateway.create(&key(v, 4), &segment(4, 100));
        assert_eq!(made.unwrap(), Created::Yes, "{v}");
    }
    drop(gateway);
    let next = host.gateway(SOON);
    host.store.refuses.store(false, Ordering::SeqCst);
    next.finish().unwrap();
    let upto = without_keepers(&*host.store).unwrap();
    let plain = JoinedStore::new(host.store.clone(), upto);
    for v in &volumes {
        for n in 1..=4 {
            let len = if n < 4 { 9 << 20 } else { 100 };
            assert!(plain.get(&key(v, n)).unwrap() == Some(segment(n, len)));
        }
    }
}

/// A write that one keeper alone took, and nobody was told had succeeded, does
/// not appear once the database has been read without it: not when that keeper
/// was replaced meanwhile and is taken in again either.
#[test]
fn a_segment_of_a_keeper_that_was_replaced_and_is_back() {
    let mut host = Host::new();
    let with = |host: &Host, some: [usize; 3]| {
        let mut settings = host.settings(NEVER);
        let all = settings.keepers;
        settings.keepers = some.map(|k| all[k].clone()).into();
        Arc::new(start(host.runtime.handle(), host.store.clone(), &settings).unwrap())
    };
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"one").unwrap();
    host.stop_keeper(1);
    host.stop_keeper(2);
    std::thread::scope(|s| {
        let writing = s.spawn(|| write(&v, "f", 3, b"two"));
        std::thread::sleep(Duration::from_millis(500));
        gateway.finish().unwrap_err();
        assert!(writing.join().unwrap().is_err());
    });
    drop((v, gateway));
    host.stop_keeper(0);
    host.keeper(1);
    host.keeper(2);
    // Another in place of the first.
    host.keepers.push(("127.0.0.1:0".parse().unwrap(), None));
    host.keeper(3);
    let next = with(&host, [1, 2, 3]);
    let v = host.open(next.clone(), "v").unwrap();
    assert_eq!(read(&v, "f"), b"one");
    v.close().unwrap();
    // Nobody waits for it: the keepers are told to forget it.
    std::thread::sleep(Duration::from_secs(5));
    drop(next);
    host.keeper(0);
    let again = with(&host, [0, 1, 2]);
    // Every keeper has said by now what it has.
    std::thread::sleep(Duration::from_millis(1500));
    let v = host.open(again.clone(), "v").unwrap();
    assert_eq!(read(&v, "f"), b"one");
    drop((v, again));
    // And the one after that is told the same.
    let last = with(&host, [0, 1, 2]);
    assert_eq!(read(&host.open(last, "v").unwrap(), "f"), b"one");
}

/// The store no longer has what it took and the keepers have given up: an old
/// copy was put back, say. That is said, and nothing is built on it.
#[test]
fn a_store_that_lost_what_it_took() {
    let mut host = Host::new();
    let gateway = host.gateway(SOON);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"one").unwrap();
    write(&v, "f", 3, b"two").unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while gateway.stats().bytes_waiting > 0 {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    // The keepers have been told, too.
    std::thread::sleep(Duration::from_millis(300));
    drop((v, gateway));
    for key in host.store.list("v/seg/", None, 10).unwrap() {
        if !key.contains("/seg/z") {
            host.store.delete(&key).unwrap();
        }
    }
    let next = host.gateway(SOON);
    let there = host.open(next, "v").map(|v| v.list(""));
    let why = there.unwrap_err().to_string();
    assert!(why.contains("the log keepers were told"), "{why}");
}

/// A gateway of another store is given the same keepers by mistake. It must
/// not serve on them, and must not cost the first its last writes.
#[test]
fn keepers_of_another_store() {
    let mut host = Host::new();
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"one").unwrap();
    let elsewhere = Arc::new(FileStore::new(host.dir.path().join("elsewhere")).unwrap());
    let other = start(host.runtime.handle(), elsewhere, &host.settings(NEVER));
    if let Ok(other) = &other {
        other.finish().unwrap();
    }
    let why = other.err().map(|e| e.to_string());
    // The first has noticed nothing.
    if why.is_some() {
        write(&v, "f", 0, b"one").unwrap();
    }
    let next = host.gateway(NEVER);
    let w = host.open(next, "v").map(|w| read(&w, "f"));
    assert_eq!(w.unwrap(), b"one");
    let why = why.expect("it served on the keepers of another store");
    assert!(why.contains("another store"), "{why}");
}

/// Whoever connects to a keeper and says nothing keeps no gateway out.
#[test]
fn many_who_say_nothing_to_a_keeper() {
    let host = Host::new();
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        for (at, _) in &host.keepers[..2] {
            s.spawn(|| {
                let mut silent = std::collections::VecDeque::new();
                while !stop.load(Ordering::SeqCst) {
                    if silent.len() > 300 {
                        silent.pop_front();
                    }
                    silent.push_back(std::net::TcpStream::connect(*at).unwrap());
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
        }
        std::thread::sleep(Duration::from_secs(3));
        let settings = host.settings(SOON);
        let started = Instant::now();
        let gateway = start(host.runtime.handle(), host.store.clone(), &settings);
        let took = started.elapsed();
        stop.store(true, Ordering::SeqCst);
        gateway.map(drop).unwrap();
        assert!(took < Duration::from_secs(3), "{took:?}");
    });
}

/// A keeper stops without a word just as a gateway takes over, before it has
/// handed over what it said it has. Another has the same.
#[test]
fn a_keeper_that_falls_silent_as_a_gateway_takes_over() {
    let mut host = Host::new();
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"one").unwrap();
    // Every keeper has it.
    std::thread::sleep(Duration::from_millis(300));
    drop((v, gateway));
    let relays: Vec<Relay> = host.keepers.iter().map(|(at, _)| Relay::to(*at)).collect();
    for silent in 0..3 {
        let mut settings = host.settings(NEVER);
        // The last to say what it has is the one asked for it.
        for (k, relay) in relays.iter().enumerate() {
            relay.held.store(k == silent, Ordering::SeqCst);
            settings.keepers[k].at = relay.at.to_string();
        }
        host.store.slow.store(true, Ordering::SeqCst);
        let next = start(host.runtime.handle(), host.store.clone(), &settings).unwrap();
        relays[silent].held.store(false, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(10);
        while next.stats().connected < 3 {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        relays[silent].held.store(true, Ordering::SeqCst);
        host.store.slow.store(false, Ordering::SeqCst);
        let v = host.open(Arc::new(next), "v").unwrap();
        assert_eq!(read(&v, "f"), b"one", "without {silent}");
    }
}

/// A database's process that is no longer what it was asks for a segment no
/// volume makes: that is its own trouble and nobody else's.
#[test]
fn a_segment_longer_than_any() {
    let host = Host::new();
    let gateway = host.gateway(SOON);
    create(&*gateway, "v").unwrap();
    create(&*gateway, "w").unwrap();
    let key = |v: &str| format!("{v}/seg/{:016x}", 1);
    std::thread::scope(|s| {
        let long = s.spawn(|| gateway.create(&key("v"), &segment(1, 200 << 20)));
        std::thread::sleep(Duration::from_secs(1));
        let made = gateway.create(&key("w"), &segment(1, 100));
        assert_eq!(made.unwrap(), Created::Yes);
        assert!(long.join().unwrap().is_err());
    });
}

/// A gateway changes the keepers and is lost once the store names the new ones
/// and before any of those has heard of it. They have seen nothing, and what
/// the next gateway writes to them counts all the same.
#[test]
fn a_change_of_keepers_nobody_told_the_new_ones_of() {
    let mut host = Host::new();
    for k in 3..6 {
        host.keepers.push(("127.0.0.1:0".parse().unwrap(), None));
        host.keeper(k);
    }
    let some = |host: &Host, some: &[usize], relays: &[Relay]| {
        let mut settings = host.settings(NEVER);
        let relayed = settings.keepers.iter_mut().rev().zip(relays);
        relayed.for_each(|(address, relay)| address.at = relay.at.to_string());
        settings.keepers = some.iter().map(|k| settings.keepers[*k].clone()).collect();
        settings
    };
    let go = |host: &Host, settings: &Settings| {
        start(host.runtime.handle(), host.store.clone(), settings)
    };
    // Several have been here, and the round is no longer the first.
    for _ in 0..3 {
        go(&host, &some(&host, &[0, 1, 2], &[])).unwrap();
    }
    let gateway = Arc::new(go(&host, &some(&host, &[0, 1, 2], &[])).unwrap());
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"one").unwrap();
    drop((v, gateway));

    let relays: Vec<Relay> = (3..6).rev().map(|k| Relay::to(host.keepers[k].0)).collect();
    let next = [1, 2, 3, 4, 5];
    let settings = some(&host, &next, &relays);
    let named = |host: &Host| {
        let keys = host.store.list("log/", None, 100).unwrap();
        let places = keys.iter().filter_map(|k| k.strip_prefix("log/"));
        places.filter_map(|p| u64::from_str_radix(p, 16).ok()).max()
    };
    let wait_for = |host: &Host, place: u64| {
        let until = Instant::now() + Duration::from_secs(20);
        while named(host) < Some(place) {
            assert!(Instant::now() < until, "{:?}, not {place}", named(host));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let place = named(&host).unwrap();
    // It cannot end with the old ones yet.
    host.store.refuses.store(true, Ordering::SeqCst);
    let (runtime, store) = (host.runtime.handle().clone(), host.store.clone());
    let changing = std::thread::spawn(move || start(&runtime, store, &settings).err());
    wait_for(&host, place + 1);
    relays
        .iter()
        .for_each(|r| r.held.store(true, Ordering::SeqCst));
    host.store.refuses.store(false, Ordering::SeqCst);
    wait_for(&host, place + 2);
    host.stop_keeper(1);
    host.stop_keeper(2);

    let gateway = Arc::new(go(&host, &some(&host, &next, &[])).unwrap());
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 3, b"two").unwrap();
    drop((v, gateway));
    let last = Arc::new(go(&host, &some(&host, &next, &[])).unwrap());
    assert_eq!(read(&host.open(last, "v").unwrap(), "f"), b"onetwo");
    assert!(changing.join().unwrap().is_some());
}

/// A gateway says that everything is in the store when the next has already
/// looked and found that it had not. Meanwhile one without keepers may start, and
/// the next then knows of it: of two that write a volume one is told so.
#[test]
fn one_without_keepers_starts_as_one_with_them_does() {
    let mut host = Host::new();
    let first = host.gateway(NEVER);
    create(&*first, "v").unwrap();
    let says = host.store.hold("log/0000000000000001-drained");
    let takes = host.store.hold("log/0000000000000002");
    let (plain, next) = std::thread::scope(|s| {
        let ends = s.spawn(|| first.finish().unwrap());
        says.reached();
        let next = s.spawn(|| host.gateway(NEVER));
        takes.reached();
        says.go();
        ends.join().unwrap();
        let upto = without_keepers(&*host.store).unwrap();
        takes.go();
        (upto, next.join().unwrap())
    });
    let plain = Arc::new(JoinedStore::new(host.store.clone(), plain));
    let one = host.open(plain, "v").unwrap();
    let other = host.open(next, "v").unwrap();
    let done = [
        write(&other, "f", 0, b"other").is_ok(),
        write(&one, "f", 0, b"one").is_ok(),
    ];
    assert_ne!(done, [true, true], "both were told that they had written");
}

/// Most keepers are lost, and a gateway without any goes on with what the store
/// has. What the one that is left still holds is of another history by then: it
/// does not come back when there are keepers again.
#[test]
fn what_a_lost_log_held_stays_away_once_somebody_went_on_without() {
    let mut host = Host::new();
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    for n in 0..5 {
        write(&v, "f", 3 * n, b"old").unwrap();
    }
    drop((v, gateway));
    host.lose(1);
    host.lose(2);
    let name = "log/0000000000000001-drained";
    host.store.put(name, b"").unwrap();
    let v = plainly(&mut host, "v").unwrap();
    write(&v, "g", 0, b"new").unwrap();
    drop(v);
    let gateway = host.gateway(NEVER);
    let v = host.open(gateway.clone(), "v").unwrap();
    assert_eq!(
        (v.list(""), read(&v, "g")),
        (vec!["g".into()], b"new".to_vec())
    );
    write(&v, "g", 3, b"er").unwrap();
    drop(v);
    gateway.finish().unwrap();
    assert_eq!(read(&plainly(&mut host, "v").unwrap(), "g"), b"newer");
}

/// A gateway stops for long just before it takes its place in the log. Others
/// have had that place and have gone since: it must not be free again, or this one
/// would serve beside the last of them, on other keepers.
#[test]
fn a_place_in_the_log_is_not_free_again() {
    let mut host = Host::new();
    host.keepers.push(("127.0.0.1:0".parse().unwrap(), None));
    host.keeper(3);
    let with = |k: usize| {
        let mut settings = host.settings(NEVER);
        settings.keepers = vec![settings.keepers.swap_remove(k)];
        start(host.runtime.handle(), host.store.clone(), &settings)
    };
    with(0).unwrap().finish().unwrap();
    let takes = host.store.hold("log/0000000000000002");
    std::thread::scope(|s| {
        let late = s.spawn(|| with(0));
        takes.reached();
        with(3).unwrap().finish().unwrap();
        let _serves = with(3).unwrap();
        takes.go();
        assert!(late.join().unwrap().is_err());
    });
}

/// The first segment a gateway writes of a volume that is new to the log keepers
/// goes to the store itself. It arrives there late, and unanswered, after the next
/// gateway has shown the volume without it: found there, it may not be taken for
/// written before the keepers have said that nobody has taken over.
#[test]
fn a_first_segment_that_arrives_late() {
    let mut host = Host::new();
    let none = Arc::new(JoinedStore::new(host.store.clone(), 0));
    create(&*none, "v").unwrap();
    let gateway = host.gateway(NEVER);
    let v = host.open(gateway.clone(), "v").unwrap();
    let late = host.store.hold("v/seg/0000000000000001");
    late.unsaid.store(true, Ordering::SeqCst);
    std::thread::scope(|s| {
        let writing = s.spawn(|| write(&v, "f", 0, b"one"));
        late.reached();
        let next = host.gateway(NEVER);
        let w = host.open(next, "v").unwrap();
        assert_eq!(w.list(""), Vec::<String>::new());
        late.go();
        let done = writing.join().unwrap();
        assert!(matches!(done, Err(Error::Fenced { .. })), "{done:?}");
    });
}

/// One of three keepers is away, and the gateway is stopped as it should be and
/// started again: a majority is there, as after one that was killed.
#[test]
fn a_keeper_is_away_after_an_orderly_end() {
    let mut host = Host::new();
    let gateway = host.gateway(NEVER);
    create(&*gateway, "v").unwrap();
    let v = host.open(gateway.clone(), "v").unwrap();
    write(&v, "f", 0, b"one").unwrap();
    drop((v, gateway));
    // Still with what the others give up.
    host.stop_keeper(0);
    let next = host.gateway(NEVER);
    next.finish().unwrap();
    drop(next);
    let again = host.gateway(NEVER);
    let v = host.open(again.clone(), "v").unwrap();
    assert_eq!(read(&v, "f"), b"one");
    host.keeper(0);
    std::thread::sleep(Duration::from_millis(1500));
    write(&v, "f", 3, b"more").unwrap();
    assert_eq!(again.stats().connected, 3);
    drop(v);
    drop(again);
    let last = host.gateway(NEVER);
    assert_eq!(read(&host.open(last, "v").unwrap(), "f"), b"onemore");
}

/// A gateway has everything in the store and is about to say so when a keeper
/// comes back with a write that failed. That one stays away: whoever is next has
/// shown the volume without it by the time it would arrive.
#[test]
fn a_keeper_that_is_back_as_a_gateway_ends() {
    let mut host = Host::new();
    let first = host.gateway(NEVER);
    create(&*first, "v").unwrap();
    let v = host.open(first.clone(), "v").unwrap();
    host.stop_keeper(1);
    host.stop_keeper(2);
    std::thread::scope(|s| {
        let writing = s.spawn(|| write(&v, "f", 0, b"one"));
        std::thread::sleep(Duration::from_millis(500));
        first.finish().unwrap_err();
        assert!(writing.join().unwrap().is_err());
    });
    drop((v, first));
    host.stop_keeper(0);
    host.keeper(1);
    host.keeper(2);
    let next = host.gateway(Duration::ZERO);
    let says = host.store.hold("log/0000000000000002-drained");
    std::thread::scope(|s| {
        let ends = s.spawn(|| next.finish().unwrap());
        says.reached();
        host.keeper(0);
        std::thread::sleep(Duration::from_millis(3000));
        let plain = JoinedStore::new(host.store.clone(), 2);
        assert_eq!(head(&plain, "v").unwrap(), 0);
        says.go();
        ends.join().unwrap();
    });
}
