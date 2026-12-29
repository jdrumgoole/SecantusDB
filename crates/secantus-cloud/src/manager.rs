//! The databases that are awake: one worker process each. Waking one, sleeping
//! it when nobody uses it, and holding the number of them under a cap.
//!
//! An [`Instance`] is one waking of a database. It goes `Waking`, `Awake`,
//! `Sleeping`, `Gone`, once, and one task ([`Manager::run`]) owns its worker
//! throughout. The map holds an entry from the moment a wake is asked for
//! until the store is closed again, so two workers never open one volume.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};

use crate::catalogue::{Catalogue, DbId, Engine, Record};
use crate::config::Config;
use crate::gate::Gate;
use crate::limits::Limits;
use crate::locked;
use crate::pool::Pool;
use crate::volumes::{StoreError, Volumes};
use crate::worker::{Request, Worker, WorkerError};

/// How long a worker has to answer `status`, which it answers from memory.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a worker that has closed its store has to exit.
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a wake waits for the slot of a database it put to sleep.
const ROOM_TIMEOUT: Duration = Duration::from_secs(10);
/// How long it waits on databases that other wakes are putting to sleep
/// before it looks again.
const OTHERS_RECHECK: Duration = Duration::from_millis(20);
/// How long to go on trying a worker's socket whose queue is full.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Between two looks at an idle database that holds a cursor or transaction.
const BUSY_RECHECK: Duration = Duration::from_secs(1);
/// Between looks for history to delete.
const CLEAN_LOOK: Duration = Duration::from_secs(5);
/// The least time between two looks at the history of one database.
const CLEAN_LEAST: Duration = Duration::from_secs(10);
/// Databases whose history is deleted at once.
const CLEANED_AT_ONCE: usize = 4;
/// Between looks at what an awake database has on this host's disk.
const DISK_LOOK: Duration = Duration::from_secs(2);
/// Databases share this many locks on their records.
const CHANGES_AT_ONCE: usize = 64;
const KEPT_WAKES: usize = 1024;
const KEPT_ERRORS: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeError {
    /// Every slot is held by a database in use.
    NoRoom,
    ShuttingDown,
    NoSuchDatabase,
    Failed(String),
}

impl fmt::Display for WakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WakeError::NoRoom => {
                f.write_str("every database this host has room for is in use; try again shortly")
            }
            WakeError::ShuttingDown => f.write_str("the server is shutting down"),
            WakeError::NoSuchDatabase => f.write_str("the database has been deleted"),
            WakeError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for WakeError {}

#[derive(Clone, Debug)]
pub enum Phase {
    Waking,
    Awake,
    /// Closing: no new request gets in.
    Sleeping,
    /// Asleep again, or never woken, and then why.
    Gone(Option<WakeError>),
}

enum Command {
    /// Sleep if nothing is in the way; with `force`, whatever is.
    Sleep {
        force: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Kill the worker: the database is being deleted.
    Kill { reply: oneshot::Sender<()> },
}

pub struct Instance {
    pub id: DbId,
    pub engine: Engine,
    gate: Gate,
    phase: watch::Sender<Phase>,
    /// When the last request ended, in milliseconds of the manager's clock.
    last_used: AtomicU64,
    started: Instant,
    clock: Instant,
    commands: mpsc::UnboundedSender<Command>,
    socket: std::sync::OnceLock<std::path::PathBuf>,
    cache_dir: std::sync::OnceLock<std::path::PathBuf>,
    times: std::sync::OnceLock<WakeTimes>,
    replied: AtomicBool,
    /// Chosen to make room, by the wake that is waiting for it.
    evicting: AtomicBool,
}

impl Instance {
    /// Count a request in, or `None` when the database is closing.
    pub fn begin(self: &Arc<Self>) -> Option<Busy> {
        self.gate.begin().then(|| Busy(self.clone()))
    }

    /// A connection to it beside those of its requests, if it is awake.
    pub async fn connect(&self) -> std::io::Result<Option<UnixStream>> {
        match (self.socket.get(), self.gate.read().is_closed()) {
            (Some(socket), false) => UnixStream::connect(socket).await.map(Some),
            _ => Ok(None),
        }
    }

    pub fn phase(&self) -> watch::Receiver<Phase> {
        self.phase.subscribe()
    }

    fn now(&self) -> u64 {
        self.clock.elapsed().as_millis() as u64
    }

    fn idle_for(&self) -> Duration {
        Duration::from_millis(
            self.now()
                .saturating_sub(self.last_used.load(Ordering::Relaxed)),
        )
    }
}

/// A request in flight. The database does not sleep while one is held.
pub struct Busy(Arc<Instance>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.last_used.store(self.0.now(), Ordering::Relaxed);
        self.0.gate.end();
    }
}

/// Where a wake's time went, in milliseconds.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct WakeTimes {
    /// Until there was room and an idle worker was in hand.
    pub handoff_ms: f64,
    /// The worker opening the store, as the gateway saw it.
    pub open_ms: f64,
    /// The first reply's first byte, from when the wake was asked for.
    pub first_reply_ms: f64,
}

#[derive(Default)]
pub struct Counters {
    pub wakes: AtomicU64,
    pub failed_wakes: AtomicU64,
    pub refused_wakes: AtomicU64,
    pub sleeps: AtomicU64,
    pub evictions: AtomicU64,
    pub crashes: AtomicU64,
    pub mongodb_connections: AtomicU64,
    pub postgresql_connections: AtomicU64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Trouble {
    pub database: DbId,
    pub at_ms: i64,
    pub error: String,
}

/// What `GET /v1/databases/{id}` says a database is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Asleep,
    Waking,
    Awake,
}

pub struct Manager {
    pub config: Arc<Config>,
    pub catalogue: Catalogue,
    pub volumes: Volumes,
    pub counters: Counters,
    pools: [Arc<Pool>; 2],
    awake: Mutex<HashMap<DbId, Arc<Instance>>>,
    /// How many connections are logged in to each database that has any,
    /// asleep or not.
    seats: Mutex<HashMap<DbId, usize>>,
    changing: [tokio::sync::Mutex<()>; CHANGES_AT_ONCE],
    /// Those whose history is being deleted.
    cleaning: watch::Sender<HashSet<DbId>>,
    slots: Arc<Semaphore>,
    stopping: AtomicBool,
    clock: Instant,
    wakes: Mutex<VecDeque<WakeTimes>>,
    troubles: Mutex<VecDeque<Trouble>>,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// A connection to an awake database.
pub struct Attached {
    pub instance: Arc<Instance>,
    pub busy: Busy,
    pub stream: UnixStream,
}

/// One connection's place among those one database may have.
pub struct Seat {
    manager: Arc<Manager>,
    database: DbId,
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut seats = locked(&self.manager.seats);
        if let Some(taken) = seats.get_mut(&self.database) {
            *taken -= 1;
            if *taken == 0 {
                seats.remove(&self.database);
            }
        }
    }
}

enum Closing {
    /// With the last segment of its volume.
    Slept(Option<u64>),
    Busy(String),
    Lost(WorkerError),
}

impl Manager {
    pub fn new(config: Arc<Config>, catalogue: Catalogue, volumes: Volumes) -> Arc<Manager> {
        let limits = Limits::new(
            u64::from(config.worker_memory_mb) << 20,
            config.worker_processors,
        );
        let pool = |engine, program: &std::path::Path| {
            Pool::new(
                engine,
                program.to_owned(),
                config.runtime_dir.clone(),
                config.pool_size,
                limits.clone(),
            )
        };
        Arc::new(Manager {
            pools: [
                pool(Engine::Mongodb, &config.mongodb_worker),
                pool(Engine::Postgresql, &config.postgresql_worker),
            ],
            slots: Arc::new(Semaphore::new(config.max_awake)),
            catalogue,
            volumes,
            counters: Counters::default(),
            awake: Mutex::default(),
            seats: Mutex::default(),
            changing: std::array::from_fn(|_| tokio::sync::Mutex::default()),
            cleaning: watch::Sender::default(),
            stopping: AtomicBool::new(false),
            clock: Instant::now(),
            wakes: Mutex::default(),
            troubles: Mutex::default(),
            config,
        })
    }

    pub fn pool(&self, engine: Engine) -> &Arc<Pool> {
        &self.pools[engine as usize]
    }

    pub fn trouble(&self, id: &DbId, error: impl fmt::Display) {
        let error = error.to_string();
        log::error!("database {id}: {error}");
        let mut troubles = locked(&self.troubles);
        if troubles.len() == KEPT_ERRORS {
            troubles.pop_front();
        }
        troubles.push_back(Trouble {
            database: id.clone(),
            at_ms: crate::config::now_ms(),
            error,
        });
    }

    /// A database's record. On a host that took over from another and has yet
    /// to learn of every database, one it does not know is looked for in the
    /// store.
    pub async fn record(&self, id: &DbId) -> Result<Option<Record>, StoreError> {
        // In this order: what is learnt last may be this one.
        let complete = self.catalogue.is_complete();
        if let Some(record) = self.catalogue.get(id)? {
            return Ok(Some(record));
        }
        if complete {
            return Ok(None);
        }
        if let Some(record) = self.volumes.get(id).await? {
            self.catalogue
                .learn(vec![record], self.history_due())
                .await?;
        }
        Ok(self.catalogue.get(id)?)
    }

    /// Held while a database's record is read, changed and stored again, so
    /// that of two changes neither undoes the other.
    pub async fn changing(&self, id: &DbId) -> tokio::sync::MutexGuard<'_, ()> {
        let sum: usize = id.as_str().bytes().map(usize::from).sum();
        self.changing[sum % CHANGES_AT_ONCE].lock().await
    }

    /// A place for one more connection to a database, or `None` when it has
    /// as many as it may.
    pub fn seat(self: &Arc<Self>, id: &DbId) -> Option<Seat> {
        let mut seats = locked(&self.seats);
        let taken = seats.entry(id.clone()).or_default();
        if *taken >= self.config.max_connections {
            return None;
        }
        *taken += 1;
        Some(Seat {
            manager: self.clone(),
            database: id.clone(),
        })
    }

    /// The connections logged in to a database.
    pub fn seated(&self, id: &DbId) -> usize {
        locked(&self.seats).get(id).copied().unwrap_or(0)
    }

    pub fn last_trouble(&self, id: &DbId) -> Option<Trouble> {
        locked(&self.troubles)
            .iter()
            .rev()
            .find(|t| t.database == *id)
            .cloned()
    }

    pub fn state(&self, id: &DbId) -> State {
        match self.find(id).map(|i| i.phase.borrow().clone()) {
            None | Some(Phase::Gone(_)) => State::Asleep,
            Some(Phase::Waking) => State::Waking,
            Some(Phase::Awake | Phase::Sleeping) => State::Awake,
        }
    }

    pub fn find(&self, id: &DbId) -> Option<Arc<Instance>> {
        locked(&self.awake).get(id).cloned()
    }

    /// How many databases hold a slot, and how many of those are still waking.
    pub fn awake_and_waking(&self) -> (usize, usize) {
        let awake = locked(&self.awake);
        let waking = awake
            .values()
            .filter(|i| matches!(*i.phase.borrow(), Phase::Waking))
            .count();
        (awake.len() - waking, waking)
    }

    /// The most recent wakes, oldest first.
    pub fn recent_wakes(&self) -> Vec<WakeTimes> {
        locked(&self.wakes).iter().copied().collect()
    }

    /// The first reply after a wake has reached the gateway.
    pub fn replied(&self, instance: &Instance) {
        if instance.replied.load(Ordering::Relaxed)
            || instance.replied.swap(true, Ordering::Relaxed)
        {
            return;
        }
        let Some(times) = instance.times.get() else {
            return;
        };
        let mut wakes = locked(&self.wakes);
        if wakes.len() == KEPT_WAKES {
            wakes.pop_front();
        }
        wakes.push_back(WakeTimes {
            first_reply_ms: ms(instance.started.elapsed()),
            ..*times
        });
    }

    /// The database, awake, waking it if it sleeps. However many ask at once,
    /// there is one wake, and it goes on if they all give up.
    pub async fn acquire(
        self: &Arc<Self>,
        id: &DbId,
        engine: Engine,
    ) -> Result<Arc<Instance>, WakeError> {
        loop {
            let (instance, commands) = {
                let mut awake = locked(&self.awake);
                if self.stopping.load(Ordering::SeqCst) {
                    return Err(WakeError::ShuttingDown);
                }
                match awake.get(id) {
                    Some(instance) => (instance.clone(), None),
                    None => {
                        let (commands, orders) = mpsc::unbounded_channel();
                        let instance = Arc::new(Instance {
                            id: id.clone(),
                            engine,
                            gate: Gate::default(),
                            phase: watch::Sender::new(Phase::Waking),
                            last_used: AtomicU64::new(self.clock.elapsed().as_millis() as u64),
                            started: Instant::now(),
                            clock: self.clock,
                            commands,
                            socket: Default::default(),
                            cache_dir: Default::default(),
                            times: Default::default(),
                            replied: AtomicBool::new(false),
                            evicting: AtomicBool::new(false),
                        });
                        awake.insert(id.clone(), instance.clone());
                        (instance, Some(orders))
                    }
                }
            };
            if let Some(orders) = commands {
                tokio::spawn(self.clone().run(instance.clone(), orders));
            }
            let mut phase = instance.phase();
            let settled = phase
                .wait_for(|p| matches!(p, Phase::Awake | Phase::Gone(_)))
                .await
                .map(|p| p.clone());
            match settled {
                Ok(Phase::Gone(Some(error))) => return Err(error),
                // It was going to sleep. Wake it again.
                Ok(Phase::Gone(None)) => {}
                Ok(_) => return Ok(instance),
                // Its sender is in `instance`, which is held here.
                Err(_) => unreachable!("an instance outlives those waiting on it"),
            }
        }
    }

    /// Wake the database, count a request in, and connect to it.
    pub async fn attach(
        self: &Arc<Self>,
        id: &DbId,
        engine: Engine,
    ) -> Result<Attached, WakeError> {
        let started = Instant::now();
        loop {
            let instance = self.acquire(id, engine).await?;
            let Some(busy) = instance.begin() else {
                // Closed between the two: it is on its way out.
                self.settle_closed(&instance).await;
                continue;
            };
            let socket = instance.socket.get().ok_or_else(|| {
                WakeError::Failed("the database is awake and has no address".into())
            })?;
            let error = loop {
                match UnixStream::connect(socket).await {
                    Ok(stream) => {
                        return Ok(Attached {
                            instance,
                            busy,
                            stream,
                        })
                    }
                    // A Unix socket whose queue of connections is full says
                    // so at once, where TCP would wait.
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && started.elapsed() < CONNECT_TIMEOUT =>
                    {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    Err(e) => break e,
                }
            };
            drop(busy);
            if started.elapsed() > CONNECT_TIMEOUT {
                let message = format!("no connection to its worker: {error}");
                self.trouble(id, &message);
                return Err(WakeError::Failed(message));
            }
            // The worker is gone and its supervisor is about to see it.
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    async fn settle_closed(&self, instance: &Instance) {
        // An error is the sender's going away, which is as settled.
        let _ = instance
            .phase()
            .wait_for(|p| matches!(p, Phase::Gone(_)))
            .await;
    }

    /// One waking of one database, from the request for it to its sleep.
    async fn run(
        self: Arc<Self>,
        instance: Arc<Instance>,
        mut orders: mpsc::UnboundedReceiver<Command>,
    ) {
        let woken = self.wake(&instance).await;
        self.pool(instance.engine).refill();
        let (mut worker, slot) = match woken {
            Ok(woken) => woken,
            Err(error) => {
                let counter = match error {
                    WakeError::NoRoom => &self.counters.refused_wakes,
                    _ => &self.counters.failed_wakes,
                };
                counter.fetch_add(1, Ordering::Relaxed);
                self.trouble(&instance.id, format!("not woken: {error}"));
                self.gone(&instance, Some(error));
                return;
            }
        };
        instance.last_used.store(instance.now(), Ordering::Relaxed);
        instance.phase.send_replace(Phase::Awake);

        let limit = self.config.idle;
        let mut due = tokio::time::Instant::now() + limit;
        let mut look = tokio::time::interval(DISK_LOOK);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let ended = loop {
            tokio::select! {
                biased;
                why = worker.unasked() => break Closing::Lost(why),
                order = orders.recv() => match order {
                    Some(Command::Sleep { force, reply }) => {
                        let outcome = self.close(&instance, &mut worker, force).await;
                        let said = match &outcome {
                            Closing::Slept(_) => Ok(()),
                            Closing::Busy(why) => Err(why.clone()),
                            Closing::Lost(e) => Err(e.to_string()),
                        };
                        instance.evicting.store(false, Ordering::Release);
                        if let Closing::Busy(_) = outcome {
                            // The asker may have gone; that changes nothing.
                            let _ = reply.send(said);
                            continue;
                        }
                        self.end(&instance, worker, outcome, slot).await;
                        let _ = reply.send(said);
                        return;
                    }
                    Some(Command::Kill { reply }) => {
                        instance.gate.close();
                        instance.phase.send_replace(Phase::Sleeping);
                        if let Err(e) = worker.kill().await {
                            self.trouble(&instance.id, format!("its worker could not be killed: {e}"));
                        }
                        drop(slot);
                        self.gone(&instance, None);
                        let _ = reply.send(());
                        return;
                    }
                    None => unreachable!("the instance holds the sender"),
                },
                _ = look.tick() => {
                    if let Some(why) = self.too_much_disk(&instance, &worker).await {
                        break Closing::Lost(WorkerError::Greedy(why));
                    }
                }
                () = tokio::time::sleep_until(due) => {
                    let (now, idle) = (tokio::time::Instant::now(), instance.idle_for());
                    if idle < limit {
                        due = now + (limit - idle);
                        continue;
                    }
                    match self.close(&instance, &mut worker, false).await {
                        Closing::Busy(_) => due = now + BUSY_RECHECK.min(limit),
                        ended => break ended,
                    }
                }
            }
        };
        self.end(&instance, worker, ended, slot).await;
    }

    async fn end(
        &self,
        instance: &Arc<Instance>,
        mut worker: Worker,
        how: Closing,
        slot: OwnedSemaphorePermit,
    ) {
        match how {
            Closing::Slept(head) => {
                self.counters.sleeps.fetch_add(1, Ordering::Relaxed);
                if let Some(head) = head {
                    if let Err(e) = self.catalogue.set_head(&instance.id, head).await {
                        self.trouble(&instance.id, e);
                    }
                }
                // The store is closed, so another worker may open it now.
                self.gone(instance, None);
                match worker.wait_or_kill(EXIT_TIMEOUT).await {
                    Ok(status) if status.success() => {}
                    Ok(status) => self.trouble(
                        &instance.id,
                        format!("its worker slept and then exited with {status}"),
                    ),
                    Err(e) => {
                        self.trouble(&instance.id, format!("its worker's exit is unknown: {e}"))
                    }
                }
            }
            Closing::Lost(error) => {
                self.counters.crashes.fetch_add(1, Ordering::Relaxed);
                instance.gate.close();
                let status = match worker.exited() {
                    Ok(Some(status)) => format!(" ({status})"),
                    _ => String::new(),
                };
                self.trouble(&instance.id, format!("{error}{status}"));
                // It must not write to the volume once another may open it.
                match worker.kill().await {
                    Ok(status) => {
                        log::info!("database {}: its worker ended with {status}", instance.id)
                    }
                    Err(e) => {
                        self.trouble(&instance.id, format!("its worker could not be killed: {e}"))
                    }
                }
                self.gone(instance, None);
            }
            Closing::Busy(_) => unreachable!("a busy database does not end"),
        }
        // The process and its memory are gone: another may have the slot.
        drop(slot);
    }

    /// Why its worker must be stopped, if it has filled more of this host's
    /// disk than one database may: every other one is on the same disk.
    async fn too_much_disk(&self, instance: &Instance, worker: &Worker) -> Option<String> {
        let pid = worker.pid()?;
        let dirs = [worker.dir().to_owned(), instance.cache_dir.get()?.clone()];
        let most = self.config.worker_disk_mb;
        let used =
            tokio::task::spawn_blocking(move || secantus_volume::disk::used_by(pid, &dirs)).await;
        match used {
            Ok(Ok(used)) if used >> 20 > u64::from(most) => Some(format!(
                "it had {} MB on this host's disk, and --worker-disk-mb is {most}",
                used >> 20
            )),
            Ok(Ok(_)) => None,
            Ok(Err(e)) => {
                log::warn!("database {}: what it has on disk: {e}", instance.id);
                None
            }
            Err(e) => {
                log::error!("database {}: what it has on disk: {e}", instance.id);
                None
            }
        }
    }

    /// When history that begins now may go.
    pub fn history_due(&self) -> u64 {
        self.in_ms(self.config.keep_history)
    }

    fn in_ms(&self, later: Duration) -> u64 {
        u64::try_from(crate::config::now_ms()).unwrap_or(0) + later.as_millis() as u64
    }

    /// Give up the history of every database once it is older than is kept,
    /// whether the database sleeps or not. Never returns.
    pub async fn clean(self: Arc<Self>) {
        let mut at_work = tokio::task::JoinSet::new();
        loop {
            if let Err(e) = self.catalogue.settle().await {
                log::error!("when history is due is not on the disk: {e}");
            }
            let now = self.in_ms(Duration::ZERO);
            let due = match self.catalogue.due(now, 2 * CLEANED_AT_ONCE) {
                Ok(due) => due,
                Err(e) => {
                    log::error!("whose history is to be deleted: {e}");
                    Vec::new()
                }
            };
            for id in due {
                if at_work.len() < CLEANED_AT_ONCE && !self.cleaning.borrow().contains(&id) {
                    self.cleaning.send_modify(|all| {
                        all.insert(id.clone());
                    });
                    at_work.spawn(self.clone().clean_one(id));
                }
            }
            tokio::select! {
                Some(ended) = at_work.join_next() => {
                    if let Err(e) = ended {
                        log::error!("deleting old history failed: {e}");
                    }
                }
                _ = tokio::time::sleep(CLEAN_LOOK) => {}
            }
        }
    }

    async fn clean_one(self: Arc<Self>, id: DbId) {
        /// Says that the work on a database is over however it ends.
        struct Over<'a>(&'a Manager, &'a DbId);
        impl Drop for Over<'_> {
            fn drop(&mut self) {
                self.0.cleaning.send_modify(|all| {
                    all.remove(self.1);
                });
            }
        }
        let _over = Over(&self, &id);
        if let Err(e) = self.try_clean(&id).await {
            log::error!("database {id}: its old history is not deleted: {e}");
            tokio::time::sleep(CLEAN_LOOK).await;
        }
    }

    async fn try_clean(&self, id: &DbId) -> Result<(), StoreError> {
        let keep = self.config.keep_history;
        // Set before anything can fail, and before looking whether it is
        // awake: a wake from here on says that there may be more.
        let next = self.in_ms((keep / 8).max(CLEAN_LEAST));
        self.catalogue.put_off(id, next).await?;
        let awake = self.find(id).is_some();
        let Some(record) = self.catalogue.get(id)?.filter(|r| !r.deleting) else {
            return Ok(());
        };
        let until = self
            .in_ms(Duration::ZERO)
            .saturating_sub(keep.as_millis() as u64);
        let done = self.volumes.clean(&record.volume, until).await?;
        if done.removed > 0 {
            log::info!(
                "database {id}: {} objects of old history deleted",
                done.removed
            );
        }
        if !awake && !done.more {
            self.catalogue.no_history(id).await?;
        }
        Ok(())
    }

    /// Wait until nothing is deleting the history of `id`. No one begins to
    /// once its record says that it is being deleted.
    pub async fn cleaned(&self, id: &DbId) {
        // An error says that the sender is gone, which this has.
        let _ = self
            .cleaning
            .subscribe()
            .wait_for(|all| !all.contains(id))
            .await;
    }

    fn gone(&self, instance: &Instance, error: Option<WakeError>) {
        instance.gate.close();
        locked(&self.awake).remove(&instance.id);
        instance.phase.send_replace(Phase::Gone(error));
    }

    async fn wake(
        self: &Arc<Self>,
        instance: &Instance,
    ) -> Result<(Worker, OwnedSemaphorePermit), WakeError> {
        let id = &instance.id;
        let started = instance.started;
        let record = self
            .catalogue
            .get(id)
            .map_err(|e| WakeError::Failed(e.to_string()))?
            .filter(|r| !r.deleting && r.engine == instance.engine)
            .ok_or(WakeError::NoSuchDatabase)?;
        let slot = self.slot().await?;
        let failed = |e: WorkerError| WakeError::Failed(e.to_string());
        let cache_dir = self.config.cache_dir.join(&record.volume);
        let mut again = true;
        let (worker, socket, handoff, reply) = loop {
            let mut worker = self.pool(instance.engine).take().await.map_err(failed)?;
            let handoff = started.elapsed();
            let socket = worker.socket();
            let head = self
                .catalogue
                .take_head(id)
                .await
                .map_err(|e| WakeError::Failed(e.to_string()))?;
            let store = worker
                .serve(&self.volumes, &record.volume)
                .map_err(|e| WakeError::Failed(format!("serving its volume: {e}")))?;
            let reply = worker
                .call(
                    &Request::Open {
                        database: id.as_str(),
                        store: &store,
                        volume: &record.volume,
                        cache_dir: &cache_dir,
                        listen: &socket,
                        cache_mb: self.config.cache_mb,
                        memory_mb: self.config.worker_memory_mb,
                        disk_mb: self.config.worker_disk_mb,
                        head,
                    },
                    self.config.open_timeout,
                )
                .await;
            let e = match reply {
                Ok(reply) => break (worker, socket, handoff, reply),
                Err(e) => e,
            };
            // Not left to finish by itself: it may hold the volume.
            if let Err(e) = worker.kill().await {
                self.trouble(id, format!("its worker could not be killed: {e}"));
                return Err(WakeError::Failed(e.to_string()));
            }
            // One that died without a word says nothing about the database;
            // another may open it.
            if !(matches!(e, WorkerError::Died) && std::mem::take(&mut again)) {
                return Err(failed(e));
            }
            log::warn!("database {id}: {e} while opening it; opening it with another");
        };
        let total = started.elapsed();
        let times = WakeTimes {
            handoff_ms: ms(handoff),
            open_ms: ms(total - handoff),
            first_reply_ms: 0.0,
        };
        instance.socket.set(socket).expect("set once");
        instance.cache_dir.set(cache_dir).expect("set once");
        instance.times.set(times).expect("set once");
        self.counters.wakes.fetch_add(1, Ordering::Relaxed);
        log::info!(
            "database {id} awake in {:.1} ms: worker in hand at {:.1}, open took {:.1} ({:.1} by its own clock)",
            ms(total),
            times.handoff_ms,
            times.open_ms,
            reply.ms.unwrap_or(f64::NAN),
        );
        let (catalogue, id) = (self.catalogue.clone(), id.clone());
        let us = total.as_micros() as u64;
        let due = self.history_due();
        tokio::spawn(async move {
            if let Err(e) = catalogue.woken(&id, due).await {
                log::error!("database {id}: when to delete its history is not recorded: {e}");
            }
            if let Err(e) = catalogue.set_last_wake(&id, us).await {
                log::error!("database {id}: its wake time is not recorded: {e}");
            }
        });
        Ok((worker, slot))
    }

    /// Room for one more awake database, putting the one idle longest to
    /// sleep if there is none.
    async fn slot(self: &Arc<Self>) -> Result<OwnedSemaphorePermit, WakeError> {
        let closed = |_| WakeError::ShuttingDown;
        let mut queued = std::pin::pin!(self.slots.clone().acquire_owned());
        // Takes a free slot, or a place in the queue for one.
        tokio::select! {
            biased;
            slot = &mut queued => return slot.map_err(closed),
            () = std::future::ready(()) => {}
        }
        loop {
            let wait = match self.evict_one().await {
                // Its slot is somebody's once its process is gone, first come
                // first served: this wake's, or that of one asked for
                // earlier, which has put another to sleep for this one.
                Evicted::Slept => {
                    self.counters.evictions.fetch_add(1, Ordering::Relaxed);
                    ROOM_TIMEOUT
                }
                Evicted::OthersClosing => OTHERS_RECHECK,
                Evicted::AllBusy => return Err(WakeError::NoRoom),
            };
            tokio::select! {
                slot = &mut queued => return slot.map_err(closed),
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn evict_one(&self) -> Evicted {
        let mut others_closing = false;
        let mut idle: Vec<Arc<Instance>> = Vec::new();
        for instance in locked(&self.awake).values() {
            let phase = instance.phase.borrow().clone();
            match phase {
                Phase::Awake if instance.evicting.load(Ordering::Acquire) => others_closing = true,
                Phase::Awake if instance.gate.read().active() == 0 => idle.push(instance.clone()),
                Phase::Sleeping => others_closing = true,
                _ => {}
            }
        }
        idle.sort_by_key(|i| i.last_used.load(Ordering::Relaxed));
        for victim in idle {
            if victim.evicting.swap(true, Ordering::AcqRel) {
                others_closing = true;
                continue;
            }
            if self.order_sleep(&victim, false).await.is_ok() {
                return Evicted::Slept;
            }
        }
        if others_closing {
            Evicted::OthersClosing
        } else {
            Evicted::AllBusy
        }
    }

    async fn order_sleep(&self, instance: &Instance, force: bool) -> Result<(), String> {
        let (reply, answer) = oneshot::channel();
        // A supervisor that has ended drops the order unanswered: the
        // database is asleep, which is what was asked for.
        if instance
            .commands
            .send(Command::Sleep { force, reply })
            .is_err()
        {
            return Ok(());
        }
        answer.await.unwrap_or(Ok(()))
    }

    /// Put a database to sleep now. `Err` says what keeps it awake.
    pub async fn sleep(&self, id: &DbId) -> Result<(), String> {
        match self.find(id) {
            Some(instance) => self.order_sleep(&instance, false).await,
            None => Ok(()),
        }
    }

    /// Stop a database that is being deleted, whatever it is doing.
    pub async fn kill(&self, id: &DbId) {
        let Some(instance) = self.find(id) else {
            return;
        };
        let (reply, answer) = oneshot::channel();
        if instance.commands.send(Command::Kill { reply }).is_ok() {
            // Unanswered means it ended by itself first.
            let _ = answer.await;
        }
    }

    /// Close the gate if nothing is in the way, then the store.
    async fn close(&self, instance: &Instance, worker: &mut Worker, force: bool) -> Closing {
        if force {
            instance.gate.close();
            let deadline = Instant::now() + self.config.shutdown_grace;
            while instance.gate.read().active() > 0 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } else {
            let seen = instance.gate.read();
            if seen.active() > 0 {
                return Closing::Busy(format!("{} requests in flight", seen.active()));
            }
            let status = match worker.call(&Request::Status, STATUS_TIMEOUT).await {
                Ok(status) => status,
                Err(e) => return Closing::Lost(e),
            };
            if status.cursors > 0 || status.transactions > 0 {
                return Closing::Busy(format!(
                    "{} open cursors and {} open transactions",
                    status.cursors, status.transactions
                ));
            }
            if !instance.gate.try_close(seen) {
                return Closing::Busy("a request has just arrived".into());
            }
        }
        instance.phase.send_replace(Phase::Sleeping);
        match worker
            .call(&Request::Sleep, self.config.sleep_timeout)
            .await
        {
            Ok(reply) => Closing::Slept(reply.head),
            Err(e) => Closing::Lost(e),
        }
    }

    /// Put every database to sleep and stop every worker. Nothing wakes from
    /// here on.
    pub async fn shutdown(self: &Arc<Self>) {
        let all: Vec<Arc<Instance>> = {
            let awake = locked(&self.awake);
            self.stopping.store(true, Ordering::SeqCst);
            awake.values().cloned().collect()
        };
        self.slots.close();
        let mut closing = tokio::task::JoinSet::new();
        for instance in all {
            let manager = self.clone();
            closing.spawn(async move {
                if let Err(e) = manager.order_sleep(&instance, true).await {
                    log::error!("database {}: not closed cleanly: {e}", instance.id);
                }
            });
        }
        for pool in &self.pools {
            for worker in pool.drain().await {
                closing.spawn(async move {
                    // It has opened nothing.
                    if let Err(e) = worker.kill().await {
                        log::error!("an idle worker could not be stopped: {e}");
                    }
                });
            }
        }
        while let Some(done) = closing.join_next().await {
            if let Err(e) = done {
                log::error!("a shutdown task failed: {e}");
            }
        }
    }
}

enum Evicted {
    Slept,
    /// None could be, but another is already on its way.
    OthersClosing,
    AllBusy,
}
