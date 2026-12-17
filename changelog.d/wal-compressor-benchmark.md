### The log compressor, measured: snappy stays

`secantusd-mdb` journals with snappy, as mongod does, and the choice now
rests on a measurement rather than a guess. No behaviour changed.

#### Added

- `bench/wal_compressor.py` runs one server and two load agents under each of
  `--wiredTigerJournalCompressor none`, `snappy` and `zlib`, on this machine or
  on the benchmark droplets, and aborts on any failed step, any client or
  server error, or an arm the store's own config does not show.
- The first droplet run is in
  `bench/results/mdb-droplet/2026-12-17-wal-compressor/`: on a `c-16` whose
  disk completed 1,835 `fdatasync` calls a second, snappy matched no
  compression on random documents, and on a compressible log snappy took 8 KiB
  inserts from 775 to 2,732 ops/s and zlib to 3,466. The backlog item (RM-131)
  now asks for the same run on a fast-disk droplet before any change of default.
