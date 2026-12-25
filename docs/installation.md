# Installation

SecantusDB is two servers, `secantusd-mdb` (MongoDB wire protocol) and
`secantusd-pg` (PostgreSQL wire protocol, beta), both written in Rust over
WiredTiger. There are three ways to get them; all three give you the same
binaries.

| Channel | Gives you | Needs |
| --- | --- | --- |
| [PyPI](#from-pypi) — `pip install SecantusDB` | both servers, prebuilt, plus the `secantusdb` Python package, which runs them from Python | Python 3.10+; Linux x86_64 or macOS arm64 |
| [crates.io](#from-cratesio) — `cargo install` | each server built from source, and each as a Rust library | a Rust toolchain, CMake, a C compiler |
| [GitHub Releases](#prebuilt-binaries) | prebuilt archives of each server | nothing |

## From PyPI

```bash
pip install SecantusDB
```

The wheel carries the two Rust servers as prebuilt binaries and the
`secantusdb` Python package, whose `MongoServer` runs the MongoDB server
inside your Python process ([Python launcher API](launcher-api.md)). It needs Python 3.10 or newer and is published for:

- Linux x86_64 (glibc; the wheel tag names the minimum glibc version)
- macOS arm64 (Apple Silicon)

| command | server |
| --- | --- |
| `secantusd-mdb` | MongoDB wire |
| `secantusd-pg` | PostgreSQL wire (beta) |

Both commands go on your `PATH`, so you can run either as a daemon:

```bash
secantusd-mdb --port 27017 --storage-path ./secantus-data
secantusd-pg ./secantus-pg-data 127.0.0.1:5432
```

From Python, the `secantusdb` package starts either server on a free port with
a temporary data directory:

```python
from secantusdb import MongoServer, PostgresServer

with MongoServer() as mongo:        # mongo.uri  -> pymongo.MongoClient(...)
    ...
with PostgresServer() as pg:        # pg.dsn     -> psycopg.connect(...)
    ...
```

Pass `storage_path=` to keep the data after the server stops, and `port=` to
choose the port. The wheel's version is the MongoDB server's; the PostgreSQL
server in it is the newest `secantusd-pg` release when the wheel was built
(`secantusd-pg --version` prints it). There is no sdist.

## From crates.io

Each server is a crate that installs a daemon and is also a Rust library:

| Crate | Installs | Library |
| --- | --- | --- |
| [`secantus-mdb`](https://crates.io/crates/secantus-mdb) | `secantusd-mdb` | `secantus_mdb::Server` |
| [`secantus-pg`](https://crates.io/crates/secantus-pg) | `secantusd-pg` | `secantus_pg::PgServer` |

```bash
cargo install secantus-mdb --version 0.5.3-beta.200   # MongoDB: the `secantusd-mdb` daemon
cargo install secantus-pg  --version 0.1.0-beta.21   # PostgreSQL: the `secantusd-pg` daemon
secantusd-mdb --version
```

Both crates are pre-releases, so `cargo install` needs `--version`: without it
cargo stops at "nothing to install". Take the current version from each
crate's page on crates.io.

Building compiles WiredTiger (and, for `secantus-pg`, libpg_query) from
source, which needs a Rust toolchain (the crates declare `rust-version =
"1.98"`), **CMake and a C compiler**; `secantus-pg` also needs **libclang**.
The first build takes a few minutes; `cargo install` uses link-time
optimisation, so budget about ten for the PostgreSQL server. If you only want
the binary, `cargo binstall secantus-mdb` / `cargo binstall secantus-pg` fetch
the prebuilt one from GitHub Releases where one exists for your platform and
build from source otherwise.

To run a server inside a Rust program, add the crate as a dependency and start
it in-process:

```toml
[dependencies]
secantus-mdb = "0.5.3-beta.200"     # or secantus-pg = { version = "0.1.0-beta.21", default-features = false }
```

```rust
let server = secantus_mdb::Server::start()?;   // temporary store, OS-assigned port
let uri = server.uri();                        // hand this to the mongodb driver
```

`Server::builder()` sets a persistent store, a port, authentication, TLS and
the WiredTiger cache: see
[Embedded in your application](embedded.md).
`secantus_pg::PgServer` has the same shape (`start()`, `builder()`, `dsn()`,
`url()`): see
[The PostgreSQL server](postgres-server.md#embedding-in-a-rust-program).

## Prebuilt binaries

Standalone archives, with WiredTiger statically linked and no other runtime
dependency, are attached to the releases on
[GitHub Releases](https://github.com/jdrumgoole/SecantusDB/releases):

| Server | Release tag | Archive | Platforms |
| --- | --- | --- | --- |
| MongoDB | `secantusdb-v<version>` | `secantusdb-<version>-<target>.tar.gz` | Linux x86_64, macOS arm64, Windows x86_64 (a `.zip` too from the release after 0.5.3-beta.197) |
| PostgreSQL | `secantusd-pg-v<version>` | `secantusd-pg-<version>-<target>.tar.gz` | Linux x86_64, macOS arm64, and from the release after 0.1.0-beta.21 Windows x86_64 (with a `.zip` too) |

`<target>` is the Rust target triple: `x86_64-unknown-linux-gnu`,
`aarch64-apple-darwin` or `x86_64-pc-windows-msvc`. Each archive has a
`.sha256` file beside it. Download, verify, extract, run:

```bash
tag="secantusdb-v<version>"
base="https://github.com/jdrumgoole/SecantusDB/releases/download/$tag"
curl -LO "$base/secantusdb-<version>-x86_64-unknown-linux-gnu.tar.gz"
curl -LO "$base/secantusdb-<version>-x86_64-unknown-linux-gnu.tar.gz.sha256"
shasum -a 256 -c secantusdb-<version>-x86_64-unknown-linux-gnu.tar.gz.sha256
tar xzf secantusdb-<version>-x86_64-unknown-linux-gnu.tar.gz
./secantusdb-<version>-x86_64-unknown-linux-gnu/secantusd-mdb --version
```

Every `secantusd-mdb` archive is smoke-tested in CI before release: the
workflow boots the binary and runs a full `pymongo` CRUD round-trip against
it ([MongoDB server releases](releases.md)).

On **Windows**, `tar` ships with Windows 10 and later, so the `.tar.gz`
unpacks from PowerShell and you run `secantusd-mdb.exe`. (The `.zip`, from
the first release after 0.5.3-beta.197, has the same contents and opens in
Explorer; earlier releases built the `.zip` but never attached it.)

```powershell
$tag = "secantusdb-v0.5.3-beta.197"
$stem = "secantusdb-0.5.3-beta.197-x86_64-pc-windows-msvc"
$base = "https://github.com/jdrumgoole/SecantusDB/releases/download/$tag"
Invoke-WebRequest "$base/$stem.tar.gz" -OutFile "$stem.tar.gz"
Invoke-WebRequest "$base/$stem.tar.gz.sha256" -OutFile "$stem.tar.gz.sha256"
# The .sha256 is in the `<hash>  <filename>` format shasum/sha256sum print:
(Get-FileHash "$stem.tar.gz" -Algorithm SHA256).Hash -eq `
  ((Get-Content "$stem.tar.gz.sha256") -split '\s+')[0].ToUpper()
tar xzf "$stem.tar.gz"                 # unpacks into .\$stem\
& ".\$stem\secantusd-mdb.exe" --version
```

The Windows builds link the C runtime statically, so they need no Visual C++
redistributable — the `.exe` runs on a clean machine. They are built as the
Linux and macOS archives are, with link-time optimisation and a profile
collected from the binary on the build machine.

On a platform none of these cover (Linux on arm64), build from crates.io.

## Development install

For working on SecantusDB itself, clone the repository. `uv` manages the
Python environment the build and test tasks run in, and `./inv` runs them:

```bash
git clone https://github.com/jdrumgoole/SecantusDB.git
cd SecantusDB
git submodule update --init --recursive   # vendor/wiredtiger
./inv sync                                # the Python environment; builds the vendored WiredTiger
./inv rust-binary-build                   # secantusd-mdb (debug)
./inv rust-pgserver-build                 # secantusd-pg (debug)
```

A development clone builds WiredTiger from source, so a Rust toolchain,
`cmake`, `ninja`, `swig`, a C/C++ compiler and libclang (for the WiredTiger
FFI bindgen) must be installed. The build compiles the vendored WiredTiger
(`vendor/wiredtiger`, mongodb-8.2.11: WiredTiger 12.0, as `mongod` 8.2 ships
it) and statically links it, so the resulting binary is self-contained.

The MongoDB server's binary crate is `crates/secantusdb` (its own Cargo
workspace, since it links WiredTiger). To build a release binary with cargo
alone:

```bash
cargo build --release --manifest-path crates/secantusdb/Cargo.toml
# → crates/secantusdb/target/release/secantusd-mdb
```

Common workflows:

```bash
./inv rust-gate            # fmt, clippy and tests for the Rust servers
./inv fmt                  # ruff format (the Python test and tool code)
./inv lint                 # ruff check
./inv docs                 # build these docs (warnings are errors)
```

Tests start real servers on real WiredTiger storage: each uses port `0` and
its own temporary data directory, so they run in parallel without sharing
state.
