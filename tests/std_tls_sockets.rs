//! Phase 3.2: Native `std.net` TLS/mTLS & `std.http_server` Keep-Alive/TLS verification
//! on BOTH native compiled binaries (loading `iris_net_tls.dll`/`.so`/`.dylib`)
//! AND `IRIS_FORCE_INTERP=1` interpreter mode.

use std::path::{Path, PathBuf};
use std::process::Command;

use iris::evolution::sha256_hex;
use rcgen::{BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa};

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
            "iris_std_tls_{name}_{}_{nanos}",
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

fn generate_pki() -> (String, String, String, String, String, String) {
    let mut ca_params = CertificateParams::new(vec!["iris-std-ca".to_owned()]);
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = Certificate::from_params(ca_params).unwrap();

    let mut srv_params =
        CertificateParams::new(vec!["127.0.0.1".to_owned(), "localhost".to_owned()]);
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let srv = Certificate::from_params(srv_params).unwrap();

    let mut cli_params = CertificateParams::new(vec!["edge-client".to_owned()]);
    cli_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let cli = Certificate::from_params(cli_params).unwrap();
    let cli_pem = cli.serialize_pem_with_signer(&ca).unwrap();
    let cli_der = {
        use rustls::pki_types::pem::PemObject;
        rustls::pki_types::CertificateDer::pem_slice_iter(cli_pem.as_bytes())
            .next()
            .unwrap()
            .unwrap()
    };

    (
        ca.serialize_pem().unwrap(),
        srv.serialize_pem_with_signer(&ca).unwrap(),
        srv.serialize_private_key_pem(),
        cli_pem,
        cli.serialize_private_key_pem(),
        sha256_hex(cli_der.as_ref()),
    )
}

fn escape_iris_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

#[test]
fn native_and_interp_mtls_sockets_and_peer_fingerprint() {
    let dir = TestDir::new("mtls");
    let (ca_pem, srv_pem, srv_key, cli_pem, cli_key, expected_cli_fp) = generate_pki();

    let iris_src = format!(
        r#"bring std.net

def main() -> i64 effect net, thread, alloc, throw {{
    val ca = "{ca}";
    val srv_cert = "{sc}";
    val srv_key = "{sk}";
    val cli_cert = "{cc}";
    val cli_key = "{ck}";
    val expected_fp = "{fp}";

    val ln = unwrap(tls_listen("127.0.0.1", 0, srv_cert, srv_key, ca));
    val port = tls_listener_port(ln);
    assert(port > 0);
    val done: chan<i64> = channel();

    spawn {{
        val conn = unwrap(tls_accept(ln));
        val fp = tls_peer_cert_sha256(conn);
        assert(fp == expected_fp);
        val req = unwrap(tls_read(conn, 4096));
        assert(req == "PING_EDGE");
        val _ = unwrap(tls_write(conn, "PONG_MTLS_OK"));
        val _ = tls_close_stream(conn);

        val bad_srv = tls_accept(ln);
        assert(is_err(bad_srv));
        val _ = tls_close_listener(ln);
        send(done, 1);
        0
    }};

    val cli = unwrap(tls_connect("127.0.0.1", port, ca, cli_cert, cli_key));
    val _ = unwrap(tls_write(cli, "PING_EDGE"));
    val resp = unwrap(tls_read(cli, 4096));
    assert(resp == "PONG_MTLS_OK");
    val _ = tls_close_stream(cli);

    // Wrong client cert chain omitted against mTLS listener must fail closed
    val bad = tls_connect("127.0.0.1", port, ca, "", "");
    if is_ok(bad) {{
        val bad_conn = unwrap(bad);
        val r = tls_read(bad_conn, 64);
        assert(is_err(r) || unwrap(r) == "");
        val _ = tls_close_stream(bad_conn)
    }};

    val _ = recv(done);
    0
}}
"#,
        ca = escape_iris_str(&ca_pem),
        sc = escape_iris_str(&srv_pem),
        sk = escape_iris_str(&srv_key),
        cc = escape_iris_str(&cli_pem),
        ck = escape_iris_str(&cli_key),
        fp = escape_iris_str(&expected_cli_fp),
    );

    let src_path = dir.0.join("mtls_test.iris");
    std::fs::write(&src_path, iris_src).unwrap();

    // 1. Interpreter mode (`IRIS_FORCE_INTERP=1`)
    let interp_out = Command::new(iris_bin())
        .arg(&src_path)
        .args(["--emit", "eval"])
        .env("IRIS_FORCE_INTERP", "1")
        .output()
        .expect("run interp mtls test");
    assert!(
        interp_out.status.success(),
        "interpreter mTLS failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&interp_out.stdout),
        String::from_utf8_lossy(&interp_out.stderr)
    );

    // 2. Native compiled binary loading `iris_net_tls.dll` lazily
    let exe_ext = if cfg!(windows) { ".exe" } else { "" };
    let exe_path = dir.0.join(format!("mtls_native{exe_ext}"));
    let build_out = Command::new(iris_bin())
        .args([
            "build",
            &src_path.to_string_lossy(),
            "-o",
            &exe_path.to_string_lossy(),
        ])
        .output()
        .expect("build native mtls binary");
    assert!(
        build_out.status.success(),
        "build native mTLS binary failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );

    let target_tls_lib = Path::new(iris_bin()).with_file_name(if cfg!(windows) {
        "iris_net_tls.dll"
    } else if cfg!(target_os = "macos") {
        "libiris_net_tls.dylib"
    } else {
        "libiris_net_tls.so"
    });
    assert!(
        target_tls_lib.exists(),
        "missing built iris_net_tls library at {}",
        target_tls_lib.display()
    );

    let native_out = Command::new(&exe_path)
        .env("IRIS_TLS_LIB", &target_tls_lib)
        .output()
        .expect("run native mtls binary");
    assert!(
        native_out.status.success(),
        "native mTLS failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&native_out.stdout),
        String::from_utf8_lossy(&native_out.stderr)
    );
}
