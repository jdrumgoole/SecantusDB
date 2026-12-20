### The PostgreSQL server's EXPLAIN renderers read its flags alone

An internal change to the Rust PostgreSQL server, with no change a client
can see. The EXPLAIN renderers (text, JSON, YAML, XML) now take
`RenderFlags` (`VERBOSE`, `COSTS`, `TIMING`, `SUMMARY`) in place of the
whole `ExplainOptions`, so the compiler holds a printed tree, the planner
port's included, to the flags its EXPLAIN was given and never to the
facts its analysis found (`tasks/plan-pg-planner-port.md`, slice 1, PR 6).

#### Changed

- `explain::render_text`, `render_json`, `render_yaml` and `render_xml`
  take `&RenderFlags`.
