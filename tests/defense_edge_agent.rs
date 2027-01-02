//! Phase 4: End-to-end verification of `projects/defense_edge_agent/`.
//!
//! Exercises:
//! 1. Native mTLS + split data/admin listeners + Ed25519-signed & mTLS-pinned
//!    control plane + persistent HTTP/1.1 Keep-Alive data connections across
//!    hot-swaps + SHA-256-pinned executable `constitution.iris` + parallel
//!    `bytes_v1` / `batch_f64_v1` + HMAC-SHA256 `std.crypto` alert attestations
//!    + Gate 5 rejection (`unsafe_policy.iris`) + live trap recovery and
//!      automatic watchdog rollback (`panicking.iris`) + HMAC audit checkpoints.
//! 2. Out-of-process OS-sandboxed `--live-sandbox` worker execution for the same
//!    defense edge prototype.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ed25519_dalek::SigningKey;
use rcgen::{BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::Value;

use iris::codegen::llvm_orc::is_orc_jit_available;
use iris::evolution::audit::{read_verified_records, AuditTrustPolicy, EvolutionAuditLog};
use iris::evolution::auth::{
    sign_control_request_ed25519, unix_now_secs, ControlPlaneAuth, DEFAULT_MAX_SKEW_SECS,
};
use iris::evolution::constitution::CompiledConstitution;
use iris::evolution::manifest::ProgramManifest;
use iris::evolution::program::Scenario;
use iris::evolution::serve::{serve, LiveWatchdogConfig, ServeConfig, ServeOptions};
use iris::evolution::tls::{crypto_provider, ensure_crypto_provider, TlsServerConfig};
use iris::evolution::{compile_candidate_file, sha256_hex, TrustedConstitution};
use iris::sandbox::{NativeSandbox, ResourceLimits};

static DEFENSE_LOCK: Mutex<()> = Mutex::new(());

fn project_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("projects/defense_edge_agent")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "iris_defense_{name}_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestPki {
    ca_pem: String,
    server_cert_pem: String,
    server_key_pem: String,
    client_cert_pem: String,
    client_key_pem: String,
    client_cert_sha256: String,
}

fn generate_pki() -> TestPki {
    let mut ca_params = CertificateParams::new(vec!["defense-edge-ca".to_owned()]);
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = Certificate::from_params(ca_params).unwrap();

    let mut srv_params =
        CertificateParams::new(vec!["127.0.0.1".to_owned(), "localhost".to_owned()]);
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let srv = Certificate::from_params(srv_params).unwrap();

    let mut cli_params = CertificateParams::new(vec!["tactical-ops".to_owned()]);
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
    for c in CertificateDer::pem_slice_iter(pki.ca_pem.as_bytes()) {
        roots.add(c.unwrap()).unwrap();
    }
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(pki.client_cert_pem.as_bytes())
            .map(|c| c.unwrap())
            .collect();
    let key = PrivateKeyDer::from_pem_slice(pki.client_key_pem.as_bytes()).unwrap();
    Arc::new(
        ClientConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(certs, key)
            .unwrap(),
    )
}

struct KeepAliveTlsClient {
    stream: StreamOwned<ClientConnection, TcpStream>,
    buf: Vec<u8>,
}

impl KeepAliveTlsClient {
    fn connect(addr: SocketAddr, cfg: &Arc<ClientConfig>) -> Self {
        let tcp = TcpStream::connect(addr).unwrap();
        let name = ServerName::try_from("localhost").unwrap().to_owned();
        let conn = ClientConnection::new(Arc::clone(cfg), name).unwrap();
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
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Option<u64>, Vec<u8>) {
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
        let head_end = loop {
            if let Some(pos) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = self.stream.read(&mut chunk).unwrap();
            assert!(n > 0, "mTLS stream closed unexpectedly reading headers");
            self.buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&self.buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let status: u16 = lines.next().unwrap()[9..12].parse().unwrap();
        let mut content_len = 0usize;
        let mut generation = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim();
                if k == "content-length" {
                    content_len = v.parse().unwrap();
                } else if k == "x-iris-generation" {
                    generation = Some(v.parse().unwrap());
                }
            }
        }
        let mut rest = self.buf.split_off(head_end + 4);
        self.buf.clear();
        while rest.len() < content_len {
            let n = self.stream.read(&mut chunk).unwrap();
            assert!(n > 0, "mTLS stream closed unexpectedly reading body");
            rest.extend_from_slice(&chunk[..n]);
        }
        let out = rest[..content_len].to_vec();
        rest.drain(..content_len);
        self.buf = rest;
        (status, generation, out)
    }
}

fn plain_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    ct: &str,
    body: &[u8],
) -> (u16, Option<u64>, Vec<u8>) {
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
    let gen_hdr = head
        .lines()
        .find_map(|l| l.strip_prefix("X-Iris-Generation: "))
        .map(|v| v.trim().parse().unwrap());
    (status, gen_hdr, resp[end + 4..].to_vec())
}

#[test]
fn palantir_defense_edge_mtls_keepalive_constitution_and_live_rollback() {
    let _guard = DEFENSE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; defense edge end-to-end test skipped");
        return;
    }

    let proj = project_dir();
    let work = TempDir::new("e2e");
    let pki = generate_pki();
    std::fs::write(work.0.join("ca.pem"), &pki.ca_pem).unwrap();
    std::fs::write(work.0.join("srv.pem"), &pki.server_cert_pem).unwrap();
    std::fs::write(work.0.join("srv.key"), &pki.server_key_pem).unwrap();

    let manifest: ProgramManifest =
        serde_json::from_str(&std::fs::read_to_string(proj.join("program.json")).unwrap()).unwrap();
    let scenarios: Vec<Scenario> =
        serde_json::from_str(&std::fs::read_to_string(proj.join("scenarios.json")).unwrap())
            .unwrap();
    let const_src = std::fs::read_to_string(proj.join("constitution.iris")).unwrap();
    let const_sha = sha256_hex(const_src.as_bytes());
    let compiled_const = Arc::new(
        CompiledConstitution::from_source(const_src.as_bytes(), &const_sha, true).unwrap(),
    );

    let baseline = compile_candidate_file(&proj.join("v1.iris")).unwrap();
    let v2_src = std::fs::read_to_string(proj.join("v2.iris")).unwrap();
    let unsafe_src = std::fs::read_to_string(proj.join("candidates/unsafe_policy.iris")).unwrap();
    let panicking_src = std::fs::read_to_string(proj.join("candidates/panicking.iris")).unwrap();

    let signing_key = SigningKey::from_bytes(&[11u8; 32]);
    let mut keys = BTreeMap::new();
    keys.insert("defense-ops".to_owned(), signing_key.verifying_key());
    let mut pins = BTreeSet::new();
    pins.insert(pki.client_cert_sha256.clone());

    let admin_port_file = work.0.join("admin.port");
    let audit_dir = work.0.join("audit");
    let ckpt_dir = work.0.join("checkpoints");
    std::fs::create_dir_all(&audit_dir).unwrap();
    std::fs::create_dir_all(&ckpt_dir).unwrap();
    let audit_path = audit_dir.join("audit.jsonl");
    let primary_ckpt = ckpt_dir.join("head.json");
    let mirror_ckpt = ckpt_dir.join("head.mirror.json");
    let policy = AuditTrustPolicy {
        hmac_key: Some(b"palantir-edge-audit-hmac-key".to_vec()),
        checkpoint_mirrors: vec![mirror_ckpt.clone()],
        require_separate_domain: true,
    };
    let audit =
        EvolutionAuditLog::open_with_trusted_checkpoint(&audit_path, &primary_ckpt, policy.clone())
            .unwrap();

    let tls = TlsServerConfig {
        cert_pem: work.0.join("srv.pem"),
        key_pem: work.0.join("srv.key"),
        client_ca_pem: Some(work.0.join("ca.pem")),
        require_client_cert: true,
    };

    let config = ServeConfig {
        manifest,
        baseline,
        scenarios,
        constitution: TrustedConstitution::pinned(const_src.into_bytes()),
        min_output: -10_000.0,
        max_output: 10_000.0,
        tests: Vec::new(),
        port: 0,
        max_body_bytes: 1 << 20,
        options: ServeOptions {
            bind: "127.0.0.1".to_owned(),
            admin_bind: Some("127.0.0.1".to_owned()),
            admin_port: Some(0),
            admin_port_file: Some(admin_port_file.clone()),
            allow_insecure_bind: false,
            tls: Some(tls),
            control_auth: ControlPlaneAuth::And(vec![
                ControlPlaneAuth::MtlsPinned {
                    allowed_cert_sha256: pins,
                },
                ControlPlaneAuth::Ed25519 {
                    trusted_keys: keys,
                    max_skew_secs: DEFAULT_MAX_SKEW_SECS,
                },
            ]),
            keep_alive_timeout_ms: 30_000,
            max_keep_alive_requests: 1000,
            min_improved_steps: 1,
            compiled_constitution: Some(compiled_const),
            watchdog: LiveWatchdogConfig {
                enabled: true,
                max_error_rate: 1.0,
                max_p99_ms: 0.0,
                window_size: 16,
                max_consecutive_traps: 1,
            },
            live_sandbox: None,
            judge: None,
        },
    };

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        serve(config, audit, move |a| ready_tx.send(a).unwrap(), |_| {})
    });
    let data_addr = ready_rx.recv().unwrap();
    let admin_port: u16 = std::fs::read_to_string(&admin_port_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let admin_addr = SocketAddr::from(([127, 0, 0, 1], admin_port));

    let client_cfg = build_mtls_client(&pki);
    let mut data_conn = KeepAliveTlsClient::connect(data_addr, &client_cfg);
    let mut admin_conn = KeepAliveTlsClient::connect(admin_addr, &client_cfg);

    // 1. Admin endpoint rejected on data plane (403)
    let (st, _, _) = data_conn.request("POST", "/upgrade", "text/plain", &[], v2_src.as_bytes());
    assert_eq!(st, 403);

    // 2. Parallel bytes_v1 & batch_f64_v1 + stateful HMAC-attested classify_packet on persistent Keep-Alive mTLS connection
    let (st, gen_hdr, b_out) = data_conn.request(
        "POST",
        "/call/inspect_frame",
        "application/octet-stream",
        &[],
        &[0x00, 90, 0xff],
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(1));
    assert_eq!(b_out, vec![90, 0, 255 ^ 90]);

    let mut f_in = Vec::new();
    for x in [2.0f64, -4.0f64] {
        f_in.extend_from_slice(&x.to_le_bytes());
    }
    let (st, _, f_out) = data_conn.request(
        "POST",
        "/call/score_telemetry",
        "application/octet-stream",
        &[],
        &f_in,
    );
    assert_eq!(st, 200);
    assert_eq!(f64::from_le_bytes(f_out[0..8].try_into().unwrap()), 3.0);
    assert_eq!(f64::from_le_bytes(f_out[8..16].try_into().unwrap()), -6.0);

    let (st, gen_hdr, j1) = data_conn.request(
        "POST",
        "/call/classify_packet",
        "application/json",
        &[],
        br#"{"payload":"OK_TRAFFIC"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(1));
    let v1_json: Value = serde_json::from_slice(&j1).unwrap();
    assert_eq!(v1_json["ver"], 1);
    assert_eq!(v1_json["seen"], 1);
    assert_eq!(v1_json["hmac"].as_str().unwrap().len(), 64);

    // Helper for signed + mTLS-pinned admin requests
    let signed_post =
        |conn: &mut KeepAliveTlsClient, path: &str, body: &[u8]| -> (u16, Option<u64>, Vec<u8>) {
            let ts = unix_now_secs();
            let nonce = format!("defense-nonce-{:032x}", rand::random::<u128>());
            let hdrs = sign_control_request_ed25519(
                &signing_key,
                "defense-ops",
                "POST",
                path,
                body,
                ts,
                &nonce,
            );
            let hdr_refs: Vec<(&str, &str)> =
                hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            conn.request("POST", path, "text/plain", &hdr_refs, body)
        };

    // 3. Reject constitutional violator at Gate 5
    let (st, _, rej_body) = signed_post(&mut admin_conn, "/upgrade", unsafe_src.as_bytes());
    assert_eq!(st, 409);
    let rej_json: Value = serde_json::from_slice(&rej_body).unwrap();
    assert_eq!(rej_json["gate"], "safety_constitution", "{rej_json}");

    // 4. Promote v2 (passes all 7 gates, reduces scenario misses 2 -> 1) WITHOUT dropping data_conn
    let (st, gen_hdr, upg_body) = signed_post(&mut admin_conn, "/upgrade", v2_src.as_bytes());
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&upg_body));
    assert_eq!(gen_hdr, Some(2));

    let (st, gen_hdr, j2) = data_conn.request(
        "POST",
        "/call/classify_packet",
        "application/json",
        &[],
        br#"{"payload":"CMD_INJECT"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(2));
    let v2_json: Value = serde_json::from_slice(&j2).unwrap();
    assert_eq!(v2_json["decision"], "BLOCK");
    assert_eq!(v2_json["ver"], 2);
    assert_eq!(v2_json["seen"], 2);

    // 5. Promote panicking candidate (passes all offline gates, gen 3), trigger 0-day trap -> HTTP 500 + auto-rollback to gen 2!
    let (st, gen_hdr, p_body) = signed_post(&mut admin_conn, "/upgrade", panicking_src.as_bytes());
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&p_body));
    assert_eq!(gen_hdr, Some(3));

    let (st, _, trap_body) = data_conn.request(
        "POST",
        "/call/classify_packet",
        "application/json",
        &[],
        br#"{"payload":"MALFORMED_0DAY"}"#,
    );
    assert_eq!(st, 500, "{}", String::from_utf8_lossy(&trap_body));

    // Next call on SAME Keep-Alive mTLS socket serves seamlessly on rolled-back generation 2!
    let (st, gen_hdr, j_rb) = data_conn.request(
        "POST",
        "/call/classify_packet",
        "application/json",
        &[],
        br#"{"payload":"CMD_INJECT"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(2));
    let rb_json: Value = serde_json::from_slice(&j_rb).unwrap();
    assert_eq!(rb_json["ver"], 2);
    assert!(rb_json["seen"].as_i64().unwrap() >= 3, "{rb_json}");

    // 6. Verify Prometheus metrics
    let (st, _, met) = admin_conn.request("GET", "/metrics", "text/plain", &[], b"");
    assert_eq!(st, 200);
    let met_txt = String::from_utf8_lossy(&met);
    assert!(
        met_txt.contains("iris_evolve_auto_rollbacks_total 1"),
        "{met_txt}"
    );
    assert!(met_txt.contains("iris_evolve_traps_total 1"), "{met_txt}");

    let (st, _, _) = signed_post(&mut admin_conn, "/shutdown", b"");
    assert_eq!(st, 200);
    server.join().unwrap().unwrap();

    // 7. Verify HMAC-authenticated tamper-evident audit chain + cross-domain checkpoint mirror
    assert!(primary_ckpt.is_file());
    assert!(mirror_ckpt.is_file());
    let _reverified =
        EvolutionAuditLog::open_with_trusted_checkpoint(&audit_path, &primary_ckpt, policy)
            .unwrap();
    let records = read_verified_records(&audit_path).unwrap();
    assert!(records.len() >= 10, "expected full governance chain");
}

#[test]
fn palantir_defense_edge_under_live_os_sandbox() {
    let _guard = DEFENSE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if !NativeSandbox::detect().availability().is_enforced() || !is_orc_jit_available() {
        eprintln!("enforced OS sandbox or ORC unavailable; defense sandbox test skipped");
        return;
    }

    let proj = project_dir();
    let work = TempDir::new("sandbox");
    let manifest: ProgramManifest =
        serde_json::from_str(&std::fs::read_to_string(proj.join("program.json")).unwrap()).unwrap();
    let scenarios: Vec<Scenario> =
        serde_json::from_str(&std::fs::read_to_string(proj.join("scenarios.json")).unwrap())
            .unwrap();
    let const_src = std::fs::read_to_string(proj.join("constitution.iris")).unwrap();
    let const_sha = sha256_hex(const_src.as_bytes());
    let compiled_const = Arc::new(
        CompiledConstitution::from_source(const_src.as_bytes(), &const_sha, true).unwrap(),
    );
    let baseline = compile_candidate_file(&proj.join("v1.iris")).unwrap();
    let v2_src = std::fs::read_to_string(proj.join("v2.iris")).unwrap();
    let panicking_src = std::fs::read_to_string(proj.join("candidates/panicking.iris")).unwrap();

    let options = ServeOptions {
        compiled_constitution: Some(compiled_const),
        live_sandbox: Some(ResourceLimits::default()),
        watchdog: LiveWatchdogConfig {
            enabled: true,
            max_error_rate: 1.0,
            max_p99_ms: 0.0,
            window_size: 10,
            max_consecutive_traps: 1,
        },
        ..ServeOptions::default()
    };

    let config = ServeConfig {
        manifest,
        baseline,
        scenarios,
        constitution: TrustedConstitution::pinned(const_src.into_bytes()),
        min_output: -10_000.0,
        max_output: 10_000.0,
        tests: Vec::new(),
        port: 0,
        max_body_bytes: 1 << 20,
        options,
    };
    let audit = EvolutionAuditLog::open(work.0.join("audit.jsonl")).unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        serve(config, audit, move |a| ready_tx.send(a).unwrap(), |_| {})
    });
    let addr = ready_rx.recv().unwrap();

    let (st, gen_hdr, j1) = plain_http(
        addr,
        "POST",
        "/call/classify_packet",
        "application/json",
        br#"{"payload":"ok"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(1));
    let v1_json: Value = serde_json::from_slice(&j1).unwrap();
    assert_eq!(v1_json["ver"], 1);
    assert_eq!(v1_json["seen"], 1);

    let (st, gen_hdr, b) = plain_http(addr, "POST", "/upgrade", "text/plain", v2_src.as_bytes());
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&b));
    assert_eq!(gen_hdr, Some(2));

    let (st, gen_hdr, j2) = plain_http(
        addr,
        "POST",
        "/call/classify_packet",
        "application/json",
        br#"{"payload":"CMD_INJECT"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(2));
    let v2_json: Value = serde_json::from_slice(&j2).unwrap();
    assert_eq!(v2_json["ver"], 2);
    assert_eq!(v2_json["seen"], 2);

    let (st, gen_hdr, b) = plain_http(
        addr,
        "POST",
        "/upgrade",
        "text/plain",
        panicking_src.as_bytes(),
    );
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&b));
    assert_eq!(gen_hdr, Some(3));

    let (st, _, _) = plain_http(
        addr,
        "POST",
        "/call/classify_packet",
        "application/json",
        br#"{"payload":"MALFORMED_0DAY"}"#,
    );
    assert_eq!(st, 500);

    let (st, gen_hdr, j_rb) = plain_http(
        addr,
        "POST",
        "/call/classify_packet",
        "application/json",
        br#"{"payload":"ok"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(2));
    assert_eq!(serde_json::from_slice::<Value>(&j_rb).unwrap()["ver"], 2);

    let (st, _, _) = plain_http(addr, "POST", "/shutdown", "text/plain", b"");
    assert_eq!(st, 200);
    server.join().unwrap().unwrap();
}
