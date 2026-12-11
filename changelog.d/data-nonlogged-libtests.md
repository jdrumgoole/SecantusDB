### Storage lib tests hold under `SECANTUS_DATA_NONLOGGED=1`

Two `secantus-storage` lib tests assumed logged data tables and failed with unlogged ones. The storage was right and the tests' premises did not hold in that mode.

#### Fixed

- `fast_close_still_recovers_via_log_replay` now expects `durable` to equal `data_nonlogged`: with unlogged data tables the close-time checkpoint is forced, as a clean `mongod` shutdown always checkpoints.
- `opportunistic_prune_bounds_oplog_from_writes` allows for the oplog sweep being clamped below the stable checkpoint (as `mongod` never truncates past its stable timestamp): the first sweep requests a checkpoint and the next one trims. No server behaviour changes; the `secantus-pg` server links this crate and is unaffected.
- `tests/oplog_size.rs::the_oplog_is_held_to_its_size_in_whole_entries` takes a checkpoint before its explicit prune under unlogged data tables, for the same stable-checkpoint clamp (found by running the whole crate in that mode).
