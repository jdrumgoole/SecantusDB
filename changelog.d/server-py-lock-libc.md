### `secantus-server-py`'s lockfile records its `libc` dependency

The committed `crates/secantus-server-py/Cargo.lock` lacked the `libc` entry
its manifest needs, so every local build rewrote it. In a lane gating on
GitHub Actions that one line widened each item's run with the four
`pg-oracle` jobs (about 10 minutes), since any lockfile change reaches the
PostgreSQL server. Both MongoDB fix lanes now gate on Actions.

#### Fixed

- `crates/secantus-server-py/Cargo.lock`: the missing `libc` dependency line.
