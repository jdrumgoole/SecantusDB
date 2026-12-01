### Rust MongoDB server: `explain` counts the works of `count`, updates and deletes

The stage of a `count`, an update, a delete or a `findAndModify`, and every
stage below it, now reports mongod 8.2.11's work counters.

#### Fixed

- The `COUNT`, `UPDATE`, `DELETE` and `BATCHED_DELETE` stages, a
  `findAndModify`'s projection and their inputs (`COUNT_SCAN`, `IDHACK`,
  `EOF` and `RECORD_STORE_FAST_COUNT` among them) had no `works`, `advanced`,
  `needTime`, `saveState`, `restoreState` or `isEOF`. Where several plans were
  tried, the command's stage now takes what the trial returned first, a
  document a work, as on mongod. An `IDHACK` or `EOF` a find reads reports
  them too.
  Fixes RM-917 (tests/backlog/test_rm_816_found.py::test_a_count_and_a_write_report_their_works).
- A `count` with several candidate plans reported its winner's keys and
  documents twice, a wrong `nReturned`, and its rejected plans without their
  `COUNT` stage.
  Fixes RM-916 (tests/backlog/test_rm_816_found.py::test_a_contested_count_counts_its_winner_once).
- A `findAndModify` upsert with `new: true` was explained as returning no
  document, and one with a projection and several candidate plans gave its
  stages each other's counts.
  Fixes RM-979 (tests/backlog/test_rm_found_rm917.py::test_a_find_and_modify_reports_what_it_hands_back).
- A `count` with no query and a `skip` past the collection's end reported the
  collection's size as `nSkipped`, in `explain` and in the profiler. It is the
  `skip`.
  Fixes RM-980 (tests/backlog/test_rm_found_rm917.py::test_a_fast_count_skips_what_it_was_asked_to).
