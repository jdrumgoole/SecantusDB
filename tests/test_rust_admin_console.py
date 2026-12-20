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

The pages that write (slice 2: create, `collMod` and rename a collection;
insert, edit and delete a document) are each driven as the page drives them
and their result read back with pymongo: what the server refuses is on the
page in the server's words and never reported as done, every write route
refuses a request that carries only cookies, an edit never creates a document
or overwrites one changed since the editor opened, and a document of every
BSON type saved untouched is stored byte for byte as it was.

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
    """One request. `form`: a POST of these fields, as a browser's form.

    A form goes out with the two headers Chrome puts on one submitted from a
    console page: every page is served `Referrer-Policy: no-referrer`, so the
    origin is hidden (`Origin: null`) and `Sec-Fetch-Site` says where it came
    from. Without them these tests passed while every form was refused in a
    real browser (Chromium, 2026-12-20). `headers` override either."""
    data = None
    headers = dict(headers or {})
    if form is not None:
        data, method = urllib.parse.urlencode(form).encode("ascii"), "POST"
        headers = {"Origin": "null", "Sec-Fetch-Site": "same-origin", **headers}
    request = urllib.request.Request(url, data=data, headers=headers, method=method)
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
    links = re.findall(r'hx-get="(/db/shop/orders/docs/[^"/]+)"', listing)
    assert len(links) == 25
    reply = page(console, links[6])
    assert reply.status == 200
    shown = html.unescape(reply.text)
    assert '"_id": 7' in shown
    assert '"item": "widget-07"' in shown
    # The view itself changes nothing.
    assert "<form" not in reply.text.split('<main class="content">')[1]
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


# --- the pages that write ---------------------------------------------------
#
# Each write is made as the console's own page makes it (a plain form with the
# hidden token field, or htmx with the token as a header) and its result is
# read back with pymongo. `works` is these tests' database: the pages above
# count what is in `shop`.


def post_form(srv: Server, path: str, fields: dict[str, str], cookies: str = "") -> Reply:
    """A plain form of the console's, submitted by a browser that holds the
    token cookie (and `cookies`, a session's)."""
    assert srv.base and srv.token
    cookie = f"{COOKIE}={srv.token}" + (f"; {cookies}" if cookies else "")
    return fetch(
        srv.base + path, headers={"Cookie": cookie}, form={"admin_token": srv.token, **fields}
    )


def htmx(
    srv: Server,
    path: str,
    *,
    method: str = "GET",
    form: dict[str, str] | None = None,
    session: dict[str, str] | None = None,
) -> Reply:
    """A request as htmx makes it from a page of the console: the token in
    the header the page's `hx-headers` gives it."""
    assert srv.base and srv.token
    headers = {**(session or {}), "X-Admin-Token": srv.token, "HX-Request": "true"}
    return fetch(srv.base + path, headers=headers, method=method, form=form)


def doc_links(text: str) -> dict[str, str]:
    """`_id` as the page shows it -> the address of that document."""
    rows = re.findall(
        r'<td class="doc-id">([^<]*)</td>.*?hx-get="([^"]+)/edit"', text, flags=re.DOTALL
    )
    return {html.unescape(shown): link for shown, link in rows}


def editor(text: str) -> tuple[str, str]:
    """What the edit modal holds: the document's text, and the fingerprint
    of the document it was opened on."""
    body = re.search(r'<textarea name="body"[^>]*>(.*?)</textarea>', text, flags=re.DOTALL)
    loaded = re.search(r'<input type="hidden" name="loaded" value="([^"]*)"', text)
    assert body and loaded, text
    return html.unescape(body.group(1)), html.unescape(loaded.group(1))


def server_says(refused_command: Any) -> str:
    """The server's message for a command it refuses, asked over the wire."""
    with pytest.raises(pymongo.errors.PyMongoError) as refused:
        refused_command()
    details = getattr(refused.value, "details", None) or {}
    if "writeErrors" in details:
        return str(details["writeErrors"][0]["errmsg"])
    return str(details["errmsg"])


def notice_of(srv: Server, reply: Reply) -> str:
    """A write's redirect, followed: the notice the page it leads to shows."""
    assert reply.status == 303, html.unescape(reply.text)
    after = page(srv, reply.headers["Location"])
    assert after.status == 200
    found = re.search(r'<div class="notice">([^<]*)</div>', after.text)
    assert found, after.text
    return html.unescape(found.group(1))


def error_of(reply: Reply) -> list[str]:
    return [
        html.unescape(found)
        for found in re.findall(r'<div class="error">(.*?)</div>', reply.text, flags=re.DOTALL)
    ]


def test_the_write_controls_are_on_the_pages(console: Server) -> None:
    assert console.token
    listing = page(console, "/db/shop")
    assert f'<body hx-headers=\'{{"X-Admin-Token": "{console.token}"}}\'>' in listing.text
    assert 'action="/db/shop/collections"' in listing.text
    assert 'action="/db/shop/orders/collmod"' in listing.text
    assert 'action="/db/shop/orders/rename"' in listing.text
    forms = listing.text.count("<form")
    hidden = f'<input type="hidden" name="admin_token" value="{console.token}" />'
    assert forms == listing.text.count(hidden) == 1 + 2 * 3
    orders = page(console, "/db/shop/orders")
    assert len(doc_links(orders.text)) == 25
    assert orders.text.count("/delete-confirm") == 25
    insert = page(console, "/insert")
    assert insert.status == 200
    assert '<a href="/insert" class="nav-current">Insert</a>' in insert.text
    assert hidden in insert.text
    assert '<option value="shop"></option>' in insert.text


def test_a_collection_is_created_with_options(console: Server) -> None:
    works = console.client["works"]
    created = post_form(
        console,
        "/db/works/collections",
        {"name": "events", "options": '{"capped": true, "size": 4096, "max": 10}'},
    )
    assert notice_of(console, created) == "Created works.events"
    options = works["events"].options()
    assert options["capped"] is True and options["size"] == 4096 and options["max"] == 10

    plain = post_form(console, "/db/works/collections", {"name": "plain", "options": ""})
    assert notice_of(console, plain) == "Created works.plain"
    assert works["plain"].options() == {}

    # A name goes to the server as it was typed: not trimmed.
    padded = post_form(console, "/db/works/collections", {"name": " padded name "})
    assert notice_of(console, padded) == "Created works. padded name "
    assert " padded name " in works.list_collection_names()
    # And the page links it, as one path segment.
    listing = page(console, "/db/works")
    assert '<a href="/db/works/%20padded%20name%20"> padded name </a>' in listing.text
    assert page(console, "/db/works/%20padded%20name%20").status == 200


def test_a_create_the_server_refuses_is_said_in_its_words(console: Server) -> None:
    works = console.client["works"]
    works.create_collection("taken")
    before = sorted(works.list_collection_names())

    # As on mongod, a create that asks for what is already there is no error;
    # one that asks for the name with other options is.
    same = post_form(console, "/db/works/collections", {"name": "taken"})
    assert same.status == 303, error_of(same)
    exists = post_form(
        console,
        "/db/works/collections",
        {"name": "taken", "options": '{"capped": true, "size": 4096}'},
    )
    assert exists.status == 400
    assert '<aside class="sidebar">' in exists.text
    assert error_of(exists) == [
        server_says(lambda: works.command("create", "taken", capped=True, size=4096))
    ]
    assert works["taken"].options() == {}
    assert 'class="notice"' not in exists.text
    # The list is still on the page.
    assert '<a href="/db/works/taken">taken</a>' in exists.text

    # The server judges a name; the console only passes it on.
    for name in ("", "a$b", "system.oops"):
        try:
            console.client["works_probe"].command("create", name)
        except pymongo.errors.OperationFailure as refused:
            expected: str | None = refused.details["errmsg"].replace("works_probe", "works")
        else:
            expected = None
        reply = post_form(console, "/db/works/collections", {"name": name})
        if expected is None:
            assert reply.status == 303, (name, html.unescape(reply.text))
            works.drop_collection(name)
        else:
            assert reply.status == 400, name
            assert error_of(reply) == [expected], name
    console.client.drop_database("works_probe")

    bad_option = post_form(
        console, "/db/works/collections", {"name": "odd", "options": '{"noSuchOption": 1}'}
    )
    assert bad_option.status == 400
    assert error_of(bad_option) == [
        server_says(lambda: works.command("create", "odd2", noSuchOption=1))
    ]
    for options, says in (
        ("{nope", "Options is not valid Extended JSON: "),
        ("[1]", "Options must be a JSON object."),
    ):
        reply = post_form(console, "/db/works/collections", {"name": "odd", "options": options})
        assert reply.status == 400
        assert error_of(reply)[0].startswith(says)
    assert sorted(works.list_collection_names()) == before


def test_a_collection_is_modified(console: Server) -> None:
    works = console.client["works"]
    created = post_form(
        console,
        "/db/works/collections",
        {"name": "checked", "options": '{"validator": {"qty": {"$gte": 0}}}'},
    )
    assert notice_of(console, created) == "Created works.checked"
    assert works["checked"].options()["validator"] == {"qty": {"$gte": 0}}
    works["checked"].insert_one({"_id": 1, "qty": 5})

    modified = post_form(
        console,
        "/db/works/checked/collmod",
        {"changes": '{"validator": {"qty": {"$gte": 10}}, "validationAction": "error"}'},
    )
    assert notice_of(console, modified) == "Modified works.checked"
    options = works["checked"].options()
    assert options["validator"] == {"qty": {"$gte": 10}}
    assert options["validationAction"] == "error"
    with pytest.raises(pymongo.errors.WriteError) as refused:
        works["checked"].insert_one({"_id": 2, "qty": 5})
    assert refused.value.code == 121

    for changes, says in (
        ("", "Changes document is required — collMod with no changes is a no-op."),
        ("{}", "Changes document is required — collMod with no changes is a no-op."),
        ("{nope", "Changes is not valid Extended JSON: "),
    ):
        reply = post_form(console, "/db/works/checked/collmod", {"changes": changes})
        assert reply.status == 400, changes
        assert error_of(reply)[0].startswith(says), changes
    # The server's own refusals: an option it does not have, a collection
    # that is not there.
    unknown = post_form(console, "/db/works/checked/collmod", {"changes": '{"noSuchOption": 1}'})
    assert unknown.status == 400
    assert error_of(unknown) == [
        server_says(lambda: works.command("collMod", "checked", noSuchOption=1))
    ]
    missing = post_form(
        console, "/db/works/nowhere/collmod", {"changes": '{"validationLevel": "off"}'}
    )
    assert missing.status == 400
    assert error_of(missing) == [
        server_says(lambda: works.command("collMod", "nowhere", validationLevel="off"))
    ]
    assert works["checked"].options()["validator"] == {"qty": {"$gte": 10}}


def test_a_collection_is_renamed(console: Server) -> None:
    client = console.client
    works = client["works"]
    works["old"].insert_many([{"_id": i} for i in range(3)])
    works["occupied"].insert_one({"_id": "theirs"})

    renamed = post_form(console, "/db/works/old/rename", {"target": "new"})
    assert notice_of(console, renamed) == "Renamed works.old to works.new"
    names = works.list_collection_names()
    assert "new" in names and "old" not in names
    assert works["new"].count_documents({}) == 3

    # Onto a collection that exists: the server refuses, and says so.
    onto = post_form(console, "/db/works/new/rename", {"target": "occupied"})
    assert onto.status == 400
    assert error_of(onto) == [
        server_says(
            lambda: client.admin.command("renameCollection", "works.new", to="works.occupied")
        )
    ]
    assert works["occupied"].find_one() == {"_id": "theirs"}
    assert works["new"].count_documents({}) == 3

    # Unless told to drop it.
    dropped = post_form(console, "/db/works/new/rename", {"target": "occupied", "drop_target": "1"})
    assert notice_of(console, dropped) == "Renamed works.new to works.occupied"
    assert works["occupied"].count_documents({}) == 3
    assert "new" not in works.list_collection_names()

    # A target with a dot is a whole namespace: another database.
    moved = post_form(console, "/db/works/occupied/rename", {"target": "works_archive.kept"})
    assert moved.status == 303, error_of(moved)
    assert moved.headers["Location"].startswith("/db/works?notice=")
    assert client["works_archive"]["kept"].count_documents({}) == 3
    assert "occupied" not in works.list_collection_names()

    missing = post_form(console, "/db/works/ghost/rename", {"target": "x"})
    assert missing.status == 400
    assert error_of(missing) == [
        server_says(lambda: client.admin.command("renameCollection", "works.ghost", to="works.x"))
    ]
    client.drop_database("works_archive")


def test_the_insert_page_inserts_one_document(console: Server) -> None:
    import datetime

    import bson
    from bson import Decimal128, Int64, ObjectId

    coll = console.client["works"]["inserted"]
    one = post_form(
        console,
        "/insert",
        {
            "db": "works",
            "coll": "inserted",
            "docs": """{
              "_id": {"$oid": "5f1d7f3e9c1e4b0001a1b2c3"},
              "qty": 2,
              "big": 5000000000,
              "long": {"$numberLong": "7"},
              "ratio": 0.5,
              "whole": 2.0,
              "price": {"$numberDecimal": "9.990"},
              "when": {"$date": "2024-01-02T03:04:05.678Z"},
              "tags": ["a", {"n": null}]
            }""",
        },
    )
    assert one.status == 200, error_of(one)
    assert "— 1 doc into <code>works.inserted</code>" in one.text
    assert '"insertedCount": 1' in html.unescape(one.text)
    assert "5f1d7f3e9c1e4b0001a1b2c3" in one.text
    stored = coll.find_one()
    assert stored == {
        "_id": ObjectId("5f1d7f3e9c1e4b0001a1b2c3"),
        "qty": 2,
        "big": 5000000000,
        "long": 7,
        "ratio": 0.5,
        "whole": 2.0,
        "price": Decimal128("9.990"),
        "when": datetime.datetime(2024, 1, 2, 3, 4, 5, 678000),
        "tags": ["a", {"n": None}],
    }
    # And the types, which `==` does not tell apart: byte for byte what a
    # driver sends for the same values.
    assert _raw(coll, stored["_id"]) == bson.encode(
        {
            "_id": ObjectId("5f1d7f3e9c1e4b0001a1b2c3"),
            "qty": 2,
            "big": Int64(5000000000),
            "long": Int64(7),
            "ratio": 0.5,
            "whole": 2.0,
            "price": Decimal128("9.990"),
            "when": datetime.datetime(2024, 1, 2, 3, 4, 5, 678000),
            "tags": ["a", {"n": None}],
        }
    )


def test_the_insert_page_inserts_many_documents(console: Server) -> None:
    from bson import ObjectId

    coll = console.client["works"]["many"]
    array = post_form(
        console,
        "/insert",
        {"db": "works", "coll": "many", "docs": '[{"_id": 1, "a": 1}, {"_id": 2}, {"_id": 3}]'},
    )
    assert array.status == 200, error_of(array)
    assert "— 3 docs into <code>works.many</code>" in array.text
    lines = post_form(
        console,
        "/insert",
        {"db": "works", "coll": "many", "docs": '{"_id": 4}\n\n{"_id": 5}\r\n{"_id": 6}\n'},
    )
    assert lines.status == 200, error_of(lines)
    assert [d["_id"] for d in coll.find(sort=[("_id", 1)])] == [1, 2, 3, 4, 5, 6]

    # Without an _id each gets an ObjectId, which the page shows.
    anonymous = post_form(
        console, "/insert", {"db": "works", "coll": "anonymous", "docs": '[{"n": 1}, {"n": 2}]'}
    )
    assert anonymous.status == 200, error_of(anonymous)
    made = list(console.client["works"]["anonymous"].find(sort=[("n", 1)]))
    assert [d["n"] for d in made] == [1, 2]
    for doc in made:
        assert isinstance(doc["_id"], ObjectId)
        assert list(doc)[0] == "_id"
        assert str(doc["_id"]) in anonymous.text

    suggestions = page(console, "/insert/_collections?db=works")
    assert suggestions.status == 200
    names = json.loads(suggestions.text)["collections"]
    assert names == sorted(console.client["works"].list_collection_names())
    assert {"many", "anonymous"} <= set(names)
    assert json.loads(page(console, "/insert/_collections?db=").text) == {"collections": []}


def test_an_insert_the_server_refuses_is_an_error_on_the_page(console: Server) -> None:
    works = console.client["works"]
    coll = works["unique"]
    coll.insert_one({"_id": 1})

    # A write error comes back in a reply that says ok: 1.
    duplicate = post_form(
        console, "/insert", {"db": "works", "coll": "unique", "docs": '{"_id": 1, "again": true}'}
    )
    assert duplicate.status == 400
    assert error_of(duplicate) == [server_says(lambda: coll.insert_one({"_id": 1}))]
    assert "E11000" in error_of(duplicate)[0]
    assert "Inserted" not in duplicate.text
    assert coll.find_one() == {"_id": 1}
    # What was typed is still in the form.
    assert '{"_id": 1, "again": true}' in html.unescape(duplicate.text)

    # Part-way through several, in order: said, with how far it got.
    partly = post_form(
        console,
        "/insert",
        {"db": "works", "coll": "unique", "docs": '[{"_id": 2}, {"_id": 1}, {"_id": 3}]'},
    )
    assert partly.status == 400
    errors = error_of(partly)
    assert "E11000" in errors[0]
    assert errors[1] == "1 of the 3 documents were inserted before this error; the rest were not."
    assert "Inserted" not in partly.text
    assert [d["_id"] for d in coll.find(sort=[("_id", 1)])] == [1, 2]

    # A validator's refusal.
    works.create_collection("positive", validator={"qty": {"$gte": 0}})
    invalid = post_form(
        console, "/insert", {"db": "works", "coll": "positive", "docs": '{"_id": 1, "qty": -1}'}
    )
    assert invalid.status == 400
    assert error_of(invalid) == [
        server_says(lambda: works["positive"].insert_one({"_id": 1, "qty": -1}))
    ]
    assert works["positive"].count_documents({}) == 0

    # What the page itself will not send.
    for fields, says in (
        ({"db": "", "coll": "c", "docs": "{}"}, "Database is required."),
        ({"db": "works", "coll": "", "docs": "{}"}, "Collection is required."),
        ({"db": "works", "coll": "c", "docs": ""}, "Document(s) field is required."),
        ({"db": "works", "coll": "c", "docs": "[]"}, "Document array is empty."),
        ({"db": "works", "coll": "c", "docs": "[1]"}, "Element 0 is not a JSON object."),
        ({"db": "works", "coll": "c", "docs": '{"a": 1}\n{oops'}, "Line 2 is not valid"),
    ):
        reply = post_form(console, "/insert", fields)
        assert reply.status == 400, fields
        assert any(e.startswith(says) for e in error_of(reply)), (fields, error_of(reply))
    assert "c" not in works.list_collection_names()


def _every_type(doc_id: Any) -> dict[str, Any]:
    """One value of each BSON type a document can hold, and of each width
    and form of the ones a careless editor would change."""
    import datetime
    import uuid

    from bson import Binary, Code, Decimal128, Int64, MaxKey, MinKey, ObjectId, Regex, Timestamp

    return {
        "_id": doc_id,
        "int32": 5,
        "int32_negative": -2147483648,
        "int64_small": Int64(5),
        "int64_big": Int64(9007199254740993),
        "int64_min": Int64(-9223372036854775808),
        "double_whole": 5.0,
        "double_fraction": 0.1,
        "double_tiny": 5e-324,
        "double_huge": 1.7976931348623157e308,
        "double_negative_zero": -0.0,
        "double_nan": float("nan"),
        "double_infinity": float("inf"),
        "double_negative_infinity": float("-inf"),
        "decimal": Decimal128("12.3400"),
        "decimal_exponent": Decimal128("1.0E+400"),
        "decimal_nan": Decimal128("NaN"),
        "decimal_negative_zero": Decimal128("-0.00"),
        "date": datetime.datetime(2024, 1, 2, 3, 4, 5, 678000),
        "date_before_1970": datetime.datetime(1969, 12, 31, 23, 59, 59, 999000),
        "date_far": datetime.datetime(9999, 12, 31, 23, 59, 59, 999000),
        "object_id": ObjectId("5f1d7f3e9c1e4b0001a1b2c3"),
        "binary": Binary(bytes([0, 1, 2, 254, 255])),
        "binary_empty": Binary(b""),
        "binary_user": Binary(b"\x07", 0x80),
        "binary_old": Binary(b"abc", 2),
        "uuid": Binary.from_uuid(uuid.UUID("00112233-4455-6677-8899-aabbccddeeff")),
        "string": "a \"quoted\" <b>&amp;</b> 'single' \u00e9 \U0001f600 \n tab\t",
        "string_empty": "",
        "string_like_a_number": "5",
        "bool": True,
        "null": None,
        "array": [1, Int64(2), 3.0, "four", [5], {"six": Int64(6)}, None],
        "array_empty": [],
        "sub": {"z": 1, "a": {"deep": Int64(2), "deeper": {"x": 1.0}}},
        "sub_empty": {},
        "regex": Regex("^a.*$", "im"),
        "timestamp": Timestamp(1700000000, 7),
        "min": MinKey(),
        "max": MaxKey(),
        "code": Code("function() { return 1; }"),
        "key.with.dots": 1,
        "key with space": 2,
        "": "an empty key",
    }


def _ids_to_edit() -> list[Any]:
    import uuid

    from bson import Binary, Decimal128, Int64, ObjectId

    return [
        ObjectId("65a1b2c3d4e5f60718293a4b"),
        7,
        Int64(8),
        Int64(5000000000),
        "a string / with ? marks & <b>",
        Decimal128("1.50"),
        Binary.from_uuid(uuid.UUID("12345678-1234-5678-1234-567812345678")),
        Binary(b"\x00\xff"),
    ]


def _raw(coll: Any, doc_id: Any) -> bytes:
    from bson.codec_options import CodecOptions
    from bson.raw_bson import RawBSONDocument

    raw = coll.with_options(codec_options=CodecOptions(document_class=RawBSONDocument))
    found = [doc.raw for doc in raw.find({"_id": doc_id})]
    assert len(found) == 1, doc_id
    return bytes(found[0])


def _address_of(srv: Server, db: str, coll_name: str, position: int) -> str:
    """The address of the document at `position` of the collection's page,
    which lists in `_id` order."""
    listing = page(srv, f"/db/{db}/{coll_name}?page_size=200")
    assert listing.status == 200, listing.text
    links = re.findall(r'hx-get="([^"]+)/edit"', listing.text)
    return html.unescape(links[position])


def test_a_document_saved_untouched_is_stored_byte_for_byte_as_it_was(console: Server) -> None:
    """Every type through the editor and back: the stored bytes do not change."""
    coll = console.client["works"]["typed"]
    ids = _ids_to_edit()
    coll.insert_many([_every_type(doc_id) for doc_id in ids])
    # In `_id` order, as the page lists them.
    before = _raw_in_order(coll)
    assert len(before) == len(ids)

    for position in range(len(ids)):
        address = _address_of(console, "works", "typed", position)
        modal = htmx(console, address + "/edit")
        assert modal.status == 200, (position, html.unescape(modal.text))
        assert "cannot be edited here" not in modal.text, position
        text, loaded = editor(modal.text)
        # Canonical: each number names its type.
        assert '"$numberInt": "5"' in text and '"$numberLong": "5"' in text
        assert '"$numberDouble": "5.0"' in text and '"$numberDecimal": "12.3400"' in text
        saved = htmx(console, address, form={"body": text, "loaded": loaded})
        assert saved.status == 200, (position, error_of(saved))
        assert saved.headers["HX-Trigger"] == "doc-saved"
        assert saved.text.startswith("<tr id=")
        # Neither this document nor any other changed, and none was added.
        assert _raw_in_order(coll) == before, f"document {position} changed"


def _raw_in_order(coll: Any) -> list[bytes]:
    """Every document of `coll`, in `_id` order, as the bytes the server
    holds for it."""
    from bson.codec_options import CodecOptions
    from bson.raw_bson import RawBSONDocument

    raw = coll.with_options(codec_options=CodecOptions(document_class=RawBSONDocument))
    return [bytes(doc.raw) for doc in raw.find(sort=[("_id", 1)])]


def test_an_edit_changes_one_value_and_keeps_every_other_type(console: Server) -> None:
    import bson
    from bson import Int64

    coll = console.client["works"]["edited"]
    coll.insert_one(_every_type(1))
    coll.insert_one({"_id": 2, "untouched": Int64(1)})
    other = _raw(coll, 2)
    address = _address_of(console, "works", "edited", 0)
    text, loaded = editor(htmx(console, address + "/edit").text)

    was = '"int64_small": {\n    "$numberLong": "5"\n  }'
    assert was in text
    # The relaxed form, as a person types it: a bare 6 is an int32.
    edited = text.replace(was, '"int64_small": 6')
    saved = htmx(console, address, form={"body": edited, "loaded": loaded})
    assert saved.status == 200, error_of(saved)

    expected = _every_type(1)
    expected["int64_small"] = 6
    assert _raw(coll, 1) == bson.encode(expected)
    assert _raw(coll, 2) == other
    assert coll.count_documents({"_id": 1, "int64_small": {"$type": "int"}}) == 1
    assert coll.count_documents({"_id": 1, "int64_big": {"$type": "long"}}) == 1

    # The editor that was open before that save holds an old document: it
    # may not save over the new one.
    stale = htmx(console, address, form={"body": text, "loaded": loaded})
    assert stale.status == 409
    assert "was changed by someone else" in error_of(stale)[0]
    assert stale.headers["HX-Retarget"] == "#modal"
    assert _raw(coll, 1) == bson.encode(expected)


def test_an_edit_does_not_create_change_the_id_or_overwrite_a_change(console: Server) -> None:
    import bson

    coll = console.client["works"]["guarded"]
    coll.insert_many([{"_id": i, "v": "original"} for i in range(1, 6)])
    addresses = [_address_of(console, "works", "guarded", i) for i in range(5)]

    def open_editor(position: int) -> tuple[str, str, str]:
        address = addresses[position]
        modal = htmx(console, address + "/edit")
        assert modal.status == 200
        return (address, *editor(modal.text))

    # Another _id: refused before anything is sent.
    address, text, loaded = open_editor(0)
    for body in (
        text.replace('"$numberInt": "1"', '"$numberInt": "2"', 1),
        text.replace('"$numberInt": "1"', '"$numberInt": "77"', 1),
        # The same number as another type is another _id.
        text.replace('"$numberInt": "1"', '"$numberLong": "1"', 1),
    ):
        refused = htmx(console, address, form={"body": body, "loaded": loaded})
        assert refused.status == 400
        assert error_of(refused) == ["_id is immutable."]
        assert refused.headers["HX-Retarget"] == "#modal"
        assert refused.headers.get("HX-Trigger") is None
        # What was typed is still in the editor.
        assert editor(refused.text) == (body, loaded)
    for body, says in (
        ("{nope", "Document is not valid Extended JSON: "),
        ("[1]", "Document must be a JSON object."),
        ('{"$set": {"v": "x"}}', "A top-level field name cannot start with $"),
    ):
        refused = htmx(console, address, form={"body": body, "loaded": loaded})
        assert refused.status == 400, body
        assert error_of(refused)[0].startswith(says), body
    assert coll.count_documents({"v": "original"}) == 5
    assert coll.count_documents({}) == 5

    # Left out, the _id is the document's own.
    saved = htmx(console, address, form={"body": '{"v": "without an id"}', "loaded": loaded})
    assert saved.status == 200, error_of(saved)
    assert _raw(coll, 1) == bson.encode({"_id": 1, "v": "without an id"})

    # Deleted while the editor was open: reported, and not created again.
    address, text, loaded = open_editor(1)
    coll.delete_one({"_id": 2})
    gone = htmx(console, address, form={"body": text, "loaded": loaded})
    assert gone.status == 409
    assert error_of(gone) == ["Document no longer exists."]
    assert coll.find_one({"_id": 2}) is None
    assert coll.count_documents({}) == 4

    # Changed by another client while the editor was open: reported, and
    # theirs is kept.
    address, text, loaded = open_editor(2)
    coll.update_one({"_id": 3}, {"$set": {"v": "theirs"}})
    mine = text.replace("original", "mine")
    changed = htmx(console, address, form={"body": mine, "loaded": loaded})
    assert changed.status == 409
    assert "was changed by someone else" in error_of(changed)[0]
    assert coll.find_one({"_id": 3}) == {"_id": 3, "v": "theirs"}
    assert editor(changed.text)[0] == mine, "what was typed was lost with the refusal"

    # Changed only in a type (5 the int32 became 5 the int64): still a change.
    from bson import Int64

    coll.replace_one({"_id": 4}, {"_id": 4, "n": 5})
    address, text, loaded = open_editor(3)
    coll.replace_one({"_id": 4}, {"_id": 4, "n": Int64(5)})
    retyped = htmx(console, address, form={"body": text, "loaded": loaded})
    assert retyped.status == 409
    assert coll.count_documents({"_id": 4, "n": {"$type": "long"}}) == 1

    # A unique index's refusal, and a validator's, in the server's words.
    coll.create_index("email", unique=True, sparse=True)
    coll.insert_one({"_id": 10, "email": "a@example.com"})
    address, text, loaded = open_editor(3)
    collides = htmx(console, address, form={"body": '{"email": "a@example.com"}', "loaded": loaded})
    assert collides.status == 400
    assert "E11000" in error_of(collides)[0] and "email" in error_of(collides)[0]
    assert collides.headers.get("HX-Trigger") is None
    assert coll.find_one({"_id": 4}) == {"_id": 4, "n": 5}

    console.client["works"].command("collMod", "guarded", validator={"v": {"$type": "string"}})
    address, text, loaded = open_editor(4)
    invalid = htmx(console, address, form={"body": '{"v": 5}', "loaded": loaded})
    assert invalid.status == 400
    assert error_of(invalid) == [
        server_says(lambda: coll.replace_one({"_id": 5}, {"_id": 5, "v": 5}))
    ]
    assert coll.find_one({"_id": 5}) == {"_id": 5, "v": "original"}


def test_a_document_is_deleted_after_its_confirmation(console: Server) -> None:
    coll = console.client["works"]["doomed"]
    coll.insert_many([{"_id": i, "v": f"doc-{i}"} for i in range(1, 4)])
    address = _address_of(console, "works", "doomed", 1)

    confirm = htmx(console, address + "/delete-confirm")
    assert confirm.status == 200
    assert "Delete document" in confirm.text and "This cannot be undone." in confirm.text
    assert 'data-confirm="2"' in confirm.text
    assert "doc-2" in confirm.text
    assert f'hx-delete="{address}"' in confirm.text
    # Asking is not deleting.
    assert coll.count_documents({}) == 3

    deleted = htmx(console, address, method="DELETE")
    assert deleted.status == 200
    assert deleted.text == ""
    assert deleted.headers["HX-Trigger"] == "doc-deleted"
    assert [d["_id"] for d in coll.find(sort=[("_id", 1)])] == [1, 3]

    # The page no longer lists it; the modal for it says it is not there.
    assert doc_ids(page(console, "/db/works/doomed").text) == ["1", "3"]
    missing = htmx(console, address + "/delete-confirm")
    assert missing.status == 404
    assert error_of(missing) == ["Document not found."]
    assert missing.headers["HX-Retarget"] == "#modal"


def _write_requests(address: str) -> list[tuple[str, str, dict[str, str] | None]]:
    """Every route that changes something: (method, path, form)."""
    return [
        ("POST", "/insert", {"db": "works", "coll": "refusals", "docs": '{"_id": 50}'}),
        ("POST", "/db/works/collections", {"name": "forged"}),
        ("POST", "/db/works/refusals/collmod", {"changes": '{"validationLevel": "off"}'}),
        ("POST", "/db/works/refusals/rename", {"target": "forged"}),
        ("POST", address, {"body": '{"v": "forged"}'}),
        ("DELETE", address, None),
    ]


def test_each_write_route_refuses_a_request_that_carries_only_cookies(console: Server) -> None:
    """What another site can make the operator's browser send: the address,
    the fields and the cookies. Not the token in a header or a form field."""
    assert console.base and console.token
    works = console.client["works"]
    works["refusals"].insert_many([{"_id": i, "v": "original"} for i in range(3)])
    address = _address_of(console, "works", "refusals", 0)
    names = sorted(works.list_collection_names())
    before = list(works["refusals"].find(sort=[("_id", 1)]))
    cookie = {"Cookie": f"{COOKIE}={console.token}"}

    for method, path, form in _write_requests(address):
        url = console.base + path
        for what, reply in (
            ("cookies only", fetch(url, headers=cookie, method=method, form=form)),
            (
                "the token in the address",
                fetch(f"{url}?t={console.token}", headers=cookie, method=method, form=form),
            ),
            (
                "another origin",
                fetch(
                    url,
                    headers={
                        **cookie,
                        "X-Admin-Token": console.token,
                        "Origin": "http://evil.example",
                    },
                    method=method,
                    form=form,
                ),
            ),
            (
                "another site",
                fetch(
                    url,
                    headers={
                        **cookie,
                        "X-Admin-Token": console.token,
                        "Sec-Fetch-Site": "cross-site",
                    },
                    method=method,
                    form=form,
                ),
            ),
        ):
            assert reply.status == 403, (method, path, what)
            assert "This request was refused" in reply.text, (method, path, what)
        # And with no token at all, 401.
        assert fetch(url, method=method, form=form).status == 401, (method, path)

    assert sorted(works.list_collection_names()) == names
    assert list(works["refusals"].find(sort=[("_id", 1)])) == before
    assert works["refusals"].options() == {}


def test_an_address_asked_with_the_wrong_method_is_405(console: Server) -> None:
    assert console.base and console.token
    headers = {"X-Admin-Token": console.token}
    for method, path, allow in (
        ("PUT", "/insert", "GET, HEAD, POST"),
        ("DELETE", "/db/works/collections", "GET, HEAD, POST"),
        ("GET", "/db/shop/orders/rename", "POST"),
        ("GET", "/db/shop/orders/collmod", "POST"),
        ("DELETE", "/db/shop/orders/rename", "POST"),
        ("POST", "/db/shop/orders", "GET, HEAD"),
        ("DELETE", "/db/shop", "GET, HEAD"),
        ("POST", "/no-such-page", "GET, HEAD"),
    ):
        reply = fetch(console.base + path, headers=headers, method=method)
        assert reply.status == 405, (method, path)
        assert reply.headers["Allow"] == allow, (method, path)
    assert console.client["shop"]["orders"].count_documents({}) == 25
    assert "orders" in console.client["shop"].list_collection_names()


@contextlib.contextmanager
def as_root(srv: Server) -> Iterator[Any]:
    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{srv.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        yield root


def _session_cookie(session: dict[str, str]) -> str:
    """The session's own cookie, out of the headers `log_in` returns."""
    return session["Cookie"].split("; ", 1)[1]


def test_under_auth_a_write_needs_a_session(secured: Server) -> None:
    assert secured.base and secured.token
    with as_root(secured) as root:
        root["shop"]["guarded"].insert_many([{"_id": i, "v": "original"} for i in range(3)])
        session = log_in(secured, "root", "root-pw")
        listing = fetch(secured.base + "/db/shop/guarded", headers=session)
        address = html.unescape(re.findall(r'hx-get="([^"]+)/edit"', listing.text)[0])
        out = fetch(secured.base + "/logout", headers=session, form={"admin_token": secured.token})
        assert out.status == 303
        names = sorted(root["shop"].list_collection_names())

        for method, path, form in _write_requests(address):
            path = path.replace("/db/works/refusals", "/db/shop/guarded")
            if form and "db" in form:
                form = {**form, "db": "shop", "coll": "guarded"}
            # The token, in the form or the header, and no session.
            reply = fetch(
                secured.base + path,
                headers={**token_cookie(secured), "X-Admin-Token": secured.token},
                method=method,
                form=form,
            )
            assert reply.status == 303, (method, path)
            assert reply.headers["Location"] == "/login"
            from_htmx = htmx(secured, path, method=method, form=form)
            assert from_htmx.status == 401, (method, path)
            assert from_htmx.headers["HX-Redirect"] == "/login"

        assert sorted(root["shop"].list_collection_names()) == names
        assert root["shop"]["guarded"].count_documents({"v": "original"}) == 3
        assert root["shop"]["guarded"].count_documents({}) == 3


def test_under_auth_a_read_user_is_refused_each_write_with_a_403(secured: Server) -> None:
    assert secured.base and secured.token
    with as_root(secured) as root:
        shop = root["shop"]
        shop["readonly"].insert_many([{"_id": i, "v": "original"} for i in range(3)])
        names = sorted(shop.list_collection_names())
        session = log_in(secured, "reader", "reader-pw")
        cookie = _session_cookie(session)
        listing = fetch(secured.base + "/db/shop/readonly", headers=session)
        assert listing.status == 200
        address = html.unescape(re.findall(r'hx-get="([^"]+)/edit"', listing.text)[0])

        # A session and no token in the form: refused before the server is asked.
        forged = fetch(
            secured.base + "/insert",
            headers=session,
            form={"db": "shop", "coll": "readonly", "docs": '{"_id": 60}'},
        )
        assert forged.status == 403
        assert "This request was refused" in forged.text

        # On a page: the server's refusal, with the chrome and who is asking.
        for path, fields in (
            ("/insert", {"db": "shop", "coll": "readonly", "docs": '{"_id": 50}'}),
            ("/db/shop/collections", {"name": "made"}),
            ("/db/shop/readonly/collmod", {"changes": '{"validationLevel": "off"}'}),
            ("/db/shop/readonly/rename", {"target": "renamed"}),
        ):
            reply = post_form(secured, path, fields, cookie)
            assert reply.status == 403, (path, error_of(reply))
            errors = error_of(reply)
            assert errors and errors[0].startswith("not authorized on "), (path, errors)
            assert "Inserted" not in reply.text and 'class="notice"' not in reply.text
            assert reply.headers.get("Location") is None
            assert '<aside class="sidebar">' in reply.text
            assert "reader@admin" in reply.text

        # In a modal: the reader may open the editor (a read), not save.
        modal = htmx(secured, address + "/edit", session=session)
        assert modal.status == 200
        text, loaded = editor(modal.text)
        saved = htmx(
            secured,
            address,
            form={"body": text.replace("original", "mine"), "loaded": loaded},
            session=session,
        )
        assert saved.status == 403, error_of(saved)
        assert error_of(saved)[0].startswith("not authorized on shop to execute command")
        assert saved.headers["HX-Retarget"] == "#modal"
        assert saved.headers.get("HX-Trigger") is None
        deleted = htmx(secured, address, method="DELETE", session=session)
        assert deleted.status == 403
        assert error_of(deleted)[0].startswith("not authorized on shop to execute command")
        assert deleted.headers.get("HX-Trigger") is None

        assert sorted(shop.list_collection_names()) == names
        assert list(shop["readonly"].find(sort=[("_id", 1)])) == [
            {"_id": i, "v": "original"} for i in range(3)
        ]
        assert shop["readonly"].options() == {}


def test_under_auth_a_root_user_writes(secured: Server) -> None:
    assert secured.base and secured.token
    with as_root(secured) as root:
        session = log_in(secured, "root", "root-pw")
        cookie = _session_cookie(session)
        created = post_form(secured, "/db/shop/collections", {"name": "by_root"}, cookie)
        assert created.status == 303, error_of(created)
        inserted = post_form(
            secured,
            "/insert",
            {"db": "shop", "coll": "by_root", "docs": '[{"_id": 1, "v": "a"}, {"_id": 2}]'},
            cookie,
        )
        assert inserted.status == 200, error_of(inserted)
        assert "root@admin" in inserted.text
        listing = fetch(secured.base + "/db/shop/by_root", headers=session)
        first, second = (
            html.unescape(link) for link in re.findall(r'hx-get="([^"]+)/edit"', listing.text)
        )
        text, loaded = editor(htmx(secured, first + "/edit", session=session).text)
        saved = htmx(
            secured,
            first,
            form={"body": text.replace('"a"', '"b"'), "loaded": loaded},
            session=session,
        )
        assert saved.status == 200, error_of(saved)
        assert htmx(secured, second, method="DELETE", session=session).status == 200
        assert list(root["shop"]["by_root"].find()) == [{"_id": 1, "v": "b"}]
        renamed = post_form(secured, "/db/shop/by_root/rename", {"target": "by_root_2"}, cookie)
        assert renamed.status == 303, error_of(renamed)
        modified = post_form(
            secured,
            "/db/shop/by_root_2/collmod",
            {"changes": '{"validator": {"v": {"$type": "string"}}}'},
            cookie,
        )
        assert modified.status == 303, error_of(modified)
        assert root["shop"]["by_root_2"].options()["validator"] == {"v": {"$type": "string"}}
        root["shop"].drop_collection("by_root_2")
