### A regex's estimate reads its fixed prefix from PostgreSQL's own NFA

The Rust PostgreSQL server now builds a regex's NFA the way PostgreSQL's
`regcomp` builds and optimises it, and reads the fixed prefix that a
`~` / `~*` estimate (and its index bounds) rests on from that NFA, as
`pg_regprefix` does. The previous version walked the regex's text and
carried one special case per shape PostgreSQL had been measured on.

#### Fixed

- A regex with a `^` inside an optional or starred group (`^(?:^w0)?1`,
  `(?:^w)?0`, `^(^w)*0`) is estimated as PostgreSQL 15.20 estimates it,
  where EXPLAIN printed zeros.
- So is a regex with `$`, `\A` or `\Z` anywhere in it, a lookahead or
  lookbehind of one character (`^a(?=b)` is prefix `ab`), a lookahead the
  prefix stops at, a non-greedy quantifier beside a greedy one, and a back
  reference to a quantified group.
- A character above U+07FF ends a regex's prefix, as PostgreSQL's high
  colormap makes it: `^€a` has none, `^aé€` is `aé`.
- A bracket a lookahead's character splits (`^(?=a)[ab]+$`) gives that
  character as its prefix.

Fixes RP-423 in part (tests/backlog/test_rp_explain_costs.py::test_plan[estimate of a regex match with an anchor in an optional group]; `regnfa::tests::prefixes_match_postgres`). Files RP-1305 (tests/backlog/test_rp_found_rp423.py::test_a_regex_too_complex_to_compile).
