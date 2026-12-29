### A MongoDB server nobody uses hardly wakes

Its periodic jobs (`abortExpiredTransactions` and the logical session cache's
two) and its diagnostic sampler looked at a flag fifty times a second each.
They now sleep until their next run, and a stop or a changed parameter wakes
them.

#### Added

- `Builder::diagnostic_data` (`secantus-mdb`) and
  `--setParameter diagnosticDataCollectionEnabled=false`, which mongod also
  takes at startup, switch the once-a-second sampling off.

#### Fixed

- An idle server no longer wakes about 200 times a second for its jobs.
- `diagnosticDataCollectionPeriodMillis` takes effect at once, whatever period
  was being slept through.
- The PostgreSQL server's autovacuum and logical replication launchers slept in
  steps of 50 ms; a signal, a reload or the stop now wakes them.
