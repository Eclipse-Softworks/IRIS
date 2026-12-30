//! `iris lsp` as an editor talks to it: messages in, messages out.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use serde_json::{json, Value};

struct Server {
    process: Child,
    input: ChildStdin,
    output: Receiver<Value>,
    folder: PathBuf,
}

impl Server {
    /// A server for a folder with `files`.
    fn new(files: &[(&str, &str)]) -> Self {
        let name = format!("iris_lsp_{:016x}", rand::random::<u64>());
        let folder = std::env::temp_dir().join(name);
        for (name, text) in files {
            let path = folder.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let mut process = Command::new(env!("CARGO_BIN_EXE_iris"))
            .arg("lsp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the server");
        let mut out = BufReader::new(process.stdout.take().unwrap());
        let (send, output) = channel();
        std::thread::spawn(move || loop {
            let mut length = 0;
            loop {
                let mut line = String::new();
                if out.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                match line.trim().split_once(':') {
                    Some((_, n)) => length = n.trim().parse().unwrap(),
                    None => break,
                }
            }
            let mut body = vec![0; length];
            out.read_exact(&mut body).unwrap();
            let _ = send.send(serde_json::from_slice(&body).unwrap());
        });
        let input = process.stdin.take().unwrap();
        let mut server = Server {
            process,
            input,
            output,
            folder,
        };
        let root = server.uri("");
        let about = server.ask("initialize", json!({ "rootUri": root, "capabilities": {} }));
        assert_eq!(about["capabilities"]["workspaceSymbolProvider"], true);
        assert_eq!(about["capabilities"]["implementationProvider"], true);
        server.tell("initialized", json!({}));
        server
    }

    fn uri(&self, name: &str) -> String {
        let path = self.folder.join(name).to_string_lossy().replace('\\', "/");
        format!("file:///{}", path.trim_start_matches('/'))
    }

    fn send(&mut self, message: &Value) {
        let body = message.to_string();
        write!(self.input, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.input.flush().unwrap();
    }

    fn tell(&mut self, method: &str, params: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn next(&self) -> Value {
        let wait = Duration::from_secs(120);
        self.output.recv_timeout(wait).expect("the server answers")
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.send(&json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params }));
        loop {
            let message = self.next();
            if message["id"] == 7 {
                return message["result"].clone();
            }
        }
    }

    fn open(&mut self, name: &str, text: &str) {
        let uri = self.uri(name);
        let document = json!({ "uri": uri, "languageId": "iris", "version": 1, "text": text });
        self.tell("textDocument/didOpen", json!({ "textDocument": document }));
    }

    fn change(&mut self, name: &str, version: u32, text: &str) {
        let document = json!({ "uri": self.uri(name), "version": version });
        let changes = json!([{ "text": text }]);
        self.tell(
            "textDocument/didChange",
            json!({ "textDocument": document, "contentChanges": changes }),
        );
    }

    /// The codes of the next diagnostics.
    fn codes(&self) -> Vec<String> {
        loop {
            let message = self.next();
            if message["method"] == "textDocument/publishDiagnostics" {
                let all = message["params"]["diagnostics"].as_array().unwrap().clone();
                let code = |d: &Value| d["code"].as_str().unwrap_or_default().to_owned();
                return all.iter().map(code).collect();
            }
        }
    }

    fn at(&mut self, method: &str, name: &str, line: u32, character: u32) -> Value {
        let document = json!({ "uri": self.uri(name) });
        let position = json!({ "line": line, "character": character });
        self.ask(
            method,
            json!({ "textDocument": document, "position": position }),
        )
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// Every version of a text was checked before the server answered. A program with a window takes a
/// second for that, so what was typed quickly came to be seen many seconds later.
#[test]
fn an_answer_does_not_wait_for_checks_and_only_the_last_text_is_checked() {
    let program = |body: &str| {
        format!("bring std.ui\n\nrecord Dog {{ age: i64 }}\n\ndef main() -> i64 {{\n    val rex = Dog {{ age: 3 }}\n    {body}\n    0\n}}\n")
    };
    let mut server = Server::new(&[("main.iris", &program(""))]);
    server.open("main.iris", &program(""));
    assert!(!server.codes().iter().any(|c| c.starts_with('E')));
    // `rex.` and what follows, letter by letter: none of these programs is right.
    let typed = "val years: str = rex.age";
    for n in 1..=typed.len() {
        server.change("main.iris", n as u32 + 1, &program(&typed[..n]));
    }
    let uri = server.uri("main.iris");
    let position = json!({ "line": 6, "character": 4 + "val years: str = rex.".len() });
    let params = json!({ "textDocument": { "uri": uri }, "position": position });
    server.send(&json!({ "jsonrpc": "2.0", "id": 7, "method": "textDocument/completion", "params": params }));
    let mut checks_before = 0;
    let offered = loop {
        let message = server.next();
        if message["id"] == 7 {
            break message["result"].to_string();
        }
        checks_before += 1;
    };
    assert!(
        checks_before <= 1,
        "{checks_before} checks came before the answer"
    );
    // The type of `rex` is known from the last text that was right.
    assert!(offered.contains("\"age\""), "{offered}");
    // What is said in the end is about the last text.
    let mut checks = 0;
    loop {
        checks += 1;
        if server.codes().contains(&"E0202".to_owned()) {
            break;
        }
        assert!(checks < 5, "the last text was not checked");
    }
}

#[test]
fn a_script_that_sends_everything_at_once_gets_its_diagnostics() {
    let mut server = Server::new(&[]);
    server.open("a.iris", "def main() -> i64 { missing }\n");
    server.tell("exit", json!({}));
    assert!(server.codes().contains(&"E0100".to_owned()));
    assert!(server.process.wait().unwrap().success());
}

/// Threads have 2 MB of stack unless they ask for more, which is too little for a long sum.
#[test]
fn a_very_long_sum_does_not_end_the_server() {
    let sum = vec!["1"; 3000].join(" + ");
    let long = format!("def main() -> i64 {{ {sum} }}\n");
    let mut server = Server::new(&[("long.iris", &long)]);
    let found = server.ask("workspace/symbol", json!({ "query": "main" }));
    assert_eq!(found.as_array().unwrap().len(), 1);
    server.open("long.iris", &long);
    assert!(server.codes().is_empty());
}

/// On Windows the address began with `file:///?/`, and the editor could not open it.
#[test]
fn the_definition_in_another_file_can_be_opened() {
    let part = "pub def pick() -> i64 { 1 }\n";
    let main = "bring \"some parts/part.iris\"\ndef main() -> i64 { pick() }\n";
    let mut server = Server::new(&[("some parts/part.iris", part), ("main.iris", main)]);
    server.open("main.iris", main);
    let found = server.at("textDocument/definition", "main.iris", 1, 22);
    let uri = found["uri"].as_str().expect("a place").to_owned();
    let path = uri.strip_prefix("file://").unwrap().replace("%20", " ");
    let path = if cfg!(windows) {
        path[1..].to_owned()
    } else {
        path
    };
    assert_eq!(std::fs::read_to_string(path).expect(&uri), part);
    assert_eq!(
        found["range"]["start"],
        json!({ "line": 0, "character": 8 })
    );
    // If it is open and changed there, its place in the editor counts.
    let theirs = server
        .uri("some%20parts/part.iris")
        .replacen(':', "%3A", 2)
        .replacen("%3A", ":", 1);
    let document =
        json!({ "uri": theirs, "languageId": "iris", "version": 1, "text": format!("\n\n{part}") });
    server.tell("textDocument/didOpen", json!({ "textDocument": document }));
    let found = server.at("textDocument/definition", "main.iris", 1, 22);
    assert_eq!(
        (&found["uri"], &found["range"]["start"]["line"]),
        (&json!(theirs), &json!(2))
    );
}

/// The project is opened through a link. What the editor has open is the same file under another
/// name, and an answer has to use the name that the editor knows.
#[test]
fn a_file_is_the_same_one_behind_a_link() {
    let part = "pub def pick() -> i64 { 1 }\n";
    let main = "bring \"../parts/part.iris\"\ndef main() -> i64 { pick() }\n";
    let files = [("real/parts/part.iris", part), ("real/app/main.iris", main)];
    let mut server = Server::new(&files);
    let (real, link) = (server.folder.join("real"), server.folder.join("link"));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real, &link).unwrap();
    #[cfg(windows)]
    assert!(Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([&link, &real])
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success());
    server.open("link/app/main.iris", main);
    let found = server.at("textDocument/definition", "link/app/main.iris", 1, 22);
    assert_eq!(found["uri"], server.uri("link/parts/part.iris"));
    server.open("real/parts/part.iris", &format!("\n\n{part}"));
    let found = server.at("textDocument/definition", "link/app/main.iris", 1, 22);
    assert_eq!(found["uri"], server.uri("real/parts/part.iris"));
    assert_eq!(found["range"]["start"]["line"], 2);
}

/// An editor writes `é` as `%C3%A9`, which was read as two letters: nothing in the folder was found.
#[test]
fn a_folder_may_have_letters_of_any_language() {
    let part = "pub def pick() -> i64 { 1 }\n";
    let main = "bring \"part.iris\"\ndef main() -> i64 { pick() }\n";
    let mut server = Server::new(&[("José/part.iris", part), ("José/main.iris", main)]);
    server.open("Jos%C3%A9/main.iris", main);
    assert_eq!(server.codes(), Vec::<String>::new());
    let found = server.at("textDocument/definition", "Jos%C3%A9/main.iris", 1, 22);
    assert_eq!(found["uri"], server.uri("Jos%C3%A9/part.iris"));
}

#[test]
fn names_and_implementations_are_found_in_the_whole_folder() {
    let shapes = "pub trait Area {\n    def area(self) -> f64\n}\n";
    let square = "bring \"shapes.iris\"\nrecord Square { side: f64 }\nimpl Area for Square {\n    def area(self) -> f64 { self.side * self.side }\n}\n";
    let mut server = Server::new(&[
        ("shapes.iris", shapes),
        ("parts/square.iris", square),
        ("target/old.iris", "def square_of_old() { }\n"),
    ]);
    let found = server.ask("workspace/symbol", json!({ "query": "squ" }));
    let names: Vec<_> = found
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["name"])
        .collect();
    assert_eq!(names, ["Square"]);
    assert_eq!(
        found[0]["location"]["range"]["start"],
        json!({ "line": 1, "character": 7 })
    );
    // The file that is open has a text of its own.
    server.open("shapes.iris", &format!("// more\n{shapes}"));
    let found = server.ask("workspace/symbol", json!({ "query": "Area" }));
    let lines: Vec<_> = (found.as_array().unwrap().iter())
        .filter(|s| s["kind"] == 11)
        .map(|s| s["location"]["range"]["start"]["line"].clone())
        .collect();
    assert_eq!(lines, [1]);
    let found = server.at("textDocument/implementation", "shapes.iris", 1, 11);
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");
    assert!(found[0]["uri"]
        .as_str()
        .unwrap()
        .ends_with("parts/square.iris"));
    assert_eq!(found[0]["range"]["start"]["line"], 2);
}
