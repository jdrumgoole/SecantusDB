### Rust PG server: on Windows, a libc collation orders by PostgreSQL's `_wcscoll_l` comparison

A store made on Linux or macOS keeps the libc collations it imported, and
on Windows PostgreSQL compares under them with `_wcscoll_l`
(`varstr_cmp`'s WIN32 branch), an order no Windows sort key reproduces.
`secantusd-pg` orders text by sort keys, so on Windows it refused every
ordering use of such a collation with `0A000`. It now compares as
PostgreSQL does: equal bytes are equal, then `_wcscoll_l` over UTF-16, then
the bytes on a tie.

#### Fixed

- `ORDER BY x COLLATE "en_US.utf8"` on Windows, in a plain select, a
  `DISTINCT ON`, an aggregate's `ORDER BY` and a window's `ORDER BY` /
  `PARTITION BY`, and over a column declared under the collation: the sort
  key is the text tagged with its collation, and the row comparator hands
  two of them to `_wcscoll_l`.
- `<`, `<=`, `>`, `>=` and `BETWEEN` under such a collation, over texts and
  over arrays (`array_cmp`'s order, with `=` and `<>` of arrays).
- `min` / `max` (plain, filtered and windowed) and `GREATEST` / `LEAST`.

Still refused by name on Windows, and what RP-2116 now holds: the
`ORDER BY` of a grouped query, an ordered-set aggregate's `WITHIN GROUP`,
`IN` over arrays, and a range partition's bounds.

Fixes part of RP-2116
(tests/backlog/test_rp_2116_windows_libc_collation.py::test_a_moved_libc_collation_orders_as_wcscoll_l_on_windows,
`::test_a_moved_libc_collation_compares_as_wcscoll_l_on_windows`,
`::test_a_column_of_a_moved_libc_collation_orders_as_wcscoll_l_on_windows`).
