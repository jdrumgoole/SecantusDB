### The PostgreSQL server on Windows no longer keeps memory from finished sessions

#### Fixed

- On Windows, every session that ran a statement left about 23 KB behind
  in `secantusd-pg`, so 1,500 sessions of one `select 1` grew the server
  by 34 MB. libpg_query keeps each thread's parser memory in C
  thread-locals. It frees them at thread exit through a pthread key
  destructor, and a Windows build compiles no such destructor. The server
  runs one thread per connection, as PostgreSQL runs one backend per
  connection. A thread-local guard in `secantus-pg-query` now frees that
  memory when the thread ends, on Windows only; elsewhere libpg_query's own
  destructor still does it. Fixes RP-2123
  (tests/backlog/test_rp_windows_build.py::test_a_finished_session_leaves_no_memory_behind).
