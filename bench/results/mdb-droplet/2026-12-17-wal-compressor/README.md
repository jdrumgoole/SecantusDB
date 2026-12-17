# `secantusd-mdb`: the WiredTiger log compressor, none / snappy / zlib (RM-131)

`secantusd-mdb --wiredTigerJournalCompressor none|snappy|zlib` (mongod's own
flag; the default is snappy, as mongod's), one server and two `do-client` load
agents over the droplets' private network, the three arms rotated through
each of three passes on a fresh store, 60 s per trial, 36 trials
(`trials.json`; `bench/wal_compressor.py` is the driver, `droplet_run.sh.txt`
the provision / deploy / destroy wrapper).

Provenance:

- Built on the server droplet from source at `8c5635d02` (`origin/main`,
  2026-12-17); `secantusd-mdb --version` printed `0.5.3-beta.199`, tree
  `64b8a032b93ea49246abc77aaf43b346a38ef005`, the same tree as the local
  build the smoke ran. A plain `cargo build --release` (fat LTO), **no PGO**.
  The load agent was built from the same ref.
- Server: DigitalOcean `c-16` (16 vCPUs, Intel Xeon Platinum 8168) in `sfo2`
  (`c-16` was refused in `ams3`, `lon1` and `nyc1` that day). Clients: two
  `c-2`. Ubuntu 24.04. Default server config otherwise: 4G cache cap, 128MB
  log files, `w: majority` acknowledged after the journal sync (the default
  of a one-member replica set, as mongod's).
- The droplet's disk completed **1,835 `fdatasync` calls a second** (the
  probe `bench/do_pg_bench.py` uses, which asks for 5,000 or more before a
  comparison against mongod). That decides this run: see below.
- Three passes per cell; the tables give the median and the min-max of the
  three. Load average on the server at the end: 1.73 (the machine was idle).
  Every trial: zero client errors, zero error lines in the server's log, and
  the arm confirmed from the store's own `WiredTiger.basecfg` before the load.
- Smoke before the droplets: all twelve arm x cell combinations ran for four
  seconds each on this Mac against a debug build, and the driver aborted on
  the first wrong path (a droplet binary path, caught before any load: that
  cost one 40-minute droplet build) rather than writing a row.


**8 KiB inserts, random payload, 8 writers**

| log compressor | ops/s median (min-max) | insert p50 ms | insert p99 ms | insert p99.9 ms | WAL bytes per op | records compressed / run |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| none | 654 (644-659) | 12.1 | 15.8 | 46.8 | 8,577 | 0 |
| snappy | 657 (655-660) | 12.1 | 15.9 | 42.2 | 8,577 | 1 |
| zlib | 658 (657-665) | 12.1 | 15.6 | 47.4 | 6,656 | 39,466 |

**8 KiB inserts, random payload, 16 writers**

| log compressor | ops/s median (min-max) | insert p50 ms | insert p99 ms | insert p99.9 ms | WAL bytes per op | records compressed / run |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| none | 778 (764-799) | 24.2 | 35.1 | 84.5 | 8,571 | 0 |
| snappy | 793 (773-802) | 23.9 | 31.9 | 86.5 | 8,570 | 1 |
| zlib | 770 (755-818) | 23.9 | 31.9 | 86.5 | 6,647 | 46,207 |

**8 KiB inserts, repeated payload, 16 writers**

| log compressor | ops/s median (min-max) | insert p50 ms | insert p99 ms | insert p99.9 ms | WAL bytes per op | records compressed / run |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| none | 775 (773-802) | 23.9 | 31.4 | 50.9 | 8,571 | 0 |
| snappy | 2,732 (2,731-2,733) | 5.5 | 17.8 | 28.5 | 740 | 163,902 |
| zlib | 3,466 (3,465-3,481) | 4.3 | 13.4 | 21.6 | 352 | 207,993 |

**1 KiB, half inserts half updates, random payload, 16 writers**

| log compressor | ops/s median (min-max) | insert p50 ms | insert p99 ms | insert p99.9 ms | WAL bytes per op | records compressed / run |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| none | 2,708 (2,686-2,721) | 5.4 | 14.3 | 22.7 | 862 | 0 |
| snappy | 2,709 (2,701-2,720) | 5.4 | 14.1 | 24.2 | 863 | 1 |
| zlib | 2,785 (2,780-2,792) | 5.2 | 13.6 | 22.1 | 795 | 83,458 |

What it shows:

- **On this droplet a commit waits for the disk, and the compressor changes
  little unless it makes the log smaller.** Every acknowledged write waited for
  a journal sync (38,000 to 64,000 syncs in a 60 s trial), at about 12 ms for an
  8 KiB insert. On the random payload `do-client` sends, snappy found nothing to
  compress (one record in a run) and matched `none` within the spread of the
  passes: 654 / 657 and 778 / 793 ops/s. zlib shrank the log by 22% (8,577 to
  6,656 bytes an insert) and bought no throughput: 658 and 770, inside the same
  spread.
- **Where the log does compress, it matters a great deal.** With a repeated
  payload the uncompressed log took 775 ops/s, snappy 2,732 (3.5x) and zlib
  3,466 (4.5x, 27% over snappy), with p99.9 falling from 51 ms to 28 and 22 ms,
  because the bytes each sync writes fall from 8,571 to 740 and 352.
- **This does not measure the CPU cost of a compressor.** The disk was the
  bottleneck and the 16 vCPUs idle. The 2026-08 local measurement that put 65% of
  server CPU in zlib `deflate` was on a fast disk and the data tables, and is
  not repeated here. zlib's lead on a compressible log is a result for a slow
  sync; on a machine with fast `fdatasync` it may reverse.
