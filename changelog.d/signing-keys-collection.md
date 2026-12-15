### A replica-set member keeps its signing keys and its vote, and `top` counts them

The Rust MongoDB server now has the key manager mongod 8.2.11 runs as a
member becomes primary. A new store gets two `HMAC` keys in
`admin.system.keys`, as mongod's initiation inserts them: one valid for 90
days (`KeysRotationIntervalSec`) from the cluster time and a reserve valid for
the same again, each with a random 20-byte key and `_id` the cluster time as a
64-bit integer. A restart reads the keys it has and inserts none. The member's
last vote is kept in `local.replset.election` (`{_id, term, candidateIndex}`),
written at the initiation and raised at each start. `top` counts both, as it
does mongod's: two inserts and two reads of `admin.system.keys` at an
initiation, three reads of it and of `config.external_validation_keys` at a
restart, and the vote's writes (two, then one). Nothing signs with the keys
yet: like a set without authorization, replies carry the zero `$clusterTime`
signature.

#### Added

- `admin.system.keys` and `local.replset.election`, and their entries in
  `top`. Fixes part of RM-1082
  (tests/backlog/test_rm_040_split.py::test_top_lists_the_servers_startup_reads,
  tests/mongod_live/test_signing_keys.py).
