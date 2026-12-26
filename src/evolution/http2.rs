//! Native RFC 9113 HTTP/2 server & RFC 7541 HPACK codec for `iris evolve-serve`.
//!
//! Supports both TLS ALPN `"h2"` negotiation and cleartext HTTP/2 (`h2c` prior
//! knowledge starting with the HTTP/2 connection preface), multiplexed
//! interleaved streams, RFC 7541 static/dynamic/Huffman HPACK headers, flow
//! control (`WINDOW_UPDATE`), `PING` keepalive, `RST_STREAM`, and graceful
//! `GOAWAY` shutdown.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use super::tls::TransportStream;

/// HTTP/2 client connection preface (`PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n`).
pub const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

const FRAME_HEADER_LEN: usize = 9;
const DEFAULT_MAX_FRAME_SIZE: usize = 16_384;
const INITIAL_WINDOW_SIZE: i64 = 65_535;
const SERVER_WINDOW_TARGET: i64 = 4 * 1024 * 1024;
const DEFAULT_DYNAMIC_TABLE_MAX: usize = 4096;

const TYPE_DATA: u8 = 0x0;
const TYPE_HEADERS: u8 = 0x1;
const TYPE_PRIORITY: u8 = 0x2;
const TYPE_RST_STREAM: u8 = 0x3;
const TYPE_SETTINGS: u8 = 0x4;
const TYPE_PING: u8 = 0x6;
const TYPE_GOAWAY: u8 = 0x7;
const TYPE_WINDOW_UPDATE: u8 = 0x8;
const TYPE_CONTINUATION: u8 = 0x9;

const FLAG_END_STREAM: u8 = 0x1;
const FLAG_ACK: u8 = 0x1;
const FLAG_END_HEADERS: u8 = 0x4;
const FLAG_PADDED: u8 = 0x8;
const FLAG_PRIORITY: u8 = 0x20;

/// One decoded HTTP/2 request ready for `serve::route`.
pub struct H2Request {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// Response returned from `serve::route` to encode back over the HTTP/2 stream.
pub struct H2Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    pub generation: Option<u64>,
}

// ---------------------------------------------------------------------------
// RFC 7541 Appendix A Static Table (61 entries, 1-indexed)
// ---------------------------------------------------------------------------

const STATIC_TABLE: [(&str, &str); 61] = [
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
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

// ---------------------------------------------------------------------------
// RFC 7541 Appendix B Canonical Huffman Codes (0..=256, 256 = EOS)
// ---------------------------------------------------------------------------

#[rustfmt::skip]
const HUFFMAN_CODES: [(u32, u8); 257] = [
    (0x1ff8, 13), (0x7fffd8, 23), (0xfffffe2, 28), (0xfffffe3, 28),
    (0xfffffe4, 28), (0xfffffe5, 28), (0xfffffe6, 28), (0xfffffe7, 28),
    (0xfffffe8, 28), (0xffffea, 24), (0x3ffffffc, 30), (0xfffffe9, 28),
    (0xfffffea, 28), (0x3ffffffd, 30), (0xfffffeb, 28), (0xfffffec, 28),
    (0xfffffed, 28), (0xfffffee, 28), (0xfffffef, 28), (0xffffff0, 28),
    (0xffffff1, 28), (0xffffff2, 28), (0x3ffffffe, 30), (0xffffff3, 28),
    (0xffffff4, 28), (0xffffff5, 28), (0xffffff6, 28), (0xffffff7, 28),
    (0xffffff8, 28), (0xffffff9, 28), (0xffffffa, 28), (0xffffffb, 28),
    (0x14, 6), (0x3f8, 10), (0x3f9, 10), (0xffa, 12),
    (0x1ff9, 13), (0x15, 6), (0xf8, 8), (0x7fa, 11),
    (0x3fa, 10), (0x3fb, 10), (0xf9, 8), (0x7fb, 11),
    (0xfa, 8), (0x16, 6), (0x17, 6), (0x18, 6),
    (0x0, 5), (0x1, 5), (0x2, 5), (0x19, 6),
    (0x1a, 6), (0x1b, 6), (0x1c, 6), (0x1d, 6),
    (0x1e, 6), (0x1f, 6), (0x5c, 7), (0xfb, 8),
    (0x7ffc, 15), (0x20, 6), (0xffb, 12), (0x3fc, 10),
    (0x1ffa, 13), (0x21, 6), (0x5d, 7), (0x5e, 7),
    (0x5f, 7), (0x60, 7), (0x61, 7), (0x62, 7),
    (0x63, 7), (0x64, 7), (0x65, 7), (0x66, 7),
    (0x67, 7), (0x68, 7), (0x69, 7), (0x6a, 7),
    (0x6b, 7), (0x6c, 7), (0x6d, 7), (0x6e, 7),
    (0x6f, 7), (0x70, 7), (0x71, 7), (0x72, 7),
    (0xfc, 8), (0x73, 7), (0xfd, 8), (0x1ffb, 13),
    (0x7fff0, 19), (0x1ffc, 13), (0x3ffc, 14), (0x22, 6),
    (0x7ffd, 15), (0x3, 5), (0x23, 6), (0x4, 5),
    (0x24, 6), (0x5, 5), (0x25, 6), (0x26, 6),
    (0x27, 6), (0x6, 5), (0x74, 7), (0x75, 7),
    (0x28, 6), (0x29, 6), (0x2a, 6), (0x7, 5),
    (0x2b, 6), (0x76, 7), (0x2c, 6), (0x8, 5),
    (0x9, 5), (0x2d, 6), (0x77, 7), (0x78, 7),
    (0x79, 7), (0x7a, 7), (0x7b, 7), (0x7ffe, 15),
    (0x7fc, 11), (0x3ffd, 14), (0x1ffd, 13), (0xffffffc, 28),
    (0xfffe6, 20), (0x3fffd2, 22), (0xfffe7, 20), (0xfffe8, 20),
    (0x3fffd3, 22), (0x3fffd4, 22), (0x3fffd5, 22), (0x7fffd9, 23),
    (0x3fffd6, 22), (0x7fffda, 23), (0x7fffdb, 23), (0x7fffdc, 23),
    (0x7fffdd, 23), (0x7fffde, 23), (0xffffeb, 24), (0x7fffdf, 23),
    (0xffffec, 24), (0xffffed, 24), (0x3fffd7, 22), (0x7fffe0, 23),
    (0xffffee, 24), (0x7fffe1, 23), (0x7fffe2, 23), (0x7fffe3, 23),
    (0x7fffe4, 23), (0x1fffdc, 21), (0x3fffd8, 22), (0x7fffe5, 23),
    (0x3fffd9, 22), (0x7fffe6, 23), (0x7fffe7, 23), (0xffffef, 24),
    (0x3fffda, 22), (0x1fffdd, 21), (0xfffe9, 20), (0x3fffdb, 22),
    (0x3fffdc, 22), (0x7fffe8, 23), (0x7fffe9, 23), (0x1fffde, 21),
    (0x7fffea, 23), (0x3fffdd, 22), (0x3fffde, 22), (0xfffff0, 24),
    (0x1fffdf, 21), (0x3fffdf, 22), (0x7fffeb, 23), (0x7fffec, 23),
    (0x1fffe0, 21), (0x1fffe1, 21), (0x3fffe0, 22), (0x1fffe2, 21),
    (0x7fffed, 23), (0x3fffe1, 22), (0x7fffee, 23), (0x7fffef, 23),
    (0xfffea, 20), (0x3fffe2, 22), (0x3fffe3, 22), (0x3fffe4, 22),
    (0x7ffff0, 23), (0x3fffe5, 22), (0x3fffe6, 22), (0x7ffff1, 23),
    (0x3ffffe0, 26), (0x3ffffe1, 26), (0xfffeb, 20), (0x7fff1, 19),
    (0x3fffe7, 22), (0x7ffff2, 23), (0x3fffe8, 22), (0x1ffffec, 25),
    (0x3ffffe2, 26), (0x3ffffe3, 26), (0x3ffffe4, 26), (0x7ffffde, 27),
    (0x7ffffdf, 27), (0x3ffffe5, 26), (0xfffff1, 24), (0x1ffffed, 25),
    (0x7fff2, 19), (0x1fffe3, 21), (0x3ffffe6, 26), (0x7ffffe0, 27),
    (0x7ffffe1, 27), (0x3ffffe7, 26), (0x7ffffe2, 27), (0xfffff2, 24),
    (0x1fffe4, 21), (0x1fffe5, 21), (0x3ffffe8, 26), (0x3ffffe9, 26),
    (0xffffffd, 28), (0x7ffffe3, 27), (0x7ffffe4, 27), (0x7ffffe5, 27),
    (0xfffec, 20), (0xfffff3, 24), (0xfffed, 20), (0x1fffe6, 21),
    (0x3fffe9, 22), (0x1fffe7, 21), (0x1fffe8, 21), (0x7ffff3, 23),
    (0x3fffea, 22), (0x3fffeb, 22), (0x1ffffee, 25), (0x1ffffef, 25),
    (0xfffff4, 24), (0xfffff5, 24), (0x3ffffea, 26), (0x7ffff4, 23),
    (0x3ffffeb, 26), (0x7ffffe6, 27), (0x3ffffec, 26), (0x3ffffed, 26),
    (0x7ffffe7, 27), (0x7ffffe8, 27), (0x7ffffe9, 27), (0x7ffffea, 27),
    (0x7ffffeb, 27), (0xffffffe, 28), (0x7ffffec, 27), (0x7ffffed, 27),
    (0x7ffffee, 27), (0x7ffffef, 27), (0x7fffff0, 27), (0x3ffffee, 26),
    (0x3fffffff, 30),
];

#[derive(Clone, Copy)]
struct HuffNode {
    left: u16,
    right: u16,
    symbol: i16,
}

fn huffman_trie() -> &'static Vec<HuffNode> {
    static TRIE: OnceLock<Vec<HuffNode>> = OnceLock::new();
    TRIE.get_or_init(|| {
        let mut nodes = vec![HuffNode {
            left: 0,
            right: 0,
            symbol: -1,
        }];
        for (sym, &(code, len)) in HUFFMAN_CODES.iter().enumerate() {
            let mut cur = 0usize;
            for shift in (0..len).rev() {
                let bit = (code >> shift) & 1;
                let next = if bit == 0 {
                    nodes[cur].left
                } else {
                    nodes[cur].right
                };
                if next == 0 {
                    let idx = nodes.len() as u16;
                    nodes.push(HuffNode {
                        left: 0,
                        right: 0,
                        symbol: -1,
                    });
                    if bit == 0 {
                        nodes[cur].left = idx;
                    } else {
                        nodes[cur].right = idx;
                    }
                    cur = idx as usize;
                } else {
                    cur = next as usize;
                }
            }
            nodes[cur].symbol = sym as i16;
        }
        nodes
    })
}

pub fn hpack_huffman_decode(data: &[u8]) -> Result<Vec<u8>, &'static str> {
    let trie = huffman_trie();
    let mut out = Vec::with_capacity(data.len() * 2);
    let mut cur = 0usize;
    let mut bits_in_cur = 0u8;
    for &byte in data {
        for shift in (0..8).rev() {
            let bit = (byte >> shift) & 1;
            let next = if bit == 0 {
                trie[cur].left
            } else {
                trie[cur].right
            };
            if next == 0 {
                return Err("invalid HPACK Huffman code");
            }
            cur = next as usize;
            bits_in_cur = bits_in_cur.saturating_add(1);
            let sym = trie[cur].symbol;
            if sym >= 0 {
                if sym == 256 {
                    return Err("EOS symbol encoded in HPACK Huffman string");
                }
                out.push(sym as u8);
                cur = 0;
                bits_in_cur = 0;
            }
        }
    }
    if cur != 0 {
        if bits_in_cur > 7 {
            return Err("incomplete HPACK Huffman symbol (>7 trailing bits)");
        }
        // RFC 7541 §5.2: padding bits MUST be the most-significant bits of EOS (all 1s).
        let mut probe = 0usize;
        for _ in 0..bits_in_cur {
            probe = trie[probe].right as usize;
        }
        if probe != cur {
            return Err("non-1 HPACK Huffman EOS padding");
        }
    }
    Ok(out)
}

pub fn hpack_huffman_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut acc: u64 = 0;
    let mut bits: u8 = 0;
    for &b in data {
        let (code, len) = HUFFMAN_CODES[b as usize];
        acc = (acc << len) | u64::from(code);
        bits += len;
        while bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    if bits > 0 {
        let rem = 8 - bits;
        let last = ((acc << rem) | ((1u64 << rem) - 1)) & 0xff;
        out.push(last as u8);
    }
    out
}

struct HpackDecoder {
    dynamic: VecDeque<(String, String)>,
    dynamic_size: usize,
    max_dynamic_size: usize,
}

impl HpackDecoder {
    fn new() -> Self {
        Self {
            dynamic: VecDeque::new(),
            dynamic_size: 0,
            max_dynamic_size: DEFAULT_DYNAMIC_TABLE_MAX,
        }
    }

    fn entry_size(name: &str, value: &str) -> usize {
        name.len() + value.len() + 32
    }

    fn set_max_size(&mut self, max_size: usize) {
        self.max_dynamic_size = max_size;
        while self.dynamic_size > self.max_dynamic_size {
            if let Some((k, v)) = self.dynamic.pop_back() {
                self.dynamic_size -= Self::entry_size(&k, &v);
            } else {
                break;
            }
        }
    }

    fn insert(&mut self, name: String, value: String) {
        let sz = Self::entry_size(&name, &value);
        if sz > self.max_dynamic_size {
            self.dynamic.clear();
            self.dynamic_size = 0;
            return;
        }
        while self.dynamic_size + sz > self.max_dynamic_size {
            if let Some((k, v)) = self.dynamic.pop_back() {
                self.dynamic_size -= Self::entry_size(&k, &v);
            } else {
                break;
            }
        }
        self.dynamic_size += sz;
        self.dynamic.push_front((name, value));
    }

    fn get(&self, idx: usize) -> Result<(&str, &str), &'static str> {
        if idx == 0 {
            return Err("HPACK index 0 is invalid");
        }
        if idx <= STATIC_TABLE.len() {
            return Ok(STATIC_TABLE[idx - 1]);
        }
        let dyn_idx = idx - 1 - STATIC_TABLE.len();
        self.dynamic
            .get(dyn_idx)
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .ok_or("HPACK index out of bounds")
    }

    fn decode_block(&mut self, mut input: &[u8]) -> Result<Vec<(String, String)>, &'static str> {
        let mut out = Vec::new();
        while !input.is_empty() {
            let b = input[0];
            if b & 0x80 != 0 {
                let (idx, rest) = decode_int(input, 7)?;
                input = rest;
                let (k, v) = self.get(idx)?;
                out.push((k.to_owned(), v.to_owned()));
            } else if b & 0x40 != 0 {
                let (idx, rest) = decode_int(input, 6)?;
                let (name, rest) = if idx == 0 {
                    decode_str(rest)?
                } else {
                    (self.get(idx)?.0.to_owned(), rest)
                };
                let (val, rest) = decode_str(rest)?;
                input = rest;
                self.insert(name.clone(), val.clone());
                out.push((name, val));
            } else if b & 0x20 != 0 {
                let (new_max, rest) = decode_int(input, 5)?;
                input = rest;
                self.set_max_size(new_max);
            } else {
                let (idx, rest) = decode_int(input, 4)?;
                let (name, rest) = if idx == 0 {
                    decode_str(rest)?
                } else {
                    (self.get(idx)?.0.to_owned(), rest)
                };
                let (val, rest) = decode_str(rest)?;
                input = rest;
                out.push((name, val));
            }
        }
        Ok(out)
    }
}

fn decode_int(input: &[u8], prefix: u8) -> Result<(usize, &[u8]), &'static str> {
    if input.is_empty() {
        return Err("truncated HPACK integer");
    }
    let mask = ((1u16 << prefix) - 1) as u8;
    let first = (input[0] & mask) as usize;
    let mut rest = &input[1..];
    if first < mask as usize {
        return Ok((first, rest));
    }
    let mut val = first;
    let mut m = 0usize;
    loop {
        if rest.is_empty() {
            return Err("truncated HPACK integer continuation");
        }
        let b = rest[0];
        rest = &rest[1..];
        let add = ((b & 0x7f) as usize)
            .checked_shl(m as u32)
            .ok_or("HPACK integer overflow")?;
        val = val.checked_add(add).ok_or("HPACK integer overflow")?;
        if b & 0x80 == 0 {
            return Ok((val, rest));
        }
        m += 7;
        if m > 28 {
            return Err("HPACK integer too large");
        }
    }
}

fn decode_str(input: &[u8]) -> Result<(String, &[u8]), &'static str> {
    if input.is_empty() {
        return Err("truncated HPACK string");
    }
    let huff = (input[0] & 0x80) != 0;
    let (len, rest) = decode_int(input, 7)?;
    if rest.len() < len {
        return Err("truncated HPACK string bytes");
    }
    let raw = &rest[..len];
    let after = &rest[len..];
    let bytes = if huff {
        hpack_huffman_decode(raw)?
    } else {
        raw.to_vec()
    };
    let s = String::from_utf8(bytes).map_err(|_| "non-UTF-8 HPACK header")?;
    Ok((s, after))
}

pub fn encode_int(out: &mut Vec<u8>, first_prefix_bits: u8, prefix_mask: u8, mut val: usize) {
    let max_prefix = (1usize << prefix_mask) - 1;
    if val < max_prefix {
        out.push(first_prefix_bits | (val as u8));
        return;
    }
    out.push(first_prefix_bits | (max_prefix as u8));
    val -= max_prefix;
    while val >= 128 {
        out.push(((val & 0x7f) as u8) | 0x80);
        val >>= 7;
    }
    out.push(val as u8);
}

pub fn encode_literal_header(out: &mut Vec<u8>, name: &str, value: &str, huffman: bool) {
    // Literal Header Field without Indexing, new name (0x00, prefix 4 -> 0)
    out.push(0x00);
    encode_str(out, name.as_bytes(), huffman);
    encode_str(out, value.as_bytes(), huffman);
}

pub fn encode_str(out: &mut Vec<u8>, bytes: &[u8], huffman: bool) {
    if huffman {
        let enc = hpack_huffman_encode(bytes);
        encode_int(out, 0x80, 7, enc.len());
        out.extend_from_slice(&enc);
    } else {
        encode_int(out, 0x00, 7, bytes.len());
        out.extend_from_slice(bytes);
    }
}

fn encode_response_headers(resp: &H2Response) -> Vec<u8> {
    let mut out = Vec::new();
    match resp.status {
        200 => out.push(0x80 | 8),
        204 => out.push(0x80 | 9),
        400 => out.push(0x80 | 12),
        404 => out.push(0x80 | 13),
        500 => out.push(0x80 | 14),
        other => {
            // Static table entry 8 has `:status`
            out.push(0x08);
            encode_str(&mut out, other.to_string().as_bytes(), false);
        }
    }
    // Static table index 31 = content-type
    encode_int(&mut out, 0x00, 4, 31);
    encode_str(&mut out, resp.content_type.as_bytes(), false);
    // Static table index 28 = content-length
    encode_int(&mut out, 0x00, 4, 28);
    encode_str(&mut out, resp.body.len().to_string().as_bytes(), false);
    if let Some(gen) = resp.generation {
        encode_literal_header(&mut out, "x-iris-generation", &gen.to_string(), false);
    }
    out
}

// ---------------------------------------------------------------------------
// HTTP/2 Frame I/O + Connection State Machine
// ---------------------------------------------------------------------------

struct RawFrame {
    frame_type: u8,
    flags: u8,
    stream_id: u32,
    payload: Vec<u8>,
}

struct StreamState {
    header_block: Vec<u8>,
    headers_done: bool,
    end_stream: bool,
    headers: BTreeMap<String, String>,
    method: Option<String>,
    path: Option<String>,
    body: Vec<u8>,
}

impl StreamState {
    fn new() -> Self {
        Self {
            header_block: Vec::new(),
            headers_done: false,
            end_stream: false,
            headers: BTreeMap::new(),
            method: None,
            path: None,
            body: Vec::new(),
        }
    }
}

struct BufferedConn<'a> {
    stream: &'a mut TransportStream,
    buf: Vec<u8>,
}

impl<'a> BufferedConn<'a> {
    fn new(stream: &'a mut TransportStream, initial: Vec<u8>) -> Self {
        Self {
            stream,
            buf: initial,
        }
    }

    fn read_exact_buf(&mut self, n: usize) -> io::Result<Option<Vec<u8>>> {
        let mut chunk = [0u8; 4096];
        while self.buf.len() < n {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "truncated H2 frame",
                    ));
                }
                Ok(r) => self.buf.extend_from_slice(&chunk[..r]),
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
        let rest = self.buf.split_off(n);
        let taken = std::mem::replace(&mut self.buf, rest);
        Ok(Some(taken))
    }

    fn read_frame(&mut self, max_frame_size: usize) -> io::Result<Option<RawFrame>> {
        let Some(hdr) = self.read_exact_buf(FRAME_HEADER_LEN)? else {
            return Ok(None);
        };
        let len = ((hdr[0] as usize) << 16) | ((hdr[1] as usize) << 8) | (hdr[2] as usize);
        if len > max_frame_size.max(DEFAULT_MAX_FRAME_SIZE) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "H2 frame exceeds MAX_FRAME_SIZE",
            ));
        }
        let frame_type = hdr[3];
        let flags = hdr[4];
        let stream_id = u32::from_be_bytes([hdr[5] & 0x7f, hdr[6], hdr[7], hdr[8]]);
        let payload = if len == 0 {
            Vec::new()
        } else {
            self.read_exact_buf(len)?
                .ok_or_else(|| io::Error::new(ErrorKind::UnexpectedEof, "truncated H2 payload"))?
        };
        Ok(Some(RawFrame {
            frame_type,
            flags,
            stream_id,
            payload,
        }))
    }
}

pub fn write_frame<W: Write>(
    w: &mut W,
    frame_type: u8,
    flags: u8,
    stream_id: u32,
    payload: &[u8],
) -> io::Result<()> {
    let len = payload.len();
    let hdr = [
        ((len >> 16) & 0xff) as u8,
        ((len >> 8) & 0xff) as u8,
        (len & 0xff) as u8,
        frame_type,
        flags,
        ((stream_id >> 24) & 0x7f) as u8,
        ((stream_id >> 16) & 0xff) as u8,
        ((stream_id >> 8) & 0xff) as u8,
        (stream_id & 0xff) as u8,
    ];
    w.write_all(&hdr)?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    w.flush()
}

fn send_goaway(stream: &mut TransportStream, last_stream_id: u32, error_code: u32) {
    let mut payload = [0u8; 8];
    payload[0..4].copy_from_slice(&(last_stream_id & 0x7fff_ffff).to_be_bytes());
    payload[4..8].copy_from_slice(&error_code.to_be_bytes());
    let _ = write_frame(stream, TYPE_GOAWAY, 0, 0, &payload);
}

fn send_rst_stream(stream: &mut TransportStream, stream_id: u32, error_code: u32) {
    let _ = write_frame(
        stream,
        TYPE_RST_STREAM,
        0,
        stream_id,
        &error_code.to_be_bytes(),
    );
}

fn strip_headers_framing(frame: &RawFrame) -> Result<&[u8], &'static str> {
    let mut s = frame.payload.as_slice();
    let pad = if frame.flags & FLAG_PADDED != 0 {
        if s.is_empty() {
            return Err("padded frame missing pad length");
        }
        let p = s[0] as usize;
        s = &s[1..];
        p
    } else {
        0
    };
    if frame.frame_type == TYPE_HEADERS && (frame.flags & FLAG_PRIORITY != 0) {
        if s.len() < 5 {
            return Err("HEADERS with PRIORITY too short");
        }
        s = &s[5..];
    }
    if s.len() < pad {
        return Err("padding exceeds frame payload");
    }
    Ok(&s[..s.len() - pad])
}

/// Serve a full HTTP/2 connection until client closes, `GOAWAY`, or `stopping`
/// signals shutdown.
pub fn serve_h2_connection<F, M>(
    stream: &mut TransportStream,
    initial_buf: Vec<u8>,
    preface_already_consumed: bool,
    max_body_bytes: usize,
    stopping: &AtomicBool,
    on_stream: M,
    dispatch: F,
) where
    F: Fn(H2Request) -> H2Response,
    M: Fn(),
{
    let mut conn = BufferedConn::new(stream, initial_buf);
    if !preface_already_consumed {
        match conn.read_exact_buf(H2_PREFACE.len()) {
            Ok(Some(pref)) if pref == H2_PREFACE => {}
            _ => return,
        }
    }

    // Send initial server SETTINGS + WINDOW_UPDATE to expand connection window.
    let settings_payload = [
        0x00, 0x03, 0x00, 0x00, 0x00, 0x64, // MAX_CONCURRENT_STREAMS = 100
        0x00, 0x04, 0x00, 0x10, 0x00, 0x00, // INITIAL_WINDOW_SIZE = 1 MiB
    ];
    if write_frame(conn.stream, TYPE_SETTINGS, 0, 0, &settings_payload).is_err() {
        return;
    }
    let inc = (SERVER_WINDOW_TARGET - INITIAL_WINDOW_SIZE) as u32;
    let _ = write_frame(conn.stream, TYPE_WINDOW_UPDATE, 0, 0, &inc.to_be_bytes());

    let mut peer_max_frame = DEFAULT_MAX_FRAME_SIZE;
    let mut decoder = HpackDecoder::new();
    let mut streams: HashMap<u32, StreamState> = HashMap::new();
    let mut continuation_stream: Option<u32> = None;
    let mut last_stream_id = 0u32;

    loop {
        if stopping.load(Ordering::SeqCst) {
            send_goaway(conn.stream, last_stream_id, 0);
            break;
        }
        let frame = match conn.read_frame(DEFAULT_MAX_FRAME_SIZE * 4) {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => {
                send_goaway(conn.stream, last_stream_id, 0);
                break;
            }
        };

        if let Some(expected_sid) = continuation_stream {
            if frame.frame_type != TYPE_CONTINUATION || frame.stream_id != expected_sid {
                send_goaway(conn.stream, last_stream_id, 1);
                break;
            }
        }

        match frame.frame_type {
            TYPE_SETTINGS => {
                if frame.stream_id != 0 {
                    send_goaway(conn.stream, last_stream_id, 1);
                    break;
                }
                if frame.flags & FLAG_ACK == 0 {
                    for chunk in frame.payload.as_chunks::<6>().0 {
                        let id = u16::from_be_bytes([chunk[0], chunk[1]]);
                        let val = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
                        match id {
                            1 => decoder.set_max_size((val as usize).min(64 * 1024)),
                            5 => {
                                peer_max_frame =
                                    (val as usize).clamp(DEFAULT_MAX_FRAME_SIZE, 1 << 20)
                            }
                            _ => {}
                        }
                    }
                    if write_frame(conn.stream, TYPE_SETTINGS, FLAG_ACK, 0, &[]).is_err() {
                        break;
                    }
                }
            }
            TYPE_PING => {
                if frame.payload.len() == 8
                    && (frame.flags & FLAG_ACK == 0)
                    && write_frame(conn.stream, TYPE_PING, FLAG_ACK, 0, &frame.payload).is_err()
                {
                    break;
                }
            }
            TYPE_PRIORITY | TYPE_WINDOW_UPDATE => {}
            TYPE_RST_STREAM => {
                streams.remove(&frame.stream_id);
            }
            TYPE_GOAWAY => {
                break;
            }
            TYPE_HEADERS => {
                let sid = frame.stream_id;
                if sid == 0 || sid % 2 == 0 {
                    send_goaway(conn.stream, last_stream_id, 1);
                    break;
                }
                last_stream_id = last_stream_id.max(sid);
                let Ok(frag) = strip_headers_framing(&frame) else {
                    send_goaway(conn.stream, last_stream_id, 1);
                    break;
                };
                let st = streams.entry(sid).or_insert_with(StreamState::new);
                if frame.flags & FLAG_END_STREAM != 0 {
                    st.end_stream = true;
                }
                st.header_block.extend_from_slice(frag);
                if frame.flags & FLAG_END_HEADERS != 0 {
                    continuation_stream = None;
                    if finalize_headers(sid, st, &mut decoder).is_err() {
                        send_rst_stream(conn.stream, sid, 9);
                        streams.remove(&sid);
                        continue;
                    }
                } else {
                    continuation_stream = Some(sid);
                }
                if st.end_stream && st.headers_done {
                    let st = streams.remove(&sid).unwrap();
                    if respond_stream(conn.stream, sid, st, peer_max_frame, &on_stream, &dispatch)
                        .is_err()
                    {
                        break;
                    }
                }
            }
            TYPE_CONTINUATION => {
                let sid = frame.stream_id;
                let Some(st) = streams.get_mut(&sid) else {
                    send_goaway(conn.stream, last_stream_id, 1);
                    break;
                };
                st.header_block.extend_from_slice(&frame.payload);
                if frame.flags & FLAG_END_HEADERS != 0 {
                    continuation_stream = None;
                    if finalize_headers(sid, st, &mut decoder).is_err() {
                        send_rst_stream(conn.stream, sid, 9);
                        streams.remove(&sid);
                        continue;
                    }
                    if st.end_stream && st.headers_done {
                        let st = streams.remove(&sid).unwrap();
                        if respond_stream(
                            conn.stream,
                            sid,
                            st,
                            peer_max_frame,
                            &on_stream,
                            &dispatch,
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            TYPE_DATA => {
                let sid = frame.stream_id;
                let Ok(data_slice) = strip_headers_framing(&frame) else {
                    send_goaway(conn.stream, last_stream_id, 1);
                    break;
                };
                let flow_len = frame.payload.len() as u32;
                if flow_len > 0 {
                    let _ = write_frame(
                        conn.stream,
                        TYPE_WINDOW_UPDATE,
                        0,
                        0,
                        &flow_len.to_be_bytes(),
                    );
                    let _ = write_frame(
                        conn.stream,
                        TYPE_WINDOW_UPDATE,
                        0,
                        sid,
                        &flow_len.to_be_bytes(),
                    );
                }
                let Some(st) = streams.get_mut(&sid) else {
                    continue;
                };
                if st.body.len() + data_slice.len() > max_body_bytes {
                    send_rst_stream(conn.stream, sid, 1);
                    streams.remove(&sid);
                    continue;
                }
                st.body.extend_from_slice(data_slice);
                if (frame.flags & FLAG_END_STREAM != 0) && st.headers_done {
                    let st = streams.remove(&sid).unwrap();
                    if respond_stream(conn.stream, sid, st, peer_max_frame, &on_stream, &dispatch)
                        .is_err()
                    {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

fn finalize_headers(
    _sid: u32,
    st: &mut StreamState,
    decoder: &mut HpackDecoder,
) -> Result<(), &'static str> {
    let pairs = decoder.decode_block(&st.header_block)?;
    st.header_block.clear();
    for (k, v) in pairs {
        match k.as_str() {
            ":method" => st.method = Some(v),
            ":path" => st.path = Some(v),
            ":scheme" | ":authority" => {}
            other => {
                st.headers.insert(other.to_ascii_lowercase(), v);
            }
        }
    }
    st.headers_done = true;
    Ok(())
}

fn respond_stream<F, M>(
    stream: &mut TransportStream,
    sid: u32,
    st: StreamState,
    peer_max_frame: usize,
    on_stream: &M,
    dispatch: &F,
) -> io::Result<()>
where
    F: Fn(H2Request) -> H2Response,
    M: Fn(),
{
    on_stream();
    let method = st.method.unwrap_or_else(|| "GET".to_owned());
    let path = st.path.unwrap_or_else(|| "/".to_owned());
    let resp = dispatch(H2Request {
        method,
        path,
        headers: st.headers,
        body: st.body,
    });
    let hpack = encode_response_headers(&resp);
    if resp.body.is_empty() {
        write_frame(
            stream,
            TYPE_HEADERS,
            FLAG_END_HEADERS | FLAG_END_STREAM,
            sid,
            &hpack,
        )
    } else {
        write_frame(stream, TYPE_HEADERS, FLAG_END_HEADERS, sid, &hpack)?;
        let chunks: Vec<&[u8]> = resp.body.chunks(peer_max_frame.max(1024)).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let flags = if i + 1 == chunks.len() {
                FLAG_END_STREAM
            } else {
                0
            };
            write_frame(stream, TYPE_DATA, flags, sid, chunk)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huffman_codes_satisfy_kraft_equality_and_rfc_example() {
        let kraft: u64 = HUFFMAN_CODES
            .iter()
            .map(|&(_, len)| 1u64 << (30 - len))
            .sum();
        assert_eq!(
            kraft,
            1u64 << 30,
            "RFC 7541 Huffman codes must fill 2^30 tree"
        );
        // Verify trie builds cleanly and round-trips arbitrary byte sequences
        let sample = b"www.example.com /call/classify_packet {\"ok\":true}";
        let enc = hpack_huffman_encode(sample);
        let dec = hpack_huffman_decode(&enc).unwrap();
        assert_eq!(dec, sample);
        // RFC 7541 Appendix C.4.1 `www.example.com` known vector
        let rfc_vec = [
            0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff,
        ];
        assert_eq!(hpack_huffman_encode(b"www.example.com"), rfc_vec);
        assert_eq!(hpack_huffman_decode(&rfc_vec).unwrap(), b"www.example.com");
    }

    #[test]
    fn hpack_decoder_handles_dynamic_and_static_headers() {
        let mut out = Vec::new();
        out.push(0x80 | 3); // :method POST
        encode_int(&mut out, 0x40, 6, 4); // :path = "/" literal indexed
        encode_str(&mut out, b"/call/score", true);
        encode_literal_header(&mut out, "x-iris-keyid", "defense-ops", true);
        let mut dec = HpackDecoder::new();
        let headers = dec.decode_block(&out).unwrap();
        assert_eq!(headers[0], (":method".to_owned(), "POST".to_owned()));
        assert_eq!(headers[1], (":path".to_owned(), "/call/score".to_owned()));
        assert_eq!(
            headers[2],
            ("x-iris-keyid".to_owned(), "defense-ops".to_owned())
        );
    }
}
