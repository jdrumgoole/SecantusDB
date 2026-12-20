"""The admin console of `secantusd-mdb`, driven in a real browser.

`tests/test_rust_admin_console.py` asks for the console's pages over HTTP with
the standard library. That cannot see what only a browser does: the headers
Chrome puts on a form, htmx reading `hx-headers` and swapping a reply into the
page, Alpine enabling a button. On 2026-12-20 every form of the console was
refused with 403 in Chromium (a page served `Referrer-Policy: no-referrer`
submits with `Origin: null`) while that file passed in full, the login under
`--auth` included.

So this file starts the real binary and clicks through the console in headless
Chromium (Playwright): each form and modal is used as an operator would use
it, the result is read back with pymongo, and a script error or a dialog on
any page fails the test.

Skipped unless the binary is built (`./inv rust-binary-build`), or
`SECANTUSDB_BIN` names one, and unless Playwright and its Chromium are
installed (`uv sync --extra screenshots`, `uv run playwright install
chromium`). CI sets `SECANTUS_REQUIRE_BROWSER=1`, which turns a missing
Playwright or browser from a skip into a failure: a lane that is meant to
drive a browser and has none must not pass.
"""

from __future__ import annotations

import json
import os
import re
import time
from collections.abc import Iterator
from dataclasses import dataclass, field
from typing import Any

import pytest

from tests.test_rust_admin_console import _BIN, Server, _create_users, server

pymongo = pytest.importorskip("pymongo")

#: Set by the CI step that installs the browser: no skip for a missing one.
_REQUIRED = os.environ.get("SECANTUS_REQUIRE_BROWSER") == "1"

try:
    from playwright.sync_api import sync_playwright
except ImportError:  # pragma: no cover - depends on the environment
    if _REQUIRED:
        raise
    sync_playwright = None

if _REQUIRED and _BIN is None:
    # The lane that must drive a browser must have the server to drive.
    raise RuntimeError("SECANTUS_REQUIRE_BROWSER=1 and no secantusd-mdb binary is built")

pytestmark = [
    pytest.mark.skipif(
        _BIN is None,
        reason="secantusd-mdb not built (./inv rust-binary-build, or set SECANTUSDB_BIN)",
    ),
    pytest.mark.skipif(
        sync_playwright is None,
        reason="Playwright is not installed (uv sync --extra screenshots)",
    ),
]

#: An `_id` that would end a quoted string in a script expression.
QUOTED_ID = 'it\'s "quoted"'


@pytest.fixture(scope="module")
def chromium() -> Iterator[Any]:
    """Headless Chromium for the module."""
    assert sync_playwright is not None
    with sync_playwright() as playwright:
        try:
            browser = playwright.chromium.launch(headless=True)
        except Exception as error:
            if _REQUIRED:
                raise
            pytest.skip(f"Chromium is not installed (uv run playwright install chromium): {error}")
        try:
            yield browser
        finally:
            browser.close()


@dataclass
class Tab:
    """One browser page, with what it did besides rendering."""

    page: Any
    #: `(method, path, status)` of every request that was not a GET.
    writes: list[tuple[str, str, int]] = field(default_factory=list)
    #: Request headers of those, in the same order.
    write_headers: list[dict[str, str]] = field(default_factory=list)
    #: Uncaught script errors and dialogs: any one fails the test.
    faults: list[str] = field(default_factory=list)


@pytest.fixture
def tab(chromium: Any) -> Iterator[Tab]:
    """A fresh browser context (no cookies), and at the end the check that no
    page of the test raised a script error or opened a dialog."""
    context = chromium.new_context()
    page = context.new_page()
    page.set_default_timeout(15_000)
    this = Tab(page)

    def on_response(response: Any) -> None:
        request = response.request
        if request.method != "GET":
            path = "/" + request.url.split("/", 3)[3]
            this.writes.append((request.method, path, response.status))
            this.write_headers.append(request.all_headers())

    def on_dialog(dialog: Any) -> None:
        this.faults.append(f"dialog: {dialog.message}")
        dialog.dismiss()

    page.on("response", on_response)
    page.on("pageerror", lambda error: this.faults.append(f"script error: {error}"))
    page.on("dialog", on_dialog)
    try:
        yield this
    finally:
        context.close()
    assert not this.faults, this.faults


@pytest.fixture(scope="module")
def console(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Server]:
    """A server with a console and `shop.orders`: five numbered documents and
    one whose `_id` holds quotes."""
    with server(tmp_path_factory.mktemp("admin-browser"), "--admin-port", "0") as srv:
        orders = srv.client["shop"]["orders"]
        orders.insert_many([{"_id": i, "item": f"widget {i}", "qty": i * 2} for i in range(5)])
        orders.insert_one({"_id": QUOTED_ID, "note": "quotes in the id"})
        yield srv


@pytest.fixture(scope="module")
def secured(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Server]:
    """A server started with `--auth`, with a console and the users `root`
    and `reader`."""
    with server(
        tmp_path_factory.mktemp("admin-browser-auth"), "--auth", "--admin-port", "0"
    ) as srv:
        _create_users(srv)
        yield srv


def open_console(tab: Tab, srv: Server, path: str = "/") -> None:
    """Follow the announced link (which sets the cookie), then go to `path`."""
    tab.page.goto(f"{srv.base}/?t={srv.token}")
    if path != "/":
        tab.page.goto(f"{srv.base}{path}")


def row(tab: Tab, text: str) -> Any:
    return tab.page.locator("tbody tr", has_text=text)


def test_a_form_creates_a_collection(tab: Tab, console: Server) -> None:
    """A plain form: the hidden token field, and the headers Chrome sends."""
    open_console(tab, console, "/db/shop")
    tab.page.get_by_role("button", name="Create collection").click()
    form = tab.page.locator("form[action$='/collections']")
    form.locator("input[name=name]").fill("made-in-a-browser")
    form.get_by_role("button", name="Create", exact=True).click()
    tab.page.wait_for_load_state("networkidle")

    assert tab.writes == [("POST", "/db/shop/collections", 303)], tab.writes
    assert "made-in-a-browser" in console.client["shop"].list_collection_names()
    assert "made-in-a-browser" in tab.page.locator("table").first.inner_text()
    # What the write check has to accept, pinned so a browser that changes it
    # is seen here: the origin is hidden on a no-referrer page.
    assert tab.write_headers[0].get("sec-fetch-site") == "same-origin"
    assert tab.write_headers[0].get("origin") in ("null", console.base)


def test_the_insert_page_inserts_documents(tab: Tab, console: Server) -> None:
    open_console(tab, console, "/insert")
    button = tab.page.get_by_role("button", name=re.compile("insert", re.I))
    assert button.is_disabled()
    tab.page.locator("input[name=db]").fill("shop")
    tab.page.locator("input[name=coll]").fill("inserted")
    tab.page.locator("textarea[name=docs]").fill(
        '[{"_id": 7, "from": "the insert page"}, {"_id": {"$numberLong": "8"}}]'
    )
    button.click()
    tab.page.wait_for_load_state("networkidle")

    assert [(m, s) for m, _, s in tab.writes] == [("POST", 200)], tab.writes
    stored = list(console.client["shop"]["inserted"].find().sort("_id"))
    assert stored == [{"_id": 7, "from": "the insert page"}, {"_id": 8}]


def test_the_edit_modal_saves_a_document(tab: Tab, console: Server) -> None:
    """htmx: the modal is swapped in, its save carries the token header, and
    the row is replaced in place."""
    open_console(tab, console, "/db/shop/orders")
    row(tab, "widget 1").get_by_role("button", name="Edit").click()
    editor = tab.page.locator("#modal textarea[name=body]")
    editor.wait_for()
    text = editor.input_value()
    assert '"$numberInt": "1"' in text, text
    editor.fill(text.replace("widget 1", "edited in a browser"))
    tab.page.locator("#modal").get_by_role("button", name="Save").click()
    row(tab, "edited in a browser").wait_for()

    assert [(m, s) for m, _, s in tab.writes] == [("POST", 200)], tab.writes
    assert tab.write_headers[0].get("x-admin-token") == console.token
    assert console.client["shop"]["orders"].find_one({"_id": 1}) == {
        "_id": 1,
        "item": "edited in a browser",
        "qty": 2,
    }
    assert tab.page.locator("#modal textarea").count() == 0, "the modal stayed open"


def test_a_refused_save_is_shown_in_the_modal(tab: Tab, console: Server) -> None:
    """A 4xx reply has to reach the page: htmx drops one unless told not to."""
    open_console(tab, console, "/db/shop/orders")
    row(tab, "widget 2").get_by_role("button", name="Edit").click()
    editor = tab.page.locator("#modal textarea[name=body]")
    editor.wait_for()
    editor.fill('{"_id": {"$numberInt": "99"}, "item": "moved"}')
    # The editor's own hint says "immutable" too: wait for the reply itself.
    with tab.page.expect_response(lambda reply: reply.request.method == "POST"):
        tab.page.locator("#modal").get_by_role("button", name="Save").click()
    refusal = tab.page.locator("#modal .error")
    refusal.wait_for()
    assert refusal.inner_text() == "_id is immutable."

    assert [(m, s) for m, _, s in tab.writes] == [("POST", 400)], tab.writes
    orders = console.client["shop"]["orders"]
    assert orders.find_one({"_id": 2}) == {"_id": 2, "item": "widget 2", "qty": 4}
    assert orders.find_one({"_id": 99}) is None
    # What was typed is still there to correct.
    assert "moved" in tab.page.locator("#modal textarea[name=body]").input_value()


def test_the_delete_modal_wants_the_id_typed(tab: Tab, console: Server) -> None:
    """Alpine: the button is enabled by the typed `_id`, and an `_id` holding
    quotes is text, never script (the `tab` fixture fails on a script error
    or a dialog)."""
    open_console(tab, console, "/db/shop/orders")
    row(tab, "quotes in the id").get_by_role("button", name="Delete").click()
    typed = tab.page.locator("#modal input:not([type=hidden])")
    typed.wait_for()
    delete = tab.page.locator("#modal").get_by_role("button", name="Delete")
    assert delete.is_disabled()
    typed.fill("it's")
    assert delete.is_disabled()
    typed.fill(QUOTED_ID)
    assert delete.is_enabled()
    delete.click()
    row(tab, "quotes in the id").wait_for(state="detached")

    assert [(m, s) for m, _, s in tab.writes] == [("DELETE", 200)], tab.writes
    assert tab.write_headers[0].get("x-admin-token") == console.token
    assert console.client["shop"]["orders"].count_documents({"_id": QUOTED_ID}) == 0
    assert console.client["shop"]["orders"].count_documents({}) == 5


def test_under_auth_the_login_form_signs_in_and_out(tab: Tab, secured: Server) -> None:
    page = tab.page
    open_console(tab, secured)
    assert page.url == f"{secured.base}/login"

    page.locator("input[name=user]").fill("root")
    page.locator("input[name=password]").fill("not the password")
    page.get_by_role("button", name="Log in").click()
    page.wait_for_load_state("networkidle")
    assert tab.writes == [("POST", "/login", 401)], tab.writes
    assert "Authentication failed" in page.locator("main").inner_text()

    page.locator("input[name=user]").fill("root")
    page.locator("input[name=password]").fill("root-pw")
    page.get_by_role("button", name="Log in").click()
    # (Not "networkidle": the dashboard's feed stays open.)
    page.wait_for_url(f"{secured.base}/")
    assert tab.writes[1] == ("POST", "/login", 303), tab.writes
    assert page.url == f"{secured.base}/"
    assert "root@admin" in page.locator("body").inner_text()

    page.goto(f"{secured.base}/db/ledger/entries")
    assert page.locator("tbody tr").count() == 3

    page.locator("form[action='/logout'] button").click()
    page.wait_for_load_state("networkidle")
    assert tab.writes[2] == ("POST", "/logout", 303), tab.writes
    page.goto(f"{secured.base}/db/ledger/entries")
    assert page.url == f"{secured.base}/login"


def test_under_auth_a_write_the_user_may_not_make_is_refused_on_the_page(
    tab: Tab, secured: Server
) -> None:
    """`reader` may read `shop`: its save gets the server's 403, shown in the
    modal, and nothing is stored."""
    page = tab.page
    open_console(tab, secured)
    page.locator("input[name=user]").fill("reader")
    page.locator("input[name=password]").fill("reader-pw")
    page.get_by_role("button", name="Log in").click()
    page.wait_for_url(f"{secured.base}/")
    page.goto(f"{secured.base}/db/shop/orders")
    page.locator("tbody tr").first.get_by_role("button", name="Edit").click()
    editor = page.locator("#modal textarea[name=body]")
    editor.wait_for()
    editor.fill('{"_id": {"$numberInt": "0"}, "written": "by a reader"}')
    with page.expect_response(lambda reply: reply.request.method == "POST"):
        page.locator("#modal").get_by_role("button", name="Save").click()
    refusal = page.locator("#modal .error")
    refusal.wait_for()
    assert "not authorized" in refusal.inner_text()

    assert [(m, s) for m, _, s in tab.writes[1:]] == [("POST", 403)], tab.writes
    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        assert root["shop"]["orders"].find_one({"_id": 0}) == {"_id": 0}


# ---- Slices 3 and 4: indexes, explain, the query page ----------------------

#: An index name that would end an attribute and a script string.
HOSTILE_INDEX = 'x\' || (window.__pwned = 1) || \'"<img src=x onerror="window.__pwned=2">'


def index_rows(tab: Tab, count: int) -> list[str]:
    """Wait until the index table has `count` rows; their names."""
    tab.page.wait_for_function(
        "n => document.querySelectorAll('#indexes-tbody tr').length === n", arg=count
    )
    return [
        str(name)
        for name in tab.page.locator("#indexes-tbody tr td:first-child code").all_inner_texts()
    ]


def open_drop_modal(tab: Tab, name: str) -> Any:
    """Press Drop on the index `name`; the modal's Drop button."""
    exact = tab.page.locator("code", has_text=re.compile("^" + re.escape(name) + "$"))
    tab.page.locator("#indexes-tbody tr", has=exact).get_by_role("button", name="Drop").click()
    tab.page.locator("#modal .confirm-input").wait_for()
    return tab.page.locator("#modal").get_by_role("button", name="Drop index")


def open_cursors(srv: Server) -> int:
    return int(srv.client.admin.command("serverStatus")["metrics"]["cursor"]["open"]["total"])


def test_the_index_form_creates_indexes_and_the_table_follows(tab: Tab, console: Server) -> None:
    """htmx: the form posts, the table is fetched again, the page is not."""
    made = console.client["shop"]["indexed"]
    made.insert_many([{"_id": i, "qty": i % 3, "name": f"n{i}"} for i in range(9)])
    open_console(tab, console, "/db/shop/indexed")
    tab.page.get_by_role("link", name="Indexes").click()
    assert index_rows(tab, 1) == ["_id_"]
    assert tab.page.locator("#indexes-tbody").get_by_role("button").count() == 0, "_id_ drops"

    tab.page.evaluate("window.__same_page = true")
    form = tab.page.locator("form[hx-post$='/indexes']")
    form.locator("[name=key]").fill('{"name": 1, "qty": -1}')
    form.locator("[name=name]").fill("by name")
    form.locator("[name=unique]").check()
    form.get_by_role("button", name="Create index").click()
    assert index_rows(tab, 2) == ["_id_", "by name"]
    assert tab.writes == [("POST", "/db/shop/indexed/indexes", 200)], tab.writes
    assert tab.write_headers[0].get("x-admin-token") == console.token
    assert tab.page.evaluate("window.__same_page === true"), "the page was loaded again"
    assert form.locator("[name=key]").input_value() == "", "the form was not reset"
    stored = made.index_information()["by name"]
    assert stored["key"] == [("name", 1), ("qty", -1)] and stored["unique"] is True

    # Every other control of the form, in two indexes.
    form.locator("[name=key]").fill('{"seen": 1}')
    form.locator("[name=ttl_seconds]").fill("3600")
    form.locator("[name=sparse]").check()
    form.get_by_role("button", name="Create index").click()
    index_rows(tab, 3)
    form.locator("[name=key]").fill('{"c": 1}')
    form.locator("[name=partial]").fill('{"qty": {"$gt": 1}}')
    form.locator("[name=collation]").fill('{"locale": "en", "strength": 2}')
    form.locator("[name=options]").fill('{"hidden": true}')
    form.get_by_role("button", name="Create index").click()
    index_rows(tab, 4)
    stored = made.index_information()
    assert stored["seen_1"]["expireAfterSeconds"] == 3600 and stored["seen_1"]["sparse"] is True
    assert stored["c_1"]["partialFilterExpression"] == {"qty": {"$gt": 1}}
    assert stored["c_1"]["collation"]["strength"] == 2 and stored["c_1"]["hidden"] is True
    badges = tab.page.locator("#indexes-tbody tr").nth(3).locator(".badge").all_text_contents()
    assert badges == ["hidden", "partial", "collation en/2"], badges


def test_a_refused_index_is_said_in_the_form(tab: Tab, console: Server) -> None:
    """A 4xx reply to the form is shown in it, in the server's words, and
    what was typed stays."""
    made = console.client["shop"]["unindexable"]
    made.insert_one({"_id": 1})
    with pytest.raises(pymongo.errors.OperationFailure) as told:
        made.create_index([("body", "text")])
    open_console(tab, console, "/db/shop/unindexable/indexes")
    form = tab.page.locator("form[hx-post$='/indexes']")
    form.locator("[name=key]").fill('{"body": "text"}')
    with tab.page.expect_response(lambda reply: reply.request.method == "POST"):
        form.get_by_role("button", name="Create index").click()
    refusal = form.locator(".error")
    refusal.wait_for()
    assert refusal.inner_text() == told.value.details["errmsg"]
    assert tab.writes == [("POST", "/db/shop/unindexable/indexes", 400)], tab.writes
    assert form.locator("[name=key]").input_value() == '{"body": "text"}'
    assert list(made.index_information()) == ["_id_"]

    # The refusal goes when the next index is made.
    form.locator("[name=key]").fill('{"body": 1}')
    form.get_by_role("button", name="Create index").click()
    assert index_rows(tab, 2) == ["_id_", "body_1"]
    assert not refusal.is_visible()


def test_an_index_is_dropped_behind_its_typed_name(tab: Tab, console: Server) -> None:
    """Alpine: the button is enabled by the typed name. The second index's
    name is markup and script: typed in full it drops, and runs nothing (the
    `tab` fixture fails on a script error or a dialog)."""
    made = console.client["shop"]["dropping"]
    made.create_index([("qty", 1)], name="by qty")
    made.create_index([("h", 1)], name=HOSTILE_INDEX)
    open_console(tab, console, "/db/shop/dropping/indexes")
    index_rows(tab, 3)

    drop = open_drop_modal(tab, "by qty")
    assert drop.is_disabled()
    tab.page.locator("#modal .confirm-input").fill("by qt")
    assert drop.is_disabled()
    tab.page.locator("#modal").get_by_role("button", name="Cancel").click()
    tab.page.locator("#modal .confirm-input").wait_for(state="detached")
    assert tab.writes == [] and "by qty" in made.index_information()

    drop = open_drop_modal(tab, "by qty")
    tab.page.locator("#modal .confirm-input").fill("by qty")
    assert drop.is_enabled()
    drop.click()
    assert "by qty" not in index_rows(tab, 2)
    assert tab.writes == [("DELETE", "/db/shop/dropping/indexes/by%20qty", 200)], tab.writes
    assert tab.write_headers[0].get("x-admin-token") == console.token
    assert "by qty" not in made.index_information()

    drop = open_drop_modal(tab, HOSTILE_INDEX)
    tab.page.locator("#modal .confirm-input").fill(HOSTILE_INDEX)
    assert drop.is_enabled()
    drop.click()
    assert index_rows(tab, 1) == ["_id_"]
    assert [status for _, _, status in tab.writes] == [200, 200], tab.writes
    assert list(made.index_information()) == ["_id_"]
    assert tab.page.evaluate("window.__pwned === undefined")


def test_the_explain_page_says_what_the_server_says(tab: Tab, console: Server) -> None:
    made = console.client["shop"]["explained"]
    made.insert_many([{"_id": i, "qty": i % 7} for i in range(70)])
    made.create_index([("qty", 1)])
    told = console.client["shop"].command(
        {
            "explain": {"find": "explained", "filter": {"qty": 3}, "sort": {"_id": -1}},
            "verbosity": "executionStats",
        }
    )["executionStats"]
    page = tab.page
    open_console(tab, console, "/db/shop/explained/indexes")
    page.get_by_role("link", name="Explain plan").click()
    page.locator("[name=filter]").fill('{"qty": 3}')
    page.locator("[name=sort]").fill('{"_id": -1}')
    page.get_by_role("button", name="Explain").click()
    page.locator("pre.explain-reply").wait_for()

    summary = dict(
        zip(
            page.locator(".explain-summary th").all_inner_texts(),
            page.locator(".explain-summary td").all_inner_texts(),
            strict=True,
        )
    )
    assert summary["Index used"] == "qty_1", summary
    assert summary["Documents returned"] == str(told["nReturned"]) == "10", summary
    assert summary["Keys examined"] == str(told["totalKeysExamined"]), summary
    assert summary["Documents examined"] == str(told["totalDocsExamined"]), summary
    stages = page.locator(".plan-row .plan-stage").all_inner_texts()
    assert len(stages) >= 2 and summary["Winning plan"] == " → ".join(stages), (stages, summary)
    reply = json.loads(page.locator("pre.explain-reply").inner_text())
    assert reply["executionStats"]["nReturned"] == {"$numberInt": "10"}
    assert page.locator("[name=filter]").input_value() == '{"qty": 3}'

    page.locator("[name=filter]").fill("{nope")
    page.get_by_role("button", name="Explain").click()
    page.locator("div.error").first.wait_for()
    assert "Filter is not valid Extended JSON" in page.locator("div.error").first.inner_text()
    assert tab.writes == [], "explain is a GET"


def results(tab: Tab) -> list[Any]:
    """The documents the query page shows."""
    return [
        json.loads(t) for t in tab.page.locator("#query-results pre.doc-body").all_inner_texts()
    ]


def shown_form(tab: Tab) -> list[str]:
    return [
        kind
        for kind in ("find", "aggregate", "runCommand")
        if tab.page.locator(f"#query-{kind}").is_visible()
    ]


def run_query(tab: Tab, kind: str) -> None:
    """Press Run on the form `kind`, and wait for the page that answers."""
    with tab.page.expect_navigation():
        tab.page.locator(f"#query-{kind}").get_by_role("button", name="Run").click()


def switch_to(tab: Tab, kind: str) -> Any:
    tab.page.locator(".query-tabs").get_by_role("button", name=kind).click()
    form = tab.page.locator(f"#query-{kind}")
    form.wait_for()
    return form


def test_the_query_page_runs_find_aggregate_and_a_command(tab: Tab, console: Server) -> None:
    made = console.client["shop"]["queried"]
    made.insert_many([{"_id": i, "qty": i % 7, "name": f"n{i:03d}"} for i in range(300)])
    before = open_cursors(console)
    page = tab.page
    open_console(tab, console)
    page.locator("aside.sidebar").get_by_role("link", name="Query").click()
    find = page.locator("#query-find")
    find.wait_for()
    assert shown_form(tab) == ["find"]

    find.locator("[name=db]").fill("shop")
    find.locator("[name=db]").press("Tab")
    page.wait_for_function("document.querySelectorAll('#coll-suggestions option').length > 0")
    offered = [o.get_attribute("value") for o in page.locator("#coll-suggestions option").all()]
    assert "queried" in offered, offered
    find.locator("[name=coll]").fill("queried")
    find.locator("[name=filter]").fill('{"qty": 3}')
    find.locator("[name=sort]").fill('{"_id": -1}')
    find.locator("[name=projection]").fill('{"name": 0}')
    find.locator("[name=limit]").fill("3")
    run_query(tab, "find")
    assert tab.writes == [("POST", "/query/find", 200)], tab.writes
    assert tab.write_headers[0].get("sec-fetch-site") == "same-origin"
    # Canonical Extended JSON: every value names its type.
    assert results(tab) == [
        {"_id": {"$numberInt": str(i)}, "qty": {"$numberInt": "3"}} for i in (297, 290, 283)
    ]
    assert shown_form(tab) == ["find"]
    assert find.locator("[name=filter]").input_value() == '{"qty": 3}'
    assert find.locator("[name=limit]").input_value() == "3"

    aggregate = switch_to(tab, "aggregate")
    find.wait_for(state="hidden")
    assert aggregate.locator("[name=db]").input_value() == "shop"
    assert aggregate.locator("[name=coll]").input_value() == "queried"
    aggregate.locator("[name=pipeline]").fill('[{"$sort": {"_id": 1}}]')
    aggregate.locator("[name=limit]").fill("4")
    run_query(tab, "aggregate")
    assert tab.writes[1] == ("POST", "/query/aggregate", 200), tab.writes
    assert [d["_id"] for d in results(tab)] == [{"$numberInt": str(i)} for i in range(4)]
    assert shown_form(tab) == ["aggregate"]
    # 300 documents were there to read and four were: the cursor was killed.
    assert open_cursors(console) == before

    command = switch_to(tab, "runCommand")
    command.locator("[name=command]").fill('{"count": "queried", "query": {"qty": 3}}')
    run_query(tab, "runCommand")
    assert tab.writes[2] == ("POST", "/query/runCommand", 200), tab.writes
    assert results(tab)[0]["n"] == {"$numberInt": str(made.count_documents({"qty": 3}))}

    command.locator("[name=command]").fill('{"frobnicate": 1}')
    run_query(tab, "runCommand")
    assert tab.writes[3] == ("POST", "/query/runCommand", 400), tab.writes
    assert "no such command" in page.locator("div.error").first.inner_text()
    assert results(tab)[0]["codeName"] == "CommandNotFound"
    assert shown_form(tab) == ["runCommand"]
    assert command.locator("[name=command]").input_value() == '{"frobnicate": 1}'
    assert "frobnicate" not in page.locator(".history-list").text_content()
    assert open_cursors(console) == before


def test_the_history_restores_a_query_and_keeps_no_password(tab: Tab, console: Server) -> None:
    made = console.client["shop"]["remembered"]
    made.insert_many([{"_id": i, "qty": i % 5} for i in range(20)])
    page = tab.page
    open_console(tab, console, "/query")
    find = page.locator("#query-find")
    find.locator("[name=db]").fill("shop")
    find.locator("[name=coll]").fill("remembered")
    find.locator("[name=filter]").fill('{"qty": 4}')
    find.locator("[name=limit]").fill("2")
    run_query(tab, "find")

    command = switch_to(tab, "runCommand")
    command.locator("[name=db]").fill("admin")
    command.locator("[name=command]").fill(
        '{"createUser": "made-in-a-browser", "pwd": "hunter2-secret", "roles": []}'
    )
    run_query(tab, "runCommand")
    assert [status for _, _, status in tab.writes] == [200, 200], tab.writes
    assert console.client.admin.command("usersInfo", "made-in-a-browser")["users"] != []

    # The reply's page still shows the operator what they typed. The history
    # does not, on that page, on the page loaded again, or in the store.
    assert "hunter2-secret" not in page.locator(".history-list").inner_html()
    page.goto(f"{console.base}/query")
    assert "hunter2-secret" not in page.content()
    listed = page.locator(".history-list").text_content()
    assert "made-in-a-browser" in listed and "<redacted>" in listed, listed
    kept = [e["payload"] for e in console.client["local"]["secantus.adminQueryHistory"].find()]
    assert any("made-in-a-browser" in payload for payload in kept), kept
    assert not any("hunter2-secret" in payload for payload in kept), kept

    # An entry, clicked: its tab and its fields come back, without a request.
    page.evaluate("window.__same_page = true")
    page.locator(".history-list button[data-kind=find]", has_text="remembered").first.click()
    find.wait_for()
    page.wait_for_function(
        """document.querySelector('#query-find [name=filter]').value === '{"qty": 4}'"""
    )
    assert shown_form(tab) == ["find"]
    assert find.locator("[name=coll]").input_value() == "remembered"
    assert find.locator("[name=limit]").input_value() == "2"
    page.locator(".history-list button[data-kind=runCommand]", has_text="made-in-a-browser").click()
    command.wait_for()
    page.wait_for_function(
        "document.querySelector('#query-runCommand [name=command]').value.includes('redacted')"
    )
    assert "hunter2" not in command.locator("[name=command]").input_value()
    assert page.evaluate("window.__same_page === true")

    # ... and what came back runs.
    page.locator(".history-list button[data-kind=find]", has_text="remembered").first.click()
    find.wait_for()
    run_query(tab, "find")
    assert tab.writes[2] == ("POST", "/query/find", 200), tab.writes
    assert [d["_id"] for d in results(tab)] == [{"$numberInt": "4"}, {"$numberInt": "9"}]


def test_under_auth_a_readers_index_and_query_are_refused_in_place(
    tab: Tab, secured: Server
) -> None:
    """`reader` may read `shop`: each thing it may not do is the server's 403,
    shown where it was asked."""
    page = tab.page
    open_console(tab, secured)
    page.locator("input[name=user]").fill("reader")
    page.locator("input[name=password]").fill("reader-pw")
    page.get_by_role("button", name="Log in").click()
    page.wait_for_url(f"{secured.base}/")
    del tab.writes[:]

    page.goto(f"{secured.base}/query")
    find = page.locator("#query-find")
    find.locator("[name=db]").fill("shop")
    find.locator("[name=coll]").fill("orders")
    find.locator("[name=limit]").fill("2")
    run_query(tab, "find")
    assert tab.writes == [("POST", "/query/find", 200)], tab.writes
    assert len(results(tab)) == 2
    find.locator("[name=db]").fill("ledger")
    find.locator("[name=coll]").fill("entries")
    run_query(tab, "find")
    assert tab.writes[1] == ("POST", "/query/find", 403), tab.writes
    assert page.locator("div.error").first.inner_text().startswith("not authorized on ledger")
    # Its history is its own, and holds what the server accepted.
    assert page.locator(".history-list button").count() == 1

    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        root["shop"]["orders"].create_index([("qty", 1)], name="for the reader test")
        try:
            page.goto(f"{secured.base}/db/shop/orders/indexes")
            form = page.locator("form[hx-post$='/indexes']")
            form.locator("[name=key]").fill('{"w": 1}')
            with page.expect_response(lambda reply: reply.request.method == "POST"):
                form.get_by_role("button", name="Create index").click()
            form.locator(".error").wait_for()
            assert form.locator(".error").inner_text().startswith("not authorized on shop")
            assert tab.writes[2] == ("POST", "/db/shop/orders/indexes", 403), tab.writes

            drop = open_drop_modal(tab, "for the reader test")
            page.locator("#modal .confirm-input").fill("for the reader test")
            with page.expect_response(lambda reply: reply.request.method == "DELETE"):
                drop.click()
            page.locator("#modal div.error").wait_for()
            assert (
                page.locator("#modal div.error").inner_text().startswith("not authorized on shop")
            )
            assert tab.writes[3][0::2] == ("DELETE", 403), tab.writes
            assert sorted(root["shop"]["orders"].index_information()) == [
                "_id_",
                "for the reader test",
            ]
            kept = list(root["local"]["secantus.adminQueryHistory"].find({"owner": "reader@admin"}))
            assert [entry["kind"] for entry in kept] == ["find"], kept
        finally:
            root["shop"]["orders"].drop_index("for the reader test")


# ---- Slice 5: the live feeds -------------------------------------------------


def wait_for_cursors(client: Any, count: int) -> None:
    """Until the server holds `count` cursors open: the console kills a
    feed's cursor when it finds the page gone, a moment after."""
    deadline = time.monotonic() + 10
    while True:
        now = int(client.admin.command("serverStatus")["metrics"]["cursor"]["open"]["total"])
        if now == count:
            return
        assert time.monotonic() < deadline, f"{now} cursors open, not {count}"
        time.sleep(0.05)


def test_the_dashboard_moves_with_the_server(tab: Tab, console: Server) -> None:
    """EventSource and Chart.js: the feed is opened, each sample moves the
    tiles, and the charts are drawn from the samples."""
    page = tab.page
    open_console(tab, console)
    status = page.locator(".connection-status")
    page.wait_for_function("document.querySelector('.connection-status').textContent === 'live'")
    assert status.text_content() == "live"

    commands = page.locator(".tile", has_text="Total commands").locator(".tile-value")
    inserts = page.locator(".chart-label", has_text="Inserts").locator("span")
    before = commands.inner_text()
    # A figure that only the feed can move: inserts made after the page loaded.
    made = console.client["shop"]["counted-live"]
    for n in range(7):
        made.insert_one({"n": n})
    # Every sample's rate is on the first chart, and between them (one
    # sample, or two if one was taken while the inserts were made) they are
    # the seven.
    page.wait_for_function(
        """() => Chart.getChart(document.querySelector('.chart-canvas canvas'))
                   .data.datasets[0].data.reduce((sum, rate) => sum + rate, 0) === 7"""
    )
    assert inserts.inner_text().isdigit()
    page.wait_for_function(
        "before => document.querySelectorAll('.tile-value')[3].textContent !== before",
        arg=before,
    )
    assert int(commands.inner_text().replace(",", "")) > int(before.replace(",", ""))
    # The other three charts were drawn too, from the same samples.
    lengths = page.evaluate(
        """[...document.querySelectorAll('.chart-canvas canvas')]
               .map((canvas) => Chart.getChart(canvas).data.datasets[0].data.length)"""
    )
    assert len(lengths) == 4 and len(set(lengths)) == 1 and lengths[0] >= 2, lengths
    assert tab.writes == [], "the feed is a GET"


def test_the_change_stream_page_shows_a_write_and_ends_its_stream(
    tab: Tab, console: Server
) -> None:
    """The viewer: Watch opens the stream, a write made with a driver shows
    up, its text is text, Resume starts again after an event, and leaving
    the page ends the stream on the server."""
    streamed = console.client["shop"]["streamed"]
    streamed.insert_one({"_id": "before the page"})
    before = int(console.client.admin.command("serverStatus")["metrics"]["cursor"]["open"]["total"])
    page = tab.page
    open_console(tab, console)
    page.locator("aside.sidebar").get_by_role("link", name="Change stream").click()
    status = page.locator("#changestream-status")
    status.wait_for()
    assert status.inner_text() == "idle"
    wait_for_cursors(console.client, before)

    page.locator("select[name=scope]").select_option("coll")
    page.locator("input[name=db]").fill("shop")
    page.locator("input[name=coll]").fill("streamed")
    page.get_by_role("button", name="Watch").click()
    page.wait_for_function(
        "document.querySelector('#changestream-status').textContent === 'tailing'"
    )
    assert page.url == f"{console.base}/changestream?db=shop&coll=streamed&scope=coll"
    wait_for_cursors(console.client, before + 1)
    assert page.locator(".cs-event").count() == 0

    hostile = '<img src=x onerror="window.__pwned = 1"></pre><script>window.__pwned = 2</script>'
    streamed.insert_one({"_id": 1, "big": 2**40, "note": hostile})
    first = page.locator(".cs-event").first
    first.wait_for()
    assert first.locator(".cs-op").inner_text() == "insert"
    assert first.locator(".cs-ns").inner_text() == "shop.streamed"
    shown = json.loads(first.locator("pre.doc-body").inner_text())
    # Canonical Extended JSON, as the server's event has it.
    assert shown["fullDocument"] == {
        "_id": {"$numberInt": "1"},
        "big": {"$numberLong": str(2**40)},
        "note": hostile,
    }
    assert shown["documentKey"] == {"_id": {"$numberInt": "1"}}
    # The document's text is text on the page: nothing of it ran or became
    # an element.
    assert page.evaluate("window.__pwned === undefined")
    assert page.locator(".cs-event img, .cs-event script").count() == 0

    streamed.insert_one({"_id": 2})
    streamed.insert_one({"_id": 3})
    page.wait_for_function("document.querySelectorAll('.cs-event').length === 3")
    # Newest first. Resumed from the oldest, the two after it are shown again
    # and it is not: the stream was opened anew, after that event.
    page.locator(".cs-event").nth(2).get_by_role("button", name="Resume from here").click()
    page.wait_for_function(
        """() => document.querySelector('#changestream-status').textContent === 'tailing'
                 && document.querySelectorAll('.cs-event').length === 2"""
    )
    keys = [
        json.loads(text)["documentKey"]["_id"]
        for text in page.locator(".cs-event pre.doc-body").all_inner_texts()
    ]
    assert keys == [{"$numberInt": "3"}, {"$numberInt": "2"}], keys
    assert "resumeAfter=" in page.url
    assert json.loads(page.locator("input[name=resumeAfter]").input_value()) == shown["_id"]
    # One stream at a time: the first one's cursor went when the second opened.
    wait_for_cursors(console.client, before + 1)

    # A reload watches the same thing: the address says what.
    page.reload()
    page.wait_for_function(
        "document.querySelector('#changestream-status').textContent === 'tailing'"
    )
    page.wait_for_function("document.querySelectorAll('.cs-event').length === 2")
    wait_for_cursors(console.client, before + 1)

    # Stop ends it; so does leaving the page.
    page.get_by_role("button", name="Stop").click()
    assert status.inner_text() == "stopped"
    wait_for_cursors(console.client, before)
    page.get_by_role("button", name="Watch").click()
    page.wait_for_function(
        "document.querySelector('#changestream-status').textContent === 'tailing'"
    )
    wait_for_cursors(console.client, before + 1)
    page.goto(f"{console.base}/db")
    wait_for_cursors(console.client, before)
    assert tab.writes == [], "watching writes nothing"


def test_a_stream_the_server_refuses_is_said_on_the_page(tab: Tab, console: Server) -> None:
    refused = console.client["shop"]["refused-stream"]
    refused.insert_one({"_id": 1})
    with pytest.raises(pymongo.errors.OperationFailure) as told:
        console.client["shop"].command(
            {
                "aggregate": "refused-stream",
                "pipeline": [{"$changeStream": {"resumeAfter": {"_data": "zz"}}}],
                "cursor": {},
            }
        )
    page = tab.page
    open_console(tab, console, "/changestream")
    page.locator("select[name=scope]").select_option("coll")
    page.locator("input[name=db]").fill("shop")
    page.locator("input[name=coll]").fill("refused-stream")
    page.get_by_role("button", name="Options").click()
    page.locator("input[name=resumeAfter]").fill('{"_data": "zz"}')
    page.get_by_role("button", name="Watch").click()
    status = page.locator("#changestream-status")
    page.wait_for_function(
        "document.querySelector('#changestream-status').textContent.startsWith('error: ')"
    )
    assert status.inner_text() == "error: " + told.value.details["errmsg"]
    # The page does not ask again by itself: nothing is left to stop.
    assert page.get_by_role("button", name="Stop").is_hidden()

    # A scope that needs a name it was not given asks the server nothing.
    page.locator("input[name=resumeAfter]").fill("")
    page.locator("input[name=coll]").fill("")
    page.get_by_role("button", name="Watch").click()
    assert status.inner_text() == "error: this scope needs a collection"


def test_under_auth_the_feeds_show_what_the_user_may_see(tab: Tab, secured: Server) -> None:
    """`reader` may read `shop`: its dashboard says the server's refusal and
    stops asking, a stream on another database is refused in the server's
    words, and one on `shop` shows a write."""
    page = tab.page
    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        before = int(root.admin.command("serverStatus")["metrics"]["cursor"]["open"]["total"])
    open_console(tab, secured)
    page.locator("input[name=user]").fill("reader")
    page.locator("input[name=password]").fill("reader-pw")
    page.get_by_role("button", name="Log in").click()
    page.wait_for_function(
        "document.querySelector('.connection-status')?.textContent.startsWith('Live feed stopped')"
    )
    said = page.locator(".connection-status").text_content()
    assert said.startswith("Live feed stopped: not authorized on admin to execute command"), said

    page.goto(f"{secured.base}/changestream?scope=db&db=ledger")
    status = page.locator("#changestream-status")
    page.wait_for_function(
        "document.querySelector('#changestream-status').textContent.startsWith('error: ')"
    )
    assert status.inner_text().startswith("error: not authorized on ledger"), status.inner_text()

    page.goto(f"{secured.base}/changestream?scope=db&db=shop")
    page.wait_for_function(
        "document.querySelector('#changestream-status').textContent === 'tailing'"
    )
    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        root["shop"]["orders"].insert_one({"_id": "seen in a browser"})
        try:
            event = page.locator(".cs-event").first
            event.wait_for()
            assert event.locator(".cs-ns").inner_text() == "shop.orders"
            assert json.loads(event.locator("pre.doc-body").inner_text())["documentKey"] == {
                "_id": "seen in a browser"
            }
            # Logged out, the stream is over on the server too.
            page.locator("form[action='/logout'] button").click()
            page.wait_for_url(f"{secured.base}/login")
            wait_for_cursors(root, before)
        finally:
            root["shop"]["orders"].delete_one({"_id": "seen in a browser"})
