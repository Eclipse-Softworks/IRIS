//! Drive the real stdio adapter, including stdout framing and restart.
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Project(PathBuf);

impl Project {
    fn new(name: &str, program: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("iris trace {name} {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.iris"), program).unwrap();
        Self(dir)
    }

    fn run(&self, requests: &[(&str, Value)]) -> Vec<Value> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_iris"))
            .arg("dap")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        for (index, (command, args)) in requests.iter().enumerate() {
            let mut args = args.clone();
            if *command == "launch" {
                args["program"] = json!(self.0.join("main.iris"));
            }
            let body =
                json!({"seq":index+1, "type":"request", "command":command, "arguments":args})
                    .to_string();
            write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        }
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let mut rest = std::str::from_utf8(&output.stdout).unwrap();
        let mut messages = Vec::new();
        while !rest.is_empty() {
            let (header, data) = rest.split_once("\r\n\r\n").unwrap();
            let size: usize = header
                .strip_prefix("Content-Length: ")
                .expect("unframed stdout")
                .parse()
                .unwrap();
            let (body, next) = data.split_at(size);
            let msg: Value = serde_json::from_str(body).unwrap();
            assert_eq!(msg["seq"], messages.len() + 1);
            messages.push(msg);
            rest = next;
        }
        assert_eq!(
            messages.iter().filter(|m| m["type"] == "response").count(),
            requests.len()
        );
        messages
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stops(messages: &[Value]) -> Vec<(&str, u64)> {
    messages
        .iter()
        .filter(|m| m["event"] == "stopped")
        .map(|m| {
            (
                m["body"]["reason"].as_str().unwrap(),
                m["body"]["line"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn first_line_locals_output_reverse_restart_and_exit() {
    let project = Project::new(
        "locals",
        "def main() -> i64 {\n  var x = 41;\n  print(x);\n  x = x + 1;\n  print(x);\n  0\n}\n",
    );
    let messages = project.run(&[
        ("initialize", json!({})),
        ("launch", json!({})),
        ("setBreakpoints", json!({"source":{"path":project.0.join("main.iris")},"breakpoints":[{"line":2,"hitCondition":"1"},{"line":3,"condition":"x == 41"},{"line":5,"logMessage":"x={x}"}]})),
        ("setBreakpoints", json!({"source":{"path":project.0.join("other.iris")},"breakpoints":[{"line":4}]})),
        ("configurationDone", json!({})),
        ("continue", json!({})),
        ("variables", json!({"variablesReference":1})),
        ("next", json!({})),
        ("stepBack", json!({})),
        ("restart", json!({})),
        ("continue", json!({})),
        ("continue", json!({})),
        ("disconnect", json!({})),
    ]);
    assert_eq!(
        stops(&messages),
        [
            ("breakpoint", 2),
            ("breakpoint", 3),
            ("step", 4),
            ("step", 3),
            ("breakpoint", 2),
            ("breakpoint", 3)
        ],
        "{messages:#?}"
    );
    let variables = &messages
        .iter()
        .find(|m| m["command"] == "variables")
        .unwrap()["body"]["variables"];
    assert_eq!(variables[0]["name"], "x");
    assert_eq!(variables[0]["value"], "41");
    let stdout: String = messages
        .iter()
        .filter(|m| m["body"]["category"] == "stdout")
        .map(|m| m["body"]["output"].as_str().unwrap())
        .collect();
    assert_eq!(stdout, "41\n41\n42\n");
    assert!(messages.iter().any(|m| m["body"]["output"] == "x=42\n"));
    assert!(messages
        .iter()
        .any(|m| m["event"] == "exited" && m["body"]["exitCode"] == 0));
}

#[test]
fn imported_breakpoint_and_caller_watch() {
    let project = Project::new("imports", "bring \"helper.iris\"\ndef main() -> i64 {\n  val x = 40;\n  val result = inc(x);\n  result - 41\n}\n");
    let helper = project.0.join("helper.iris");
    std::fs::write(
        &helper,
        "pub def inc(n: i64) -> i64 {\n  val x = n + 1;\n  x\n}\n",
    )
    .unwrap();
    let messages = project.run(&[
        ("initialize", json!({})),
        ("launch", json!({})),
        (
            "setBreakpoints",
            json!({"source":{"path":helper},"breakpoints":[{"line":3}]}),
        ),
        ("configurationDone", json!({})),
        ("stackTrace", json!({"threadId":1})),
        ("evaluate", json!({"frameId":1,"expression":"x"})),
        ("evaluate", json!({"frameId":0,"expression":"x"})),
        ("stepOut", json!({})),
        ("continue", json!({})),
    ]);
    assert_eq!(
        stops(&messages),
        [("breakpoint", 3), ("step", 5)],
        "{messages:#?}"
    );
    let stack = &messages
        .iter()
        .find(|m| m["command"] == "stackTrace")
        .unwrap()["body"]["stackFrames"];
    assert_eq!(stack[0]["source"]["name"], "helper.iris");
    assert_eq!(stack[1]["source"]["name"], "main.iris");
    let values: Vec<_> = messages
        .iter()
        .filter(|m| m["command"] == "evaluate")
        .map(|m| m["body"]["result"].as_str().unwrap())
        .collect();
    assert_eq!(values, ["40", "41"]);
}

#[test]
fn exception_filter_and_debug_test_result() {
    let project = Project::new("failure", "def test_panic() -> i64 {\n  panic(\"oops\")\n}\ndef test_false() -> bool { false }\ndef main() -> i64 { 0 }\n");
    for enabled in [true, false] {
        let messages = project.run(&[
            ("initialize", json!({})),
            ("launch", json!({"entryFunction":"test_panic"})),
            (
                "setExceptionBreakpoints",
                json!({"filters": if enabled { vec!["all"] } else { vec![] }}),
            ),
            ("setBreakpoints", json!({"breakpoints":[]})),
            ("configurationDone", json!({})),
            ("exceptionInfo", json!({})),
            ("continue", json!({})),
        ]);
        assert_eq!(
            stops(&messages),
            if enabled {
                vec![("exception", 2)]
            } else {
                vec![]
            },
            "{messages:#?}"
        );
        assert!(messages.iter().any(|m| m["body"]["category"] == "stderr"
            && m["body"]["output"].as_str().unwrap().contains("oops")));
        assert!(messages
            .iter()
            .any(|m| m["event"] == "exited" && m["body"]["exitCode"] == 101));
        assert_eq!(
            messages
                .iter()
                .filter(|m| m["event"] == "terminated")
                .count(),
            1
        );
    }
    let messages = project.run(&[
        ("launch", json!({"entryFunction":"test_false"})),
        ("configurationDone", json!({})),
    ]);
    assert!(
        messages
            .iter()
            .any(|m| m["event"] == "exited" && m["body"]["exitCode"] == 1),
        "{messages:#?}"
    );
}

/// The debugger showed where in the list the loop was, under a name of the compiler's own, and not
/// the element.
#[test]
fn a_loop_over_a_list_shows_its_element() {
    let program = "def main() -> i64 {\n    var sum = 0\n    for metres in [40, 20] {\n        val half = if metres > 30 { metres } else { 1 }\n        sum = sum + half\n    }\n    0\n}\n";
    let project = Project::new("loop", program);
    let source = json!({ "path": project.0.join("main.iris") });
    let messages = project.run(&[
        ("initialize", json!({})),
        ("launch", json!({})),
        (
            "setBreakpoints",
            json!({ "source": source, "breakpoints": [{ "line": 5 }] }),
        ),
        ("configurationDone", json!({})),
        ("variables", json!({ "variablesReference": 1 })),
        ("disconnect", json!({})),
    ]);
    let shown = messages
        .iter()
        .find(|m| m["command"] == "variables")
        .unwrap();
    let mut names: Vec<_> = (shown["body"]["variables"].as_array().unwrap().iter())
        .map(|v| {
            format!(
                "{} = {}",
                v["name"].as_str().unwrap(),
                v["value"].as_str().unwrap()
            )
        })
        .collect();
    names.sort();
    assert_eq!(names, ["half = 40", "metres = 40", "sum = 0"]);
}
