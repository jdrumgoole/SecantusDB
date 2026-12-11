### The servers build on Windows again: libc collations follow PostgreSQL's Windows path

The libc-collation work of early December used POSIX locale calls
(`newlocale`, `strxfrm_l`, `locale -a`), so nothing that links the
PostgreSQL server built for Windows. That includes the `_secantus_server`
extension, which carries both servers. The weekly Windows lanes, the MongoDB
server's `storage-engine` and the PostgreSQL server's `psycopg-windows`,
had been red since the start of December. Windows now takes the route
PostgreSQL 15 itself takes there, and refuses by name the one step it
cannot yet reproduce.

#### Fixed

- `secantus-pgplan` (`collation.rs`): on Windows a libc collation opens
  its locale with `_create_locale(LC_ALL, …)`, as `pg_locale.c` does there,
  so a locale the host lacks is still `22023 could not create locale`. On
  Unix it is still `newlocale` / `strxfrm_l`.
- `secantus-pg` (`system_collations.rs`): a store created on Windows
  imports no libc collations, as PostgreSQL 15's
  `pg_import_system_collations` imports none there (its `locale -a` half is
  compiled only on other hosts). A store created on Linux or macOS keeps
  its list when opened on Windows, as a moved cluster keeps its catalog.
- Partly fixes RP-2116 (the Windows build). Ordering under such a moved
  collation on Windows is refused with `0A000`: PostgreSQL compares with
  `_wcscoll_l` (`CompareStringEx` under `SORT_STRINGSORT`), and no Windows
  sort key agrees with it (73 BMP characters differ). RP-2116 stays open
  for that comparator, checked on Windows by
  `tests/backlog/test_rp_2116_windows_libc_collation.py::test_a_moved_libc_collation_orders_as_wcscoll_l_on_windows`.
  Pinned by `collation::tests::a_missing_locale_is_could_not_create_locale`
  and, on Windows, `windows_refuses_ordering_under_a_libc_collation`.
