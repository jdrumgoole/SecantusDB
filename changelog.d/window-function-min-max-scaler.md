### `$setWindowFields` knows `$minMaxScaler`, and `$scoreFusion` normalizes with it

`$minMaxScaler`, the window function mongod 8.2 added, scales each value by
the least and greatest in its window. `$setWindowFields` refused it as an
unrecognized window function; it is ported from `WindowFunctionMinMaxScaler`
and its parser (mongod r8.2.11), so a `$scoreFusion` or `$score` normalized by
`minMaxScaler` now runs as the stages mongod desugars it into.

#### Added

- `$minMaxScaler: {input, min?, max?}` as a window function, over document
  and range windows: `(x - min) / (max - min) * (sMax - sMin) + sMin`, the
  output domain's least where the window holds one distinct value, the types
  of mongod's arithmetic (ints scale to doubles, decimals to decimals). Its
  parser's refusals (strict spec, `min` and `max` together and constant, a
  `max` above `min`, a window that leaves the current document out) and the
  executors' (10487000 to 10487004, 9522903) carry mongod's codes and text.
- The memory mongod's executors report (`maxFunctionMemoryUsageBytes`): 80
  for a window with no lower end, and `$max`'s function plus one more
  `MinAndMax` (40) and 32 a value for one that drops documents. Derived from
  the source's data structures (`sizeof(MinAndMax)`; the removable function
  extends the `$min` / `$max` base, whose size is the build's own
  `memlimit::Layout`), so the Linux figures follow from the Linux base;
  `tests/mongod_live/test_min_max_scaler.py` compares every figure with the
  live mongod, which CI runs on Linux.

#### Fixed

- Window bounds of any `$setWindowFields` function are parsed as mongod's
  `WindowBounds::parse` does: a bound that is neither a number, `"current"`
  nor `"unbounded"`, a fractional `documents` bound, bounds out of order and
  the other malformed windows are refused with mongod's text where they were
  "not supported by the Rust server", and a whole double or a constant
  expression is accepted as an integer bound. A `range` window with a time
  `unit` over a sort that is not a date names the type it found (5429513).
- A `$scoreFusion` / `$score` with `normalization: "minMaxScaler"` ran in
  `secantus-core`'s own stages and reported no window, group or sort; its
  results, `explain` listing and memory figures now agree with mongod's.
- Fixes RM-10020 (`tests/backlog/test_rm_found_2026_12_14_rm10011.py::test_a_window_function_min_max_scaler_scales_a_window`,
  `test_a_score_fusion_normalized_by_min_max_scaler_runs_as_the_stages_it_desugars_into`),
  the `minMaxScaler` half of RM-10011. Files RM-10030 (a `$score`'s window
  holds 128 bytes a document more) and RM-10031 (a `$limit` behind a fusion
  lists the stages before it with 3 returned, not 6).
