//! HTTP/1.1 for the interpreter: the requests of the `http_*` builtins and
//! the requests a server reads. The native runtime has the same rules
//! (`http_exchange` and `iris_http_read_request`).

use super::https;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// The largest response kept.
const MAX_RESPONSE: usize = 64 * 1024 * 1024;
/// The longest head (first line and headers) of a response.
const MAX_HEAD: usize = 1 << 20;
/// The longest head of a request that a server reads.
const MAX_REQUEST_HEAD: usize = 64 * 1024;

/// An `http://` or `https://` URL (no scheme means http), without the
/// credentials and the fragment it may have: neither is sent.
pub(super) struct Url {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Url {
    /// `None` for a URL without a host, with a port that is none, or with a
    /// control character: a line end in it would add lines to the request.
    pub fn parse(url: &str) -> Option<Url> {
        if url.bytes().any(|c| c < 0x20 || c == 0x7f) {
            return None;
        }
        let (tls, rest) = match url.strip_prefix("https://") {
            Some(rest) => (true, rest),
            None => (false, url.strip_prefix("http://").unwrap_or(url)),
        };
        let rest = rest.split('#').next().unwrap_or(rest);
        let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        // A space would end the path early in the request line, which is ASCII:
        // those bytes are sent percent-encoded.
        let mut sent = String::from(if path.starts_with('/') { "" } else { "/" });
        for byte in path.bytes() {
            if byte == b' ' || byte >= 0x80 {
                sent.push_str(&format!("%{byte:02X}"));
            } else {
                sent.push(byte as char);
            }
        }
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (host, port) = v6.split_once(']')?;
            if !port.is_empty() && !port.starts_with(':') {
                return None;
            }
            (host, port.strip_prefix(':').unwrap_or(""))
        } else {
            authority.split_once(':').unwrap_or((authority, ""))
        };
        let port = match port {
            "" if tls => 443,
            "" => 80,
            digits if digits.bytes().all(|c| c.is_ascii_digit()) => {
                digits.parse().ok().filter(|port| *port != 0)?
            }
            _ => return None,
        };
        (!host.is_empty()).then(|| Url {
            tls,
            host: host.to_string(),
            port,
            path: sent,
        })
    }

    /// The `Host` header: the port only when it is not the default.
    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == if self.tls { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// A redirect's `Location`, made absolute against this `https` URL.
    pub fn resolve(&self, location: &str) -> String {
        if location.starts_with("https://") || location.starts_with("http://") {
            location.to_string()
        } else if let Some(rest) = location.strip_prefix("//") {
            format!("https://{rest}")
        } else if location.starts_with('/') {
            format!("https://{}{location}", self.authority())
        } else {
            let path = self.path.split('?').next().unwrap_or("/");
            let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
            format!("https://{}{dir}{location}", self.authority())
        }
    }

    pub fn connect(&self, timeout: Duration) -> Option<TcpStream> {
        let tcp = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .ok()?
            .find_map(|addr| TcpStream::connect_timeout(&addr, timeout).ok())?;
        tcp.set_read_timeout(Some(timeout)).ok()?;
        tcp.set_write_timeout(Some(timeout)).ok()?;
        Some(tcp)
    }
}

/// The value of the header `name` in a message's head; the case of a header's
/// name does not matter.
fn header<'a>(head: &'a [u8], name: &str) -> Option<&'a [u8]> {
    head.split(|c| *c == b'\n').find_map(|line| {
        let colon = line.iter().position(|c| *c == b':')?;
        line[..colon]
            .eq_ignore_ascii_case(name.as_bytes())
            .then(|| trimmed(&line[colon + 1..]))
    })
}

/// `text` without the spaces around it.
fn trimmed(text: &[u8]) -> &[u8] {
    let inked = |c: &u8| !c.is_ascii_whitespace();
    match (text.iter().position(inked), text.iter().rposition(inked)) {
        (Some(first), Some(last)) => &text[first..=last],
        _ => &[],
    }
}

/// `Content-Length`: `None` when it is not given, `Err` when it is no length.
fn content_length(head: &[u8]) -> Option<Result<usize, ()>> {
    let value = header(head, "content-length")?;
    let digits = !value.is_empty() && value.len() <= 15 && value.iter().all(u8::is_ascii_digit);
    let length = std::str::from_utf8(value).ok().and_then(|v| v.parse().ok());
    Some(length.filter(|_| digits).ok_or(()))
}

/// Where the head of a message ends, after its empty line.
fn head_end(msg: &[u8]) -> Option<usize> {
    msg.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4)
}

/// How a connection stands: more may come, the peer closed it, or it failed
/// (or nothing came in time).
#[derive(Clone, Copy, PartialEq)]
enum State {
    Open,
    Closed,
    Failed,
}

/// What the bytes of a response that have come so far are.
enum Progress<T> {
    More,
    /// No HTTP response, or one cut short.
    Broken,
    Whole(T),
}

pub(super) struct Response {
    /// 0 when no response came, -1 when it was cut short.
    pub status: i64,
    head: Vec<u8>,
    pub body: Vec<u8>,
}

impl Response {
    fn without_body(status: i64) -> Response {
        Response {
            status,
            head: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn header(&self, name: &str) -> Option<String> {
        header(&self.head, name).map(|v| String::from_utf8_lossy(v).into_owned())
    }

    /// The status and the body, as the builtins give them.
    pub fn into_parts(self) -> (i64, String) {
        let body = String::from_utf8(self.body)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        (self.status, body)
    }
}

/// The body that the chunks in `data` make up.
fn join_chunks(mut data: &[u8], closed: bool) -> Progress<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let digits = data.iter().take_while(|c| c.is_ascii_hexdigit()).count();
        if digits > 15 {
            return Progress::Broken;
        }
        if digits == data.len() {
            return Progress::More;
        }
        let Some(size) = std::str::from_utf8(&data[..digits])
            .ok()
            .and_then(|hex| usize::from_str_radix(hex, 16).ok())
        else {
            return Progress::Broken;
        };
        // What follows the size on its line is an extension.
        let Some(end) = data.iter().position(|c| *c == b'\n') else {
            return Progress::More;
        };
        data = &data[end + 1..];
        if size == 0 {
            // Trailer lines, then an empty one.
            while let Some(end) = data.iter().position(|c| *c == b'\n') {
                if matches!(&data[..end], b"" | b"\r") {
                    return Progress::Whole(out);
                }
                data = &data[end + 1..];
            }
            return if closed {
                Progress::Whole(out)
            } else {
                Progress::More
            };
        }
        if data.len() < size + 2 {
            return Progress::More;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        data = data.strip_prefix(b"\r").unwrap_or(data);
        let Some(rest) = data.strip_prefix(b"\n") else {
            return Progress::Broken;
        };
        data = rest;
    }
}

/// The status in the first line of a response.
fn status_line(head: &[u8]) -> Option<i64> {
    let rest = head.strip_prefix(b"HTTP/")?;
    let at = rest.iter().position(|c| *c == b' ' || *c == b'\r')?;
    let rest = &rest[at..];
    let blanks = rest.iter().take_while(|c| **c == b' ').count();
    let digits = rest.get(blanks..blanks + 3)?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits)
        .ok()?
        .parse()
        .ok()
        .filter(|s| *s != 0)
}

fn parse_response(mut msg: &[u8], is_head: bool, state: State) -> Progress<Response> {
    let more = || match state {
        State::Open => Progress::More,
        _ => Progress::Broken,
    };
    loop {
        let Some(end) = head_end(msg) else {
            return if msg.len() > MAX_HEAD {
                Progress::Broken
            } else {
                more()
            };
        };
        let (head, body) = msg.split_at(end);
        let Some(status) = status_line(head) else {
            return Progress::Broken;
        };
        if status / 100 == 1 && status != 101 {
            // The real one follows.
            msg = body;
            continue;
        }
        let whole = |body: Vec<u8>| {
            Progress::Whole(Response {
                status,
                head: head.to_vec(),
                body,
            })
        };
        if is_head || matches!(status, 101 | 204 | 304) {
            return whole(Vec::new());
        }
        let coding = header(head, "transfer-encoding").unwrap_or_default();
        if coding.to_ascii_lowercase().ends_with(b"chunked") {
            return match join_chunks(body, state != State::Open) {
                Progress::Whole(body) => whole(body),
                Progress::Broken => Progress::Broken,
                Progress::More => more(),
            };
        }
        return match content_length(head) {
            Some(Err(())) => Progress::Broken,
            Some(Ok(length)) if body.len() >= length => whole(body[..length].to_vec()),
            // Without a length the body ends with the connection.
            None if state == State::Closed => whole(body.to_vec()),
            _ => more(),
        };
    }
}

/// The first line and the headers of a request.
fn request_head(method: &str, url: &Url, body: &str, headers: &str) -> String {
    let mut own = String::new();
    // Only the methods that never have a body go without its headers. The
    // caller's own `Content-Type` goes before the default one.
    if !body.is_empty() || !matches!(method, "GET" | "HEAD") {
        if header(headers.as_bytes(), "content-type").is_none() {
            own.push_str("Content-Type: application/json\r\n");
        }
        own.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    if url.tls && header(headers.as_bytes(), "user-agent").is_none() {
        // As WinHTTP, which cannot go without one.
        own.push_str("User-Agent: IRIS/1.0\r\n");
    }
    format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\n{own}{headers}Connection: close\r\n\r\n",
        url.path,
        url.authority(),
    )
}

/// A method is one word.
fn is_method(method: &str) -> bool {
    !method.is_empty() && method.bytes().all(|c| c > 0x20 && c < 0x7f)
}

/// What to send for a request, "" for a method or URL that is none.
pub(super) fn request_text(method: &str, url: &str, body: &str, headers: &str) -> String {
    match Url::parse(url) {
        Some(url) if is_method(method) => request_head(method, &url, body, headers) + body,
        _ => String::new(),
    }
}

/// A response on its way.
#[derive(Default)]
pub(super) struct Inbox {
    msg: Vec<u8>,
}

impl Inbox {
    /// Reads once: the response when it is over.
    pub fn receive(&mut self, stream: &mut impl Read, is_head: bool) -> Option<Response> {
        let mut buf = [0u8; 16384];
        let state = match stream.read(&mut buf) {
            Ok(0) => State::Closed,
            Ok(got) => {
                self.msg.extend_from_slice(&buf[..got]);
                if self.msg.len() > MAX_RESPONSE {
                    State::Failed
                } else {
                    State::Open
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => return None,
            // Many servers close without the TLS goodbye. A length says
            // whether something is missing.
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => State::Closed,
            Err(_) => State::Failed,
        };
        self.look(is_head, state)
    }

    /// What there is when nothing more came in time.
    pub fn late(&mut self, is_head: bool) -> Option<Response> {
        self.look(is_head, State::Failed)
    }

    fn look(&mut self, is_head: bool, state: State) -> Option<Response> {
        match parse_response(&self.msg, is_head, state) {
            Progress::Whole(response) => Some(response),
            Progress::More => None,
            Progress::Broken if self.msg.starts_with(b"HTTP/") => Some(Response::without_body(-1)),
            // What a server that does not speak HTTP said.
            Progress::Broken if state == State::Closed => Some(Response {
                body: std::mem::take(&mut self.msg),
                ..Response::without_body(0)
            }),
            Progress::Broken => Some(Response::without_body(0)),
        }
    }
}

/// Sends one request over `stream` and reads its response.
pub(super) fn exchange(
    stream: &mut (impl Read + Write),
    url: &Url,
    method: &str,
    body: &str,
    headers: &str,
) -> Response {
    let head = request_head(method, url, body, headers);
    if [head.as_bytes(), body.as_bytes()]
        .iter()
        .any(|part| stream.write_all(part).is_err())
        || stream.flush().is_err()
    {
        return Response::without_body(0);
    }
    let mut inbox = Inbox::default();
    loop {
        if let Some(response) = inbox.receive(stream, method == "HEAD") {
            return response;
        }
    }
}

/// Sends a request: the response's status (0 when none came, -1 when it was
/// cut short) and its body. `headers` holds `Name: value\r\n` lines.
pub(super) fn request(
    method: &str,
    url: &str,
    body: &str,
    headers: &str,
    timeout_ms: i64,
) -> (i64, String) {
    let nothing = (0, String::new());
    let timeout = u64::try_from(timeout_ms)
        .ok()
        .filter(|ms| (1..=i32::MAX as u64).contains(ms));
    let timeout = Duration::from_millis(timeout.unwrap_or(30_000));
    let method = if method.is_empty() { "GET" } else { method };
    let target = match Url::parse(url) {
        Some(target) if is_method(method) => target,
        _ => return nothing,
    };
    if target.tls {
        return https::request(target, method, body, headers, timeout);
    }
    match target.connect(timeout) {
        Some(mut tcp) => exchange(&mut tcp, &target, method, body, headers).into_parts(),
        None => nothing,
    }
}

/// The next whole request on a connection, as `iris_http_read_request` gives
/// it: 200 and the request, or the status to answer with and "" (0: the
/// connection ended or stayed quiet). Nothing after the request is read.
pub(super) fn read_request(stream: &mut (impl Read + Write), max_body: usize) -> (i64, Vec<u8>) {
    let mut msg = Vec::new();
    let mut byte = [0u8];
    while !msg.ends_with(b"\r\n\r\n") {
        if msg.len() > MAX_REQUEST_HEAD {
            return (431, Vec::new());
        }
        match stream.read(&mut byte) {
            // Empty lines before a request do not count.
            Ok(1) if msg.is_empty() && matches!(byte[0], b'\r' | b'\n') => {}
            Ok(1) => msg.push(byte[0]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            _ => return (0, Vec::new()),
        }
    }
    if header(&msg, "transfer-encoding").is_some() {
        return (411, Vec::new());
    }
    let length = match content_length(&msg) {
        None => 0,
        Some(Err(())) => return (400, Vec::new()),
        Some(Ok(length)) if length > max_body => return (413, Vec::new()),
        Some(Ok(length)) => length,
    };
    if length > 0 && header(&msg, "expect").is_some_and(|v| v.eq_ignore_ascii_case(b"100-continue"))
    {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = stream.flush();
    }
    let head = msg.len();
    msg.resize(head + length, 0);
    match stream.read_exact(&mut msg[head..]) {
        Ok(()) => (200, msg),
        Err(_) => (400, Vec::new()),
    }
}

/// Ends a served connection before it is closed. Closing with input unread
/// resets it, and the client may lose the answer it was just sent: when its
/// request was `refused` or it sent more than was read, what still comes goes
/// by first, for at most a second and 1 MB.
pub(super) fn finish(tcp: &TcpStream, refused: bool) {
    let mut past = [0u8; 8192];
    let more = || {
        let _ = tcp.set_nonblocking(true);
        let more = matches!(tcp.peek(&mut [0u8]), Ok(got) if got > 0);
        let _ = tcp.set_nonblocking(false);
        more
    };
    if !refused && !more() {
        return;
    }
    let _ = tcp.shutdown(std::net::Shutdown::Write);
    let end = Instant::now() + Duration::from_secs(1);
    let mut left = 1usize << 20;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// What `parse_response` makes of a response whose connection has closed:
    /// its status and body, or `None`.
    fn closed(raw: &[u8]) -> Option<(i64, String)> {
        match parse_response(raw, false, State::Closed) {
            Progress::Whole(response) => Some(response.into_parts()),
            _ => None,
        }
    }

    fn body(status: i64, text: &str) -> Option<(i64, String)> {
        Some((status, text.to_string()))
    }

    #[test]
    fn parses_urls() {
        let parts = |url: &str| Url::parse(url).map(|u| (u.host.clone(), u.port, u.path));
        let is = |host: &str, port, path: &str| Some((host.to_string(), port, path.to_string()));
        assert_eq!(parts("https://example.com"), is("example.com", 443, "/"));
        assert_eq!(parts("example.com:8080/a"), is("example.com", 8080, "/a"));
        assert_eq!(
            parts("https://h.org:8443/a/b?q=1#frag"),
            is("h.org", 8443, "/a/b?q=1")
        );
        assert_eq!(parts("http://h.org?q=1"), is("h.org", 80, "/?q=1"));
        assert_eq!(parts("http://user:pw@h.org/x"), is("h.org", 80, "/x"));
        assert_eq!(
            parts("http://h.org/a b?é"),
            is("h.org", 80, "/a%20b?%C3%A9")
        );
        assert_eq!(parts("https://[::1]:9443/x"), is("::1", 9443, "/x"));
        assert_eq!(
            Url::parse("https://[::1]:9443/x").unwrap().authority(),
            "[::1]:9443"
        );
        for bad in ["http://", "http://h:no/", "http://h:0/", "http://h:70000/"] {
            assert_eq!(parts(bad), None, "{bad}");
        }
        assert_eq!(parts("http://h/a HTTP/1.1\r\nX: y"), None);
    }

    #[test]
    fn resolves_redirect_locations() {
        let t = Url::parse("https://h.org:8443/dir/page?x=1").unwrap();
        assert_eq!(t.resolve("https://other.net/p"), "https://other.net/p");
        assert_eq!(t.resolve("//cdn.net/p"), "https://cdn.net/p");
        assert_eq!(t.resolve("/root"), "https://h.org:8443/root");
        assert_eq!(t.resolve("next"), "https://h.org:8443/dir/next");
    }

    #[test]
    fn reads_bodies_of_every_kind() {
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n";
        let whole = format!("{chunked}5\r\nhello\r\n7;ext=1\r\n, world\r\n0\r\n\r\n");
        assert_eq!(closed(whole.as_bytes()), body(200, "hello, world"));
        // Every shorter piece of it is an unfinished response.
        for cut in 0..whole.len() - 2 {
            let piece = &whole.as_bytes()[..cut];
            assert!(matches!(
                parse_response(piece, false, State::Open),
                Progress::More
            ));
            assert_eq!(closed(piece), None, "{cut}");
        }
        let huge = format!("{chunked}ffffffffffffffffff\r\nx");
        assert_eq!(closed(huge.as_bytes()), None);
        assert_eq!(
            closed(b"HTTP/1.1 404 Not Found\r\ncontent-length: 3\r\n\r\nabcdef"),
            body(404, "abc")
        );
        assert_eq!(
            closed(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc"),
            None
        );
        assert_eq!(
            closed(b"HTTP/1.0 200 OK\r\n\r\nto the end"),
            body(200, "to the end")
        );
        assert_eq!(
            closed(b"HTTP/1.1 103 Early\r\n\r\nHTTP/1.1 204 None\r\n\r\n"),
            body(204, "")
        );
        assert_eq!(closed(b"HTTP/1.1 huh\r\n\r\n"), None);
    }

    #[test]
    fn a_response_without_a_length_needs_a_clean_end() {
        let raw = b"HTTP/1.1 200 OK\r\n\r\npart";
        assert!(matches!(
            parse_response(raw, false, State::Failed),
            Progress::Broken
        ));
    }

    /// A connection that gives `input` and keeps what is written to it.
    struct Pipe<'a>(&'a [u8], Vec<u8>);
    impl Read for Pipe<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl Write for Pipe<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.1.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn reads_requests_one_at_a_time() {
        let mut pipe = Pipe(
            b"\r\nPOST /a HTTP/1.1\r\ncontent-length: 4\r\nExpect: 100-continue\r\n\r\nbodyGET /b HTTP/1.1\r\n\r\n",
            Vec::new(),
        );
        let (status, first) = read_request(&mut pipe, 10);
        assert_eq!(status, 200);
        assert!(first.starts_with(b"POST /a") && first.ends_with(b"\r\n\r\nbody"));
        assert_eq!(pipe.1, b"HTTP/1.1 100 Continue\r\n\r\n");
        assert_eq!(
            read_request(&mut pipe, 10),
            (200, b"GET /b HTTP/1.1\r\n\r\n".to_vec())
        );
        assert_eq!(read_request(&mut pipe, 10).0, 0);
        for (status, raw) in [
            (411, "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"),
            (413, "POST / HTTP/1.1\r\nContent-Length: 11\r\n\r\n"),
            (400, "POST / HTTP/1.1\r\nContent-Length: -1\r\n\r\n"),
            (400, "POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nabc"),
            (0, "GET / HTT"),
        ] {
            let mut pipe = Pipe(raw.as_bytes(), Vec::new());
            assert_eq!(read_request(&mut pipe, 10), (status, Vec::new()), "{raw}");
        }
    }
}
