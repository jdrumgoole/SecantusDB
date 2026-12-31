//! A test tool: how databases behave over a store that is far away, measured
//! on one machine. Off unless `SECANTUS_CLOUD_STORE_DELAY_MS` is set.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use secantus_volume::{Created, ObjectStore, Result};

/// `write,read` or `write,read,jitter`, in milliseconds: how long the store
/// takes to answer at least, and by how much, up or down and evenly spread,
/// that varies.
const DELAY: &str = "SECANTUS_CLOUD_STORE_DELAY_MS";

pub struct SlowStore {
    inner: Arc<dyn ObjectStore>,
    write: Duration,
    read: Duration,
    jitter: Duration,
    pub counts: Arc<Counts>,
}

/// What was asked of the store.
#[derive(Default, serde::Serialize)]
pub struct Counts {
    pub puts: AtomicU64,
    pub put_bytes: AtomicU64,
    pub reads: AtomicU64,
    pub deletes: AtomicU64,
}

impl SlowStore {
    /// `None` if nobody asked for one.
    pub fn around(inner: &Arc<dyn ObjectStore>) -> std::result::Result<Option<SlowStore>, String> {
        let Ok(delay) = std::env::var(DELAY) else {
            return Ok(None);
        };
        let ms: Option<Vec<Duration>> = delay
            .split(',')
            .map(|s| s.trim().parse().map(Duration::from_millis).ok())
            .collect();
        let (write, read, jitter) = match ms.as_deref() {
            Some([write, read]) => (*write, *read, Duration::ZERO),
            Some([write, read, jitter]) => (*write, *read, *jitter),
            _ => {
                return Err(format!(
                    "{DELAY} is two numbers or three, as in 30,15 or 100,50,40, not {delay:?}"
                ))
            }
        };
        log::warn!(
            "{DELAY}: every request to the store takes at least {write:?} or {read:?}, \
             give or take {jitter:?}"
        );
        Ok(Some(SlowStore {
            inner: inner.clone(),
            write,
            read,
            jitter,
            counts: Arc::default(),
        }))
    }

    fn after<T>(&self, delay: Duration, f: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let vary = self.jitter.mul_f64(rand::random_range(0.0..=2.0));
        let delay = (delay + vary).saturating_sub(self.jitter);
        // Half of it on the way there, the rest on the way back.
        std::thread::sleep(delay / 2);
        let out = f();
        std::thread::sleep(delay.saturating_sub(started.elapsed()));
        out
    }

    fn putting<T>(&self, data: &[u8], f: impl FnOnce() -> T) -> T {
        self.counts.puts.fetch_add(1, Ordering::Relaxed);
        let bytes = data.len() as u64;
        self.counts.put_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.after(self.write, f)
    }

    fn reading<T>(&self, f: impl FnOnce() -> T) -> T {
        self.counts.reads.fetch_add(1, Ordering::Relaxed);
        self.after(self.read, f)
    }
}

impl ObjectStore for SlowStore {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        self.putting(data, || self.inner.create(key, data))
    }
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.putting(data, || self.inner.put(key, data))
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.reading(|| self.inner.get(key))
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.reading(|| self.inner.get_range(key, offset, len))
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        self.reading(|| self.inner.list(prefix, after, limit))
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.counts.deletes.fetch_add(1, Ordering::Relaxed);
        self.after(self.write, || self.inner.delete(key))
    }
}
