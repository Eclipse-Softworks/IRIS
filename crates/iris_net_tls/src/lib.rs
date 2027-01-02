//! Native C-ABI TLS/mTLS socket transport powered by `rustls` + `ring`.
//!
//! Loaded lazily by IRIS native executables via `iris_ext_runtime.h` and linked
//! directly as an independent shared library (`iris_net_tls.dll` / `.so` / `.dylib`).

use std::collections::HashMap;
use std::ffi::CStr;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::raw::c_char;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};
use sha2::{Digest, Sha256};

/// The `ring` crypto provider, made once and given to every configuration.
/// rustls 0.23.48 deprecated it because `ring` has no post-quantum key exchange;
/// this crate keeps `ring`, which builds without a C toolchain, until IRIS moves
/// to `aws-lc-rs`. This is the one place that names it.
fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            Arc::new(provider)
        })
        .clone()
}

fn ensure_crypto() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let _ = CryptoProvider::install_default((*provider()).clone());
    });
}

/// Configurations with the provider and rustls's default versions.
fn server_builder() -> Option<rustls::ConfigBuilder<ServerConfig, rustls::WantsVerifier>> {
    ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .ok()
}

fn client_builder() -> Option<rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier>> {
    ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .ok()
}

struct ListenerEntry {
    listener: TcpListener,
    config: Arc<ServerConfig>,
}

enum TlsStreamInner {
    Server(StreamOwned<ServerConnection, TcpStream>),
    Client(StreamOwned<ClientConnection, TcpStream>),
}

impl TlsStreamInner {
    fn peer_cert_sha256(&self) -> Option<String> {
        let certs = match self {
            Self::Server(s) => s.conn.peer_certificates(),
            Self::Client(s) => s.conn.peer_certificates(),
        }?;
        let leaf = certs.first()?;
        let digest = Sha256::digest(leaf.as_ref());
        Some(digest.iter().map(|b| format!("{b:02x}")).collect())
    }
}

impl Read for TlsStreamInner {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Server(s) => s.read(buf),
            Self::Client(s) => s.read(buf),
        }
    }
}

impl Write for TlsStreamInner {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Server(s) => s.write(buf),
            Self::Client(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Server(s) => s.flush(),
            Self::Client(s) => s.flush(),
        }
    }
}

static NEXT_ID: AtomicI64 = AtomicI64::new(1);
static LISTENERS: OnceLock<Mutex<HashMap<i64, Arc<ListenerEntry>>>> = OnceLock::new();
static STREAMS: OnceLock<Mutex<HashMap<i64, Arc<Mutex<TlsStreamInner>>>>> = OnceLock::new();

fn listeners() -> &'static Mutex<HashMap<i64, Arc<ListenerEntry>>> {
    LISTENERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn streams() -> &'static Mutex<HashMap<i64, Arc<Mutex<TlsStreamInner>>>> {
    STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

unsafe fn cstr<'a>(ptr: *const c_char) -> &'a str {
    if ptr.is_null() {
        return "";
    }
    CStr::from_ptr(ptr).to_str().unwrap_or("")
}

fn parse_certs(pem: &str) -> Result<Vec<CertificateDer<'static>>, ()> {
    CertificateDer::pem_slice_iter(pem.as_bytes())
        .map(|r| r.map_err(|_| ()))
        .collect()
}

fn parse_key(pem: &str) -> Result<PrivateKeyDer<'static>, ()> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|_| ())
}

/// # Safety
/// Each non-null argument must point to a readable, NUL-terminated string
/// that remains valid and unmodified for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn iris_net_tls_listen(
    bind_ip: *const c_char,
    port: i64,
    cert_pem: *const c_char,
    key_pem: *const c_char,
    client_ca_pem: *const c_char,
) -> i64 {
    ensure_crypto();
    if !(0..=65535).contains(&port) {
        return -1;
    }
    let ip = cstr(bind_ip);
    let ip = if ip.is_empty() { "127.0.0.1" } else { ip };
    let Ok(certs) = parse_certs(cstr(cert_pem)) else {
        return -1;
    };
    let Ok(key) = parse_key(cstr(key_pem)) else {
        return -1;
    };
    let ca_text = cstr(client_ca_pem);
    let config = if ca_text.trim().is_empty() {
        let Some(b) = server_builder() else {
            return -1;
        };
        let Ok(cfg) = b.with_no_client_auth().with_single_cert(certs, key) else {
            return -1;
        };
        cfg
    } else {
        let Ok(ca_certs) = parse_certs(ca_text) else {
            return -1;
        };
        let mut roots = RootCertStore::empty();
        for c in ca_certs {
            if roots.add(c).is_err() {
                return -1;
            }
        }
        let Ok(verifier) =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider()).build()
        else {
            return -1;
        };
        let Some(b) = server_builder() else {
            return -1;
        };
        let Ok(cfg) = b
            .with_client_cert_verifier(verifier)
            .with_single_cert(certs, key)
        else {
            return -1;
        };
        cfg
    };

    let Ok(listener) = TcpListener::bind(format!("{ip}:{port}")) else {
        return -1;
    };
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    listeners().lock().unwrap().insert(
        id,
        Arc::new(ListenerEntry {
            listener,
            config: Arc::new(config),
        }),
    );
    id
}

#[no_mangle]
pub extern "C" fn iris_net_tls_listener_port(listener_handle: i64) -> i64 {
    let guard = listeners().lock().unwrap();
    guard
        .get(&listener_handle)
        .and_then(|e| e.listener.local_addr().ok())
        .map(|a| i64::from(a.port()))
        .unwrap_or(-1)
}

/// Finishes the handshake; a peer that says nothing for 30 seconds does not
/// hold the caller up.
fn handshake<D>(conn: &mut rustls::ConnectionCommon<D>, tcp: &mut TcpStream) -> bool {
    let limit = Some(Duration::from_secs(30));
    if tcp.set_read_timeout(limit).is_err() || tcp.set_write_timeout(limit).is_err() {
        return false;
    }
    while conn.is_handshaking() {
        if conn.complete_io(tcp).is_err() {
            return false;
        }
    }
    tcp.set_read_timeout(None).is_ok() && tcp.set_write_timeout(None).is_ok()
}

/// Bounds each read and write of a stream in milliseconds; 0 waits without a
/// limit. 0 when it is set, -1 when not.
#[no_mangle]
pub extern "C" fn iris_net_tls_set_timeout(stream_handle: i64, read_ms: i64, write_ms: i64) -> i64 {
    let stream = streams().lock().unwrap().get(&stream_handle).cloned();
    let (Some(stream), Ok(read_ms), Ok(write_ms)) =
        (stream, u64::try_from(read_ms), u64::try_from(write_ms))
    else {
        return -1;
    };
    let limit = |ms| (ms > 0).then(|| Duration::from_millis(ms));
    let guard = stream.lock().unwrap();
    let tcp = match &*guard {
        TlsStreamInner::Server(s) => &s.sock,
        TlsStreamInner::Client(s) => &s.sock,
    };
    let set = tcp.set_read_timeout(limit(read_ms)).is_ok()
        && tcp.set_write_timeout(limit(write_ms)).is_ok();
    if set {
        0
    } else {
        -1
    }
}

#[no_mangle]
pub extern "C" fn iris_net_tls_accept(listener_handle: i64) -> i64 {
    ensure_crypto();
    let entry = listeners().lock().unwrap().get(&listener_handle).cloned();
    let Some(entry) = entry else {
        return -1;
    };
    let Ok((mut tcp, _)) = entry.listener.accept() else {
        return -1;
    };
    let Ok(mut conn) = ServerConnection::new(Arc::clone(&entry.config)) else {
        return -1;
    };
    if !handshake(&mut conn, &mut tcp) {
        return -1;
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    streams().lock().unwrap().insert(
        id,
        Arc::new(Mutex::new(TlsStreamInner::Server(StreamOwned::new(
            conn, tcp,
        )))),
    );
    id
}

/// # Safety
/// Each non-null argument must point to a readable, NUL-terminated string
/// that remains valid and unmodified for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn iris_net_tls_connect(
    host: *const c_char,
    port: i64,
    ca_pem: *const c_char,
    client_cert_pem: *const c_char,
    client_key_pem: *const c_char,
) -> i64 {
    ensure_crypto();
    if !(1..=65535).contains(&port) {
        return -1;
    }
    let host_str = cstr(host);
    let Ok(ca_certs) = parse_certs(cstr(ca_pem)) else {
        return -1;
    };
    if ca_certs.is_empty() {
        return -1;
    }
    let mut roots = RootCertStore::empty();
    for c in ca_certs {
        if roots.add(c).is_err() {
            return -1;
        }
    }
    let Some(builder) = client_builder() else {
        return -1;
    };
    let builder = builder.with_root_certificates(roots);
    let cc_text = cstr(client_cert_pem);
    let ck_text = cstr(client_key_pem);
    let cfg = if !cc_text.trim().is_empty() && !ck_text.trim().is_empty() {
        let (Ok(certs), Ok(key)) = (parse_certs(cc_text), parse_key(ck_text)) else {
            return -1;
        };
        let Ok(cfg) = builder.with_client_auth_cert(certs, key) else {
            return -1;
        };
        cfg
    } else {
        builder.with_no_client_auth()
    };

    let Ok(server_name) = ServerName::try_from(host_str.to_owned()) else {
        return -1;
    };
    let Ok(mut tcp) = TcpStream::connect((host_str, port as u16)) else {
        return -1;
    };
    let Ok(mut conn) = ClientConnection::new(Arc::new(cfg), server_name) else {
        return -1;
    };
    if !handshake(&mut conn, &mut tcp) {
        return -1;
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    streams().lock().unwrap().insert(
        id,
        Arc::new(Mutex::new(TlsStreamInner::Client(StreamOwned::new(
            conn, tcp,
        )))),
    );
    id
}

/// # Safety
/// A non-null output buffer must provide exclusive access to at least
/// `min(max_bytes, out_cap)` initialized bytes when both sizes are positive.
/// The range must lie within one allocation and fit in `isize`.
#[no_mangle]
pub unsafe extern "C" fn iris_net_tls_read(
    stream_handle: i64,
    max_bytes: i64,
    out_buf: *mut c_char,
    out_cap: i64,
) -> i64 {
    if out_buf.is_null() || max_bytes <= 0 || out_cap <= 0 {
        return -1;
    }
    let stream = streams().lock().unwrap().get(&stream_handle).cloned();
    let Some(stream) = stream else {
        return -1;
    };
    let limit = (max_bytes as usize).min(out_cap as usize);
    let slice = std::slice::from_raw_parts_mut(out_buf as *mut u8, limit);
    let mut guard = stream.lock().unwrap();
    match guard.read(slice) {
        Ok(n) => n as i64,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => 0,
        Err(_) => -1,
    }
}

/// # Safety
/// For nonnegative lengths, non-null `data` must refer to `len` readable,
/// initialized bytes in one allocation, unchanged until the call returns.
/// The length must fit in `isize`.
#[no_mangle]
pub unsafe extern "C" fn iris_net_tls_write(
    stream_handle: i64,
    data: *const c_char,
    len: i64,
) -> i64 {
    if data.is_null() || len < 0 {
        return -1;
    }
    let stream = streams().lock().unwrap().get(&stream_handle).cloned();
    let Some(stream) = stream else {
        return -1;
    };
    let bytes = std::slice::from_raw_parts(data as *const u8, len as usize);
    let mut guard = stream.lock().unwrap();
    if guard.write_all(bytes).is_err() || guard.flush().is_err() {
        return -1;
    }
    len
}

/// # Safety
/// For a positive capacity, non-null `out_buf` must provide exclusive access
/// to `out_cap` writable bytes, including space for the trailing NUL.
#[no_mangle]
pub unsafe extern "C" fn iris_net_tls_peer_cert_sha256(
    stream_handle: i64,
    out_buf: *mut c_char,
    out_cap: i64,
) -> i64 {
    if out_buf.is_null() || out_cap <= 0 {
        return -1;
    }
    let stream = streams().lock().unwrap().get(&stream_handle).cloned();
    let Some(stream) = stream else {
        return 0;
    };
    let guard = stream.lock().unwrap();
    let Some(hex) = guard.peer_cert_sha256() else {
        return 0;
    };
    let bytes = hex.as_bytes();
    let take = bytes.len().min((out_cap as usize).saturating_sub(1));
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf as *mut u8, take);
    *out_buf.add(take) = 0;
    take as i64
}

#[no_mangle]
pub extern "C" fn iris_net_tls_close_stream(stream_handle: i64) -> i64 {
    let Some(stream) = streams().lock().unwrap().remove(&stream_handle) else {
        return -1;
    };
    if let TlsStreamInner::Server(s) = &mut *stream.lock().unwrap() {
        s.conn.send_close_notify();
        let _ = s.conn.complete_io(&mut s.sock);
        finish(&s.sock);
    }
    0
}

/// Closing with input unread resets a connection, and the client may lose the
/// answer it was just sent: when there is more, it goes by first, for at most
/// a second and 1 MB.
fn finish(tcp: &TcpStream) {
    let _ = tcp.set_nonblocking(true);
    let more = matches!(tcp.peek(&mut [0u8]), Ok(got) if got > 0);
    let _ = tcp.set_nonblocking(false);
    if !more {
        return;
    }
    let _ = tcp.shutdown(std::net::Shutdown::Write);
    let end = Instant::now() + Duration::from_secs(1);
    let mut left = 1usize << 20;
    let mut past = [0u8; 8192];
    while left > 0 {
        let wait = end.saturating_duration_since(Instant::now());
        if wait.is_zero() || tcp.set_read_timeout(Some(wait)).is_err() {
            return;
        }
        match (&mut &*tcp).read(&mut past) {
            Ok(got) if got > 0 => left = left.saturating_sub(got),
            _ => return,
        }
    }
}

#[no_mangle]
pub extern "C" fn iris_net_tls_close_listener(listener_handle: i64) -> i64 {
    if listeners()
        .lock()
        .unwrap()
        .remove(&listener_handle)
        .is_some()
    {
        0
    } else {
        -1
    }
}
