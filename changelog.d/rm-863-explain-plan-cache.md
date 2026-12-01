### `explain` no longer touches the plan cache

On the Rust MongoDB server, `explain` runs parts of the command it explains.
Those runs went through the plan cache, so an explain could leave an entry
behind, and a second one could report a rejected plan as `isCached: true`.
As on `mongod` 8.2.11, an explained query now neither follows an active entry
nor writes one.

#### Fixed

- `explain` at any verbosity, of any command, leaves `$planCacheStats` as it
  was. Fixes RM-863
  (`tests/backlog/test_rm_found_2026_11_29_rm831.py::test_explain_of_count_on_a_view_writes_no_plan_cache_entry`).
- A `count` whose plan several indexes contest is planned through the plan
  cache once, not twice: one run leaves its entry inactive, where it used to
  make it active. Fixes RM-1066
  (`tests/backlog/test_rm_found_2026_11_29_rm831.py::test_one_count_leaves_its_entry_inactive`).
