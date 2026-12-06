### Rust MongoDB server: each update or delete statement's profile entry counts its own locks

A profiled `update` or `delete` wrote each statement's entry with the
command's running lock totals, so a retryable deleteOne counted the
replication state transition lock three times where mongod 8.2.11 counts
two, and a later statement of a multi-statement write counted every
statement before it.

#### Fixed

- Each statement's profile entry counts the locks that statement took:
  its round and, when retryable and it wrote, its session's row; not the
  command's transition lock at the session's checkout, nor the earlier
  statements' rounds and profile writes. The `Slow query` lines keep the
  running totals mongod prints.

Fixes RM-1083 (tests/backlog/test_rm_found_rm914.py::test_a_retryable_delete_takes_the_transition_lock_per_round, tests/backlog/test_rm_found_rm914.py::test_each_statements_entry_counts_its_own_locks)
