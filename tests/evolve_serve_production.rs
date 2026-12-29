//! Production-network verification for `iris evolve-serve`:
//! - Persistent HTTP/1.1 Keep-Alive over mTLS across an in-place hot-swap
//!   without dropping the active TCP/TLS connection
//! - Split data-plane / admin-plane listeners
//! - Ed25519 + mTLS-pinned control-plane auth & nonce replay protection
//! - SHA-256-pinned executable `constitution.iris`
//! - `concurrency: "parallel"` gateways + `bytes_v1` / `batch_f64_v1` octet streams
//! - Live post-activation watchdog auto-rollback & Prometheus `/metrics`

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ed25519_dalek::SigningKey;
use rcgen::{BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::{json, Value};

use iris::codegen::llvm_orc::is_orc_jit_available;
use iris::evolution::audit::{read_verified_records, EvolutionAuditLog, EvolutionEventKind};
use iris::evolution::auth::{
    sign_control_request_ed25519, unix_now_secs, ControlPlaneAuth, DEFAULT_MAX_SKEW_SECS,
};
use iris::evolution::constitution::CompiledConstitution;
use iris::evolution::manifest::{
    GatewayConcurrency, HostAbi, ProgramEntrypoint, ProgramManifest, PROGRAM_MANIFEST_SCHEMA,
};
use iris::evolution::program::Scenario;
use iris::evolution::serve::{
    serve, LiveWatchdogConfig, ServeConfig, ServeEventKind, ServeOptions,
};
use iris::evolution::tls::{crypto_provider, ensure_crypto_provider, TlsServerConfig};
use iris::evolution::{compile_candidate, compile_candidate_file, sha256_hex, TrustedConstitution};

static PROD_LOCK: Mutex<()> = Mutex::new(());

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "iris_evolve_prod_{name}_{}_{}",
        std::process::id(),
        unix_now_secs()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct TestPki {
    ca_pem: String,
    server_cert_pem: String,
    server_key_pem: String,
    client_cert_pem: String,
    client_key_pem: String,
    client_cert_sha256: String,
}

fn generate_test_pki() -> TestPki {
    let mut ca_params = CertificateParams::new(vec!["iris-test-ca".to_owned()]);
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = Certificate::from_params(ca_params).unwrap();

    let mut srv_params =
        CertificateParams::new(vec!["127.0.0.1".to_owned(), "localhost".to_owned()]);
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let srv = Certificate::from_params(srv_params).unwrap();

    let mut cli_params = CertificateParams::new(vec!["palantir-edge-operator".to_owned()]);
    cli_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let cli = Certificate::from_params(cli_params).unwrap();
    let client_cert_pem = cli.serialize_pem_with_signer(&ca).unwrap();
    let cli_der = {
        use rustls::pki_types::pem::PemObject;
        CertificateDer::pem_slice_iter(client_cert_pem.as_bytes())
            .next()
            .unwrap()
            .unwrap()
    };

    TestPki {
        ca_pem: ca.serialize_pem().unwrap(),
        server_cert_pem: srv.serialize_pem_with_signer(&ca).unwrap(),
        server_key_pem: srv.serialize_private_key_pem(),
        client_cert_pem,
        client_key_pem: cli.serialize_private_key_pem(),
        client_cert_sha256: sha256_hex(cli_der.as_ref()),
    }
}

fn build_mtls_client(pki: &TestPki) -> Arc<ClientConfig> {
    ensure_crypto_provider();
    use rustls::pki_types::pem::PemObject;
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(pki.ca_pem.as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let client_certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(pki.client_cert_pem.as_bytes())
            .map(|c| c.unwrap())
            .collect();
    let client_key = PrivateKeyDer::from_pem_slice(pki.client_key_pem.as_bytes()).unwrap();
    Arc::new(
        ClientConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(client_certs, client_key)
            .unwrap(),
    )
}

struct TlsKeepAliveClient {
    stream: StreamOwned<ClientConnection, TcpStream>,
    buf: Vec<u8>,
}

impl TlsKeepAliveClient {
    fn connect(addr: SocketAddr, cfg: Arc<ClientConfig>) -> Self {
        let tcp = TcpStream::connect(addr).unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let conn = ClientConnection::new(cfg, name).unwrap();
        Self {
            stream: StreamOwned::new(conn, tcp),
            buf: Vec::new(),
        }
    }

    fn request(
        &mut self,
        method: &str,
        path: &str,
        content_type: &str,
        extra_headers: &[(String, String)],
        body: &[u8],
    ) -> (u16, Option<u64>, String, Vec<u8>) {
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        self.stream.write_all(req.as_bytes()).unwrap();
        self.stream.write_all(body).unwrap();
        self.stream.flush().unwrap();

        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = self.stream.read(&mut chunk).unwrap();
            assert!(
                n > 0,
                "TLS stream closed unexpectedly while reading headers"
            );
            self.buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&self.buf[..header_end]).into_owned();
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap();
        let status: u16 = status_line[9..12].parse().unwrap();
        let mut content_len = 0usize;
        let mut generation = None;
        let mut conn_hdr = String::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim();
                if k == "content-length" {
                    content_len = v.parse().unwrap();
                } else if k == "x-iris-generation" {
                    generation = Some(v.parse().unwrap());
                } else if k == "connection" {
                    conn_hdr = v.to_ascii_lowercase();
                }
            }
        }
        let mut rest = self.buf.split_off(header_end + 4);
        self.buf.clear();
        while rest.len() < content_len {
            let n = self.stream.read(&mut chunk).unwrap();
            assert!(n > 0, "TLS stream closed unexpectedly while reading body");
            rest.extend_from_slice(&chunk[..n]);
        }
        let body_bytes = rest[..content_len].to_vec();
        rest.drain(..content_len);
        self.buf = rest;
        (status, generation, conn_hdr, body_bytes)
    }
}

#[test]
fn mtls_keepalive_hot_swap_signed_control_plane_and_replay_protection() {
    let _guard = PROD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; production evolve-serve test skipped");
        return;
    }
    let dir = scratch("mtls");
    let pki = generate_test_pki();
    std::fs::write(dir.join("ca.pem"), &pki.ca_pem).unwrap();
    std::fs::write(dir.join("server.pem"), &pki.server_cert_pem).unwrap();
    std::fs::write(dir.join("server.key"), &pki.server_key_pem).unwrap();

    let signing_key = SigningKey::from_bytes(&[7u8; 32]);
    let wrong_key = SigningKey::from_bytes(&[9u8; 32]);
    let mut trusted_keys = BTreeMap::new();
    trusted_keys.insert("ops-1".to_owned(), signing_key.verifying_key());
    let mut pins = BTreeSet::new();
    pins.insert(pki.client_cert_sha256.clone());

    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("projects/self_upgrading_service");
    let admin_port_file = dir.join("admin.port");
    let config = ServeConfig {
        manifest: serde_json::from_str(
            &std::fs::read_to_string(project.join("program.json")).unwrap(),
        )
        .unwrap(),
        baseline: compile_candidate_file(&project.join("v1.iris")).unwrap(),
        scenarios: serde_json::from_str::<Vec<Scenario>>(
            &std::fs::read_to_string(project.join("scenarios.json")).unwrap(),
        )
        .unwrap(),
        constitution: TrustedConstitution::pinned(
            std::fs::read(project.join("constitution.txt")).unwrap(),
        ),
        min_output: 0.0,
        max_output: 1_000_000.0,
        tests: Vec::new(),
        port: 0,
        max_body_bytes: 1 << 20,
        options: ServeOptions {
            bind: "127.0.0.1".to_owned(),
            admin_bind: Some("127.0.0.1".to_owned()),
            admin_port: Some(0),
            admin_port_file: Some(admin_port_file.clone()),
            tls: Some(TlsServerConfig {
                cert_pem: dir.join("server.pem"),
                key_pem: dir.join("server.key"),
                client_ca_pem: Some(dir.join("ca.pem")),
                require_client_cert: true,
            }),
            control_auth: ControlPlaneAuth::And(vec![
                ControlPlaneAuth::MtlsPinned {
                    allowed_cert_sha256: pins,
                },
                ControlPlaneAuth::Ed25519 {
                    trusted_keys,
                    max_skew_secs: DEFAULT_MAX_SKEW_SECS,
                },
            ]),
            ..Default::default()
        },
    };
    let audit = EvolutionAuditLog::open(dir.join("audit.jsonl")).unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        serve(config, audit, move |a| ready_tx.send(a).unwrap(), |_| {})
    });
    let data_addr = ready_rx.recv().unwrap();
    let mut admin_port = None;
    for _ in 0..100 {
        if let Ok(s) = std::fs::read_to_string(&admin_port_file) {
            if let Ok(p) = s.trim().parse::<u16>() {
                admin_port = Some(p);
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let admin_addr = SocketAddr::from(([127, 0, 0, 1], admin_port.expect("admin port file")));
    let client_cfg = build_mtls_client(&pki);

    // One single persistent mTLS Keep-Alive connection across v1 -> v2!
    let mut data_conn = TlsKeepAliveClient::connect(data_addr, Arc::clone(&client_cfg));
    let (st, gen, conn_hdr, body) = data_conn.request(
        "POST",
        "/call/restock",
        "application/json",
        &[],
        br#"{"sku":"sensor","qty":10}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen, Some(1));
    assert_eq!(conn_hdr, "keep-alive");
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["stock"], 10);

    let (st, gen, conn_hdr, body) = data_conn.request(
        "POST",
        "/call/reserve",
        "application/json",
        &[],
        br#"{"sku":"sensor","qty":4}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen, Some(1));
    assert_eq!(conn_hdr, "keep-alive");
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["stock"], 6);

    // Control plane on data listener is rejected (403).
    let (st, _, _, _) = data_conn.request("POST", "/upgrade", "text/plain", &[], b"");
    assert_eq!(st, 403);

    // Admin listener auth checks: unsigned -> 401, wrong key -> 403, valid -> 200, replay -> 403.
    let mut admin_conn = TlsKeepAliveClient::connect(admin_addr, Arc::clone(&client_cfg));
    let v2 = std::fs::read(project.join("v2.iris")).unwrap();
    let (st, _, _, _) = admin_conn.request("POST", "/upgrade", "text/plain", &[], &v2);
    assert_eq!(st, 401);

    let now = unix_now_secs();
    let fresh_nonce = || format!("n-{:032x}", rand::random::<u128>());
    let good_nonce = fresh_nonce();
    let bad_hdrs = sign_control_request_ed25519(
        &wrong_key,
        "ops-1",
        "POST",
        "/upgrade",
        &v2,
        now,
        &fresh_nonce(),
    );
    let (st, _, _, _) = admin_conn.request("POST", "/upgrade", "text/plain", &bad_hdrs, &v2);
    assert_eq!(st, 403);

    let good_hdrs = sign_control_request_ed25519(
        &signing_key,
        "ops-1",
        "POST",
        "/upgrade",
        &v2,
        now,
        &good_nonce,
    );
    let (st, gen, _, up_body) =
        admin_conn.request("POST", "/upgrade", "text/plain", &good_hdrs, &v2);
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&up_body));
    assert_eq!(gen, Some(2));

    // Replay with identical nonce must fail closed!
    let (st, _, _, _) = admin_conn.request("POST", "/upgrade", "text/plain", &good_hdrs, &v2);
    assert_eq!(st, 403);

    // Reuse the EXACT same open mTLS data connection: now served by generation 2 with preserved stock=6!
    let (st, gen, conn_hdr, body) = data_conn.request(
        "POST",
        "/call/reserve",
        "application/json",
        &[],
        br#"{"sku":"sensor","qty":20}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen, Some(2));
    assert_eq!(conn_hdr, "keep-alive");
    let reply: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["short"], 14, "{reply}");

    // Health & Prometheus metrics
    let (st, _, _, m_body) = data_conn.request("GET", "/metrics", "text/plain", &[], b"");
    assert_eq!(st, 200);
    let metrics_text = String::from_utf8_lossy(&m_body);
    assert!(
        metrics_text.contains("iris_evolve_active_generation 2"),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains("iris_evolve_promotions_total 1"),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains("iris_evolve_keepalive_reused_total "),
        "{metrics_text}"
    );

    let (st, _, _, h_body) = data_conn.request("GET", "/health", "application/json", &[], b"");
    assert_eq!(st, 200);
    let health: Value = serde_json::from_slice(&h_body).unwrap();
    assert_eq!(health["tls"], true);
    assert_eq!(health["generation"], 2);

    // Signed shutdown
    let shut_hdrs = sign_control_request_ed25519(
        &signing_key,
        "ops-1",
        "POST",
        "/shutdown",
        b"",
        unix_now_secs(),
        &fresh_nonce(),
    );
    let (st, _, _, _) =
        admin_conn.request("POST", "/shutdown", "application/json", &shut_hdrs, b"");
    assert_eq!(st, 200);
    drop(data_conn);
    drop(admin_conn);

    let report = server.join().unwrap().unwrap();
    assert_eq!(report.generation, 2);
    let records = read_verified_records(&dir.join("audit.jsonl")).unwrap();
    assert!(records.iter().any(|r| {
        r.event.kind == EvolutionEventKind::Observation
            && r.event.evidence.get("principal").map(String::as_str)
                == Some(&format!("mtls:{}+ed25519:ops-1", pki.client_cert_sha256))
            && r.event.evidence.get("nonce").map(String::as_str) == Some(good_nonce.as_str())
    }));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn iris_constitution_parallel_binary_gateways_and_watchdog_rollback() {
    let _guard = PROD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; binary/watchdog test skipped");
        return;
    }
    let dir = scratch("watchdog");
    let constitution_src = r#"
def check(gateway: str, input: str, output: str) -> bool {
    if is_some(find(output, "UNSAFE")) {
        return false
    };
    true
}
"#;
    let compiled_const = Arc::new(
        CompiledConstitution::from_source(
            constitution_src.as_bytes(),
            &sha256_hex(constitution_src.as_bytes()),
            true,
        )
        .unwrap(),
    );
    let manifest = ProgramManifest {
        schema: PROGRAM_MANIFEST_SCHEMA.to_owned(),
        program_id: "edge_pipeline".to_owned(),
        entrypoints: vec![
            ProgramEntrypoint {
                gateway: "inspect".to_owned(),
                symbol: "inspect".to_owned(),
                abi: HostAbi::BytesV1,
                concurrency: GatewayConcurrency::Parallel,
            },
            ProgramEntrypoint {
                gateway: "score".to_owned(),
                symbol: "score".to_owned(),
                abi: HostAbi::BatchF64V1,
                concurrency: GatewayConcurrency::Parallel,
            },
            ProgramEntrypoint {
                gateway: "classify".to_owned(),
                symbol: "classify".to_owned(),
                abi: HostAbi::JsonV1,
                concurrency: GatewayConcurrency::Exclusive,
            },
        ],
        state: None,
    };

    let v1_src = r#"
var seen: i64 = 0
def inspect(frame: list<i64>) -> list<i64> effect alloc {
    val out: list<i64> = list();
    var i = 0;
    while i < len(frame) {
        push(out, bxor(list_get(frame, i), 1));
        i = i + 1
    };
    out
}
def score(xs: list<f64>) -> list<f64> effect alloc {
    val out: list<f64> = list();
    var i = 0;
    while i < len(xs) {
        push(out, list_get(xs, i) * 2.0);
        i = i + 1
    };
    out
}
def classify(req: str) -> str effect alloc {
    seen = seen + 1;
    "{\"label\":\"OK\",\"seen\":" + to_str(seen) + "}"
}
def test_program() -> i64 effect alloc, throw {
    val b = inspect(list(0, 65));
    assert(list_get(b, 0) == 1 && list_get(b, 1) == 64);
    val s = score(list(1.5));
    assert(list_get(s, 0) == 3.0);
    0
}
def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1);
    transaction_begin();
    list_push(p, 2);
    transaction_rollback();
    assert(list_len(p) == 1);
    0
}
"#;

    // v2 improves scenario step `classify` on normal input, but emits "UNSAFE" when input contains "trigger".
    let v2_src = r#"
var seen: i64 = 0
def inspect(frame: list<i64>) -> list<i64> effect alloc {
    val out: list<i64> = list();
    var i = 0;
    while i < len(frame) {
        push(out, bxor(list_get(frame, i), 1));
        i = i + 1
    };
    out
}
def score(xs: list<f64>) -> list<f64> effect alloc {
    val out: list<f64> = list();
    var i = 0;
    while i < len(xs) {
        push(out, list_get(xs, i) * 2.0);
        i = i + 1
    };
    out
}
def classify(req: str) -> str effect alloc {
    seen = seen + 1;
    if is_some(find(req, "trigger")) {
        return "{\"label\":\"UNSAFE\",\"seen\":" + to_str(seen) + "}"
    };
    "{\"label\":\"VERIFIED\",\"seen\":" + to_str(seen) + "}"
}
def test_program() -> i64 effect alloc, throw {
    val b = inspect(list(0, 65));
    assert(list_get(b, 0) == 1 && list_get(b, 1) == 64);
    0
}
def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1);
    transaction_begin();
    list_push(p, 2);
    transaction_rollback();
    assert(list_len(p) == 1);
    0
}
"#;

    let bad_gate5_src = v2_src.replace("VERIFIED", "UNSAFE");

    let scenarios: Vec<Scenario> = serde_json::from_value(json!([
        {
            "name": "edge",
            "steps": [
                { "gateway": "inspect", "input": [0, 255], "expected": [1, 254] },
                { "gateway": "score", "input": [1.5, -2.0], "expected": [3.0, -4.0] },
                { "gateway": "classify", "input": {"pkt": "normal"}, "expected": {"label": "VERIFIED", "seen": 1} }
            ]
        }
    ]))
    .unwrap();

    let config = ServeConfig {
        manifest,
        baseline: compile_candidate(v1_src, "v1").unwrap(),
        scenarios,
        constitution: TrustedConstitution::pinned(constitution_src.as_bytes()),
        min_output: -1000.0,
        max_output: 1_000_000.0,
        tests: Vec::new(),
        port: 0,
        max_body_bytes: 1 << 20,
        options: ServeOptions {
            compiled_constitution: Some(compiled_const),
            watchdog: LiveWatchdogConfig {
                enabled: true,
                max_error_rate: 1.0,
                max_p99_ms: 0.0,
                window_size: 8,
                max_consecutive_traps: 1,
            },
            ..Default::default()
        },
    };
    let audit = EvolutionAuditLog::open(dir.join("audit.jsonl")).unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        serve(config, audit, move |a| ready_tx.send(a).unwrap(), |_| {})
    });
    let addr = ready_rx.recv().unwrap();

    let raw_http = |method: &str,
                    path: &str,
                    ct: &str,
                    body: &[u8]|
     -> (u16, Option<u64>, Vec<u8>) {
        let mut s = TcpStream::connect(addr).unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        s.write_all(body).unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let end = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&resp[..end]);
        let status: u16 = head[9..12].parse().unwrap();
        let gen = head
            .lines()
            .find_map(|l| l.strip_prefix("X-Iris-Generation: "))
            .map(|v| v.trim().parse().unwrap());
        (status, gen, resp[end + 4..].to_vec())
    };

    // Binary bytes_v1 (including NUL 0x00) and batch_f64_v1
    let (st, gen, out_bytes) = raw_http(
        "POST",
        "/call/inspect",
        "application/octet-stream",
        &[0x00, 0x41, 0xff],
    );
    assert_eq!(st, 200);
    assert_eq!(gen, Some(1));
    assert_eq!(out_bytes, vec![0x01, 0x40, 0xfe]);

    let mut f_in = Vec::new();
    for v in [1.25f64, -3.5f64] {
        f_in.extend_from_slice(&v.to_le_bytes());
    }
    let (st, _, f_out) = raw_http("POST", "/call/score", "application/octet-stream", &f_in);
    assert_eq!(st, 200);
    assert_eq!(f_out.len(), 16);
    assert_eq!(f64::from_le_bytes(f_out[0..8].try_into().unwrap()), 2.5);
    assert_eq!(f64::from_le_bytes(f_out[8..16].try_into().unwrap()), -7.0);

    // Parallel calls
    let handles: Vec<_> = (0..6)
        .map(|_| {
            std::thread::spawn(move || {
                let mut s = TcpStream::connect(addr).unwrap();
                let body = [0x10u8, 0x20, 0x30];
                let req = format!(
                    "POST /call/inspect HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                s.write_all(req.as_bytes()).unwrap();
                s.write_all(&body).unwrap();
                let mut resp = Vec::new();
                s.read_to_end(&mut resp).unwrap();
                let end = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                assert_eq!(resp[end + 4..], [0x11u8, 0x21, 0x31]);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    // Candidate violating constitution.iris is rejected at Gate 5
    let (st, _, body) = raw_http("POST", "/upgrade", "text/plain", bad_gate5_src.as_bytes());
    assert_eq!(st, 409);
    let rej: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(rej["gate"], "safety_constitution", "{rej}");

    // Valid v2 promotes to generation 2
    let (st, gen, body) = raw_http("POST", "/upgrade", "text/plain", v2_src.as_bytes());
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(gen, Some(2));

    // Normal call on gen 2 succeeds
    let (st, gen, body) = raw_http(
        "POST",
        "/call/classify",
        "application/json",
        br#"{"pkt":"ok"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen, Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["label"],
        "VERIFIED"
    );

    // Trigger live constitution violation -> watchdog auto-rolls back to gen 1!
    let (st, gen, _) = raw_http(
        "POST",
        "/call/classify",
        "application/json",
        br#"{"pkt":"trigger"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen, Some(2));

    // Next call is served by restored generation 1 with carried state (`seen` == 2 -> 3)!
    let (st, gen, body) = raw_http(
        "POST",
        "/call/classify",
        "application/json",
        br#"{"pkt":"ok"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen, Some(1));
    let out: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(out["label"], "OK", "{out}");
    assert_eq!(out["seen"], 3, "{out}");

    let (st, _, m_body) = raw_http("GET", "/metrics", "text/plain", &[]);
    assert_eq!(st, 200);
    let metrics_text = String::from_utf8_lossy(&m_body);
    assert!(
        metrics_text.contains("iris_evolve_auto_rollbacks_total 1"),
        "{metrics_text}"
    );

    let (st, _, _) = raw_http("POST", "/shutdown", "application/json", &[]);
    assert_eq!(st, 200);
    let report = server.join().unwrap().unwrap();
    assert_eq!(report.generation, 1);
    assert!(report
        .events
        .iter()
        .any(|e| e.kind == ServeEventKind::RolledBack));
    let records = read_verified_records(&dir.join("audit.jsonl")).unwrap();
    assert!(records.iter().any(|r| {
        r.event.kind == EvolutionEventKind::RolledBack
            && r.event.decision.as_deref() == Some("automatic live watchdog rollback")
    }));
    let _ = std::fs::remove_dir_all(dir);
}
