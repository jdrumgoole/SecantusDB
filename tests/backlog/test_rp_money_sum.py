"""`sum(money)` is `cash_pl` over the cents (RP-2126).

PostgreSQL 15's `sum(money)` keeps an `int8` of cents and adds with an
overflow check: past the range of `money` it raises 22003, `money out of
range`. This server summed the values as numerics, so past that range it
answered a number, rendered without its currency sign. Found while giving
`sum(money)` a transition state (RP-1227). Every case is a `VALUES` list:
nothing is created on the reference server.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import pg_answer

_MAX = "'92233720368547758.07'::money"
_MIN = "'-92233720368547758.08'::money"

_CASES = [
    # Past either end, as an aggregate, a DISTINCT one and a window.
    f"select sum(x)::text from (values ({_MAX}), ('0.01'::money)) v(x)",
    f"select sum(x)::text from (values ({_MIN}), ('-0.01'::money)) v(x)",
    f"select sum(distinct x)::text from (values ({_MAX}), ('0.01'::money)) v(x)",
    f"select (sum(x) over ())::text from (values ({_MAX}), ('0.01'::money)) v(x)",
    # At the edge, and back inside it.
    f"select sum(x)::text from (values ({_MAX}), ('-0.01'::money), ('0.01'::money)) v(x)",
    # The ordinary answers beside them: a NULL skipped, none at all, groups.
    "select sum(x)::text from (values ('1.25'::money), ('2.50'::money), (null)) v(x)",
    "select sum(x)::text from (values (null::money)) v(x)",
    "select g, sum(x)::text from (values (1, '1'::money), (1, '2'::money), (2, '5'::money))"
    " v(g, x) group by g order by g",
    "select (sum(x) over (order by x))::text from (values ('1.10'::money), ('2.20'::money)) v(x)",
]


@pytest.mark.backlog_fixed("RP-2126")
@pytest.mark.parametrize("sql", _CASES)
def test_a_money_sum_past_its_range_is_22003(rust_pg: Any, pg15: Any, sql: str) -> None:
    with rust_pg.connect() as conn:
        conn.autocommit = True
        ours = pg_answer(conn, sql)
    assert ours == pg_answer(pg15, sql)
