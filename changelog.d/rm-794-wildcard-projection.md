### A wildcard index's `wildcardProjection` is parsed as mongod parses it

`createIndexes` now reads a `$**` index's `wildcardProjection` with mongod's
projection parser under its ban on computed fields, so a projection that
mixes inclusion and exclusion, computes a field, collides two paths or uses
`$elemMatch` or a positional path is refused with mongod 8.2.11's code and
message, instead of being accepted and built into an index.

#### Fixed

- Fixes RM-794 (tests/backlog/test_rm_index_spec_fidelity.py::test_a_wildcard_projection_is_parsed_as_a_projection_is)
