### Naming the sequences no longer reads every sequence

Each new session's first statement, and every session's first statement
after a catalog change, listed the database's sequences as relations, so
that `'s'::regclass` finds one. That list read every sequence's state
relation (its `last_value`) to learn its name. Then, for each sequence, it
read the catalog row again and the state relation a second time to learn
its oid. Both come from the sequences' catalog rows, which PostgreSQL reads
from `pg_class` without opening the sequence, and now that is all it reads.

With 400 tables each holding a `serial` primary key (debug build,
Windows 11, medians), a fresh session's first INSERT into an unrelated
table took 18.0 ms before and 6.6 ms after (3.6 ms with one table). A
long-lived session's first INSERT after another session's DDL took
21.1 ms before and 10.3 ms after (4.4 ms with one table).

#### Changed

- `secantus-pg`: `sequence_relids` lists every sequence's name and oid
  from its catalog row (`sequence_catalog_docs`), with the open
  transaction's own creates and drops applied, as `sequence_names` and
  `sequence_relid` did. `relation_sources` and `sequence_names` use it. A
  sequence whose state relation cannot be read is still named, where it
  used to empty the whole list.
- RP-2124 stays open for what remains, measured in the item.
