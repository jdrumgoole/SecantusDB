"""What working RP-1235 (a `$` in a table's WHERE read as PCRE's) found:

- a foreign key over an unsized `bpchar` column found a key ending in a
  newline as equal to the same key without it, both when a child row was
  checked against its parent and when a parent row's delete looked for
  its children (RP-1849, 2026-12-03). The key lookup matched the written
  value with `^<key> *$`, which `secantus-core` reads as PCRE, whose `$`
  also matches before a final newline.

Measured on PostgreSQL 15.20 (a private cluster: the tests create tables).
"""

from __future__ import annotations

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> str:
    return _dsn(rust_pg) + " dbname=postgres"


def _tables(c: psycopg.Connection, parents: str) -> None:
    c.execute("drop table if exists ch1849")
    c.execute("drop table if exists p1849")
    c.execute("create table p1849 (id int primary key, c bpchar unique)")
    c.execute(f"insert into p1849 values {parents}")
    c.execute("create table ch1849 (c bpchar references p1849(c))")


@pytest.mark.backlog_fixed("RP-1849")
def test_a_bpchar_foreign_key_is_not_found_before_a_newline(dsn: str) -> None:
    """A child `'a'` was accepted against a parent holding only `E'a\\n'`."""
    with psycopg.connect(dsn, autocommit=True) as c:
        _tables(c, r"(1, E'a\n')")
        with pytest.raises(psycopg.errors.ForeignKeyViolation) as err:
            c.execute("insert into ch1849 values ('a')")
        assert err.value.diag.message_primary == (
            'insert or update on table "ch1849" violates foreign key constraint "ch1849_c_fkey"'
        )
        assert err.value.diag.message_detail == 'Key (c)=(a) is not present in table "p1849".'
        assert c.execute("select count(*) from ch1849").fetchone() == (0,)


@pytest.mark.backlog_fixed("RP-1849")
def test_a_bpchar_parent_s_delete_finds_no_child_ending_in_a_newline(dsn: str) -> None:
    """Deleting the parent `'a'` was refused for a child holding `E'a\\n'`."""
    with psycopg.connect(dsn, autocommit=True) as c:
        _tables(c, r"(1, 'a'), (2, E'a\n')")
        c.execute(r"insert into ch1849 values (E'a\n')")
        c.execute("delete from p1849 where id = 1")
        assert c.execute("select array_agg(id order by id) from p1849").fetchone() == ([2],)
