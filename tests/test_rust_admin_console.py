"""The admin console, `secantus-mdb-admin`, against a real `secantusd-mdb`.

Starts the server on a store of its own and the console as a second program
pointed at it (`secantus-mdb-admin mongodb://host:port`), writes documents
with pymongo, and reads the console's pages over HTTP with the standard
library, as a browser would ask for them: that the console says where it is
once it is listening, that nothing but `/healthz` and `/static/` is served
without its token, that the pages show what the store holds (databases,
collections, documents, page by page), and that the server itself serves no
console and knows no option for one.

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

Skipped unless both binaries are built (`./inv rust-binary-build`,
`./inv rust-admin-build`), or `SECANTUSDB_BIN` and `SECANTUS_ADMIN_BIN` name
them.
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
import threading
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
#: What the console prints: its address, and a 256-bit token in base64.
_ADMIN = re.compile(r"^admin console on (http://127\.0\.0\.1:(\d+))/\?t=([A-Za-z0-9_-]{43})$")
COOKIE = "secantus-admin-token"
SESSION = "secantus-admin-session"


def _binary(variable: str, built: str) -> pathlib.Path | None:
    env = os.environ.get(variable)
    if env:
        path = pathlib.Path(env)
        if not path.exists() and sys.platform == "win32" and not path.suffix:
            path = path.with_suffix(".exe")
        if not path.exists():
            # Naming a binary means "test THIS one": a skip here would let a
            # run that tested nothing pass (see test_rust_binary_smoke.py).
            raise RuntimeError(f"{variable}={env!r} does not exist")
        return path.resolve()
    found = executable(REPO / built)
    return found if found.exists() else None


_BIN = _binary("SECANTUSDB_BIN", "crates/secantusdb/target/debug/secantusd-mdb")
#: The console: a member of the clean workspace, so it builds into its target.
_ADMIN_BIN = _binary("SECANTUS_ADMIN_BIN", "crates/target/debug/secantus-mdb-admin")
pytestmark = pytest.mark.skipif(
    _BIN is None or _ADMIN_BIN is None,
    reason="secantusd-mdb and secantus-mdb-admin are not both built (./inv rust-binary-build, "
    "./inv rust-admin-build, or set SECANTUSDB_BIN and SECANTUS_ADMIN_BIN)",
)


@dataclass
class Server:
    proc: subprocess.Popen[str]
    client: Any
    #: `host:port` of the wire listener, as the banner gives it.
    address: str
    #: Everything the server printed up to and including its banner line.
    said: list[str]
    #: `http://127.0.0.1:<port>`, and the token; `None` with no console.
    base: str | None
    token: str | None
    #: The console's process, and where it keeps the query page's history;
    #: `None` with no console.
    console: subprocess.Popen[str] | None = None
    state: pathlib.Path | None = None


@contextlib.contextmanager
def console_for(
    address: str, state: pathlib.Path, *args: str, keep: list[str] | None = None
) -> Iterator[tuple[subprocess.Popen[str], str, str]]:
    """A `secantus-mdb-admin` pointed at the server at `address`, keeping
    what is its own in `state`: its process, `http://127.0.0.1:<port>` and
    its token. Stopped cleanly on the way out; a stop that is not clean
    fails the test. `keep`: every line it prints is added to this list,
    all of them by the end of the block."""
    assert _ADMIN_BIN is not None
    proc = subprocess.Popen(
        [str(_ADMIN_BIN), f"mongodb://{address}", "--state-dir", str(state), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        **SPAWN_KWARGS,  # type: ignore[call-overload]
    )
    try:
        assert proc.stdout is not None
        line = proc.stdout.readline()
        admin = _ADMIN.match(line.rstrip("\r\n"))
        assert admin, f"the console did not say where it is: {line + proc.stdout.read()!r}"
        reader = None
        if keep is None:
            drain(proc)
        else:
            keep.append(line)
            reader = threading.Thread(target=lambda: keep.extend(proc.stdout), daemon=True)  # type: ignore[arg-type]
            reader.start()
        try:
            yield proc, admin.group(1), admin.group(3)
        finally:
            stop_server(proc, timeout=60)
            if reader is not None:
                reader.join(30)
    finally:
        if proc.poll() is None:
            stop_server(proc, timeout=60)
    assert proc.returncode == 0, f"the console exited {proc.returncode}"


@contextlib.contextmanager
def server(
    store: pathlib.Path, *args: str, console: bool = False, console_args: tuple[str, ...] = ()
) -> Iterator[Server]:
    """A `secantusd-mdb` on `store` with `args`, stopped cleanly on the way
    out; a stop that is not clean (exit code, or a hang) fails the test.

    `console`: with a `secantus-mdb-admin` pointed at it (`console_args` are
    the console's own), which keeps its state beside the store and is
    stopped first."""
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
        drain(proc)
        client = pymongo.MongoClient(
            host=banner.group(1), port=int(banner.group(2)), serverSelectionTimeoutMS=10_000
        )
        try:
            address = f"{banner.group(1)}:{banner.group(2)}"
            if console:
                state = store.parent / f"{store.name}-console"
                with console_for(address, state, *console_args) as (its, base, token):
                    yield Server(proc, client, address, said, base, token, its, state)
            else:
                yield Server(proc, client, address, said, None, None)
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
    with server(tmp_path_factory.mktemp("admin-console"), console=True) as srv:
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


def test_the_console_says_where_it_is_and_the_server_says_nothing_of_one(
    console: Server,
) -> None:
    # The server's own output ends at its listening line, as it always did.
    assert _BANNER.search(console.said[-1]), console.said
    assert "admin console" not in "".join(console.said)
    # `console_for` read the console's line: its address and its token.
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


def test_the_dashboard_has_its_figures_as_it_loads(console: Server) -> None:
    reply = page(console, "/")
    assert reply.status == 200
    assert f"mongodb://{console.address}" in html.unescape(reply.text)
    # The tiles' figures come from one serverStatus, read as the page was
    # made; the feed that then moves them is tested with the feeds, below.
    assert '"totalCreated":' in reply.text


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
        # The server's process, not the console's: the page is about the
        # server, which is another program.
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
    assert 'href="/query"' in missing.text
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
    with server(tmp_path_factory.mktemp("admin-auth"), "--auth", console=True) as srv:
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
    with server(tmp_path / "store", "--auth", console=True) as srv:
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


def test_the_server_has_no_console_and_no_option_for_one(tmp_path: pathlib.Path) -> None:
    assert _BIN is not None
    with server(tmp_path / "store") as srv:
        assert srv.base is None
        srv.client["t"]["c"].insert_one({"_id": 1})
        # Nothing of a console's is in the store either.
        assert "secantus.adminQueryHistory" not in srv.client["local"].list_collection_names()
    # Nothing it printed, from start to its clean stop, names a console.
    for reader in srv.proc.secantus_readers:  # type: ignore[attr-defined]
        reader.join(timeout=30)
    printed = "".join(srv.said) + "\n".join(srv.proc.secantus_tail)  # type: ignore[attr-defined]
    assert "listening on" in printed
    assert "admin console" not in printed
    # The options the built-in console had are unknown ones now, refused
    # like any other, and so is its section of the configuration file.
    for option in ("--admin-port", "--admin-bind"):
        done = subprocess.run(
            [str(_BIN), "--port", "0", "--storage-path", str(tmp_path / "other"), option, "0"],
            capture_output=True,
            text=True,
            timeout=120,
            **SPAWN_KWARGS,  # type: ignore[call-overload]
        )
        assert done.returncode != 0, option
        assert option in done.stderr, done.stderr
        assert "listening on" not in done.stdout
    assert (
        "--admin-port"
        not in subprocess.run(
            [str(_BIN), "--help"],
            capture_output=True,
            text=True,
            timeout=120,
            **SPAWN_KWARGS,  # type: ignore[call-overload]
        ).stdout
    )


def _console_alone(*args: str) -> subprocess.CompletedProcess[str]:
    """`secantus-mdb-admin` with `args`, run until it exits."""
    assert _ADMIN_BIN is not None
    return subprocess.run(
        [str(_ADMIN_BIN), *args],
        capture_output=True,
        text=True,
        timeout=120,
        **SPAWN_KWARGS,  # type: ignore[call-overload]
    )


def test_a_console_port_that_is_taken_is_a_failure_to_start(tmp_path: pathlib.Path) -> None:
    with server(tmp_path / "store") as srv, socket.socket() as held:
        held.bind(("127.0.0.1", 0))
        held.listen(1)
        taken = held.getsockname()[1]
        done = _console_alone(
            f"mongodb://{srv.address}", "--port", str(taken), "--state-dir", str(tmp_path / "state")
        )
    assert done.returncode == 1
    assert f"failed to start the admin console on 127.0.0.1:{taken}" in done.stderr, done.stderr
    assert "admin console on http" not in done.stdout


def test_a_console_does_not_start_without_its_server(tmp_path: pathlib.Path) -> None:
    with socket.socket() as held:
        held.bind(("127.0.0.1", 0))
        nothing_there = held.getsockname()[1]
    done = _console_alone(
        f"mongodb://127.0.0.1:{nothing_there}", "--state-dir", str(tmp_path / "state")
    )
    assert done.returncode == 1
    assert f"no connection to the server at 127.0.0.1:{nothing_there}" in done.stderr, done.stderr
    assert "admin console on http" not in done.stdout
    assert not (tmp_path / "state").exists()


def test_the_console_refuses_what_it_does_not_do_by_name() -> None:
    for args, why in (
        (("mongodb://root:pw@127.0.0.1:1",), "log in on the console's page"),
        (("mongodb://a:1,b:2",), "one host"),
        (("mongodb+srv://cluster.example",), "mongodb+srv"),
        (("mongodb://127.0.0.1:1/?replicaSet=rs0",), "replicaSet is not supported"),
        (("mongodb://127.0.0.1:1/?tls=true",), "needs tlsCAFile"),
    ):
        done = _console_alone(*args)
        assert done.returncode == 1, args
        assert why in done.stderr, done.stderr
        assert "pw" not in done.stderr.replace("password", "")
    usage = _console_alone("--admin-port", "0")
    assert usage.returncode == 2
    assert "unknown option --admin-port" in usage.stderr
    shown = _console_alone("--help")
    assert shown.returncode == 0 and "--state-dir" in shown.stdout
    version = _console_alone("--version")
    assert version.returncode == 0
    assert re.fullmatch(r"secantus-mdb-admin \d+\.\d+\.\d+\S*\n", version.stdout), version.stdout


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
        *_new_write_requests(),
    ]


def test_each_write_route_refuses_a_request_that_carries_only_cookies(console: Server) -> None:
    """What another site can make the operator's browser send: the address,
    the fields and the cookies. Not the token in a header or a form field."""
    assert console.base and console.token
    works = console.client["works"]
    works["refusals"].insert_many([{"_id": i, "v": "original"} for i in range(3)])
    works["refusals"].create_index([("v", 1)])
    address = _address_of(console, "works", "refusals", 0)
    history = len(_history(console))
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
    assert sorted(works["refusals"].index_information()) == ["_id_", "v_1"]
    assert len(_history(console)) == history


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
        ("DELETE", "/db/shop/orders/indexes", "GET, HEAD, POST"),
        ("POST", "/db/shop/orders/indexes/item_1", "DELETE"),
        ("GET", "/db/shop/orders/indexes/item_1", "DELETE"),
        ("POST", "/db/shop/orders/indexes/item_1/drop-confirm", "GET, HEAD"),
        ("POST", "/db/shop/orders/explain", "GET, HEAD"),
        ("POST", "/query", "GET, HEAD"),
        ("GET", "/query/find", "POST"),
        ("GET", "/query/aggregate", "POST"),
        ("DELETE", "/query/runCommand", "POST"),
        ("POST", "/query/_collections", "GET, HEAD"),
        ("POST", "/query/history/0", "GET, HEAD"),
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


# --- slice 3: indexes and explain --------------------------------------------
#
# The indexes are read back with pymongo, and a refusal is compared with what
# the server says to a driver that asks the same thing.


def _quote(name: str) -> str:
    """A name as a path segment."""
    return urllib.parse.quote(name, safe="")


def index_rows(text: str) -> dict[str, tuple[str, list[str], bool]]:
    """The indexes table: name -> (key as shown, badges, whether Drop is offered)."""
    rows = {}
    for row in re.findall(r"<tr>(.*?)</tr>", text, flags=re.DOTALL):
        cells = re.findall(r"<td[^>]*>(.*?)</td>", row, flags=re.DOTALL)
        if len(cells) != 4:
            continue
        name, key = (
            html.unescape(re.search(r"<code>(.*?)</code>", cell, flags=re.DOTALL).group(1))  # type: ignore[union-attr]
            for cell in cells[:2]
        )
        badges = [
            html.unescape(b) for b in re.findall(r'<span class="badge">([^<]*)</span>', cells[2])
        ]
        rows[name] = (key, badges, "drop-confirm" in cells[3])
    return rows


def specs(coll: Any) -> dict[str, dict[str, Any]]:
    """The collection's indexes as the server lists them, without `v`."""
    return {
        spec["name"]: {k: v for k, v in spec.items() if k not in ("v", "name")}
        for spec in (dict(s) for s in coll.list_indexes())
    }


def test_the_indexes_page_lists_what_the_server_has(console: Server) -> None:
    coll = console.client["works"]["listed"]
    coll.insert_one({"_id": 1, "qty": 1})
    coll.create_index([("qty", 1)])
    coll.create_index([("name", 1), ("qty", -1)], unique=True, sparse=True, name="by name")
    coll.create_index(
        [("seen", 1)], partialFilterExpression={"qty": {"$gt": 1}}, expireAfterSeconds=3600
    )
    coll.create_index([("loc", "2dsphere")])
    coll.create_index([("c", 1)], collation={"locale": "en", "strength": 2})

    reply = page(console, "/db/works/listed/indexes")
    assert reply.status == 200
    assert '<aside class="sidebar">' in reply.text
    assert index_rows(reply.text) == {
        "_id_": ("{ _id: 1 }", [], False),
        "qty_1": ("{ qty: 1 }", [], True),
        "by name": ("{ name: 1, qty: -1 }", ["unique", "sparse"], True),
        "seen_1": ("{ seen: 1 }", ["partial", "TTL 3600s"], True),
        "loc_2dsphere": ('{ loc: "2dsphere" }', ["2dsphere"], True),
        "c_1": ("{ c: 1 }", ["collation en/2"], True),
    }
    # The table's body alone, which the page fetches again after a change.
    rows = page(console, "/db/works/listed/indexes/_rows")
    assert rows.status == 200 and rows.text.lstrip().startswith("<tbody")
    assert set(index_rows(rows.text)) == set(index_rows(reply.text))
    # The collection's page leads here, and to the explain page.
    listing = page(console, "/db/works/listed").text
    assert 'href="/db/works/listed/indexes"' in listing
    assert 'href="/db/works/listed/explain"' in listing
    # A collection that is not there has no indexes, and that is no error.
    none = page(console, "/db/works/no-such-collection/indexes")
    assert none.status == 200
    assert "No indexes (collection may not exist)." in none.text
    assert "no-such-collection" not in console.client["works"].list_collection_names()


def test_an_index_is_created_from_the_form_with_its_options(console: Server) -> None:
    works = console.client["works"]
    coll = works["indexed"]
    coll.insert_many([{"_id": i, "qty": i % 5, "name": f"n{i}"} for i in range(20)])
    path = "/db/works/indexed/indexes"

    def create(**fields: str) -> Reply:
        return htmx(console, path, form=fields)

    plain = create(key='{"qty": 1}')
    assert plain.status == 200, plain.text
    assert plain.text == ""
    assert plain.headers["HX-Trigger"] == "indexes-changed"
    full = create(
        key='{"name": 1, "qty": -1}',
        name=" by name ",
        unique="true",
        partial='{"qty": {"$gt": 1}}',
        collation='{"locale": "en", "strength": 2}',
    )
    assert full.status == 200, full.text
    ttl = create(key='{"seen": 1}', ttl_seconds="3600", sparse="true")
    assert ttl.status == 200, ttl.text
    geo = create(key='{"loc": "2dsphere"}')
    assert geo.status == 200, geo.text
    hidden = create(key='{"h": 1}', options='{"hidden": true}')
    assert hidden.status == 200, hidden.text

    # The same indexes made by a driver, on another collection: the server
    # lists the two sets alike.
    twin = works["indexed_by_driver"]
    twin.create_index([("qty", 1)])
    twin.create_index(
        [("name", 1), ("qty", -1)],
        name=" by name ",
        unique=True,
        partialFilterExpression={"qty": {"$gt": 1}},
        collation={"locale": "en", "strength": 2},
    )
    twin.create_index([("seen", 1)], expireAfterSeconds=3600, sparse=True)
    twin.create_index([("loc", "2dsphere")])
    twin.create_index([("h", 1)], hidden=True)
    assert specs(coll) == specs(twin)
    assert list(specs(coll)) == ["_id_", "qty_1", " by name ", "seen_1", "loc_2dsphere", "h_1"]
    # A compound key keeps the order it was typed in.
    assert list(specs(coll)[" by name "]["key"].items()) == [("name", 1), ("qty", -1)]

    # Without script the form posts itself, and the reply leads to the page.
    posted = post_form(console, path, {"key": '{"plain": 1}'})
    assert posted.status == 303
    assert posted.headers["Location"] == path
    assert "plain_1" in specs(coll)


def _no_uuids(text: str) -> str:
    return re.sub(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", "<uuid>", text)


def test_an_index_the_server_refuses_is_said_in_its_words(console: Server) -> None:
    works = console.client["works"]
    coll = works["unindexable"]
    coll.insert_many([{"_id": i, "dup": 1} for i in range(3)])
    twin = works["unindexable_by_driver"]
    twin.insert_many([{"_id": i, "dup": 1} for i in range(3)])
    path = "/db/works/unindexable/indexes"

    # The same specification sent by a driver, as a command, its fields in
    # the console's order: the server's message quotes it as it was sent.
    for fields, spec in (
        # A unique index over values that repeat.
        (
            {"key": '{"dup": 1}', "unique": "true"},
            {"key": {"dup": 1}, "name": "dup_1", "unique": True},
        ),
        # A kind of index this server does not have.
        ({"key": '{"body": "columnar"}'}, {"key": {"body": "columnar"}, "name": "body_columnar"}),
        # Options the server will not take, alone or together.
        (
            {"key": '{"a": 1}', "collation": '{"strength": 2}'},
            {"key": {"a": 1}, "name": "a_1", "collation": {"strength": 2}},
        ),
        (
            {"key": '{"a": 1}', "ttl_seconds": "-5"},
            {"key": {"a": 1}, "name": "a_1", "expireAfterSeconds": -5},
        ),
        (
            {"key": '{"a": 1}', "sparse": "true", "partial": '{"qty": 1}'},
            {"key": {"a": 1}, "name": "a_1", "sparse": True, "partialFilterExpression": {"qty": 1}},
        ),
        ({"key": '{"a": "sideways"}'}, {"key": {"a": "sideways"}, "name": "a_sideways"}),
        ({"key": '{"a": 1}', "name": "*"}, {"key": {"a": 1}, "name": "*"}),
        (
            {"key": '{"a": 1}', "options": '{"nonsense": 1}'},
            {"key": {"a": 1}, "name": "a_1", "nonsense": 1},
        ),
    ):

        def by_driver(spec: dict[str, Any] = spec) -> Any:
            return works.command("createIndexes", "unindexable_by_driver", indexes=[spec])

        # (A failed build is named by its own UUID, and its collection's.)
        expected = _no_uuids(server_says(by_driver).replace("unindexable_by_driver", "unindexable"))
        refused = htmx(console, path, form=fields)
        assert refused.status == 400, (fields, refused.text)
        assert refused.headers.get_content_type() == "text/plain"
        assert _no_uuids(refused.text) == expected, fields
        assert refused.headers.get("HX-Trigger") is None
        # The same on the page, for a browser without script.
        on_page = post_form(console, path, fields)
        assert on_page.status == 400, fields
        assert [_no_uuids(e) for e in error_of(on_page)] == [expected], fields
    # What the form itself cannot send is said without asking the server.
    for fields, said in (
        ({"key": ""}, "Key spec is required."),
        ({"key": "{}"}, "Key spec must be a non-empty JSON object."),
        ({"key": '{"a": 1}', "ttl_seconds": "soon"}, "TTL must be a whole number of seconds."),
        ({"key": '{"a": 1}', "partial": "[]"}, "Partial filter must be a JSON object."),
    ):
        refused = htmx(console, path, form=fields)
        assert (refused.status, refused.text) == (400, said), fields
    assert list(specs(coll)) == ["_id_"]


def test_an_index_is_dropped_after_its_confirmation(console: Server) -> None:
    coll = console.client["works"]["droppable"]
    coll.insert_one({"_id": 1})
    coll.create_index([("a", 1)])
    coll.create_index([("b", 1)], name="by b.dotted name")
    path = "/db/works/droppable/indexes"

    listing = page(console, path).text
    confirm = [html.unescape(u) for u in re.findall(r'hx-get="([^"]+/drop-confirm)"', listing)]
    assert confirm == [f"{path}/a_1/drop-confirm", f"{path}/by%20b.dotted%20name/drop-confirm"]
    modal = htmx(console, confirm[1])
    assert modal.status == 200
    assert 'data-confirm="by b.dotted name"' in modal.text
    assert "confirm !== $root.dataset.confirm" in modal.text
    assert set(specs(coll)) == {"_id_", "a_1", "by b.dotted name"}
    delete = html.unescape(re.search(r'hx-delete="([^"]+)"', modal.text).group(1))  # type: ignore[union-attr]
    dropped = htmx(console, delete, method="DELETE")
    assert dropped.status == 200, dropped.text
    assert dropped.headers["HX-Trigger"] == "indexes-changed"
    assert set(specs(coll)) == {"_id_", "a_1"}

    # One that is not there, and the one that cannot go: the server's words.
    for name, by_driver in (
        ("nope", lambda: coll.drop_index("nope")),
        ("_id_", lambda: coll.drop_index("_id_")),
    ):
        refused = htmx(console, f"{path}/{name}", method="DELETE")
        assert refused.status == 400, name
        assert error_of(refused) == [server_says(by_driver)], name
        assert refused.headers["HX-Retarget"] == "#modal"
        assert refused.headers.get("HX-Trigger") is None
    # `*` would be every index: it is never sent.
    every = htmx(console, f"{path}/*", method="DELETE")
    assert every.status == 400
    assert "is not an index's name" in error_of(every)[0]
    assert htmx(console, f"{path}/_id_/drop-confirm").status == 400
    assert set(specs(coll)) == {"_id_", "a_1"}


def summary_of(text: str) -> dict[str, str]:
    """The explain page's summary table."""
    return {
        html.unescape(label): html.unescape(value)
        for label, value in re.findall(
            r'<th scope="row">([^<]*)</th>\s*<td><code>(.*?)</code></td>', text, flags=re.DOTALL
        )
    }


def plan_of(text: str) -> list[tuple[int, str]]:
    """The explain page's plan: (depth, stage) a line."""
    return [
        (int(depth), html.unescape(stage))
        for depth, stage in re.findall(
            r'<li class="plan-row" style="--depth: (\d+)">\s*'
            r'<span class="plan-stage[^"]*">([^<]*)</span>',
            text,
        )
    ]


def reply_of(text: str) -> dict[str, Any]:
    """The server's reply, as the explain page prints it."""
    from bson import json_util

    found = re.search(r'<pre class="doc-body explain-reply">(.*?)</pre>', text, flags=re.DOTALL)
    assert found, text
    return json_util.loads(html.unescape(found.group(1)))  # type: ignore[no-any-return]


def _stages(plan: dict[str, Any], depth: int = 0) -> list[tuple[int, str]]:
    out = [(depth, plan["stage"])]
    for key, value in plan.items():
        if key == "inputStages":
            for child in value:
                out += _stages(child, depth + 1)
        elif key.endswith("Stage") and isinstance(value, dict):
            out += _stages(value, depth + 1)
    return out


def test_the_explain_page_shows_the_servers_plan(console: Server) -> None:
    works = console.client["works"]
    coll = works["explained"]
    coll.insert_many([{"_id": i, "qty": i % 7, "name": f"n{i:03d}"} for i in range(200)])
    coll.create_index([("qty", 1)])
    coll.create_index([("name", 1)])
    path = "/db/works/explained/explain"

    def explain(**query: str) -> Reply:
        return page(console, path + "?" + urllib.parse.urlencode(query))

    for query, find in (
        ({"filter": '{"qty": 3}'}, {"filter": {"qty": 3}}),
        (
            {"filter": '{"zz": 1}', "sort": '{"name": -1}'},
            {"filter": {"zz": 1}, "sort": {"name": -1}},
        ),
        (
            {"filter": '{"$or": [{"qty": 1}, {"name": "n005"}]}'},
            {"filter": {"$or": [{"qty": 1}, {"name": "n005"}]}},
        ),
        ({"filter": '{"_id": 5}'}, {"filter": {"_id": 5}}),
        (
            {"filter": '{"qty": {"$gt": 2}}', "hint": "name_1"},
            {"filter": {"qty": {"$gt": 2}}, "hint": "name_1"},
        ),
        (
            {"filter": '{"qty": 3}', "hint": '{"name": 1}'},
            {"filter": {"qty": 3}, "hint": {"name": 1}},
        ),
        ({}, {"filter": {}}),
    ):
        reply = explain(**query)
        assert reply.status == 200, (query, error_of(reply))
        # What a driver is told for the same question.
        told = works.command(
            {"explain": {"find": "explained", **find}, "verbosity": "executionStats"}
        )
        winning = told["queryPlanner"]["winningPlan"]
        stages = _stages(winning)
        assert plan_of(reply.text) == stages, query
        summary = summary_of(reply.text)
        assert summary["Winning plan"] == " → ".join(stage for _, stage in stages), query
        used = re.findall(r"'indexName': '([^']*)'", str(winning))
        assert summary["Index used"] == (", ".join(dict.fromkeys(used)) or "none"), query
        stats = told["executionStats"]
        assert summary["Documents returned"] == f"{stats['nReturned']:,}", query
        assert summary["Keys examined"] == f"{stats['totalKeysExamined']:,}", query
        assert summary["Documents examined"] == f"{stats['totalDocsExamined']:,}", query
        assert summary["Explain version"] == told["explainVersion"], query
        assert "<code>works.explained</code>" in reply.text
        # The whole reply is on the page, and it is the server's.
        shown = reply_of(reply.text)
        assert shown["queryPlanner"]["winningPlan"] == winning, query
        assert shown["executionStats"]["totalDocsExamined"] == stats["totalDocsExamined"]
        assert shown["command"]["find"] == "explained"
    # An index is used where there is one, and the page says which.
    assert summary_of(explain(filter='{"qty": 3}').text)["Index used"] == "qty_1"
    assert summary_of(explain(filter='{"zz": 1}').text)["Index used"] == "none"

    # What the server refuses, in its words; what is not JSON, said so.
    for query, by_driver in (
        ({"filter": '{"$nope": 1}'}, {"filter": {"$nope": 1}}),
        ({"filter": "{}", "hint": "no_such_index"}, {"filter": {}, "hint": "no_such_index"}),
        ({"sort": '{"a": "sideways"}'}, {"filter": {}, "sort": {"a": "sideways"}}),
    ):
        expected = server_says(
            lambda by_driver=by_driver: works.command(
                {"explain": {"find": "explained", **by_driver}, "verbosity": "executionStats"}
            )
        )
        refused = explain(**query)
        assert refused.status == 400, query
        assert error_of(refused) == [expected], query
        assert "explain-reply" not in refused.text
    mistyped = explain(filter="{nope")
    assert mistyped.status == 400
    assert error_of(mistyped)[0].startswith("Filter is not valid Extended JSON: ")


# --- slice 4: the query page and its history ---------------------------------

HISTORY = "secantus.adminQueryHistory"


def results_of(reply: Reply) -> list[Any]:
    """The documents a query page shows, decoded from its canonical JSON."""
    from bson import json_util

    block = re.search(r'id="query-results">(.*?)</div>', reply.text, flags=re.DOTALL)
    if not block:
        return []
    return [
        json_util.loads(html.unescape(text))
        for text in re.findall(
            r'<pre class="doc-body">(.*?)</pre>', block.group(1), flags=re.DOTALL
        )
    ]


def notices_of(reply: Reply) -> list[str]:
    return [html.unescape(n) for n in re.findall(r'<div class="notice">([^<]*)</div>', reply.text)]


def history_of(reply: Reply) -> list[tuple[str, str]]:
    """The page's history list: (id, kind), newest first."""
    return re.findall(r'data-entry="([0-9a-f]{24})" data-kind="([A-Za-z]+)"', reply.text)


def open_cursors(client: Any) -> int:
    return int(client.admin.command("serverStatus")["metrics"]["cursor"]["open"]["total"])


def query(srv: Server, kind: str, cookies: str = "", **fields: str) -> Reply:
    return post_form(srv, f"/query/{kind}", fields, cookies)


def test_the_query_page_runs_a_find(console: Server) -> None:
    from bson import Decimal128, Int64, ObjectId

    coll = console.client["works"]["queried"]
    oid = ObjectId()
    coll.insert_many(
        [{"_id": i, "qty": i % 7, "name": f"n{i:03d}"} for i in range(300)]
        + [{"_id": oid, "qty": Int64(3), "price": Decimal128("1.50"), "half": 0.5}]
    )
    before = open_cursors(console.client)

    front = page(console, "/query")
    assert front.status == 200
    assert 'href="/query" class="nav-current"' in front.text
    for kind in ("find", "aggregate", "runCommand"):
        assert f'method="post" action="/query/{kind}"' in front.text
    assert page(console, "/query/_collections?db=works").status == 200
    assert (
        "queried" in json.loads(page(console, "/query/_collections?db=works").text)["collections"]
    )

    reply = query(
        console,
        "find",
        db="works",
        coll="queried",
        filter='{"qty": 3}',
        sort='{"_id": -1}',
        projection='{"name": 0}',
        limit="5",
    )
    assert reply.status == 200, error_of(reply)
    expected = list(coll.find({"qty": 3}, {"name": 0}).sort("_id", -1).limit(5))
    assert results_of(reply) == expected
    # Canonical: each value's type is on the page.
    assert "&quot;$numberInt&quot;" in reply.text
    typed = query(
        console, "find", db="works", coll="queried", filter=json.dumps({"_id": {"$oid": str(oid)}})
    )
    assert typed.status == 200, error_of(typed)
    for marker in ("$oid", "$numberLong", "$numberDecimal", "$numberDouble"):
        assert f"&quot;{marker}&quot;" in typed.text, marker
    assert results_of(typed) == [
        {"_id": oid, "qty": Int64(3), "price": Decimal128("1.50"), "half": 0.5}
    ]
    assert isinstance(results_of(typed)[0]["qty"], Int64)

    # The limit: 50 unless one is given, and never more than 200.
    assert len(results_of(query(console, "find", db="works", coll="queried"))) == 50
    most = query(console, "find", db="works", coll="queried", limit="100000")
    assert len(results_of(most)) == 200
    assert "(the first 200: the limit)" in most.text
    none = query(console, "find", db="works", coll="queried", filter='{"qty": 99}')
    assert results_of(none) == [] and "No documents matched." in none.text
    # No cursor is left open behind any of them.
    assert open_cursors(console.client) == before

    # What the server refuses, in its words, with a 400.
    expected_error = server_says(lambda: list(coll.find({"$nope": 1})))
    refused = query(console, "find", db="works", coll="queried", filter='{"$nope": 1}')
    assert refused.status == 400
    assert error_of(refused) == [expected_error]
    mistyped = query(console, "find", db="works", coll="queried", filter="{nope", limit="x")
    assert mistyped.status == 400
    assert error_of(mistyped)[0].startswith("Filter is not valid Extended JSON: ")
    assert error_of(mistyped)[1] == "Limit must be a whole number."
    assert error_of(query(console, "find")) == ["Database is required.", "Collection is required."]
    assert open_cursors(console.client) == before


def test_the_query_page_runs_an_aggregate_and_leaves_no_cursor(console: Server) -> None:
    works = console.client["works"]
    coll = works["aggregated"]
    coll.insert_many([{"_id": i, "qty": i % 7} for i in range(400)])
    before = open_cursors(console.client)

    grouped = query(
        console,
        "aggregate",
        db="works",
        coll="aggregated",
        pipeline='[{"$group": {"_id": "$qty", "n": {"$sum": 1}}}, {"$sort": {"_id": 1}}]',
    )
    assert grouped.status == 200, error_of(grouped)
    assert results_of(grouped) == list(
        coll.aggregate([{"$group": {"_id": "$qty", "n": {"$sum": 1}}}, {"$sort": {"_id": 1}}])
    )
    # A result longer than the limit: the first of it, and the cursor the
    # server kept for the rest is killed, not left.
    some = query(
        console,
        "aggregate",
        db="works",
        coll="aggregated",
        pipeline='[{"$sort": {"_id": 1}}]',
        limit="5",
    )
    assert results_of(some) == [{"_id": i, "qty": i % 7} for i in range(5)]
    assert "(the first 5: the limit)" in some.text
    assert open_cursors(console.client) == before
    # The default limit is 200, the most 1000; a result is read past the
    # server's first batch to reach it.
    assert (
        len(results_of(query(console, "aggregate", db="works", coll="aggregated", pipeline="[]")))
        == 200
    )
    many = query(console, "aggregate", db="works", coll="aggregated", pipeline="[]", limit="5000")
    assert len(results_of(many)) == 400
    assert "the limit)" not in many.text
    assert open_cursors(console.client) == before

    # A pipeline that writes, writes: the page's POST is a write's.
    out = query(
        console,
        "aggregate",
        db="works",
        coll="aggregated",
        pipeline='[{"$match": {"qty": 0}}, {"$out": "aggregated_out"}]',
    )
    assert out.status == 200, error_of(out)
    assert works["aggregated_out"].count_documents({}) == coll.count_documents({"qty": 0})

    expected = server_says(lambda: list(coll.aggregate([{"$nope": 1}])))
    refused = query(console, "aggregate", db="works", coll="aggregated", pipeline='[{"$nope": 1}]')
    assert refused.status == 400
    assert error_of(refused) == [expected]
    for pipeline, said in (
        ("", "Pipeline is required."),
        ("{}", "Pipeline must be a JSON array."),
        ("[1]", "Pipeline stage 0 must be a JSON object."),
    ):
        mistyped = query(console, "aggregate", db="works", coll="aggregated", pipeline=pipeline)
        assert (mistyped.status, error_of(mistyped)) == (400, [said]), pipeline
    assert open_cursors(console.client) == before


def test_run_command_runs_what_was_typed(console: Server) -> None:
    works = console.client["works"]
    works["commanded"].insert_many([{"_id": i} for i in range(10)])
    before = open_cursors(console.client)

    counted = query(
        console,
        "runCommand",
        db="works",
        command='{"count": "commanded", "query": {"_id": {"$lt": 4}}}',
    )
    assert counted.status == 200, error_of(counted)
    (reply,) = results_of(counted)
    assert reply["n"] == 4 and reply["ok"] == 1.0
    assert "1 doc from <code>works</code>" in counted.text
    # Nothing is filtered: a command that changes things changes them.
    made = query(console, "runCommand", db="works", command='{"create": "made_by_command"}')
    assert made.status == 200, error_of(made)
    assert "made_by_command" in works.list_collection_names()
    dropped = query(console, "runCommand", db="works", command='{"drop": "made_by_command"}')
    assert dropped.status == 200
    assert "made_by_command" not in works.list_collection_names()

    # A refusal: the server's message, and its whole reply to read.
    expected = server_says(lambda: works.command({"frobnicate": 1}))
    refused = query(console, "runCommand", db="works", command='{"frobnicate": 1}')
    assert refused.status == 400
    assert error_of(refused) == [expected]
    (reply,) = results_of(refused)
    assert (reply["ok"], reply["code"], reply["codeName"]) == (0.0, 59, "CommandNotFound")

    # A cursor the operator opens is theirs: the page says it is open, and
    # the same box reads on or kills it.
    opened = query(
        console, "runCommand", db="works", command='{"find": "commanded", "batchSize": 2}'
    )
    (reply,) = results_of(opened)
    cursor = reply["cursor"]["id"]
    assert cursor != 0
    assert notices_of(opened) and notices_of(opened)[0].startswith(
        f"This reply left cursor {cursor} open on the server."
    )
    assert open_cursors(console.client) == before + 1
    more = query(
        console,
        "runCommand",
        db="works",
        command=json.dumps(
            {"getMore": {"$numberLong": str(cursor)}, "collection": "commanded", "batchSize": 3}
        ),
    )
    assert [d["_id"] for d in results_of(more)[0]["cursor"]["nextBatch"]] == [2, 3, 4]
    killed = query(
        console,
        "runCommand",
        db="works",
        command=json.dumps({"killCursors": "commanded", "cursors": [{"$numberLong": str(cursor)}]}),
    )
    assert results_of(killed)[0]["cursorsKilled"] == [cursor]
    assert notices_of(killed) == []
    assert open_cursors(console.client) == before

    for fields, said in (
        ({"db": "works", "command": ""}, ["Command is required."]),
        ({"db": "works", "command": "[]"}, ["Command must be a JSON object."]),
        ({"db": "works", "command": "{}"}, ["Command must name a command."]),
        ({"db": "", "command": '{"ping": 1}'}, ["Database is required."]),
    ):
        mistyped = query(console, "runCommand", **fields)
        assert (mistyped.status, error_of(mistyped)) == (400, said), fields


def _history(srv: Server) -> list[dict[str, Any]]:
    """What the console keeps of the history, in its own files, oldest
    first: each entry with its `owner`, and its id as `_id`.

    One folder for the server it is pointed at, and in it one file for each
    owner, the newest entry first."""
    assert srv.state is not None
    folder = srv.state / "history" / srv.address.replace(":", "_")
    kept: list[dict[str, Any]] = []
    for file in sorted(folder.glob("*.json")) if folder.is_dir() else []:
        of_owner = json.loads(file.read_text(encoding="utf-8"))
        assert sorted(of_owner) == ["entries", "owner"], file
        for entry in of_owner["entries"]:
            assert sorted(entry) == ["at", "id", "kind", "payload"], entry
            rest = {key: value for key, value in entry.items() if key != "id"}
            kept.append({**rest, "_id": entry["id"], "owner": of_owner["owner"]})
    # An id is an ObjectId's hex: it sorts as the entries were made.
    return sorted(kept, key=lambda entry: entry["_id"])


def _nothing_of_the_history_is_in_the_store(client: Any) -> None:
    """The console writes nothing to the server but its user's commands."""
    assert HISTORY not in client["local"].list_collection_names()


def test_the_history_is_kept_in_the_consoles_own_files_without_credentials(
    tmp_path: pathlib.Path,
) -> None:
    """A server of its own: what is in `local` is counted."""
    secrets = ("hunter2-secret", "another-secret", "third-secret", "fourth-secret")
    store = tmp_path / "store"
    with server(store, console=True) as srv:
        assert srv.token
        client = srv.client
        client["works"]["h"].insert_many([{"_id": i, "qty": i} for i in range(5)])
        oplog_before = client["local"]["oplog.rs"].count_documents({})
        assert (
            query(srv, "find", db="works", coll="h", filter='{"qty": {"$gt": 1}}', limit="2").status
            == 200
        )
        assert (
            query(srv, "aggregate", db="works", coll="h", pipeline='[{"$count": "n"}]').status
            == 200
        )
        assert query(srv, "runCommand", db="works", command='{"ping": 1}').status == 200
        # Refused or mistyped: not remembered.
        assert query(srv, "find", db="works", coll="h", filter='{"$nope": 1}').status == 400
        assert query(srv, "runCommand", db="works", command="{nope").status == 400

        kept = _history(srv)
        assert [(e["owner"], e["kind"]) for e in kept] == [
            ("", "find"),
            ("", "aggregate"),
            ("", "runCommand"),
        ]
        assert all(sorted(e) == ["_id", "at", "kind", "owner", "payload"] for e in kept)
        assert json.loads(kept[0]["payload"]) == {
            "db": "works",
            "coll": "h",
            "filter": '{"qty": {"$gt": 1}}',
            "sort": "",
            "projection": "",
            "limit": "2",
        }
        # The page lists them newest first, and a click's fetch gets the
        # form back.
        front = page(srv, "/query")
        listed = history_of(front)
        assert listed == [(str(e["_id"]), e["kind"]) for e in reversed(kept)]
        fetched = page(srv, f"/query/history/{listed[-1][0]}")
        assert fetched.status == 200
        assert json.loads(fetched.text) == json.loads(kept[0]["payload"])
        assert page(srv, "/query/history/" + "0" * 24).status == 404
        assert page(srv, "/query/history/not-an-id").status == 404

        # Credentials. The commands run as typed (the user exists, with
        # that password), and what is kept has neither password.
        made = query(
            srv,
            "runCommand",
            db="admin",
            command='{"createUser": "ann", "pwd": "hunter2-secret", '
            '"roles": [{"role": "read", "db": "works"}]}',
        )
        assert made.status == 200, error_of(made)
        changed = query(
            srv, "runCommand", db="admin", command='{"updateUser": "ann", "pwd": "another-secret"}'
        )
        assert changed.status == 200, error_of(changed)
        with pymongo.MongoClient(
            f"mongodb://ann:another-secret@{srv.address}/", serverSelectionTimeoutMS=10_000
        ) as ann:
            assert ann["works"]["h"].count_documents({}) == 5
        assert (
            query(
                srv,
                "find",
                db="works",
                coll="h",
                filter='{"password": "third-secret", "nested": {"apiKey": "fourth-secret"}}',
            ).status
            == 200
        )
        assert (
            query(
                srv, "runCommand", db="works", command=json.dumps({"ping": 1, "comment": srv.token})
            ).status
            == 200
        )
        # A SASL conversation typed by hand: its payload is the proof.
        sasl = query(
            srv,
            "runCommand",
            db="admin",
            command='{"saslStart": 1, "mechanism": "SCRAM-SHA-256", "payload": {"$binary": '
            '{"base64": "biwsbj1hbm4scj1mb3VydGgtc2VjcmV0", "subType": "00"}}}',
        )
        assert sasl.status == 200, error_of(sasl)

        from bson import encode

        kept = _history(srv)
        assert len(kept) == 8
        everything = b"".join(encode(e) for e in kept)
        for secret in (*secrets, srv.token, "biwsbj1hbm4scj1mb3VydGgtc2VjcmV0"):
            assert secret.encode() not in everything, secret
        created = json.loads(json.loads(kept[3]["payload"])["command"])
        assert created == {
            "createUser": "ann",
            "pwd": "<redacted>",
            "roles": [{"role": "read", "db": "works"}],
        }
        assert json.loads(json.loads(kept[4]["payload"])["command"]) == {
            "updateUser": "ann",
            "pwd": "<redacted>",
        }
        assert json.loads(json.loads(kept[7]["payload"])["command"])["payload"] == "<redacted>"
        # Nor does the page, or what a click fetches, show one.
        front = page(srv, "/query")
        for entry, _ in history_of(front):
            text = front.text + page(srv, f"/query/history/{entry}").text
            for secret in secrets:
                assert secret not in text, secret

        # `local` is not replicated: nothing of the history is in the oplog.
        from bson import json_util

        entries = list(client["local"]["oplog.rs"].find())
        assert all(not str(e.get("ns", "")).startswith("local.") for e in entries)
        oplog = json_util.dumps(entries)
        assert HISTORY not in oplog
        for secret in ("hunter2-secret", "another-secret", "third-secret", "fourth-secret"):
            assert secret not in oplog.replace("createUser", ""), secret
        assert len(entries) >= oplog_before

        # Fifty are kept for a user: the oldest go.
        for i in range(48):
            assert (
                query(srv, "find", db="works", coll="h", filter=json.dumps({"qty": i})).status
                == 200
            )
        kept = _history(srv)
        assert len(kept) == 50
        assert kept[0]["kind"] == "runCommand" and "comment" in kept[0]["payload"]
        assert json.loads(kept[-1]["payload"])["filter"] == '{"qty": 47}'
        assert len(history_of(page(srv, "/query"))) == 20
        newest = str(kept[-1]["_id"])

        _nothing_of_the_history_is_in_the_store(client)
        if os.name == "posix":
            # The files are the operator's alone.
            folder = srv.state / "history" / srv.address.replace(":", "_")
            assert folder.stat().st_mode & 0o777 == 0o700
            assert {f.stat().st_mode & 0o777 for f in folder.iterdir()} == {0o600}

    # The history is the console's, in its state directory: a console
    # started again there has it, for the server at that address. (This
    # server comes back on another port, so it is another server to the
    # console, with a history of its own.)
    with server(store, console=True) as again:
        assert history_of(page(again, "/query")) == []
        assert len(_history(srv)) == 50 and str(_history(srv)[-1]["_id"]) == newest
        _nothing_of_the_history_is_in_the_store(again.client)
    # Without one, none is kept and the page still runs the query.
    with server(store, console=True, console_args=("--no-history",)) as bare:
        assert query(bare, "find", db="works", coll="h").status == 200
        assert history_of(page(bare, "/query")) == []
        assert _history(bare) == []


def test_a_shutdown_from_the_console_is_answered_and_the_server_stops_cleanly(
    tmp_path: pathlib.Path,
) -> None:
    with server(tmp_path / "store", console=True) as srv:
        srv.client["works"]["kept"].insert_one({"_id": 1, "v": "durable"})
        reply = query(srv, "runCommand", db="admin", command='{"shutdown": 1}')
        # As mongod, the server answers an accepted shutdown by closing the
        # connection (a driver sees AutoReconnect). The console says so on
        # an ordinary page, and shows no reply, because there was none.
        assert reply.status == 200, error_of(reply)
        assert notices_of(reply) == [
            "The server closed the connection without a reply, as it does when it accepts "
            "a shutdown: it is stopping. This console goes on running, and its pages "
            "answer again once a server is back at that address."
        ]
        assert results_of(reply) == []
        assert '<aside class="sidebar">' in reply.text
        assert srv.proc.wait(timeout=120) == 0
        # The console is a program of its own: it is still there, says the
        # server is not, and stops only when it is stopped itself.
        assert srv.console is not None and srv.console.poll() is None
        health = fetch(srv.base + "/healthz")
        assert health.status == 200 and json.loads(health.text)["mongo_ok"] is False
        assert page(srv, "/db").status >= 500
        assert [e["kind"] for e in _history(srv)] == ["runCommand"]
    # A clean stop: the store opens again, with what was written.
    with server(tmp_path / "store") as again:
        assert again.client["works"]["kept"].find_one() == {"_id": 1, "v": "durable"}


def test_under_auth_shutdown_is_for_a_user_whose_roles_allow_it(tmp_path: pathlib.Path) -> None:
    """As mongod 8.2.11: `read` and `clusterMonitor` are refused with 13 and
    the server goes on serving; `root` stops it, and it stops cleanly. Until
    2026-12-20 `root` was refused too, so nobody could stop a server that
    asks for a login, from the console's query page or from a driver."""
    with server(tmp_path / "store", "--auth", console=True) as srv:
        _create_users(srv)
        uri = "mongodb://{}@" + srv.address + "/"
        with pymongo.MongoClient(uri.format("root:root-pw")) as root:
            root.admin.command("createUser", "monitor", pwd="monitor-pw", roles=["clusterMonitor"])
            for user in ("reader:reader-pw", "monitor:monitor-pw"):
                with pymongo.MongoClient(uri.format(user)) as client:
                    with pytest.raises(pymongo.errors.OperationFailure) as refused:
                        client.admin.command("shutdown")
                    assert refused.value.code == 13, refused.value.details
            assert root["shop"]["orders"].count_documents({}) == 3
            with pytest.raises(pymongo.errors.AutoReconnect):
                root.admin.command("shutdown")
        assert srv.proc.wait(timeout=120) == 0


def _new_write_requests() -> list[tuple[str, str, dict[str, str] | None]]:
    """The routes of slices 3 and 4 that change something, or could."""
    return [
        ("POST", "/db/works/refusals/indexes", {"key": '{"forged": 1}'}),
        ("DELETE", "/db/works/refusals/indexes/v_1", None),
        ("POST", "/query/find", {"db": "works", "coll": "refusals"}),
        (
            "POST",
            "/query/aggregate",
            {"db": "works", "coll": "refusals", "pipeline": '[{"$out": "forged"}]'},
        ),
        ("POST", "/query/runCommand", {"db": "works", "command": '{"drop": "refusals"}'}),
    ]


def test_hostile_text_on_the_index_explain_and_query_pages_is_escaped(console: Server) -> None:
    markup = "<img src=x onerror=alert(1)>"
    quoted = "x' || alert(2) || '\"<b>"
    coll = console.client["shop"][HOSTILE]
    base = f"/db/shop/{_quote(HOSTILE)}"
    made = htmx(
        console, f"{base}/indexes", form={"key": json.dumps({"<i>k</i>": 1}), "name": markup}
    )
    assert made.status == 200, made.text
    assert htmx(console, f"{base}/indexes", form={"key": '{"q": 1}', "name": quoted}).status == 200
    assert {markup, quoted} <= set(specs(coll))

    typed = "</textarea><script>alert(3)</script>"
    replies = [
        page(console, f"{base}/indexes"),
        page(console, f"{base}/indexes/_rows"),
        htmx(console, f"{base}/indexes/{_quote(markup)}/drop-confirm"),
        htmx(console, f"{base}/indexes/{_quote(quoted)}/drop-confirm"),
        page(
            console,
            f"{base}/explain?"
            + urllib.parse.urlencode({"filter": json.dumps({"<b>f</b>": typed})}),
        ),
        page(
            console, f"{base}/explain?" + urllib.parse.urlencode({"filter": typed, "hint": typed})
        ),
        page(console, f"{base}/explain?" + urllib.parse.urlencode({"hint": markup})),
        query(console, "find", db="shop", coll=HOSTILE, filter="{}"),
        query(console, "find", db="shop", coll=HOSTILE, filter=typed),
        query(
            console,
            "aggregate",
            db="shop",
            coll=HOSTILE,
            pipeline=json.dumps([{"$match": {typed: markup}}]),
        ),
        query(console, "runCommand", db=markup, command=json.dumps({typed: quoted})),
        query(
            console,
            "runCommand",
            db="shop",
            command=json.dumps({"count": HOSTILE, "comment": typed}),
        ),
        page(console, "/query"),
    ]
    for reply in replies:
        assert reply.status in (200, 400), reply.status
        for raw in (
            "<script>alert(",
            "<img src=x",
            "<i>k</i>",
            "<b>f</b>",
            "</textarea><script>",
            "</pre><script>",
            "alert(2) || '",
        ):
            assert raw not in reply.text, raw
    # The name is data in the modal: an attribute, compared by a fixed expression.
    modal = replies[3].text
    assert html.unescape(re.search(r'data-confirm="([^"]*)"', modal).group(1)) == quoted  # type: ignore[union-attr]
    assert 'x-bind:disabled="confirm !== $root.dataset.confirm"' in modal
    # And each index goes by that name.
    for name in (markup, quoted):
        dropped = htmx(console, f"{base}/indexes/{_quote(name)}", method="DELETE")
        assert dropped.status == 200, dropped.text
    assert set(specs(coll)) == {"_id_"}


def test_under_auth_a_query_is_the_users_own_and_so_is_its_history(secured: Server) -> None:
    assert secured.base and secured.token
    with as_root(secured) as root:
        reader = log_in(secured, "reader", "reader-pw")
        admin = log_in(secured, "root", "root-pw")
        reader_cookie, root_cookie = _session_cookie(reader), _session_cookie(admin)

        # `reader` reads `shop` as itself, and nothing else.
        found = query(secured, "find", reader_cookie, db="shop", coll="orders", sort='{"_id": 1}')
        assert found.status == 200, error_of(found)
        assert results_of(found) == [{"_id": i} for i in range(3)]
        assert "reader@admin" in found.text
        who = query(
            secured, "runCommand", reader_cookie, db="admin", command='{"connectionStatus": 1}'
        )
        users = results_of(who)[0]["authInfo"]["authenticatedUsers"]
        assert users == [{"user": "reader", "db": "admin"}]
        for kind, fields in (
            ("find", {"db": "ledger", "coll": "entries"}),
            ("aggregate", {"db": "ledger", "coll": "entries", "pipeline": "[]"}),
            ("aggregate", {"db": "shop", "coll": "orders", "pipeline": '[{"$out": "taken"}]'}),
            ("runCommand", {"db": "shop", "command": '{"drop": "orders"}'}),
            (
                "runCommand",
                {"db": "admin", "command": '{"createUser": "eve", "pwd": "eve-pw", "roles": []}'},
            ),
            ("runCommand", {"db": "admin", "command": '{"shutdown": 1}'}),
            ("find", {"db": "local", "coll": HISTORY}),
        ):
            refused = query(secured, kind, reader_cookie, **fields)
            assert refused.status == 403, (kind, fields, error_of(refused))
            assert error_of(refused)[0].startswith("not authorized on "), (kind, fields)
        assert root["shop"]["orders"].count_documents({}) == 3
        assert "taken" not in root["shop"].list_collection_names()
        assert root.admin.command("usersInfo", "eve")["users"] == []

        # The index and explain pages are the user's too.
        root["shop"]["orders"].create_index([("v", 1)])
        base = "/db/shop/orders"
        listing = fetch(secured.base + f"{base}/indexes", headers=reader)
        assert listing.status == 200 and "v_1" in index_rows(listing.text)
        assert fetch(secured.base + f"{base}/explain", headers=reader).status == 200
        for path in ("/db/ledger/entries/indexes", "/db/ledger/entries/explain"):
            closed = fetch(secured.base + path, headers=reader)
            assert closed.status == 403, path
            assert error_of(closed)[0].startswith("not authorized on ledger"), path
        made = htmx(secured, f"{base}/indexes", form={"key": '{"w": 1}'}, session=reader)
        assert made.status == 403 and made.text.startswith("not authorized on shop")
        gone = htmx(secured, f"{base}/indexes/v_1", method="DELETE", session=reader)
        assert gone.status == 403 and error_of(gone)[0].startswith("not authorized on shop")
        assert set(specs(root["shop"]["orders"])) == {"_id_", "v_1"}
        # `root` may.
        assert (
            htmx(secured, f"{base}/indexes", form={"key": '{"w": 1}'}, session=admin).status == 200
        )
        assert htmx(secured, f"{base}/indexes/v_1", method="DELETE", session=admin).status == 200
        assert set(specs(root["shop"]["orders"])) == {"_id_", "w_1"}
        root["shop"]["orders"].drop_index("w_1")

        # Each user's history is that user's: kept for `reader`, who may not
        # write (or read) `local`, and shown to no one else.
        assert query(secured, "find", root_cookie, db="ledger", coll="entries").status == 200
        kept = _history(secured)
        _nothing_of_the_history_is_in_the_store(root)
        assert [(e["owner"], e["kind"]) for e in kept] == [
            ("reader@admin", "find"),
            ("reader@admin", "runCommand"),
            ("root@admin", "find"),
        ]
        mine = history_of(fetch(secured.base + "/query", headers=reader))
        assert mine == [(str(kept[1]["_id"]), "runCommand"), (str(kept[0]["_id"]), "find")]
        theirs = history_of(fetch(secured.base + "/query", headers=admin))
        assert theirs == [(str(kept[2]["_id"]), "find")]
        own = fetch(secured.base + f"/query/history/{kept[0]['_id']}", headers=reader)
        assert own.status == 200 and json.loads(own.text)["coll"] == "orders"
        assert (
            fetch(secured.base + f"/query/history/{kept[2]['_id']}", headers=reader).status == 404
        )
        assert fetch(secured.base + f"/query/history/{kept[0]['_id']}", headers=admin).status == 404
        # With the token and no session: the login, for every new address.
        for path in (
            "/query",
            f"/query/history/{kept[0]['_id']}",
            f"{base}/indexes",
            f"{base}/explain",
        ):
            closed = fetch(secured.base + path, headers=token_cookie(secured))
            assert closed.status == 303 and closed.headers["Location"] == "/login", path
        with pymongo.MongoClient(
            f"mongodb://reader:reader-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
        ) as wire:
            with pytest.raises(pymongo.errors.OperationFailure) as refused_wire:
                wire["local"][HISTORY].insert_one({"owner": "reader@admin"})
            assert refused_wire.value.code == 13


# --- slice 5: the live feeds (Server-Sent Events) ---------------------------


class Events:
    """An open feed, read an event at a time."""

    def __init__(self, reply: Any) -> None:
        self.reply = reply
        self.status = reply.status
        self.headers = reply.headers

    def next(self) -> tuple[str, Any] | None:
        """The next event, its name and its data (JSON); `None` when the
        server has closed the stream. Comment lines (the heartbeat) and
        `retry:` are not events."""
        name, data = None, []
        while True:
            raw = self.reply.readline()
            if not raw:
                return None
            line = raw.decode("utf-8").rstrip("\n")
            if line.startswith("event: "):
                name = line[len("event: ") :]
            elif line.startswith("data: "):
                data.append(line[len("data: ") :])
            elif line == "":
                if name is not None:
                    return name, json.loads("\n".join(data))
                data = []

    def named(self, name: str) -> Any:
        """The next event, which must be `name`: its data."""
        event = self.next()
        assert event is not None, f"the feed ended before a {name!r}"
        assert event[0] == name, event
        return event[1]


@contextlib.contextmanager
def feed(srv: Server, path: str, headers: dict[str, str] | None = None) -> Iterator[Events]:
    """The feed at `path`, opened as a browser's `EventSource` opens it (a
    `GET`), with the token as its header unless `headers` says who asks.
    Leaving the block closes the connection, as leaving the page does."""
    assert srv.base and srv.token
    request = urllib.request.Request(
        srv.base + path, headers=headers or {"X-Admin-Token": srv.token}
    )
    reply = _OPENER.open(request, timeout=20)
    try:
        yield Events(reply)
    finally:
        reply.close()


def wait_for_cursors(client: Any, count: int) -> None:
    """Until the server holds `count` cursors open: a feed's cursor is killed
    by the console when it finds the client gone, a moment after."""
    deadline = time.monotonic() + 10
    while open_cursors(client) != count:
        assert time.monotonic() < deadline, f"{open_cursors(client)} cursors open, not {count}"
        time.sleep(0.05)


def test_the_dashboard_opens_its_feed(console: Server) -> None:
    reply = page(console, "/")
    assert reply.status == 200
    assert 'new EventSource("/events/metrics")' in reply.text
    assert "WebSocket" not in reply.text
    assert "Live feed not in this build yet" not in reply.text
    # The change stream viewer is linked from every page now.
    assert '<a href="/changestream" class="">Change stream</a>' in reply.text


def test_the_metrics_feed_is_server_status_once_a_second(console: Server) -> None:
    counted = console.client["feeds"]["counted"]
    counted.insert_one({"_id": "before"})
    with feed(console, "/events/metrics") as events:
        assert events.status == 200
        assert events.headers["Content-Type"] == "text/event-stream"
        assert events.headers["Cache-Control"] == "no-store"
        assert events.headers.get("Content-Length") is None
        first = events.named("tick")
        told = console.client.admin.command("serverStatus")
        assert set(first) == {"ts", "uptime", "connections", "opcounters", "delta", "requests"}
        assert set(first["opcounters"]) == {
            "insert",
            "query",
            "update",
            "delete",
            "getmore",
            "command",
        }
        # The server's own figures: read a moment apart, so no smaller.
        assert 0 <= told["opcounters"]["insert"] - first["opcounters"]["insert"] <= 1
        assert first["opcounters"]["insert"] >= 1
        assert first["connections"]["current"] >= 1
        assert first["connections"]["totalCreated"] <= told["connections"]["totalCreated"]
        assert first["requests"] <= told["network"]["numRequests"]
        assert abs(first["ts"] - time.time()) < 60
        # No rate from one sample.
        assert first["delta"]["insert"] == 0

        # (Five inserts of one document each: what `opcounters.insert` counts
        # for an insert of several is the server's affair, not the feed's.)
        for n in range(5):
            counted.insert_one({"n": n})
        counted.delete_one({"_id": "before"})
        # The five inserts are in the samples that follow, and each sample's
        # rate is the difference from the one before.
        ticks = [first]
        while ticks[-1]["opcounters"]["insert"] < first["opcounters"]["insert"] + 5:
            assert len(ticks) < 6, ticks
            ticks.append(events.named("tick"))
        for before, after in zip(ticks, ticks[1:], strict=False):
            for counter in ("insert", "delete", "command"):
                moved = after["opcounters"][counter] - before["opcounters"][counter]
                assert after["delta"][counter] == moved, (counter, before, after)
            assert after["delta"]["requests"] == after["requests"] - before["requests"]
            assert 0.5 < after["ts"] - before["ts"] < 2.5, (before["ts"], after["ts"])
        assert sum(tick["delta"]["insert"] for tick in ticks) == 5
        assert sum(tick["delta"]["delete"] for tick in ticks) == 1


def test_a_change_stream_feed_shows_each_write_and_leaves_no_cursor(console: Server) -> None:
    watched = console.client["feeds"]["watched"]
    watched.insert_one({"_id": "first"})
    before = open_cursors(console.client)
    with feed(console, "/events/changes/coll?db=feeds&coll=watched") as events:
        assert events.headers["Content-Type"] == "text/event-stream"
        assert events.named("watching") == {
            "scope": "coll",
            "namespace": "feeds.watched",
            "options": [],
        }
        # The stream is a cursor on the server for as long as it is read.
        assert open_cursors(console.client) == before + 1

        hostile = "</script><script>alert(1)</script>\nline two"
        watched.insert_one({"_id": 1, "big": 2**40, "note": hostile})
        inserted = events.named("change")
        # Canonical Extended JSON: every value names its type.
        assert inserted["operationType"] == "insert"
        assert inserted["ns"] == {"db": "feeds", "coll": "watched"}
        assert inserted["documentKey"] == {"_id": {"$numberInt": "1"}}
        assert inserted["fullDocument"] == {
            "_id": {"$numberInt": "1"},
            "big": {"$numberLong": str(2**40)},
            "note": hostile,
        }
        assert set(inserted["_id"]) == {"_data"}, "the resume token"

        watched.update_one({"_id": 1}, {"$set": {"note": "changed"}})
        updated = events.named("change")
        assert updated["operationType"] == "update"
        assert updated["updateDescription"]["updatedFields"] == {"note": "changed"}
        assert "fullDocument" not in updated
        watched.delete_one({"_id": 1})
        assert events.named("change")["operationType"] == "delete"
        # Another collection's writes are not this stream's.
        console.client["feeds"]["other"].insert_one({"_id": 1})
        watched.insert_one({"_id": 2})
        assert events.named("change")["documentKey"] == {"_id": {"$numberInt": "2"}}
    # The page was left: the cursor is killed.
    wait_for_cursors(console.client, before)

    # The options go to the server: from just after the first insert, with
    # the document looked up, and without the inserts that followed.
    query = urllib.parse.urlencode(
        {
            "db": "feeds",
            "coll": "watched",
            "resumeAfter": json.dumps(inserted["_id"]),
            "fullDocument": "updateLookup",
            "pipeline": '[{"$match": {"documentKey._id": 1}}]',
        }
    )
    with feed(console, "/events/changes/coll?" + query) as events:
        assert events.named("watching")["options"] == ["fullDocument", "resumeAfter", "pipeline"]
        again = events.named("change")
        assert again["operationType"] == "update" and again["_id"] == updated["_id"]
        # Looked up when the stream was read: by then it was deleted.
        assert again["fullDocument"] is None
        assert events.named("change")["operationType"] == "delete"
        # `{_id: 2}` was inserted after, and the pipeline leaves it out.
        watched.insert_one({"_id": 1, "again": True})
        assert events.named("change")["fullDocument"]["again"] is True
    wait_for_cursors(console.client, before)


def test_a_database_and_the_whole_server_are_watched(console: Server) -> None:
    before = open_cursors(console.client)
    with (
        feed(console, "/events/changes/db?db=feeds") as of_db,
        feed(console, "/events/changes/cluster") as of_all,
    ):
        assert of_db.named("watching") == {"scope": "db", "namespace": "feeds", "options": []}
        assert of_all.named("watching")["namespace"] == "<cluster>"
        assert open_cursors(console.client) == before + 2
        console.client["elsewhere"]["things"].insert_one({"_id": "not in feeds"})
        console.client["feeds"]["scoped"].insert_one({"_id": "in feeds"})
        seen = of_db.named("change")
        while seen["operationType"] != "insert":  # the collection's `create`
            seen = of_db.named("change")
        assert seen["ns"] == {"db": "feeds", "coll": "scoped"}
        keys = []
        while len(keys) < 2:
            seen = of_all.named("change")
            if seen["operationType"] == "insert":
                keys.append((seen["ns"]["db"], seen["documentKey"]["_id"]))
        assert keys == [("elsewhere", "not in feeds"), ("feeds", "in feeds")]
    wait_for_cursors(console.client, before)


def test_a_feed_that_is_refused_or_mistyped_says_why_and_ends(console: Server) -> None:
    assert console.base and console.token
    before = open_cursors(console.client)
    feeds = console.client["feeds"]
    feeds["refused"].insert_one({"_id": 1})

    def by_driver(stage: dict[str, Any]) -> str:
        return server_says(
            lambda: feeds.command(
                {"aggregate": "refused", "pipeline": [{"$changeStream": stage}], "cursor": {}}
            )
        )

    # What the server will not take, it refuses in its own words.
    for query, stage in (
        ("fullDocument=sometimes", {"fullDocument": "sometimes"}),
        ("fullDocumentBeforeChange=never", {"fullDocumentBeforeChange": "never"}),
        (
            "resumeAfter=%7B%22_data%22%3A%2200%22%7D&startAfter=%7B%22_data%22%3A%2200%22%7D",
            {"resumeAfter": {"_data": "00"}, "startAfter": {"_data": "00"}},
        ),
        ("resumeAfter=%7B%22_data%22%3A%22zz%22%7D", {"resumeAfter": {"_data": "zz"}}),
    ):
        with feed(console, "/events/changes/coll?db=feeds&coll=refused&" + query) as events:
            assert events.named("failed") == {"message": by_driver(stage)}, query
            assert events.next() is None, query
    # What cannot be read is said without asking the server.
    for query, why in (
        ("resumeAfter=nope", "resumeAfter is not valid Extended JSON"),
        ("startAtOperationTime=soon", "startAtOperationTime must be 'secs' or 'secs,ord'"),
        ("pipeline=%7B%7D", "pipeline must be a JSON array."),
    ):
        with feed(console, "/events/changes/db?db=feeds&" + query) as events:
            assert events.named("failed")["message"].startswith(why), query
            assert events.next() is None, query
    assert open_cursors(console.client) == before

    # What names no feed is an ordinary reply, and no stream.
    for path, status in (
        ("/events/nothing", 404),
        ("/events/changes/everything", 404),
        ("/events/changes/db", 400),
        ("/events/changes/coll?db=feeds", 400),
    ):
        reply = page(console, path)
        assert reply.status == status, path
        assert reply.headers["Content-Type"] == "text/plain; charset=utf-8", path
    # Without the token there is no feed, as there is no page.
    for path in ("/events/metrics", "/events/changes/cluster"):
        assert fetch(console.base + path).status == 401
    headers = {"X-Admin-Token": console.token}
    for path in ("/events/metrics", "/events/changes/cluster", "/changestream"):
        reply = fetch(console.base + path, headers=headers, method="POST")
        assert reply.status == 405, path
        assert reply.headers["Allow"] == "GET, HEAD", path
    assert open_cursors(console.client) == before


def test_the_change_stream_page_keeps_what_its_address_says(console: Server) -> None:
    def initial(text: str) -> Any:
        found = re.search(r"data-initial='([^']*)'", text)
        assert found, text
        return json.loads(html.unescape(found.group(1)))

    plain = page(console, "/changestream")
    assert plain.status == 200
    assert "<h1>Change stream</h1>" in plain.text
    assert "new EventSource(`/events/changes/${this.scope}" in plain.text
    assert "WebSocket" not in plain.text
    assert initial(plain.text)["watch"] is False

    hostile = "'></script><script>alert(1)</script>"
    asked = page(
        console,
        "/changestream?"
        + urllib.parse.urlencode(
            {"scope": "coll", "db": hostile, "coll": "orders", "pipeline": '[{"$match": {}}]'}
        ),
    )
    assert asked.status == 200
    assert "<script>alert(1)" not in asked.text
    said = initial(asked.text)
    assert (said["scope"], said["watch"], said["db"], said["coll"]) == (
        "coll",
        True,
        hostile,
        "orders",
    )
    assert said["pipeline"] == '[{"$match": {}}]'


def test_under_auth_a_feed_is_its_sessions_users_and_ends_with_the_session(
    secured: Server,
) -> None:
    assert secured.base and secured.token
    with pymongo.MongoClient(
        f"mongodb://root:root-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
    ) as root:
        before = open_cursors(root)
        # The token alone opens no feed.
        for path in ("/events/metrics", "/events/changes/coll?db=shop&coll=orders"):
            reply = fetch(secured.base + path, headers=token_cookie(secured))
            assert (reply.status, reply.headers["Location"]) == (303, "/login"), path
            assert fetch(secured.base + path).status == 401, path

        reader = log_in(secured, "reader", "reader-pw")
        # What `reader` may not see is refused by the server, as it refuses
        # the same user over the wire.
        with pymongo.MongoClient(
            f"mongodb://reader:reader-pw@{secured.address}/", serverSelectionTimeoutMS=10_000
        ) as as_reader:
            stream = [{"$changeStream": {}}]
            for path, by_driver in (
                (
                    "/events/changes/coll?db=ledger&coll=entries",
                    lambda: as_reader["ledger"].command(
                        {"aggregate": "entries", "pipeline": stream, "cursor": {}}
                    ),
                ),
                ("/events/metrics", lambda: as_reader.admin.command({"serverStatus": 1})),
            ):
                refusal = server_says(by_driver)
                assert refusal.startswith("not authorized on "), refusal
                with feed(secured, path, reader) as events:
                    told = events.named("failed")["message"]
                    # (The command a driver sends carries its own extras.)
                    assert told.split(" { ")[0] == refusal.split(" { ")[0], path
                    assert events.next() is None, path
        assert open_cursors(root) == before

        # What it may see, it sees: a write to `shop` by someone else.
        with feed(secured, "/events/changes/coll?db=shop&coll=orders", reader) as events:
            assert events.named("watching")["namespace"] == "shop.orders"
            root["shop"]["orders"].insert_one({"_id": "seen by the reader"})
            assert events.named("change")["documentKey"] == {"_id": "seen by the reader"}
            # The feed waits on a connection of its own: the session's pages
            # are answered meanwhile.
            started = time.monotonic()
            assert fetch(secured.base + "/db/shop/orders", headers=reader).status == 200
            assert time.monotonic() - started < 5
        root["shop"]["orders"].delete_one({"_id": "seen by the reader"})
        wait_for_cursors(root, before)

        # Logging out ends the session's feeds: each says so and is closed
        # by the server, and its cursor is killed.
        session = log_in(secured, "root", "root-pw")
        with (
            feed(secured, "/events/changes/cluster", session) as changes,
            feed(secured, "/events/metrics", session) as figures,
        ):
            assert changes.named("watching")["scope"] == "cluster"
            assert figures.named("tick")["uptime"] >= 0
            assert open_cursors(root) == before + 1
            out = fetch(
                secured.base + "/logout", headers=session, form={"admin_token": secured.token}
            )
            assert out.status == 303
            ended = {"reason": "The session ended. Log in again to go on."}
            assert changes.named("ended") == ended
            assert changes.next() is None
            event = figures.next()
            while event is not None and event[0] == "tick":  # one sent meanwhile
                event = figures.next()
            assert event == ("ended", ended)
            assert figures.next() is None
            wait_for_cursors(root, before)
        reply = fetch(secured.base + "/events/metrics", headers=session)
        assert reply.status == 303


def test_a_server_stops_cleanly_with_feeds_open(tmp_path: pathlib.Path) -> None:
    """`server` fails the test if the stop is not clean or takes too long: a
    feed someone left open must not be what keeps a server from stopping."""
    with contextlib.ExitStack() as held:
        with server(tmp_path / "store", console=True) as srv:
            changes = held.enter_context(feed(srv, "/events/changes/cluster"))
            figures = held.enter_context(feed(srv, "/events/metrics"))
            assert changes.named("watching")["namespace"] == "<cluster>"
            assert figures.named("tick")["uptime"] >= 0
            assert open_cursors(srv.client) == 1
            started = time.monotonic()
        took = time.monotonic() - started
        # Each stream was closed by the server as it stopped.
        assert changes.next() is None
        event = figures.next()
        while event is not None:
            assert event[0] == "tick", event
            event = figures.next()
    assert took < 30, f"the stop took {took:.1f}s"


# --- slices 6 and 7: operations, users and roles ----------------------------
#
# What each page shows is compared with what the server answers a driver
# that runs the same command, and each change is read back with pymongo.

#: What the console's own connections call themselves (`APP_NAME`).
CONSOLE_APP = "SecantusDB admin console"
OWN_OPERATION = "One of the admin console's own connections"
OWN_CURSOR = "A change stream the admin console is showing"
OPERATIONS_AND_USERS = (
    "/connections",
    "/cursors",
    "/logs",
    "/oplog",
    "/profiler",
    "/users",
    "/roles",
)


def raw_rows(text: str) -> list[str]:
    """The rows of a page's (or a fragment's) table body, as markup."""
    body = text.split("<tbody", 1)[1].split("</tbody>", 1)[0]
    return re.findall(r"<tr>(.*?)</tr>", body, flags=re.DOTALL)


def shown(markup: str) -> str:
    """Markup as a reader sees it: its text, on one line."""
    return re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", " ", markup))).strip()


def until(what: str, done: Any, seconds: float = 15) -> Any:
    """Ask `done` until it answers something, and that answer."""
    deadline = time.monotonic() + seconds
    while True:
        answer = done()
        if answer:
            return answer
        assert time.monotonic() < deadline, f"timed out waiting for {what}"
        time.sleep(0.05)


def test_the_operations_and_users_pages_are_served_and_linked(console: Server) -> None:
    chrome = page(console, "/server").text
    for path in OPERATIONS_AND_USERS:
        assert f'href="{path}"' in chrome, path
        reply = page(console, path)
        assert reply.status == 200, (path, error_of(reply))
        assert '<aside class="sidebar">' in reply.text, path
        assert error_of(reply) == [], path
    # The fragments that fetch themselves again.
    for path in ("/connections/_rows", "/cursors/_rows", "/logs/_lines", "/oplog/_rows"):
        reply = htmx(console, path)
        assert reply.status == 200, path
        assert "<aside" not in reply.text and f'hx-get="{path}' in reply.text, path


class Waiting:
    """A client of its own, blocked in a change stream's `getMore`: an
    operation that runs until something ends it."""

    def __init__(self, srv: Server, db: str, coll: str, app: str) -> None:
        self.client = pymongo.MongoClient(
            f"mongodb://{srv.address}/", appname=app, serverSelectionTimeoutMS=10_000
        )
        self.outcome: list[Any] = []
        self.opened = threading.Event()
        self.thread = threading.Thread(target=self._wait, args=(db, coll), daemon=True)
        self.thread.start()
        assert self.opened.wait(20), "the change stream did not open"

    def _wait(self, db: str, coll: str) -> None:
        try:
            with self.client[db][coll].watch(max_await_time_ms=120_000) as stream:
                self.opened.set()
                self.outcome.append(stream.try_next())
        except Exception as error:  # noqa: BLE001 - the outcome is what is asserted
            self.outcome.append(error)
        finally:
            self.opened.set()

    def ended(self, seconds: float) -> bool:
        self.thread.join(seconds)
        return not self.thread.is_alive()

    def close(self) -> None:
        self.client.close()
        self.thread.join(20)


def test_the_connections_page_shows_what_runs_and_a_kill_ends_it(console: Server) -> None:
    app = "ops-probe <b>bold</b> & 'quoted'"
    console.client["ops"]["waited"].insert_one({"_id": 1})
    waiting = Waiting(console, "ops", "waited", app)
    try:

        def its_row() -> str | None:
            rows = raw_rows(htmx(console, "/connections/_rows").text)
            return next(
                (row for row in rows if app in shown(row) and "getMore" in shown(row)), None
            )

        row = until("the waiting getMore on the page", its_row)
        # What a client calls itself is text.
        assert "<b>bold</b>" not in row
        assert app in shown(row)
        assert "getMore" in shown(row) and "ops.waited" in shown(row)
        assert OWN_OPERATION not in row
        # The client's connections that run nothing are listed as well, as
        # idle, with no operation to kill.
        idle = [
            other
            for other in raw_rows(htmx(console, "/connections/_rows").text)
            if app in shown(other) and "getMore" not in shown(other)
        ]
        assert idle, "the client's idle connections are not on the page"
        for other in idle:
            assert "idle" in shown(other) and "kill-confirm" not in other, other
        opid = int(re.search(r'hx-get="/connections/(\d+)/kill-confirm"', row).group(1))  # type: ignore[union-attr]
        # It is the operation the server lists for a driver, by that id.
        listed = console.client.admin.command({"currentOp": 1, "$all": True})["inprog"]
        mine = [op for op in listed if op.get("opid") == opid]
        assert len(mine) == 1 and mine[0]["appName"] == app, listed
        assert "client" in mine[0]

        # The page's own command is on the list, marked as the console's.
        whole = page(console, "/connections")
        assert whole.status == 200
        own = [row for row in raw_rows(whole.text) if OWN_OPERATION in row]
        assert any("currentOp" in shown(row) for row in own), whole.text
        # Its other connections are idle ones, and nothing else.
        assert all("currentOp" in shown(row) or "idle" in shown(row) for row in own), whole.text
        assert 'hx-trigger="every 5s, connections-changed from:body"' in whole.text

        modal = htmx(console, f"/connections/{opid}/kill-confirm")
        assert modal.status == 200
        assert f'data-confirm="{opid}"' in modal.text
        assert "<b>bold</b>" not in modal.text
        assert "own operations" not in modal.text
        assert not waiting.ended(0.2), waiting.outcome
        killed = htmx(console, f"/connections/{opid}", method="DELETE")
        assert killed.status == 200, error_of(killed)
        assert killed.text == ""
        assert killed.headers["HX-Trigger"] == "connections-changed"
        # The client is told, as mongod tells one whose operation was killed.
        assert waiting.ended(20), "killOp did not end the waiting getMore"
        (outcome,) = waiting.outcome
        assert isinstance(outcome, pymongo.errors.OperationFailure), outcome
        assert outcome.code == 11601, outcome.details
        assert until("the operation off the page", lambda: its_row() is None)
    finally:
        waiting.close()

    # An operation that is over, or never was: the server answers the same
    # (as mongod does), and so does the page.
    gone = htmx(console, f"/connections/{opid}/kill-confirm")
    assert gone.status == 200 and "no longer running" in gone.text
    assert htmx(console, f"/connections/{opid}", method="DELETE").status == 200
    for bad in ("abc", "1.5", "-"):
        assert htmx(console, f"/connections/{bad}", method="DELETE").status == 404, bad


def test_a_cursor_is_listed_and_killed(console: Server) -> None:
    coll = console.client["ops"][HOSTILE]
    coll.insert_many([{"_id": i} for i in range(10)])
    plain = console.client["shop"]["orders"].find(batch_size=2)
    hostile = coll.find(batch_size=2)
    try:
        assert plain.next()["_id"] == 1 and hostile.next()["_id"] == 0
        listing = page(console, "/cursors")
        assert listing.status == 200
        assert "<script>alert('c')" not in listing.text
        rows = {
            int(re.search(r"<code>(\d+)</code>", row).group(1)): row  # type: ignore[union-attr]
            for row in raw_rows(listing.text)
        }
        assert plain.cursor_id in rows and hostile.cursor_id in rows, rows
        assert "shop.orders" in shown(rows[plain.cursor_id])
        assert "find" in shown(rows[plain.cursor_id])
        assert f"ops.{HOSTILE}" in shown(rows[hostile.cursor_id])
        assert OWN_CURSOR not in rows[plain.cursor_id]
        # What the server lists for a driver, cursor for cursor.
        listed = console.client.admin.aggregate(
            [{"$currentOp": {"allUsers": True, "idleCursors": True}}]
        )
        ids = {op["cursor"]["cursorId"] for op in listed if "cursor" in op}
        assert {plain.cursor_id, hostile.cursor_id} <= ids
        assert set(rows) <= ids | set(rows)

        # The hostile namespace's cursor: its address holds the name
        # encoded, the modal holds it as text, and the kill kills it.
        link = html.unescape(
            re.search(
                r'hx-get="(/cursors/\d+/kill-confirm\?ns=[^"]+)"', rows[hostile.cursor_id]
            ).group(1)  # type: ignore[union-attr]
        )
        assert not set(link) & set("<>'\" "), link
        modal = htmx(console, link)
        assert modal.status == 200
        assert "<script>alert('c')" not in modal.text
        confirm = re.search(r'data-confirm="([^"]*)"', modal.text)
        assert confirm and html.unescape(confirm.group(1)) == f"ops.{HOSTILE}"
        assert 'x-bind:disabled="confirm !== $root.dataset.confirm"' in modal.text
        delete = html.unescape(re.search(r'hx-delete="([^"]+)"', modal.text).group(1))  # type: ignore[union-attr]
        killed = htmx(console, delete, method="DELETE")
        assert killed.status == 200, error_of(killed)
        assert killed.headers["HX-Trigger"] == "cursors-changed"
        with pytest.raises(pymongo.errors.CursorNotFound):
            list(hostile)
        # The other cursor is as it was.
        assert plain.next()["_id"] == 2
        after = htmx(console, "/cursors/_rows").text
        assert f"<code>{hostile.cursor_id}</code>" not in after
        assert f"<code>{plain.cursor_id}</code>" in after
        # Killed already: nothing was killed, and that is said.
        again = htmx(console, delete, method="DELETE")
        assert again.status == 404
        assert again.headers["HX-Retarget"] == "#modal"
        assert "it was closed already" in again.text
        assert htmx(console, f"/cursors/{plain.cursor_id}", method="DELETE").status == 400
        assert htmx(console, "/cursors/abc?ns=shop.orders", method="DELETE").status == 404
        assert plain.next()["_id"] == 3
    finally:
        plain.close()
        hostile.close()


def _read_to_the_end(events: Events) -> list[tuple[str, Any]]:
    seen = []
    while (event := events.next()) is not None:
        seen.append(event)
    return seen


def test_killing_the_consoles_own_feed_ends_that_feed_and_nothing_else(console: Server) -> None:
    console.client["ops"]["fed"].insert_one({"_id": 0})
    before = open_cursors(console.client)
    with feed(console, "/events/changes/coll?db=ops&coll=fed") as events:
        assert events.named("watching")["namespace"] == "ops.fed"
        # The feed's cursor is on the cursors page, marked as the console's.
        listing = page(console, "/cursors")
        own = [row for row in raw_rows(listing.text) if OWN_CURSOR in row]
        assert len(own) == 1, listing.text
        assert "ops.fed" in shown(own[0]) and "aggregate" in shown(own[0])
        assert "tailable" in shown(own[0]) and "awaitData" in shown(own[0])
        link = html.unescape(
            re.search(r'hx-get="(/cursors/\d+/kill-confirm\?ns=[^"]+)"', own[0]).group(1)  # type: ignore[union-attr]
        )
        modal = htmx(console, link)
        assert "ends that live feed" in shown(modal.text)
        delete = html.unescape(re.search(r'hx-delete="([^"]+)"', modal.text).group(1))  # type: ignore[union-attr]
        killed = htmx(console, delete, method="DELETE")
        assert killed.status == 200, error_of(killed)
        # The feed says so, in the server's words, and ends.
        ended = _read_to_the_end(events)
        assert [name for name, _ in ended] == ["failed"], ended
        # Killed as it waited, which it does all but a moment of the time, or
        # between two waits.
        message = ended[0][1]["message"]
        assert "operation was interrupted" in message or "not found" in message, ended
    wait_for_cursors(console.client, before)
    # The console is none the worse: its pages, and a new feed.
    assert page(console, "/").status == 200
    assert OWN_CURSOR not in htmx(console, "/cursors/_rows").text
    with feed(console, "/events/changes/coll?db=ops&coll=fed") as events:
        events.named("watching")
        console.client["ops"]["fed"].insert_one({"_id": 1})
        assert events.named("change")["operationType"] == "insert"
    wait_for_cursors(console.client, before)


def test_killing_the_consoles_own_operation_does_not_wedge_the_console(console: Server) -> None:
    before = open_cursors(console.client)
    # The command a page ran is over by the time anyone can kill it: the
    # server answers as for any operation that is not there.
    whole = page(console, "/connections")
    own = [row for row in raw_rows(whole.text) if OWN_OPERATION in row]
    opid = int(re.search(r'hx-get="/connections/(\d+)/kill-confirm"', own[0]).group(1))  # type: ignore[union-attr]
    modal = htmx(console, f"/connections/{opid}/kill-confirm")
    assert modal.status == 200 and f'data-confirm="{opid}"' in modal.text
    assert htmx(console, f"/connections/{opid}", method="DELETE").status == 200
    assert page(console, "/connections").status == 200

    # A feed's `getMore` is an operation for as long as it waits, a tenth
    # of a second at a time: each one on the page is killed until one kill
    # lands. The feed then says what the server answered it: that the
    # `getMore` was interrupted, or, when the kill landed as one ended,
    # that the next one found its cursor gone.
    with feed(console, "/events/changes/coll?db=ops&coll=fed") as events:
        events.named("watching")
        ended: list[tuple[str, Any]] = []
        reader = threading.Thread(
            target=lambda: ended.extend(_read_to_the_end(events)), daemon=True
        )
        reader.start()
        kills = 0
        deadline = time.monotonic() + 60
        while reader.is_alive():
            assert time.monotonic() < deadline, f"no kill landed in {kills}"
            rows = raw_rows(htmx(console, "/connections/_rows").text)
            for row in rows:
                if OWN_OPERATION in row and "getMore" in shown(row):
                    found = re.search(r'hx-get="/connections/(\d+)/kill-confirm"', row)
                    assert found, row
                    reply = htmx(console, f"/connections/{found.group(1)}", method="DELETE")
                    assert reply.status == 200, error_of(reply)
                    kills += 1
            reader.join(0.01)
        assert [name for name, _ in ended] == ["failed"], ended
        message = ended[0][1]["message"]
        assert "interrupted" in message or re.fullmatch(r"cursor id \d+ not found", message), ended
    wait_for_cursors(console.client, before)
    for path in ("/", "/connections", "/cursors"):
        assert page(console, path).status == 200, path
    with feed(console, "/events/metrics") as events:
        assert events.next() is not None


def test_the_log_page_shows_the_servers_log_newest_first_as_text(console: Server) -> None:
    client = console.client
    markup = "<script>alert('log')</script>"
    client["ops"]["marker-one"].insert_one({"_id": 1})
    client["ops"]["marker-two"].insert_one({"_id": 1})
    was = client["ops"].command("profile", 0, slowms=0)
    try:
        # With no threshold every operation is a line of the log.
        assert client["ops"]["marker-one"].find_one({"note": markup}) is None
        assert client["ops"]["marker-two"].find_one({"note": "second"}) is None
    finally:
        client["ops"].command("profile", 0, slowms=was["slowms"])
    kept = client.admin.command("getLog", "global")
    assert any("marker-one" in line and markup in line for line in kept["log"]), kept["log"][-5:]

    reply = page(console, "/logs")
    assert reply.status == 200
    assert markup not in reply.text
    assert markup in html.unescape(reply.text)
    assert reply.text.index("marker-two") < reply.text.index("marker-one")
    total = re.search(r'<span id="log-total">(\d+)</span>', reply.text)
    assert total and int(total.group(1)) >= kept["totalLinesWritten"]
    # Each line is a line of the server's, whole.
    lines = html.unescape(reply.text.split('<pre class="doc-body">', 1)[1].split("</pre>", 1)[0])
    first = next(line for line in lines.splitlines() if "marker-one" in line and markup in line)
    assert first + "\n" in kept["log"]
    assert json.loads(first)["attr"]["ns"] == "ops.marker-one"
    assert not [c for c in reply.text if ord(c) < 32 and c not in "\n\t"]
    assert 'hx-get="/logs/_lines"' in reply.text and 'hx-trigger="every 2s"' in reply.text
    again = htmx(console, "/logs/_lines")
    assert again.status == 200 and "marker-one" in again.text


def test_the_oplog_page_shows_the_oplog_with_its_filters(console: Server) -> None:
    client = console.client
    db = client["opl"]
    # One at a time: a batch of inserts is one `applyOps` entry, as on mongod.
    for i in range(3):
        db["entries"].insert_one({"_id": i, "big": 2**40, "note": "<b>o</b>"})
    db["entries"].update_one({"_id": 1}, {"$set": {"note": "changed"}})
    db["entries"].delete_one({"_id": 2})
    db["a.b"].insert_one({"_id": 1})
    db["aXb"].insert_one({"_id": 1})
    oplog = client["local"]["oplog.rs"]
    cursors = open_cursors(client)

    def ops(text: str) -> list[tuple[str, str]]:
        return [
            (
                re.search(r'<span class="badge"[^>]*>(\w)</span>', row).group(1),  # type: ignore[union-attr]
                shown(row.split("</td>")[3]),
            )
            for row in raw_rows(text)
        ]

    def wanted(filter: dict[str, Any], limit: int = 50) -> list[tuple[str, str]]:
        found = oplog.find(filter).sort("$natural", -1).limit(limit)
        return [(entry["op"], entry["ns"] or "—") for entry in found]

    reply = page(console, "/oplog?ns=opl.entries")
    assert reply.status == 200, error_of(reply)
    here = {"ns": {"$regex": re.escape("opl.entries")}}
    assert ops(reply.text) == wanted(here)
    assert [op for op, _ in ops(reply.text)] == ["d", "u", "i", "i", "i"]
    # Each entry whole, as canonical Extended JSON, as text.
    assert "<b>o</b>" not in reply.text
    entry = json.loads(
        html.unescape(
            re.findall(r'<pre class="doc-body">(.*?)</pre>', reply.text, flags=re.DOTALL)[-1]
        )
    )
    assert entry["op"] == "i" and entry["o"] == {
        "_id": {"$numberInt": "0"},
        "big": {"$numberLong": str(2**40)},
        "note": "<b>o</b>",
    }
    assert set(entry["ts"]) == {"$timestamp"}
    assert 'hx-get="/oplog/_rows?limit=50&amp;ns=opl.entries"' in reply.text

    # The kinds of entry, the window, and both in the table's own fetch.
    deletes = page(console, "/oplog?ns=opl.entries&op=d&op=u&limit=1")
    assert (
        ops(deletes.text)
        == wanted({**here, "op": {"$in": ["d", "u"]}}, 1)
        == [("d", "opl.entries")]
    )
    rows = htmx(console, "/oplog/_rows?ns=opl.entries&op=i")
    assert rows.status == 200
    assert [op for op, _ in ops(rows.text)] == ["i", "i", "i"]
    # What is typed is the text to find, not a pattern: a dot is a dot,
    # and `$` is a dollar.
    dotted = page(console, "/oplog?ns=a.b")
    assert {ns for _, ns in ops(dotted.text)} == {"opl.a.b"}
    commands = page(console, "/oplog?ns=opl.%24cmd")
    assert ops(commands.text) == wanted({"ns": "opl.$cmd"})
    assert ops(commands.text) and {op for op, _ in ops(commands.text)} == {"c"}
    assert "No oplog entries match." in page(console, "/oplog?ns=no.such.namespace").text
    # The whole oplog, newest first, within the window.
    assert ops(page(console, "/oplog?limit=7").text) == wanted({}, 7)
    hostile = page(console, "/oplog?ns=" + urllib.parse.quote('"><img src=x>'))
    assert hostile.status == 200 and "<img src=x>" not in hostile.text
    # Read with a `find` that is read to its end: nothing is left open.
    assert open_cursors(client) == cursors


def test_the_profiler_page_sets_the_level_and_lists_what_was_profiled(console: Server) -> None:
    client = console.client
    db = client["prof"]
    db["things"].insert_one({"_id": 1})
    start = db.command("profile", -1)
    assert start["was"] == 0

    first = page(console, "/profiler?db=prof")
    assert first.status == 200
    assert '<option value="0" selected>' in first.text
    assert f'name="slowms" inputmode="numeric" value="{start["slowms"]}"' in first.text
    assert "Profiling is off for this database" in first.text

    assert (
        notice_of(
            console,
            post_form(
                console, "/profiler?db=prof", {"level": "2", "slowms": "", "sample_rate": ""}
            ),
        )
        == "Profiling level of prof set to 2."
    )
    now = db.command("profile", -1)
    assert (now["was"], now["slowms"], now["sampleRate"]) == (
        2,
        start["slowms"],
        start["sampleRate"],
    )
    # The level is this database's.
    assert client["shop"].command("profile", -1)["was"] == 0
    try:
        markup = "<img src=x onerror=alert(1)>"
        assert db["things"].find_one({"note": markup}) is None
        with pytest.raises(pymongo.errors.OperationFailure):
            db["things"].find_one({"$nope": 1})
        entries = list(db["system.profile"].find().sort("$natural", -1).limit(50))
        assert entries and any(entry.get("ok") == 0 for entry in entries), entries
        listed = page(console, "/profiler?db=prof")
        assert listed.status == 200
        assert '<option value="2" selected>' in listed.text
        assert markup not in listed.text
        rows = raw_rows(listed.text)
        # The rows are the entries, newest first, as they were when the
        # page read them: whatever was profiled since is ahead of them.
        on_page = [(shown(row.split("</td>")[1]), shown(row.split("</td>")[2])) for row in rows]
        since = [
            (entry["op"], entry["ns"]) for entry in db["system.profile"].find().sort("$natural", -1)
        ]
        assert on_page and any(
            since[skip : skip + len(on_page)] == on_page for skip in range(len(since))
        ), (on_page, since)
        failed = [row for row in rows if "badge-error" in row]
        assert failed and "$nope" in html.unescape(failed[-1])
        assert "unknown top level operator: $nope" in html.unescape(failed[-1])
        whole = json.loads(
            html.unescape(
                re.findall(r'<pre class="doc-body">(.*?)</pre>', rows[-1], flags=re.DOTALL)[0]
            )
        )
        assert whole["ns"].startswith("prof.") and set(whole["ts"]) == {"$date"}

        # The threshold and the rate are the server's, whichever database
        # they were set through.
        set_both = post_form(
            console, "/profiler?db=prof", {"level": "1", "slowms": "7", "sample_rate": "0.5"}
        )
        assert set_both.status == 303, error_of(set_both)
        other = client["shop"].command("profile", -1)
        assert (other["was"], other["slowms"], other["sampleRate"]) == (0, 7, 0.5)
        assert db.command("profile", -1)["was"] == 1

        # Refused by the server, in its words; mistyped, said by the page.
        refused = post_form(console, "/profiler?db=prof", {"level": "1", "sample_rate": "2"})
        assert refused.status == 400
        assert error_of(refused) == [server_says(lambda: db.command("profile", 1, sampleRate=2.0))]
        assert 'inputmode="decimal" value="2"' in refused.text
        mistyped = post_form(console, "/profiler?db=prof", {"level": "9", "slowms": "soon"})
        assert mistyped.status == 400
        assert error_of(mistyped) == [
            "Level must be 0, 1 or 2.",
            "slowms must be a whole number of milliseconds.",
        ]
        assert db.command("profile", -1)["was"] == 1
    finally:
        db.command("profile", 0, slowms=start["slowms"], sampleRate=start["sampleRate"])
    off = db.command("profile", -1)
    assert (off["was"], off["slowms"], off["sampleRate"]) == (
        0,
        start["slowms"],
        start["sampleRate"],
    )


PASSWORDS = ("s3cret-Pw!first", "s3cret-Pw!second", "s3cret-Pw!third", "s3cret-Pw!fourth")


def no_password(what: str, reply: Reply) -> Reply:
    """`reply`, which must hold none of the passwords: not in its body and
    not in a header."""
    for password in PASSWORDS:
        assert password not in reply.text, (what, password)
        assert password not in str(reply.headers), (what, password)
        assert urllib.parse.quote(password) not in str(reply.headers), (what, password)
    return reply


def role_boxes(text: str) -> dict[str, tuple[str, bool]]:
    """A form's role boxes: label -> (the value it posts, whether ticked)."""
    boxes = {}
    for one in text.split('type="checkbox"')[1:]:
        one = one.split("</label>", 1)[0]
        label = html.unescape(re.search(r"<code>(.*?)</code>", one).group(1))  # type: ignore[union-attr]
        value = html.unescape(re.search(r'value="([^"]*)"', one).group(1))  # type: ignore[union-attr]
        boxes[label] = (value, "checked" in one)
    return boxes


def post_fields(srv: Server, path: str, fields: list[tuple[str, str]], **kwargs: Any) -> Reply:
    """A form with a field that repeats (the role boxes), as htmx posts it."""
    assert srv.base and srv.token
    headers = {
        **(kwargs.get("session") or {}),
        "X-Admin-Token": srv.token,
        "HX-Request": "true",
        "Origin": "null",
        "Sec-Fetch-Site": "same-origin",
        "Content-Type": "application/x-www-form-urlencoded",
    }
    request = urllib.request.Request(
        srv.base + path,
        data=urllib.parse.urlencode(fields).encode("ascii"),
        headers=headers,
        method="POST",
    )
    try:
        with _OPENER.open(request, timeout=30) as reply:
            return Reply(reply.status, reply.headers, reply.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        return Reply(error.code, error.headers, error.read().decode("utf-8"))


def roles_of(client: Any, db: str, user: str) -> list[tuple[str, str]]:
    (found,) = client[db].command("usersInfo", {"user": user, "db": db})["users"]
    return sorted((role["role"], role["db"]) for role in found["roles"])


def can_log_in(srv: Server, db: str, user: str, password: str) -> bool:
    """Whether the server takes `password` for `user`: its own SCRAM."""
    quoted = urllib.parse.quote(user, safe=""), urllib.parse.quote(password, safe="")
    uri = f"mongodb://{quoted[0]}:{quoted[1]}@{srv.address}/?authSource={db}"
    with pymongo.MongoClient(uri, serverSelectionTimeoutMS=10_000) as client:
        try:
            client.admin.command("ping")
        except pymongo.errors.OperationFailure as refused:
            assert refused.code == 18, refused.details
            return False
        return True


def test_users_are_created_changed_and_dropped(console: Server) -> None:
    """On a server without access control, where the server lets any client
    manage users: each change is the command a driver would run."""
    client = console.client
    name = "ann <b>&</b> 'co' \"x\"/.."
    history = client["local"][HISTORY].count_documents({})
    replies: list[Reply] = []

    first = page(console, "/users?db=accts")
    assert first.status == 200
    assert 'id="auth-off"' in first.text and "Access control is off" in first.text
    assert "No users on this database." in first.text
    assert (
        '<input type="password" name="password" required autocomplete="new-password" />'
        in first.text
    )
    # The roles offered are the ones the server lists for the database.
    listed = client["accts"].command("rolesInfo", 1, showBuiltinRoles=True)["roles"]
    boxes = role_boxes(first.text)
    assert list(boxes) == sorted(role["role"] for role in listed)
    assert not any(ticked for _, ticked in boxes.values())

    created = post_form(
        console,
        "/users?db=accts",
        {
            "username": name,
            "password": PASSWORDS[0],
            "roles": boxes["read"][0],
            "more_roles": '[{"role": "readWrite", "db": "shop"}]',
        },
    )
    replies.append(created)
    assert created.status == 303, error_of(created)
    assert created.headers["Location"].startswith("/users?db=accts&notice=")
    assert notice_of(console, created) == f"Created user {name}."
    assert roles_of(client, "accts", name) == [("read", "accts"), ("readWrite", "shop")]
    assert can_log_in(console, "accts", name, PASSWORDS[0])
    assert not can_log_in(console, "accts", name, PASSWORDS[1])

    # The user on the page: a name that is markup is text, and its
    # addresses hold it as one encoded segment.
    listing = page(console, "/users?db=accts")
    replies.append(listing)
    assert "<b>&</b>" not in listing.text
    (row,) = raw_rows(listing.text)
    assert shown(row).startswith(name)
    assert "read@accts" in shown(row) and "readWrite@shop" in shown(row)
    links = [html.unescape(link) for link in re.findall(r'hx-get="([^"]+)"', row)]
    prefix = links[0].removesuffix("/password")
    assert links == [prefix + "/password", prefix + "/roles", prefix + "/drop-confirm"]
    assert urllib.parse.unquote(prefix) == f"/users/accts/{name}"
    assert prefix.count("/") == 3 and not set(prefix) & set("<>'\" &"), prefix

    # A create the server refuses: its words, the name again, no password.
    again = post_form(console, "/users?db=accts", {"username": name, "password": PASSWORDS[1]})
    replies.append(again)
    assert again.status == 400
    assert error_of(again) == [
        server_says(lambda: client["accts"].command("createUser", name, pwd="x", roles=[]))
    ]
    kept = re.search(r'name="username" value="([^"]*)"', again.text)
    assert kept and html.unescape(kept.group(1)) == name
    assert again.text.count('type="password"') == 1
    assert not can_log_in(console, "accts", name, PASSWORDS[1])
    unknown = post_form(
        console,
        "/users?db=accts",
        {"username": "bob", "password": PASSWORDS[1], "more_roles": '["no-such-role"]'},
    )
    replies.append(unknown)
    assert unknown.status == 400
    assert error_of(unknown) == [
        server_says(
            lambda: client["accts"].command("createUser", "bob", pwd="x", roles=["no-such-role"])
        )
    ]
    for fields in (
        {"username": "", "password": PASSWORDS[1]},
        {"username": "bob", "password": ""},
        {"username": "bob", "password": PASSWORDS[1], "more_roles": "{}"},
    ):
        refused = post_form(console, "/users?db=accts", fields)
        replies.append(refused)
        assert refused.status == 400, fields
    assert [user["user"] for user in client["accts"].command("usersInfo", 1)["users"]] == [name]

    # The password, changed in its modal.
    modal = htmx(console, prefix + "/password")
    replies.append(modal)
    assert modal.status == 200
    assert modal.text.count('type="password"') == 2
    assert modal.text.count('autocomplete="new-password"') == 2
    assert " value=" not in modal.text
    mismatch = htmx(
        console, prefix + "/password", form={"password": PASSWORDS[1], "confirm": PASSWORDS[2]}
    )
    replies.append(mismatch)
    assert mismatch.status == 400 and error_of(mismatch) == ["Passwords do not match."]
    assert " value=" not in mismatch.text
    assert can_log_in(console, "accts", name, PASSWORDS[0])
    changed = htmx(
        console, prefix + "/password", form={"password": PASSWORDS[1], "confirm": PASSWORDS[1]}
    )
    replies.append(changed)
    assert changed.status == 200 and changed.text == "", error_of(changed)
    assert changed.headers["HX-Trigger"] == "user-changed"
    assert can_log_in(console, "accts", name, PASSWORDS[1])
    assert not can_log_in(console, "accts", name, PASSWORDS[0])
    assert roles_of(client, "accts", name) == [("read", "accts"), ("readWrite", "shop")]
    missing = htmx(
        console,
        "/users/accts/nobody/password",
        form={"password": PASSWORDS[2], "confirm": PASSWORDS[2]},
    )
    replies.append(missing)
    assert missing.status == 400
    assert error_of(missing) == [
        server_says(lambda: client["accts"].command("updateUser", "nobody", pwd="x"))
    ]

    # The roles, replaced by the ones ticked: one command.
    modal = htmx(console, prefix + "/roles")
    assert modal.status == 200
    boxes = role_boxes(modal.text)
    assert {label for label, (_, ticked) in boxes.items() if ticked} == {
        "read@accts",
        "readWrite@shop",
    }
    assert "root@admin" in boxes and "dbOwner@accts" in boxes
    applied = post_fields(
        console,
        prefix + "/roles",
        [
            ("roles", boxes["dbOwner@accts"][0]),
            ("roles", boxes["readWrite@shop"][0]),
            ("more_roles", '[{"role": "read", "db": "ledger"}]'),
        ],
    )
    assert applied.status == 200, error_of(applied)
    assert applied.headers["HX-Redirect"] == "/users?db=accts"
    assert roles_of(client, "accts", name) == [
        ("dbOwner", "accts"),
        ("read", "ledger"),
        ("readWrite", "shop"),
    ]
    refused = post_fields(console, prefix + "/roles", [("more_roles", '["no-such-role"]')])
    assert refused.status == 400
    assert error_of(refused) == [
        server_says(lambda: client["accts"].command("updateUser", name, roles=["no-such-role"]))
    ]
    assert len(roles_of(client, "accts", name)) == 3
    assert can_log_in(console, "accts", name, PASSWORDS[1])
    assert htmx(console, "/users/accts/nobody/roles").status == 404

    # Dropped, after its name is typed.
    modal = htmx(console, prefix + "/drop-confirm")
    assert modal.status == 200
    assert "<b>&</b>" not in modal.text
    confirm = re.search(r'data-confirm="([^"]*)"', modal.text)
    assert confirm and html.unescape(confirm.group(1)) == name
    assert 'x-bind:disabled="confirm !== $root.dataset.confirm"' in modal.text
    dropped = htmx(console, prefix, method="DELETE")
    assert dropped.status == 200, error_of(dropped)
    assert dropped.headers["HX-Redirect"] == "/users?db=accts"
    assert client["accts"].command("usersInfo", 1)["users"] == []
    assert not can_log_in(console, "accts", name, PASSWORDS[1])
    again = htmx(console, prefix, method="DELETE")
    assert again.status == 400
    assert error_of(again) == [server_says(lambda: client["accts"].command("dropUser", name))]

    # No reply held a password, and none of this is a query to remember.
    for reply in replies:
        no_password("a users page", reply)
    assert client["local"][HISTORY].count_documents({}) == history


def test_roles_are_listed_created_changed_and_dropped(console: Server) -> None:
    client = console.client
    db = client["rolesdb"]
    name = "aud <i>&</i> 'it' \"x\"/.."

    def server_roles() -> dict[str, dict[str, Any]]:
        roles = db.command("rolesInfo", 1, showBuiltinRoles=True, showPrivileges=True)["roles"]
        return {role["role"]: role for role in roles}

    first = page(console, "/roles?db=rolesdb")
    assert first.status == 200
    listed = server_roles()
    rows = raw_rows(first.text)
    names = [html.unescape(re.search(r"<code>(.*?)</code>", row).group(1)) for row in rows]  # type: ignore[union-attr]
    assert names == sorted(listed)
    assert all("built-in" in shown(row) for row in rows)
    assert "hx-get" not in "".join(rows), "a built-in role has nothing to change it with"
    # What each allows is what the server says it allows.
    read = rows[names.index("read")]
    actions = [html.unescape(pill) for pill in re.findall(r'class="action-pill">([^<]*)<', read)]
    assert actions == [
        action for privilege in listed["read"]["privileges"] for action in privilege["actions"]
    ]
    assert "find" in actions

    privileges = [{"resource": {"db": "rolesdb", "collection": "c"}, "actions": ["find", "insert"]}]
    created = post_form(
        console,
        "/roles?db=rolesdb",
        {"name": name, "privileges": json.dumps(privileges), "roles": '["read"]'},
    )
    assert notice_of(console, created) == f"Created role {name}."
    made = server_roles()[name]
    assert made["isBuiltin"] is False
    assert made["privileges"] == privileges
    assert made["roles"] == [{"role": "read", "db": "rolesdb"}]

    listing = page(console, "/roles?db=rolesdb")
    assert "<i>&</i>" not in listing.text
    row = raw_rows(listing.text)[0]
    assert shown(row).startswith(name + " custom"), shown(row)
    assert "read@rolesdb" in shown(row)
    assert [html.unescape(pill) for pill in re.findall(r'class="action-pill">([^<]*)<', row)] == [
        "find",
        "insert",
    ]
    links = [html.unescape(link) for link in re.findall(r'hx-get="([^"]+)"', row)]
    prefix = links[0].removesuffix("/edit")
    assert links == [prefix + "/edit", prefix + "/drop-confirm"]
    assert urllib.parse.unquote(prefix) == f"/roles/rolesdb/{name}"
    assert prefix.count("/") == 3 and not set(prefix) & set("<>'\" &"), prefix

    # Refused by the server, in its words, with what was typed.
    for role_name, typed in ((name, '["read"]'), ("read", ""), ("other", '["no-such-role"]')):
        refused = post_form(console, "/roles?db=rolesdb", {"name": role_name, "roles": typed})
        assert refused.status == 400, role_name
        assert error_of(refused) == [
            server_says(
                lambda role_name=role_name, typed=typed: db.command(
                    "createRole", role_name, privileges=[], roles=json.loads(typed or "[]")
                )
            )
        ], role_name
        kept = re.search(r'name="name" value="([^"]*)"', refused.text)
        assert kept and html.unescape(kept.group(1)) == role_name
    mistyped = post_form(console, "/roles?db=rolesdb", {"name": "x", "privileges": "{}"})
    assert mistyped.status == 400
    assert error_of(mistyped) == ["Privileges must be a JSON array."]
    assert sorted(server_roles()) == sorted([*listed, name])

    # The editor holds the role's own privileges and roles; saving it as it
    # is changes nothing, and saving a change replaces them.
    editor_modal = htmx(console, prefix + "/edit")
    assert editor_modal.status == 200
    assert "<i>&</i>" not in editor_modal.text
    held = {
        field: html.unescape(text)
        for field, text in re.findall(
            r'<textarea name="(\w+)"[^>]*>(.*?)</textarea>', editor_modal.text, flags=re.DOTALL
        )
    }
    assert json.loads(held["privileges"]) == privileges
    assert json.loads(held["roles"]) == [{"role": "read", "db": "rolesdb"}]
    same = htmx(console, prefix, form=held)
    assert same.status == 200, error_of(same)
    assert same.headers["HX-Redirect"] == "/roles?db=rolesdb"
    assert server_roles()[name] == made
    changed = [{"resource": {"db": "rolesdb", "collection": ""}, "actions": ["find"]}]
    saved = htmx(console, prefix, form={"privileges": json.dumps(changed), "roles": "[]"})
    assert saved.status == 200, error_of(saved)
    after = server_roles()[name]
    assert after["privileges"] == changed and after["roles"] == []
    refused = htmx(console, prefix, form={"privileges": "[]", "roles": '["no-such-role"]'})
    assert refused.status == 400
    assert refused.headers["HX-Retarget"] == "#modal"
    assert error_of(refused) == [
        server_says(lambda: db.command("updateRole", name, privileges=[], roles=["no-such-role"]))
    ]
    assert '["no-such-role"]' in html.unescape(refused.text)
    assert server_roles()[name] == after
    assert htmx(console, "/roles/rolesdb/nobody/edit").status == 404

    # Dropped, after its name is typed; a built-in role is the server's.
    modal = htmx(console, prefix + "/drop-confirm")
    confirm = re.search(r'data-confirm="([^"]*)"', modal.text)
    assert confirm and html.unescape(confirm.group(1)) == name
    assert "<i>&</i>" not in modal.text
    dropped = htmx(console, prefix, method="DELETE")
    assert dropped.status == 200, error_of(dropped)
    assert dropped.headers["HX-Redirect"] == "/roles?db=rolesdb"
    assert sorted(server_roles()) == sorted(listed)
    for gone in (name, "read"):
        refused = htmx(
            console, "/roles/rolesdb/" + urllib.parse.quote(gone, safe=""), method="DELETE"
        )
        assert refused.status == 400, gone
        assert error_of(refused) == [server_says(lambda gone=gone: db.command("dropRole", gone))], (
            gone
        )


def _operations_write_requests() -> list[tuple[str, str, dict[str, str] | None]]:
    """The routes of slices 6 and 7 that change something."""
    return [
        ("DELETE", "/connections/1", None),
        ("DELETE", "/cursors/1?ns=works.refusals", None),
        ("POST", "/profiler?db=works", {"level": "2"}),
        ("POST", "/users?db=works", {"username": "forged", "password": PASSWORDS[3]}),
        (
            "POST",
            "/users/works/kept/password",
            {"password": PASSWORDS[3], "confirm": PASSWORDS[3]},
        ),
        ("POST", "/users/works/kept/roles", {"more_roles": '["dbOwner"]'}),
        ("DELETE", "/users/works/kept", None),
        ("POST", "/roles?db=works", {"name": "forged"}),
        ("POST", "/roles/works/keptrole", {"privileges": "[]", "roles": '["dbOwner"]'}),
        ("DELETE", "/roles/works/keptrole", None),
    ]


def test_each_operations_and_users_write_refuses_a_request_with_only_cookies(
    console: Server,
) -> None:
    assert console.base and console.token
    works = console.client["works"]
    works.command("createUser", "kept", pwd="kept-pw", roles=["read"])
    works.command("createRole", "keptrole", privileges=[], roles=["read"])
    try:
        cookie = {"Cookie": f"{COOKIE}={console.token}"}
        for method, path, form in _operations_write_requests():
            url = console.base + path
            joined = "&" if "?" in path else "?"
            for what, reply in (
                ("cookies only", fetch(url, headers=cookie, method=method, form=form)),
                (
                    "the token in the address",
                    fetch(
                        f"{url}{joined}t={console.token}", headers=cookie, method=method, form=form
                    ),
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
                no_password(path, reply)
            assert fetch(url, method=method, form=form).status == 401, (method, path)

        assert works.command("profile", -1)["was"] == 0
        assert [user["user"] for user in works.command("usersInfo", 1)["users"]] == ["kept"]
        assert roles_of(console.client, "works", "kept") == [("read", "works")]
        assert can_log_in(console, "works", "kept", "kept-pw")
        (role,) = works.command("rolesInfo", 1)["roles"]
        assert role["role"] == "keptrole" and role["roles"] == [{"role": "read", "db": "works"}]
    finally:
        works.command("dropUser", "kept")
        works.command("dropRole", "keptrole")


def test_an_operations_or_users_address_asked_with_the_wrong_method_is_405(
    console: Server,
) -> None:
    assert console.base and console.token
    headers = {"X-Admin-Token": console.token}
    for method, path, allow in (
        ("POST", "/connections", "GET, HEAD"),
        ("GET", "/connections/1", "DELETE"),
        ("POST", "/connections/1/kill-confirm", "GET, HEAD"),
        ("DELETE", "/cursors", "GET, HEAD"),
        ("POST", "/cursors/1", "DELETE"),
        ("POST", "/logs", "GET, HEAD"),
        ("DELETE", "/oplog", "GET, HEAD"),
        ("DELETE", "/profiler", "GET, HEAD, POST"),
        ("DELETE", "/users", "GET, HEAD, POST"),
        ("DELETE", "/users/works/kept/password", "GET, HEAD, POST"),
        ("PUT", "/users/works/kept/roles", "GET, HEAD, POST"),
        ("GET", "/users/works/kept", "DELETE"),
        ("POST", "/users/works/kept", "DELETE"),
        ("PUT", "/roles", "GET, HEAD, POST"),
        ("GET", "/roles/works/keptrole", "POST, DELETE"),
        ("POST", "/roles/works/keptrole/drop-confirm", "GET, HEAD"),
    ):
        reply = fetch(console.base + path, headers=headers, method=method)
        assert reply.status == 405, (method, path)
        assert reply.headers["Allow"] == allow, (method, path)


@contextlib.contextmanager
def as_reader(srv: Server) -> Iterator[Any]:
    with pymongo.MongoClient(
        f"mongodb://reader:reader-pw@{srv.address}/", serverSelectionTimeoutMS=10_000
    ) as reader:
        yield reader


def test_under_auth_the_operations_and_users_pages_are_the_users_own(secured: Server) -> None:
    assert secured.base and secured.token
    # The token and no session: the login.
    for path in OPERATIONS_AND_USERS:
        reply = fetch(secured.base + path, headers=token_cookie(secured))
        assert reply.status == 303 and reply.headers["Location"] == "/login", path

    session = log_in(secured, "reader", "reader-pw")
    with as_reader(secured) as reader:
        refusals = {
            "/logs": lambda: reader.admin.command("getLog", "global"),
            "/users": lambda: reader.admin.command("usersInfo", 1),
            "/connections": lambda: reader.admin.command({"currentOp": 1, "$all": True}),
            "/oplog": lambda: reader["local"]["oplog.rs"].find_one(),
        }
        for path in OPERATIONS_AND_USERS:
            reply = fetch(secured.base + path, headers=session)
            assert reply.status == 403, (path, error_of(reply))
            errors = error_of(reply)
            assert errors and all(e.startswith("not authorized on ") for e in errors), errors
            assert '<aside class="sidebar">' in reply.text and "reader@admin" in reply.text
            assert 'hx-trigger="every' not in reply.text, path
            if path in refusals:
                # The server's words: what it says to a driver that asks
                # the same thing as the same user.
                said = server_says(refusals[path])
                assert errors[0].split(" {")[0] == said.split(" {")[0], path
        # A fragment that was being shown: the refusal in a reply htmx puts
        # on the page, which asks no more.
        for path in ("/connections/_rows", "/cursors/_rows", "/logs/_lines", "/oplog/_rows"):
            reply = htmx(secured, path, session=session)
            assert reply.status == 286, path
            assert error_of(reply)[0].startswith("not authorized on "), path
            assert "hx-get" not in reply.text, path
        # The kills and the changes are the user's own commands, refused.
        for method, path, form in _operations_write_requests():
            if path.startswith("/cursors/"):
                continue  # a user may kill a cursor of a database it reads
            path = path.replace("works", "shop")
            reply = htmx(secured, path, method=method, form=form, session=session)
            assert reply.status == 403, (method, path, error_of(reply))
            no_password(path, reply)
            assert error_of(reply)[0].startswith("not authorized on "), (path, error_of(reply))
            for header in ("HX-Refresh", "HX-Trigger", "HX-Redirect", "Location"):
                assert reply.headers.get(header) is None, (path, header)
        # A cursor of the database it reads is its to kill; another's is not.
        mine = reader["shop"]["orders"].find(batch_size=1)
        assert mine.next()
        killed = htmx(
            secured,
            f"/cursors/{mine.cursor_id}?ns=shop.orders",
            method="DELETE",
            session=session,
        )
        assert killed.status == 200, error_of(killed)
        with pytest.raises(pymongo.errors.CursorNotFound):
            list(mine)

    with as_root(secured) as root:
        assert [user["user"] for user in root["shop"].command("usersInfo", 1)["users"]] == []
        assert root["shop"].command("rolesInfo", 1)["roles"] == []
        assert root["shop"].command("profile", -1)["was"] == 0
        # `root` sees each of them, and the users as the server lists them.
        session = log_in(secured, "root", "root-pw")
        for path in OPERATIONS_AND_USERS:
            reply = fetch(secured.base + path, headers=session)
            assert reply.status == 200, (path, error_of(reply))
            assert "root@admin" in reply.text and error_of(reply) == []
        users = fetch(secured.base + "/users", headers=session)
        assert "auth-off" not in users.text
        names = [shown(row).split(" ")[0] for row in raw_rows(users.text)]
        assert names == [user["user"] for user in root.admin.command("usersInfo", 1)["users"]]
        # What runs is listed with whose it is, and the console's own marked.
        connections = fetch(secured.base + "/connections", headers=session)
        own = [row for row in raw_rows(connections.text) if OWN_OPERATION in row]
        running = [row for row in own if "currentOp" in shown(row)]
        assert running and "root@admin" in shown(running[0]), connections.text
    assert_a_wire_client_is_refused(secured)


def test_under_auth_a_user_who_loses_its_place_gets_the_login_or_a_403(
    tmp_path: pathlib.Path,
) -> None:
    """A server of its own: its root user is dropped."""
    with server(tmp_path / "store", "--auth", console=True) as srv:
        assert srv.base and srv.token
        _create_users(srv)
        with as_root(srv) as root:
            root.admin.command(
                "createUser", "boss", pwd="boss-pw", roles=[{"role": "root", "db": "admin"}]
            )
            # `boss` takes every role from itself: the next page is the
            # server's refusal, whole.
            boss = log_in(srv, "boss", "boss-pw")
            assert fetch(srv.base + "/users", headers=boss).status == 200
            demoted = post_fields(srv, "/users/admin/boss/roles", [], session=boss)
            assert demoted.status == 200, error_of(demoted)
            assert demoted.headers["HX-Redirect"] == "/users?db=admin"
            assert roles_of(root, "admin", "boss") == []
            after = fetch(srv.base + "/users", headers=boss)
            assert after.status == 403
            assert error_of(after)[0].startswith("not authorized on admin to execute command")
            assert '<aside class="sidebar">' in after.text and "boss@admin" in after.text

            # `reader` is dropped by `root`, through the console, while
            # logged in: its next page is a refusal, not data.
            reader = log_in(srv, "reader", "reader-pw")
            assert fetch(srv.base + "/db/shop/orders", headers=reader).status == 200
            session = log_in(srv, "root", "root-pw")
            dropped = htmx(srv, "/users/admin/reader", method="DELETE", session=session)
            assert dropped.status == 200, error_of(dropped)
            assert dropped.headers["HX-Redirect"] == "/users?db=admin"
            gone = fetch(srv.base + "/db/shop/orders", headers=reader)
            assert gone.status == 403, gone.text
            assert '<aside class="sidebar">' in gone.text
            assert 'class="doc-id"' not in gone.text
            root.admin.command("dropUser", "boss")

            # `root`, the last user who can manage users, drops itself: the
            # server allows it (as mongod does), the session is over, and
            # the browser is sent to the login.
            modal = htmx(srv, "/users/admin/root/drop-confirm", session=session)
            assert "the user you are logged in as" in shown(modal.text)
            dropped = htmx(srv, "/users/admin/root", method="DELETE", session=session)
            assert dropped.status == 200, error_of(dropped)
            assert dropped.headers["HX-Redirect"] == "/login"
            assert dropped.headers.get("HX-Refresh") is None
            assert dropped.headers["Set-Cookie"].startswith(f"{SESSION}=; Max-Age=0")
        for path in ("/", "/users", "/db"):
            reply = fetch(srv.base + path, headers=session)
            assert reply.status == 303 and reply.headers["Location"] == "/login", path
        assert try_login(srv, "root", "root-pw").status == 401
        # No user is left, and the server is as mongod 8.2.11 is then: the
        # localhost exception that made the first user does not come back
        # while the server runs.
        with pytest.raises(pymongo.errors.OperationFailure) as refused:
            srv.client.admin.command(
                "createUser", "root", pwd="root-pw", roles=[{"role": "root", "db": "admin"}]
            )
        assert refused.value.code == 13
        assert refused.value.details["errmsg"] == "Command createUser requires authentication"


@contextlib.contextmanager
def recorded_server(store: pathlib.Path, *args: str) -> Iterator[tuple[Server, list[str]]]:
    """A server and its console, every line of whose output is kept: the
    lines the two have printed so far, and after the block all of them."""
    assert _BIN is not None
    lines: list[str] = []
    proc = subprocess.Popen(
        [str(_BIN), "--port", "0", "--storage-path", str(store), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        **SPAWN_KWARGS,  # type: ignore[call-overload]
    )
    watch_server(proc, store)
    reader = None
    try:
        assert proc.stdout is not None
        banner = None
        for _ in range(20):
            line = proc.stdout.readline()
            lines.append(line)
            banner = _BANNER.search(line)
            if banner or not line:
                break
        assert banner, f"secantusd-mdb did not start: {''.join(lines)!r}"
        reader = threading.Thread(target=lambda: lines.extend(proc.stdout), daemon=True)  # type: ignore[arg-type]
        reader.start()
        client = pymongo.MongoClient(
            host=banner.group(1), port=int(banner.group(2)), serverSelectionTimeoutMS=10_000
        )
        try:
            address = f"{banner.group(1)}:{banner.group(2)}"
            state = store.parent / f"{store.name}-console"
            with console_for(address, state, keep=lines) as (its, base, token):
                yield Server(proc, client, address, lines, base, token, its, state), lines
        finally:
            client.close()
    finally:
        stop_server(proc, timeout=120)
        if reader is not None:
            reader.join(30)
    assert proc.returncode == 0, f"the server exited {proc.returncode}"


def _use_every_password(srv: Server, slowms: int | None = None) -> None:
    """Each way a password reaches the server through the console: a user
    created, a password changed, and each refused. With `slowms`, the
    server's slow-operation threshold is set to it first."""
    _create_users(srv)
    if slowms is not None:
        with as_root(srv) as root:
            root.admin.command("profile", 0, slowms=slowms)
    root = log_in(srv, "root", "root-pw")
    reader = log_in(srv, "reader", "reader-pw")
    created = fetch(
        srv.base + "/users?db=shop",  # type: ignore[operator]
        headers=root,
        form={"admin_token": srv.token or "", "username": "made", "password": PASSWORDS[0]},
    )
    assert no_password("create", created).status == 303, error_of(created)
    changed = htmx(
        srv,
        "/users/shop/made/password",
        form={"password": PASSWORDS[1], "confirm": PASSWORDS[1]},
        session=root,
    )
    assert no_password("change", changed).status == 200, error_of(changed)
    assert can_log_in(srv, "shop", "made", PASSWORDS[1])
    # Refused: `reader` may do neither.
    refused = fetch(
        srv.base + "/users?db=shop",  # type: ignore[operator]
        headers=reader,
        form={"admin_token": srv.token or "", "username": "other", "password": PASSWORDS[2]},
    )
    assert no_password("refused create", refused).status == 403
    assert error_of(refused)[0].startswith("not authorized on shop to execute command")
    refused = htmx(
        srv,
        "/users/shop/made/password",
        form={"password": PASSWORDS[3], "confirm": PASSWORDS[3]},
        session=reader,
    )
    assert no_password("refused change", refused).status == 403
    assert can_log_in(srv, "shop", "made", PASSWORDS[1])


def _quoting(lines: list[str]) -> list[str]:
    """The lines that hold a password, each with the password taken out so
    that a failure does not print one."""
    found = []
    for line in lines:
        for number, password in enumerate(PASSWORDS):
            if password in line:
                found.append(line.replace(password, f"<PASSWORD {number}>").strip()[:400])
    return found


def test_a_password_typed_into_the_console_is_in_no_reply_and_no_history(
    tmp_path: pathlib.Path,
) -> None:
    with recorded_server(tmp_path / "store", "--auth") as (srv, _lines):
        _use_every_password(srv)
        with as_root(srv) as root:
            # Nothing these pages do is a query-page submission, so there
            # may be no history at all: whatever the console has written
            # under its state directory, history or not, holds no password.
            assert srv.state is not None
            written = [
                file.read_text(encoding="utf-8", errors="replace")
                for file in srv.state.rglob("*")
                if file.is_file()
            ]
            assert _quoting(written) == []
            _nothing_of_the_history_is_in_the_store(root)
            # Nor is it stored anywhere a user can read as it was typed.
            for user in root["shop"].command("usersInfo", 1, showCredentials=True)["users"]:
                assert _quoting([str(user)]) == []


def test_a_password_typed_into_the_console_is_in_nothing_the_server_prints(
    tmp_path: pathlib.Path,
) -> None:
    """The server's output and its log (`getLog`), which the console's own
    logs page shows: neither the console's lines nor the server's. The
    threshold is 0, so that every command is a line of the log, as on a
    server whose operator logs every operation."""
    with recorded_server(tmp_path / "store", "--auth") as (srv, lines):
        _use_every_password(srv, slowms=0)
        with as_root(srv) as root:
            in_the_log = _quoting(root.admin.command("getLog", "global")["log"])
        logs = fetch(srv.base + "/logs", headers=log_in(srv, "root", "root-pw"))  # type: ignore[operator]
        assert logs.status == 200
        on_the_page = _quoting(logs.text.splitlines())
    printed = _quoting(lines)
    # The console's own lines never hold one, whatever the server's do.
    assert [line for line in printed if "admin console" in line] == []
    assert (printed, in_the_log, on_the_page) == ([], [], [])


# --- slice 8: maintenance and backup ---------------------------------------


@pytest.fixture(scope="module")
def upkeep(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Server]:
    """A server of this slice's own, so that what these tests drop, prune
    and back up is no other test's. Its TTL sweep is an hour apart: what a
    TTL index has expired is there until the page's button deletes it."""
    root = tmp_path_factory.mktemp("admin-upkeep")
    config = root / "secantusd.toml"
    config.write_text("[storage]\nttl_sweep_seconds = 3600\n", encoding="utf-8")
    with server(root / "store", "--config", str(config), console=True) as srv:
        srv.client["shop"]["orders"].insert_many(
            [{"_id": i, "item": f"widget-{i:02d}"} for i in range(1, 26)]
        )
        yield srv


def after_modal(srv: Server, reply: Reply) -> str:
    """A modal's change, done: the notice on the page htmx is sent to. Never
    a reload of the page the modal was on, which may be a form's reply."""
    assert reply.status == 200 and reply.text == "", html.unescape(reply.text)
    assert reply.headers["HX-Refresh"] is None
    after = page(srv, reply.headers["HX-Redirect"])
    assert after.status == 200
    found = re.search(r'<div class="notice">([^<]*)</div>', after.text)
    assert found, after.text
    return html.unescape(found.group(1))


def tool_reply(reply: Reply) -> dict[str, Any]:
    """The server's reply as the collection tools show it."""
    from bson import json_util

    found = re.search(r'<pre class="doc-body" id="tool-result">(.*?)</pre>', reply.text, re.DOTALL)
    assert found, html.unescape(reply.text)
    shown_reply: dict[str, Any] = json_util.loads(html.unescape(found.group(1)))
    return _without_times(shown_reply)


def _without_times(reply: dict[str, Any]) -> dict[str, Any]:
    """A reply without the two times the server ends every reply with."""
    return {k: v for k, v in reply.items() if k not in ("$clusterTime", "operationTime")}


def value_of(reply: Reply, name: str) -> str:
    """What the page's field `name` holds."""
    found = re.search(rf'name="{name}"\s+value="([^"]*)"', reply.text)
    assert found, name
    return html.unescape(found.group(1))


def test_the_maintenance_and_backup_pages_are_served_and_linked(upkeep: Server) -> None:
    chrome = page(upkeep, "/server").text
    assert "nav-disabled" not in chrome
    for path in ("/maintenance", "/backup"):
        assert f'href="{path}"' in chrome, path
        reply = page(upkeep, path)
        assert reply.status == 200, (path, error_of(reply))
        assert '<aside class="sidebar">' in reply.text and error_of(reply) == []
    maintenance = page(upkeep, "/maintenance").text
    assert 'hx-get="/maintenance/databases/shop/drop-confirm"' in maintenance
    backup = page(upkeep, "/backup").text
    # Whose paths these are, and what a restore to a moment is run with.
    said = shown(backup)
    assert "on the machine the server runs on" in said
    assert "not on the one this browser is on" in said
    assert "secantusd-mdb restore --source SOURCE --target-dir NEW_DIRECTORY" in backup
    assert "restoreToTimestamp" not in backup and "mongodump" not in backup


def test_fsync_and_the_prunes_are_the_servers_commands(upkeep: Server) -> None:
    import datetime

    files = upkeep.client.admin.command("fsync")["numFiles"]
    done = post_form(upkeep, "/maintenance/fsync", {})
    assert notice_of(upkeep, done) == f"Checkpoint taken: fsync answered numFiles {files}."

    sessions = upkeep.client["upkeep"]["sessions"]
    sessions.create_index("at", expireAfterSeconds=0)
    now = datetime.datetime.now(datetime.timezone.utc)
    sessions.insert_many(
        [{"_id": f"old-{i}", "at": now - datetime.timedelta(days=1 + i)} for i in range(3)]
        + [{"_id": f"new-{i}", "at": now + datetime.timedelta(days=1 + i)} for i in range(2)]
    )
    done = post_form(upkeep, "/maintenance/prune-ttl", {})
    assert notice_of(upkeep, done) == "Deleted 3 expired documents."
    assert sorted(doc["_id"] for doc in sessions.find()) == ["new-0", "new-1"]
    again = post_form(upkeep, "/maintenance/prune-ttl", {})
    assert notice_of(upkeep, again) == "Deleted 0 expired documents."
    assert sessions.count_documents({}) == 2

    pruned = notice_of(upkeep, post_form(upkeep, "/maintenance/prune-oplog", {}))
    assert re.fullmatch(r"Pruned \d+ (entry|entries) from the oplog\.", pruned), pruned
    assert upkeep.client["shop"]["orders"].count_documents({}) == 25


def test_validate_and_compact_show_the_servers_reply(upkeep: Server) -> None:
    shop = upkeep.client["shop"]
    valid = post_form(upkeep, "/maintenance/validate", {"db": "shop", "coll": "orders"})
    assert valid.status == 200, error_of(valid)
    assert '<span class="badge">valid</span>' in valid.text
    # What a driver is answered, value for value and type for type.
    assert tool_reply(valid) == _without_times(shop.command("validate", "orders"))
    assert tool_reply(valid)["nrecords"] == 25
    assert value_of(valid, "db") == "shop" and value_of(valid, "coll") == "orders"

    for name in ("nope", HOSTILE):
        missing = post_form(upkeep, "/maintenance/validate", {"db": "shop", "coll": name})
        assert missing.status == 400, name
        assert error_of(missing) == [server_says(lambda name=name: shop.command("validate", name))]
        assert "<script>alert(" not in missing.text and 'id="tool-result"' not in missing.text
        assert value_of(missing, "coll") == name

    # A replica-set primary does not compact unless it is forced to.
    unforced = post_form(upkeep, "/maintenance/compact", {"db": "shop", "coll": "orders"})
    assert unforced.status == 400
    assert error_of(unforced) == [server_says(lambda: shop.command("compact", "orders"))]
    forced = post_form(
        upkeep, "/maintenance/compact", {"db": "shop", "coll": "orders", "force": "true"}
    )
    assert forced.status == 200, error_of(forced)
    assert (
        tool_reply(forced).keys()
        == _without_times(shop.command("compact", "orders", force=True)).keys()
    )
    assert "bytesFreed" in tool_reply(forced)
    assert ">valid</span>" not in forced.text

    unnamed = post_form(upkeep, "/maintenance/validate", {"db": "shop", "coll": ""})
    assert unnamed.status == 400
    assert error_of(unnamed) == ["A database and a collection are required."]
    assert shop["orders"].count_documents({}) == 25


def test_a_database_is_dropped_after_its_name_is_typed(upkeep: Server) -> None:
    name = "it's&co=1;<b>"
    doomed = upkeep.client[name]
    doomed["a"].insert_one({"_id": 1})
    doomed["b"].insert_one({"_id": 1})
    listing = page(upkeep, "/maintenance")
    assert "<b>" not in listing.text
    links = [
        html.unescape(link)
        for link in re.findall(
            r'hx-get="(/maintenance/databases/[^"]+/drop-confirm)"', listing.text
        )
    ]
    (link,) = [
        link
        for link in links
        if urllib.parse.unquote(link) == f"/maintenance/databases/{name}/drop-confirm"
    ]
    modal = htmx(upkeep, link)
    assert modal.status == 200 and "<aside" not in modal.text and "<b>" not in modal.text
    (confirm,) = re.findall(r'data-confirm="([^"]*)"', modal.text)
    assert html.unescape(confirm) == name
    assert 'x-bind:disabled="confirm !== $root.dataset.confirm"' in modal.text
    (delete,) = re.findall(r'hx-delete="([^"]*)"', modal.text)
    # Asking for the modal dropped nothing.
    assert sorted(doomed.list_collection_names()) == ["a", "b"]

    dropped = htmx(upkeep, html.unescape(delete), method="DELETE")
    assert after_modal(upkeep, dropped) == f"dropDatabase run on {name}: the server answered ok."
    assert name not in upkeep.client.list_database_names()
    assert upkeep.client["shop"]["orders"].count_documents({}) == 25

    # One the server refuses: its words, in the modal, and no redirect.
    refused = htmx(upkeep, "/maintenance/databases/local", method="DELETE")
    assert refused.status == 400
    assert refused.headers["HX-Retarget"] == "#modal" and refused.headers["HX-Redirect"] is None
    assert error_of(refused) == [server_says(lambda: upkeep.client.drop_database("local"))]


def test_a_collection_is_dropped_after_its_namespace_is_typed(upkeep: Server) -> None:
    name = "<img src=x onerror=alert(1)>/a?b#c&d"
    works = upkeep.client["upkeep-drops"]
    works[name].insert_one({"_id": 1})
    works["kept"].insert_one({"_id": 1})
    asked = urllib.parse.urlencode({"db": "upkeep-drops", "coll": name})
    modal = htmx(upkeep, f"/maintenance/drop-collection?{asked}")
    assert modal.status == 200 and "<img src=x" not in modal.text
    (confirm,) = re.findall(r'data-confirm="([^"]*)"', modal.text)
    assert html.unescape(confirm) == f"upkeep-drops.{name}"
    (delete,) = re.findall(r'hx-delete="([^"]*)"', modal.text)
    assert name in works.list_collection_names()

    dropped = htmx(upkeep, html.unescape(delete), method="DELETE")
    assert after_modal(upkeep, dropped) == f"Dropped collection upkeep-drops.{name}."
    assert works.list_collection_names() == ["kept"]
    # The server answers ok for a collection that is not there: the page
    # does not say that one was dropped.
    again = htmx(upkeep, html.unescape(delete), method="DELETE")
    assert (
        after_modal(upkeep, again)
        == f"There was no collection upkeep-drops.{name} to drop: the server dropped nothing."
    )
    assert works.list_collection_names() == ["kept"]

    unnamed = htmx(upkeep, "/maintenance/drop-collection?db=upkeep-drops&coll=")
    assert unnamed.status == 400 and unnamed.headers["HX-Retarget"] == "#modal"
    assert "A database and a collection are required." in unnamed.text


_EXTRACTED = re.compile(
    r"Extracted (\d+) files from (.*) into (.*)\. This server is unchanged: to serve what was "
    r"extracted, start a server with --storage-path set to that directory\."
)
_WRITTEN = r" written to (.*) \(([0-9.]+ [KMG]?B), (\d+) bytes\)\."


def test_a_backup_archive_is_written_extracted_and_served(
    upkeep: Server, tmp_path: pathlib.Path
) -> None:
    admin = upkeep.client.admin
    before = list(upkeep.client["shop"]["orders"].find().sort("_id"))
    archive = tmp_path / "back ups" / "it's a store & more.tar.gz"
    archive.parent.mkdir()
    written = notice_of(upkeep, post_form(upkeep, "/backup/archive", {"output_path": str(archive)}))
    found = re.fullmatch("Backup archive" + _WRITTEN, written)
    assert found, written
    # The file the server says it wrote is there, and is that long. (The
    # test looks at the file system; the console never does.)
    assert found.group(1) == str(archive)
    assert archive.stat().st_size == int(found.group(3)) > 0

    target = tmp_path / "restored"
    fields = {"archive_path": str(archive), "target_dir": str(target)}
    extracted = _EXTRACTED.fullmatch(
        notice_of(upkeep, post_form(upkeep, "/backup/restore-archive", fields))
    )
    assert extracted and int(extracted.group(1)) > 0
    assert os.path.samefile(extracted.group(2), archive)
    assert os.path.samefile(extracted.group(3), target)

    # The directory is no longer empty: the server refuses, in its words.
    again = post_form(upkeep, "/backup/restore-archive", fields)
    assert again.status == 400
    assert error_of(again) == [
        server_says(
            lambda: admin.command(
                "secantusAdmin.restoreArchive", archivePath=str(archive), targetDir=str(target)
            )
        )
    ]
    assert value_of(again, "archive_path") == str(archive)
    assert value_of(again, "target_dir") == str(target)
    # Over what is there: only with the box, and the directory typed twice.
    stamp = sorted((path.name, path.stat().st_mtime_ns) for path in target.iterdir())
    for confirm in ("", str(target) + " ", str(tmp_path)):
        unconfirmed = post_form(
            upkeep,
            "/backup/restore-archive",
            {**fields, "allow_existing": "true", "confirm_target": confirm},
        )
        assert unconfirmed.status == 400, confirm
        (error,) = error_of(unconfirmed)
        assert error.startswith("To extract over a directory that is not empty, type"), error
    assert sorted((path.name, path.stat().st_mtime_ns) for path in target.iterdir()) == stamp
    over = post_form(
        upkeep,
        "/backup/restore-archive",
        {**fields, "allow_existing": "true", "confirm_target": str(target)},
    )
    assert _EXTRACTED.fullmatch(notice_of(upkeep, over))

    # This server is unchanged, and a server started on what was extracted
    # serves what was backed up.
    assert list(upkeep.client["shop"]["orders"].find().sort("_id")) == before
    with server(target) as restored:
        assert list(restored.client["shop"]["orders"].find().sort("_id")) == before


def test_an_archive_is_never_written_or_extracted_inside_the_running_store(
    tmp_path: pathlib.Path,
) -> None:
    """A restore with `allowExisting` into the directory the server runs on
    replaced the open store's files: the server died at its next checkpoint
    and the store did not open again (2026-12-21). The server refuses it,
    however the path is spelled, and an archive written into the store too
    (it could name one of the store's own files)."""
    store = tmp_path / "store"
    archive = tmp_path / "a.tar.gz"
    with server(store) as srv:
        admin = srv.client.admin
        srv.client["shop"]["a"].insert_many([{"_id": i} for i in range(200)])
        admin.command({"secantusAdmin.backupArchive": 1, "outputPath": str(archive)})
        srv.client["shop"]["a"].insert_many([{"_id": i} for i in range(200, 300)])
        respelled = str(store / ".." / "store")
        refused = [
            {"secantusAdmin.restoreArchive": 1, "targetDir": str(store), "allowExisting": True},
            {"secantusAdmin.restoreArchive": 1, "targetDir": respelled, "allowExisting": True},
            {"secantusAdmin.restoreArchive": 1, "targetDir": str(store / "inside")},
            {"secantusAdmin.backupArchive": 1, "outputPath": str(store / "WiredTiger.wt")},
            {"secantusAdmin.backupArchive": 1, "outputPath": str(store / "b.tar.gz")},
            {"secantusAdmin.archiveBaseSnapshot": 1, "archiveDir": str(store / "base")},
        ]
        for command in refused:
            if "targetDir" in command:
                command["archivePath"] = str(archive)
            with pytest.raises(pymongo.errors.OperationFailure) as error:
                admin.command(command)
            details = error.value.details or {}
            assert details.get("code") == 20, (command, details)
            assert "is inside the data directory of the running server" in details["errmsg"]
        assert not (store / "inside").exists() and not (store / "base").exists()
        # Beside the store is anybody's.
        beside = admin.command(
            {
                "secantusAdmin.restoreArchive": 1,
                "archivePath": str(archive),
                "targetDir": str(tmp_path / "restored"),
            }
        )
        assert beside["fileCount"] > 0
        # The store is whole: it checkpoints, and is all there.
        admin.command({"fsync": 1})
        assert srv.client["shop"]["a"].count_documents({}) == 300
        assert srv.client["shop"].command({"validate": "a"})["valid"] is True
    with server(store) as again:
        assert again.client["shop"]["a"].count_documents({}) == 300


def test_a_backup_the_server_refuses_is_said_in_its_words(
    upkeep: Server, tmp_path: pathlib.Path
) -> None:
    admin = upkeep.client.admin

    def backup(path: str) -> Any:
        return lambda: admin.command("secantusAdmin.backupArchive", outputPath=path)

    def restore(archive: str, target: str) -> Any:
        return lambda: admin.command(
            "secantusAdmin.restoreArchive", archivePath=archive, targetDir=target
        )

    # A path that is markup, in a directory that is not there.
    hostile = str(tmp_path / "<img src=x onerror=alert(1)>" / "'\"&;$(id)`x`.tar.gz")
    refused = post_form(upkeep, "/backup/archive", {"output_path": hostile})
    assert refused.status == 400
    assert error_of(refused) == [server_says(backup(hostile))]
    assert "<img src=x" not in refused.text and '<div class="notice">' not in refused.text
    assert value_of(refused, "output_path") == hostile
    empty = post_form(upkeep, "/backup/archive", {"output_path": ""})
    assert empty.status == 400 and error_of(empty) == [server_says(backup(""))]
    # Longer than any path: the console's refusal, and the server is not asked.
    long = post_form(upkeep, "/backup/archive", {"output_path": "p" * 4097})
    assert long.status == 400
    assert error_of(long) == ["The archive's path is longer than 4096 bytes."]

    # An archive that is not there, and a file that is not an archive: the
    # server's words, and nothing of the file.
    target = tmp_path / "nowhere"
    missing = str(tmp_path / "no-such.tar.gz")
    notes = tmp_path / "notes.txt"
    notes.write_text("SECRET-LINE-OF-A-FILE\n" * 50, encoding="utf-8")
    for archive in (missing, str(notes)):
        refused = post_form(
            upkeep, "/backup/restore-archive", {"archive_path": archive, "target_dir": str(target)}
        )
        assert refused.status == 400, archive
        assert error_of(refused) == [server_says(restore(archive, str(target)))], archive
        assert "SECRET-LINE" not in refused.text
    # A base snapshot into a "directory" that is a file.
    refused = post_form(upkeep, "/backup/base-snapshot", {"archive_dir": str(notes)})
    assert refused.status == 400
    assert error_of(refused) == [
        server_says(
            lambda: admin.command("secantusAdmin.archiveBaseSnapshot", archiveDir=str(notes))
        )
    ]
    assert value_of(refused, "archive_dir") == str(notes)
    assert notes.read_text(encoding="utf-8") == "SECRET-LINE-OF-A-FILE\n" * 50


def test_a_base_snapshot_is_what_the_restore_subcommand_recovers_from(
    upkeep: Server, tmp_path: pathlib.Path
) -> None:
    assert _BIN is not None
    before = list(upkeep.client["shop"]["orders"].find().sort("_id"))
    pitr = tmp_path / "pitr archive"
    taken = notice_of(
        upkeep, post_form(upkeep, "/backup/base-snapshot", {"archive_dir": str(pitr)})
    )
    found = re.fullmatch("Base snapshot" + _WRITTEN, taken)
    assert found, taken
    snapshot = pathlib.Path(found.group(1))
    assert re.fullmatch(r"base-\d+\.tar\.gz", snapshot.name), snapshot
    assert os.path.samefile(snapshot.parent, pitr)
    assert snapshot.stat().st_size == int(found.group(3)) > 0

    # What the page says to run for a recovery, run: it writes a directory a
    # server then serves.
    recovered = tmp_path / "recovered"
    hidden = {"creationflags": subprocess.CREATE_NO_WINDOW} if sys.platform == "win32" else {}
    ran = subprocess.run(
        [str(_BIN), "restore", "--source", str(pitr), "--target-dir", str(recovered)],
        capture_output=True,
        text=True,
        timeout=300,
        check=False,
        **hidden,  # type: ignore[call-overload]
    )
    assert ran.returncode == 0, ran.stdout + ran.stderr
    with server(recovered) as again:
        assert list(again.client["shop"]["orders"].find().sort("_id")) == before


def _upkeep_write_requests(scratch: pathlib.Path) -> list[tuple[str, str, dict[str, str] | None]]:
    """The routes of slice 8 that change something."""
    archive = str(scratch / "forged.tar.gz")
    return [
        ("POST", "/maintenance/fsync", {}),
        ("POST", "/maintenance/prune-oplog", {}),
        ("POST", "/maintenance/prune-ttl", {}),
        ("POST", "/maintenance/validate", {"db": "shop", "coll": "orders"}),
        ("POST", "/maintenance/compact", {"db": "shop", "coll": "orders", "force": "true"}),
        ("DELETE", "/maintenance/databases/shop", None),
        ("DELETE", "/maintenance/collections/shop/orders", None),
        ("POST", "/backup/archive", {"output_path": archive}),
        (
            "POST",
            "/backup/restore-archive",
            {"archive_path": archive, "target_dir": str(scratch / "forged-dir")},
        ),
        ("POST", "/backup/base-snapshot", {"archive_dir": str(scratch / "forged-pitr")}),
    ]


def test_each_maintenance_and_backup_write_refuses_a_request_with_only_cookies(
    upkeep: Server, tmp_path: pathlib.Path
) -> None:
    assert upkeep.base and upkeep.token
    cookie = {"Cookie": f"{COOKIE}={upkeep.token}"}
    with_token = {**cookie, "X-Admin-Token": upkeep.token}
    for method, path, form in _upkeep_write_requests(tmp_path):
        url = upkeep.base + path
        for what, reply in (
            ("cookies only", fetch(url, headers=cookie, method=method, form=form)),
            (
                "the token in the address",
                fetch(f"{url}?t={upkeep.token}", headers=cookie, method=method, form=form),
            ),
            (
                "another origin",
                fetch(
                    url,
                    headers={**with_token, "Origin": "http://evil.example"},
                    method=method,
                    form=form,
                ),
            ),
            (
                "another site",
                fetch(
                    url,
                    headers={**with_token, "Sec-Fetch-Site": "cross-site"},
                    method=method,
                    form=form,
                ),
            ),
        ):
            assert reply.status == 403, (method, path, what)
            assert "This request was refused" in reply.text, (method, path, what)
        assert fetch(url, method=method, form=form).status == 401, (method, path)
    assert upkeep.client["shop"]["orders"].count_documents({}) == 25
    assert list(tmp_path.iterdir()) == []


def test_a_maintenance_or_backup_address_asked_with_the_wrong_method_is_405(
    upkeep: Server,
) -> None:
    assert upkeep.base and upkeep.token
    headers = {"X-Admin-Token": upkeep.token}
    for method, path, allow in (
        ("POST", "/maintenance", "GET, HEAD"),
        ("GET", "/maintenance/fsync", "POST"),
        ("DELETE", "/maintenance/prune-oplog", "POST"),
        ("GET", "/maintenance/prune-ttl", "POST"),
        ("GET", "/maintenance/validate", "POST"),
        ("PUT", "/maintenance/compact", "POST"),
        ("GET", "/maintenance/databases/shop", "DELETE"),
        ("POST", "/maintenance/databases/shop/drop-confirm", "GET, HEAD"),
        ("POST", "/maintenance/drop-collection", "GET, HEAD"),
        ("GET", "/maintenance/collections/shop/orders", "DELETE"),
        ("POST", "/backup", "GET, HEAD"),
        ("GET", "/backup/archive", "POST"),
        ("DELETE", "/backup/restore-archive", "POST"),
        ("GET", "/backup/base-snapshot", "POST"),
    ):
        reply = fetch(upkeep.base + path, headers=headers, method=method)
        assert reply.status == 405, (method, path)
        assert reply.headers["Allow"] == allow, (method, path)
    assert upkeep.client["shop"]["orders"].count_documents({}) == 25


def test_under_auth_maintenance_and_backup_are_the_users_own_commands(
    secured: Server, tmp_path: pathlib.Path
) -> None:
    assert secured.base and secured.token
    for path in ("/maintenance", "/backup"):
        reply = fetch(secured.base + path, headers=token_cookie(secured))
        assert reply.status == 303 and reply.headers["Location"] == "/login", path

    session = log_in(secured, "reader", "reader-pw")
    cookie = _session_cookie(session)
    # The pages are shown to anyone logged in. The maintenance page lists
    # the databases the server lists for this user; the backup page says
    # who the commands run as.
    maintenance = fetch(secured.base + "/maintenance", headers=session)
    assert maintenance.status == 200 and error_of(maintenance) == []
    assert re.findall(r'hx-get="/maintenance/databases/([^"/]+)/', maintenance.text) == ["shop"]
    backup = fetch(secured.base + "/backup", headers=session)
    assert backup.status == 200 and "(<code>reader@admin</code>)" in backup.text

    with as_root(secured) as root:
        kept = (("shop", "orders"), ("ledger", "entries"))
        counts = [root[name][coll].count_documents({}) for name, coll in kept]
        # Each control, as `reader`: the server's refusal of that command,
        # with a 403, on the page, and nothing done.
        for method, path, form in _upkeep_write_requests(tmp_path):
            command = {
                "/maintenance/fsync": ("admin", "fsync"),
                "/maintenance/prune-oplog": ("admin", "secantusAdmin.pruneOplog"),
                "/maintenance/prune-ttl": ("admin", "secantusAdmin.pruneTtl"),
                "/maintenance/validate": ("shop", "validate"),
                "/maintenance/compact": ("shop", "compact"),
                "/maintenance/databases/shop": ("shop", "dropDatabase"),
                "/maintenance/collections/shop/orders": ("shop", "drop"),
                "/backup/archive": ("admin", "secantusAdmin.backupArchive"),
                "/backup/restore-archive": ("admin", "secantusAdmin.restoreArchive"),
                "/backup/base-snapshot": ("admin", "secantusAdmin.archiveBaseSnapshot"),
            }[path]
            if form is None:
                reply = htmx(secured, path, method=method, session=session)
                assert reply.headers["HX-Retarget"] == "#modal", path
                assert reply.headers["HX-Redirect"] is None, path
            else:
                reply = post_form(secured, path, form, cookies=cookie)
                assert '<aside class="sidebar">' in reply.text and "reader@admin" in reply.text
                assert reply.headers["Location"] is None, path
            assert reply.status == 403, (path, error_of(reply))
            (error,) = error_of(reply)
            wanted = f"not authorized on {command[0]} to execute command {{ {command[1]}: "
            assert error.startswith(wanted), (path, error)
            assert '<div class="notice">' not in reply.text, path
        assert list(tmp_path.iterdir()) == []
        assert [root[name][coll].count_documents({}) for name, coll in kept] == counts

        # `root` may: the same controls are carried out.
        root["shop"]["scratch8"].insert_one({"_id": 1})
        admin_session = log_in(secured, "root", "root-pw")
        archive = tmp_path / "root.tar.gz"
        done = post_form(
            secured,
            "/backup/archive",
            {"output_path": str(archive)},
            cookies=_session_cookie(admin_session),
        )
        assert done.status == 303, error_of(done)
        assert archive.stat().st_size > 0
        dropped = htmx(
            secured,
            "/maintenance/collections/shop/scratch8",
            method="DELETE",
            session=admin_session,
        )
        assert dropped.status == 200 and dropped.headers["HX-Redirect"].startswith(
            "/maintenance?notice=Dropped"
        )
        assert "scratch8" not in root["shop"].list_collection_names()


# --- slice 9: schema sampling and the geo plot ------------------------------

#: A field name that is markup.
MARKUP_FIELD = "<img src=x onerror=alert(1)>"
#: An `_id` that tries to leave the element it is written in.
BREAKOUT_ID = '"></title></svg><script>alert(1)</script><img src=x onerror=alert(2)>'


@pytest.fixture(scope="module")
def sampled(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Server]:
    """A server of this slice's own: `survey.types` (one field of each BSON
    type a driver can store), `survey.many` (150 documents), `survey.odd`
    (field names nobody should have chosen) and `survey.places` (geometries
    under a 2dsphere and a 2d index)."""
    import datetime

    import bson
    from bson.decimal128 import Decimal128
    from bson.int64 import Int64

    with server(tmp_path_factory.mktemp("admin-sampled"), console=True) as srv:
        survey = srv.client["survey"]
        survey["types"].insert_many(
            [
                {
                    "_id": 1,
                    "n": 1,
                    "double": 1.5,
                    "string": "s",
                    "object": {"inner": {"deep": Int64(1)}},
                    "array": [1, Int64(2), 2.5, "x", {"k": Decimal128("1.0")}, [True]],
                    "binData": bson.Binary(b"\x00\x01"),
                    "objectId": bson.ObjectId(),
                    "bool": True,
                    "date": datetime.datetime(2026, 1, 2, tzinfo=datetime.timezone.utc),
                    "null": None,
                    "regex": bson.Regex("^a", "i"),
                    "javascript": bson.Code("function() {}"),
                    "int": 7,
                    "timestamp": bson.Timestamp(1, 2),
                    "long": Int64(7),
                    "decimal": Decimal128("7.0"),
                    "minKey": bson.MinKey(),
                    "maxKey": bson.MaxKey(),
                },
                {"_id": 2, "n": Int64(2)},
                {"_id": 3, "n": 2.0},
                {"_id": 4, "n": Decimal128("2")},
                {"_id": 5, "n": 3, "string": None},
            ]
        )
        survey["many"].insert_many([{"_id": i, "v": i} for i in range(150)])
        survey["odd"].insert_one(
            {
                "_id": 1,
                "a.b": 1,
                "a": {"b": "x", "$dollar": 1},
                MARKUP_FIELD: {"</td><script>alert(2)</script>": [1]},
                "long-" * 60: True,
                "x" * 600: 1,
            }
        )
        places = survey["places"]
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
                        "coordinates": [
                            [[-74.0, 40.7], [-74.0, 40.8], [-73.9, 40.8], [-74.0, 40.7]]
                        ],
                    },
                },
                {
                    "_id": BREAKOUT_ID,
                    "loc": {
                        "type": "Point",
                        "coordinates": [-73.95, 40.75],
                        "name": "</script><script>alert(3)</script>",
                        "onload": "alert(4)",
                    },
                },
                {"_id": 5, "legacy": [10, 20]},
                {"_id": 6, "legacy": {"x": 11, "y": 21}},
                {"_id": 7, "note": "no geometry at all"},
            ]
        )
        yield srv


def schema_rows(text: str) -> dict[str, tuple[str, dict[str, int]]]:
    """The schema page's table: a path (its steps joined by ` > `, a step
    that is not a field's name between stars) to its presence and its types
    with their counts."""
    rows: dict[str, tuple[str, dict[str, int]]] = {}
    for path, presence, badges in re.findall(
        r'<td class="schema-path">(.*?)</td>\s*<td class="num">([^<]*)<br>.*?</td>'
        r"\s*<td>(.*?)</td>",
        text,
        flags=re.DOTALL,
    ):
        steps = []
        for step in path.split('<span class="sep">›</span>'):
            name = html.unescape(re.sub(r"<[^>]+>", "", step))
            steps.append(f"*{name}*" if "schema-element" in step else name)
        types = {
            name: int(count)
            for name, count in re.findall(r'data-type="([^"]+)">[^<(]*\((\d+)\)</span>', badges)
        }
        rows[" > ".join(steps)] = (presence, types)
    return rows


def no_other_origin(text: str) -> None:
    """Nothing on the page is fetched from anywhere but the console, and
    nothing on it is a script of the page's own."""
    for address in re.findall(r'(?:src|href|action|poster|data)="([^"]*)"', text):
        assert address.startswith(("/", "data:image/svg+xml,")) and not address.startswith("//"), (
            address
        )
    assert "url(" not in text and "@import" not in text
    assert re.findall(r"<script(?![^>]* src=)[^>]*>", text) == []
    assert re.findall(r"<[^>]*\son[a-z]+\s*=", text) == []


def test_the_schema_page_names_each_type_as_the_server_does(sampled: Server) -> None:
    types = sampled.client["survey"]["types"]
    before = open_cursors(sampled.client)
    reply = page(sampled, "/db/survey/types/schema")
    assert reply.status == 200 and error_of(reply) == []
    assert '<aside class="sidebar">' in reply.text
    rows = schema_rows(reply.text)
    assert "<strong>5</strong> sampled" in reply.text
    # Each top-level field: the types `$type` gives its values, and the
    # documents it is in, both as the server itself counts them.
    fields = sorted({name for doc in types.find() for name in doc})
    assert len(fields) == 19
    for name in fields:
        counted = {
            row["_id"]: row["n"]
            for row in types.aggregate(
                [
                    {"$match": {name: {"$exists": True}}},
                    {"$group": {"_id": {"$type": f"${name}"}, "n": {"$sum": 1}}},
                ]
            )
        }
        present = types.count_documents({name: {"$exists": True}})
        presence, shown_types = rows[name]
        assert shown_types == counted, name
        assert presence == f"{present * 100 // 5}%", name
    # A field named for its type holds that type: BSON's names, not a
    # driver's or JavaScript's.
    for name in fields:
        if name not in ("_id", "n"):
            assert name in rows[name][1], (name, rows[name])
    # The four numbers are four types.
    assert rows["n"][1] == {"int": 2, "long": 1, "double": 1, "decimal": 1}
    assert rows["string"] == ("40%", {"string": 1, "null": 1})
    # Nested documents and arrays, element by element.
    assert rows["object > inner > deep"] == ("20%", {"long": 1})
    assert rows["array > *[ ]*"][1] == {
        "int": 1,
        "long": 1,
        "double": 1,
        "string": 1,
        "object": 1,
        "array": 1,
    }
    assert rows["array > *[ ]* > k"][1] == {"decimal": 1}
    assert rows["array > *[ ]* > *[ ]*"][1] == {"bool": 1}
    no_other_origin(reply.text)
    assert open_cursors(sampled.client) == before


def test_the_schema_sample_is_bounded_by_the_size_chosen(sampled: Server) -> None:
    before = open_cursors(sampled.client)
    for asked, size, seen in (
        ("", 100, 100),
        ("500", 500, 150),
        ("1000", 1000, 150),
        ("7", 100, 100),
    ):
        reply = page(sampled, f"/db/survey/many/schema?size={asked}")
        assert reply.status == 200, asked
        assert f'<option value="{size}" selected>' in reply.text, asked
        assert f"<strong>{seen}</strong> sampled" in reply.text, asked
        rows = schema_rows(reply.text)
        assert rows["_id"] == ("100%", {"int": seen}) and rows["v"][1] == {"int": seen}
    assert open_cursors(sampled.client) == before
    # A collection with nothing in it, and one that is not there.
    sampled.client["survey"].create_collection("empty")
    for name in ("empty", "no-such"):
        reply = page(sampled, f"/db/survey/{name}/schema")
        assert reply.status == 200 and "No documents were sampled" in reply.text, name
    for method in ("POST", "DELETE"):
        refused = fetch(
            sampled.base + "/db/survey/many/schema",  # type: ignore[operator]
            headers={"X-Admin-Token": sampled.token or ""},
            method=method,
        )
        assert refused.status == 405 and refused.headers["Allow"] == "GET, HEAD", method


def test_a_field_name_on_the_schema_page_is_text(sampled: Server) -> None:
    reply = page(sampled, "/db/survey/odd/schema")
    assert reply.status == 200 and error_of(reply) == []
    assert "<img src=x" not in reply.text and "<script>alert(" not in reply.text
    assert list(schema_rows(reply.text)) == [
        MARKUP_FIELD,
        f"{MARKUP_FIELD} > </td><script>alert(2)</script>",
        f"{MARKUP_FIELD} > </td><script>alert(2)</script> > *[ ]*",
        "_id",
        "a",
        "a > $dollar",
        # The field `b` of `a`, and the field named `a.b`: two rows.
        "a > b",
        "a.b",
        "long-" * 60,
    ]
    # The name of 600 bytes is counted and not listed.
    assert "x" * 600 not in reply.text
    assert "longer than 512 bytes together was seen and not listed." in reply.text
    no_other_origin(reply.text)


def plot_of(text: str) -> str:
    found = re.search(r"<svg.*?</svg>", text, flags=re.DOTALL)
    assert found, html.unescape(text)
    return found.group(0)


def test_the_geo_page_plots_the_sampled_geometries(sampled: Server) -> None:
    places = sampled.client["survey"]["places"]
    before = open_cursors(sampled.client)
    collection = page(sampled, "/db/survey/places")
    for name in ("schema", "geo"):
        assert f'href="/db/survey/places/{name}"' in collection.text
    reply = page(sampled, "/db/survey/places/geo")
    assert reply.status == 200 and error_of(reply) == []
    assert '<option value="loc" selected>loc (2dsphere)</option>' in reply.text
    assert '<option value="legacy" >legacy (2d)</option>' in reply.text
    assert "This is a plot, not a map." in reply.text
    drawn = places.count_documents({"loc": {"$exists": True}})
    assert f"7 sampled, {drawn} documents drawn" in shown(reply.text)
    assert "3 sampled documents have nothing at the field." in reply.text
    svg = plot_of(reply.text)
    assert (svg.count("<circle "), svg.count("<polyline "), svg.count("<path ")) == (2, 1, 1)
    # Each shape says whose it is, as text.
    titles = [html.unescape(title) for title in re.findall(r"<title>(.*?)</title>", svg)]
    assert titles == ["3", "2", "1", BREAKOUT_ID]
    # Nothing of a geometry but its numbers is on the page.
    for never in ("<script>alert(", "<img src=x", "alert(3)", "alert(4)", "onload"):
        assert never not in reply.text, never
    assert set(re.findall(r"<([a-z]+)", svg)) == {
        "svg",
        "line",
        "text",
        "path",
        "polyline",
        "circle",
        "title",
    }
    for value in re.findall(r' (?:cx|cy|x1|y1|x2|y2|x|y|points|d)="([^"]*)"', svg):
        assert re.fullmatch(r"[-0-9., MLZ]+", value), value
    no_other_origin(reply.text)

    # The other index's field: legacy pairs, as an array and as a document.
    legacy = page(sampled, "/db/survey/places/geo?field=legacy&size=500")
    assert '<option value="legacy" selected>legacy (2d)</option>' in legacy.text
    assert '<option value="500" selected>' in legacy.text
    assert plot_of(legacy.text).count("<circle ") == 2
    assert legacy.text.count("<td>legacy point</td>") == 2
    # A field with no geo index is not one the address can choose.
    other = page(sampled, "/db/survey/places/geo?field=note&size=3")
    assert '<option value="loc" selected>' in other.text
    assert '<option value="200" selected>' in other.text
    assert open_cursors(sampled.client) == before

    # No geo index: nothing is drawn, and the page says what it needs.
    plain = page(sampled, "/db/survey/many/geo")
    assert plain.status == 200 and 'id="geo-no-index"' in plain.text and "<svg" not in plain.text
    assert 'href="/db/survey/many/indexes"' in plain.text
    refused = fetch(
        sampled.base + "/db/survey/places/geo",  # type: ignore[operator]
        headers={"X-Admin-Token": sampled.token or ""},
        method="POST",
    )
    assert refused.status == 405 and refused.headers["Allow"] == "GET, HEAD"


def test_the_schema_and_geo_pages_need_the_token(sampled: Server) -> None:
    assert sampled.base
    for path in ("/db/survey/types/schema", "/db/survey/places/geo"):
        assert fetch(sampled.base + path).status == 401, path


def test_under_auth_the_schema_and_geo_pages_are_reads_of_the_user(secured: Server) -> None:
    assert secured.base and secured.token
    with as_root(secured) as root:
        for name in ("shop", "ledger"):
            root[name]["spots"].create_index([("loc", "2dsphere")])
            root[name]["spots"].insert_one({"_id": 1, "loc": [1, 2], "secret-field": 1})
    pages = [
        f"/db/{name}/spots/{kind}" for name in ("shop", "ledger") for kind in ("schema", "geo")
    ]
    for path in pages:
        reply = fetch(secured.base + path, headers=token_cookie(secured))
        assert reply.status == 303 and reply.headers["Location"] == "/login", path

    # `reader` reads `shop`: its pages are served. `ledger` is not its to
    # read: the server's refusal of the page's own command, with a 403.
    session = log_in(secured, "reader", "reader-pw")
    for path in pages[:2]:
        reply = fetch(secured.base + path, headers=session)
        assert reply.status == 200 and error_of(reply) == [], path
        assert "<strong>1</strong> sampled" in reply.text, path
    for path, command in zip(pages[2:], ("aggregate", "listIndexes"), strict=True):
        reply = fetch(secured.base + path, headers=session)
        assert reply.status == 403, (path, error_of(reply))
        (error,) = error_of(reply)
        assert error.startswith(
            f'not authorized on ledger to execute command {{ {command}: "spots"'
        ), error
        assert '<aside class="sidebar">' in reply.text and "reader@admin" in reply.text
        assert "secret-field" not in reply.text and "<svg" not in reply.text, path
    with as_reader(secured) as reader:
        # The server's words: what it says to a driver that asks the same.
        with pytest.raises(pymongo.errors.OperationFailure) as refused:
            list(reader["ledger"]["spots"].aggregate([{"$sample": {"size": 100}}]))
        assert refused.value.code == 13

    admin_session = log_in(secured, "root", "root-pw")
    for path in pages:
        reply = fetch(secured.base + path, headers=admin_session)
        assert reply.status == 200 and error_of(reply) == [], path
