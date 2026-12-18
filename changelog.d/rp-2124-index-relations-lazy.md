### A session lists its index relations only when a lookup needs them

Each new session, and each session after any DDL, listed every index in the
database so that a relation name could be looked up among them, even when
the name was a table's. Now the list is made at the first lookup that gets
as far as the indexes. At 400 `serial` tables, a new session's first INSERT
into an unrelated table went from 6.5 ms to 5.1 (3.6 ms with one table). A
long-lived session's first INSERT after another session's DDL went from
10.5 ms to 9.8 (4.1 ms with one table). An open transaction that has changed
the catalog still lists them at once, through its own transaction.

#### Changed

- Part of RP-2124; the item keeps the remainder.
