### Background threads report a panic and carry on

#### Fixed

- A panic in a background thread is logged and its loop starts again. The
  checkpoint, the journal sync, the oplog pruner, TTL expiry, the accept loop
  and the periodic jobs each used to stop for good without a word, in the
  `secantusd-mdb` daemon and in the in-process server. Fixes #1227 and #1786.
- Closing the store reports a background thread that ended in a panic, where
  it discarded it. Fixes #2078.
- `secantusd-mdb` no longer closes its store under a thread that outlived the
  shutdown's 10-second wait. It says so and exits with an error, and the next
  start recovers from the journal. Fixes #3813.
