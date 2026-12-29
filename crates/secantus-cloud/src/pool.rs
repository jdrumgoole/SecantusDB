//! Workers started before anybody needs them. Starting a program and linking
//! its libraries costs milliseconds that a wake should not pay, and getting a
//! server ready to be told which database to be costs most of a second. So
//! that is done once per engine, in a worker that is never given a database,
//! and the others are copies of it. A few idle ones wait to be asked for.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

use crate::catalogue::Engine;
use crate::limits::Limits;
use crate::worker::{Request, Worker, WorkerError};

/// How long a new worker has to answer its first `status`.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Between attempts to start a program that does not start.
const RETRY: Duration = Duration::from_secs(1);

pub struct Pool {
    engine: Engine,
    program: PathBuf,
    runtime_dir: PathBuf,
    size: usize,
    limits: Arc<Limits>,
    /// The worker the others are copied from, once there is one.
    first: tokio::sync::Mutex<Option<Worker>>,
    idle: Mutex<VecDeque<Worker>>,
    refill: Notify,
    made: AtomicU64,
    /// Workers started because the pool was empty: a wake waited for each.
    cold_starts: AtomicU64,
    /// Nothing is started any more.
    stopped: AtomicBool,
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Pool {
    pub fn new(
        engine: Engine,
        program: PathBuf,
        runtime_dir: PathBuf,
        size: usize,
        limits: Arc<Limits>,
    ) -> Arc<Pool> {
        Arc::new(Pool {
            engine,
            program,
            runtime_dir,
            size,
            limits,
            first: tokio::sync::Mutex::default(),
            idle: Mutex::default(),
            refill: Notify::new(),
            made: AtomicU64::new(0),
            cold_starts: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
        })
    }

    /// Keep the pool full until the task running this is dropped.
    pub async fn keep_full(self: Arc<Self>) {
        loop {
            self.drop_the_dead();
            while locked(&self.idle).len() < self.size {
                match self.make().await {
                    Ok(worker) => locked(&self.idle).push_back(worker),
                    Err(e) => {
                        log::error!("{} worker: {e}", self.engine.name());
                        tokio::time::sleep(RETRY).await;
                    }
                }
            }
            tokio::select! {
                () = self.refill.notified() => {}
                () = tokio::time::sleep(RETRY) => {}
            }
        }
    }

    fn drop_the_dead(&self) {
        locked(&self.idle).retain_mut(|w| match w.exited() {
            Ok(None) => true,
            Ok(Some(status)) => {
                log::error!("an idle {} worker exited with {status}", self.engine.name());
                false
            }
            Err(e) => {
                log::error!("cannot tell whether an idle worker runs: {e}");
                false
            }
        });
    }

    fn dir(&self) -> PathBuf {
        let n = self.made.fetch_add(1, Ordering::Relaxed);
        self.runtime_dir
            .join(format!("{}{n}", &self.engine.name()[..1]))
    }

    /// One more worker. Done to its end whether or not anybody still waits
    /// for it, so that the next asker of the first one hears its own answer.
    #[cfg(target_os = "linux")]
    async fn make(self: &Arc<Self>) -> Result<Worker, WorkerError> {
        let pool = self.clone();
        let made = tokio::spawn(async move {
            let mut first = pool.first.lock().await;
            if pool.stopped.load(Ordering::SeqCst) {
                return Err(WorkerError::Spawn("the server is stopping".into()));
            }
            if let Some(worker) = &mut *first {
                match worker.copy(pool.dir(), &pool.limits, START_TIMEOUT).await {
                    Ok(copy) => return Ok(copy),
                    // It may have ended, for want of memory say.
                    Err(e) => log::error!("copying a {} worker: {e}", pool.engine.name()),
                }
                *first = None;
            }
            first
                .insert(pool.start().await?)
                .copy(pool.dir(), &pool.limits, START_TIMEOUT)
                .await
        });
        made.await
            .unwrap_or_else(|e| Err(WorkerError::Spawn(e.to_string())))
    }

    #[cfg(not(target_os = "linux"))]
    async fn make(self: &Arc<Self>) -> Result<Worker, WorkerError> {
        self.start().await
    }

    /// Start one and wait until it answers, whatever it answers: it has
    /// finished starting.
    async fn start(&self) -> Result<Worker, WorkerError> {
        let mut worker = Worker::spawn(&self.program, self.dir(), &self.limits)?;
        match worker.call(&Request::Status, START_TIMEOUT).await {
            Ok(_) | Err(WorkerError::Refused { .. }) => Ok(worker),
            Err(e) => Err(e),
        }
    }

    /// An idle worker, or a new one when there is none.
    pub async fn take(self: &Arc<Self>) -> Result<Worker, WorkerError> {
        loop {
            let Some(mut worker) = locked(&self.idle).pop_front() else {
                break;
            };
            if let Ok(None) = worker.exited() {
                return Ok(worker);
            }
        }
        if self.size > 0 {
            self.cold_starts.fetch_add(1, Ordering::Relaxed);
        }
        match self.make().await {
            // It, or the one it is a copy of, was killed: the next need not be.
            Err(e @ WorkerError::Died) => {
                log::warn!("{} worker: {e}; starting another", self.engine.name());
                self.make().await
            }
            made => made,
        }
    }

    /// Replace what was taken. Asked for once the wake it was taken for is
    /// over, so the two do not compete for the processor.
    pub fn refill(&self) {
        self.refill.notify_one();
    }

    pub fn idle(&self) -> usize {
        locked(&self.idle).len()
    }

    pub fn cold_starts(&self) -> u64 {
        self.cold_starts.load(Ordering::Relaxed)
    }

    /// Every worker without a database, for shutdown. No more are made.
    pub async fn drain(&self) -> Vec<Worker> {
        // Before the lock: whoever waits for it behind this finds none to
        // copy, and would start one nobody stops.
        self.stopped.store(true, Ordering::SeqCst);
        let first = self.first.lock().await.take();
        first
            .into_iter()
            .chain(locked(&self.idle).drain(..))
            .collect()
    }
}
