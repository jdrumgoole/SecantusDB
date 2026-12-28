//! Workers started before anybody needs them. Starting a program and linking
//! its libraries costs milliseconds that a wake should not pay, so a few idle
//! workers per engine wait to be told which database to be.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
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
    idle: Mutex<VecDeque<Worker>>,
    refill: Notify,
    made: AtomicU64,
    /// Workers started because the pool was empty: a wake waited for each.
    cold_starts: AtomicU64,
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
            idle: Mutex::default(),
            refill: Notify::new(),
            made: AtomicU64::new(0),
            cold_starts: AtomicU64::new(0),
        })
    }

    /// Keep the pool full until the task running this is dropped.
    pub async fn keep_full(self: Arc<Self>) {
        loop {
            self.drop_the_dead();
            while locked(&self.idle).len() < self.size {
                match self.start().await {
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

    /// Start one and wait until it answers, whatever it answers: it has
    /// finished starting.
    async fn start(&self) -> Result<Worker, WorkerError> {
        let n = self.made.fetch_add(1, Ordering::Relaxed);
        let dir = self
            .runtime_dir
            .join(format!("{}{n}", &self.engine.name()[..1]));
        let mut worker = Worker::spawn(&self.program, dir, &self.limits)?;
        match worker.call(&Request::Status, START_TIMEOUT).await {
            Ok(_) | Err(WorkerError::Refused { .. }) => Ok(worker),
            Err(e) => Err(e),
        }
    }

    /// An idle worker, or a new one when there is none.
    pub async fn take(&self) -> Result<Worker, WorkerError> {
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
        self.start().await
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

    /// Every idle worker, for shutdown.
    pub fn drain(&self) -> Vec<Worker> {
        locked(&self.idle).drain(..).collect()
    }
}
