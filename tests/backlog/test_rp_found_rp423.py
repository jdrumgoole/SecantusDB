"""What working RP-423 (a regex estimate over a back reference) found:

- a back reference was an invalid regex outside a WHERE: the scalar
  evaluator and the regex builtins compiled with a linear engine that
  refuses it (RP-1022, fixed: they fall back to a backtracking one);
- a back reference under `~*` compared case-sensitively (RP-1022, fixed:
  fancy-regex 0.20);
- a director or an embedded option was an invalid regex, and `.` did not
  match a newline (RP-1122, fixed: every regex compiles from
  `regex_flavour::compile_source`);
- an invalid regex was 22P02 with the `regex` crate's message, or accepted
  (RP-1123, fixed: `regcomp.rs` runs PostgreSQL's parser in front of the
  engines);
- a word boundary was 22P02, or for `[[:<:]]` never matched (RP-1487,
  fixed: it is spelled out as lookarounds);
- `regexp_split_to_array` and `regexp_split_to_table` refused a lookaround
  or a back reference (RP-1488, fixed);
- an empty match just after a match was skipped (RP-1489, fixed);
- a regex past `REG_MAX_COMPILE_SPACE` was accepted, and a long compile
  could not be cancelled (RP-1305, fixed in part); one whose NFA walks
  recurse past `max_stack_depth` still is (RP-1305, open);
- planning a statement whose expression casts a column to `tsquery` sends
  `text-search query doesn't contain lexemes: ""` NOTICEs, from EXPLAIN and
  PREPARE alike, which run nothing; PostgreSQL 15.20 sends none (RP-1783,
  open; measured on a private 15.20 cluster, as the statement needs a
  table).

An answer is the rows and the column names, or `(sqlstate, message,
position)` for an error. Measured on PostgreSQL 15.19 (the shared reference
on port 5415; RP-1122 and RP-1123 on 15.20, its upgrade): every statement
is VALUES-only.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> str:
    return _dsn(rust_pg) + " dbname=postgres"


def answer(dsn: str, query: str) -> Any:
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            cur = c.execute(query)
        except psycopg.Error as e:
            return (e.sqlstate, e.diag.message_primary, e.diag.statement_position)
        return (cur.fetchall(), [d.name for d in cur.description or []])


BACK_REFERENCES = {
    r"select 'abab' ~ '(ab)\1' as m": ([(True,)], ["m"]),
    r"select regexp_replace('abab', '(ab)\1', 'X') as r": ([("X",)], ["r"]),
    r"select regexp_match('xabab', '(ab)\1') as r": ([(["ab"],)], ["r"]),
    r"select 'abac' ~ '(ab)\1' as m": ([(False,)], ["m"]),
    r"select regexp_replace('ababxcdcd', '(\w\w)\1', '[\1]', 'g') as r": (
        [("[ab]x[cd]",)],
        ["r"],
    ),
    r"select regexp_matches('ababcdcd', '(\w\w)\1', 'g') as r": (
        [(["ab"],), (["cd"],)],
        ["r"],
    ),
    r"select regexp_count('ababab abab', '(ab)\1') as n": ([(2,)], ["n"]),
    r"select regexp_instr('xxabab', '(ab)\1') as n": ([(3,)], ["n"]),
    r"select regexp_substr('xxabab', '(ab)\1') as r": ([("abab",)], ["r"]),
    r"select regexp_replace('ababab', '(ab)\1', 'Y', 2) as r": ([("abY",)], ["r"]),
    r"select substring('xabab' from '(ab)\1') as r": ([("ab",)], ["r"]),
}


@pytest.mark.backlog_fixed("RP-1022")
@pytest.mark.parametrize("query", list(BACK_REFERENCES))
def test_a_back_reference_outside_a_where(query: str, dsn: str) -> None:
    assert answer(dsn, query) == BACK_REFERENCES[query]


# fancy-regex 0.14 compared a back reference byte for byte even under
# `(?i)`; 0.20 folds it. The WHERE path (`secantus-core`) runs the same
# engine. ASCII only: the reference's database is `ctype C`, which folds no
# other letter.
CASE_INSENSITIVE = {
    r"select 'ABab' ~* '(ab)\1' as m": ([(True,)], ["m"]),
    r"select 'ABab' ~ '(?i)(ab)\1' as m": ([(True,)], ["m"]),
    r"select 'abAB' !~* '(ab)\1' as m": ([(False,)], ["m"]),
    r"select 'ABab' ~ '(ab)\1' as m": ([(False,)], ["m"]),
    r"select regexp_replace('ABabX', '(ab)\1', 'Y', 'i') as r": ([("YX",)], ["r"]),
    r"select regexp_match('xAbaB', '(ab)\1', 'i') as r": ([(["Ab"],)], ["r"]),
    r"select regexp_count('ABab abAB', '(ab)\1', 1, 'i') as n": ([(2,)], ["n"]),
    r"select x from (values ('ABab'), ('abab'), ('abAB'), ('abcd')) v(x)"
    r" where x ~* '(ab)\1' order by x": ([("ABab",), ("abAB",), ("abab",)], ["x"]),
}


@pytest.mark.backlog_fixed("RP-1022")
@pytest.mark.parametrize("query", list(CASE_INSENSITIVE))
def test_a_case_insensitive_back_reference(query: str, dsn: str) -> None:
    """Under `~*` the back reference matched case-sensitively."""
    assert answer(dsn, query) == CASE_INSENSITIVE[query]


@pytest.mark.backlog_fixed("RP-1022")
def test_a_case_insensitive_back_reference_in_a_where(dsn: str) -> None:
    """A table's WHERE runs the pattern in `secantus-core`."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists r1022")
        c.execute("create table r1022 (x text)")
        c.execute("insert into r1022 values ('ABab'), ('abab'), ('abAB'), ('abcd')")
        rows = c.execute(r"select x from r1022 where x ~* '(ab)\1' order by x").fetchall()
        count = c.execute(r"select count(*) from r1022 where x !~* '(ab)\1'").fetchone()
    assert (rows, count) == ([("ABab",), ("abAB",), ("abab",)], (1,))


# A regex's flavour and flags (`regcomp.c`'s `prefixes()`): a `***`
# director, an ARE's embedded options, and the newline-insensitive default
# under which `.` matches a newline. Measured on PostgreSQL 15.20.
FLAVOURS = {
    r"select E'a\nb' ~ 'a.b' as m": ([(True,)], ["m"]),
    r"select regexp_replace(E'a\nb', 'a.b', 'X') as r": ([("X",)], ["r"]),
    r"select E'a\nb' ~ '(?n)a.b' as m": ([(False,)], ["m"]),
    r"select E'x\nab' ~ '(?n)^ab' as m": ([(True,)], ["m"]),
    r"select E'x\nab' ~ '(?p)^ab' as m": ([(False,)], ["m"]),
    r"select E'x\nab' ~ '(?w)^ab' as m": ([(True,)], ["m"]),
    r"select 'a.c' ~ '(?q)a.c' as m, 'abc' ~ '(?q)a.c' as n": ([(True, False)], ["m", "n"]),
    r"select '^w' ~ '***=^w' as m": ([(True,)], ["m"]),
    r"select 'w' ~ '***:(?i)W' as m": ([(True,)], ["m"]),
    r"select 'w0+' ~ '(?b)w0+' as m, 'w00' ~ '(?b)w0+' as n": ([(True, False)], ["m", "n"]),
    r"select 'wd' ~ '(?e)w\d' as m": ([(True,)], ["m"]),
    r"select 'W' ~* '(?c)w' as m": ([(False,)], ["m"]),
    # A function's options choose the flavour too: `q` is a literal string,
    # and `e`, as `parse_re_flags` reads it, a BRE.
    r"select regexp_replace('a', '(', 'b', 'q') as r": ([("a",)], ["r"]),
    r"select regexp_replace('a+', 'a+', 'b', 'e') as r": ([("b",)], ["r"]),
}


@pytest.mark.backlog_fixed("RP-1122")
@pytest.mark.parametrize("query", list(FLAVOURS))
def test_regex_flavours(query: str, dsn: str) -> None:
    """Each was 22P02 "unrecognized flag", or `f` for the newline."""
    assert answer(dsn, query) == FLAVOURS[query]


# `regcomp`'s refusals: 2201B with `pg_regerror`'s text. Measured on
# PostgreSQL 15.20.
INVALID = {
    "select 'a' ~ '(' as m": (
        "2201B",
        "invalid regular expression: parentheses () not balanced",
        None,
    ),
    "select 'a' ~ '(?z)a' as m": (
        "2201B",
        "invalid regular expression: invalid embedded option",
        None,
    ),
    "select 'a' ~ 'a{2,1}' as m": (
        "2201B",
        "invalid regular expression: invalid repetition count(s)",
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1123")
@pytest.mark.parametrize("query", list(INVALID))
def test_invalid_regexes(query: str, dsn: str) -> None:
    """Each was 22P02 with the `regex` crate's message, or `f`."""
    assert answer(dsn, query) == INVALID[query]


_PAREN = ("2201B", "invalid regular expression: parentheses () not balanced", None)

# The same refusal from every function that compiles a regex, under its
# options, and in the order PostgreSQL checks: a function's numbers come
# before its regex. Measured on PostgreSQL 15.20.
INVALID_ELSEWHERE = {
    "select regexp_replace('a', '(', 'b') as r": _PAREN,
    "select regexp_match('a', '(?z)') as r": (
        "2201B",
        "invalid regular expression: invalid embedded option",
        None,
    ),
    "select regexp_matches('a', '(', 'g') as r": _PAREN,
    "select regexp_split_to_array('a', '(') as r": _PAREN,
    "select * from regexp_split_to_table('a', '(') as r": _PAREN,
    "select regexp_count('a', '(') as n": _PAREN,
    "select regexp_like('a', '(', 'x') as m": _PAREN,
    "select substring('a' from '(') as r": _PAREN,
    "select 'a' similar to '%(' as m": _PAREN,
    "select 'a' !~ '(' as m": _PAREN,
    "select 'a' ~* '(' as m": _PAREN,
    # `q` with `x` or `n` is `pg_regcomp`'s REG_INVARG.
    "select regexp_replace('a', 'a', 'b', 'qx') as r": (
        "2201B",
        "invalid regular expression: invalid argument to regex function",
        None,
    ),
    "select regexp_count('a', '(', 0) as n": (
        "22023",
        'invalid value for parameter "start": 0',
        None,
    ),
    "select regexp_instr('a', '(', 1, 0) as n": (
        "22023",
        'invalid value for parameter "n": 0',
        None,
    ),
    "select null::text ~ '(' as m": ([(None,)], ["m"]),
}


@pytest.mark.backlog_fixed("RP-1123")
@pytest.mark.parametrize("query", list(INVALID_ELSEWHERE))
def test_invalid_regexes_elsewhere(query: str, dsn: str) -> None:
    """The functions and the other operators: 22P02, the engine's text, or
    a match."""
    assert answer(dsn, query) == INVALID_ELSEWHERE[query]


# A jsonpath's `like_regex` is compiled as the path is read. PostgreSQL
# also points at the literal (RP-1236's, pinned in
# `test_rp_jsonpath_input_errors.py`); the code and the message are this
# item's. Measured on PostgreSQL 15.20.
INVALID_JSONPATH = {
    """select '$ ? (@ like_regex "(")'::jsonpath as p""": _PAREN[:2],
    """select jsonb_path_query('"a"', '$ ? (@ like_regex "a{2,1}")') as p""": (
        "2201B",
        "invalid regular expression: invalid repetition count(s)",
    ),
}


@pytest.mark.backlog_fixed("RP-1123")
@pytest.mark.parametrize("query", list(INVALID_JSONPATH))
def test_an_invalid_like_regex(query: str, dsn: str) -> None:
    """A jsonpath's invalid regex was 2201B with the `regex` crate's text."""
    assert answer(dsn, query)[:2] == INVALID_JSONPATH[query]


@pytest.mark.backlog_fixed("RP-1123")
def test_an_invalid_regex_in_a_where_is_refused_at_plan_time(dsn: str) -> None:
    """PostgreSQL's planner compiles a regex for its fixed prefix
    (`regex_fixed_prefix`), so a scan's invalid regex is refused before a
    row is read: over an empty table, and by EXPLAIN. Here a filter lowered
    to a `$regex` matched nothing for `a{2,1}`."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists r1123")
        c.execute("create table r1123 (x text)")
        got = []
        for q in (
            "select * from r1123 where x ~ 'a{2,1}'",
            "explain select * from r1123 where x ~ '('",
            "delete from r1123 where x ~ '[a'",
        ):
            try:
                c.execute(q)
                got.append(None)
            except psycopg.Error as e:
                got.append((e.sqlstate, e.diag.message_primary))
        c.execute("drop table r1123")
    assert got == [
        ("2201B", "invalid regular expression: invalid repetition count(s)"),
        ("2201B", "invalid regular expression: parentheses () not balanced"),
        ("2201B", "invalid regular expression: brackets [] not balanced"),
    ]


# A regex whose NFA walks recurse past `max_stack_depth` is `REG_ETOOBIG`
# (`STACK_TOO_DEEP` in `duptraverse` and its kin), not one past the space
# budget (15.20, with the default 2MB: `(?:a{255}){168}` compiles,
# `(?:a{255}){169}` does not; at 1MB `{85}` is refused, at 4MB `{255}`
# compiles): `(?:a{100}){100}` compiles, `(?:a{255}){255}` does not.
TOO_COMPLEX = {
    "select 'a' ~ '^(?:a{255}){255}' as m": (
        "2201B",
        "invalid regular expression: regular expression is too complex",
        None,
    ),
    "select regexp_replace('a', '(?:a{255}){255}', 'x') as r": (
        "2201B",
        "invalid regular expression: regular expression is too complex",
        None,
    ),
    "select 'a' ~ '(?:a{100}){100}' as m": ([(False,)], ["m"]),
}


@pytest.mark.backlog("RP-1305")
@pytest.mark.parametrize("query", list(TOO_COMPLEX))
def test_a_regex_too_complex_to_compile(query: str, dsn: str) -> None:
    assert answer(dsn, query) == TOO_COMPLEX[query]


TOO_BIG = ("2201B", "invalid regular expression: regular expression is too complex", None)

# A regex whose NFAs outgrow `REG_MAX_COMPILE_SPACE` -- the batches of
# states and arcs `newstate` and `allocarc` allocate, 172,000,000 bytes'
# worth -- is `REG_ETOOBIG`: in `nfatree`'s copy (`{255}`), in a
# lookbehind constraint's, or in the constraint-loop passes. Measured on
# PostgreSQL 15.20 (`{154}` of the ten letters is the last that compiles;
# the crate's tests pin the space each stage holds, to the byte).
PAST_THE_BUDGET = {
    "select 'a' ~ '(?:a*b*c*d*e*f*g*h*i*j*){255}' as m": TOO_BIG,
    "select regexp_replace('a', '(?:a*b*c*d*e*f*g*h*i*j*){255}', 'x') as r": TOO_BIG,
    r"select 'a' ~ '(?:\y(?:ab|cd)*\Y){20}' as m": TOO_BIG,
    "select 'a' ~ '(?<=(?:a*b*c*d*e*f*g*h*i*j*){240})a' as m": TOO_BIG,
    "select 'a' ~ '(?:a*b*c*d*e*f*g*h*i*j*){10}' as m": ([(True,)], ["m"]),
}


@pytest.mark.backlog_fixed("RP-1305")
@pytest.mark.parametrize("query", list(PAST_THE_BUDGET))
def test_a_regex_past_the_compile_space(query: str, dsn: str) -> None:
    """Each refused one was accepted: the NFA port had its own caps."""
    assert answer(dsn, query) == PAST_THE_BUDGET[query]


@pytest.mark.backlog_fixed("RP-1305")
def test_a_long_regex_compile_is_cancelled(dsn: str) -> None:
    """A regex that takes seconds to compile stops at a statement timeout
    (`newstate` and `newarc` ask `CANCEL_REQUESTED`); 15.20 answers 57014
    after the second, as the compile would run on for half a minute."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("set statement_timeout = '1s'")
        with pytest.raises(psycopg.errors.QueryCanceled) as e:
            c.execute("select 'a' ~ '(?:a*b*c*d*e*f*g*h*i*j*){150}'")
        assert e.value.diag.message_primary == "canceling statement due to statement timeout"
        assert c.execute("select 1").fetchall() == [(1,)]


# A word boundary: `\m`, `\M`, `\y`, `\Y` and the older `[[:<:]]` and
# `[[:>:]]`. Measured on PostgreSQL 15.20.
BOUNDARIES = {
    r"select 'ab cd' ~ '\mcd' as m, 'ab cd' ~ '\md' as n": ([(True, False)], ["m", "n"]),
    r"select 'ab cd' ~ 'ab\M' as m, 'abc' ~ 'ab\M' as n": ([(True, False)], ["m", "n"]),
    r"select 'ab cd' ~ '\yab\y' as m, 'a_b' ~ 'a\y' as n": ([(True, False)], ["m", "n"]),
    r"select 'ab' ~ 'a\Yb' as m, '' ~ '\Y' as n, '' ~ '\y' as o": (
        [(True, True, False)],
        ["m", "n", "o"],
    ),
    r"select 'ab cd' ~ '[[:<:]]cd' as m, 'ab cd' ~ 'a[[:>:]]' as n": ([(True, False)], ["m", "n"]),
    r"select 'ab cd' ~ '(?b)\<cd\>' as m, 'ab' !~* '\mAB\M' as n": ([(True, False)], ["m", "n"]),
    r"select '\mab' ~ '***=\mab' as m, 'mab' ~ '(?e)\mab' as n": ([(True, True)], ["m", "n"]),
    r"select regexp_replace('ab cd', '\m', '<', 'g') as r": ([("<ab <cd",)], ["r"]),
    r"select regexp_replace('ab cd', '\Y', '-', 'g') as r": ([("a-b c-d",)], ["r"]),
    r"select regexp_matches('ab cd', '\m\w+\M', 'g') as r": ([(["ab"],), (["cd"],)], ["r"]),
    r"select regexp_count('ab cd', '\y') as n, regexp_instr('ab cd', '\mc') as i": (
        [(4, 4)],
        ["n", "i"],
    ),
    r"select 'ab' similar to '\mab\M' as m": ([(True,)], ["m"]),
}


@pytest.mark.backlog_fixed("RP-1487")
@pytest.mark.parametrize("query", list(BOUNDARIES))
def test_word_boundaries(query: str, dsn: str) -> None:
    """Each was 22P02 "regex parse error", or with `[[:<:]]` a false `f`."""
    assert answer(dsn, query) == BOUNDARIES[query]


# An empty match at either end of the string, or just after the match
# before it, splits nothing (`setup_regexp_matches`). Measured on
# PostgreSQL 15.20.
SPLITS = {
    r"select regexp_split_to_array('ab cd', '\m') as r": ([(["ab ", "cd"],)], ["r"]),
    r"select regexp_split_to_array('abac', '(?<=a)') as r": ([(["a", "ba", "c"],)], ["r"]),
    r"select regexp_split_to_array('w0001', '^w(?!x)0') as r": ([(["", "001"],)], ["r"]),
    r"select regexp_split_to_array('ababcd', '(ab)\1') as r": ([(["", "cd"],)], ["r"]),
    r"select regexp_split_to_array('', '') as r": ([([""],)], ["r"]),
    r"select regexp_split_to_array('a b', '\s*') as r": ([(["a", "b"],)], ["r"]),
    r"select regexp_split_to_array('abc', 'x*') as r": ([(["a", "b", "c"],)], ["r"]),
    r"select regexp_split_to_array('abc', '$') as r": ([(["abc"],)], ["r"]),
    r"select * from regexp_split_to_table('a1b', '(?=1)') as r": ([("a",), ("1b",)], ["r"]),
}


@pytest.mark.backlog_fixed("RP-1488")
@pytest.mark.parametrize("query", list(SPLITS))
def test_splits(query: str, dsn: str) -> None:
    """The splits compiled with the linear engine alone, so a lookaround, a
    word boundary or a back reference was 22P02; and an empty string split
    on an empty regex was an empty array."""
    assert answer(dsn, query) == SPLITS[query]


# PostgreSQL searches again where the last match ended, so an empty match
# may follow one that is not empty. Measured on PostgreSQL 15.20.
EMPTY_MATCHES = {
    r"select regexp_replace('ab cd', 'b?', '<>', 'g') as r": ([("<>a<><> <>c<>d<>",)], ["r"]),
    r"select regexp_matches('xa', 'x*', 'g') as r": ([(["x"],), ([""],), ([""],)], ["r"]),
    r"select regexp_count('a b', '\s*') as n": ([(4,)], ["n"]),
    r"select regexp_replace('abc', '', '-', 'g') as r": ([("-a-b-c-",)], ["r"]),
}


@pytest.mark.backlog_fixed("RP-1489")
@pytest.mark.parametrize("query", list(EMPTY_MATCHES))
def test_an_empty_match_may_follow_a_match(query: str, dsn: str) -> None:
    """The empty match just after a match was skipped."""
    assert answer(dsn, query) == EMPTY_MATCHES[query]


WHERE_BOUNDARIES = [
    ["ab", "\xe9 ab"],
    ["ab", "\xe9 ab"],
    ["ab", "\xe9 ab"],
    ["a_b", "ab", "\xe9 ab", "\xe9ab"],
    ["", "a_b", "ab", "\xe9 ab", "\xe9ab"],
]


@pytest.mark.backlog_fixed("RP-1487")
def test_a_word_boundary_in_a_where(dsn: str) -> None:
    """A table's WHERE runs the pattern in `secantus-core`, whose `\\b` is
    over ASCII: a letter past it is a word character here too, as it is in
    a select list (15.20 under `C.UTF-8`)."""
    where, select = [], []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists r1487")
        c.execute("create table r1487 (x text)")
        c.execute("insert into r1487 values ('ab'), ('\u00e9ab'), ('\u00e9 ab'), ('a_b'), ('')")
        for p in (r"\mab", r"\yab\y", r"[[:<:]]ab", r"\M", r"\Y"):
            rows = c.execute(
                "select x from r1487 where x ~ '" + p + '\' order by x collate "C"'
            ).fetchall()
            where.append([r[0] for r in rows])
            rows = c.execute(
                "select x, x ~ '" + p + '\' from r1487 order by x collate "C"'
            ).fetchall()
            select.append([r[0] for r in rows if r[1]])
        c.execute("drop table r1487")
    assert where == WHERE_BOUNDARIES
    assert select == WHERE_BOUNDARIES


@pytest.fixture(scope="module")
def rp1783_dsn(rust_pg: object) -> Iterator[str]:
    base = _dsn(rust_pg)
    with psycopg.connect(base + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp1783_notices")
        c.execute("create database rp1783_notices")
    yield base + " dbname=rp1783_notices"


def notices_of(dsn: str, statement: str) -> list[str]:
    """The NOTICEs `statement` sends over a small text table `w`."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists w")
        c.execute("create table w (a int, c text)")
        c.execute(
            "insert into w select g, 'w' || lpad(g::text, 4, '0') from generate_series(1, 10) g"
        )
        seen: list[str] = []
        c.add_notice_handler(lambda d: seen.append(d.message_primary or ""))
        c.execute(statement)
        return seen


@pytest.mark.backlog_fixed("RP-1783")
@pytest.mark.parametrize(
    "statement",
    [
        "explain select * from w where numnode(c::tsquery) = 1",
        "explain select numnode(c::tsquery) from w",
        "prepare q as select * from w where numnode(c::tsquery) = 1",
    ],
)
def test_planning_a_cast_to_tsquery_sends_no_notice(rp1783_dsn: str, statement: str) -> None:
    """Nothing is executed, so no tsquery is parsed: 15.20 sends no
    NOTICE. The planner parsed an empty one, four times."""
    assert notices_of(rp1783_dsn, statement) == []


def notices_fetched(dsn: str, statement: str) -> list[str]:
    """The NOTICEs `statement` sends when its rows are fetched."""
    with psycopg.connect(dsn, autocommit=True) as c:
        seen: list[str] = []
        c.add_notice_handler(lambda d: seen.append(d.message_primary or ""))
        c.execute(statement).fetchall()
        return seen


@pytest.mark.backlog_fixed("RP-1783")
def test_an_empty_tsquery_value_sends_one_notice_per_cast(rp1783_dsn: str) -> None:
    """A tsquery VALUE read again (a function's argument, an operand of
    `@@` or `=`) raises nothing: only the cast that made it does, once per
    row, as PostgreSQL 15.20 does. Each of these sent two before RP-1783."""
    with psycopg.connect(rp1783_dsn, autocommit=True) as c:
        c.execute("drop table if exists w2")
        c.execute("create table w2 (a int, c text)")
        c.execute("insert into w2 values (1, ''), (2, 'x')")
    for statement in [
        "select numnode(c::tsquery) from w2",
        "select * from w2 where numnode(c::tsquery) = 1",
        "select to_tsvector('a') @@ c::tsquery from w2",
        "select c::tsquery = 'a'::tsquery from w2",
    ]:
        seen = notices_fetched(rp1783_dsn, statement)
        assert seen == ['text-search query doesn\'t contain lexemes: ""'], statement
