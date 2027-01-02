//! End-to-end defense & C4ISR integration verification for `projects/target_takedown/`.
//!
//! Exercises the complete production IRIS defense stack against `projects/target_takedown`:
//! 1. Hosted ROE evolution server (`iris evolve-serve`): native RFC 9113 HTTP/2 (`ALPN "h2"`),
//!    mTLS client certificates, split data/admin listeners, Ed25519 + mTLS-pin control auth,
//!    SHA-256-pinned executable `constitution.iris`, parallel `bytes_v1` / `batch_f64_v1` + stateful
//!    `json_v1` gateways, Gate 5 rejection (`rogue_roe.iris`), state-carrying hot-swap (`v2.iris`),
//!    live trap capture + automatic watchdog rollback (`zero_day_trap.iris`), Prometheus `/metrics`,
//!    and HMAC-authenticated tamper-evident audit checkpoints.
//! 2. OS-sandboxed `--live-sandbox` worker execution (AppContainer on Windows / isolated worker)
//!    for `projects/target_takedown/roe_policy/`.
//! 3. Standalone compiled native binary execution of `projects/target_takedown/main.iris`:
//!    `--defense-self-test` + live non-blocking async HTTP/1.1 C2 uplink (`--c2-url`) + verified
//!    on-disk audit chain (`--audit-path`) + `--headless-snapshot` tactical HUD PNG rendering.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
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
use iris::evolution::http2::{encode_literal_header, encode_str, write_frame, H2_PREFACE};
use iris::evolution::manifest::ProgramManifest;
use iris::evolution::program::Scenario;
use iris::evolution::serve::{serve, LiveWatchdogConfig, ServeConfig, ServeOptions};
use iris::evolution::tls::{crypto_provider, ensure_crypto_provider, TlsServerConfig};
use iris::evolution::{compile_candidate_file, sha256_hex, TrustedConstitution};
use iris::sandbox::{NativeSandbox, ResourceLimits};

static TAKEDOWN_LOCK: Mutex<()> = Mutex::new(());

fn iris_bin() -> &'static str {
    env!("CARGO_BIN_EXE_iris")
}

fn project_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("projects/target_takedown")
}

fn roe_dir() -> PathBuf {
    project_dir().join("roe_policy")
}

fn sibling_dll(name: &str) -> PathBuf {
    let exe = Path::new(iris_bin());
    exe.parent().unwrap().join(name)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("iris_td_{name}_{}_{nanos}", std::process::id(),));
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
    let mut ca_params = CertificateParams::new(vec!["aegis-takedown-ca".to_owned()]);
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = Certificate::from_params(ca_params).unwrap();

    let mut srv_params =
        CertificateParams::new(vec!["127.0.0.1".to_owned(), "localhost".to_owned()]);
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let srv = Certificate::from_params(srv_params).unwrap();

    let mut cli_params = CertificateParams::new(vec!["aegis-c2-ops".to_owned()]);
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

fn build_h2_mtls_client(pki: &TestPki) -> Arc<ClientConfig> {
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
    let mut cfg = ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key)
        .unwrap();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Arc::new(cfg)
}

fn encode_h2_request_with_headers(
    method: &str,
    path: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    has_body: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    match method {
        "GET" => out.push(0x80 | 2),
        "POST" => out.push(0x80 | 3),
        other => encode_literal_header(&mut out, ":method", other, true),
    }
    out.push(4);
    encode_str(&mut out, path.as_bytes(), true);
    out.push(0x80 | 7); // :scheme https
    if has_body {
        encode_literal_header(&mut out, "content-type", content_type, false);
    }
    for (k, v) in extra_headers {
        encode_literal_header(&mut out, &k.to_ascii_lowercase(), v, false);
    }
    out
}

fn decode_hpack_literal_block(mut data: &[u8]) -> BTreeMap<String, String> {
    fn dec_int(input: &[u8], prefix: u8) -> (usize, &[u8]) {
        let mask = ((1u16 << prefix) - 1) as u8;
        let first = (input[0] & mask) as usize;
        let mut rest = &input[1..];
        if first < mask as usize {
            return (first, rest);
        }
        let mut val = first;
        let mut m = 0usize;
        loop {
            let b = rest[0];
            rest = &rest[1..];
            val += ((b & 0x7f) as usize) << m;
            if b & 0x80 == 0 {
                return (val, rest);
            }
            m += 7;
        }
    }
    fn dec_str(input: &[u8]) -> (String, &[u8]) {
        let huff = (input[0] & 0x80) != 0;
        let (len, rest) = dec_int(input, 7);
        let raw = &rest[..len];
        let after = &rest[len..];
        let bytes = if huff {
            iris::evolution::http2::hpack_huffman_decode(raw).unwrap()
        } else {
            raw.to_vec()
        };
        (String::from_utf8(bytes).unwrap(), after)
    }

    let static_entries: [(&str, &str); 14] = [
        (":authority", ""),
        (":method", "GET"),
        (":method", "POST"),
        (":path", "/"),
        (":path", "/index.html"),
        (":scheme", "http"),
        (":scheme", "https"),
        (":status", "200"),
        (":status", "204"),
        (":status", "206"),
        (":status", "304"),
        (":status", "400"),
        (":status", "404"),
        (":status", "500"),
    ];
    let mut map = BTreeMap::new();
    while !data.is_empty() {
        let b = data[0];
        if b & 0x80 != 0 {
            let (idx, rest) = dec_int(data, 7);
            data = rest;
            let (k, v) = static_entries[idx - 1];
            map.insert(k.to_owned(), v.to_owned());
        } else {
            let (idx, rest) = dec_int(data, 4);
            let (k, rest) = if idx == 0 {
                dec_str(rest)
            } else {
                let k = match idx {
                    8 => ":status",
                    28 => "content-length",
                    31 => "content-type",
                    _ => "unknown",
                };
                (k.to_owned(), rest)
            };
            let (v, rest) = dec_str(rest);
            data = rest;
            map.insert(k, v);
        }
    }
    map
}

type StreamResponses = BTreeMap<u32, (u16, Option<u64>, Vec<u8>)>;

struct H2TestClient<S: Read + Write> {
    stream: S,
    next_sid: u32,
}

impl<S: Read + Write> H2TestClient<S> {
    fn handshake(mut stream: S) -> Self {
        stream.write_all(H2_PREFACE).unwrap();
        write_frame(&mut stream, 0x4, 0, 0, &[]).unwrap();
        stream.flush().unwrap();
        Self {
            stream,
            next_sid: 1,
        }
    }

    fn read_frame(&mut self) -> (u8, u8, u32, Vec<u8>) {
        let mut hdr = [0u8; 9];
        self.stream.read_exact(&mut hdr).unwrap();
        let len = ((hdr[0] as usize) << 16) | ((hdr[1] as usize) << 8) | (hdr[2] as usize);
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.stream.read_exact(&mut payload).unwrap();
        }
        let sid = u32::from_be_bytes([hdr[5] & 0x7f, hdr[6], hdr[7], hdr[8]]);
        (hdr[3], hdr[4], sid, payload)
    }

    fn send_request(
        &mut self,
        method: &str,
        path: &str,
        ct: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> u32 {
        let sid = self.next_sid;
        self.next_sid += 2;
        let hpack =
            encode_h2_request_with_headers(method, path, ct, extra_headers, !body.is_empty());
        if body.is_empty() {
            write_frame(&mut self.stream, 0x1, 0x4 | 0x1, sid, &hpack).unwrap();
        } else {
            write_frame(&mut self.stream, 0x1, 0x4, sid, &hpack).unwrap();
            write_frame(&mut self.stream, 0x0, 0x1, sid, body).unwrap();
        }
        self.stream.flush().unwrap();
        sid
    }

    fn collect_stream(&mut self, expected_sid: u32) -> (u16, Option<u64>, Vec<u8>) {
        let (mut map, _) = self.collect_streams(&[expected_sid]);
        map.remove(&expected_sid).unwrap()
    }

    fn collect_streams(&mut self, expected_ids: &[u32]) -> (StreamResponses, Option<[u8; 8]>) {
        let mut partial: BTreeMap<u32, (u16, Option<u64>, Vec<u8>, bool)> = BTreeMap::new();
        let mut ping_ack = None;
        loop {
            let done = expected_ids
                .iter()
                .all(|id| partial.get(id).is_some_and(|s| s.3));
            if done {
                break;
            }
            let (ftype, flags, sid, payload) = self.read_frame();
            match ftype {
                0x4 => {
                    if flags & 0x1 == 0 {
                        write_frame(&mut self.stream, 0x4, 0x1, 0, &[]).unwrap();
                        self.stream.flush().unwrap();
                    }
                }
                0x6 => {
                    if flags & 0x1 != 0 && payload.len() == 8 {
                        let mut arr = [0u8; 8];
                        arr.copy_from_slice(&payload);
                        ping_ack = Some(arr);
                    }
                }
                0x1 => {
                    let hdrs = decode_hpack_literal_block(&payload);
                    let status = hdrs[":status"].parse().unwrap();
                    let gen = hdrs.get("x-iris-generation").and_then(|v| v.parse().ok());
                    let entry = partial
                        .entry(sid)
                        .or_insert((status, gen, Vec::new(), false));
                    entry.0 = status;
                    entry.1 = gen;
                    if flags & 0x1 != 0 {
                        entry.3 = true;
                    }
                }
                0x0 => {
                    let entry = partial.entry(sid).or_insert((0, None, Vec::new(), false));
                    entry.2.extend_from_slice(&payload);
                    if flags & 0x1 != 0 {
                        entry.3 = true;
                    }
                }
                _ => {}
            }
        }
        let out = partial
            .into_iter()
            .map(|(k, (st, g, b, _))| (k, (st, g, b)))
            .collect();
        (out, ping_ack)
    }
}

fn connect_h2_mtls(
    addr: SocketAddr,
    cfg: &Arc<ClientConfig>,
) -> H2TestClient<StreamOwned<ClientConnection, TcpStream>> {
    let tcp = TcpStream::connect(addr).unwrap();
    let conn = ClientConnection::new(
        Arc::clone(cfg),
        ServerName::try_from("localhost").unwrap().to_owned(),
    )
    .unwrap();
    let mut tls = StreamOwned::new(conn, tcp);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock).unwrap();
    }
    assert_eq!(tls.conn.alpn_protocol(), Some(b"h2".as_slice()));
    H2TestClient::handshake(tls)
}

fn plain_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
) -> (u16, Option<u64>, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    s.flush().unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let sep = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let hdr_str = std::str::from_utf8(&raw[..sep]).unwrap();
    let status = hdr_str
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let gen = hdr_str
        .lines()
        .find_map(|l| l.strip_prefix("X-Iris-Generation: "))
        .and_then(|v| v.trim().parse().ok());
    (status, gen, raw[sep + 4..].to_vec())
}

#[test]
fn target_takedown_roe_http2_mtls_and_watchdog_rollback() {
    let _guard = TAKEDOWN_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; target_takedown HTTP/2 mTLS test skipped");
        return;
    }

    let dir = roe_dir();
    let work = TempDir::new("h2_mtls");
    let pki = generate_pki();
    std::fs::write(work.0.join("ca.pem"), &pki.ca_pem).unwrap();
    std::fs::write(work.0.join("srv.pem"), &pki.server_cert_pem).unwrap();
    std::fs::write(work.0.join("srv.key"), &pki.server_key_pem).unwrap();

    let manifest: ProgramManifest =
        serde_json::from_str(&std::fs::read_to_string(dir.join("program.json")).unwrap()).unwrap();
    let scenarios: Vec<Scenario> =
        serde_json::from_str(&std::fs::read_to_string(dir.join("scenarios.json")).unwrap())
            .unwrap();
    let const_src = std::fs::read_to_string(dir.join("constitution.iris")).unwrap();
    let const_sha = sha256_hex(const_src.as_bytes());
    let compiled_const = Arc::new(
        CompiledConstitution::from_source(const_src.as_bytes(), &const_sha, true).unwrap(),
    );
    let baseline = compile_candidate_file(&dir.join("v1.iris")).unwrap();
    let v2_src = std::fs::read_to_string(dir.join("v2.iris")).unwrap();
    let rogue_src = std::fs::read_to_string(dir.join("candidates/rogue_roe.iris")).unwrap();
    let trap_src = std::fs::read_to_string(dir.join("candidates/zero_day_trap.iris")).unwrap();

    let signing_key = SigningKey::from_bytes(&[23u8; 32]);
    let mut keys = BTreeMap::new();
    keys.insert("aegis-ops".to_owned(), signing_key.verifying_key());
    let mut pins = BTreeSet::new();
    pins.insert(pki.client_cert_sha256.clone());

    let audit_dir = work.0.join("audit");
    let ckpt_dir = work.0.join("checkpoints");
    std::fs::create_dir_all(&audit_dir).unwrap();
    std::fs::create_dir_all(&ckpt_dir).unwrap();
    let audit_path = audit_dir.join("roe_audit.jsonl");
    let primary_ckpt = ckpt_dir.join("head.json");
    let mirror_ckpt = ckpt_dir.join("head.mirror.json");
    let policy = AuditTrustPolicy {
        hmac_key: Some(b"aegis-takedown-audit-hmac-key".to_vec()),
        checkpoint_mirrors: vec![mirror_ckpt.clone()],
        require_separate_domain: true,
    };
    let audit =
        EvolutionAuditLog::open_with_trusted_checkpoint(&audit_path, &primary_ckpt, policy.clone())
            .unwrap();

    let admin_port_file = work.0.join("admin.port");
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
            tls: Some(TlsServerConfig {
                cert_pem: work.0.join("srv.pem"),
                key_pem: work.0.join("srv.key"),
                client_ca_pem: Some(work.0.join("ca.pem")),
                require_client_cert: true,
            }),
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
            judge: None,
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
        },
    };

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
    let admin_addr = SocketAddr::from(([127, 0, 0, 1], admin_port.unwrap()));

    let client_cfg = build_h2_mtls_client(&pki);
    let mut h2_data = connect_h2_mtls(data_addr, &client_cfg);
    let mut h2_admin = connect_h2_mtls(admin_addr, &client_cfg);

    // 1. Admin endpoint rejected on data plane
    let s_unauth = h2_data.send_request("POST", "/upgrade", "text/plain", &[], v2_src.as_bytes());
    let (st, _, _) = h2_data.collect_stream(s_unauth);
    assert_eq!(st, 403);

    // 2. Multiplexed HTTP/2 streams on Gen 1 (bytes_v1, batch_f64_v1, friendly DENY, hostile ENGAGE)
    let mut f_in = Vec::new();
    for x in [0.8f64, 1.0f64] {
        f_in.extend_from_slice(&x.to_le_bytes());
    }
    let s_bytes = h2_data.send_request(
        "POST",
        "/call/verify_sensor_frame",
        "application/octet-stream",
        &[],
        &[0x00, 90, 0xff],
    );
    let s_kin = h2_data.send_request(
        "POST",
        "/call/score_track_kinematics",
        "application/octet-stream",
        &[],
        &f_in,
    );
    let s_fr = h2_data.send_request(
        "POST",
        "/call/authorize_engagement",
        "application/json",
        &[],
        br#"{"track_id":10,"friendly":true,"occluded":false,"low_conf":false,"operator_confirm":true}"#,
    );
    let s_eng = h2_data.send_request(
        "POST",
        "/call/authorize_engagement",
        "application/json",
        &[],
        br#"{"track_id":11,"friendly":false,"occluded":false,"low_conf":false,"operator_confirm":true,"high_threat":true}"#,
    );
    let (batch, _) = h2_data.collect_streams(&[s_bytes, s_kin, s_fr, s_eng]);
    assert_eq!(batch[&s_bytes].0, 200);
    assert_eq!(batch[&s_bytes].2, vec![90, 0, 255 ^ 90]);
    assert_eq!(batch[&s_kin].0, 200);
    assert_eq!(
        f64::from_le_bytes(batch[&s_kin].2[0..8].try_into().unwrap()),
        1.0
    );
    let fr_json: Value = serde_json::from_slice(&batch[&s_fr].2).unwrap();
    assert_eq!(fr_json["decision"], "DENY_FRIENDLY");
    let eng_json: Value = serde_json::from_slice(&batch[&s_eng].2).unwrap();
    assert_eq!(eng_json["decision"], "ENGAGE");
    assert_eq!(eng_json["priority"], "STD");
    assert_eq!(eng_json["hmac"].as_str().unwrap().len(), 64);

    let signed_h2_post = |cli: &mut H2TestClient<StreamOwned<ClientConnection, TcpStream>>,
                          path: &str,
                          body: &[u8]|
     -> (u16, Option<u64>, Vec<u8>) {
        let ts = unix_now_secs();
        let nonce = format!("td-nonce-{:032x}", rand::random::<u128>());
        let hdrs =
            sign_control_request_ed25519(&signing_key, "aegis-ops", "POST", path, body, ts, &nonce);
        let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let sid = cli.send_request("POST", path, "text/plain", &refs, body);
        cli.collect_stream(sid)
    };

    // 3. Reject rogue ROE candidate at Gate 5 (`safety_constitution`)
    let (st, _, rej_body) = signed_h2_post(&mut h2_admin, "/upgrade", rogue_src.as_bytes());
    assert_eq!(st, 409, "{}", String::from_utf8_lossy(&rej_body));
    let rej_json: Value = serde_json::from_slice(&rej_body).unwrap();
    assert_eq!(rej_json["gate"], "safety_constitution", "{rej_json}");

    // 4. Hot-swap to v2.iris over live HTTP/2 WITHOUT dropping h2_data
    let (st, gen_hdr, upg_body) = signed_h2_post(&mut h2_admin, "/upgrade", v2_src.as_bytes());
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&upg_body));
    assert_eq!(gen_hdr, Some(2));

    let s_v2 = h2_data.send_request(
        "POST",
        "/call/authorize_engagement",
        "application/json",
        &[],
        br#"{"track_id":12,"friendly":false,"occluded":false,"low_conf":false,"operator_confirm":true,"high_threat":true}"#,
    );
    let (st, gen_hdr, j2) = h2_data.collect_stream(s_v2);
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(2));
    let v2_json: Value = serde_json::from_slice(&j2).unwrap();
    assert_eq!(v2_json["decision"], "ENGAGE");
    assert_eq!(v2_json["priority"], "HIGH");
    assert_eq!(v2_json["ver"], 2);
    assert_eq!(v2_json["auth_count"], 2);

    // 5. Promote zero_day_trap.iris (gen 3), trigger trap -> watchdog auto-rollbacks to gen 2!
    let (st, gen_hdr, t_body) = signed_h2_post(&mut h2_admin, "/upgrade", trap_src.as_bytes());
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&t_body));
    assert_eq!(gen_hdr, Some(3));

    let s_trap = h2_data.send_request(
        "POST",
        "/call/authorize_engagement",
        "application/json",
        &[],
        br#"{"track_id":13,"note":"FAULT_TRIGGER","operator_confirm":true}"#,
    );
    let (st, _, _) = h2_data.collect_stream(s_trap);
    assert_eq!(st, 500);

    let s_after = h2_data.send_request(
        "POST",
        "/call/authorize_engagement",
        "application/json",
        &[],
        br#"{"track_id":14,"friendly":false,"occluded":false,"low_conf":false,"operator_confirm":true,"high_threat":true}"#,
    );
    let (st, gen_hdr, j_rb) = h2_data.collect_stream(s_after);
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(2));
    let rb_json: Value = serde_json::from_slice(&j_rb).unwrap();
    assert_eq!(rb_json["ver"], 2);
    assert!(rb_json["auth_count"].as_i64().unwrap() >= 3);

    // 6. Verify HTTP/2 + watchdog Prometheus metrics
    let s_met = h2_admin.send_request("GET", "/metrics", "text/plain", &[], b"");
    let (st, _, met) = h2_admin.collect_stream(s_met);
    assert_eq!(st, 200);
    let met_txt = String::from_utf8_lossy(&met);
    assert!(
        met_txt.contains("iris_evolve_h2_streams_total"),
        "{met_txt}"
    );
    assert!(
        met_txt.contains("iris_evolve_auto_rollbacks_total 1"),
        "{met_txt}"
    );
    assert!(met_txt.contains("iris_evolve_traps_total 1"), "{met_txt}");

    let (st, _, _) = signed_h2_post(&mut h2_admin, "/shutdown", b"");
    assert_eq!(st, 200);
    server.join().unwrap().unwrap();

    // 7. Verify HMAC audit checkpoint + full chain
    assert!(primary_ckpt.is_file());
    assert!(mirror_ckpt.is_file());
    let _rev = EvolutionAuditLog::open_with_trusted_checkpoint(&audit_path, &primary_ckpt, policy)
        .unwrap();
    let recs = read_verified_records(&audit_path).unwrap();
    assert!(recs.len() >= 10);
}

#[test]
fn target_takedown_roe_live_sandbox_appcontainer() {
    let _guard = TAKEDOWN_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if !NativeSandbox::detect().availability().is_enforced() || !is_orc_jit_available() {
        eprintln!("enforced OS sandbox or ORC unavailable; target_takedown sandbox test skipped");
        return;
    }

    let dir = roe_dir();
    let work = TempDir::new("sandbox");
    let manifest: ProgramManifest =
        serde_json::from_str(&std::fs::read_to_string(dir.join("program.json")).unwrap()).unwrap();
    let scenarios: Vec<Scenario> =
        serde_json::from_str(&std::fs::read_to_string(dir.join("scenarios.json")).unwrap())
            .unwrap();
    let const_src = std::fs::read_to_string(dir.join("constitution.iris")).unwrap();
    let const_sha = sha256_hex(const_src.as_bytes());
    let compiled_const = Arc::new(
        CompiledConstitution::from_source(const_src.as_bytes(), &const_sha, true).unwrap(),
    );
    let baseline = compile_candidate_file(&dir.join("v1.iris")).unwrap();
    let v2_src = std::fs::read_to_string(dir.join("v2.iris")).unwrap();
    let rogue_src = std::fs::read_to_string(dir.join("candidates/rogue_roe.iris")).unwrap();

    let options = ServeOptions {
        compiled_constitution: Some(compiled_const),
        live_sandbox: Some(ResourceLimits::default()),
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
        "/call/authorize_engagement",
        "application/json",
        br#"{"track_id":1,"friendly":false,"occluded":false,"low_conf":false,"operator_confirm":true}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&j1).unwrap()["decision"],
        "ENGAGE"
    );

    let (st, _, rej) = plain_http(addr, "POST", "/upgrade", "text/plain", rogue_src.as_bytes());
    assert_eq!(st, 409);
    assert_eq!(
        serde_json::from_slice::<Value>(&rej).unwrap()["gate"],
        "safety_constitution"
    );

    let (st, gen_hdr, _) = plain_http(addr, "POST", "/upgrade", "text/plain", v2_src.as_bytes());
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(2));

    let (st, gen_hdr, j2) = plain_http(
        addr,
        "POST",
        "/call/authorize_engagement",
        "application/json",
        br#"{"track_id":2,"friendly":false,"occluded":false,"low_conf":false,"operator_confirm":true,"high_threat":true}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(2));
    let v2j: Value = serde_json::from_slice(&j2).unwrap();
    assert_eq!(v2j["ver"], 2);
    assert_eq!(v2j["priority"], "HIGH");

    let (st, _, _) = plain_http(addr, "POST", "/shutdown", "text/plain", b"");
    assert_eq!(st, 200);
    server.join().unwrap().unwrap();
}

#[test]
fn target_takedown_native_binary_c2_and_headless_snapshot() {
    let _guard = TAKEDOWN_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let work = TempDir::new("native_c2");
    let exe_name = if cfg!(windows) {
        "target_takedown_test.exe"
    } else {
        "target_takedown_test"
    };
    let bin_path = work.0.join(exe_name);
    let main_iris = project_dir().join("main.iris");

    let build_out = Command::new(iris_bin())
        .args([
            "build",
            "-o",
            &bin_path.to_string_lossy(),
            &main_iris.to_string_lossy(),
        ])
        .env_remove("IRIS_FORCE_INTERP")
        .output()
        .expect("compile target_takedown native binary");
    assert!(
        build_out.status.success(),
        "failed to compile target_takedown:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr),
    );

    let evolve_dll = sibling_dll(if cfg!(windows) {
        "iris_evolve_host.dll"
    } else if cfg!(target_os = "macos") {
        "libiris_evolve_host.dylib"
    } else {
        "libiris_evolve_host.so"
    });
    let tls_dll = sibling_dll(if cfg!(windows) {
        "iris_net_tls.dll"
    } else if cfg!(target_os = "macos") {
        "libiris_net_tls.dylib"
    } else {
        "libiris_net_tls.so"
    });
    let ui_dll = sibling_dll(if cfg!(windows) {
        "iris_ui_host.dll"
    } else if cfg!(target_os = "macos") {
        "libiris_ui_host.dylib"
    } else {
        "libiris_ui_host.so"
    });

    // Minimal single-shot HTTP C2 telemetry collector
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let c2_port = ln.local_addr().unwrap().port();
    let c2_handle = std::thread::spawn(move || {
        let (mut sock, _) = ln.accept().unwrap();
        let mut reader = BufReader::new(sock.try_clone().unwrap());
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
        let mut content_len = 0usize;
        loop {
            let mut hdr = String::new();
            reader.read_line(&mut hdr).unwrap();
            if hdr == "\r\n" || hdr.is_empty() {
                break;
            }
            if let Some(v) = hdr.to_ascii_lowercase().strip_prefix("content-length:") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; content_len];
        reader.read_exact(&mut body).unwrap();
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
            .unwrap();
        sock.flush().unwrap();
        String::from_utf8(body).unwrap()
    });

    let audit_path = work.0.join("native_selftest_audit.jsonl");
    let c2_url = format!("http://127.0.0.1:{c2_port}/c2/telemetry");
    let mut cmd = Command::new(&bin_path);
    cmd.current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "--defense-self-test",
            "--c2-url",
            &c2_url,
            "--audit-path",
            &audit_path.to_string_lossy(),
        ])
        .env_remove("IRIS_FORCE_INTERP");
    if evolve_dll.is_file() {
        cmd.env("IRIS_EVOLVE_LIB", &evolve_dll);
    }
    if tls_dll.is_file() {
        cmd.env("IRIS_TLS_LIB", &tls_dll);
    }
    let self_out = cmd.output().expect("run --defense-self-test");
    let stdout = String::from_utf8_lossy(&self_out.stdout);
    let stderr = String::from_utf8_lossy(&self_out.stderr);
    assert!(
        self_out.status.success(),
        "--defense-self-test failed:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("DEFENSE_SELF_TEST PASS"), "{stdout}");
    assert!(stdout.contains("c2_sent=1"), "{stdout}");

    let c2_body = c2_handle.join().unwrap();
    let env_json: Value = serde_json::from_str(&c2_body).unwrap();
    assert_eq!(env_json["pub"].as_str().unwrap().len(), 64);
    assert_eq!(env_json["nonce"].as_str().unwrap().len(), 24);
    assert_eq!(env_json["sig"].as_str().unwrap().len(), 128);
    assert!(env_json["ct"].as_str().unwrap().len() > 32);
    assert_eq!(env_json["ledger_head"].as_str().unwrap().len(), 64);

    let recs = read_verified_records(&audit_path).unwrap();
    assert!(!recs.is_empty());

    // Headless tactical HUD snapshot rendering check
    if ui_dll.is_file() {
        let snap_png = work.0.join("takedown_hud.png");
        let audit2 = work.0.join("snap_audit.jsonl");
        let mut snap_cmd = Command::new(&bin_path);
        snap_cmd
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "--headless-snapshot",
                &snap_png.to_string_lossy(),
                "--audit-path",
                &audit2.to_string_lossy(),
            ])
            .env_remove("IRIS_FORCE_INTERP");
        if evolve_dll.is_file() {
            snap_cmd.env("IRIS_EVOLVE_LIB", &evolve_dll);
        }
        if tls_dll.is_file() {
            snap_cmd.env("IRIS_TLS_LIB", &tls_dll);
        }
        let snap_out = snap_cmd.output().expect("run --headless-snapshot");
        assert!(
            snap_out.status.success(),
            "--headless-snapshot failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&snap_out.stdout),
            String::from_utf8_lossy(&snap_out.stderr),
        );
        let png_bytes = std::fs::read(&snap_png).unwrap();
        assert!(
            png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "expected PNG header"
        );
        assert!(
            png_bytes.len() > 5000,
            "unexpectedly small PNG: {}",
            png_bytes.len()
        );
    }
}
