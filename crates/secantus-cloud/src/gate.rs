//! The count of requests in flight on one awake database, and the one step
//! that closes it for sleep.
//!
//! A database may sleep only if nothing is in flight *and nothing was* since
//! its worker said it holds no cursor and no transaction: a request that ran
//! in between may have opened one. So the word counts both the requests in
//! flight and every request ever begun, and closing is one compare-exchange
//! against the word read before the worker was asked.

use std::sync::atomic::{AtomicU64, Ordering};

/// Requests in flight: the low 20 bits.
const ACTIVE: u64 = (1 << 20) - 1;
const CLOSED: u64 = 1 << 20;
/// One more request begun. The top bits, so that wrapping harms nothing.
const BEGUN: u64 = 1 << 21;

#[derive(Default)]
pub struct Gate(AtomicU64);

/// A reading of the gate, to close it against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading(u64);

impl Reading {
    pub fn active(self) -> u64 {
        self.0 & ACTIVE
    }

    pub fn is_closed(self) -> bool {
        self.0 & CLOSED != 0
    }
}

impl Gate {
    /// Count a request in. False when the gate is closed: the database is on
    /// its way to sleep and the caller must wake it again.
    #[must_use]
    pub fn begin(&self) -> bool {
        if self.0.fetch_add(BEGUN + 1, Ordering::AcqRel) & CLOSED != 0 {
            self.0.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    pub fn end(&self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }

    pub fn read(&self) -> Reading {
        Reading(self.0.load(Ordering::Acquire))
    }

    /// Close, if nothing is in flight and nothing has begun since `seen`.
    pub fn try_close(&self, seen: Reading) -> bool {
        seen.active() == 0
            && !seen.is_closed()
            && self
                .0
                .compare_exchange(seen.0, seen.0 | CLOSED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    /// Close whatever is in flight.
    pub fn close(&self) {
        self.0.fetch_or(CLOSED, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closes_only_when_nothing_ran_since_the_reading() {
        let gate = Gate::default();
        assert!(gate.begin());
        assert!(!gate.try_close(gate.read()), "one is in flight");
        gate.end();
        let seen = gate.read();
        // A whole request between the reading and the close.
        assert!(gate.begin());
        gate.end();
        assert!(!gate.try_close(seen));
        assert!(gate.try_close(gate.read()));
        assert!(!gate.begin());
        assert_eq!(gate.read().active(), 0);
        assert!(!gate.try_close(gate.read()), "closed once");
    }

    #[test]
    fn no_request_is_counted_in_once_it_is_closed() {
        let gate = std::sync::Arc::new(Gate::default());
        let inside = std::sync::Arc::new(AtomicU64::new(0));
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (gate, inside, closed) = (gate.clone(), inside.clone(), closed.clone());
                std::thread::spawn(move || {
                    while gate.begin() {
                        inside.fetch_add(1, Ordering::SeqCst);
                        assert!(!closed.load(Ordering::SeqCst), "in after the close");
                        inside.fetch_sub(1, Ordering::SeqCst);
                        gate.end();
                    }
                })
            })
            .collect();
        while !gate.try_close(gate.read()) {}
        assert_eq!(inside.load(Ordering::SeqCst), 0);
        closed.store(true, Ordering::SeqCst);
        for t in threads {
            t.join().unwrap();
        }
    }
}
