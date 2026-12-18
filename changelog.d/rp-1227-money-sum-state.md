### `sum(money)` keeps its cents, not the rows it sums

`sum(money)` was the one aggregate with no transition state, so it held
every row it summed: 194,950 joined amounts of money raised the server's
memory by 119 MB. It now keeps an `int8` of cents and adds as PostgreSQL's
`cash_pl` does. Past the range of `money` that addition fails, and the sum
now does too, with 22003 `money out of range`, where it used to answer a
number without its currency sign.

#### Fixed

- Fixes part of RP-1227
  (tests/backlog/test_rp_join_memory.py::test_a_money_sum_over_a_join_does_not_hold_its_rows).
- Fixes RP-2126, found while doing it
  (tests/backlog/test_rp_money_sum.py::test_a_money_sum_past_its_range_is_22003):
  `sum(money)` past the range of `money` raises 22003 `money out of range`,
  as an aggregate, a `DISTINCT` one and a window.
