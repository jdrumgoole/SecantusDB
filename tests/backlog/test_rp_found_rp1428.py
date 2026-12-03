"""Found while working RP-1428: array literals whose answer, not only
their DETAIL, differed from PostgreSQL's `array_in`. Each answer was
measured on PostgreSQL 15.20 (2026-12-03)."""

from __future__ import annotations

from typing import Any

import psycopg
import pytest


def _answer(pg: Any, literal: str) -> tuple:
    try:
        row = pg.execute("SELECT %s::text::int[]::text", (literal,)).fetchone()
        return ("ok", row[0])
    except psycopg.Error as e:
        return (e.sqlstate, e.diag.message_primary)


@pytest.mark.backlog_fixed("RP-1822")
@pytest.mark.parametrize("literal", ["{{{{{{{1}}}}}}}", "[1][1][1][1][1][1][1]={1}"])
def test_an_array_literal_past_six_dimensions(pg: Any, literal: str) -> None:
    """A seventh dimension, by braces or by decoration, is `MAXDIM`'s
    54000. `secantusd-pg` accepted the first and answered the second with
    22P02 until 2026-12-03."""
    assert _answer(pg, literal) == (
        "54000",
        "number of array dimensions (7) exceeds the maximum allowed (6)",
    )


@pytest.mark.backlog_fixed("RP-1823")
@pytest.mark.parametrize(
    ("literal", "expected"),
    [
        ("[1-2]={1}", "{1}"),
        ("[99999999999:99999999999]={1}", "[1215752191:1215752191]={1}"),
    ],
)
def test_a_dimension_bound_is_read_as_atoi_reads_it(pg: Any, literal: str, expected: str) -> None:
    """`array_in` reads a bound with `atoi`: the leading number of the
    digits-and-signs run, a `long` truncated to an `int`. `secantusd-pg`
    refused both (22P02, 54000) until 2026-12-03."""
    assert _answer(pg, literal) == ("ok", expected)


@pytest.mark.backlog_fixed("RP-1824")
def test_uneven_nesting_places_elements_as_read_array_str_does(pg: Any) -> None:
    """`ArrayCount` finds three dimensions [2][1][1] and `ReadArrayStr`
    places each element by its brace indexes. `secantusd-pg` returned the
    ragged `{{1},{{2}}}` until 2026-12-03."""
    assert _answer(pg, "{{1},{{2}}}") == ("ok", "{{{1}},{{2}}}")
