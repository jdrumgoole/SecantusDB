### The findAndModify and dbCheck interrupt-check tests no longer race mongod's journal flusher

Two comparisons of `numInterruptChecks` failed once each in CI (26 against 25
for a retryable `findAndModify`, RM-1103; 65 against 63 for a `dbCheck` batch
under the default write concern, RM-688). `mongod`'s majority write concern
waits on the journal flusher, which moves every 100 ms; a write whose wait
finds it moved already makes fewer checks. Probed 100 times against `mongod`
8.2.11 the side that varied was `mongod`'s: held for a fixed time it made 25
checks in 3 of 100 runs, while this server's count was 26 in 100 of 100 runs
with the flusher free, held for a time or held until parked, and 65 in every
run of the `dbCheck` comparison (31 under load). `dbCheck` could not be made
to vary in 40 runs of `mongod` under load, so its 63 is attributed to the same
race by its size, not reproduced.

#### Fixed

- The `findAndModify` test holds the journal flusher until the write is
  parked in its wait (its `numInterruptChecks`, listed by `currentOp`, has
  stood still for 0.5 s) and then releases it, instead of a 0.6 s timer:
  `mongod` made 25 checks in 3 of 100 runs of the timer and 26 in 100 of
  100 runs held until parked. No tolerance was widened.
- The `dbCheck` test holds the flusher from each throttle wait until the
  next batch is parked in its wait, so that both servers make it.
