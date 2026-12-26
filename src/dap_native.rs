//! Native debugging behind `iris dap`.
//!
//! The trace debugger in [`crate::debugger`] replays the interpreter. A launch
//! configuration with `"native": true` instead builds the program with DWARF
//! debug information (`iris build -g`) and hands the session to a native DAP
//! adapter -- `gdb -i dap` (GDB 14+) by default, or whatever `IRIS_NATIVE_DAP`
//! names (for example `lldb-dap`). The bridge then relays every message in
//! both directions, so the editor talks to the native debugger through the
//! same `iris` adapter: breakpoints on `.iris` lines, stepping, call stacks
//! with IRIS function names, and scalar function arguments.
//!
//! The client has already completed `initialize` with `iris dap` (and may
//! have sent breakpoints) before `launch` reveals that the session is native,
//! so the bridge replays that state to the native adapter under private
//! sequence numbers and hides the replies.
//!
//! Stepping backwards: hardly any native debugger can run a program in
//! reverse, so the bridge runs it again. A program built for a session numbers
//! its source lines as they begin (`iris_debug_line` in the runtime). Going
//! back asks it for the number of the line before, starts it a second time in
//! another adapter up to that number, and puts that adapter in the place of
//! the first. What the program did outside itself is done twice, and it must
//! do the same again: a program that depends on the time, on a network or on
//! the order of its threads may take another way, which is reported.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Requests the bridge injects use sequence numbers from here up; replies to
/// them are swallowed rather than relayed to the client.
const BRIDGE_SEQ_BASE: i64 = 1_000_000_000;

/// The breakpoint ids of a second adapter begin here, so that none is that of
/// an earlier one; the next adapter's begin as far on again.
const ID_STEP: i64 = 1_000_000;

/// How long an adapter may take to answer, and a program to come back to a
/// line it has been at.
const ANSWER: Duration = Duration::from_secs(20);
const RETURN: Duration = Duration::from_secs(120);

/// How often a condition may be met before the search for the last time ends.
const MOST_STOPS: usize = 2000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Listener {
    /// The client; replies to the bridge's requests go to the bridge.
    Client,
    /// The bridge, for an adapter that takes the program back to a line.
    Bridge,
    Nobody,
}

/// What the bridge and the thread that reads an adapter's messages share.
struct Relay {
    listener: Mutex<Listener>,
    inbox: Sender<Value>,
    /// The adapter can run the program in reverse.
    reverses: AtomicBool,
    /// The bridge can take the program back.
    replays: bool,
    /// How often the program has stopped.
    stops: AtomicU64,
    breakpoints: Mutex<Breakpoints>,
}

#[derive(Default)]
struct Breakpoints {
    /// Added to the ids of this adapter.
    base: i64,
    /// Those set again, with the ids the client knows them by.
    known: HashMap<i64, i64>,
    /// The file of each `setBreakpoints` request that has no answer yet.
    asked: HashMap<i64, String>,
    /// The breakpoints of each file: their ids and the lines they are at.
    placed: HashMap<String, Vec<(i64, Option<i64>)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Breakpoints {
    fn id(&self, id: i64) -> i64 {
        self.known.get(&id).copied().unwrap_or(self.base + id)
    }

    /// Gives the breakpoints in a message the ids the client knows, and notes
    /// where they are.
    fn rename(&mut self, message: &mut Value) {
        let asked = message["request_seq"].as_i64();
        let file = asked.and_then(|seq| self.asked.remove(&seq));
        let body = &mut message["body"];
        if let Some(id) = body.pointer_mut("/breakpoint/id") {
            *id = json!(self.id(id.as_i64().unwrap_or(0)));
        }
        if let Some(hit) = body["hitBreakpointIds"].as_array_mut() {
            for id in hit {
                *id = json!(self.id(id.as_i64().unwrap_or(0)));
            }
        }
        let Some(all) = body["breakpoints"].as_array_mut() else {
            return;
        };
        let mut placed = Vec::new();
        for one in all {
            if let Some(id) = one["id"].as_i64() {
                one["id"] = json!(self.id(id));
            }
            placed.push((one["id"].as_i64().unwrap_or(-1), one["line"].as_i64()));
        }
        if let Some(file) = file {
            self.placed.insert(file, placed);
        }
    }
}

/// A native debug adapter, and the program in it.
struct Adapter {
    child: Child,
    stdin: Option<ChildStdin>,
    relay: Arc<Relay>,
    inbox: Receiver<Value>,
    reader: Option<std::thread::JoinHandle<()>>,
    next_seq: i64,
}

impl Adapter {
    fn spawn(
        command: &[String],
        listener: Listener,
        replays: bool,
        base: i64,
        stop_at: Option<i64>,
    ) -> Result<Self, String> {
        let mut process = Command::new(&command[0]);
        if let Some(line) = stop_at {
            process.env("IRIS_DEBUG_STOP_AT", line.to_string());
        }
        let mut child = process
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                let command = command.join(" ");
                format!("cannot start native debug adapter '{command}': {error}")
            })?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (sender, inbox) = channel();
        let relay = Arc::new(Relay {
            listener: Mutex::new(listener),
            inbox: sender,
            reverses: AtomicBool::new(false),
            replays,
            stops: AtomicU64::new(0),
            breakpoints: Mutex::new(Breakpoints {
                base,
                ..Default::default()
            }),
        });
        let shared = Arc::clone(&relay);
        let reader = std::thread::spawn(move || relay_messages(stdout, &shared));
        Ok(Self {
            child,
            stdin: Some(stdin),
            relay,
            inbox,
            reader: Some(reader),
            next_seq: BRIDGE_SEQ_BASE,
        })
    }

    fn write(&mut self, message: &Value) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("native adapter stdin is closed".into());
        };
        write_frame(stdin, message).map_err(|error| format!("native adapter: {error}"))
    }

    /// Sends a request of the bridge's own. Gives its number.
    fn inject(&mut self, command: &str, mut arguments: Value) -> Result<i64, String> {
        normalize_dap_arguments(command, &mut arguments);
        let seq = self.next_seq;
        self.next_seq += 1;
        self.note_request(seq, command, &arguments);
        self.write(&json!({
            "seq": seq, "type": "request", "command": command, "arguments": arguments
        }))?;
        Ok(seq)
    }

    /// Remembers the file that a `setBreakpoints` request is about.
    fn note_request(&self, seq: i64, command: &str, arguments: &Value) {
        if command == "setBreakpoints" {
            if let Some(file) = arguments.pointer("/source/path").and_then(Value::as_str) {
                let mut breakpoints = lock(&self.relay.breakpoints);
                breakpoints.asked.insert(seq, file.to_owned());
            }
        }
    }

    /// The next message to the bridge that `wanted` takes.
    fn wait(
        &self,
        what: &str,
        limit: Duration,
        wanted: impl Fn(&Value) -> bool,
    ) -> Result<Value, String> {
        let end = Instant::now() + limit;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.inbox.recv_timeout(left) {
                Ok(message) if wanted(&message) => return Ok(message),
                Ok(_) => {}
                Err(_) => return Err(format!("the native debugger gave no {what}")),
            }
        }
    }

    /// Sends a request and waits for what it gives.
    fn ask(&mut self, command: &str, arguments: Value) -> Result<Value, String> {
        let seq = self.inject(command, arguments)?;
        let mut reply = self.wait(&format!("answer to {command}"), ANSWER, |m| {
            m["type"] == "response" && m["request_seq"].as_i64() == Some(seq)
        })?;
        if reply["success"] == true {
            return Ok(reply["body"].take());
        }
        let why = reply.pointer("/body/error/format").and_then(Value::as_str);
        let why = why.or(reply["message"].as_str()).unwrap_or("failed");
        Err(format!("{command}: {why}"))
    }

    fn top_frame(&mut self, thread: &Value) -> Result<Value, String> {
        let mut trace = self.ask("stackTrace", json!({ "threadId": thread, "levels": 1 }))?;
        match trace.pointer_mut("/stackFrames/0") {
            Some(frame) => Ok(frame.take()),
            None => Err("the program has no stack here".into()),
        }
    }

    /// The value of a call of one of the runtime's `iris_debug_*` functions,
    /// made where `thread` is stopped. GDB forgets its frames with each call,
    /// also those that the client has.
    fn call(&mut self, thread: &Value, name: &str, args: &[&str]) -> Result<i64, String> {
        let frame = self.top_frame(thread)?;
        const TYPES: [&str; 3] = ["void", "long long", "long long, long long"];
        let called = format!(
            "((long long (*)({})){name})({})",
            TYPES[args.len()],
            args.join(", ")
        );
        let context = json!({
            "expression": called, "frameId": frame["id"], "context": "watch"
        });
        let value = self.ask("evaluate", context)?;
        let text = value["result"].as_str().unwrap_or_default().trim();
        text.parse()
            .map_err(|_| format!("the program does not say where it is: {text}"))
    }

    /// Waits until the program stops; an error when it ends first.
    fn stop(&mut self) -> Result<Value, String> {
        let over = |m: &Value| m["event"] == "terminated" || m["event"] == "exited";
        let mut event = self.wait("stop", RETURN, |m| m["event"] == "stopped" || over(m))?;
        if over(&event) {
            return Err("the program ended before it came back to that line".into());
        }
        Ok(event["body"].take())
    }

    /// Ends the adapter and its program.
    fn end(&mut self, wait_gracefully: bool) {
        drop(self.stdin.take());
        let end = Instant::now() + Duration::from_secs(10);
        while wait_gracefully && Instant::now() < end {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                _ => break,
            }
        }
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.end(false);
    }
}

/// What the program needs to be started again.
struct Again {
    initialize_args: Value,
    launch_args: Value,
    exe: PathBuf,
    /// The files of the program, by the numbers its lines have.
    files: Vec<PathBuf>,
}

pub(crate) struct NativeBridge {
    adapter: Adapter,
    work_dir: PathBuf,
    is_gdb: bool,
    pending_launch_args: Option<Value>,
    /// None for a program that was running already.
    again: Option<Again>,
    /// How many adapters there have been.
    adapters: i64,
    /// The breakpoints the client has set last, by command and file.
    settings: Vec<(String, Value)>,
    /// How often the program had stopped when the bridge took it back: the
    /// line it is at has begun while that is still so.
    taken_back: Option<u64>,
    /// [`Self::go_back`] has called into the program.
    pub(crate) asked: bool,
}

impl Drop for NativeBridge {
    fn drop(&mut self) {
        self.adapter.end(false);
        let _ = std::fs::remove_dir_all(&self.work_dir);
    }
}

/// Where the program is to go back to.
struct Goal {
    /// The number of the line.
    tick: i64,
    /// `file << 32 | line`; 0 when it is not known.
    line: i64,
    reason: &'static str,
}

impl NativeBridge {
    fn spawn(
        work_dir: PathBuf,
        initialize_args: &Value,
        program: Option<&Path>,
        again: Option<Again>,
    ) -> Result<(Self, String), String> {
        let command = native_adapter_command(program)?;
        let description = command.join(" ");
        let is_gdb = Path::new(&command[0])
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("gdb"));
        let again = again.filter(|_| is_gdb);
        let adapter = Adapter::spawn(&command, Listener::Client, again.is_some(), 0, None)?;
        let mut bridge = Self {
            adapter,
            work_dir,
            is_gdb,
            pending_launch_args: None,
            again,
            adapters: 1,
            settings: Vec::new(),
            taken_back: None,
            asked: false,
        };
        bridge
            .adapter
            .inject("initialize", initialize_args.clone())?;
        Ok((bridge, description))
    }

    /// Build `source_path` with debug info, start the native adapter, replay
    /// the client's `initialize` and recorded configuration, and forward the
    /// `launch` request (keeping its sequence number, so the adapter's reply
    /// reaches the client directly).
    pub(crate) fn start(
        initialize_args: &Value,
        launch_request: &Value,
        recorded: &[(String, Value)],
    ) -> Result<(Self, String), String> {
        let arguments = &launch_request["arguments"];
        let raw_source_path = PathBuf::from(arguments["program"].as_str().unwrap_or_default());
        let source_path = canonicalize_source_path(&raw_source_path);
        let stem = source_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("main")
            .to_owned();

        let work_dir = canonicalize_source_path(&std::env::temp_dir()).join(format!(
            "iris_dap_native_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&work_dir)
            .map_err(|error| format!("cannot create build directory: {error}"))?;
        let exe = work_dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX));
        let built = crate::compile_file_to_module_debug(&source_path)
            .map_err(|error| format!("compile failed: {error}"))
            .and_then(|(module, map)| {
                crate::codegen::build::build_binary_for_session(&module, &map, &exe)
                    .map(|exe| (exe, map))
                    .map_err(|error| format!("native debug build failed: {error}"))
            });
        let (exe, source_map) = built.inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&work_dir);
        })?;

        let files = source_map.files().iter();
        let again = Again {
            initialize_args: initialize_args.clone(),
            launch_args: Value::Null,
            exe: exe.clone(),
            files: files.map(|f| canonicalize_source_path(&f.path)).collect(),
        };
        let (mut bridge, description) =
            Self::spawn(work_dir, initialize_args, Some(&exe), Some(again))?;

        let mut native_args = json!({
            "cwd": arguments["cwd"].as_str().map(str::to_owned).unwrap_or_else(|| {
                source_path
                    .parent()
                    .map(|dir| dir.to_string_lossy().into_owned())
                    .unwrap_or_default()
            }),
        });
        if !bridge.is_gdb {
            native_args["program"] = json!(exe.to_string_lossy());
        }
        if let Some(args) = arguments.get("args") {
            native_args["args"] = args.clone();
        }
        if let Some(again) = &mut bridge.again {
            again.launch_args = native_args.clone();
        }
        if arguments["stopOnEntry"].as_bool().unwrap_or(false) {
            // GDB's spelling; other adapters ignore unknown launch fields.
            native_args["stopAtBeginningOfMainSubprogram"] = json!(true);
            native_args["stopOnEntry"] = json!(true);
        }

        for (command, arguments) in recorded {
            bridge.set(command, arguments.clone())?;
        }

        if bridge.is_gdb {
            // Defer sending `launch` to GDB until `configurationDone` so that
            // any `setBreakpoints` requests sent between `launch` and
            // `configurationDone` execute while GDB is still stopped (with
            // symbols already loaded from the `gdb -i dap <exe>` command line).
            // On GDB 14–15, `launch` immediately runs the inferior rather than
            // deferring to `configurationDone`.
            bridge.pending_launch_args = Some(native_args);
            let response = json!({
                "type": "response",
                "request_seq": launch_request["seq"],
                "success": true,
                "command": "launch",
            });
            let out = std::io::stdout();
            let mut lock = out.lock();
            write_frame(&mut lock, &response).map_err(|error| format!("stdout: {error}"))?;
        } else {
            let mut launch = launch_request.clone();
            launch["arguments"] = native_args;
            bridge.forward(&launch)?;
        }
        Ok((bridge, format!("{} (built {})", description, exe.display())))
    }

    /// Attach a native DAP adapter (`gdb -i dap` / `lldb-dap`) to an already-running process.
    pub(crate) fn attach(
        initialize_args: &Value,
        attach_request: &Value,
        recorded: &[(String, Value)],
    ) -> Result<(Self, String), String> {
        let arguments = &attach_request["arguments"];
        let mut native_args = json!({});
        if let Some(raw_pid) = arguments.get("processId").or_else(|| arguments.get("pid")) {
            let pid = raw_pid
                .as_u64()
                .or_else(|| raw_pid.as_str().and_then(|s| s.trim().parse::<u64>().ok()));
            if let Some(pid) = pid {
                native_args["pid"] = json!(pid);
            } else {
                native_args["pid"] = raw_pid.clone();
            }
        }
        if let Some(target) = arguments.get("target") {
            native_args["target"] = target.clone();
        }
        if native_args.get("pid").is_none() && native_args.get("target").is_none() {
            return Err(
                "native attach requires 'processId' / 'pid' (integer) or 'target' (e.g. 'localhost:3333')"
                    .into(),
            );
        }
        if let Some(program) = arguments.get("program") {
            native_args["program"] = program.clone();
        }
        if let Some(cwd) = arguments.get("cwd") {
            native_args["cwd"] = cwd.clone();
        }

        let work_dir = canonicalize_source_path(&std::env::temp_dir()).join(format!(
            "iris_dap_native_attach_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::create_dir_all(&work_dir);

        let attach_program = arguments["program"].as_str().map(Path::new);
        let (mut bridge, description) =
            Self::spawn(work_dir, initialize_args, attach_program, None)?;

        let mut attach = attach_request.clone();
        attach["arguments"] = native_args;
        bridge.forward(&attach)?;

        for (command, arguments) in recorded {
            bridge.set(command, arguments.clone())?;
        }
        Ok((bridge, format!("{description} (attach)")))
    }

    /// Whether the native adapter runs programs in reverse itself.
    pub(crate) fn supports_step_back(&self) -> bool {
        self.adapter.relay.reverses.load(Ordering::Relaxed)
    }

    /// Whether [`Self::go_back`] can take the program back.
    pub(crate) fn can_go_back(&self) -> bool {
        self.again.is_some()
    }

    /// Relay a client message, normalizing breakpoint source paths to match DWARF `!DIFile`.
    pub(crate) fn forward(&mut self, message: &Value) -> Result<(), String> {
        let command = match message["type"].as_str() {
            Some("request") => message["command"].as_str().unwrap_or_default(),
            _ => "",
        };
        if command == "configurationDone" {
            if let Some(launch_args) = self.pending_launch_args.take() {
                self.adapter.inject("launch", launch_args)?;
            }
        }
        if !command.ends_with("Breakpoints") {
            return self.adapter.write(message);
        }
        let mut message = message.clone();
        normalize_dap_arguments(command, &mut message["arguments"]);
        let seq = message["seq"].as_i64().unwrap_or(0);
        self.adapter
            .note_request(seq, command, &message["arguments"]);
        self.remember(command, &message["arguments"]);
        self.adapter.write(&message)
    }

    /// Sends a setting that the client made before there was an adapter.
    fn set(&mut self, command: &str, mut arguments: Value) -> Result<(), String> {
        normalize_dap_arguments(command, &mut arguments);
        self.remember(command, &arguments);
        self.adapter.inject(command, arguments).map(|_| ())
    }

    /// Keeps the breakpoints of a file, in the place of those it had.
    fn remember(&mut self, command: &str, arguments: &Value) {
        let file = |of: &Value| of.pointer("/source/path").cloned();
        self.settings
            .retain(|(c, a)| c != command || file(a) != file(arguments));
        self.settings.push((command.to_owned(), arguments.clone()));
    }

    /// Takes the stopped program back to the line before (`stepBack`), or to
    /// the breakpoint before (`reverseContinue`), which is the program's first
    /// line when there is none. Gives the body of the `stopped` event, and
    /// what the user should know about it.
    pub(crate) fn go_back(
        &mut self,
        command: &str,
        arguments: &Value,
    ) -> Result<(Value, Option<String>), String> {
        let relay = Arc::clone(&self.adapter.relay);
        // GDB says that the program goes on and stops for each call into it.
        *lock(&relay.listener) = Listener::Bridge;
        let begun = self.taken_back == Some(relay.stops.load(Ordering::SeqCst));
        let gone = self.find_and_go(command, arguments, begun);
        if Arc::ptr_eq(&relay, &self.adapter.relay) {
            // It is where it was. The client gets what else came meanwhile.
            let mut listener = lock(&relay.listener);
            while let Ok(message) = self.adapter.inbox.try_recv() {
                let of_calls = ["stopped", "continued"].map(Value::from);
                if message["type"] == "event" && !of_calls.contains(&message["event"]) {
                    let _ = write_frame(&mut std::io::stdout().lock(), &message);
                }
            }
            *listener = Listener::Client;
            if begun {
                self.taken_back = Some(relay.stops.load(Ordering::SeqCst));
            }
        }
        gone
    }

    fn find_and_go(
        &mut self,
        command: &str,
        arguments: &Value,
        begun: bool,
    ) -> Result<(Value, Option<String>), String> {
        let thread = match &arguments["threadId"] {
            Value::Null => json!(1),
            given => given.clone(),
        };
        self.asked = false;
        self.adapter.top_frame(&thread)?;
        self.asked = true;
        let begun_text = if begun { "1" } else { "0" };
        let before = ["(long long)$sp", begun_text];
        let tick = self.adapter.call(&thread, "iris_debug_back", &before)?;
        if tick < 0 {
            return Err("only the first thread of a program can go backwards".into());
        }
        let stay =
            |thread| json!({ "reason": "entry", "threadId": thread, "allThreadsStopped": true });
        if tick == 0 {
            return Ok((stay(thread), None));
        }
        let goal = match command {
            "stepBack" => Goal {
                tick,
                line: self.adapter.call(&thread, "iris_debug_found", &[])?,
                reason: "step",
            },
            _ => self.breakpoint_before(&thread, begun)?,
        };

        // The adapter that the client has stays until the other one is there.
        let mut adapter = self.start_again(goal.tick, &[])?;
        let stopped = adapter.stop()?;
        let thread = stopped["threadId"].clone();
        // Out of the runtime, into the line that called it.
        let mut frame = adapter.top_frame(&thread)?;
        for _ in 0..3 {
            let name = frame["name"].as_str().unwrap_or_default();
            if !name.starts_with("iris_debug_") {
                break;
            }
            adapter.ask("stepOut", json!({ "threadId": thread }))?;
            adapter.stop()?;
            frame = adapter.top_frame(&thread)?;
        }
        let here = frame["line"].as_i64() == Some(goal.line & 0xffff_ffff);
        let note = (goal.line != 0 && !here).then(|| {
            "The program took another way this time: it depends on something outside it, \
             such as the time or the order of its threads."
                .to_owned()
        });

        adapter.ask("setFunctionBreakpoints", json!({ "breakpoints": [] }))?;
        for (command, arguments) in &self.settings {
            let set = adapter.ask(command, arguments.clone());
            let Some(file) = arguments.pointer("/source/path").and_then(Value::as_str) else {
                continue;
            };
            // The client goes on with the ids it has been told.
            let told = lock(&self.adapter.relay.breakpoints)
                .placed
                .get(file)
                .cloned();
            let mut breakpoints = lock(&adapter.relay.breakpoints);
            let base = breakpoints.base;
            let mut placed = breakpoints.placed.get(file).cloned().unwrap_or_default();
            if set.is_ok() {
                for (new, old) in placed.iter_mut().zip(told.unwrap_or_default()) {
                    breakpoints.known.insert(new.0 - base, old.0);
                    new.0 = old.0;
                }
            }
            breakpoints.placed.insert(file.to_owned(), placed);
        }
        while adapter.inbox.try_recv().is_ok() {}
        *lock(&self.adapter.relay.listener) = Listener::Nobody;
        *lock(&adapter.relay.listener) = Listener::Client;
        self.taken_back = Some(adapter.relay.stops.load(Ordering::SeqCst));
        self.adapter = adapter;
        let mut event = stay(thread);
        event["reason"] = json!(goal.reason);
        Ok((event, note))
    }

    /// Starts the program again in a new adapter, to stop when the line with
    /// number `tick` begins, or at one of `breakpoints` before that.
    fn start_again(&mut self, tick: i64, breakpoints: &[Value]) -> Result<Adapter, String> {
        let again = self
            .again
            .as_ref()
            .ok_or("the program cannot be started again")?;
        let command = native_adapter_command(Some(&again.exe))?;
        let base = self.adapters * ID_STEP;
        self.adapters += 1;
        let mut adapter = Adapter::spawn(&command, Listener::Bridge, true, base, Some(tick))?;
        adapter.ask("initialize", again.initialize_args.clone())?;
        let stop = json!({ "breakpoints": [{ "name": "iris_debug_stop" }] });
        adapter.ask("setFunctionBreakpoints", stop)?;
        for arguments in breakpoints {
            adapter.ask("setBreakpoints", arguments.clone())?;
        }
        adapter.inject("launch", again.launch_args.clone())?;
        adapter.inject("configurationDone", json!({}))?;
        Ok(adapter)
    }

    /// The last time that a breakpoint was reached before now, or the first
    /// line of the program.
    fn breakpoint_before(&mut self, thread: &Value, begun: bool) -> Result<Goal, String> {
        let begun_text = if begun { "1" } else { "0" };
        let files = self.again.as_ref().map(|again| again.files.clone());
        let files = files.unwrap_or_default();
        let placed = lock(&self.adapter.relay.breakpoints).placed.clone();
        let mut best = Goal {
            tick: 1,
            line: 0,
            reason: "entry",
        };
        let mut conditional = Vec::new();
        for (command, arguments) in &self.settings {
            let path = arguments.pointer("/source/path").and_then(Value::as_str);
            let (Some(path), "setBreakpoints") = (path, command.as_str()) else {
                continue;
            };
            let Some(file) = files.iter().position(|f| f.as_path() == Path::new(path)) else {
                continue;
            };
            let set = arguments["breakpoints"].as_array();
            let mut with_condition = Vec::new();
            for (i, one) in set.into_iter().flatten().enumerate() {
                if one["logMessage"].is_string() {
                    continue;
                }
                let at = placed.get(path).and_then(|all| all.get(i)?.1);
                let Some(at) = at.or(one["line"].as_i64()) else {
                    continue;
                };
                let line = (file as i64) << 32 | at;
                let last = [&*line.to_string(), begun_text];
                let tick = self.adapter.call(thread, "iris_debug_last", &last)?;
                let when = |name: &str| one[name].as_str().is_some_and(|c| !c.is_empty());
                if tick > 0 && (when("condition") || when("hitCondition")) {
                    with_condition.push(one.clone());
                } else if tick >= best.tick {
                    best = Goal {
                        tick,
                        line,
                        reason: "breakpoint",
                    };
                }
            }
            if !with_condition.is_empty() {
                let mut arguments = arguments.clone();
                arguments["breakpoints"] = json!(with_condition);
                conditional.push(arguments);
            }
        }
        // Whether a condition held can only be asked while the program is
        // there: run it once more with those breakpoints.
        let now = self.adapter.call(thread, "iris_debug_count", &[])? - i64::from(begun);
        if conditional.is_empty() || now <= best.tick {
            return Ok(best);
        }
        let mut adapter = self.start_again(now, &conditional)?;
        for _ in 0..MOST_STOPS {
            let stopped = adapter.stop()?;
            let thread = &stopped["threadId"];
            let frame = adapter.top_frame(thread)?;
            if frame["name"] == "iris_debug_stop" {
                return Ok(best);
            }
            // The line begins once the breakpoint is behind.
            let tick = adapter.call(thread, "iris_debug_count", &[])? + 1;
            if tick >= best.tick {
                best = Goal {
                    tick,
                    line: 0,
                    reason: "breakpoint",
                };
            }
            adapter.ask("continue", json!({ "threadId": thread }))?;
        }
        Err(format!(
            "a breakpoint's condition was met more than {MOST_STOPS} times before this"
        ))
    }

    /// After forwarding `disconnect`: wait for the adapter to finish its
    /// replies, then clean up.
    pub(crate) fn finish(mut self) {
        self.adapter.end(true);
    }
}

/// Canonicalize a source path and strip Windows `\\?\` verbatim prefixes so
/// paths sent in DAP `setBreakpoints` requests match DWARF `!DIFile` entries
/// produced by `compile_file_to_module_debug` (including on Windows runners
/// where `TEMP` uses 8.3 short names such as `RUNNER~1`).
fn canonicalize_source_path(path: &Path) -> PathBuf {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let s = canonical.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            if !stripped.starts_with(r"UNC\") {
                return PathBuf::from(stripped);
            }
        }
    }
    canonical
}

fn normalize_dap_arguments(command: &str, arguments: &mut Value) {
    if command == "setBreakpoints" {
        if let Some(path_str) = arguments
            .pointer("/source/path")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let canonical = canonicalize_source_path(Path::new(&path_str));
            arguments["source"]["path"] = json!(canonical.to_string_lossy());
        }
    }
}

/// Probe the active native debug adapter for diagnostics such as `iris doctor`.
///
/// Returns a human-readable adapter/version summary on success, or an error
/// description paired with an actionable remediation hint when unavailable.
pub(crate) fn probe_native_debugger() -> Result<String, (String, &'static str)> {
    match native_adapter_command(None) {
        Ok(cmd) => {
            let desc = cmd.join(" ");
            let version = Command::new(&cmd[0])
                .arg("--version")
                .output()
                .ok()
                .and_then(|out| {
                    let text = if out.stdout.is_empty() {
                        out.stderr
                    } else {
                        out.stdout
                    };
                    String::from_utf8_lossy(&text)
                        .lines()
                        .next()
                        .map(|line| line.trim().to_string())
                        .filter(|line| !line.is_empty())
                });
            Ok(match version {
                Some(v) => format!("{v} ({desc})"),
                None => desc,
            })
        }
        Err(msg) => {
            let hint = if msg.contains("Python DLL") {
                "install GDB 14+ (MSYS2: `pacman -S mingw-w64-ucrt-x86_64-gdb`) or add LLDB's Python directory to PATH"
            } else {
                "install gdb (MSYS2: `pacman -S mingw-w64-ucrt-x86_64-gdb`) to debug native programs from VS Code"
            };
            Err((msg, hint))
        }
    }
}

/// Split quoted arguments without treating Windows path separators as escapes.
/// Commands are passed directly to Command::new and never evaluated by a shell.
fn adapter_args(command: &str) -> Result<Vec<String>, String> {
    let command = command.trim();
    if Path::new(command).is_file() {
        return Ok(vec![command.to_owned()]);
    }
    let mut args = Vec::new();
    let mut arg = String::new();
    let mut quoted = false;
    for ch in command.chars() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch.is_whitespace() && !quoted {
            if !arg.is_empty() {
                args.push(std::mem::take(&mut arg));
            }
        } else {
            arg.push(ch);
        }
    }
    if quoted {
        return Err("unclosed quote in IRIS_NATIVE_DAP (iris.debug.nativeAdapter)".into());
    }
    if !arg.is_empty() {
        args.push(arg);
    }
    Ok(args)
}

/// Use IRIS_NATIVE_DAP if configured, then GDB or LLDB.
///
/// When `program` is provided and GDB is selected, the executable path is
/// passed on the GDB command line (`gdb -i dap <exe>`) so GDB loads the symbol
/// table immediately at startup. Without this, GDB 14–15 rejects
/// `setBreakpoints` requests sent between `launch` and `configurationDone`
/// (`No symbol table is loaded. Use the "file" command.`) because `launch` in
/// `gdb/dap/launch.py` is a `DeferredRequest` that defers `file_command` until
/// `configurationDone`.
fn native_adapter_command(program: Option<&Path>) -> Result<Vec<String>, String> {
    if let Ok(command) = std::env::var("IRIS_NATIVE_DAP") {
        let mut parts = adapter_args(&command)?;
        if !parts.is_empty() {
            if Path::new(&parts[0])
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("gdb"))
            {
                if !parts
                    .iter()
                    .any(|arg| arg == "dap" || arg == "--interpreter=dap" || arg == "-i=dap")
                {
                    parts.extend(["-i".into(), "dap".into()]);
                }
                if let Some(exe) = program {
                    parts.push(exe.to_string_lossy().into_owned());
                }
            }
            return Ok(parts);
        }
    }
    let mut gdb_candidates = vec![PathBuf::from("gdb")];
    if cfg!(windows) {
        gdb_candidates.push(PathBuf::from(r"C:\msys64\ucrt64\bin\gdb.exe"));
        gdb_candidates.push(PathBuf::from(r"C:\msys64\mingw64\bin\gdb.exe"));
    }
    for gdb in gdb_candidates {
        if gdb_supports_dap(&gdb) {
            let mut cmd = vec![
                gdb.to_string_lossy().into_owned(),
                "-i".into(),
                "dap".into(),
            ];
            if let Some(exe) = program {
                cmd.push(exe.to_string_lossy().into_owned());
            }
            return Ok(cmd);
        }
    }
    let mut lldb_candidates: Vec<PathBuf> = vec![
        PathBuf::from("lldb-dap"),
        PathBuf::from("lldb-dap-23"),
        PathBuf::from("lldb-vscode"),
    ];
    if cfg!(windows) {
        lldb_candidates.push(PathBuf::from(r"C:\llvm-23.1.1\bin\lldb-dap.exe"));
        lldb_candidates.push(PathBuf::from(r"C:\Program Files\LLVM\bin\lldb-dap.exe"));
        lldb_candidates.push(PathBuf::from(r"C:\msys64\ucrt64\bin\lldb-dap.exe"));
    } else {
        lldb_candidates.push(PathBuf::from("/usr/lib/llvm-23/bin/lldb-dap"));
    }
    let mut lldb_dll_missing = false;
    for lldb in lldb_candidates {
        if let Ok(output) = Command::new(&lldb)
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            if output.success() {
                return Ok(vec![lldb.to_string_lossy().into_owned()]);
            }
            // On Windows, LLVM LLDB builds linked against Python exit with
            // STATUS_DLL_NOT_FOUND (0xC0000135 / -1073741515) if Python is absent.
            if cfg!(windows) && output.code() == Some(-1073741515) {
                lldb_dll_missing = true;
            }
        }
    }
    if lldb_dll_missing {
        return Err("no usable native DAP adapter found: lldb-dap failed to start because its Python DLL was not found on PATH; install GDB 14+ (recommended on Windows) or add LLDB's Python directory to PATH".into());
    }
    Err("no native DAP adapter found: install GDB 14 or newer, or set IRIS_NATIVE_DAP (for example to 'lldb-dap')".into())
}

/// GDB gained `-i dap` in version 14.
fn gdb_supports_dap(gdb: &Path) -> bool {
    let Ok(output) = Command::new(gdb).arg("--version").output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .next()
        .and_then(|line| line.split_whitespace().last())
        .and_then(|version| version.split('.').next())
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 14)
}

pub(crate) fn write_frame(writer: &mut impl Write, message: &Value) -> std::io::Result<()> {
    let text = serde_json::to_string(message).unwrap_or_default();
    let frame = format!("Content-Length: {}\r\n\r\n{}", text.len(), text);
    writer.write_all(frame.as_bytes())?;
    writer.flush()
}

fn read_frame(reader: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header
            .to_ascii_lowercase()
            .strip_prefix("content-length:")
            .map(str::trim)
        {
            length = value.parse::<usize>().ok();
        }
    }
    let mut body = vec![0u8; length?];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// Copy the adapter's messages to our stdout, minus replies to injected
/// requests and its own `initialized` event (the client already received
/// ours and must not configure the session twice).
fn relay_messages(stdout: impl Read, relay: &Relay) {
    let mut reader = BufReader::new(stdout);
    while let Some(mut message) = read_frame(&mut reader) {
        lock(&relay.breakpoints).rename(&mut message);
        if message["event"] == "stopped" {
            relay.stops.fetch_add(1, Ordering::SeqCst);
        }
        show_iris_names(&mut message);
        let own = message["type"] == "response"
            && message["request_seq"].as_i64().unwrap_or(0) >= BRIDGE_SEQ_BASE;
        // Held while the message is written, so that nothing more comes to the
        // client from an adapter that has been replaced.
        let listener = lock(&relay.listener);
        match *listener {
            Listener::Nobody => continue,
            Listener::Bridge => {
                let _ = relay.inbox.send(message);
                continue;
            }
            Listener::Client => {}
        }
        if own {
            if message["command"] == "initialize" && message["success"] == true {
                let reverses = message["body"]["supportsStepBack"] == true;
                relay.reverses.store(reverses, Ordering::Relaxed);
                message = json!({
                    "seq": message["seq"],
                    "type": "event",
                    "event": "capabilities",
                    "body": {
                        "capabilities": {
                            "supportsStepBack": reverses || relay.replays,
                        }
                    }
                });
            } else {
                let _ = relay.inbox.send(message);
                continue;
            }
        }
        if message["type"] == "event" && message["event"] == "initialized" {
            continue;
        }
        if message["type"] == "response"
            && message["command"] == "configurationDone"
            && message["message"] == "notStopped"
        {
            message["success"] = Value::Bool(true);
            if let Some(obj) = message.as_object_mut() {
                obj.remove("message");
            }
        }
        let out = std::io::stdout();
        let mut lock = out.lock();
        if write_frame(&mut lock, &message).is_err() {
            return;
        }
    }
}

/// Stack frames as the programmer named the functions: native code calls an
/// IRIS function `iris.<name>` (so it cannot collide with a C symbol), which
/// the debugger would otherwise show.
fn show_iris_names(message: &mut serde_json::Value) {
    let prefix = crate::codegen::llvm_ir::USER_SYMBOL_PREFIX;
    if let Some(frames) = message
        .get_mut("body")
        .and_then(|b| b.get_mut("stackFrames"))
        .and_then(|f| f.as_array_mut())
    {
        for frame in frames {
            if let Some(name) = frame.get("name").and_then(|n| n.as_str()).map(String::from) {
                if let Some(short) = name.strip_prefix(prefix) {
                    frame["name"] = serde_json::Value::String(short.to_string());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn quoted_adapter_paths_preserve_windows_separators() {
        assert_eq!(
            super::adapter_args(r#""C:\Program Files\GDB\gdb.exe" -i dap"#).unwrap(),
            [r"C:\Program Files\GDB\gdb.exe", "-i", "dap"]
        );
        assert!(super::adapter_args("\"unterminated").is_err());
    }
}
