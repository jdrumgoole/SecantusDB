### `--repair` moves a resurrected duplicate to `lost_and_found`

When a salvage brings back a deleted document beside the document that
replaced it (the same `_id`, another RecordId), `secantusd-mdb --repair` now
does what `mongod`'s repair does: it keeps the earlier one and moves the
other into `local.lost_and_found.<collection UUID>`. Before, the extra
document stayed in its collection, readable by a scan and not by `_id`.

#### Fixed

- A repair moves each record whose `_id` an earlier record already has to
  `local.lost_and_found.<uuid>`, copying it there before removing it, and
  reports the collections it used. Fixes RM-318
  (`crates/secantus-storage/tests/repair.rs::repair_moves_a_resurrected_duplicate_to_lost_and_found`).
