### A new set's log carries the step up's, the oplog markers', the checkpoint's and `initialSyncId`'s lines; a failed scan counts its checks

`secantusd-mdb` writes the lines mongod 8.2.11 writes as a one-member replica set is initiated and elected, and a build whose scan meets a document it cannot make keys of is counted as mongod counts it.

#### Added

- After the election, the `OplogApplier-0` thread's reconfig that raises the config's term (4508103, 6015313, 6015317 twice, 6475000, 21353, 51814, 6015315, 21392, 21393, 9626616), the step up (6015310, 6015309, 20657, 8025900, 21331, 6015306) with the creation of each collection it makes (20320, 7360103, 7360101, 20345, 7508300), and the `RstlKillOpThread`'s start and stop (21343, 21344). The collections' UUIDs, idents and oplog entries are the store's own. Fixes part of RM-305 (`tests/backlog/test_rm_305_initiate_lines.py::test_a_new_set_writes_the_oplog_appliers_step_up_lines`, `::test_the_step_up_applier_reconfig_names_the_new_term`, `::test_a_new_sets_kill_op_thread_writes_its_start_and_stop`).
- Between `Creating replication oplog` and `ConfigSteady`: the oplog's creation, its visibility thread and its markers (10621000, 7393203, 22382, 10621110), `local.system.replset`'s creation, the first stable checkpoint at the initiate entry's timestamp (5872101, 5872100, 22310) and what follows it (9036000, 7080100, 6608200, 10296101); `admin.system.version`'s creation before the FCV lines; `local.replset.initialSyncId`'s between `RECOVERING` and the fetcher thread; and the second `Oplog applier buffer has been drained`. Fixes part of RM-305 (`::test_a_new_set_writes_the_oplog_marker_and_checkpoint_lines`).

#### Fixed

- A replica-set build whose scan stops at a document it cannot make keys of (a hashed index over an array, a `2dsphere` or `2d` index over out-of-bounds coordinates, as parallel arrays already) writes its build line, 23 checks plus one for each good document first, and its command line counts 20 under `w: 1`. Fixes part of RM-1104 (`tests/backlog/test_rm_355_364.py::test_a_scan_that_cannot_make_keys_counts_its_interrupt_checks`).
- A log line writes a double with no fraction without one (`"priority":1`), as mongod's formatter does.
