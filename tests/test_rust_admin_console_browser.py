"""The admin console (`secantus-mdb-admin`) for `secantusd-mdb`, driven in a real browser.

`tests/test_rust_admin_console.py` asks for the console's pages over HTTP with
the standard library. That cannot see what only a browser does: the headers
Chrome puts on a form, htmx reading `hx-headers` and swapping a reply into the
page, Alpine enabling a button. On 2026-12-20 every form of the console was
refused with 403 in Chromium (a page served `Referrer-Policy: no-referrer`
submits with `Origin: null`) while that file passed in full, the login under
`--auth` included.

So this file starts the real server and the real console (a second program,
pointed at it) and clicks through the console in headless
Chromium (Playwright): each form and modal is used as an operator would use
it, the result is read back with pymongo, and a script error or a dialog on
any page fails the test.

Skipped unless both binaries are built (`./inv rust-binary-build`,
`./inv rust-admin-build`), or `SECANTUSDB_BIN` and `SECANTUS_ADMIN_BIN` name
them, and unless Playwright and its Chromium are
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

from tests.test_rust_admin_console import (
    _ADMIN_BIN,
    _BIN,
    Server,
    Waiting,
    _create_users,
    _history,
    can_log_in,
    server,
)

pymongo = pytest.importorskip("pymongo")

#: Set by the CI step that installs the browser: no skip for a missing one.
_REQUIRED = os.environ.get("SECANTUS_REQUIRE_BROWSER") == "1"

try:
    from playwright.sync_api import sync_playwright
except ImportError:  # pragma: no cover - depends on the environment
    if _REQUIRED:
        raise
    sync_playwright = None

if _REQUIRED and (_BIN is None or _ADMIN_BIN is None):
    # The lane that must drive a browser must have the console to drive,
    # and the server it administers.
    raise RuntimeError(
        "SECANTUS_REQUIRE_BROWSER=1 and secantusd-mdb and secantus-mdb-admin are not both built"
    )

pytestmark = [
    pytest.mark.skipif(
        _BIN is None or _ADMIN_BIN is None,
        reason="secantusd-mdb and secantus-mdb-admin are not both built "
        "(./inv rust-binary-build, ./inv rust-admin-build)",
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
    #: Those requests, in the same order.
    requests: list[Any] = field(default_factory=list)
    #: Uncaught script errors and dialogs: any one fails the test.
    faults: list[str] = field(default_factory=list)

    def write_headers(self, i: int) -> dict[str, str]:
        """The headers of the write `writes[i]`. Read here and not as its
        response arrives: Playwright asks the browser for them, and the test
        ran on meanwhile, past a write whose headers were not there yet."""
        return self.requests[i].all_headers()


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
            this.requests.append(request)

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
    with server(tmp_path_factory.mktemp("admin-browser"), console=True) as srv:
        orders = srv.client["shop"]["orders"]
        orders.insert_many([{"_id": i, "item": f"widget {i}", "qty": i * 2} for i in range(5)])
        orders.insert_one({"_id": QUOTED_ID, "note": "quotes in the id"})
        yield srv


@pytest.fixture(scope="module")
def secured(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Server]:
    """A server started with `--auth`, with a console and the users `root`
    and `reader`."""
    with server(tmp_path_factory.mktemp("admin-browser-auth"), "--auth", console=True) as srv:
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
    assert tab.write_headers(0).get("sec-fetch-site") == "same-origin"
    assert tab.write_headers(0).get("origin") in ("null", console.base)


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
    assert tab.write_headers(0).get("x-admin-token") == console.token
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
    assert tab.write_headers(0).get("x-admin-token") == console.token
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
    assert tab.write_headers(0).get("x-admin-token") == console.token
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
        # As the console sends it: the message quotes the fields in their order.
        index = {"key": {"body": "columnar"}, "name": "body_columnar"}
        console.client["shop"].command("createIndexes", "unindexable", indexes=[index])
    open_console(tab, console, "/db/shop/unindexable/indexes")
    form = tab.page.locator("form[hx-post$='/indexes']")
    form.locator("[name=key]").fill('{"body": "columnar"}')
    with tab.page.expect_response(lambda reply: reply.request.method == "POST"):
        form.get_by_role("button", name="Create index").click()
    refusal = form.locator(".error")
    refusal.wait_for()
    assert refusal.inner_text() == told.value.details["errmsg"]
    assert tab.writes == [("POST", "/db/shop/unindexable/indexes", 400)], tab.writes
    assert form.locator("[name=key]").input_value() == '{"body": "columnar"}'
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
    assert tab.write_headers(0).get("x-admin-token") == console.token
    assert "by qty" not in made.index_information()

    drop = open_drop_modal(tab, HOSTILE_INDEX)
    tab.page.locator("#modal .confirm-input").fill(HOSTILE_INDEX)
    assert drop.is_enabled()
    drop.click()
    assert index_rows(tab, 1) == ["_id_"]
    assert [status for _, _, status in tab.writes] == [200, 200], tab.writes
    assert list(made.index_information()) == ["_id_"]
    assert tab.page.evaluate("window.__pwned === undefined")


def test_a_refreshed_rows_button_works_the_moment_it_is_there(tab: Tab, console: Server) -> None:
    """htmx attached the handlers of what it swapped in 20 ms after showing it,
    and a click between the two did nothing."""
    made = console.client["shop"]["prompt"]
    made.create_index([("qty", 1)], name="by qty")
    open_console(tab, console, "/db/shop/prompt/indexes")
    index_rows(tab, 2)
    tab.page.evaluate(
        """() => {
          const old = document.querySelector("#indexes-tbody");
          const seen = new MutationObserver(() => {
            const now = document.querySelector("#indexes-tbody");
            if (!now || now === old) return;
            seen.disconnect();
            now.querySelector("button").click();
          });
          seen.observe(document.body, { childList: true, subtree: true });
          htmx.trigger(document.body, "indexes-changed");
        }"""
    )
    tab.page.locator("#modal .confirm-input").wait_for()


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
    assert tab.write_headers(0).get("sec-fetch-site") == "same-origin"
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
    # does not, on that page, on the page loaded again, or in its files.
    assert "hunter2-secret" not in page.locator(".history-list").inner_html()
    page.goto(f"{console.base}/query")
    assert "hunter2-secret" not in page.content()
    listed = page.locator(".history-list").text_content()
    assert "made-in-a-browser" in listed and "<redacted>" in listed, listed
    kept = [e["payload"] for e in _history(console)]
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
            kept = [e for e in _history(secured) if e["owner"] == "reader@admin"]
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


# ---- Slices 6 and 7: operations, users and roles -----------------------------


def log_in(tab: Tab, srv: Server, user: str, password: str) -> None:
    """Through the login form, from a context with or without the cookie."""
    page = tab.page
    page.goto(f"{srv.base}/?t={srv.token}")
    page.locator("input[name=user]").fill(user)
    page.locator("input[name=password]").fill(password)
    page.get_by_role("button", name="Log in").click()
    page.wait_for_url(f"{srv.base}/")


def not_pwned(tab: Tab) -> None:
    """Nothing a hostile name could have run did."""
    assert tab.page.evaluate("window.__pwned === undefined")


def confirm_behind(tab: Tab, typed: str, button: str) -> Any:
    """The open modal's confirm control: disabled until `typed` is typed
    whole. The enabled button."""
    field = tab.page.locator("#modal .confirm-input")
    field.wait_for()
    act = tab.page.locator("#modal").get_by_role("button", name=button)
    assert act.is_disabled()
    field.fill(typed[:-1])
    assert act.is_disabled()
    field.fill(typed)
    assert act.is_enabled()
    return act


def test_the_connections_page_kills_an_operation(tab: Tab, console: Server) -> None:
    """A client waiting in a `getMore` is on the page, by the name it gave
    itself (text, whatever it is), and Kill behind its typed opid ends it."""
    app = "browser-waiter " + HOSTILE_INDEX
    console.client["ops"]["waited"].insert_one({"_id": "for the browser"})
    waiting = Waiting(console, "ops", "waited", app)
    try:
        page = tab.page
        open_console(tab, console)
        page.locator("aside.sidebar").get_by_role("link", name="Connections").click()
        theirs = page.locator("#connections-tbody tr", has_text="browser-waiter")
        its = theirs.filter(has_text="getMore")
        its.wait_for()
        # The client's connections that run nothing are rows too: idle, and
        # with nothing to kill.
        idle = theirs.filter(has_not_text="getMore")
        assert idle.count() >= 1
        assert idle.get_by_role("button", name="Kill").count() == 0
        assert "idle" in idle.first.locator("td").nth(4).text_content()
        assert app in its.locator("td").nth(1).text_content()
        assert "getMore" in its.locator("td").nth(3).text_content()
        assert its.get_by_text("this console").count() == 0
        opid = its.locator("td").nth(5).text_content().strip()
        assert opid.isdigit(), opid
        # The page's own command is there too, marked.
        own = page.locator("#connections-tbody tr", has_text="this console")
        assert own.count() >= 1
        assert "currentOp" in own.first.text_content()

        its.get_by_role("button", name="Kill").click()
        kill = confirm_behind(tab, opid, "Kill operation")
        assert "own operations" not in page.locator("#modal").text_content()
        assert not waiting.ended(0), waiting.outcome
        kill.click()
        # The table fetches itself again when the kill is answered.
        its.wait_for(state="detached")
        assert page.locator("#modal .confirm-input").count() == 0, "the modal stayed open"
        assert tab.writes == [("DELETE", f"/connections/{opid}", 200)], tab.writes
        assert tab.write_headers(0).get("x-admin-token") == console.token
        assert waiting.ended(20), "the killed getMore did not end"
        (outcome,) = waiting.outcome
        assert isinstance(outcome, pymongo.errors.OperationFailure), outcome
        assert outcome.code == 11601, outcome.details
        not_pwned(tab)
    finally:
        waiting.close()


def test_the_cursors_page_kills_a_cursor(tab: Tab, console: Server) -> None:
    """A cursor a client left open, on a namespace that is hostile text, is
    killed behind its typed namespace: the client's next `getMore` says so."""
    coll = console.client["ops"][HOSTILE_INDEX]
    coll.insert_many([{"_id": i} for i in range(6)])
    cursor = coll.find(batch_size=2)
    kept = console.client["shop"]["orders"].find({"_id": {"$type": "int"}}, batch_size=2)
    try:
        assert cursor.next() == {"_id": 0}
        assert kept.next()["_id"] == 0
        page = tab.page
        open_console(tab, console)
        page.locator("aside.sidebar").get_by_role("link", name="Cursors").click()
        its = page.locator("#cursors-tbody tr", has_text=str(cursor.cursor_id))
        its.wait_for()
        assert its.locator("td").nth(1).text_content().strip() == f"ops.{HOSTILE_INDEX}"
        assert page.locator("#cursors-tbody img").count() == 0
        other = page.locator("#cursors-tbody tr", has_text=str(kept.cursor_id))
        assert other.locator("td").nth(1).text_content().strip() == "shop.orders"

        its.get_by_role("button", name="Kill").click()
        confirm_behind(tab, f"ops.{HOSTILE_INDEX}", "Kill cursor").click()
        its.wait_for(state="detached")
        assert [(m, s) for m, _, s in tab.writes] == [("DELETE", 200)], tab.writes
        assert tab.writes[0][1].startswith(f"/cursors/{cursor.cursor_id}?ns=ops.")
        assert tab.write_headers(0).get("x-admin-token") == console.token
        with pytest.raises(pymongo.errors.CursorNotFound):
            list(cursor)
        # The other cursor is still listed, and still reads.
        assert other.count() == 1
        assert kept.next()["_id"] == 1
        not_pwned(tab)
    finally:
        cursor.close()
        kept.close()


def test_the_logs_page_follows_the_log_and_shows_lines_as_text(tab: Tab, console: Server) -> None:
    client = console.client
    markup = '<img src=x onerror="window.__pwned = 3">'
    client["ops"]["browser-log-one"].insert_one({"_id": 1})
    was = client.admin.command("profile", 0, slowms=0)
    try:
        # With no threshold, every operation is a line of the log.
        assert client["ops"]["browser-log-one"].find_one({"note": markup}) is None
        page = tab.page
        open_console(tab, console)
        page.locator("aside.sidebar").get_by_role("link", name="Logs").click()
        lines = page.locator("#log-lines pre")
        lines.wait_for()
        text = lines.text_content()
        line = next(one for one in text.splitlines() if "browser-log-one" in one and "note" in one)
        assert json.loads(line)["attr"]["command"]["filter"] == {"note": markup}
        assert page.locator("#log-lines img").count() == 0
        # A line written after the page was opened arrives by itself.
        assert "browser-log-two" not in text
        assert client["ops"]["browser-log-two"].find_one({"later": True}) is None
        page.wait_for_function(
            "document.querySelector('#log-lines').textContent.includes('browser-log-two')"
        )
        after = page.locator("#log-lines pre").text_content()
        assert after.index("browser-log-two") < after.index("browser-log-one"), "newest first"
        assert tab.writes == []
        not_pwned(tab)
    finally:
        client.admin.command("profile", 0, slowms=was["slowms"])


def test_the_oplog_page_filters_and_follows_the_oplog(tab: Tab, console: Server) -> None:
    coll = console.client["browseroplog"]["entries"]
    for i in range(3):
        coll.insert_one({"_id": i, "big": 2**40, "note": "<b>in the oplog</b>"})
    coll.delete_one({"_id": 0})
    page = tab.page
    open_console(tab, console)
    page.locator("aside.sidebar").get_by_role("link", name="Oplog").click()
    page.locator("#oplog-tbody").wait_for()
    form = page.locator("form[action='/oplog']")
    form.locator("input[name=ns]").fill("browseroplog.entries")
    form.get_by_role("button", name="Apply").click()
    page.wait_for_url(re.compile(r"ns=browseroplog\.entries"))
    rows = page.locator("#oplog-tbody tr")
    assert [one.strip() for one in rows.locator(".badge").all_text_contents()] == [
        "d",
        "i",
        "i",
        "i",
    ]
    form.locator("input[name=op][value=d]").check()
    form.locator("select[name=limit]").select_option("500")
    form.get_by_role("button", name="Apply").click()
    page.wait_for_url(re.compile(r"op=d"))
    assert "limit=500" in page.url
    assert rows.count() == 1
    assert form.locator("input[name=op][value=d]").is_checked()
    assert not form.locator("input[name=op][value=i]").is_checked()
    # An entry written now arrives by itself, under the same filter.
    coll.delete_one({"_id": 1})
    coll.insert_one({"_id": 9})
    rows.nth(1).wait_for(timeout=10_000)
    assert rows.count() == 2
    rows.first.locator("summary").click()
    entry = json.loads(rows.first.locator("pre.doc-body").text_content())
    assert entry["op"] == "d" and entry["ns"] == "browseroplog.entries"
    assert entry["o"] == {"_id": {"$numberInt": "1"}}
    assert set(entry["ts"]) == {"$timestamp"}
    # An insert's document is text.
    page.goto(f"{console.base}/oplog?ns=browseroplog.entries&op=i")
    rows.first.locator("summary").click()
    shown = json.loads(rows.last.locator("pre.doc-body").text_content())
    assert shown["o"]["note"] == "<b>in the oplog</b>"
    assert shown["o"]["big"] == {"$numberLong": str(2**40)}
    assert page.locator("#oplog-tbody b").count() == 0
    assert tab.writes == []


def test_the_profiler_page_sets_the_level_and_shows_the_entries(tab: Tab, console: Server) -> None:
    db = console.client["browserprof"]
    db["things"].insert_one({"_id": 1})
    start = db.command("profile", -1)
    page = tab.page
    open_console(tab, console)
    page.locator("aside.sidebar").get_by_role("link", name="Profiler").click()
    switch = page.locator("form[action='/profiler'][method=get]")
    switch.locator("input[name=db]").fill("browserprof")
    switch.get_by_role("button", name="Switch").click()
    page.wait_for_url(f"{console.base}/profiler?db=browserprof")
    form = page.locator("form[method=post][action^='/profiler']")
    assert form.locator("select[name=level]").input_value() == "0"
    assert form.locator("input[name=slowms]").input_value() == str(start["slowms"])
    try:
        form.locator("select[name=level]").select_option("2")
        form.get_by_role("button", name="Apply").click()
        page.wait_for_url(re.compile("notice="))
        assert (
            page.locator(".notice").text_content().strip()
            == "Profiling level of browserprof set to 2."
        )
        assert tab.writes == [("POST", "/profiler?db=browserprof", 303)], tab.writes
        assert db.command("profile", -1)["was"] == 2
        assert form.locator("select[name=level]").input_value() == "2"

        markup = '<img src=x onerror="window.__pwned = 4">'
        assert db["things"].find_one({"note": markup}) is None
        with pytest.raises(pymongo.errors.OperationFailure):
            db["things"].find_one({"$nope": 1})
        page.goto(f"{console.base}/profiler?db=browserprof")
        rows = page.locator("#profile-tbody tr")
        failed = rows.filter(has=page.locator(".badge-error"))
        assert failed.count() == 1
        assert "unknown top level operator: $nope" in failed.locator(".badge-error").get_attribute(
            "title"
        )
        entries = [json.loads(text) for text in rows.locator("pre.doc-body").all_text_contents()]
        assert {"note": markup} in [entry["command"].get("filter") for entry in entries]
        assert page.locator("#profile-tbody img").count() == 0

        # Refused by the server: its words, and what was typed.
        form.locator("input[name=sample_rate]").fill("2")
        form.get_by_role("button", name="Apply").click()
        page.locator("div.error").wait_for()
        assert tab.writes[1] == ("POST", "/profiler?db=browserprof", 400), tab.writes
        with pytest.raises(pymongo.errors.OperationFailure) as said:
            db.command("profile", 2, sampleRate=2.0)
        assert page.locator("div.error").text_content().strip() == said.value.details["errmsg"]
        assert form.locator("input[name=sample_rate]").input_value() == "2"

        form.locator("input[name=sample_rate]").fill("")
        form.locator("select[name=level]").select_option("0")
        form.get_by_role("button", name="Apply").click()
        page.wait_for_url(re.compile("notice="))
        assert db.command("profile", -1)["was"] == 0
        not_pwned(tab)
    finally:
        db.command("profile", 0, slowms=start["slowms"], sampleRate=start["sampleRate"])


def role_box(scope: Any, label: str) -> Any:
    """The box of the role labelled exactly `label`."""
    return (
        scope.locator("label.checkbox-label")
        .filter(has=scope.page.get_by_text(label, exact=True))
        .locator("input[type=checkbox]")
    )


def test_a_user_is_created_changed_and_dropped(tab: Tab, console: Server) -> None:
    client = console.client
    name = "ann " + HOSTILE_INDEX
    first, second = "br0wser-Pw!first", "br0wser-Pw!second"
    page = tab.page
    open_console(tab, console)
    page.locator("aside.sidebar").get_by_role("link", name="Users").click()
    switch = page.locator("form[action='/users'][method=get]")
    switch.locator("input[name=db]").fill("browserusers")
    switch.get_by_role("button", name="Switch").click()
    page.wait_for_url(f"{console.base}/users?db=browserusers")
    assert "Access control is off" in page.locator("#auth-off").text_content()

    form = page.locator("form[method=post][action^='/users']")
    password = form.locator("input[name=password]")
    assert password.get_attribute("type") == "password"
    assert password.get_attribute("autocomplete") == "new-password"
    form.locator("input[name=username]").fill(name)
    password.fill(first)
    role_box(form, "read").check()
    form.get_by_role("button", name="Create user").click()
    page.wait_for_url(re.compile("notice="))
    assert page.locator(".notice").text_content().strip() == f"Created user {name}."
    assert tab.writes == [("POST", "/users?db=browserusers", 303)], tab.writes
    assert first not in page.url and first not in page.content()
    its = row(tab, "ann ")
    assert its.locator("td").first.text_content().strip() == name
    assert its.locator(".badge").all_text_contents() == ["read@browserusers"]
    assert can_log_in(console, "browserusers", name, first)

    # The same name again: the server's refusal, the name still there, and
    # no password in the form or anywhere on the page.
    form.locator("input[name=username]").fill(name)
    password.fill(second)
    form.get_by_role("button", name="Create user").click()
    page.locator("div.error").wait_for()
    assert tab.writes[1] == ("POST", "/users?db=browserusers", 400), tab.writes
    assert "already exists" in page.locator("div.error").text_content()
    assert form.locator("input[name=username]").input_value() == name
    assert password.input_value() == ""
    assert second not in page.content()
    assert not can_log_in(console, "browserusers", name, second)

    # The password, in its modal: both fields must agree.
    its.get_by_role("button", name="Password").click()
    new = page.locator("#modal input[name=password]")
    again = page.locator("#modal input[name=confirm]")
    new.wait_for()
    assert new.get_attribute("type") == again.get_attribute("type") == "password"
    assert (
        new.get_attribute("autocomplete") == again.get_attribute("autocomplete") == "new-password"
    )
    new.fill(second)
    again.fill("something else")
    with page.expect_response(lambda reply: reply.request.method == "POST"):
        page.locator("#modal").get_by_role("button", name="Save").click()
    page.locator("#modal .error").wait_for()
    assert page.locator("#modal .error").text_content().strip() == "Passwords do not match."
    assert new.input_value() == "" and again.input_value() == ""
    assert second not in page.content()
    new.fill(second)
    again.fill(second)
    page.locator("#modal").get_by_role("button", name="Save").click()
    new.wait_for(state="detached")
    assert [(m, s) for m, _, s in tab.writes[2:]] == [("POST", 400), ("POST", 200)], tab.writes
    assert tab.write_headers(3).get("x-admin-token") == console.token
    assert can_log_in(console, "browserusers", name, second)
    assert not can_log_in(console, "browserusers", name, first)
    assert second not in page.content()

    # The roles: what is ticked when Apply is pressed. The browser is then
    # sent to the listing, not told to reload the page it is on: that page
    # is the reply to the create form refused above, and a reload would
    # post that form again (the counts of `tab.writes` below would move).
    its.get_by_role("button", name="Roles").click()
    modal = page.locator("#modal")
    role_box(modal, "read@browserusers").wait_for()
    assert role_box(modal, "read@browserusers").is_checked()
    assert not role_box(modal, "dbOwner@browserusers").is_checked()
    role_box(modal, "read@browserusers").uncheck()
    role_box(modal, "dbOwner@browserusers").check()
    modal.locator("input[name=more_roles]").fill('[{"role": "read", "db": "ledger"}]')
    with page.expect_navigation():
        modal.get_by_role("button", name="Apply").click()
    assert page.url == f"{console.base}/users?db=browserusers"
    assert tab.writes[4][0::2] == ("POST", 200), tab.writes
    assert len(tab.writes) == 5, tab.writes
    (found,) = client["browserusers"].command("usersInfo", name)["users"]
    assert sorted((role["role"], role["db"]) for role in found["roles"]) == [
        ("dbOwner", "browserusers"),
        ("read", "ledger"),
    ]
    assert sorted(its.locator(".badge").all_text_contents()) == [
        "dbOwner@browserusers",
        "read@ledger",
    ]
    assert can_log_in(console, "browserusers", name, second)

    # Dropped behind its typed name.
    its.get_by_role("button", name="Drop").click()
    drop = confirm_behind(tab, name, "Drop user")
    assert "logged in as" not in page.locator("#modal").text_content()
    with page.expect_navigation():
        drop.click()
    assert tab.writes[5][0::2] == ("DELETE", 200), tab.writes
    assert len(tab.writes) == 6, tab.writes
    assert tab.write_headers(5).get("x-admin-token") == console.token
    assert client["browserusers"].command("usersInfo", 1)["users"] == []
    assert page.locator("#users-table").get_by_text("No users on this database.").count() == 1
    assert page.url == f"{console.base}/users?db=browserusers"
    not_pwned(tab)
    kept = [str(entry) for entry in _history(console)]
    assert not [entry for entry in kept if first in entry or second in entry]


def test_a_role_is_created_changed_and_dropped(tab: Tab, console: Server) -> None:
    db = console.client["browserroles"]
    name = "aud " + HOSTILE_INDEX
    privileges = [
        {"resource": {"db": "browserroles", "collection": "c"}, "actions": ["find", "insert"]}
    ]

    def the_role() -> dict[str, Any]:
        (role,) = db.command("rolesInfo", name, showPrivileges=True)["roles"]
        return role

    page = tab.page
    open_console(tab, console, "/users?db=browserroles")
    page.locator("nav.breadcrumb").get_by_role("link", name="Roles").click()
    page.wait_for_url(f"{console.base}/roles?db=browserroles")
    # The server's own roles are listed, with nothing to change them.
    read = row(tab, "readWrite")
    assert "built-in" in read.locator("td").first.text_content()
    assert read.get_by_role("button").count() == 0
    read.locator("summary").click()
    assert "insert" in read.locator(".action-pill").all_text_contents()

    page.locator("summary", has_text="+ New role").click()
    form = page.locator("form[method=post][action^='/roles']")
    form.locator("input[name=name]").fill(name)
    form.locator("textarea[name=privileges]").fill(json.dumps(privileges))
    form.locator("input[name=roles]").fill('["read"]')
    form.get_by_role("button", name="Create role").click()
    page.wait_for_url(re.compile("notice="))
    assert page.locator(".notice").text_content().strip() == f"Created role {name}."
    assert tab.writes == [("POST", "/roles?db=browserroles", 303)], tab.writes
    made = the_role()
    assert made["privileges"] == privileges
    assert made["roles"] == [{"role": "read", "db": "browserroles"}]
    its = row(tab, "aud ")
    assert its.locator("td").first.locator("code").text_content() == name
    assert its.locator("td").nth(1).locator(".badge").all_text_contents() == ["read@browserroles"]
    assert its.locator(".action-pill").all_text_contents() == ["find", "insert"]

    # Edited: a refusal is the server's, in the modal, with what was typed.
    its.get_by_role("button", name="Edit").click()
    inherited = page.locator("#modal textarea[name=roles]")
    inherited.wait_for()
    assert json.loads(page.locator("#modal textarea[name=privileges]").input_value()) == privileges
    assert json.loads(inherited.input_value()) == [{"role": "read", "db": "browserroles"}]
    inherited.fill('["no-such-role"]')
    with page.expect_response(lambda reply: reply.request.method == "POST"):
        page.locator("#modal").get_by_role("button", name="Save").click()
    page.locator("#modal .error").wait_for()
    with pytest.raises(pymongo.errors.OperationFailure) as said:
        db.command("updateRole", name, roles=["no-such-role"])
    assert page.locator("#modal .error").text_content().strip() == said.value.details["errmsg"]
    assert inherited.input_value() == '["no-such-role"]'
    assert the_role() == made
    inherited.fill('["readWrite"]')
    with page.expect_navigation():
        page.locator("#modal").get_by_role("button", name="Save").click()
    assert [(m, s) for m, _, s in tab.writes[1:]] == [("POST", 400), ("POST", 200)], tab.writes
    assert tab.write_headers(2).get("x-admin-token") == console.token
    changed = the_role()
    assert changed["roles"] == [{"role": "readWrite", "db": "browserroles"}]
    assert changed["privileges"] == privileges
    assert its.locator("td").nth(1).locator(".badge").all_text_contents() == [
        "readWrite@browserroles"
    ]

    its.get_by_role("button", name="Drop").click()
    drop = confirm_behind(tab, name, "Drop role")
    with page.expect_navigation():
        drop.click()
    assert tab.writes[3][0::2] == ("DELETE", 200), tab.writes
    assert db.command("rolesInfo", 1)["roles"] == []
    assert row(tab, "aud ").count() == 0
    not_pwned(tab)


def test_under_auth_the_operations_pages_are_refused_and_a_user_drops_itself(
    tab: Tab, secured: Server
) -> None:
    """`reader` gets the server's refusal on each page, with the console
    around it and nothing asking again; a user who drops itself is sent to
    the login."""
    page = tab.page
    log_in(tab, secured, "reader", "reader-pw")
    for path in ("/connections", "/cursors", "/logs", "/oplog", "/profiler", "/users", "/roles"):
        reply = page.goto(f"{secured.base}{path}")
        assert reply.status == 403, path
        assert (
            page.locator("div.error").first.text_content().strip().startswith("not authorized")
        ), path
        assert page.locator("aside.sidebar").count() == 1, path
        assert page.locator("[hx-trigger^='every']").count() == 0, path
    page.locator("form[action='/logout'] button").click()
    page.wait_for_url(f"{secured.base}/login")
    del tab.writes[:]
    del tab.requests[:]

    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        root.admin.command(
            "createUser", "browser-boss", pwd="boss-pw", roles=[{"role": "root", "db": "admin"}]
        )
        try:
            log_in(tab, secured, "browser-boss", "boss-pw")
            page.goto(f"{secured.base}/users")
            assert page.locator("#auth-off").count() == 0
            its = row(tab, "browser-boss")
            assert its.locator(".badge").all_text_contents() == ["root@admin"]
            # Another user's row has no warning; its own has.
            row(tab, "reader").get_by_role("button", name="Drop").click()
            page.locator("#modal .confirm-input").wait_for()
            assert "logged in as" not in page.locator("#modal").text_content()
            page.locator("#modal").get_by_role("button", name="Cancel").click()
            page.locator("#modal .confirm-input").wait_for(state="detached")
            its.get_by_role("button", name="Drop").click()
            drop = confirm_behind(tab, "browser-boss", "Drop user")
            assert "the user you are logged in as" in " ".join(
                page.locator("#modal").text_content().split()
            )
            drop.click()
            page.wait_for_url(f"{secured.base}/login")
            assert tab.writes[-1] == ("DELETE", "/users/admin/browser-boss", 200), tab.writes
            names = [user["user"] for user in root.admin.command("usersInfo", 1)["users"]]
            assert sorted(names) == ["reader", "root"]
            # The session is over: a page asks for the login, and the
            # password no longer logs in.
            page.goto(f"{secured.base}/users")
            assert page.url == f"{secured.base}/login"
            page.locator("input[name=user]").fill("browser-boss")
            page.locator("input[name=password]").fill("boss-pw")
            page.get_by_role("button", name="Log in").click()
            page.locator("div.error").wait_for()
            assert "Authentication failed" in page.locator("main").text_content()
        finally:
            if root.admin.command("usersInfo", "browser-boss")["users"]:
                root.admin.command("dropUser", "browser-boss")


# --- slice 8: maintenance and backup ---------------------------------------

#: A database name that would end a quoted string in a script expression.
HOSTILE_DB = "x'||(__pwned=1)||'<b>"
#: A collection name that is script and markup.
HOSTILE_COLLECTION = 'x\' || (window.__pwned = 1) || \'"<img src=x onerror="window.__pwned=2">'


def submit(tab: Tab, button: Any) -> int:
    """Press a plain form's button; the status of the page that comes back
    (after the redirect, if the form was carried out)."""
    with tab.page.expect_navigation() as arrived:
        button.click()
    status: int = arrived.value.status
    return status


def notice(tab: Tab) -> str:
    return " ".join(tab.page.locator("div.notice").text_content().split())


def errors(tab: Tab) -> list[str]:
    return [" ".join(text.split()) for text in tab.page.locator("div.error").all_text_contents()]


def test_the_maintenance_buttons_run_their_commands(tab: Tab, console: Server) -> None:
    page = tab.page
    open_console(tab, console, "/maintenance")
    assert page.locator("aside a.nav-current").text_content() == "Maintenance"
    for button, path, said in (
        ("Force checkpoint (fsync)", "/maintenance/fsync", "Checkpoint taken: fsync answered"),
        ("Prune oplog", "/maintenance/prune-oplog", "Pruned "),
        ("Prune TTL", "/maintenance/prune-ttl", "Deleted "),
    ):
        assert submit(tab, page.get_by_role("button", name=button)) == 200
        assert notice(tab).startswith(said), button
        assert page.url.startswith(f"{console.base}/maintenance?notice=")
        assert tab.writes[-1] == ("POST", path, 303), tab.writes
    # The token went in the form, where the page put it.
    assert all(
        "x-admin-token" not in headers
        for headers in map(tab.write_headers, range(len(tab.requests)))
    )

    # A collection of this test's own: others in this file change `shop`.
    things = console.client["upkeep-tools"]["things"]
    things.drop()
    things.insert_many([{"_id": i} for i in range(4)])
    tools = page.locator("#collection-tools")
    tools.locator("input[name=db]").fill("upkeep-tools")
    tools.locator("input[name=coll]").fill("things")
    assert submit(tab, tools.get_by_role("button", name="Validate")) == 200
    assert page.locator("#tool-result-title .badge").text_content() == "valid"
    reply = json.loads(page.locator("#tool-result").text_content())
    assert reply["valid"] is True and reply["ns"] == "upkeep-tools.things"
    assert reply["nrecords"] in ({"$numberLong": "4"}, {"$numberInt": "4"})
    # The form keeps what was typed. Compact is refused until it is forced.
    tools = page.locator("#collection-tools")
    assert tools.locator("input[name=coll]").input_value() == "things"
    assert submit(tab, tools.get_by_role("button", name="Compact")) == 400
    assert errors(tab)[0].startswith("will not run compact on an active replica set primary")
    assert page.locator("#tool-result").count() == 0
    tools = page.locator("#collection-tools")
    tools.locator("input[name=force]").check()
    assert submit(tab, tools.get_by_role("button", name="Compact")) == 200
    assert "bytesFreed" in json.loads(page.locator("#tool-result").text_content())
    assert page.locator("#collection-tools input[name=force]").is_checked()

    # A name that is markup is shown, in the field and in the refusal, as text.
    tools = page.locator("#collection-tools")
    tools.locator("input[name=coll]").fill(HOSTILE_COLLECTION)
    assert submit(tab, tools.get_by_role("button", name="Validate")) == 400
    assert HOSTILE_COLLECTION in errors(tab)[0]
    assert page.locator("#collection-tools input[name=coll]").input_value() == HOSTILE_COLLECTION
    not_pwned(tab)
    assert things.count_documents({}) == 4


def test_a_database_is_dropped_behind_its_typed_name(tab: Tab, console: Server) -> None:
    page = tab.page
    console.client[HOSTILE_DB]["c"].insert_one({"_id": 1})
    open_console(tab, console, "/maintenance")
    its = page.locator("#maintenance-databases tbody tr", has_text=HOSTILE_DB)
    its.get_by_role("button", name="Drop database").click()
    page.locator("#modal .confirm-input").wait_for()
    assert HOSTILE_DB in page.locator("#modal").text_content()
    page.locator("#modal").get_by_role("button", name="Cancel").click()
    page.locator("#modal .confirm-input").wait_for(state="detached")
    assert tab.writes == [] and HOSTILE_DB in console.client.list_database_names()

    its.get_by_role("button", name="Drop database").click()
    drop = confirm_behind(tab, HOSTILE_DB, "Drop database")
    with page.expect_navigation(url=re.compile(r"/maintenance\?notice=")):
        drop.click()
    assert notice(tab) == f"dropDatabase run on {HOSTILE_DB}: the server answered ok."
    assert len(tab.writes) == 1 and tab.writes[0][0] == "DELETE" and tab.writes[0][2] == 200
    assert tab.write_headers(0).get("x-admin-token") == console.token
    assert HOSTILE_DB not in console.client.list_database_names()
    assert page.locator("#maintenance-databases tbody tr", has_text=HOSTILE_DB).count() == 0
    assert "shop" in console.client.list_database_names()
    not_pwned(tab)

    # One the server refuses: its words in the modal, which stays.
    page.locator("#maintenance-databases tbody tr", has_text="local").get_by_role(
        "button", name="Drop database"
    ).click()
    drop = confirm_behind(tab, "local", "Drop database")
    drop.click()
    refusal = page.locator("#modal div.error")
    refusal.wait_for()
    assert "Cannot drop 'local' database" in refusal.text_content()
    assert tab.writes[-1][2] == 400
    assert page.url.startswith(f"{console.base}/maintenance?notice=dropDatabase")


def test_a_collection_is_dropped_behind_its_typed_namespace(tab: Tab, console: Server) -> None:
    page = tab.page
    made = console.client["upkeep"]
    made[HOSTILE_COLLECTION].insert_one({"_id": 1})
    made["kept"].insert_one({"_id": 1})
    open_console(tab, console, "/maintenance")
    form = page.locator("#drop-collection")
    form.locator("input[name=db]").fill("upkeep")
    form.locator("input[name=coll]").fill(HOSTILE_COLLECTION)
    form.get_by_role("button", name="Drop collection").click()
    drop = confirm_behind(tab, f"upkeep.{HOSTILE_COLLECTION}", "Drop collection")
    assert tab.writes == [] and HOSTILE_COLLECTION in made.list_collection_names()
    with page.expect_navigation(url=re.compile(r"/maintenance\?notice=")):
        drop.click()
    assert notice(tab) == f"Dropped collection upkeep.{HOSTILE_COLLECTION}."
    assert made.list_collection_names() == ["kept"]
    assert [(method, status) for method, _, status in tab.writes] == [("DELETE", 200)]
    not_pwned(tab)


def test_the_backup_page_writes_and_extracts_an_archive(
    tab: Tab, console: Server, tmp_path: Any
) -> None:
    page = tab.page
    before = list(console.client["shop"]["orders"].find().sort("_id"))
    open_console(tab, console, "/backup")
    assert page.locator("aside a.nav-current").text_content() == "Backup"
    said = " ".join(page.locator("#server-paths").text_content().split())
    assert "on the machine the server runs on, not on the one this browser is on" in said
    # A recovery to a moment is a command to run, not a control.
    recovery = page.locator("#pitr-restore")
    assert "secantusd-mdb restore --source SOURCE" in recovery.text_content()
    assert recovery.locator("form, button, input").count() == 0

    archive = tmp_path / "it's a (store) & more.tar.gz"
    form = page.locator("#backup-archive")
    form.locator("input[name=output_path]").fill(str(archive))
    assert submit(tab, form.get_by_role("button", name="Write backup archive")) == 200
    assert notice(tab).startswith(f"Backup archive written to {archive} (")
    assert archive.stat().st_size > 0
    assert tab.writes[-1] == ("POST", "/backup/archive", 303)

    target = tmp_path / "restored"
    form = page.locator("#restore-archive")
    form.locator("input[name=archive_path]").fill(str(archive))
    form.locator("input[name=target_dir]").fill(str(target))
    assert submit(tab, form.get_by_role("button", name="Extract archive")) == 200
    assert notice(tab).startswith("Extracted ") and "This server is unchanged" in notice(tab)
    assert any(target.iterdir())

    # Again: the directory is not empty, and the server says so. The form
    # keeps the paths; over the files only with the box and the directory
    # typed a second time.
    form = page.locator("#restore-archive")
    form.locator("input[name=archive_path]").fill(str(archive))
    form.locator("input[name=target_dir]").fill(str(target))
    assert submit(tab, form.get_by_role("button", name="Extract archive")) == 400
    assert "target directory is not empty" in errors(tab)[0]
    form = page.locator("#restore-archive")
    assert form.locator("input[name=archive_path]").input_value() == str(archive)
    assert form.locator("input[name=target_dir]").input_value() == str(target)
    form.locator("input[name=allow_existing]").check()
    assert submit(tab, form.get_by_role("button", name="Extract archive")) == 400
    assert errors(tab)[0].startswith("To extract over a directory that is not empty, type")
    form = page.locator("#restore-archive")
    assert form.locator("input[name=allow_existing]").is_checked()
    form.locator("input[name=confirm_target]").fill(str(target))
    assert submit(tab, form.get_by_role("button", name="Extract archive")) == 200
    assert notice(tab).startswith("Extracted ")

    # A path that is markup: the refusal and the field show it as text.
    hostile = str(tmp_path / '<img src=x onerror="window.__pwned=1">' / "x.tar.gz")
    form = page.locator("#backup-archive")
    form.locator("input[name=output_path]").fill(hostile)
    assert submit(tab, form.get_by_role("button", name="Write backup archive")) == 400
    assert len(errors(tab)) == 1 and page.locator("div.notice").count() == 0
    assert page.locator("#backup-archive input[name=output_path]").input_value() == hostile
    not_pwned(tab)

    pitr = tmp_path / "pitr"
    form = page.locator("#base-snapshot")
    form.locator("input[name=archive_dir]").fill(str(pitr))
    assert submit(tab, form.get_by_role("button", name="Take base snapshot")) == 200
    assert notice(tab).startswith("Base snapshot written to ")
    assert [path.name.startswith("base-") for path in pitr.iterdir()] == [True]
    # The server went on serving what it served.
    assert list(console.client["shop"]["orders"].find().sort("_id")) == before


def test_under_auth_a_reader_is_refused_maintenance_and_backup_on_the_page(
    tab: Tab, secured: Server, tmp_path: Any
) -> None:
    page = tab.page
    log_in(tab, secured, "reader", "reader-pw")
    del tab.writes[:]
    assert page.goto(f"{secured.base}/maintenance").status == 200
    assert submit(tab, page.get_by_role("button", name="Force checkpoint (fsync)")) == 403
    assert errors(tab)[0].startswith("not authorized on admin to execute command { fsync: ")
    assert page.locator("aside.sidebar").count() == 1 and page.locator("div.notice").count() == 0

    # A drop from the modal: the refusal in the modal, and nothing dropped.
    page.locator("#maintenance-databases tbody tr", has_text="shop").get_by_role(
        "button", name="Drop database"
    ).click()
    confirm_behind(tab, "shop", "Drop database").click()
    refusal = page.locator("#modal div.error")
    refusal.wait_for()
    assert refusal.text_content().strip().startswith("not authorized on shop to execute command")
    assert tab.writes[-1] == ("DELETE", "/maintenance/databases/shop", 403)

    assert page.goto(f"{secured.base}/backup").status == 200
    assert "reader@admin" in page.locator("#server-paths").text_content()
    archive = tmp_path / "readers.tar.gz"
    form = page.locator("#backup-archive")
    form.locator("input[name=output_path]").fill(str(archive))
    assert submit(tab, form.get_by_role("button", name="Write backup archive")) == 403
    assert errors(tab)[0].startswith(
        "not authorized on admin to execute command { secantusAdmin.backupArchive: "
    )
    assert page.locator("#backup-archive input[name=output_path]").input_value() == str(archive)
    assert not archive.exists()
    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        assert root["shop"]["orders"].count_documents({}) == 3


# --- slice 9: schema sampling and the geo plot ------------------------------

#: A field name and an `_id` that would run if either were ever markup.
PWN_FIELD = '<img src=x onerror="window.__pwned=1">'
PWN_ID = '"></title></svg><script>window.__pwned=1</script><img src=x onerror="window.__pwned=1">'


def requests_of(tab: Tab) -> list[str]:
    """Record the address of every request the tab makes from now on."""
    asked: list[str] = []
    tab.page.on("request", lambda request: asked.append(request.url))
    return asked


def only_the_console(asked: list[str], srv: Server) -> None:
    """Every request went to the console: no tile server, no CDN, no font."""
    assert asked, "the page made no request at all"
    elsewhere = [url for url in asked if not url.startswith(f"{srv.base}/")]
    assert elsewhere == [], elsewhere


def schema_paths(tab: Tab) -> dict[str, str]:
    """Each row of the schema table: its path as shown, to its types."""
    rows = tab.page.locator("#schema-paths tbody tr")
    found = {}
    for index in range(rows.count()):
        cells = rows.nth(index).locator("td")
        path = " ".join(cells.nth(0).text_content().replace("›", " › ").split())
        found[path] = " ".join(cells.nth(2).text_content().split())
    return found


def test_the_schema_page_samples_a_collection_and_the_size_is_chosen(
    tab: Tab, console: Server
) -> None:
    from bson.decimal128 import Decimal128
    from bson.int64 import Int64

    things = console.client["surveyed"]["things"]
    things.insert_many(
        [
            {"_id": 1, "n": 1, "at": {"city": "x"}, "tags": ["a", Int64(2)]},
            {"_id": 2, "n": Int64(2), PWN_FIELD: {"a.b": 1}},
            {"_id": 3, "n": 2.5},
            {"_id": 4, "n": Decimal128("1.5"), "</td><script>window.__pwned=1</script>": 1},
        ]
    )
    page = tab.page
    asked = requests_of(tab)
    open_console(tab, console, "/db/surveyed/things")
    with page.expect_navigation():
        page.get_by_role("link", name="Schema", exact=True).click()
    assert page.url == f"{console.base}/db/surveyed/things/schema"
    assert page.locator("#schema-summary strong").first.text_content() == "4"
    assert schema_paths(tab) == {
        "</td><script>window.__pwned=1</script>": "int (1)",
        f"{PWN_FIELD}": "object (1)",
        f"{PWN_FIELD} › a.b": "int (1)",
        "_id": "int (4)",
        "at": "object (1)",
        "at › city": "string (1)",
        # BSON's four numbers, not JavaScript's one.
        "n": "decimal (1) double (1) int (1) long (1)",
        "tags": "array (1)",
        "tags › [ ]": "long (1) string (1)",
    }
    # The names are text: no element was made of one.
    assert page.locator("#schema-paths img, #schema-paths script").count() == 0
    not_pwned(tab)

    # The size is one of a short list, and "Sample again" asks for it.
    size = page.locator("#schema-sample select[name=size]")
    assert size.input_value() == "100"
    assert [option.get_attribute("value") for option in size.locator("option").all()] == [
        "100",
        "500",
        "1000",
    ]
    size.select_option("500")
    with page.expect_navigation():
        page.locator("#schema-sample").get_by_role("button", name="Sample again").click()
    assert page.url == f"{console.base}/db/surveyed/things/schema?size=500"
    assert page.locator("#schema-sample select[name=size]").input_value() == "500"
    assert len(schema_paths(tab)) == 9
    # The page's links: back to the documents, and on to the plot.
    with page.expect_navigation():
        page.locator(".page-actions").get_by_role("link", name="Geo", exact=True).click()
    assert page.url == f"{console.base}/db/surveyed/things/geo"
    assert page.locator("#geo-no-index").count() == 1 and page.locator("svg#geo-plot").count() == 0
    not_pwned(tab)
    assert tab.writes == []
    only_the_console(asked, console)


def test_the_geo_page_plots_the_geometries_and_asks_nothing_of_anywhere_else(
    tab: Tab, console: Server
) -> None:
    places = console.client["surveyed"]["places"]
    places.create_index([("loc", "2dsphere")])
    places.create_index([("legacy", "2d")])
    places.insert_many(
        [
            {"_id": 1, "loc": {"type": "Point", "coordinates": [-73.97, 40.77]}},
            {
                "_id": 2,
                "loc": {"type": "LineString", "coordinates": [[-74.0, 40.7], [-73.9, 40.8]]},
            },
            {
                "_id": 3,
                "loc": {
                    "type": "Polygon",
                    "coordinates": [[[-74.0, 40.7], [-74.0, 40.8], [-73.9, 40.8], [-74.0, 40.7]]],
                },
            },
            {
                "_id": PWN_ID,
                "loc": {
                    "type": "Point",
                    "coordinates": [-73.95, 40.75],
                    "name": "</script><script>window.__pwned=1</script>",
                    "onload": "window.__pwned=1",
                },
            },
            {"_id": 5, "legacy": [10, 20]},
            {"_id": 6, "legacy": {"x": 11, "y": 21}},
        ]
    )
    page = tab.page
    asked = requests_of(tab)
    open_console(tab, console, "/db/surveyed/places")
    with page.expect_navigation():
        page.get_by_role("link", name="Geo", exact=True).click()
    assert page.url == f"{console.base}/db/surveyed/places/geo"
    assert "This is a plot, not a map." in page.locator("#geo-not-a-map").text_content()
    plot = page.locator("svg#geo-plot")
    assert plot.is_visible()
    assert plot.locator("circle.geo-point").count() == 2
    assert plot.locator("polyline.geo-line").count() == 1
    assert plot.locator("path.geo-polygon").count() == 1
    assert plot.locator("line.geo-grid").count() > 0
    # The plot holds shapes, grid lines, labels and titles, and nothing a
    # document brought with it.
    kinds = plot.evaluate("svg => [...new Set([...svg.querySelectorAll('*')].map(e => e.tagName))]")
    assert sorted(kinds) == ["circle", "line", "path", "polyline", "text", "title"]
    handlers = plot.evaluate(
        "svg => [svg, ...svg.querySelectorAll('*')].flatMap(e => e.getAttributeNames())"
        ".filter(name => name.startsWith('on') || name === 'href')"
    )
    assert handlers == []
    # A shape says whose it is, as text.
    titles = [title.text_content() for title in plot.locator("title").all()]
    assert titles == ["3", "2", "1", PWN_ID]
    assert page.locator("main script, main img, main iframe").count() == 0
    not_pwned(tab)

    # The table lists the documents drawn, each a link to its page.
    listed = page.locator("#geo-features tbody tr")
    assert listed.count() == 4
    assert [" ".join(listed.nth(i).text_content().split()) for i in range(4)] == [
        "1 Point 1",
        "2 LineString 2",
        "3 Polygon 4",
        f"{PWN_ID} Point 1",
    ]

    # The field is one of the collection's geo indexes; the size, one of a
    # short list. "Sample again" asks for both.
    field_choice = page.locator("#geo-sample select[name=field]")
    assert [option.get_attribute("value") for option in field_choice.locator("option").all()] == [
        "loc",
        "legacy",
    ]
    size = page.locator("#geo-sample select[name=size]")
    assert size.input_value() == "200"
    assert [option.get_attribute("value") for option in size.locator("option").all()] == [
        "100",
        "200",
        "500",
        "1000",
    ]
    field_choice.select_option("legacy")
    size.select_option("1000")
    with page.expect_navigation():
        page.locator("#geo-sample").get_by_role("button", name="Sample again").click()
    assert page.url == f"{console.base}/db/surveyed/places/geo?field=legacy&size=1000"
    assert page.locator("#geo-sample select[name=field]").input_value() == "legacy"
    assert page.locator("#geo-sample select[name=size]").input_value() == "1000"
    assert page.locator("svg#geo-plot circle.geo-point").count() == 2
    assert page.locator("#geo-summary strong").first.text_content() == "6"

    # A listed document's link is its page.
    with page.expect_navigation():
        page.locator("#geo-features tbody tr").first.get_by_role("link").click()
    assert "/db/surveyed/places/docs/" in page.url
    assert page.locator("aside.sidebar").count() == 1
    not_pwned(tab)
    assert tab.writes == []
    only_the_console(asked, console)


def test_under_auth_a_reader_is_refused_the_schema_and_geo_of_what_it_cannot_read(
    tab: Tab, secured: Server
) -> None:
    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        for name in ("shop", "ledger"):
            root[name]["sites"].create_index([("loc", "2dsphere")])
            root[name]["sites"].insert_one({"_id": 1, "loc": [1, 2], "hidden-field": 1})
    page = tab.page
    asked = requests_of(tab)
    log_in(tab, secured, "reader", "reader-pw")
    assert page.goto(f"{secured.base}/db/shop/sites/schema").status == 200
    assert "hidden-field" in schema_paths(tab)
    assert page.goto(f"{secured.base}/db/shop/sites/geo").status == 200
    assert page.locator("svg#geo-plot circle.geo-point").count() == 1
    for kind, command in (("schema", "aggregate"), ("geo", "listIndexes")):
        assert page.goto(f"{secured.base}/db/ledger/sites/{kind}").status == 403
        refusal = page.locator("div.error").text_content().strip()
        assert refusal.startswith(
            f'not authorized on ledger to execute command {{ {command}: "sites"'
        ), refusal
        assert page.locator("aside.sidebar").count() == 1
        assert page.locator("svg#geo-plot, #schema-paths").count() == 0
        assert "hidden-field" not in page.content()
    only_the_console(asked, secured)
