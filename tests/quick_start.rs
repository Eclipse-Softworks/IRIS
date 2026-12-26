//! `iris run` and the editor's "run without debugging": a program that was
//! built before starts at once, and only when nothing about it has changed.
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const IRIS: &str = env!("CARGO_BIN_EXE_iris");

/// A folder with programs and a home of its own, where the cache is.
struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("iris quick {name} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.0.join(name), text).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(IRIS);
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", self.0.join("home"))
            .env("IRIS_VERBOSE", "1")
            .env_remove("IRIS_NO_CACHE");
        command
    }

    /// Runs `iris args` and tells whether it started a program built before.
    fn run(&self, args: &[&str]) -> (bool, Output) {
        let output = self.command(args).output().unwrap();
        let reused = text(&output.stderr).contains("nothing changed; starting");
        (reused, output)
    }

    fn kept(&self) -> usize {
        let runs = self.0.join("home/.iris/cache/runs");
        std::fs::read_dir(runs).map_or(0, |files| files.flatten().count())
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

/// What was written to stderr, without the lines of `IRIS_VERBOSE`.
fn messages(output: &Output) -> String {
    let all = text(&output.stderr);
    let own = |line: &&str| !line.starts_with("iris: ") && !line.starts_with("iris_codegen: ");
    all.lines().filter(own).collect::<Vec<_>>().join("\n")
}

#[test]
fn an_unchanged_program_is_not_built_again() {
    let project = Project::new("unchanged");
    project.write("part.iris", "pub def part() -> i64 {\n    return 40\n}\n");
    project.write(
        "main.iris",
        "bring \"part.iris\"\n\ndef main() -> i64 {\n    val given = args()\n    \
         println(f\"{part() + len(given)}\")\n    return 3\n}\n",
    );
    let run = |args: &[&str]| {
        let (reused, output) = project.run(args);
        (reused, text(&output.stdout), output.status.code())
    };
    let main = ["run", "main.iris"];
    assert_eq!(run(&main), (false, "41\n".into(), Some(3)));
    assert_eq!(run(&main), (true, "41\n".into(), Some(3)));
    // The arguments go to the program; they are not part of the build.
    let with = ["run", "main.iris", "--", "a", "b"];
    assert_eq!(run(&with), (true, "43\n".into(), Some(3)));

    // A brought file, and one that is now found before it.
    project.write("part.iris", "pub def part() -> i64 {\n    return 50\n}\n");
    assert_eq!(run(&main), (false, "51\n".into(), Some(3)));
    assert_eq!(run(&main), (true, "51\n".into(), Some(3)));

    // Other settings make another program.
    let strict = ["--simd", "run", "main.iris"];
    assert_eq!(run(&strict), (false, "51\n".into(), Some(3)));
    assert_eq!(run(&main), (true, "51\n".into(), Some(3)));

    // Asked not to, it neither reads nor keeps anything.
    let kept = project.kept();
    let without = ["--no-cache", "run", "main.iris"];
    assert_eq!(run(&without), (false, "51\n".into(), Some(3)));
    assert_eq!(project.kept(), kept);

    // A program that does not compile is not the one that did.
    project.write("part.iris", "pub def part() -> i64 {\n    return \"\"\n}\n");
    assert!(!run(&main).0);
    assert_eq!(run(&main).2, Some(1));
}

#[test]
fn a_kept_program_says_the_same_as_a_new_one() {
    let project = Project::new("messages");
    project.write(
        "main.iris",
        "bring \"part.iris\"\n\ndef main() -> i64 {\n    val xs = [1, 2, 3]\n    \
         println(\"before\")\n    return pick(&xs, len(xs))\n}\n",
    );
    project.write(
        "part.iris",
        "pub def pick(xs: &list<i64>, at: i64) -> i64 {\n    return xs[at]\n}\n",
    );
    for args in [
        vec!["run", "main.iris"],
        vec!["--error-format", "json", "run", "main.iris"],
    ] {
        let (first, new) = project.run(&args);
        let (second, kept) = project.run(&args);
        assert_eq!((first, second), (false, true));
        assert!(messages(&new).contains("E0403"), "{}", messages(&new));
        assert!(messages(&new).contains("main.iris"), "{}", messages(&new));
        assert_eq!(messages(&new), messages(&kept));
        assert_eq!(new.stdout, kept.stdout);
        assert_eq!(new.status.code(), kept.status.code());
    }
}

/// A session of `iris dap`, as an editor holds it.
struct Session {
    child: std::process::Child,
    messages: std::sync::mpsc::Receiver<Value>,
    sent: i64,
}

impl Session {
    fn start(project: &Project) -> Self {
        let mut child = project
            .command(&["dap"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let (sender, messages) = std::sync::mpsc::channel();
        std::thread::spawn(move || loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            let size = header.trim().strip_prefix("Content-Length: ");
            let size: usize = size.expect("unframed stdout").parse().unwrap();
            let mut body = vec![0; size + 2];
            reader.read_exact(&mut body).unwrap();
            let _ = sender.send(serde_json::from_slice(&body).unwrap());
        });
        Session {
            child,
            messages,
            sent: 0,
        }
    }

    fn send(&mut self, command: &str, arguments: Value) {
        self.sent += 1;
        let body = json!({
            "seq": self.sent, "type": "request", "command": command, "arguments": arguments
        })
        .to_string();
        let stdin = self.child.stdin.as_mut().unwrap();
        write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    }

    /// Waits for a message that `wanted` accepts.
    fn wait(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        let until = Instant::now() + Duration::from_secs(120);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let message = self.messages.recv_timeout(left);
            let message = message.unwrap_or_else(|_| panic!("no {what}"));
            if wanted(&message) {
                return message;
            }
        }
    }

    fn answer(&mut self, command: &str, arguments: Value) -> Value {
        self.send(command, arguments);
        let sent = self.sent;
        self.wait(command, |m| m["request_seq"] == sent)
    }

    fn launch(&mut self, project: &Project, more: Value) {
        self.answer("initialize", json!({}));
        let mut launch = json!({"program": project.0.join("main.iris"), "noDebug": true});
        for (key, value) in more.as_object().unwrap() {
            launch[key] = value.clone();
        }
        assert_eq!(self.answer("launch", launch)["success"], true);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn output_with(text: &'static str) -> impl Fn(&Value) -> bool {
    move |m| {
        m["body"]["output"]
            .as_str()
            .is_some_and(|out| out.contains(text))
    }
}

#[test]
fn without_debugging_the_output_comes_while_the_program_runs() {
    let project = Project::new("output");
    project.write(
        "main.iris",
        "def main() -> i64 {\n    println(f\"first {args()[1]}\")\n    \
         while !file_exists(\"go\") {\n        sleep_ms(5)\n    }\n    \
         println(\"last\")\n    return 7\n}\n",
    );
    let mut session = Session::start(&project);
    session.launch(&project, json!({"args": ["é"], "cwd": project.0}));
    let set = session.answer(
        "setBreakpoints",
        json!({"source": {"path": project.0.join("main.iris")}, "breakpoints": [{"line": 2}]}),
    );
    assert_eq!(set["body"]["breakpoints"][0]["verified"], false);
    session.answer("configurationDone", json!({}));
    session.wait("first line", output_with("first é"));
    // It goes on only now, so the line above came while it was running.
    project.write("go", "");
    session.wait("last line", output_with("last"));
    let exited = session.wait("exit", |m| m["event"] == "exited");
    assert_eq!(exited["body"]["exitCode"], 7);
    session.wait("end", |m| m["event"] == "terminated");
    assert_eq!(session.answer("disconnect", json!({}))["success"], true);
}

#[test]
fn ending_the_session_ends_the_program() {
    let project = Project::new("end");
    // Writes the time again and again for as long as it runs.
    project.write(
        "main.iris",
        "def main() -> i64 {\n    println(\"ready\")\n    var n = 0\n    while n < 6000 {\n        \
         val _ = file_write_all(\"alive\", to_str(n))\n        n = n + 1\n        sleep_ms(10)\n    }\n    \
         return 0\n}\n",
    );
    let alive = || std::fs::read_to_string(project.0.join("alive")).unwrap_or_default();
    let ends = |how: &str| {
        // One write may be on its way when the program ends.
        std::thread::sleep(Duration::from_millis(300));
        let last = alive();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(alive(), last, "still running after {how}");
    };
    for how in ["terminate", "disconnect"] {
        let mut session = Session::start(&project);
        session.launch(&project, json!({"cwd": project.0}));
        session.answer("configurationDone", json!({}));
        session.wait("start", output_with("ready"));
        assert_eq!(session.answer(how, json!({}))["success"], true);
        if how == "terminate" {
            session.wait("end", |m| m["event"] == "terminated");
        }
        ends(how);
    }

    // An editor that stops `iris run` ends that process only.
    if cfg!(any(windows, target_os = "linux")) {
        let mut run = project
            .command(&["run", "main.iris"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let mut stdout = BufReader::new(run.stdout.take().unwrap());
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        run.kill().unwrap();
        run.wait().unwrap();
        ends("ending `iris run`");
    }
}
