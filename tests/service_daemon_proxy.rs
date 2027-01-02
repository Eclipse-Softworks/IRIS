//! The service daemon against a real service: it proxies a local HTTP server,
//! notices from the traffic itself when the server starts failing, switches
//! to serving cached responses (clients keep getting answers), and goes back
//! to forwarding once the server recovers. The audit ledger and the metrics
//! endpoint report what happened.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iris::evolution::daemon::DaemonTlsConfig;
use iris::evolution::tls::{crypto_provider, ensure_crypto_provider};
use iris::evolution::{run_service_daemon, DaemonConfig};
use rcgen::{BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};

/// A service answering `hello` -- or, while `failing` is set, a 500 after a
/// short delay.
fn start_service(failing: Arc<AtomicU8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let failing = Arc::clone(&failing);
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let mut got = Vec::new();
                while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                    }
                }
                let reply: &[u8] = if failing.load(Ordering::Relaxed) == 1 {
                    std::thread::sleep(Duration::from_millis(30));
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                };
                let _ = stream.write_all(reply);
            });
        }
    });
    port
}

/// GET through a port: (status, whole response).
fn get(port: u16, path: &str) -> (u16, String) {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else {
        return (0, String::new());
    };
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let _ = write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    );
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let status = out
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (status, out)
}

/// GET until `want` holds for a response, for at most `secs`.
fn until(port: u16, secs: u64, want: impl Fn(u16, &str) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        let (code, text) = get(port, "/data");
        if want(code, &text) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    false
}

#[test]
fn the_daemon_rides_out_a_failing_service_and_recovers() {
    let failing = Arc::new(AtomicU8::new(0));
    let service = start_service(Arc::clone(&failing));
    let ledger_path =
        std::env::temp_dir().join(format!("iris_daemon_ledger_{}.json", std::process::id()));
    let (tx, rx) = std::sync::mpsc::channel();
    let config = DaemonConfig {
        upstream: format!("http://127.0.0.1:{service}"),
        listen: 0,
        ticks: 40,
        tick_ms: 200,
        target_p99: 25.0,
        error_budget: 0.05,
        max_inflight: 32,
        headless: true,
        audit: Some(ledger_path.clone()),
        serve: Some(0),
        ready: Some(tx),
        tls: None,
        upstream_ca_pem: None,
        cache_ttl_ms: 30_000,
    };
    let daemon = std::thread::spawn(move || run_service_daemon(config));
    let (proxy, dashboard) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the daemon starts");
    let dashboard = dashboard.expect("serving the dashboard");

    // Healthy: answers come from the service.
    assert!(until(proxy, 3, |c, t| c == 200
        && t.ends_with("hello")
        && !t.contains("X-Iris-Cache")));
    for _ in 0..20 {
        assert_eq!(get(proxy, "/data").0, 200);
        std::thread::sleep(Duration::from_millis(10));
    }

    // The service fails: the daemon must notice and serve from its cache.
    failing.store(1, Ordering::Relaxed);
    let refused = std::cell::Cell::new(0);
    assert!(
        until(proxy, 4, |c, t| {
            refused.set(refused.get() + i64::from(c >= 500));
            c == 200 && t.contains("X-Iris-Cache: hit") && t.ends_with("hello")
        }),
        "the daemon never served from cache while the service failed"
    );

    // Metrics while running.
    let (code, metrics) = get(dashboard, "/metrics");
    assert_eq!(code, 200);
    // Which policy is in force can change between two requests; the ledger
    // below has them all.
    assert!(metrics.contains("iris_active_policy_id "), "{metrics}");

    // The service recovers: back to forwarding.
    failing.store(0, Ordering::Relaxed);
    assert!(
        until(proxy, 5, |c, t| c == 200
            && !t.contains("X-Iris-Cache")
            && t.ends_with("hello")),
        "the daemon never went back to forwarding"
    );

    let ledger = daemon.join().unwrap().expect("the daemon ran");
    assert_eq!(ledger.total_ticks, 40);
    assert!(
        ledger.total_hot_swaps >= 2,
        "{} policy changes",
        ledger.total_hot_swaps
    );
    assert!(ledger.ticks.iter().any(|t| t.regime == "Upstream Brownout"));
    assert!(ledger.ticks.iter().any(|t| t.active_policy_id == 2));
    // On a busy machine the daemon may use its cache before the service fails;
    // then no request is refused.
    let counted = ledger.ticks.last().unwrap().failed_requests;
    assert!(
        counted >= refused.get(),
        "{counted} counted, {} refused",
        refused.get()
    );
    let written = std::fs::read_to_string(&ledger_path).expect("the ledger was written");
    assert!(written.contains("\"total_hot_swaps\""));
    let _ = std::fs::remove_file(&ledger_path);
}

#[test]
fn service_daemon_mtls_keepalive_https_upstream_and_cache_ttl() {
    ensure_crypto_provider();
    let dir = std::env::temp_dir().join(format!(
        "iris_daemon_mtls_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // Generate CA + proxy/upstream server cert + client cert
    let mut ca_params = CertificateParams::new(vec!["iris-daemon-ca".to_owned()]);
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = Certificate::from_params(ca_params).unwrap();

    let mut srv_params =
        CertificateParams::new(vec!["127.0.0.1".to_owned(), "localhost".to_owned()]);
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let srv = Certificate::from_params(srv_params).unwrap();

    let mut cli_params = CertificateParams::new(vec!["edge-ops-client".to_owned()]);
    cli_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let cli = Certificate::from_params(cli_params).unwrap();

    let ca_pem = ca.serialize_pem().unwrap();
    let srv_pem = srv.serialize_pem_with_signer(&ca).unwrap();
    let srv_key = srv.serialize_private_key_pem();
    let cli_pem = cli.serialize_pem_with_signer(&ca).unwrap();
    let cli_key = cli.serialize_private_key_pem();

    let ca_path = dir.join("ca.pem");
    let srv_path = dir.join("srv.pem");
    let key_path = dir.join("srv.key");
    std::fs::write(&ca_path, &ca_pem).unwrap();
    std::fs::write(&srv_path, &srv_pem).unwrap();
    std::fs::write(&key_path, &srv_key).unwrap();

    // Start HTTPS upstream server
    let up_certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(srv_pem.as_bytes())
        .map(|r| r.unwrap())
        .collect();
    let up_key = PrivateKeyDer::from_pem_slice(srv_key.as_bytes()).unwrap();
    let up_tls_cfg = Arc::new(
        ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(up_certs, up_key)
            .unwrap(),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = up_listener.local_addr().unwrap().port();
    let failing = Arc::new(AtomicU8::new(0));
    let failing_srv = Arc::clone(&failing);
    let stop_up = Arc::new(AtomicU8::new(0));
    let stop_srv = Arc::clone(&stop_up);
    up_listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        while stop_srv.load(Ordering::Relaxed) == 0 {
            let Ok((tcp, _)) = up_listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = tcp.set_nonblocking(false);
            let cfg = Arc::clone(&up_tls_cfg);
            let f = Arc::clone(&failing_srv);
            std::thread::spawn(move || {
                let conn = ServerConnection::new(cfg).unwrap();
                let mut tls = StreamOwned::new(conn, tcp);
                let mut req = Vec::new();
                let mut tmp = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut tmp) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&tmp[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&req);
                let content_len: usize = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                let head_end = req.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let mut body = req[head_end + 4..].to_vec();
                while body.len() < content_len {
                    let n = tls.read(&mut tmp).unwrap();
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&tmp[..n]);
                }
                let resp = if f.load(Ordering::Relaxed) == 1 {
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom".to_vec()
                } else if head.starts_with("POST ") {
                    let s = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let mut out = s.into_bytes();
                    out.extend_from_slice(&body);
                    out
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nhttps_ok!"
                        .to_vec()
                };
                let _ = tls.write_all(&resp);
                let _ = tls.flush();
            });
        }
    });

    // The daemon must not take a slow machine for a failing service: only errors count here,
    // so the latency that it accepts is one that no request reaches.
    let (tx, rx) = std::sync::mpsc::channel();
    let cfg = DaemonConfig {
        upstream: format!("https://127.0.0.1:{up_port}"),
        listen: 0,
        ticks: 80,
        tick_ms: 120,
        target_p99: 30_000.0,
        error_budget: 0.05,
        max_inflight: 32,
        headless: true,
        audit: None,
        serve: None,
        ready: Some(tx),
        tls: Some(DaemonTlsConfig {
            cert_path: srv_path,
            key_path,
            min_protocol: "TLS1.2".to_owned(),
            client_ca_path: Some(ca_path.clone()),
            require_client_cert: true,
        }),
        upstream_ca_pem: Some(ca_path),
        cache_ttl_ms: 1000,
    };
    let daemon = std::thread::spawn(move || run_service_daemon(cfg));
    let (proxy_port, _) = rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Build mTLS Keep-Alive client and keep ONE TLS connection open across multiple requests
    let mut roots = RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(ca_pem.as_bytes()).map(|r| r.unwrap()) {
        roots.add(c).unwrap();
    }
    let cli_certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(cli_pem.as_bytes())
            .map(|r| r.unwrap())
            .collect();
    let cli_key = PrivateKeyDer::from_pem_slice(cli_key.as_bytes()).unwrap();
    let client_cfg = Arc::new(
        ClientConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(cli_certs, cli_key)
            .unwrap(),
    );

    let tcp = TcpStream::connect(("127.0.0.1", proxy_port)).unwrap();
    let conn = ClientConnection::new(
        client_cfg,
        ServerName::try_from("localhost").unwrap().to_owned(),
    )
    .unwrap();
    let mut tls_cli = StreamOwned::new(conn, tcp);
    let mut rx_buf = Vec::new();

    let send_recv = |s: &mut StreamOwned<ClientConnection, TcpStream>,
                     buf: &mut Vec<u8>,
                     raw_req: &[u8]|
     -> (u16, String, Vec<u8>) {
        s.write_all(raw_req).unwrap();
        s.flush().unwrap();
        let mut tmp = [0u8; 4096];
        let end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = s.read(&mut tmp).unwrap();
            assert!(n > 0, "Keep-Alive mTLS socket closed prematurely");
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let cl: usize = head
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse().ok())
            .unwrap_or(0);
        let mut rest = buf.split_off(end + 4);
        buf.clear();
        while rest.len() < cl {
            let n = s.read(&mut tmp).unwrap();
            rest.extend_from_slice(&tmp[..n]);
        }
        let body = rest[..cl].to_vec();
        rest.drain(..cl);
        *buf = rest;
        (status, head, body)
    };

    // 1. Healthy GET via HTTPS upstream + chunked POST on the SAME mTLS Keep-Alive socket!
    let (st, head, body) = send_recv(
        &mut tls_cli,
        &mut rx_buf,
        b"GET /ttl-test HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n",
    );
    assert_eq!(st, 200);
    assert_eq!(body, b"https_ok!");
    assert!(
        head.to_ascii_lowercase().contains("connection: keep-alive"),
        "{head}"
    );

    let (st, _, body) = send_recv(
        &mut tls_cli,
        &mut rx_buf,
        b"POST /echo HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nCHUNK\r\n0\r\n\r\n",
    );
    assert_eq!(st, 200);
    assert_eq!(body, b"CHUNK");

    // 2. Induce upstream failure -> wait until daemon enters cache policy & serves X-Iris-Cache: hit
    failing.store(1, Ordering::Relaxed);
    let mut saw_cache_hit = false;
    let mut cached = Instant::now();
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        // A slow machine can need longer to notice the failures than an entry
        // stays in the cache (1 s), so it is put there again.
        if cached.elapsed() > Duration::from_millis(500) {
            failing.store(0, Ordering::Relaxed);
            let _ = send_recv(
                &mut tls_cli,
                &mut rx_buf,
                b"GET /ttl-test HTTP/1.1\r\nHost: localhost\r\n\r\n",
            );
            failing.store(1, Ordering::Relaxed);
            cached = Instant::now();
        }
        let _ = send_recv(
            &mut tls_cli,
            &mut rx_buf,
            b"GET /trigger-err HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        let (st, h, b) = send_recv(
            &mut tls_cli,
            &mut rx_buf,
            b"GET /ttl-test HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        if st == 200 && h.contains("X-Iris-Cache: hit") && b == b"https_ok!" {
            saw_cache_hit = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_cache_hit, "expected mTLS cache hit from HTTPS upstream");

    // 3. Sleep past cache_ttl_ms (1 s) -> stale cache entry expires and forwards to failing upstream (500)
    std::thread::sleep(Duration::from_millis(1100));
    let dl = Instant::now() + Duration::from_secs(1);
    let (st, h) = loop {
        let (st, h, _) = send_recv(
            &mut tls_cli,
            &mut rx_buf,
            b"GET /ttl-test HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        // 503 is the daemon's own answer while it holds requests back.
        if st != 503 || Instant::now() > dl {
            break (st, h);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        st, 500,
        "expected expired cache to fall back to upstream error, got headers:\n{h}"
    );

    drop(tls_cli);
    stop_up.store(1, Ordering::Relaxed);
    let ledger = daemon.join().unwrap().unwrap();
    assert_eq!(ledger.total_ticks, 80);
    let _ = std::fs::remove_dir_all(&dir);
}
