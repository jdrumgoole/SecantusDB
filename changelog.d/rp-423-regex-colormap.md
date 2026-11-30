### A regex's word boundaries work, and its estimate uses PostgreSQL's colormap

On the Rust PostgreSQL server, `\m`, `\M`, `\y` and `\Y` in a regex were
refused as an invalid regular expression. The older spellings `[[:<:]]`
and `[[:>:]]` were accepted but never matched, so a query using them
silently lost rows: `'ab cd' ~ '[[:<:]]cd'` was false. All six now work in
the operators, in a table's `WHERE` and in every regex function. A letter
outside ASCII counts as a word character, as it does in PostgreSQL under a
UTF-8 locale. `regexp_split_to_array`, `regexp_split_to_table` and global
matching also had bugs, which are fixed below. Before these fixes, 2,869
of 4,004 comparisons of regexes, strings and functions (chosen around word
boundaries) differed from PostgreSQL 15.20. After them, none of a larger
set of 5,868 does.

`EXPLAIN` now estimates a scan filtered by a regex with a lookaround of a
set, a negative lookaround, a word boundary or a loop of constraints.
Each used to print zeros. The regex's fixed prefix now comes from a port
of PostgreSQL's colormap (`regc_color.c`) and of how it breaks constraint
loops, replacing an approximation that gave up on them. Over 12,475
generated regexes that PostgreSQL 15.20 compiles, the prefix is
PostgreSQL's in every one. Of 1,316 more, generated to be full of
constraint loops, 1,097 match and the other 219 reach a size cap and still
print zeros (RP-1305). None gives a different prefix.

#### Fixed

- The word boundaries `\m`, `\M`, `\y`, `\Y`, `[[:<:]]` and `[[:>:]]`.
  Fixes RP-1487
  (tests/backlog/test_rp_found_rp423.py::test_word_boundaries,
  tests/backlog/test_rp_found_rp423.py::test_a_word_boundary_in_a_where).
- `regexp_split_to_array` and `regexp_split_to_table` refused a lookaround
  or a back reference, and splitting an empty string on an empty regex
  gave an empty array instead of one empty string. Fixes RP-1488
  (tests/backlog/test_rp_found_rp423.py::test_splits).
- With the `g` flag, `regexp_replace` and `regexp_matches` skipped an empty
  match straight after a non-empty one, and so did `regexp_count`:
  `regexp_replace('ab cd', 'b?', '<>', 'g')` is `<>a<><> <>c<>d<>`. Fixes
  RP-1489
  (tests/backlog/test_rp_found_rp423.py::test_an_empty_match_may_follow_a_match).
- `explain select * from w where c ~ '^w(?=[0-9])00'` printed
  `cost=0.00..0.00 rows=0`, and now prints `cost=0.00..18.50 rows=91`.
  Fixes RP-423, in part
  (tests/backlog/test_rp_explain_costs.py::test_plan[estimate of a regex match with a lookahead of a set],
  tests/backlog/test_rp_explain_costs.py::test_plan[estimate of a regex match with a negative lookahead],
  tests/backlog/test_rp_explain_costs.py::test_plan[estimate of a regex match with a negative lookbehind of a set],
  tests/backlog/test_rp_explain_costs.py::test_plan[estimate of a regex match with a word boundary],
  tests/backlog/test_rp_explain_costs.py::test_plan[estimate of a regex match with a word start],
  tests/backlog/test_rp_explain_costs.py::test_plan[estimate of a regex match with a loop of constraints]).
  What is left of it is the estimate for an expression over a type other
  than an integer or a string, `ts_rewrite` among them.
