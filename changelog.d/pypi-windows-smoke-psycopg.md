### The Windows wheel's smoke test can reach its PostgreSQL server

`publish-pypi.yml` smokes each wheel before it uploads any. The Windows step
installed `pymongo` alone, because no Windows wheel had carried `secantusd-pg`.
The first one that does (it bundles `secantusd-pg` 0.1.0-beta.22) failed there
with `ModuleNotFoundError: No module named 'psycopg'`, on a build-only dispatch
for `secantusdb-v0.5.3-beta.200` (run 52046360907), after both MongoDB modes
had passed. The next MongoDB server release would have published no wheel.

#### Fixed

- `publish-pypi.yml`: the `smoke win_amd64` job installs `psycopg[binary]`
  beside `pymongo`, as the Linux and macOS job does.
