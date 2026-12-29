//! The interpreter's HTTPS client (known-issues #172): `http_send`,
//! `http_get` and friends over `https://` against a local TLS server whose
//! certificate is signed by a test CA, trusted through `SSL_CERT_FILE`.
//!
//! The interpreter returned an empty body and status 0 for every `https://`
//! URL, and `http_tls_available()` was `false`. Native code uses WinHTTP or
//! libssl with the system's trust store, which this test CA is not in, so the
//! local server is exercised on the interpreter only.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use rcgen::{BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use iris::evolution::tls::{crypto_provider, ensure_crypto_provider};

fn iris_bin() -> &'static str {
    env!("CARGO_BIN_EXE_iris")
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "iris_interp_https_{name}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A test CA, and a `localhost` server certificate it signed: (CA PEM,
/// server certificate PEM, server key PEM).
fn generate_pki() -> (String, String, String) {
    let mut ca_params = CertificateParams::new(vec!["iris-https-test-ca".to_owned()]);
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = Certificate::from_params(ca_params).unwrap();
    let mut srv_params = CertificateParams::new(vec!["localhost".to_owned()]);
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let srv = Certificate::from_params(srv_params).unwrap();
    (
        ca.serialize_pem().unwrap(),
        srv.serialize_pem_with_signer(&ca).unwrap(),
        srv.serialize_private_key_pem(),
    )
}

/// Reads one request: (method, path, body).
fn read_request(
    tls: &mut StreamOwned<ServerConnection, TcpStream>,
) -> Option<(String, String, String)> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = tls.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..end]).into_owned();
        let length = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while raw.len() < end + 4 + length {
            let n = tls.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        let mut first = head.lines().next()?.split_whitespace();
        let method = first.next()?.to_owned();
        let path = first.next()?.to_owned();
        let body = String::from_utf8_lossy(&raw[end + 4..]).into_owned();
        return Some((method, path, body));
    }
}

fn respond(method: &str, path: &str, body: &str) -> String {
    let sized = |status: &str, text: &str| {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        )
    };
    match path {
        "/plain" => sized("200 OK", "hello over tls"),
        "/chunked" => "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
             9\r\nchunk-one\r\n\
             a;note=x\r\n|chunk-two\r\n\
             0\r\n\r\n"
            .to_owned(),
        "/redirect" => {
            "HTTP/1.1 302 Found\r\nLocation: /plain\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned()
        }
        "/echo" => sized("200 OK", &format!("{method} {body}")),
        _ => sized("404 Not Found", "missing"),
    }
}

/// Serves HTTPS on a random local port until the test process ends.
fn start_server(cert_pem: &str, key_pem: &str) -> u16 {
    ensure_crypto_provider();
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .map(Result::unwrap)
        .collect();
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();
    let config = Arc::new(
        ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let config = Arc::clone(&config);
            std::thread::spawn(move || {
                let Ok(conn) = ServerConnection::new(config) else {
                    return;
                };
                let mut tls = StreamOwned::new(conn, tcp);
                if let Some((method, path, body)) = read_request(&mut tls) {
                    let _ = tls.write_all(respond(&method, &path, &body).as_bytes());
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                }
            });
        }
    });
    port
}

const CLIENT: &str = r#"
bring std.http

def fetch(method: str, url: str, body: str) -> HttpResponse {
    val req = HttpRequest { method: method, url: url.clone(), headers: "", body: body, timeout_ms: 5000 }
    val res = http_send(&req)
    assert(is_ok(res), "request to " + url + " failed")
    unwrap(res)
}

def main() -> i64 {
    assert(http_tls_available())
    val base = "https://localhost:" + env_get("IRIS_TEST_HTTPS_PORT")

    val plain = fetch("GET", base + "/plain", "")
    assert(plain.status == 200)
    assert(plain.body == "hello over tls")

    val chunked = fetch("GET", base + "/chunked", "")
    assert(chunked.status == 200)
    assert(chunked.body == "chunk-one|chunk-two", chunked.body)

    val moved = fetch("GET", base + "/redirect", "")
    assert(moved.status == 200)
    assert(moved.body == "hello over tls")

    val echo = fetch("POST", base + "/echo", "ping")
    assert(echo.body == "POST ping", echo.body)

    val missing = fetch("GET", base + "/missing", "")
    assert(missing.status == 404)
    assert(missing.body == "missing")

    assert(http_get(base + "/plain") == "hello over tls")
    println("https ok")
    0
}
"#;

const UNTRUSTED: &str = r#"
bring std.http

def main() -> i64 {
    val url = "https://localhost:" + env_get("IRIS_TEST_HTTPS_PORT") + "/plain"
    val req = HttpRequest { method: "GET", url: url, headers: "", body: "", timeout_ms: 5000 }
    assert(is_err(http_send(&req)))
    println("untrusted refused")
    0
}
"#;

fn run(dir: &TestDir, name: &str, source: &str, port: u16, ca_file: Option<&PathBuf>) -> String {
    let path = dir.0.join(name);
    std::fs::write(&path, source).unwrap();
    let mut cmd = Command::new(iris_bin());
    cmd.args(["--emit", "eval"])
        .arg(&path)
        .env("IRIS_FORCE_INTERP", "1")
        .env("IRIS_TEST_HTTPS_PORT", port.to_string())
        .env_remove("SSL_CERT_FILE");
    if let Some(ca) = ca_file {
        cmd.env("SSL_CERT_FILE", ca);
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{name} failed:\n{text}");
    text
}

#[test]
fn interpreter_speaks_https_with_redirects_and_chunked_bodies() {
    let dir = TestDir::new("client");
    let (ca_pem, srv_pem, srv_key) = generate_pki();
    let ca_file = dir.0.join("ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let port = start_server(&srv_pem, &srv_key);
    let out = run(&dir, "client.iris", CLIENT, port, Some(&ca_file));
    assert!(out.contains("https ok"), "{out}");
}

#[test]
fn interpreter_refuses_a_certificate_it_does_not_trust() {
    let dir = TestDir::new("untrusted");
    let (_ca_pem, srv_pem, srv_key) = generate_pki();
    let port = start_server(&srv_pem, &srv_key);
    let out = run(&dir, "untrusted.iris", UNTRUSTED, port, None);
    assert!(out.contains("untrusted refused"), "{out}");
}
