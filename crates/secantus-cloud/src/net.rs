//! Client connections: plain or TLS, and which database one names.

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

use crate::catalogue::DbId;
use crate::config::TlsFiles;

/// The first byte of a TLS record that opens a handshake. A PostgreSQL startup
/// packet begins with a zero, but a MongoDB message may begin with this byte
/// (its length's lowest), so that wire looks at the byte after it as well.
pub const TLS_HANDSHAKE: u8 = 0x16;

/// The ALPN name of a client that opens TLS at once, with no `SSLRequest`.
/// PostgreSQL requires it of one.
const POSTGRESQL_ALPN: &[u8] = b"postgresql";

pub enum Client {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

macro_rules! on_stream {
    ($self:expr, $s:ident => $call:expr) => {
        match $self.get_mut() {
            Client::Plain($s) => {
                let $s = Pin::new($s);
                $call
            }
            Client::Tls($s) => {
                let $s = Pin::new($s.as_mut());
                $call
            }
        }
    };
}

impl AsyncRead for Client {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        on_stream!(self, s => s.poll_read(cx, buf))
    }
}

impl AsyncWrite for Client {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        on_stream!(self, s => s.poll_write(cx, buf))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        on_stream!(self, s => s.poll_flush(cx))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        on_stream!(self, s => s.poll_shutdown(cx))
    }
}

impl Client {
    /// The host name a TLS client asked for.
    pub fn server_name(&self) -> Option<&str> {
        match self {
            Client::Plain(_) => None,
            Client::Tls(s) => s.get_ref().1.server_name(),
        }
    }

    pub fn is_tls(&self) -> bool {
        matches!(self, Client::Tls(_))
    }
}

/// How both wires accept TLS.
#[derive(Clone)]
pub struct Tls {
    plain: TlsAcceptor,
    /// For a PostgreSQL client that opens with TLS.
    direct: TlsAcceptor,
}

impl Tls {
    pub fn load(files: &TlsFiles) -> io::Result<Tls> {
        let named = |path: &Path, e: &dyn std::fmt::Display| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}: {e}", path.display()),
            )
        };
        let open = |path: &Path| {
            std::fs::File::open(path)
                .map(io::BufReader::new)
                .map_err(|e| named(path, &e))
        };
        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut open(&files.cert)?)
            .collect::<Result<_, _>>()
            .map_err(|e| named(&files.cert, &e))?;
        let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut open(&files.key)?)
            .map_err(|e| named(&files.key, &e))?
            .ok_or_else(|| named(&files.key, &"no private key in it"))?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| named(&files.cert, &e))?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| named(&files.cert, &e))?;
        let plain = TlsAcceptor::from(Arc::new(config.clone()));
        config.alpn_protocols = vec![POSTGRESQL_ALPN.to_vec()];
        Ok(Tls {
            plain,
            direct: TlsAcceptor::from(Arc::new(config)),
        })
    }

    pub async fn accept(&self, stream: TcpStream) -> io::Result<Client> {
        Ok(Client::Tls(Box::new(self.plain.accept(stream).await?)))
    }

    /// A PostgreSQL client that sent no `SSLRequest`. As PostgreSQL does,
    /// refuse one that does not say by ALPN which protocol it speaks.
    pub async fn accept_direct(&self, stream: TcpStream) -> io::Result<Client> {
        let stream = self.direct.accept(stream).await?;
        if stream.get_ref().1.alpn_protocol() != Some(POSTGRESQL_ALPN) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "direct SSL connection without ALPN",
            ));
        }
        Ok(Client::Tls(Box::new(stream)))
    }
}

/// Who a client says it is: the user, and the database if it named one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub user: String,
    pub database: Option<DbId>,
}

/// The rules of `tasks/plan-agent-cloud.md`, "Naming a database in a
/// connection": the TLS server name, then the user name, then `option`,
/// PostgreSQL's startup option.
pub fn name_database(
    server_name: Option<&str>,
    domain: Option<&str>,
    user: &str,
    option: Option<&str>,
) -> Named {
    let by_host = server_name.zip(domain).and_then(|(host, domain)| {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        DbId::parse(host.strip_suffix(domain)?.strip_suffix('.')?)
    });
    let by_user = user
        .rsplit_once('.')
        .and_then(|(user, id)| Some((user, DbId::parse(id)?)));
    let (user, by_user) = match by_user {
        // `app.<id>` at `<id>.<domain>` says the same thing twice. Naming
        // another database than the host does is a user of that name.
        Some((user, id)) if by_host.is_none() || by_host.as_ref() == Some(&id) => (user, Some(id)),
        _ => (user, None),
    };
    Named {
        user: user.to_owned(),
        database: by_host.or(by_user).or_else(|| option.and_then(DbId::parse)),
    }
}

/// Read what there is into `buf`, up to `most` bytes. 0 is the end.
pub async fn read_some<R: AsyncRead + Unpin>(
    from: &mut R,
    buf: &mut Vec<u8>,
    most: usize,
) -> io::Result<usize> {
    buf.reserve(most);
    from.take(most as u64).read_buf(buf).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_name_then_the_user_then_the_option() {
        let (a, b, c) = (DbId::random(), DbId::random(), DbId::random());
        let named = |host: Option<String>, user: &str, option: Option<&str>| {
            let n = name_database(host.as_deref(), Some("db.example.com"), user, option);
            (n.user, n.database)
        };
        let host = Some(format!("{}.db.example.com", a.as_str().to_uppercase()));
        let dotted = format!("app.{b}");
        assert_eq!(
            named(host.clone(), "app", Some(c.as_str())),
            ("app".into(), Some(a.clone()))
        );
        assert_eq!(
            named(host.clone(), &format!("app.{a}"), None),
            ("app".into(), Some(a.clone()))
        );
        assert_eq!(named(host, &dotted, None), (dotted.clone(), Some(a)));
        for host in [
            None,
            Some("db.example.com".into()),
            Some("127.0.0.1".into()),
            Some(format!("{c}.elsewhere.com")),
            Some(format!("x.{c}.db.example.com")),
        ] {
            assert_eq!(
                named(host, &dotted, Some(c.as_str())),
                ("app".into(), Some(b.clone()))
            );
        }
        assert_eq!(
            named(None, "a.b", Some(c.as_str())),
            ("a.b".into(), Some(c))
        );
        assert_eq!(named(None, "app", None), ("app".into(), None));
    }
}
