### `secantusd-mdb service install` on Windows: a Service Control Manager service, as `mongod --install` makes one

On Windows, `secantusd-mdb service install | uninstall | status` now
registers, removes and reports a Service Control Manager service named
`secantusd-mdb`. It is configured the way mongod r8.2.11's `--install`
configures its own: own process, started automatically at boot,
LocalSystem, no restart on failure, and mongod's 10-minute preshutdown
timeout. Installing and removing it need an elevated prompt, as mongod's
do; a standard prompt gets mongod's refusal (`Access is denied`) and
nothing is changed. The service runs `secantusd-mdb service run`, which
answers the SCM's STOP and PRESHUTDOWN with the same clean close a Ctrl-C
gives (`mongod.lock` is emptied), and reports RUNNING once the server
listens. Its binary is copied to `%ProgramFiles%\SecantusDB\bin`, where
only administrators can replace it; the store, config and log stay in the
installing user's `~/.secantus`.

#### Added

- Windows support for `secantusd-mdb service`. Fixes RM-730
  (`tests/test_rust_binary_smoke.py::test_windows_service_serves_and_stops_cleanly`,
  which installs, serves, stops and removes a real service on CI's Windows
  lane; the install and uninstall dry-run and the not-installed status tests
  now run on Windows too).

#### Fixed

- Four `secantus-server` service unit tests that failed on a Windows host
  (their expected paths were written with `/`) now build their expectations
  the way the code joins paths.

#### Known gaps

- mongod's own Windows service flags (`--install`, `--serviceName`,
  `--serviceUser`, ...) are still refused as unknown arguments; filed as
  RM-10021.
