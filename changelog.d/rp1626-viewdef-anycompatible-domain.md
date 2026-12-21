### `pg_get_viewdef` resolves the `anycompatible` family over domains as PostgreSQL does

A view over `array_append(ad, dd)` or `ad || dd`, with `ad` an array of a
domain and `dd` that domain, printed `(u.dd)::integer`; PostgreSQL's
`select_common_type` keeps the domain when every input is that one type,
so the element prints bare. In the mirror case, `array_append(ad, k)` or
`ad || k` with `k` of the base type, the array is now relabelled to the
base's array, `(u.ad)::integer[]`, as PostgreSQL 15.20 prints it.

#### Fixed

- Fixes RP-1626 (tests/backlog/test_rp_found_rp1353.py::test_viewdef_of_a_domain_element_appended)
- tests/backlog/test_rp_found_rp1353.py::test_viewdef_of_a_base_element_appended_to_a_domain_array
- A view's column over `ad || dd` is `dint[]` in `pg_attribute` again, as on
  PostgreSQL 15.20: a domain operand of an array `||` is typed as its
  domain, so the common element type keeps it (it read `integer[]` once
  `dint[] || int[]` was typed by the bases).
