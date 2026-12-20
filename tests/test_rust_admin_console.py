"""The admin console `secantusd-mdb` serves on a second port (`--admin-port`).

Starts the real binary on a store of its own, writes documents with pymongo,
and reads the console's pages over HTTP with the standard library, as a
browser would ask for them: that the console is announced after the listening
line, that nothing but `/healthz` and `/static/` is served without its token,
that the pages show what the store holds (databases, collections, documents,
page by page), and that there is no console at all unless one is asked for
(`tasks/plan-rust-admin-ui.md`, slice 1).

On a server started with `--auth` the console has no privileges of its own:
the token gets the login page and no data, the password is checked by the
server's SCRAM, a session's pages show what its user's roles allow (and a 403
for the rest), logging out ends it, and a POST that carries only the browser's
cookies is refused.

The pages themselves, over a fake backend, are tested in
`crates/secantus-admin/tests/console.rs`.

Skipped unless the binary is built (`./inv rust-binary-build`), or
`SECANTUSDB_BIN` names one.
"""

from __future__ import annotations

import contextlib
import html
import json
import os
import pathlib
import re
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Iterator
from dataclasses import dataclass
from typing import Any

import pytest

from tests.server_pipes import drain, watch_server
from tests.server_process import SPAWN_KWARGS, executable
from tests.server_process import stop as stop_server

pymongo = pytest.importorskip("pymongo")

REPO = pathlib.Path(__file__).resolve().parent.parent
_BANNER = re.compile(r"secantusd-mdb listening on (\S+):(\d+)")
#: The line after it: the console's address, and a 256-bit token in base64.
_ADMIN = re.compile(r"^admin console on (http://127\.0\.0\.1:(\d+))/\?t=([A-Za-z0-9_-]{43})$")
COOKIE = "secantus-admin-token"
SESSION = "secantus-admin-session"


def _binary() -> pathlib.Path | None:
    env = os.environ.get("SECANTUSDB_BIN")
    if env:
        path = pathlib.Path(env)
        if not path.exists() and sys.platform == "win32" and not path.suffix:
            path = path.with_suffix(".exe")
        if not path.exists():
            # Naming a binary means "test THIS one": a skip here would let a
            # run that tested nothing pass (see test_rust_binary_smoke.py).
            raise RuntimeError(f"SECANTUSDB_BIN={env!r} does not exist")
        return path
    built = executable(REPO / "crates/secantusdb/target/debug/secantusd-mdb")
    return built if built.exists() else None


_BIN = _binary()
pytestmark = pytest.mark.skipif(
    _BIN is None,
    reason="secantusd-mdb not built (./inv rust-binary-build, or set SECANTUSDB_BIN)",
)


@dataclass
class Server:
    proc: subprocess.Popen[str]
    client: Any
    #: `host:port` of the wire listener, as the banner gives it.
    address: str
    #: Everything the server printed up to and including its banner lines.
    said: list[str]
    #: `http://127.0.0.1:<port>`, and the token; `None` with no console.
    base: str | None
    token: str | None


@contextlib.contextmanager
def server(store: pathlib.Path, *args: str) -> Iterator[Server]:
    """A `secantusd-mdb` on `store` with `args`, stopped cleanly on the way
    out; a stop that is not clean (exit code, or a hang) fails the test."""
    assert _BIN is not None
    proc = subprocess.Popen(
        [str(_BIN), "--port", "0", "--storage-path", str(store), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        **SPAWN_KWARGS,  # type: ignore[call-overload]
    )
    watch_server(proc, store)
    try:
        assert proc.stdout is not None
        said: list[str] = []
        banner = None
        for _ in range(20):
            line = proc.stdout.readline()
            said.append(line)
            banner = _BANNER.search(line)
            if banner or not line:
                break
        assert banner, f"secantusd-mdb did not start: {''.join(said)!r}"
        base = token = None
        if "--admin-port" in args or "--config" in args:
            # The very next line, never in place of the one launchers parse.
            line = proc.stdout.readline()
            said.append(line)
            admin = _ADMIN.match(line.rstrip("\r\n"))
            assert admin, f"no admin console line after the banner: {line!r}"
            base, token = admin.group(1), admin.group(3)
        drain(proc)
        client = pymongo.MongoClient(
            host=banner.group(1), port=int(banner.group(2)), serverSelectionTimeoutMS=10_000
        )
        try:
            address = f"{banner.group(1)}:{banner.group(2)}"
            yield Server(proc, client, address, said, base, token)
        finally:
            client.close()
    finally:
        stop_server(proc, timeout=120)
    assert proc.returncode == 0, f"the server exited {proc.returncode}"


@dataclass
class Reply:
    status: int
    headers: Any
    text: str


#: No proxy and no cookie jar: each request carries exactly what the test
#: gives it, so "the cookie alone opens the console" is tested, not assumed.
class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect is a reply to look at (its status, where it points), not
    one to follow."""

    def redirect_request(self, *_args: Any, **_kwargs: Any) -> None:
        return None


_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect())


def fetch(
    url: str,
    *,
    headers: dict[str, str] | None = None,
    method: str = "GET",
    form: dict[str, str] | None = None,
) -> Reply:
    """One request. `form`: a POST of these fields, as a browser's form."""
    data = None
    if form is not None:
        data, method = urllib.parse.urlencode(form).encode("ascii"), "POST"
    request = urllib.request.Request(url, data=data, headers=headers or {}, method=method)
    try:
        with _OPENER.open(request, timeout=30) as reply:
            return Reply(reply.status, reply.headers, reply.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        return Reply(error.code, error.headers, error.read().decode("utf-8"))


def page(srv: Server, path: str) -> Reply:
    """`path` asked for with the token as its header."""
    assert srv.base and srv.token
    return fetch(srv.base + path, headers={"X-Admin-Token": srv.token})


def doc_ids(text: str) -> list[str]:
    """The `_id` column of a collection page, top to bottom."""
    return [html.unescape(cell) for cell in re.findall(r'<td class="doc-id">([^<]*)</td>', text)]


def next_link(text: str) -> str | None:
    """The address of a collection page's "Next page" link."""
    found = re.search(r'<a href="([^"]*&cursor=[^"]*)">\s*Next page', text)
    return html.unescape(found.group(1)) if found else None


@pytest.fixture(scope="module")
def console(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Server]:
    """A server with a console, and a little data: `shop.orders` (25
    documents), `shop.capped` (a capped collection) and a collection whose
    name is markup."""
    with server(tmp_path_factory.mktemp("admin-console"), "--admin-port", "0") as srv:
        shop = srv.client["shop"]
        shop["orders"].insert_many(
            [
                {"_id": i, "item": f"widget-{i:02d}", "kind": "even" if i % 2 == 0 else "odd"}
                for i in range(1, 26)
            ]
        )
        shop.create_collection("capped", capped=True, size=4096)
        shop[HOSTILE].insert_one({"_id": "</pre><script>alert('id')</script>", "n": 1})
        yield srv


#: A legal collection name that is markup, a path separator and a query.
HOSTILE = "<script>alert('c')</script>/a?b#c&d"


def test_the_console_is_announced_after_the_listening_line(console: Server) -> None:
    assert _BANNER.search(console.said[-2]), console.said
    assert console.said[-1].startswith("admin console on http://127.0.0.1:"), console.said
    assert console.base and console.token
    # A port of its own, on loopback, with a token from this launch.
    port = console.base.rsplit(":", 1)[1]
    assert port not in ("0", console.address.rsplit(":", 1)[1])


def test_nothing_is_served_without_the_token(console: Server) -> None:
    assert console.base
    for path in ("/", "/db", "/db/shop", "/db/shop/orders", "/server", "/no-such-page"):
        for headers in ({}, {"X-Admin-Token": "wrong"}, {"Cookie": f"{COOKIE}=wrong"}):
            reply = fetch(console.base + path, headers=headers)
            assert reply.status == 401, (path, headers)
            assert json.loads(reply.text) == {"error": "missing or invalid admin token"}
            assert "shop" not in reply.text
            assert reply.headers.get("Set-Cookie") is None
    assert fetch(console.base + "/?t=wrong").status == 401
    assert fetch(console.base + "/db", method="POST").status == 401


def test_healthz_and_static_files_are_open(console: Server) -> None:
    assert console.base
    reply = fetch(console.base + "/healthz")
    assert reply.status == 200
    version = console.client.admin.command("buildInfo")["secantusVersion"]
    assert json.loads(reply.text) == {
        "ok": True,
        "version": version,
        "mongo_ok": True,
        "mongo_detail": "ok",
    }
    for path, content_type in (
        ("/static/css/admin.css", "text/css; charset=utf-8"),
        ("/static/js/htmx.min.js", "text/javascript; charset=utf-8"),
        ("/static/js/alpine.min.js", "text/javascript; charset=utf-8"),
    ):
        reply = fetch(console.base + path)
        assert reply.status == 200, path
        assert reply.headers["Content-Type"] == content_type
        assert len(reply.text) > 1000, path
    assert fetch(console.base + "/static/../db").status == 404
    assert fetch(console.base + "/static/nope.js").status == 404


def test_each_way_of_presenting_the_token_opens_the_console(console: Server) -> None:
    assert console.base and console.token
    # The address the server printed.
    first = fetch(f"{console.base}/?t={console.token}")
    assert first.status == 200
    assert "<h1>Dashboard</h1>" in first.text
    cookie = first.headers["Set-Cookie"]
    assert cookie == f"{COOKIE}={console.token}; HttpOnly; Path=/; SameSite=Strict"
    # Then the cookie alone, as a browser's next click sends it, and no new one.
    by_cookie = fetch(console.base + "/db", headers={"Cookie": f"{COOKIE}={console.token}"})
    assert by_cookie.status == 200
    assert by_cookie.headers.get("Set-Cookie") is None
    # And the header, for a script.
    assert page(console, "/db").status == 200


def test_the_dashboard_is_a_snapshot_with_no_feed(console: Server) -> None:
    reply = page(console, "/")
    assert reply.status == 200
    assert f"mongodb://{console.address}" in html.unescape(reply.text)
    # The tiles' figures come from one serverStatus; nothing opens a socket
    # to the live feed, which this build does not have.
    assert '"totalCreated":' in reply.text
    assert "WebSocket" not in reply.text
    assert "Live feed not in this build yet" in reply.text


def test_the_databases_page_lists_the_database(console: Server) -> None:
    reply = page(console, "/db")
    assert reply.status == 200
    assert '<a href="/db/shop">shop</a>' in reply.text
    # As listDatabases names them, each with a size.
    for name in console.client.list_database_names():
        assert f'<a href="/db/{name}">{name}</a>' in reply.text, name
    assert re.search(r'<td class="num">[\d.]+ (B|KB|MB|GB)</td>', reply.text)


def test_the_collections_page_lists_each_collection_with_its_figures(console: Server) -> None:
    reply = page(console, "/db/shop")
    assert reply.status == 200
    assert "<h1>Collections in shop</h1>" in reply.text
    assert '<a href="/db/shop/orders">orders</a>' in reply.text
    row = reply.text.split('<a href="/db/shop/orders">orders</a>')[1].split("</tr>")[0]
    assert '<td class="num">25</td>' in row, row
    capped = reply.text.split('<a href="/db/shop/capped">capped</a>')[1].split("</tr>")[0]
    assert '<span class="badge">capped</span>' in capped
    # Read-only: nothing on the page creates, modifies or renames.
    assert "<form" not in reply.text


def test_the_collection_page_shows_the_documents(console: Server) -> None:
    reply = page(console, "/db/shop/orders")
    assert reply.status == 200
    assert "<h1>shop.orders</h1>" in reply.text
    assert doc_ids(reply.text) == [str(i) for i in range(1, 26)]
    shown = html.unescape(reply.text)
    assert '"item": "widget-07"' in shown
    assert '"kind": "odd"' in shown
    # All 25 fit the default page: no link to a next one.
    assert next_link(reply.text) is None


def test_paging_walks_the_collection_in_id_order(console: Server) -> None:
    assert console.base
    path: str | None = "/db/shop/orders?page_size=10"
    seen: list[str] = []
    sizes: list[int] = []
    while path is not None:
        reply = page(console, path)
        assert reply.status == 200, path
        ids = doc_ids(reply.text)
        seen += ids
        sizes.append(len(ids))
        assert ("First page" in reply.text) == (len(sizes) > 1), path
        path = next_link(reply.text)
        assert len(sizes) <= 5, "the pages do not end"
    assert sizes == [10, 10, 5]
    assert seen == [str(i) for i in range(1, 26)]


def test_paging_keeps_the_filter_and_the_sort(console: Server) -> None:
    query = urllib.parse.urlencode({"filter": '{"kind": "even"}', "sort": "desc", "page_size": "5"})
    first = page(console, f"/db/shop/orders?{query}")
    assert first.status == 200
    assert doc_ids(first.text) == ["24", "22", "20", "18", "16"]
    link = next_link(first.text)
    assert link is not None
    second = page(console, link)
    assert doc_ids(second.text) == ["14", "12", "10", "8", "6"]
    third = next_link(second.text)
    assert third is not None
    assert doc_ids(page(console, third).text) == ["4", "2"]


def test_a_filter_the_server_or_the_page_refuses_is_said_on_the_page(console: Server) -> None:
    for raw, status, says in (
        ("{nope", 200, "Filter is not valid JSON"),
        ('{"_id": 3}', 200, "filter must not include _id"),
        # The server's own refusal, in its words.
        ('{"$nope": 1}', 502, "unknown top level operator: $nope"),
    ):
        reply = page(console, "/db/shop/orders?" + urllib.parse.urlencode({"filter": raw}))
        assert reply.status == status, raw
        assert says in html.unescape(reply.text), (raw, reply.text)
        assert doc_ids(reply.text) == []
    # A page of an empty or absent collection says so.
    empty = page(console, "/db/shop/nothing-here")
    assert empty.status == 200
    assert "No documents in <code>shop.nothing-here</code>." in empty.text


def test_a_document_has_a_view_of_its_own(console: Server) -> None:
    listing = page(console, "/db/shop/orders").text
    links = re.findall(r'hx-get="(/db/shop/orders/docs/[^"]+)"', listing)
    assert len(links) == 25
    reply = page(console, links[6])
    assert reply.status == 200
    shown = html.unescape(reply.text)
    assert '"_id": 7' in shown
    assert '"item": "widget-07"' in shown
    # Read-only.
    assert "<form" not in reply.text
    assert page(console, "/db/shop/orders/docs/garbage").status == 404


def test_a_name_that_is_markup_is_escaped_and_still_reachable(console: Server) -> None:
    listing = page(console, "/db/shop")
    assert listing.status == 200
    for raw in ("<script>alert(", "</script>/a"):
        assert raw not in listing.text
    # Its link is one path segment, slash and query mark included...
    segment = urllib.parse.quote(HOSTILE, safe="")
    link = re.search(r'<a href="(/db/shop/[^"]*script[^"]*)">', listing.text)
    assert link is not None, listing.text
    assert link.group(1).lower() == f"/db/shop/{segment}".lower()
    # ...and leads to its documents, whose markup is text too.
    reply = page(console, link.group(1))
    assert reply.status == 200
    assert "<script>alert(" not in reply.text
    assert "</pre><script>" not in reply.text
    assert doc_ids(reply.text) == ["</pre><script>alert('id')</script>"]
    assert f"<h1>shop.{HOSTILE}</h1>" in html.unescape(reply.text)


def test_the_server_page_describes_this_server(console: Server) -> None:
    reply = page(console, "/server")
    assert reply.status == 200
    shown = html.unescape(reply.text)
    build = console.client.admin.command("buildInfo")
    for name, value in (
        ("Address", f"mongodb://{console.address}"),
        ("SecantusDB version", build["secantusVersion"]),
        ("MongoDB version it answers as", build["version"]),
        ("Replica set", "secantus"),
        ("Access control", "off"),
        ("Process id", str(console.proc.pid)),
    ):
        assert re.search(
            rf"<td>{re.escape(name)}</td>\s*<td><code>{re.escape(value)}</code></td>", shown
        ), (name, value)


def test_an_unknown_address_is_404_and_a_write_is_405(console: Server) -> None:
    assert console.base and console.token
    missing = page(console, "/no-such-page")
    assert missing.status == 404
    assert '<aside class="sidebar">' in missing.text
    assert "There is no page at this address." in missing.text
    # Pages of later slices are not there yet, and are not linked.
    assert page(console, "/query").status == 404
    assert 'href="/query"' not in missing.text
    for method in ("POST", "DELETE"):
        reply = fetch(
            console.base + "/db/shop/orders",
            headers={"X-Admin-Token": console.token},
            method=method,
        )
        assert reply.status == 405, method
    assert console.client["shop"]["orders"].count_documents({}) == 25


def test_a_server_without_auth_has_no_login(console: Server) -> None:
    assert console.base and console.token
    for reply in (
        page(console, "/login"),
        fetch(
            console.base + "/login",
            headers={"X-Admin-Token": console.token},
            form={"user": "root", "password": "x", "db": "admin"},
        ),
    ):
        assert reply.status == 303
        assert reply.headers["Location"] == "/"
        assert SESSION not in (reply.headers.get("Set-Cookie") or "")
    listing = page(console, "/db").text
    assert "Log out" not in listing
    assert "/logout" not in listing


# --- a server with access control ------------------------------------------


def _create_users(srv: Server) -> None:
    """`root`, by the localhost exception, then as root: data, and `reader`,
    who may read the database `shop`."""
    srv.client.admin.command(
        "createUser", "root", pwd="root-pw", roles=[{"role": "root", "db": "admin"}]
    )
    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{srv.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        root["shop"]["orders"].insert_many([{"_id": i} for i in range(3)])
        root["ledger"]["entries"].insert_many([{"_id": i} for i in range(3)])
        root.admin.command(
            "createUser", "reader", pwd="reader-pw", roles=[{"role": "read", "db": "shop"}]
        )


@pytest.fixture(scope="module")
def secured(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Server]:
    """A server started with `--auth`, with a console, two users and two
    databases."""
    with server(tmp_path_factory.mktemp("admin-auth"), "--auth", "--admin-port", "0") as srv:
        _create_users(srv)
        yield srv


def token_cookie(srv: Server) -> dict[str, str]:
    """What a browser that has opened the printed address sends: the token."""
    return {"Cookie": f"{COOKIE}={srv.token}"}


def try_login(srv: Server, user: str, password: str, db: str = "admin") -> Reply:
    """The login page's form, submitted: its hidden token field included."""
    assert srv.base and srv.token
    return fetch(
        srv.base + "/login",
        headers=token_cookie(srv),
        form={"admin_token": srv.token, "user": user, "password": password, "db": db},
    )


def log_in(srv: Server, user: str, password: str) -> dict[str, str]:
    """Log in; the cookies of the session, as request headers."""
    reply = try_login(srv, user, password)
    assert reply.status == 303, reply.text
    assert reply.headers["Location"] == "/"
    cookie = reply.headers["Set-Cookie"]
    found = re.fullmatch(
        rf"{SESSION}=([A-Za-z0-9_-]{{43}}); HttpOnly; Path=/; SameSite=Strict", cookie
    )
    assert found, cookie
    return {"Cookie": f"{COOKIE}={srv.token}; {SESSION}={found.group(1)}"}


def assert_a_wire_client_is_refused(srv: Server) -> None:
    for refused_command in (
        lambda: srv.client["shop"]["orders"].find_one(),
        lambda: srv.client.list_database_names(),
        lambda: srv.client.admin.command("serverStatus"),
    ):
        with pytest.raises(pymongo.errors.OperationFailure) as refused:
            refused_command()
        assert refused.value.code == 13


def test_under_auth_the_token_alone_gets_the_login_page_and_no_data(secured: Server) -> None:
    assert secured.base and secured.token
    assert_a_wire_client_is_refused(secured)
    for path in ("/", "/db", "/db/shop", "/db/shop/orders", "/server"):
        for reply in (
            fetch(f"{secured.base}{path}?t={secured.token}"),
            page(secured, path),
            fetch(secured.base + path, headers=token_cookie(secured)),
        ):
            assert reply.status == 303, path
            assert reply.headers["Location"] == "/login", path
            assert reply.text == "", path
        # htmx is told to load the login page, not to swap it in.
        partial = fetch(
            secured.base + path, headers={**token_cookie(secured), "HX-Request": "true"}
        )
        assert partial.status == 401, path
        assert partial.headers["HX-Redirect"] == "/login"
        assert partial.text == ""
    form = page(secured, "/login")
    assert form.status == 200
    assert "<h1>Log in</h1>" in form.text
    assert '<form method="post" action="/login"' in form.text
    assert 'type="password" name="password"' in form.text
    assert "A session ends after 30 minutes without use" in form.text
    # It shows nothing the server holds, and links to no page.
    assert "shop" not in form.text and "ledger" not in form.text
    assert '<a href="/db"' not in form.text
    # The token still guards it; /healthz stays open.
    assert fetch(secured.base + "/login").status == 401
    assert fetch(secured.base + "/db").status == 401
    health = fetch(secured.base + "/healthz")
    assert health.status == 200
    assert json.loads(health.text)["mongo_ok"] is True


def test_under_auth_a_wrong_password_is_refused_as_an_unknown_user_is(secured: Server) -> None:
    assert secured.base
    wrong = try_login(secured, "root", "not-the-pw")
    unknown = try_login(secured, "nobody", "not-the-pw")
    for reply in (wrong, unknown):
        assert reply.status == 401
        assert reply.headers.get("Set-Cookie") is None
        # mongod's words for either (measured 8.2.11).
        assert '<div class="error">Authentication failed.</div>' in reply.text
        assert "not-the-pw" not in reply.text
    assert wrong.text == unknown.text.replace("nobody", "root")
    # Neither left a session.
    assert fetch(secured.base + "/db", headers=token_cookie(secured)).status == 303
    # (A login that succeeds clears this address's failed ones, which would
    # otherwise count against the tests that follow.)
    log_in(secured, "root", "root-pw")
    # A user of `admin` is not a user of `shop`.
    assert try_login(secured, "root", "root-pw", db="shop").status == 401
    log_in(secured, "root", "root-pw")


def test_under_auth_a_root_user_sees_everything(secured: Server) -> None:
    assert secured.base
    session = log_in(secured, "root", "root-pw")
    listing = fetch(secured.base + "/db", headers=session)
    assert listing.status == 200
    for name in ("shop", "ledger", "admin"):
        assert f'<a href="/db/{name}">{name}</a>' in listing.text, name
    # The header says who is signed in, and offers the way out.
    assert "root@admin" in listing.text
    assert '<form method="post" action="/logout"' in listing.text
    for path, ids in (("/db/shop/orders", 3), ("/db/ledger/entries", 3)):
        reply = fetch(secured.base + path, headers=session)
        assert reply.status == 200, path
        assert doc_ids(reply.text) == [str(i) for i in range(ids)]
    assert fetch(secured.base + "/", headers=session).status == 200
    server_page = fetch(secured.base + "/server", headers=session)
    assert server_page.status == 200
    assert re.search(r"<td>Access control</td>\s*<td><code>on</code></td>", server_page.text)
    # The session is the browser's: a wire client is refused as before.
    assert_a_wire_client_is_refused(secured)
    # And the session's cookie without the token is refused by the gate.
    only_session = {"Cookie": session["Cookie"].split("; ")[1]}
    assert fetch(secured.base + "/db", headers=only_session).status == 401


@pytest.mark.parametrize("name", ["a,b", "a=b"])
def test_under_auth_a_user_named_with_a_separator_logs_in(secured: Server, name: str) -> None:
    """SCRAM writes `,` as `=2C` and `=` as `=3D` in a user name. mongod
    8.2.11 decodes it, so `a,b` and `a=b` log in; this server looked the
    encoded name up, and such a user could never authenticate from a driver
    or from the console (measured 2026-12-20)."""
    assert secured.base
    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        root.admin.command("createUser", name, pwd="sep-pw", roles=[{"role": "read", "db": "shop"}])
    with pymongo.MongoClient(
        secured.address, username=name, password="sep-pw", serverSelectionTimeoutMS=10_000
    ) as wire:
        users = wire.admin.command("connectionStatus")["authInfo"]["authenticatedUsers"]
        assert users == [{"user": name, "db": "admin"}]
    session = log_in(secured, name, "sep-pw")
    reply = fetch(secured.base + "/db/shop/orders", headers=session)
    assert reply.status == 200
    assert doc_ids(reply.text) == ["0", "1", "2"]


def test_under_auth_a_user_sees_its_database_and_a_403_on_another(secured: Server) -> None:
    assert secured.base
    session = log_in(secured, "reader", "reader-pw")
    # What listDatabases answers this user: its own database.
    listing = fetch(secured.base + "/db", headers=session)
    assert listing.status == 200
    assert '<a href="/db/shop">shop</a>' in listing.text
    assert "ledger" not in listing.text
    assert "reader@admin" in listing.text
    assert fetch(secured.base + "/db/shop", headers=session).status == 200
    orders = fetch(secured.base + "/db/shop/orders", headers=session)
    assert orders.status == 200
    assert doc_ids(orders.text) == ["0", "1", "2"]
    # Another database: the server's refusal, on the page, in the chrome.
    for path in ("/db/ledger", "/db/ledger/entries"):
        reply = fetch(secured.base + path, headers=session)
        assert reply.status == 403, path
        assert "not authorized on ledger to execute command" in html.unescape(reply.text)
        assert '<aside class="sidebar">' in reply.text
        assert "reader@admin" in reply.text
        assert doc_ids(reply.text) == []
    # serverStatus is not this user's to run: the dashboard says so.
    dashboard = fetch(secured.base + "/", headers=session)
    assert dashboard.status == 403
    assert "not authorized on admin to execute command" in html.unescape(dashboard.text)
    # A root session beside it is root; this one is still the reader.
    root = log_in(secured, "root", "root-pw")
    assert fetch(secured.base + "/db/ledger", headers=root).status == 200
    assert fetch(secured.base + "/db/ledger", headers=session).status == 403


def test_under_auth_logging_out_ends_the_session(secured: Server) -> None:
    assert secured.base and secured.token
    session = log_in(secured, "root", "root-pw")
    assert fetch(secured.base + "/db", headers=session).status == 200
    out = fetch(secured.base + "/logout", headers=session, form={"admin_token": secured.token})
    assert out.status == 303
    assert out.headers["Location"] == "/login"
    assert out.headers["Set-Cookie"] == f"{SESSION}=; Max-Age=0; HttpOnly; Path=/; SameSite=Strict"
    # The cookie the browser held opens nothing now.
    after = fetch(secured.base + "/db", headers=session)
    assert after.status == 303
    assert after.headers["Location"] == "/login"
    assert after.text == ""


def test_under_auth_a_post_that_carries_only_cookies_is_refused(secured: Server) -> None:
    """What another site's form, submitted in the operator's browser, sends:
    the fields and the browser's cookies, but not the token in the form."""
    assert secured.base and secured.token
    session = log_in(secured, "root", "root-pw")
    forged_login = fetch(
        secured.base + "/login",
        headers=token_cookie(secured),
        form={"user": "reader", "password": "reader-pw", "db": "admin"},
    )
    forged_logout = fetch(secured.base + "/logout", headers=session, form={})
    by_query = fetch(f"{secured.base}/logout?t={secured.token}", headers=session, form={})
    cross_site = fetch(
        secured.base + "/logout",
        headers={**session, "Origin": "http://evil.example"},
        form={"admin_token": secured.token},
    )
    for reply in (forged_login, forged_logout, by_query, cross_site):
        assert reply.status == 403
        assert "This request was refused" in reply.text
        assert reply.headers.get("Set-Cookie") is None
    # Nothing happened: the session is alive.
    assert fetch(secured.base + "/db", headers=session).status == 200
    # The same with the token as a header (a script) goes through.
    out = fetch(
        secured.base + "/logout",
        headers={**session, "X-Admin-Token": secured.token, "Origin": secured.base},
        form={},
    )
    assert out.status == 303
    assert fetch(secured.base + "/db", headers=session).status == 303


def test_under_auth_repeated_failed_logins_are_made_to_wait(tmp_path: pathlib.Path) -> None:
    with server(tmp_path / "store", "--auth", "--admin-port", "0") as srv:
        _create_users(srv)
        for _ in range(3):
            assert try_login(srv, "root", "guess").status == 401
        # The next is not looked at, right password or not.
        held = try_login(srv, "root", "root-pw")
        assert held.status == 429
        assert held.headers["Retry-After"] == "1"
        assert "Too many failed logins from this address" in held.text
        assert held.headers.get("Set-Cookie") is None
        time.sleep(1.2)
        log_in(srv, "root", "root-pw")


def test_the_config_file_turns_the_console_on(tmp_path: pathlib.Path) -> None:
    config = tmp_path / "secantusd.toml"
    config.write_text('[admin]\nport = 0\nbind = "127.0.0.1"\n', encoding="utf-8")
    with server(tmp_path / "store", "--config", str(config)) as srv:
        assert srv.base
        assert fetch(srv.base + "/healthz").status == 200
        assert page(srv, "/db").status == 200


def test_there_is_no_console_unless_one_is_asked_for(tmp_path: pathlib.Path) -> None:
    with server(tmp_path / "store") as srv:
        assert srv.base is None
        srv.client["t"]["c"].insert_one({"_id": 1})
    # Nothing it printed, from start to its clean stop, names a console.
    for reader in srv.proc.secantus_readers:  # type: ignore[attr-defined]
        reader.join(timeout=30)
    printed = "".join(srv.said) + "\n".join(srv.proc.secantus_tail)  # type: ignore[attr-defined]
    assert "listening on" in printed
    assert "admin console" not in printed


def test_a_console_port_that_is_taken_is_a_failure_to_start(tmp_path: pathlib.Path) -> None:
    assert _BIN is not None
    with socket.socket() as held:
        held.bind(("127.0.0.1", 0))
        held.listen(1)
        taken = held.getsockname()[1]
        done = subprocess.run(
            [
                str(_BIN),
                "--port",
                "0",
                "--storage-path",
                str(tmp_path / "store"),
                "--admin-port",
                str(taken),
            ],
            capture_output=True,
            text=True,
            timeout=120,
            **SPAWN_KWARGS,  # type: ignore[call-overload]
        )
    assert done.returncode != 0
    assert f"failed to start the admin console on 127.0.0.1:{taken}" in done.stderr, done.stderr
    # It said so and stopped: it did not serve without the console it was asked for.
    assert "admin console on http" not in done.stdout
    assert "listening on" not in done.stdout
