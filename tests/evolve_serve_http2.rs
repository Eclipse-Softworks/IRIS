//! Phase A: Native RFC 9113 HTTP/2 + HPACK tests for `iris evolve-serve`
//! over both mTLS ALPN `"h2"` and cleartext `h2c` prior knowledge.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::Value;

use iris::codegen::llvm_orc::is_orc_jit_available;
use iris::evolution::audit::EvolutionAuditLog;
use iris::evolution::http2::{encode_literal_header, encode_str, write_frame, H2_PREFACE};
use iris::evolution::manifest::ProgramManifest;
use iris::evolution::program::Scenario;
use iris::evolution::serve::{serve, ServeConfig, ServeOptions};
use iris::evolution::tls::{crypto_provider, ensure_crypto_provider, TlsServerConfig};
use iris::evolution::{compile_candidate_file, TrustedConstitution};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("iris_h2_{name}_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn generate_pki() -> (String, String, String, String, String) {
    let mut ca_params = CertificateParams::new(vec!["iris-h2-ca".to_owned()]);
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = Certificate::from_params(ca_params).unwrap();

    let mut srv_params =
        CertificateParams::new(vec!["127.0.0.1".to_owned(), "localhost".to_owned()]);
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let srv = Certificate::from_params(srv_params).unwrap();

    let mut cli_params = CertificateParams::new(vec!["h2-client".to_owned()]);
    cli_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let cli = Certificate::from_params(cli_params).unwrap();

    (
        ca.serialize_pem().unwrap(),
        srv.serialize_pem_with_signer(&ca).unwrap(),
        srv.serialize_private_key_pem(),
        cli.serialize_pem_with_signer(&ca).unwrap(),
        cli.serialize_private_key_pem(),
    )
}

fn encode_h2_request(method: &str, path: &str, content_type: &str, has_body: bool) -> Vec<u8> {
    let mut out = Vec::new();
    match method {
        "GET" => out.push(0x80 | 2),
        "POST" => out.push(0x80 | 3),
        other => encode_literal_header(&mut out, ":method", other, true),
    }
    out.push(4); // literal :path
    encode_str(&mut out, path.as_bytes(), true);
    out.push(0x80 | 7); // :scheme https
    if has_body {
        encode_literal_header(&mut out, "content-type", content_type, false);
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
}

impl<S: Read + Write> H2TestClient<S> {
    fn handshake(mut stream: S) -> Self {
        stream.write_all(H2_PREFACE).unwrap();
        write_frame(&mut stream, 0x4, 0, 0, &[]).unwrap();
        stream.flush().unwrap();
        Self { stream }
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

    fn send_request(&mut self, sid: u32, method: &str, path: &str, ct: &str, body: &[u8]) {
        let hpack = encode_h2_request(method, path, ct, !body.is_empty());
        if body.is_empty() {
            write_frame(&mut self.stream, 0x1, 0x4 | 0x1, sid, &hpack).unwrap();
        } else {
            write_frame(&mut self.stream, 0x1, 0x4, sid, &hpack).unwrap();
            write_frame(&mut self.stream, 0x0, 0x1, sid, body).unwrap();
        }
        self.stream.flush().unwrap();
    }

    fn ping(&mut self, opaque: [u8; 8]) {
        write_frame(&mut self.stream, 0x6, 0, 0, &opaque).unwrap();
        self.stream.flush().unwrap();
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

#[test]
fn evolve_serve_supports_native_http2_mtls_alpn_and_h2c_multiplexed_streams() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; HTTP/2 evolve-serve test skipped");
        return;
    }

    let proj = Path::new(env!("CARGO_MANIFEST_DIR")).join("projects/self_upgrading_service");
    let dir = TempDir::new("evolve");
    let (ca_pem, srv_pem, srv_key, cli_pem, cli_key) = generate_pki();
    std::fs::write(dir.0.join("ca.pem"), &ca_pem).unwrap();
    std::fs::write(dir.0.join("srv.pem"), &srv_pem).unwrap();
    std::fs::write(dir.0.join("srv.key"), &srv_key).unwrap();

    let manifest: ProgramManifest =
        serde_json::from_str(&std::fs::read_to_string(proj.join("program.json")).unwrap()).unwrap();
    let scenarios: Vec<Scenario> =
        serde_json::from_str(&std::fs::read_to_string(proj.join("scenarios.json")).unwrap())
            .unwrap();
    let const_bytes = std::fs::read(proj.join("constitution.txt")).unwrap();
    let baseline = compile_candidate_file(&proj.join("v1.iris")).unwrap();
    let v2 = std::fs::read(proj.join("v2.iris")).unwrap();

    // 1. mTLS + ALPN "h2" server
    let admin_port_file = dir.0.join("admin.port");
    let cfg = ServeConfig {
        manifest: manifest.clone(),
        baseline,
        scenarios: scenarios.clone(),
        constitution: TrustedConstitution::pinned(const_bytes.clone()),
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
                cert_pem: dir.0.join("srv.pem"),
                key_pem: dir.0.join("srv.key"),
                client_ca_pem: Some(dir.0.join("ca.pem")),
                require_client_cert: true,
            }),
            ..Default::default()
        },
    };
    let audit = EvolutionAuditLog::open(dir.0.join("audit.jsonl")).unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let server =
        std::thread::spawn(move || serve(cfg, audit, move |a| ready_tx.send(a).unwrap(), |_| {}));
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

    ensure_crypto_provider();
    use rustls::pki_types::pem::PemObject;
    let mut roots = RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(ca_pem.as_bytes()).map(|r| r.unwrap()) {
        roots.add(c).unwrap();
    }
    let cli_certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(cli_pem.as_bytes())
            .map(|r| r.unwrap())
            .collect();
    let cli_key = PrivateKeyDer::from_pem_slice(cli_key.as_bytes()).unwrap();
    let mut client_cfg = ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(cli_certs, cli_key)
        .unwrap();
    client_cfg.alpn_protocols = vec![b"h2".to_vec()];
    let client_cfg = Arc::new(client_cfg);

    let data_tcp = TcpStream::connect(data_addr).unwrap();
    let data_conn = ClientConnection::new(
        Arc::clone(&client_cfg),
        ServerName::try_from("localhost").unwrap().to_owned(),
    )
    .unwrap();
    let mut data_tls = StreamOwned::new(data_conn, data_tcp);
    while data_tls.conn.is_handshaking() {
        data_tls.conn.complete_io(&mut data_tls.sock).unwrap();
    }
    assert_eq!(data_tls.conn.alpn_protocol(), Some(b"h2".as_slice()));
    let mut h2_data = H2TestClient::handshake(data_tls);

    // Multiplexed HTTP/2 requests on generation 1 + PING keepalive
    let opaque = *b"IRISH201";
    h2_data.ping(opaque);
    h2_data.send_request(
        1,
        "POST",
        "/call/restock",
        "application/json",
        br#"{"sku":"sensor","qty":10}"#,
    );
    h2_data.send_request(
        3,
        "POST",
        "/call/reserve",
        "application/json",
        br#"{"sku":"sensor","qty":4}"#,
    );
    let (res1, ping_ack) = h2_data.collect_streams(&[1, 3]);
    assert_eq!(ping_ack, Some(opaque));
    assert_eq!(res1[&1].0, 200);
    assert_eq!(res1[&1].1, Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&res1[&1].2).unwrap()["stock"],
        10
    );
    assert_eq!(res1[&3].0, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&res1[&3].2).unwrap()["stock"],
        6
    );

    // Upgrade via HTTP/2 on admin listener
    let adm_tcp = TcpStream::connect(admin_addr).unwrap();
    let adm_conn = ClientConnection::new(
        Arc::clone(&client_cfg),
        ServerName::try_from("localhost").unwrap().to_owned(),
    )
    .unwrap();
    let mut h2_adm = H2TestClient::handshake(StreamOwned::new(adm_conn, adm_tcp));
    h2_adm.send_request(1, "POST", "/upgrade", "text/plain", &v2);
    let (up, _) = h2_adm.collect_streams(&[1]);
    assert_eq!(up[&1].0, 200, "{}", String::from_utf8_lossy(&up[&1].2));
    assert_eq!(up[&1].1, Some(2));

    // Reuse the EXACT same open mTLS HTTP/2 socket -> generation 2 with preserved state!
    h2_data.send_request(5, "GET", "/health", "text/plain", &[]);
    h2_data.send_request(
        7,
        "POST",
        "/call/reserve",
        "application/json",
        br#"{"sku":"sensor","qty":2}"#,
    );
    let (res2, _) = h2_data.collect_streams(&[5, 7]);
    assert_eq!(res2[&5].0, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&res2[&5].2).unwrap()["generation"],
        2
    );
    assert_eq!(res2[&7].0, 200);
    assert_eq!(res2[&7].1, Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&res2[&7].2).unwrap()["stock"],
        4
    );

    // Verify Prometheus metric `iris_evolve_h2_streams_total` >= 5
    h2_adm.send_request(3, "GET", "/metrics", "text/plain", &[]);
    let (met, _) = h2_adm.collect_streams(&[3]);
    let met_txt = String::from_utf8_lossy(&met[&3].2);
    let h2_cnt: u64 = met_txt
        .lines()
        .find_map(|l| l.strip_prefix("iris_evolve_h2_streams_total "))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(h2_cnt >= 5, "{met_txt}");

    h2_adm.send_request(5, "POST", "/shutdown", "text/plain", &[]);
    let (sd, _) = h2_adm.collect_streams(&[5]);
    assert_eq!(sd[&5].0, 200);
    drop(h2_data);
    drop(h2_adm);
    server.join().unwrap().unwrap();

    // 2. Cleartext h2c prior knowledge check
    let baseline2 = compile_candidate_file(&proj.join("v1.iris")).unwrap();
    let cfg_h2c = ServeConfig {
        manifest,
        baseline: baseline2,
        scenarios,
        constitution: TrustedConstitution::pinned(const_bytes),
        min_output: 0.0,
        max_output: 1_000_000.0,
        tests: Vec::new(),
        port: 0,
        max_body_bytes: 1 << 20,
        options: ServeOptions::default(),
    };
    let audit2 = EvolutionAuditLog::open(dir.0.join("audit2.jsonl")).unwrap();
    let (rtx, rrx) = std::sync::mpsc::channel();
    let srv2 =
        std::thread::spawn(move || serve(cfg_h2c, audit2, move |a| rtx.send(a).unwrap(), |_| {}));
    let addr2 = rrx.recv().unwrap();

    let mut h2c = H2TestClient::handshake(TcpStream::connect(addr2).unwrap());
    h2c.send_request(
        1,
        "POST",
        "/call/restock",
        "application/json",
        br#"{"sku":"bolt","qty":5}"#,
    );
    h2c.send_request(3, "GET", "/health", "text/plain", &[]);
    let (r_h2c, _) = h2c.collect_streams(&[1, 3]);
    assert_eq!(r_h2c[&1].0, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&r_h2c[&1].2).unwrap()["stock"],
        5
    );
    assert_eq!(r_h2c[&3].0, 200);
    h2c.send_request(5, "POST", "/shutdown", "text/plain", &[]);
    let _ = h2c.collect_streams(&[5]);
    drop(h2c);
    srv2.join().unwrap().unwrap();
}
