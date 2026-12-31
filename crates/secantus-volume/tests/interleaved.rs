//! Two at once on one store: every order in which their requests can reach it,
//! up to a number of changes from one to the other.
//!
//! Each runs in a thread and does one request when it has the turn. The orders
//! are not drawn but counted through, so what is found to hold holds for all of
//! them. What is in the store in the end is looked at once for each way it can
//! be.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use secantus_volume::{
    branch, clean, create, delete, head, join, Created, Error, JoinedStore, ObjectStore, Options,
    Result, Volume,
};

type Objects = BTreeMap<String, Arc<Vec<u8>>>;

#[derive(Default)]
struct Turns {
    objects: Objects,
    /// Whose turn it is, and who is done.
    turn: usize,
    done: [bool; 2],
    requests: usize,
    /// Before which requests the turn goes to the other.
    changes: Vec<usize>,
}

impl Turns {
    fn change(&mut self) {
        let due = self.changes.first() == Some(&self.requests);
        if due {
            self.changes.remove(0);
        }
        if due || self.done[self.turn] {
            self.turn = 1 - self.turn;
        }
        if self.done[self.turn] {
            self.turn = 1 - self.turn;
        }
    }
}

#[derive(Clone, Default)]
struct Shared(Arc<(Mutex<Turns>, Condvar)>);

/// The store as one of them sees it; `None` waits for nobody.
struct Desk(Shared, Option<usize>);

impl Desk {
    fn ask<T>(&self, request: impl FnOnce(&mut Objects) -> T) -> T {
        let (turns, changed) = &*self.0 .0;
        let mut turns = turns.lock().unwrap();
        let Some(me) = self.1 else {
            return request(&mut turns.objects);
        };
        while turns.turn != me {
            turns = changed.wait(turns).unwrap();
        }
        let out = request(&mut turns.objects);
        turns.requests += 1;
        turns.change();
        changed.notify_all();
        out
    }
}

impl ObjectStore for Desk {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        self.ask(|all| match all.contains_key(key) {
            true => Ok(Created::Exists),
            false => {
                all.insert(key.into(), Arc::new(data.to_vec()));
                Ok(Created::Yes)
            }
        })
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.ask(|all| all.insert(key.into(), Arc::new(data.to_vec())));
        Ok(())
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.ask(|all| all.get(key).map(|bytes| bytes.to_vec())))
    }

    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        let bytes = self.ask(|all| all.get(key).cloned());
        let bytes = bytes.ok_or_else(|| Error::NotFound(key.into()))?;
        let from = (offset as usize).min(bytes.len());
        Ok(bytes[from..(from + len).min(bytes.len())].to_vec())
    }

    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        Ok(self.ask(|all| {
            let names = all.keys().filter(|k| k.starts_with(prefix));
            let names = names.filter(|k| after.is_none_or(|after| k.as_str() > after));
            names.take(limit).cloned().collect()
        }))
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.ask(|all| all.remove(key));
        Ok(())
    }

    /// One after the other, so that anything may come between them.
    fn remove(&self, keys: &[String]) -> Result<u64> {
        keys.iter().try_for_each(|key| self.delete(key))?;
        Ok(keys.len() as u64)
    }
}

type Files = BTreeMap<String, Vec<u8>>;
type Does = fn(Arc<dyn ObjectStore>, &Base, &Path) -> Result<Files>;

/// A volume of ten segments, some of them joined, with indexes after some.
struct Base {
    objects: Objects,
    /// What it held after each segment.
    moments: Vec<Files>,
    /// When each was made.
    times: Vec<u64>,
    /// Its last segments joined as another host would.
    otherwise: Vec<(String, Vec<u8>)>,
}

fn joined(shared: &Shared, who: Option<usize>) -> Arc<dyn ObjectStore> {
    Arc::new(JoinedStore::new(Arc::new(Desk(shared.clone(), who)), 0))
}

fn open(store: Arc<dyn ObjectStore>, volume: &str, cache: &Path) -> Result<Volume> {
    let cache = tempfile::tempdir_in(cache).unwrap();
    Volume::open(
        store,
        volume,
        &Options {
            cache_dir: cache.path().into(),
            cache_bytes: 1 << 20,
            head: None,
        },
    )
}

fn read(v: &Volume) -> Result<Files> {
    let mut out = Files::new();
    for name in v.list("") {
        let f = v.find(&name).unwrap();
        let mut bytes = vec![0; v.size(f)? as usize];
        v.read_at(f, 0, &mut bytes)?;
        out.insert(name, bytes);
    }
    Ok(out)
}

fn write(v: &Volume, n: u64) -> Result<()> {
    let name = format!("f{}", n % 3);
    let f = v.find(&name).map_or_else(|| v.create_file(&name), Ok)?;
    v.write_at(f, n % 4 * 5000, &vec![n as u8 + 1; 6000])?;
    v.sync()
}

fn base(dir: &Path) -> Base {
    let shared = Shared::default();
    let store = joined(&shared, None);
    create(&*store, "v").unwrap();
    let mut moments = vec![Files::new()];
    let mut n = 0;
    // Each life but the last ends with an index.
    for life in [2, 2, 3, 3] {
        let v = open(store.clone(), "v", dir).unwrap();
        for _ in 0..life {
            write(&v, n).unwrap();
            n += 1;
            moments.push(read(&v).unwrap());
            // Each has a time of its own.
            std::thread::sleep(Duration::from_millis(3));
        }
        if n < 10 {
            v.close().unwrap();
        }
    }
    let key = |n: u64| format!("v/seg/{n:016x}");
    let segment = |n: u64| Arc::new(store.get(&key(n)).unwrap().unwrap());
    let run = |first: u64, last: u64| {
        let all: Vec<_> = (first..=last).map(segment).collect();
        join("v", first, &all)
    };
    let otherwise = vec![run(5, 8), run(9, 10)];
    let mut times = vec![0];
    for n in 1..=10 {
        let time = store.get_range(&key(n), 8, 8).unwrap();
        times.push(u64::from_le_bytes(time.try_into().unwrap()));
    }
    for (first, last) in [(1, 3), (4, 5), (6, 7), (8, 10)] {
        let (key, bytes) = run(first, last);
        store.put(&key, &bytes).unwrap();
    }
    (1..=10).for_each(|n| store.delete(&key(n)).unwrap());
    // One that needs what `clean` is about to give up.
    branch(&*store, "v", Some(4), "old").unwrap();
    let objects = std::mem::take(&mut shared.0 .0.lock().unwrap().objects);
    Base {
        objects,
        moments,
        times,
        otherwise,
    }
}

type Done = Result<Files>;

/// Both, with the turn going to the other before each of `changes`. Returns
/// how many requests there were, what is left, and what each said.
fn run(
    base: &Base,
    dir: &Path,
    does: [Does; 2],
    first: usize,
    changes: &[usize],
) -> (usize, Objects, [Done; 2]) {
    let shared = Shared::default();
    {
        let mut turns = shared.0 .0.lock().unwrap();
        turns.objects = base.objects.clone();
        turns.turn = first;
        turns.changes = changes.to_vec();
    }
    let done = std::thread::scope(|s| {
        [0, 1]
            .map(|i| {
                let shared = &shared;
                s.spawn(move || {
                    let done = does[i](joined(shared, Some(i)), base, dir);
                    let (turns, changed) = &*shared.0;
                    let mut turns = turns.lock().unwrap();
                    turns.done[i] = true;
                    if turns.turn == i {
                        turns.change();
                    }
                    changed.notify_all();
                    done
                })
            })
            .map(|t| t.join().unwrap())
    });
    let mut turns = shared.0 .0.lock().unwrap();
    (turns.requests, std::mem::take(&mut turns.objects), done)
}

/// All orders with up to `most` changes. `sound` is told what each of them said,
/// and looks at what is left.
fn all_orders(
    base: &Base,
    dir: &Path,
    does: [Does; 2],
    most: usize,
    sound: impl Fn(&Shared, &[Done; 2]) -> std::result::Result<(), String>,
) -> (usize, usize) {
    let mut ways = 0;
    let mut seen = HashSet::new();
    let mut wrong: HashMap<String, Vec<usize>> = HashMap::new();
    let mut next = vec![(0, Vec::new()), (1, Vec::new())];
    while let Some((first, changes)) = next.pop() {
        let (requests, objects, done) = run(base, dir, does, first, &changes);
        ways += 1;
        let from = changes.last().map_or(1, |n| n + 1);
        if changes.len() < most {
            for at in from..requests {
                let mut changes = changes.clone();
                changes.push(at);
                next.push((first, changes));
            }
        }
        let said = format!("{done:?}");
        if seen.insert((objects.clone(), said)) {
            let shared = Shared::default();
            shared.0 .0.lock().unwrap().objects = objects;
            if let Err(why) = sound(&shared, &done) {
                let mut way = vec![first];
                way.extend(&changes);
                let had = wrong.entry(why).or_insert_with(|| way.clone());
                if way.len() < had.len() {
                    *had = way;
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    (ways, seen.len())
}

/// The volume is what it was, and every moment of it can be branched at and is
/// what it was, or is refused.
fn moments_are_right(base: &Base, dir: &Path, shared: &Shared) -> std::result::Result<(), String> {
    let v = open(joined(shared, None), "v", dir).map_err(|e| format!("v: {e}"))?;
    if read(&v).map_err(|e| format!("v: {e}"))? != base.moments[10] {
        return Err("v is something else".into());
    }
    if base.objects.keys().any(|key| key.starts_with("old/")) {
        child_is(shared, dir, "old", &base.moments[4])?;
    }
    for (n, held) in base.moments.iter().enumerate() {
        let child = format!("probe{n}");
        match branch(&*joined(shared, None), "v", Some(n as u64), &child) {
            Ok(_) => child_is(shared, dir, &child, held)?,
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(format!("branch at {n}: {e}")),
        }
    }
    Ok(())
}

fn child_is(
    shared: &Shared,
    dir: &Path,
    child: &str,
    held: &Files,
) -> std::result::Result<(), String> {
    let v = open(joined(shared, None), child, dir).map_err(|e| format!("{child}: {e}"))?;
    match read(&v).map_err(|e| format!("{child}: {e}"))? == *held {
        true => Ok(()),
        false => Err(format!("{child} is something else")),
    }
}

/// How many changes from one to the other are gone through.
fn most(usual: usize) -> usize {
    let set = std::env::var("SECANTUS_INTERLEAVED").ok();
    set.map_or(usual, |n| n.parse().unwrap())
}

fn nothing(done: Result<()>) -> Done {
    done.map(|()| Files::new())
}

fn clean_all(store: Arc<dyn ObjectStore>, base: &Base, _: &Path) -> Done {
    nothing(clean(&*store, "v", base.times[10]).map(drop))
}

fn clean_some(store: Arc<dyn ObjectStore>, base: &Base, _: &Path) -> Done {
    nothing(clean(&*store, "v", base.times[5]).map(drop))
}

fn read_it(store: Arc<dyn ObjectStore>, _: &Base, dir: &Path) -> Done {
    read(&open(store, "v", dir)?)
}

fn branch_at<const N: u64>(store: Arc<dyn ObjectStore>, _: &Base, _: &Path) -> Done {
    nothing(branch(&*store, "v", Some(N), "child").map(drop))
}

fn upload(store: Arc<dyn ObjectStore>, base: &Base, _: &Path) -> Done {
    for (key, bytes) in &base.otherwise {
        store.create(key, bytes)?;
    }
    Ok(Files::new())
}

fn delete_it(store: Arc<dyn ObjectStore>, _: &Base, _: &Path) -> Done {
    nothing(delete(&*store, "v"))
}

fn check(name: &str, does: [Does; 2], usual: usize) {
    let dir = tempfile::tempdir().unwrap();
    let base = base(dir.path());
    let (ways, ends) = all_orders(&base, dir.path(), does, most(usual), |shared, done| {
        // Whoever read while something else went on read what is there.
        for done in done {
            match done {
                Ok(files) if files.is_empty() || *files == base.moments[10] => {}
                Ok(_) => return Err("something else was read".into()),
                Err(Error::NotFound(_)) if name.starts_with("branch") => {}
                Err(e) => return Err(format!("refused: {e}")),
            }
        }
        moments_are_right(&base, dir.path(), shared)
    });
    println!("{name}: {ways} orders, {ends} ends");
}

fn check_branch<const N: u64>(clean: Does, usual: usize) {
    let dir = tempfile::tempdir().unwrap();
    let base = base(dir.path());
    let does = [clean, branch_at::<N>];
    let (ways, ends) = all_orders(&base, dir.path(), does, most(usual), |shared, done| {
        match &done[1] {
            Ok(_) => child_is(shared, dir.path(), "child", &base.moments[N as usize])?,
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(format!("refused: {e}")),
        }
        if let Err(e) = &done[0] {
            return Err(format!("clean: {e}"));
        }
        moments_are_right(&base, dir.path(), shared)
    });
    println!("branch at {N}: {ways} orders, {ends} ends");
}

#[test]
fn a_branch_while_it_is_cleaned() {
    check_branch::<2>(clean_all, 2);
    check_branch::<3>(clean_all, 2);
    check_branch::<5>(clean_some, 2);
    check_branch::<9>(clean_all, 2);
}

#[test]
fn opened_while_it_is_cleaned() {
    check("read", [clean_all, read_it], 2);
}

/// By the host that has it, and by one that was replaced and has not noticed.
#[test]
fn cleaned_by_two() {
    check("two clean", [clean_all, clean_some], 2);
}

/// By one that was replaced, what is there already joined otherwise.
#[test]
fn uploaded_while_it_is_cleaned() {
    check("upload", [clean_all, upload], 2);
}

/// Either there is a branch and it can be read, or the volume is gone and
/// nothing is left of it.
#[test]
fn a_branch_while_it_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let mut base = base(dir.path());
    let store = Shared::default();
    std::mem::swap(&mut store.0 .0.lock().unwrap().objects, &mut base.objects);
    delete(&*joined(&store, None), "old").unwrap();
    std::mem::swap(&mut store.0 .0.lock().unwrap().objects, &mut base.objects);
    let does = [delete_it, branch_at::<9>];
    let (ways, ends) = all_orders(&base, dir.path(), does, most(2), |shared, done| {
        match done {
            [_, Ok(_)] => child_is(shared, dir.path(), "child", &base.moments[9]),
            [Ok(_), Err(_)] => {
                let left = Desk(shared.clone(), None).list("", None, 100).unwrap();
                match left.is_empty() {
                    true => Ok(()),
                    false => Err(format!("left: {left:?}")),
                }
            }
            // Whoever wanted either asks again.
            [Err(_), Err(_)] => {
                let store = joined(shared, None);
                match head(&*store, "v") {
                    Ok(_) => moments_are_right(&base, dir.path(), shared),
                    Err(e) => Err(format!("neither, and {e}")),
                }
            }
        }
    });
    println!("delete: {ways} orders, {ends} ends");
}
