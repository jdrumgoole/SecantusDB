### A lane's Actions gate of a pushed commit no longer runs the PostgreSQL jobs

`scripts/gate_actions.py` sends test.yml the commit a change sits on. When a
fix session pushed its commit to `rm-batch` and then gated it, that base was
the commit itself, the change read as empty, and an empty change runs the
four `pg-oracle` jobs: three such gates on 2026-12-05 took 22-31 min instead
of about 17. The base is now the commit's parent, so the gate decides from
the item's own files. The `fix-one` skill also says not to chain the rebase
and the push, since the overlap test that decides on a re-gate goes between
them.

#### Fixed

- `scripts/gate_actions.py`: `gate_base()` for a HEAD already on the branch.
- `scripts/detached_run.py`: a run started with `--cwd` elsewhere and the
  default, relative state directory lost its exit code (`rc=-1`): the
  supervisor wrote the exit file relative to `--cwd`. The state directory
  is now resolved first (`tests/test_detached_run.py::test_a_relative_state_dir_with_another_cwd_records_the_exit`).
