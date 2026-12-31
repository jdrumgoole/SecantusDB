# secantus-pg

A **single-node PostgreSQL server**: it speaks the real PostgreSQL wire
protocol on a real TCP socket, parses SQL with PostgreSQL's own grammar
(libpg_query), and stores rows in WiredTiger. Any PostgreSQL driver connects
to it as it would to `postgres`.

Building it compiles WiredTiger and libpg_query from source, which needs
**CMake, a C compiler and libclang**. The first build takes a few minutes as a
test dependency. `cargo install` builds with link-time optimisation and takes
about ten. If you only want the binary, `cargo binstall secantus-pg` fetches a
prebuilt one (Linux x86_64, macOS arm64) with no toolchain. The prebuilt one
is also the fastest: it is built with a profile that `cargo install` cannot
have. `pip install SecantusDB` also installs a prebuilt `secantusd-pg` (and
`secantusd-mdb`) on your `PATH`, with no Rust toolchain.

## Embedded in a Rust program

```toml
[dev-dependencies]
secantus-pg = { version = "0.1.0-beta.24", default-features = false }  # library only
```

```rust,ignore
#[tokio::test]
async fn selects_one() {
    let server = secantus_pg::PgServer::start().unwrap(); // temp store, free port
    let (client, conn) = tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let one: i32 = client.query_one("SELECT 1", &[]).await.unwrap().get(0);
    assert_eq!(one, 1);
    // dropping `server` stops it and removes its store -- safe inside a runtime
}
```

`PgServer::builder()` sets a persistent store (`.storage_path(..)`), a port,
extra databases (`.databases(["app"])`), the WiredTiger cache, and a TLS
certificate and key (`.tls("server.crt", "server.key")`, or
`.tls_config(..)` with a `TlsConfig` for client certificates and for
refusing a connection that is not TLS). `.dsn()` is
the libpq key/value form, `.url()` the `postgresql://` form.

## The binary

```sh
cargo install secantus-pg --version 0.1.0-beta.24   # a pre-release: cargo needs the version
secantusd-pg ./pg-data 127.0.0.1:5433   # storage path, bind address
```

`--tls-cert-file server.crt --tls-key-file server.key` (PEM)
offers TLS: a client that asks for it gets it, and one that does not is still
served in the clear. A password login over TLS is offered SCRAM channel
binding (`SCRAM-SHA-256-PLUS`).

Three more options stand in for the `pg_hba.conf` this server does not have.
They and channel binding are in 0.1.0-beta.10 and later.

| option | what it does | PostgreSQL's equivalent |
| --- | --- | --- |
| `--tls-require` | refuses a connection that is not TLS | only `hostssl` lines |
| `--tls-ca-file ca.pem` | asks a TLS client for a certificate; one it sends must be signed by this CA | `ssl_ca_file` |
| `--tls-client-cert verify-ca` | a certificate must be sent | `clientcert=verify-ca` |
| `--tls-client-cert verify-full` | and its common name must be the user name, beside the password | `clientcert=verify-full` |
| `--tls-client-cert cert` | the same, and no password is asked for | the `cert` method |

`--tls-client-cert` needs `--tls-ca-file` and refuses a connection that is
not TLS. `pg_stat_ssl` shows each connection's protocol, cipher and client
certificate.

Since 0.1.0-beta.12: `--tls-crl-file crl.pem` (`ssl_crl_file`) refuses a
client certificate a revocation list names; `--tls-client-name DN`
(`clientname=DN`) compares the certificate's whole subject, as in
`CN=alice,O=Example`, in place of its common name; and `--tls-ident-file
pg_ident.conf --tls-user-map NAME` (`map=NAME`) lets a certificate log in
as the roles a user name map gives it. The files are read again on SIGHUP
and on `select pg_reload_conf()`. From Rust these are
`TlsConfig::crl_file`, `client_name` and `user_map`, and
`PgServer::reload`. A key with a passphrase needs
`--tls-key-passphrase-command CMD` (PostgreSQL's `ssl_passphrase_command`).

`--hba-file pg_hba.conf` (`PgBuilder::hba_file`, since 0.1.0-beta.12) takes
a `pg_hba.conf` in place of those options: the first line that matches a
connection's type, database, user and address says how it must prove who it
is, and a connection no line matches is refused. It reads `host`,
`hostssl` and `hostnossl`; the `trust`, `reject`, `scram-sha-256`, `md5`,
`password` and `cert` methods; `clientcert=`, `clientname=` and `map=` (with
`--ident-file`). A line it cannot apply, such as an `ldap` method, stops
the server from starting. Without `--hba-file`, a `pg_hba.conf` (and
`pg_ident.conf`) in the data directory is read instead, as PostgreSQL reads
its default files.

A user name there is no role for is refused, as PostgreSQL refuses a role
that does not exist: it is asked for a password and none it gives is right.
Connect as `postgres` (a role with no password, so it needs none), create
the role first, or start the server with `--trust-unknown-users`
(`PgBuilder::trust_unknown_users`), which lets such a user in without a
password. Until 0.1.0-beta.17 such users were trusted by default, and
`--refuse-unknown-users` (now accepted and ignored) refused them.

Prebuilt binaries are on the
[GitHub releases](https://github.com/jdrumgoole/SecantusDB/releases)
(`secantusd-pg-v*`).

Project home and documentation: <https://secantusdb.com>.

## Licence

GPL-2.0-only. WiredTiger, which this links statically, is GPL v2 or v3.
