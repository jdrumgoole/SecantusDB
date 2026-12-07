### Rust MongoDB server: with no bind option, the member names itself `localhost`

Started with no `--bind_ip`, `secantusd-mdb` now advertises
`localhost:<port>` in `hello`'s `me`, `hosts` and `primary` and in its
replica-set member, as mongod 8.2.11 does, while still listening only on
127.0.0.1. An explicit `--bind_ip 127.0.0.1` keeps naming the address, as
mongod does.

#### Fixed

- Fixes RM-1090 (tests/backlog/test_rm_001_028.py::test_a_default_bind_advertises_localhost)
