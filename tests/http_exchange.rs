//! HTTP over real sockets, on both backends: what `std.http` makes of the
//! responses servers send, and `std.http_server` of the requests clients send.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn iris(source: &str, name: &str, interp: bool, port: u16) -> Command {
    let file = std::env::temp_dir().join(format!(
        "iris_http_{name}_{interp}_{}.iris",
        std::process::id()
    ));
    std::fs::write(&file, source).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_iris"));
    command
        .args(["--emit", "eval"])
        .arg(&file)
        .env("IRIS_HTTP_PORT", port.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if interp {
        command.env("IRIS_FORCE_INTERP", "1");
    } else {
        command.env_remove("IRIS_FORCE_INTERP");
        command.env("IRIS_LEAK_CHECK", "1");
    }
    command
}

/// Reads a request: its head and as much body as it announces.
fn read_request(stream: &mut TcpStream) -> String {
    let mut msg = Vec::new();
    let mut byte = [0u8];
    while !msg.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            break;
        }
        msg.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&msg).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).unwrap();
    msg.extend(body);
    String::from_utf8(msg).unwrap()
}

/// Answers one connection in the way its path names.
fn answer(mut stream: TcpStream) {
    let request = read_request(&mut stream);
    let path = request.split(' ').nth(1).unwrap_or("").to_string();
    let send = |stream: &mut TcpStream, parts: &[&[u8]]| {
        for part in parts {
            let _ = stream.write_all(part);
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(15));
        }
    };
    let chunked = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".as_slice();
    match path.split('?').next().unwrap() {
        // A character and a chunk size come in two parts.
        "/chunked" => send(
            &mut stream,
            &[
                chunked,
                b"4\r\ncaf\xc3\r\n",
                b"1\r\n\xa9\r\n1",
                b"0;x=1\r\n, sixteen bytes.\r\n0\r\nTrailer: t\r\n\r\n",
            ],
        ),
        "/cut-chunks" => send(&mut stream, &[chunked, b"a\r\nonly"]),
        "/cut-body" => send(
            &mut stream,
            &[b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\npart of it"],
        ),
        "/to-the-end" => send(&mut stream, &[b"HTTP/1.0 200 OK\r\n\r\nto ", b"the end"]),
        // The connection stays open after the response: its length ends it.
        "/kept-open" => {
            send(
                &mut stream,
                &[b"HTTP/1.1 201 Created\r\nContent-LENGTH:2\r\n\r\nok"],
            );
            std::thread::sleep(Duration::from_millis(2500));
        }
        "/early" => send(
            &mut stream,
            &[b"HTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n"],
        ),
        "/head" => send(
            &mut stream,
            &[b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n"],
        ),
        "/silent" => std::thread::sleep(Duration::from_millis(2500)),
        "/huge-chunk" => send(&mut stream, &[chunked, b"ffffffffffffffffffff\r\nx\r\n"]),
        // What arrived, in one line.
        _ => {
            let seen = request.replace("\r\n", "|");
            let seen = format!("{} {}", seen.len(), &seen[..seen.len().min(300)]);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", seen.len());
            send(&mut stream, &[head.as_bytes(), seen.as_bytes()]);
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn odd_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    port
}

const CLIENT: &str = r#"
bring std.http
bring std.os

def show(what: &str, r: &result<HttpResponse, str>) {
    when r {
        ok(reply) => println(f"{what}: {reply.status} [{reply.body}]"),
        err(why) => println(f"{what}: {why}"),
    }
}

def request(method: &str, url: &str, headers: &str, body: &str) -> HttpRequest {
    HttpRequest { method: method.clone(), url: url.clone(), headers: headers.clone(), body: body.clone(), timeout_ms: 1200 }
}

async def both(base: str, method: str, path: str, headers: str, body: str) -> i64 {
    val r = request(method, base + path, headers, body)
    show("sync  " + path, http_send(r))
    val later = await http_send_async(r)
    show("async " + path, later)
    0
}

async def all(base: str) -> i64 {
    for path in ["/chunked", "/cut-chunks", "/cut-body", "/to-the-end", "/kept-open", "/early", "/silent", "/huge-chunk"] {
        await both(base, "GET", path, "", "");
    }
    await both(base, "HEAD", "/head", "", "");
    await both(base, "GET", "?q=1#part", "", "");
    await both(base, "POST", "/a b", "content-type: text/plain\r\n", "é");
    await both(base, "DELETE", "/d", "X-One: 1\r\n", "");
    await both(base, "GET X", "/bad", "", "");
    await both(base, "GET", "/line\r\nX-Added: 1", "", "");
    val long = repeat("abcdefghij", 700)
    val far = unwrap(http_send(request("GET", base + "/" + long, "", "")))
    println(slice(far.body, 0, 20))
    0
}

def main() -> i64 {
    val port = getenv("IRIS_HTTP_PORT")
    val base = "http://127.0.0.1:" + port
    await all(base.clone());
    println(http_get(base + "/chunked"))
    println("[" + http_get(base + "/cut-body") + "]")
    println(slice(http_get("http://user:secret@127.0.0.1:" + port + "/café"), 0, 20))
    show("host", http_send(request("GET", "http://" + repeat("h", 3000) + "/", "", "")))
    show("port", http_send(request("GET", "http://127.0.0.1:99999/", "", "")))
    println(http_header("HTTP/1.1 200 OK\r\nX-Kind:  a: b \r\n\r\nx-kind: body", "x-KIND"))
    0
}
"#;

const CLIENT_SAYS: &str = r#"sync  /chunked: 200 [café, sixteen bytes.]
async /chunked: 200 [café, sixteen bytes.]
sync  /cut-chunks: the connection ended before the whole HTTP response arrived
async /cut-chunks: the connection ended before the whole HTTP response arrived
sync  /cut-body: the connection ended before the whole HTTP response arrived
async /cut-body: the connection ended before the whole HTTP response arrived
sync  /to-the-end: 200 [to the end]
async /to-the-end: 200 [to the end]
sync  /kept-open: 201 [ok]
async /kept-open: 201 [ok]
sync  /early: 204 []
async /early: 204 []
sync  /silent: HTTP transport failed before a response status was received
async /silent: HTTP transport failed before a response status was received
sync  /huge-chunk: the connection ended before the whole HTTP response arrived
async /huge-chunk: the connection ended before the whole HTTP response arrived
sync  /head: 200 []
async /head: 200 []
sync  ?q=1#part: 200 [60 GET /?q=1 HTTP/1.1|Host: 127.0.0.1:PORT|Connection: close||]
async ?q=1#part: 200 [60 GET /?q=1 HTTP/1.1|Host: 127.0.0.1:PORT|Connection: close||]
sync  /a b: 200 [107 POST /a%20b HTTP/1.1|Host: 127.0.0.1:PORT|Content-Length: 2|content-type: text/plain|Connection: close||é]
async /a b: 200 [107 POST /a%20b HTTP/1.1|Host: 127.0.0.1:PORT|Content-Length: 2|content-type: text/plain|Connection: close||é]
sync  /d: 200 [118 DELETE /d HTTP/1.1|Host: 127.0.0.1:PORT|Content-Type: application/json|Content-Length: 0|X-One: 1|Connection: close||]
async /d: 200 [118 DELETE /d HTTP/1.1|Host: 127.0.0.1:PORT|Content-Type: application/json|Content-Length: 0|X-One: 1|Connection: close||]
sync  /bad: not an HTTP method and URL: GET X http://127.0.0.1:PORT/bad
async /bad: not an HTTP method and URL: GET X http://127.0.0.1:PORT/bad
sync  /line: not an HTTP method and URL: GET http://127.0.0.1:PORT/line
async /line: not an HTTP method and URL: GET http://127.0.0.1:PORT/line
7056 GET /abcdefghij
café, sixteen bytes.
[]
65 GET /caf%C3%A9 HT
host: HTTP transport failed before a response status was received
port: not an HTTP method and URL: GET http://127.0.0.1:99999/
a: b
0
"#;

#[test]
fn clients_read_every_kind_of_response() {
    let port = odd_server();
    for interp in [false, true] {
        let run = iris(CLIENT, "client", interp, port).output().unwrap();
        let errors = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "interpreter: {interp}\n{errors}");
        let said = String::from_utf8(run.stdout)
            .unwrap()
            .replace(&port.to_string(), "PORT")
            .replace('\r', "")
            .replace("\nX-Added: 1", "");
        // The length in the echo counts the digits of the port.
        assert_eq!(said, CLIENT_SAYS, "interpreter: {interp}");
    }
}

const SERVER: &str = r#"
bring std.http
bring std.http_server
bring std.os

def main() -> i64 {
    val port = unwrap(parse_i64(getenv("IRIS_HTTP_PORT")))
    val reply = |request: str| {
        val body = http_body(request)
        val said = f"{http_request_method(request)} {http_request_path(request)} {len(body)} {slice(body, 0, min(len(body), 12))}"
        http_response(200, "OK", said)
    }
    if getenv("IRIS_HTTP_KEEP") == "1" { http_serve_keepalive(port, 100, reply) } else { http_serve_mt(port, reply) }
}
"#;

struct Server(Child, u16);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Server {
    /// Starts the program itself: a killed `iris` would leave it running.
    fn start(interp: bool, keep: bool) -> Server {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let name = if keep { "keep" } else { "server" };
        let mut command = iris(SERVER, name, interp, port);
        if !interp {
            let exe =
                std::env::temp_dir().join(format!("iris_http_{name}_{}.exe", std::process::id()));
            let built = Command::new(env!("CARGO_BIN_EXE_iris"))
                .args(["--emit", "binary", "-o"])
                .arg(&exe)
                .arg(command.get_args().last().unwrap())
                .output()
                .unwrap();
            assert!(
                built.status.success(),
                "{}",
                String::from_utf8_lossy(&built.stderr)
            );
            command = Command::new(exe);
            command.env("IRIS_HTTP_PORT", port.to_string());
        }
        command.env("IRIS_HTTP_KEEP", if keep { "1" } else { "0" });
        let server = Server(command.spawn().unwrap(), port);
        for _ in 0..300 {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return server;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the server did not start");
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(("127.0.0.1", self.1)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream
    }

    /// Sends the parts one after the other and gives all that comes back.
    fn talk(&self, parts: &[&[u8]]) -> String {
        let mut stream = self.connect();
        for part in parts {
            let _ = stream.write_all(part);
            std::thread::sleep(Duration::from_millis(30));
        }
        let mut said = Vec::new();
        let _ = stream.read_to_end(&mut said);
        String::from_utf8_lossy(&said).into_owned()
    }
}

#[test]
fn servers_read_whole_requests() {
    let big = "x".repeat(3_000_000);
    let big_head = format!("PUT /big HTTP/1.1\r\nContent-Length: {}\r\n\r\n", big.len());
    for interp in [false, true] {
        let server = Server::start(interp, false);
        // A client that says nothing must not keep the others waiting.
        let quiet = server.connect();
        for (parts, answer) in [
            // The head in two parts, the body in two more, the way many
            // clients send them.
            (
                &[
                    b"POST /a HTTP/1.1\r\nHost: h\r\ncontent-le".as_slice(),
                    b"ngth: 11\r\n\r\n",
                    b"hello ",
                    b"world",
                ][..],
                "\r\n\r\nPOST /a 11 hello world",
            ),
            (
                &[big_head.as_bytes(), big.as_bytes()],
                "\r\n\r\nPUT /big 3000000 xxxxxxxxxxxx",
            ),
            (
                &[
                    b"POST /e HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n",
                    b"ok",
                ],
                "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\nPOST /e 2 ok",
            ),
            (
                &[b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"],
                "HTTP/1.1 411 Length Required\r\n",
            ),
            (
                &[b"POST / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n"],
                "HTTP/1.1 413 Content Too Large\r\n",
            ),
            (
                &[b"POST / HTTP/1.1\r\nContent-Length: x\r\n\r\n"],
                "HTTP/1.1 400 Bad Request\r\n",
            ),
        ] {
            let said = server.talk(parts);
            assert!(said.contains(answer), "interpreter: {interp}\n{said}");
        }
        drop(quiet);
    }
}

#[test]
fn kept_connections_answer_each_request_once() {
    for interp in [false, true] {
        let server = Server::start(interp, true);
        // Two requests in one piece, then a last one.
        let said = server.talk(&[
            b"GET /1 HTTP/1.1\r\n\r\nPOST /2 HTTP/1.1\r\nContent-Length: 3\r\n\r\ntwo",
            b"GET /3 HTTP/1.1\r\nCONNECTION: Close\r\n\r\nGET /4 HTTP/1.1\r\n\r\n",
        ]);
        let answers: Vec<&str> = said
            .split("HTTP/1.1 200 OK\r\n")
            .skip(1)
            .map(|a| a.split("\r\n\r\n").nth(1).unwrap())
            .collect();
        assert_eq!(
            answers,
            ["GET /1 0 ", "POST /2 3 two", "GET /3 0 "],
            "interpreter: {interp}"
        );
        let said = server.talk(&[b"GET /old HTTP/1.0\r\n\r\n"]);
        assert!(said.ends_with("GET /old 0 "), "{said}");
    }
}
