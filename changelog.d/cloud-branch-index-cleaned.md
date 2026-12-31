### A branch in `secantusd-cloud` could lose data its parent's cleaning took for unneeded

A database branched at a moment that a later save of its parent still partly
referred to could find objects missing once the parent's older history was
deleted: opening or reading the branch failed with "not found". Cleaning now keeps
all that the branch's own starting point needs.

#### Fixed

- `secantus-volume`: `clean` took an index that another index names for one whose
  own needs it had gathered already. Test:
  `crates/secantus-volume/tests/volume.rs::a_branch_keeps_its_index_whole`.
