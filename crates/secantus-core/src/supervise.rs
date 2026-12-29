//! Background threads that outlive a panic.
//!
//! mongod's threads end the process when one throws, so none is ever
//! silently gone. These servers also run inside a program that is not
//! theirs to abort, so a background thread's panic is reported and its loop
//! started again: the sweep, checkpoint or journal sync that failed is tried
//! at the next round, and never stops for good without a word (#1227,
//! #1786, #2078).

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Duration;

/// How long after a panic the loop starts again: long enough that one that
/// panics at once does not spin, short enough not to hold up a shutdown.
const RESTART_DELAY: Duration = Duration::from_millis(250);

/// Run `body`, a background thread's loop, until it returns. One that
/// panics is reported under `name` and run again, so `body` must check
/// whether it is to stop before it does anything.
pub fn supervise(name: &str, mut body: impl FnMut()) {
    // What a panicking round leaves half done is what an error returned from
    // it would: every lock these loops take is taken past its poison.
    while let Err(panic) = catch_unwind(AssertUnwindSafe(&mut body)) {
        eprintln!(
            "secantus: the {name} thread panicked and starts again: {}",
            message(panic.as_ref())
        );
        std::thread::sleep(RESTART_DELAY);
    }
}

/// What a panic said, when it said it in text.
pub fn message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loop_that_panics_runs_again_until_it_returns() {
        let mut rounds = 0;
        supervise("test", || {
            rounds += 1;
            assert!(rounds > 2, "round {rounds}");
        });
        assert_eq!(rounds, 3);
    }

    #[test]
    fn a_panic_is_named() {
        let of = |f: fn()| catch_unwind(f).unwrap_err();
        assert_eq!(message(of(|| panic!("plain")).as_ref()), "plain");
        assert_eq!(message(of(|| panic!("n = {}", 1)).as_ref()), "n = 1");
        assert_eq!(
            message(of(|| std::panic::panic_any(7)).as_ref()),
            "no message"
        );
    }
}
