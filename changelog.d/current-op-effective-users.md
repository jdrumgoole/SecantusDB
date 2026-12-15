### `currentOp` rows carry `effectiveUsers` and honour `allUsers` and `$ownOps`

On the Rust MongoDB server, a running operation's `currentOp` row now has
`effectiveUsers`, the users its client authenticated, right after
`currentOpTime`, as mongod 8.2.11's does. `$currentOp` without `allUsers: true`
and `currentOp` with `$ownOps` list only the operations of the calling user
(users that share an authenticated user, or both unauthenticated); they listed
every user's operations before.

#### Fixed

- `currentOp` and `$currentOp` filter by the caller's users and show
  `effectiveUsers`. Part of RM-216
  (tests/backlog/test_rm_216_current_op_fields.py::test_current_op_lists_the_operations_of_the_callers_users).
