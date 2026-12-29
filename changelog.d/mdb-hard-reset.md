### `--sync-on-commit` keeps every acknowledged write through a hard reset

The Rust MongoDB server's durability on Linux is now measured on a real
machine. The released 0.5.3-beta.201 binary was reset nine times under load
with `--sync-on-commit`, by an immediate kernel restart and by a power cycle,
and none of 1,146,956 acknowledged writes was lost. Three resets without the
option each lost some, which shows the test can see a loss.

#### Added

- `bench/hard_reset/run.py` runs the test on one DigitalOcean droplet, which
  it creates and deletes. The results are in
  `bench/results/hard-reset/2026-12-29-0.5.3-beta.201/`. Closes RM-004.
