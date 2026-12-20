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

import os
import re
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
    page.wait_for_load_state("networkidle")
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
    page.wait_for_load_state("networkidle")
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
