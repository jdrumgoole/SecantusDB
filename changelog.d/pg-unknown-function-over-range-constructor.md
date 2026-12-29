### An unknown function over a user range's constructor is the one reported

`select nosuch(r(1, 3))`, with `r` a user range, now fails as PostgreSQL
does: 42883 `function nosuch(r) does not exist` at the outer call, not a
complaint that the constructor `r(integer, integer)` does not exist.

#### Fixed

- The check that reports an unknown function among a call's arguments
  first now knows a user range's or multirange's constructor as a
  function.
  Fixes RP-1932 (tests/backlog/test_rp_found_rp1397.py::test_unknown_function_over_a_user_range_constructor)
