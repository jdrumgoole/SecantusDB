//! What stays in memory of a series whose collection was dropped.

use std::sync::atomic::Ordering::Relaxed;

use super::counters::Tally;
use super::held::{Group, Series};
use super::ledger::{Ledger, Tables};
use super::memory;
use super::note_tree::place_of;

/// The idle bucket of a series, or the notes of a group of series.
#[derive(Default)]
pub struct Remains {
    bucket: Option<Bucket>,
    group: u64,
    /// The lowest times of the notes.
    notes: Vec<i64>,
}

struct Bucket {
    era: u64,
    bytes: i64,
    /// The bytes of the series when it holds no other one.
    last_of_series: Option<i64>,
}

impl Remains {
    pub fn of_bucket(series: &Series, at: usize) -> Remains {
        let is_last = series.held.len() == 1;
        Remains {
            bucket: Some(Bucket {
                era: series.held[at].era,
                bytes: series.held[at].memory + memory::IDLE,
                last_of_series: is_last.then(|| series.own_bytes + series.list_bytes()),
            }),
            ..Remains::default()
        }
    }

    pub fn of_notes(group: &Group) -> Remains {
        Remains {
            group: group.number,
            notes: group.notes.keys().copied().collect(),
            ..Remains::default()
        }
    }

    /// Frees one bucket or note. It is not counted. False: nothing is left after it.
    pub fn free_one(&mut self, tables: &mut Tables, ledger: &mut Ledger, server: &Tally) -> bool {
        let before = ledger.bytes() + tables.notes.bytes();
        let mut bytes = 0;
        if let Some(lowest) = self.notes.pop() {
            tables.notes.remove(place_of(self.group, lowest));
        } else if let Some(bucket) = self.bucket.take() {
            bytes -= bucket.bytes;
            tables.buckets.remove();
            ledger.leave(bucket.era);
            server.idle.fetch_sub(1, Relaxed);
            if let Some(series) = bucket.last_of_series {
                bytes -= series;
                tables.series.remove();
                server.open.fetch_sub(1, Relaxed);
            }
        }
        bytes += ledger.bytes() + tables.notes.bytes() - before;
        server.memory.fetch_add(bytes, Relaxed);
        !self.notes.is_empty()
    }
}
