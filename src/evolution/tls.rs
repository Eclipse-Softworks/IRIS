//! Native TLS 1.2 / 1.3 and mutual TLS (mTLS) transport for `iris evolve-serve`
//! and `iris service-daemon`.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};
use sha2::{Digest, Sha256};

/// The `ring` crypto provider of `rustls`, made once per process and given to
/// every TLS configuration. rustls 0.23.48 deprecated it because `ring` has no
/// post-quantum key exchange; IRIS keeps `ring`, which builds without a C
/// toolchain, until it moves to `aws-lc-rs`. This is the one place that names it.
pub fn crypto_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            Arc::new(provider)
        })
        .clone()
}

/// Also make it the process default, for code that asks rustls for one.
pub fn ensure_crypto_provider() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let _ = CryptoProvider::install_default((*crypto_provider()).clone());
    });
}

/// Server-side TLS / mTLS configuration backed by `rustls`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsServerConfig {
    pub cert_pem: PathBuf,
    pub key_pem: PathBuf,
    pub client_ca_pem: Option<PathBuf>,
    pub require_client_cert: bool,
}

/// A server configuration with the provider and rustls's default versions.
fn server_builder() -> Result<rustls::ConfigBuilder<ServerConfig, rustls::WantsVerifier>, String> {
    ServerConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol versions: {e}"))
}

impl TlsServerConfig {
    /// Load PEM certificates, private key, and optional client CA roots into a
    /// verified `rustls::ServerConfig`.
    pub fn build_server_config(&self) -> Result<Arc<ServerConfig>, String> {
        ensure_crypto_provider();
        let certs = load_certs(&self.cert_pem)?;
        let key = load_private_key(&self.key_pem)?;

        let builder = if let Some(ca_path) = &self.client_ca_pem {
            let ca_certs = load_certs(ca_path)?;
            let mut roots = RootCertStore::empty();
            for cert in ca_certs {
                roots.add(cert).map_err(|e| {
                    format!(
                        "invalid client CA certificate in '{}': {e}",
                        ca_path.display()
                    )
                })?;
            }
            let verifier_builder =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), crypto_provider());
            let verifier = if self.require_client_cert {
                verifier_builder
                    .build()
                    .map_err(|e| format!("failed to build mTLS client verifier: {e}"))?
            } else {
                verifier_builder
                    .allow_unauthenticated()
                    .build()
                    .map_err(|e| format!("failed to build optional mTLS client verifier: {e}"))?
            };
            server_builder()?.with_client_cert_verifier(verifier)
        } else if self.require_client_cert {
            return Err(
                "require_client_cert is enabled, but no --tls-client-ca was provided".to_owned(),
            );
        } else {
            server_builder()?.with_no_client_auth()
        };

        let mut cfg = builder
            .with_single_cert(certs, key)
            .map_err(|e| format!("failed to configure TLS server identity: {e}"))?;
        cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }
}

pub fn load_certs(path: &PathBuf) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("cannot open TLS certificate '{}': {e}", path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("invalid PEM certificate in '{}': {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("no PEM certificates found in '{}'", path.display()));
    }
    Ok(certs)
}

pub fn load_private_key(path: &PathBuf) -> Result<PrivateKeyDer<'static>, String> {
    PrivateKeyDer::from_pem_file(path)
        .map_err(|e| format!("invalid PEM private key in '{}': {e}", path.display()))
}

/// Either a plain TCP connection or an authenticated/encrypted `rustls` stream.
pub enum TransportStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl TransportStream {
    pub fn plain(stream: TcpStream) -> Self {
        Self::Plain(stream)
    }

    /// Perform the server-side TLS handshake immediately so timeouts and peer
    /// certificate metadata are available before reading the HTTP request.
    pub fn accept_tls(mut stream: TcpStream, config: Arc<ServerConfig>) -> io::Result<Self> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let mut conn = ServerConnection::new(config)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        while conn.is_handshaking() {
            conn.complete_io(&mut stream)?;
        }
        Ok(Self::Tls(Box::new(StreamOwned::new(conn, stream))))
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_read_timeout(dur),
            Self::Tls(s) => s.sock.set_read_timeout(dur),
        }
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_write_timeout(dur),
            Self::Tls(s) => s.sock.set_write_timeout(dur),
        }
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Plain(s) => s.peer_addr(),
            Self::Tls(s) => s.sock.peer_addr(),
        }
    }

    pub fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_))
    }

    /// Negotiated TLS ALPN protocol, if any (e.g. `b"h2"` or `b"http/1.1"`).
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        let Self::Tls(stream) = self else {
            return None;
        };
        stream.conn.alpn_protocol()
    }

    /// Lowercase hex SHA-256 of the leaf peer certificate when mTLS authenticated
    /// a client certificate.
    pub fn peer_cert_sha256(&self) -> Option<String> {
        let Self::Tls(stream) = self else {
            return None;
        };
        let certs = stream.conn.peer_certificates()?;
        let leaf = certs.first()?;
        let digest = Sha256::digest(leaf.as_ref());
        let mut out = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(out, "{byte:02x}");
        }
        Some(out)
    }
}

impl Read for TransportStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for TransportStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}
