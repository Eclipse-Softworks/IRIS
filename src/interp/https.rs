//! HTTPS for the interpreter's HTTP builtins (`http_get`, `http_post`,
//! `http_request`, `http_request_headers`).
//!
//! Native code reaches HTTPS through WinHTTP on Windows and libssl
//! elsewhere. The interpreter spoke plain HTTP only: every `https://` URL
//! gave an empty body and status 0, and `http_tls_available()` was `false`
//! (known-issues #172). This client speaks the HTTP/1.1 of `http.rs` over
//! rustls, trusting the system's root certificates, and, as WinHTTP does,
//! follows redirects (never from `https` to `http`).

use super::http::{self, Response, Url};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Redirects followed before the last 3xx response is returned as it is.
const MAX_REDIRECTS: usize = 10;

/// The client configuration, built once; `None` when no root certificate
/// could be loaded, so that HTTPS is reported unavailable.
fn config() -> Option<Arc<ClientConfig>> {
    static CONFIG: OnceLock<Option<Arc<ClientConfig>>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            // A store holds some certificates rustls cannot use (old
            // formats, unsupported keys): those are skipped, not fatal.
            let _ = roots.add_parsable_certificates(trusted_roots());
            if roots.is_empty() {
                return None;
            }
            let builder =
                ClientConfig::builder_with_provider(crate::evolution::tls::crypto_provider())
                    .with_safe_default_protocol_versions()
                    .ok()?;
            Some(Arc::new(
                builder.with_root_certificates(roots).with_no_client_auth(),
            ))
        })
        .clone()
}

/// Whether `https://` URLs can be fetched: `http_tls_available()`.
pub(super) fn available() -> bool {
    config().is_some()
}

/// The certificates trusted: the system's roots, and those of the PEM file
/// named by `SSL_CERT_FILE` when it is set.
fn trusted_roots() -> Vec<CertificateDer<'static>> {
    let mut roots = system_roots();
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        roots.extend(pem_file(&path));
    }
    roots
}

fn pem_file(path: &str) -> Vec<CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject;
    match CertificateDer::pem_file_iter(path) {
        Ok(certs) => certs.filter_map(Result::ok).collect(),
        Err(_) => Vec::new(),
    }
}

/// The current user's `ROOT` store, which includes the machine's.
#[cfg(windows)]
fn system_roots() -> Vec<CertificateDer<'static>> {
    use windows_sys::Win32::Security::Cryptography::{
        CertCloseStore, CertEnumCertificatesInStore, CertOpenSystemStoreW, CERT_CONTEXT,
    };
    let name: Vec<u16> = "ROOT".encode_utf16().chain(Some(0)).collect();
    let mut roots = Vec::new();
    // SAFETY: the store is opened, read and closed here; each context
    // `CertEnumCertificatesInStore` returns is valid until the next call,
    // and its encoded bytes are copied before that call.
    unsafe {
        let store = CertOpenSystemStoreW(0, name.as_ptr());
        if store.is_null() {
            return roots;
        }
        let mut context: *const CERT_CONTEXT = std::ptr::null();
        loop {
            context = CertEnumCertificatesInStore(store, context);
            if context.is_null() {
                break;
            }
            let cert = &*context;
            if !cert.pbCertEncoded.is_null() && cert.cbCertEncoded > 0 {
                let der =
                    std::slice::from_raw_parts(cert.pbCertEncoded, cert.cbCertEncoded as usize);
                roots.push(CertificateDer::from(der.to_vec()));
            }
        }
        CertCloseStore(store, 0);
    }
    roots
}

/// The first certificate bundle found where Linux distributions, the BSDs
/// and macOS keep one.
#[cfg(not(windows))]
fn system_roots() -> Vec<CertificateDer<'static>> {
    const BUNDLES: [&str; 6] = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
        "/etc/ssl/cert.pem",
        "/usr/local/share/certs/ca-root-nss.crt",
    ];
    for path in BUNDLES {
        let roots = pem_file(path);
        if !roots.is_empty() {
            return roots;
        }
    }
    Vec::new()
}

/// Sends a request to an `https://` URL, as `http::request`, following
/// redirects.
pub(super) fn request(
    mut target: Url,
    method: &str,
    body: &str,
    headers: &str,
    timeout: Duration,
) -> (i64, String) {
    let nothing = (0, String::new());
    let Some(config) = config() else {
        return nothing;
    };
    let mut method = method.to_string();
    let mut body = body.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let Some(response) = exchange(&config, &target, &method, &body, headers, timeout) else {
            return nothing;
        };
        let next = match (response.status, response.header("location")) {
            (301 | 302 | 303 | 307 | 308, Some(location)) => target.resolve(&location),
            _ => return response.into_parts(),
        };
        // As WinHTTP does by default: never from `https` to `http`. With
        // rules for hosts the caller gets the redirect itself, for it may
        // lead to a host that is not allowed.
        if !next.starts_with("https://") || crate::security::has_host_rules() {
            return response.into_parts();
        }
        // 303, and 301/302 after a POST, are followed with a GET.
        if response.status == 303 || (matches!(response.status, 301 | 302) && method == "POST") {
            method = "GET".to_string();
            body.clear();
        }
        match Url::parse(&next) {
            Some(url) => target = url,
            None => return nothing,
        }
    }
    nothing
}

fn exchange(
    config: &Arc<ClientConfig>,
    target: &Url,
    method: &str,
    body: &str,
    headers: &str,
    timeout: Duration,
) -> Option<Response> {
    let server_name = ServerName::try_from(target.host.clone()).ok()?;
    let tcp = target.connect(timeout)?;
    let connection = ClientConnection::new(Arc::clone(config), server_name).ok()?;
    let mut tls = StreamOwned::new(connection, tcp);
    Some(http::exchange(&mut tls, target, method, body, headers))
}
