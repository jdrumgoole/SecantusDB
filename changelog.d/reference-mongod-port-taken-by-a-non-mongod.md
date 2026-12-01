### The reference mongod's port race covers a port taken by any process

The test harness used to read a port that another process (not a mongod) had
taken as a refusal by mongod.

#### Fixed

- When the port the harness chose for a reference mongod 8.2.11 went to a
  process that is no mongod, mongod exited 48 ("Address already in use").
  Nothing answered `serverStatus` on that port, so the harness saw no foreign
  server and read the exit as mongod refusing to start.
  `tests/backlog/test_rm_storage_model.py::test_secantus_serves_the_phase_0b_store_mongod_wrote`
  failed this way in CI run 46592731806, as "mongod did not start on an empty
  directory".
- An exit of 48 is now a lost port race, and the harness tries another port.
  The store helper behind that test now chooses its port itself, so it can
  retry.
- Pinned by
  `tests/backlog/test_rm_reference_port_race.py::test_a_port_held_by_a_process_that_is_no_mongod_is_a_lost_race`.
