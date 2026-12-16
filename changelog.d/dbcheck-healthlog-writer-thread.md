### A busy disk no longer holds up a `dbCheck` batch

With the disk busy, the Rust MongoDB server's `dbCheck` batches ran late where
mongod 8.2.11's did not. Under four `dd` loops, `sync` and twelve `yes` loops
beside it, `test_an_extra_index_keys_batch_ends_where_the_throttle_ends_it` was
disturbed in about 15 of 200 runs on this server and in 0 of 250 on mongod;
under a heavier load, 24 of 55 runs against 0 of 40. Two differences from
mongod caused it.

The cache. mongod's default WiredTiger cache is half of the memory after the
first gigabyte (15 GB on a 32 GB machine); this server's was 4 GB.
WiredTiger's eviction threads start writing dirty pages out at 5% of the cache,
205 MB of a 4 GB one, which the 9,000 documents and keys of the test's index
reached. A read of a page they were writing waited for the disk: a batch's seek
in its index took 0.4 to 3.6 s. The default is now mongod's formula (read from
the machine, or the container's limit), and the stalls fell from about 40% of
runs to about 7%.

The health log. mongod buffers each health log record, and a thread of its own
("healthlog writer") inserts it into `local.system.healthlog`. This server
inserted the start, stop and batch records on the run's own thread, so the
first insert, which also creates the collection, held up the run's first batch
by 125 to 200 ms.

#### Fixed

- `--cache-size` defaults to mongod's: half of the memory after the first 1 GB,
  at least 256 MB (4 GB where the memory cannot be read, as before). Closes
  RM-136, which Joe decided on 2026-11-16.
- A `dbCheck` run buffers its health log records for a writer thread, which
  inserts them in order and writes what is left before the server stops, as
  mongod's does. A record is in `local.system.healthlog` a moment after the run
  logs it, not before the run goes on.
