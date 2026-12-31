//! What a keeper decides, without a disk in it: what a request does to what it
//! holds of a volume, and what it answers. `disk` does it and makes it last; the
//! model of the protocol (`model`) does it in memory.

use std::collections::VecDeque;

use super::wire::{Ballot, Extent, Request, StoreId, NO_STORE};

/// What a keeper holds of one volume: the segments `base+1` and on, as `ballot`
/// had them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Log<S> {
    pub ballot: Ballot,
    pub base: u64,
    pub segments: VecDeque<S>,
}

impl<S> Log<S> {
    pub fn end(&self) -> u64 {
        self.base + self.segments.len() as u64
    }

    pub fn extent(&self) -> Extent {
        Extent {
            ballot: self.ballot,
            base: self.base,
            end: self.end(),
        }
    }

    /// Take segment `seq` if it follows what is here. Else all before it is in
    /// the store, and it is given back to begin a log of its own.
    pub fn append(&mut self, ballot: Ballot, seq: u64, segment: S) -> Result<(), S> {
        if self.ballot != ballot || self.end() + 1 != seq {
            return Err(segment);
        }
        self.segments.push_back(segment);
        Ok(())
    }

    /// The store has everything up to `upto`. Returns what goes, or `None` if
    /// this is of another ballot.
    pub fn trim(&mut self, ballot: Ballot, upto: u64) -> Option<Vec<S>> {
        if self.ballot != ballot {
            return None;
        }
        let gone = upto
            .saturating_sub(self.base)
            .min(self.segments.len() as u64);
        self.base = self.base.max(upto);
        Some(self.segments.drain(..gone as usize).collect())
    }
}

/// What is to be done to a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Does {
    Nothing,
    Start,
    Append,
    Trim,
    Forget,
}

/// What is to be answered, once that is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Says {
    Seen,
    Other,
    Refused,
    Promised,
    Fetched,
    /// What is held at the asker's ballot, or that nothing is.
    Holds,
    Behind,
    Forgotten,
}

/// What a keeper makes of `request` that has promised `promised`, has the log
/// of `store` and holds `held` of the volume asked about. The first of what is
/// returned is whether it takes the ballot, and the store with it.
pub(super) fn decide(
    promised: Ballot,
    store: StoreId,
    held: Option<Extent>,
    request: &Request,
) -> (bool, Does, Says) {
    let (ballot, of) = match request {
        Request::Look => return (false, Does::Nothing, Says::Seen),
        Request::Promise { store: of, .. } if store != NO_STORE && store != *of => {
            return (false, Does::Nothing, Says::Other)
        }
        Request::Promise { ballot, store } => (*ballot, *store),
        Request::Fetch { ballot, .. }
        | Request::Start { ballot, .. }
        | Request::Append { ballot, .. }
        | Request::Trim { ballot, .. }
        | Request::Forget { ballot, .. } => (*ballot, store),
    };
    if ballot < promised {
        return (false, Does::Nothing, Says::Refused);
    }
    let own = held.filter(|e| e.ballot == ballot);
    let (does, says) = match request {
        Request::Look => (Does::Nothing, Says::Seen),
        Request::Promise { .. } => (Does::Nothing, Says::Promised),
        Request::Fetch { .. } => (Does::Nothing, Says::Fetched),
        Request::Start { base, segments, .. } => {
            let end = base + segments.len() as u64;
            // One sent before what is held was, and overtaken by it.
            match own.is_some_and(|e| end <= e.end) {
                true => (Does::Nothing, Says::Holds),
                false => (Does::Start, Says::Holds),
            }
        }
        Request::Append { base, seq, .. } => {
            let follows = match held {
                None => *seq == base + 1,
                Some(e) if e.ballot != ballot => false,
                Some(e) => *seq == e.end + 1 || (*base >= e.end && *seq == base + 1),
            };
            match own {
                _ if follows => (Does::Append, Says::Holds),
                Some(e) if e.end >= *seq => (Does::Nothing, Says::Holds),
                _ => (Does::Nothing, Says::Behind),
            }
        }
        Request::Trim { upto, .. } => match own.is_some_and(|e| e.base < *upto) {
            true => (Does::Trim, Says::Holds),
            false => (Does::Nothing, Says::Holds),
        },
        Request::Forget { .. } => match held {
            None => (Does::Nothing, Says::Forgotten),
            Some(e) if e.ballot == ballot && e.base == e.end => (Does::Forget, Says::Forgotten),
            Some(_) => (Does::Nothing, Says::Holds),
        },
    };
    (ballot > promised || of != store, does, says)
}
