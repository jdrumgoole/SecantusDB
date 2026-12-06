### Rust MongoDB server: a member bound to every address names itself by the host name

A server started with `--bind_ip_all`, `--bind_ip '*'` or `--host 0.0.0.0`
advertised `0.0.0.0:<port>` as `hello`'s `me`, `hosts` and `primary` and in
its replica-set configuration, so a remote client following the member list
connected to itself. mongod 8.2.11 names the machine's host name there, and
so does this server now. Clients of an existing wildcard-bound server are
now told to connect to the host name.

#### Fixed

- Fixes RM-940 (tests/backlog/test_rm_001_028.py::test_a_wildcard_bind_advertises_the_host_name)

Filed RM-1090 (tests/backlog/test_rm_001_028.py::test_a_default_bind_advertises_localhost): with no bind option the member is still `127.0.0.1`, where mongod names `localhost`.
