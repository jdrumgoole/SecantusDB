//! What this process may take of its host, for a server that is given a limit
//! and is stopped past it: a running operation is told in time to end.

use std::cell::Cell;
use std::fs::File;
use std::sync::OnceLock;

struct Watch {
    /// `/proc/self/statm`, open: a confined process cannot open it again.
    statm: File,
    /// The resident size, in pages, past which there is none left.
    limit: u64,
    /// What it was given, in bytes.
    given: u64,
    /// Return what is free inside the process to the host.
    give_back: fn(),
}

static WATCH: OnceLock<Watch> = OnceLock::new();

/// What the kernel counts memory in.
const PAGE: usize = 4096;

/// How many calls of [`exhausted_often`] on one thread share one look, while
/// it takes little.
const EVERY: u32 = 64;

/// How much one thread may take between two looks: several times this for
/// every thread there may be is what a limit leaves free below the host's own.
const TAKEN: usize = 256 << 10;

/// Hold this process to `limit` bytes of memory of its own from here on. What
/// it holds now is not counted: it is shared with the process it was copied
/// from.
#[cfg(target_os = "linux")]
pub fn watch(limit: u64, give_back: fn()) -> std::io::Result<()> {
    let statm = File::open("/proc/self/statm")?;
    let now = resident(&statm)?;
    // Said once in a process's life; a second limit would be the same one.
    let _ = WATCH.set(Watch {
        statm,
        limit: now + limit / PAGE as u64,
        given: limit,
        give_back,
    });
    Ok(())
}

/// Its second number less its third, the pages of files, which the host takes
/// back when it needs them.
#[cfg(target_os = "linux")]
fn resident(statm: &File) -> std::io::Result<u64> {
    let mut text = [0; 128];
    let n = std::os::unix::fs::FileExt::read_at(statm, &mut text, 0)?;
    std::str::from_utf8(&text[..n])
        .ok()
        .and_then(|t| {
            let mut numbers = t.split_ascii_whitespace().skip(1).map(str::parse::<u64>);
            let (all, files) = (numbers.next()?.ok()?, numbers.next()?.ok()?);
            Some(all.saturating_sub(files))
        })
        .ok_or_else(|| std::io::Error::other("/proc/self/statm says no size"))
}

#[cfg(not(target_os = "linux"))]
fn resident(_: &File) -> std::io::Result<u64> {
    Ok(0)
}

impl Watch {
    fn fits(&self, pages: u64) -> bool {
        // Unread, it bounds nothing, and the host's own limit still does.
        resident(&self.statm).map_or(true, |now| now + pages <= self.limit)
    }
}

thread_local! {
    static CALLS: Cell<u32> = const { Cell::new(0) };
    static TOOK: Cell<usize> = const { Cell::new(0) };
    static REFUSED: Cell<bool> = const { Cell::new(false) };
    static NEVER: Cell<bool> = const { Cell::new(false) };
}

/// While it lives, its thread is refused nothing: what it writes is the
/// store's own record, which no statement can be told is missing.
pub struct Unrefused(bool);

pub fn unrefused() -> Unrefused {
    Unrefused(NEVER.with(|n| n.replace(true)))
}

impl Drop for Unrefused {
    fn drop(&mut self) {
        NEVER.with(|n| n.set(self.0));
    }
}

/// The process's allocator hands this thread `bytes`.
#[inline]
pub fn took(bytes: usize) {
    TOOK.with(|t| t.set(t.get().saturating_add(bytes)));
}

/// [`exhausted`], for a cancellation point that each row passes: it looks once
/// the thread took enough to matter, and every so often in any case.
pub fn exhausted_often() -> bool {
    if WATCH.get().is_none() {
        return false;
    }
    let calls = CALLS.with(|c| {
        c.set(c.get().wrapping_add(1));
        c.get()
    });
    if TOOK.with(Cell::get) < TAKEN && !calls.is_multiple_of(EVERY) {
        return false;
    }
    TOOK.with(|t| t.set(0));
    exhausted()
}

/// Whether the operation running on this thread must end because the process
/// has no memory left to give it. A look costs about a microsecond.
pub fn exhausted() -> bool {
    !room_for(0)
}

/// Whether this process has a limit of its own.
pub fn limited() -> bool {
    WATCH.get().is_some()
}

/// The limit [`watch`] was given, in bytes: what this process sizes its parts
/// by, whatever its host has.
pub fn given() -> Option<u64> {
    WATCH.get().map(|w| w.given)
}

/// Whether the operation running on this thread may take `bytes` more, asked
/// before it makes one value of a size that matters. If not, it must end.
pub fn room_for(bytes: usize) -> bool {
    let Some(watch) = WATCH.get() else {
        return true;
    };
    let pages = (bytes / PAGE) as u64;
    if watch.fits(pages) || NEVER.with(Cell::get) {
        return true;
    }
    // What an operation before this one freed may not have gone back yet.
    (watch.give_back)();
    let fits = watch.fits(pages);
    if !fits {
        REFUSED.with(|r| r.set(true));
    }
    fits
}

/// Whether a process with a limit has one part in `parts` of it left, asked
/// by what can do without more: a `false` refuses nothing.
pub fn spare(parts: u64) -> bool {
    WATCH
        .get()
        .is_none_or(|w| resident(&w.statm).map_or(true, |now| now <= w.limit - w.limit / parts))
}

/// Whether an eighth of the limit, or less, is left: time for an operation
/// that can do with less to give some back, before any must end.
pub fn short() -> bool {
    let Some(watch) = WATCH.get() else {
        return false;
    };
    let margin = watch.limit / 8;
    if watch.fits(margin) {
        return false;
    }
    (watch.give_back)();
    !watch.fits(margin)
}

/// Whether memory was refused on this thread and nobody has yet taken it.
pub fn refused() -> bool {
    REFUSED.with(Cell::get)
}

/// Whether memory was refused on this thread since this was last asked: an
/// answer some caller turned into a value is still a refusal, and what was
/// computed from it must not be sent.
pub fn take_refused() -> bool {
    REFUSED.with(|r| r.replace(false))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn an_operation_is_told_when_the_limit_is_passed_and_not_after() {
        // No other test of this crate makes a watch, and none holds this much.
        let limit = 512 << 20;
        assert!(!exhausted(), "nobody watches");
        assert_eq!(given(), None);
        watch(limit, || {}).unwrap();
        assert_eq!(given(), Some(limit));
        assert!(!exhausted());
        assert!(!room_for(limit as usize + PAGE) && take_refused() && !take_refused());
        let taken = vec![1_u8; limit as usize + (64 << 20)];
        assert!(exhausted());
        assert!((0..EVERY).any(|_| exhausted_often()));
        // At once after it took much, whatever the count is at.
        while CALLS.with(Cell::get) % EVERY != 1 {
            exhausted_often();
        }
        assert!(!exhausted_often());
        took(TAKEN);
        assert!(exhausted_often() && !exhausted_often());
        assert!(refused() && take_refused() && !refused());
        {
            let _all = unrefused();
            assert!(!exhausted() && !refused());
        }
        assert!(exhausted());
        assert_eq!(taken[taken.len() - 1], 1);
        drop(taken);
        assert!(!exhausted());
    }
}
