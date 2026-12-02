### Backlog lanes keep their incremental builds

The unattended fix lanes (`scripts/fix_many.sh`) no longer throw away cargo's
incremental state before every item. Measured on the 12-core Mac, the wipe
cost 123 s of compile per item: a gate's five compile passes took 172 s after
a wipe and 50 s with the state kept, and the kept state held steady over
seven items. It is now cleared only past a size cap.

#### Changed

- `scripts/fix_many.sh`: incremental state is cleared only past
  `SECANTUS_LANE_INCREMENTAL_MAX_GB` (default 12); the whole-lane cap
  `SECANTUS_LANE_MAX_GB` default goes from 80 to 92.
- `tasks/plan-build-cycle-speedup.md`: the Mac numbers for every step,
  including the two not adopted (`line-tables-only` debug info, 4.6% faster;
  sccache, a cold build 358 s to 223 s), and a warning that summed file sizes
  over-count a cargo target's hard links.
