//! Integration test for the R5c TLS transport: bind a TLS-enabled Rust server
//! with a self-signed cert (via `rcgen`) over a fake storage, connect a rustls
//! client, and run a `hello` handshake end-to-end over the encrypted channel.
//!
//! Pure WT-free: the server crate links no WiredTiger, so this runs in the
//! `rust` CI job and the dev sandbox.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use bson::{doc, Document};
use secantus_commands::storage::{RawHint, Storage, StorageError, UpdateOutcome};
use secantus_commands::CursorRegistry;
use secantus_server::{bind, ServerConfig, TlsOptions};

/// A do-nothing storage — `hello` never touches it, but `bind` needs one.
struct NoStorage;

impl Storage for NoStorage {
    fn insert(
        &self,
        _db: &str,
        _coll: &str,
        _docs: Vec<Vec<u8>>,
        _ordered: bool,
    ) -> Result<(usize, Vec<Document>), StorageError> {
        Ok((0, Vec::new()))
    }
    fn update_matching(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
        _update: &Document,
        _multi: bool,
        _upsert: bool,
    ) -> Result<UpdateOutcome, StorageError> {
        Ok(UpdateOutcome::default())
    }
    fn delete_matching(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
        _limit: usize,
    ) -> Result<usize, StorageError> {
        Ok(0)
    }
    fn count_matching(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
    ) -> Result<usize, StorageError> {
        Ok(0)
    }
    fn find(
        &self,
        _db: &str,
        _coll: &str,
        _filter: &Document,
        _sort: Option<&Document>,
        _hint: Option<RawHint<'_>>,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        Ok(Vec::new())
    }
}

/// Write a self-signed cert + key for `localhost` into `dir`, return their paths.
fn write_self_signed(dir: &std::path::Path) -> (String, String) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, certified.cert.pem()).unwrap();
    std::fs::write(&key_path, certified.key_pair.serialize_pem()).unwrap();
    (
        cert_path.to_str().unwrap().to_string(),
        key_path.to_str().unwrap().to_string(),
    )
}

/// Build a rustls client that trusts `cert_pem`.
fn client_config(cert_pem: &str) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    let mut reader = std::io::BufReader::new(std::fs::File::open(cert_pem).unwrap());
    for cert in rustls_pemfile::certs(&mut reader) {
        roots.add(cert.unwrap()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

/// Build a client OP_MSG request frame carrying `body`.
fn op_msg_request(request_id: i32, body: &Document) -> Vec<u8> {
    let mut body_bytes = Vec::new();
    body.to_writer(&mut body_bytes).unwrap();
    // response_to = 0 for a request; reuse the reply builder (same wire shape).
    secantus_wire::build_op_msg_reply(0, request_id, &body_bytes, 0)
}

/// Read one framed reply from `stream` and return its kind-0 body document.
fn read_op_msg_reply<S: Read>(stream: &mut S) -> Document {
    let mut header = [0u8; secantus_wire::HEADER_SIZE];
    stream.read_exact(&mut header).unwrap();
    let h = secantus_wire::Header::unpack(&header).unwrap();
    let mut body = vec![0u8; h.body_len().unwrap()];
    stream.read_exact(&mut body).unwrap();
    match secantus_wire::parse_body(h.op_code, &body).unwrap() {
        secantus_wire::Op::Msg(msg) => Document::from_reader(&mut &msg.body[..]).unwrap(),
        _ => panic!("expected OP_MSG reply"),
    }
}

#[test]
fn tls_hello_roundtrip() {
    let tmp = std::env::temp_dir().join(format!("secantus-tls-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let (cert, key) = write_self_signed(&tmp);

    let config = ServerConfig {
        replica_set_name: None,
        require_auth: false,
        tls: Some(TlsOptions {
            cert_file: cert.clone(),
            key_file: key,
            ca_file: None,
            require_client_cert: false,
        }),
        ..ServerConfig::default()
    };
    let storage: Arc<dyn Storage> = Arc::new(NoStorage);
    let cursors = Arc::new(CursorRegistry::new());
    let mut server = bind("127.0.0.1:0", config, storage, cursors).unwrap();
    let addr = server.address();

    // Connect a rustls client over TCP and run `hello` through the TLS channel.
    let client_cfg = client_config(&cert);
    let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut conn = rustls::ClientConnection::new(client_cfg, server_name).unwrap();
    let mut sock = TcpStream::connect(addr).unwrap();
    let mut tls = rustls::Stream::new(&mut conn, &mut sock);

    let req = op_msg_request(1, &doc! {"hello": 1, "$db": "admin"});
    tls.write_all(&req).unwrap();
    tls.flush().unwrap();

    let reply = read_op_msg_reply(&mut tls);
    assert_eq!(reply.get_f64("ok").unwrap(), 1.0, "{reply:?}");
    assert!(reply.get_bool("isWritablePrimary").unwrap());

    server.stop();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The admin console (`secantus-mdb-admin`) is a wire client of the server:
/// `tls=true` in its connection string reaches a TLS server when the
/// certificate is one it was told to trust (`tlsCAFile`), or when it was
/// told not to check (`tlsAllowInvalidCertificates`). A certificate it was
/// not told to trust, a certificate for another host name, and a plain
/// connection to a TLS port are each a console that does not start.
#[test]
fn the_admin_console_connects_over_tls() {
    use secantus_admin::wire::{Target, WireBackend};
    use secantus_admin::Backend;

    let tmp = std::env::temp_dir().join(format!("secantus-tls-admin-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let (cert, key) = write_self_signed(&tmp);
    let other = tmp.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let (other_cert, _) = write_self_signed(&other);

    let config = ServerConfig {
        replica_set_name: None,
        require_auth: false,
        tls: Some(TlsOptions {
            cert_file: cert.clone(),
            key_file: key,
            ca_file: None,
            require_client_cert: false,
        }),
        ..ServerConfig::default()
    };
    let storage: Arc<dyn Storage> = Arc::new(NoStorage);
    let cursors = Arc::new(CursorRegistry::new());
    let mut server = bind("127.0.0.1:0", config, storage, cursors).unwrap();
    let port = server.address().port();
    // A path as a connection string's option value: percent-encoded.
    let encoded = |path: &str| {
        path.bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    let open = |uri: String| WireBackend::open(Target::parse(&uri).unwrap(), None);

    // The certificate is for `localhost`, and trusted by name.
    let trusted = open(format!(
        "mongodb://localhost:{port}/?tls=true&tlsCAFile={}",
        encoded(&cert)
    ))
    .unwrap();
    assert!(trusted.server_info().tls_enabled);
    let reply = trusted
        .connect()
        .run_command("admin", &doc! {"ping": 1})
        .unwrap();
    assert_eq!(reply.get_f64("ok").unwrap(), 1.0, "{reply:?}");
    // A second connection of the same console is TLS too.
    let again = trusted
        .connect()
        .run_command("admin", &doc! {"hello": 1})
        .unwrap();
    assert!(again.get_bool("isWritablePrimary").unwrap(), "{again:?}");

    // Told not to check: any certificate, at any name.
    let unchecked = open(format!(
        "mongodb://127.0.0.1:{port}/?tls=true&tlsAllowInvalidCertificates=true"
    ))
    .unwrap();
    let reply = unchecked
        .connect()
        .run_command("admin", &doc! {"ping": 1})
        .unwrap();
    assert_eq!(reply.get_f64("ok").unwrap(), 1.0, "{reply:?}");

    // Another authority's certificate is not this server's.
    let refused = open(format!(
        "mongodb://localhost:{port}/?tls=true&tlsCAFile={}",
        encoded(&other_cert)
    ));
    assert!(refused.is_err(), "an untrusted certificate was accepted");
    // The right authority, the wrong name: refused, unless told otherwise.
    let by_address = format!(
        "mongodb://127.0.0.1:{port}/?tls=true&tlsCAFile={}",
        encoded(&cert)
    );
    assert!(
        open(by_address.clone()).is_err(),
        "a certificate for another name was accepted"
    );
    open(format!("{by_address}&tlsAllowInvalidHostnames=true")).unwrap();
    // A plain connection to a TLS port.
    assert!(open(format!("mongodb://127.0.0.1:{port}")).is_err());

    drop((trusted, unchecked));
    server.stop();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// RM-690: the Unix domain socket beside TCP.
#[cfg(unix)]
mod unix_socket {
    use super::*;
    use secantus_server::UnixSocketOptions;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::time::Duration;

    /// A directory of the test's own, with a name short enough for a
    /// socket's path (104 bytes on macOS).
    fn short_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/sx{}{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn start(addr: &str, config: ServerConfig) -> std::io::Result<secantus_server::RunningServer> {
        bind(
            addr,
            config,
            Arc::new(NoStorage),
            Arc::new(CursorRegistry::new()),
        )
    }

    fn in_dir(dir: &std::path::Path) -> Option<UnixSocketOptions> {
        Some(UnixSocketOptions {
            prefix: dir.to_path_buf(),
            ..UnixSocketOptions::default()
        })
    }

    fn connect(path: &std::path::Path) -> UnixStream {
        let sock = UnixStream::connect(path).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        sock
    }

    /// An embedder gives no option, and its server has mongod's socket
    /// (Joe, 2026-12-01). `stop` removes the file.
    #[test]
    fn an_embedded_server_has_the_socket_by_default() {
        let mut server = start("127.0.0.1:0", ServerConfig::default()).unwrap();
        let path = PathBuf::from(format!("/tmp/mongodb-{}.sock", server.address().port()));
        let mut sock = connect(&path);
        sock.write_all(&op_msg_request(1, &doc! {"whatsmyuri": 1, "$db": "admin"}))
            .unwrap();
        let reply = read_op_msg_reply(&mut sock);
        assert_eq!(
            reply.get_str("you"),
            Ok("anonymous unix socket:27017"),
            "{reply:?}"
        );
        server.stop();
        assert!(!path.exists());
    }

    /// A server that cannot have the TCP port leaves the socket of the one
    /// that has it, which still answers on it.
    #[test]
    fn a_busy_port_leaves_the_running_servers_socket() {
        let dir = short_dir("b");
        let config = ServerConfig {
            unix_socket: in_dir(&dir),
            ..ServerConfig::default()
        };
        let mut server = start("127.0.0.1:0", config.clone()).unwrap();
        let addr = server.address();
        let second = start(&addr.to_string(), config).err().expect("a busy port");
        assert_eq!(second.kind(), std::io::ErrorKind::AddrInUse);
        let mut sock = connect(&dir.join(format!("mongodb-{}.sock", addr.port())));
        sock.write_all(&op_msg_request(1, &doc! {"hello": 1, "$db": "admin"}))
            .unwrap();
        assert_eq!(read_op_msg_reply(&mut sock).get_f64("ok"), Ok(1.0));
        server.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The socket follows TCP's TLS rule, as mongod's does under
    /// `requireTLS` (measured 8.2.11, 2026-12-01): TLS is served, and a
    /// plain request is closed without an answer.
    #[test]
    fn tls_is_required_over_the_socket_too() {
        let dir = short_dir("t");
        let (cert, key) = write_self_signed(&dir);
        let config = ServerConfig {
            tls: Some(TlsOptions {
                cert_file: cert.clone(),
                key_file: key,
                ca_file: None,
                require_client_cert: false,
            }),
            unix_socket: in_dir(&dir),
            ..ServerConfig::default()
        };
        let mut server = start("127.0.0.1:0", config).unwrap();
        let path = dir.join(format!("mongodb-{}.sock", server.address().port()));
        let hello = op_msg_request(1, &doc! {"hello": 1, "$db": "admin"});

        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut conn = rustls::ClientConnection::new(client_config(&cert), name).unwrap();
        let mut sock = connect(&path);
        let mut tls = rustls::Stream::new(&mut conn, &mut sock);
        tls.write_all(&hello).unwrap();
        tls.flush().unwrap();
        assert_eq!(read_op_msg_reply(&mut tls).get_f64("ok"), Ok(1.0));

        let mut plain = connect(&path);
        plain.write_all(&hello).unwrap();
        // A TLS alert may come before the close; a reply to `hello` may not.
        let mut answer = Vec::new();
        match plain.read_to_end(&mut answer) {
            Ok(_) => {}
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "{e}"),
        }
        assert!(answer.len() < secantus_wire::HEADER_SIZE, "{answer:?}");
        server.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
