### A regex past PostgreSQL's compile-space budget is refused, and a long regex compile can be cancelled

`secantusd-pg` now builds every regex's NFA as PostgreSQL 15.20's
`pg_regcomp` does and counts the space it takes, so a regex that outgrows
PostgreSQL's budget is refused with PostgreSQL's error at the same size,
where it was accepted before.

#### Fixed

- A regex whose NFAs outgrow `REG_MAX_COMPILE_SPACE` is 2201B "invalid
  regular expression: regular expression is too complex", as on
  PostgreSQL 15.20. The space is counted the way PostgreSQL counts it:
  its batches of states and arcs (`STATEBATCHSIZE` / `ARCBATCHSIZE`,
  doubling from 32 states and 64 arcs up to 1,024), its freelists, and
  every stage that holds space. Those stages are the parse, `nfatree`'s
  copy, each lookaround constraint's copy (with `makesearch` for a
  lookbehind), and the main NFA's `optimize` and `makesearch`, which was
  newly ported. The peak space of eleven regexes matches a 15.20 build's
  own `spaceused` to the byte, and `(?:a*b*c*d*e*f*g*h*i*j*){155}` is the
  first of its family refused, as it is on 15.20.
- The regex estimate's own size caps (20,000 states, 1,000,000 arcs) are
  gone: a large regex that PostgreSQL compiles now gets its fixed-prefix
  estimate, where EXPLAIN printed zeros.
- A regex that takes seconds to compile stops at a cancel or a statement
  timeout with 57014. Like PostgreSQL, `newstate` and `newarc` check for a
  pending cancel (`REG_CANCEL`).
- The parser's check of a regex keeps its answer for the 32 regexes used
  most recently, most recent first, as `RE_compile_and_cache` keeps
  compiled regexes. A regex applied to each row of a scan is not
  rebuilt for every row.
- Fixes RP-1305 in part
  (`tests/backlog/test_rp_found_rp423.py::test_a_regex_past_the_compile_space`,
  `test_a_long_regex_compile_is_cancelled`; and
  `regnfa::tests::the_space_a_regex_holds_is_postgres`). RP-1305 stays
  open for the other cause of the same error: a regex whose NFA walks
  recurse past `max_stack_depth` (`(?:a{255}){255}`). That remainder needs a
  decision.
