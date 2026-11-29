### Rust PG server: a sequential scan reads a row the free space map put on an earlier page where PostgreSQL does

When a new row does not fit on the page an INSERT is filling, PostgreSQL
records that page's leftover space in the free space map and asks the map
for a page with room. A short row can then go back to an earlier page
that a longer row had to skip, so it lands in the heap ahead of rows
inserted before it. A sequential scan reads the heap page by page. This
server already placed such a row at the right ctid. It still read the
table in insertion order, because an INSERT never marked the heap as out
of the stored order. Only an UPDATE or a rewrite did. An INSERT placed
before the heap's last tuple now marks it, and the scan reads the table in
ctid order.

#### Fixed

- `select ctid, c from t5`, over 3,000 rows of text from 2 to 44
  characters, read `zwww643` at `(2,128)` after row 642. PostgreSQL reads
  it after row 387, the last row of page 2. Joins over such a table follow
  the scan's order. `select x.c, y.c, z.c from u1 x join t4 y on x.b = y.b
  left join t5 z on z.b = x.a` already ran the plan PostgreSQL picks (a
  Merge Join of `y` with a Sort of the Hash Right Join of `z` and `x`). It
  now returns all 238,311 rows in PostgreSQL's order. Before the fix, 23,796
  rows were in other places. EXPLAIN still draws that chain as written,
  which RP-1059 (3) covers.

Fixes RP-1170 (tests/backlog/test_rp_chain_order_large.py::test_a_left_chain_over_larger_tables_returns_rows_in_postgres_order, tests/backlog/test_rp_chain_order_large.py::test_a_row_the_free_space_map_puts_on_an_earlier_page_is_scanned_there)

#### Filed

- RP-1335: a two-table hash right join whose table outgrows its buckets
  returns its rows grouped by the hashed side, where PostgreSQL returns
  its probes in scan order
  (tests/backlog/test_rp_chain_order_large.py::test_a_two_table_hash_right_join_over_a_grown_table_returns_rows_in_postgres_order).
