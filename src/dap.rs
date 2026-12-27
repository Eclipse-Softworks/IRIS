//! Debug Adapter Protocol (DAP) server for IRIS.
//!
//! [`run_dap_server`] implements the DAP JSON-RPC protocol over stdin/stdout,
//! allowing any DAP-compatible editor (VSCode, Neovim with nvim-dap, etc.) to
//! debug IRIS programs interactively.
//!
//! The server uses [`crate::debugger::DebugSession`] for trace-based debugging
//! with source-level breakpoints.
//!
//! ## Supported DAP capabilities
//!
//! - Breakpoints with conditions, hit counts, and log messages
//! - Step forward / backward (time-travel)
//! - Step over, step into, step out
//! - Watch expressions and hover evaluation
//! - Variable inspection and mutation (`setVariable`)
//! - Debug-console completions
//! - Exception breakpoint filters
//! - Stop-on-entry
//! - Loaded-sources request
//! - Running without debugging (`"noDebug": true`, see [`crate::dap_run`])

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::debugger::{BreakpointInfo, DebugSession};

/// Runs the DAP server, reading JSON-RPC messages from stdin and writing
/// responses/events to stdout. Blocks until the client sends `disconnect`.
///
/// Use `iris dap` to start this server; configure your editor to use
/// `iris dap` as the debug adapter command with adapter type `"iris"`.
pub fn run_dap_server() -> std::io::Result<()> {
    // Do not lock stdout for the lifetime of the server: `NativeBridge` relays
    // adapter messages to stdout from a background thread, and locking stdout
    // permanently across blocking stdin reads deadlocks native DAP sessions.
    run_dap_server_with_io(std::io::stdin().lock(), std::io::stdout())
}

/// Runs the DAP server over arbitrary [`Read`] / [`Write`] streams.
pub fn run_dap_server_with_io<R: Read, W: Write>(reader: R, writer: W) -> std::io::Result<()> {
    let mut reader = std::io::BufReader::new(reader);
    let writer = std::cell::RefCell::new(writer);
    let mut session = DebugSession::new();
    let mut seq = 1i64;
    let mut source_path = String::new();
    let mut playback = Playback::default();
    let mut stop_on_entry = false;
    // Native sessions (`"native": true` in the launch configuration) are
    // relayed to a native DAP adapter; see `crate::dap_native`.
    let mut initialize_args = serde_json::Value::Null;
    let mut recorded_config: Vec<(String, serde_json::Value)> = Vec::new();
    let mut native: Option<crate::dap_native::NativeBridge> = None;
    // The arguments of a launch that only runs the program, and the run.
    let mut run_only: Option<Value> = None;
    let mut run: Option<crate::dap_run::ProgramRun> = None;

    loop {
        // Read Content-Length header.
        let mut content_length: usize = 0;
        loop {
            let mut byte = [0u8];
            let mut chars = String::new();
            loop {
                match reader.read_exact(&mut byte) {
                    Ok(()) => {}
                    // A closed stdin ends the session. Propagating the EOF made
                    // `main` print an error and exit 1, which a debug adapter
                    // client reads as a crash. Same defect as the LSP server had
                    // -- see known-issues #58.
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        if let Some(bridge) = native.take() {
                            bridge.finish();
                        }
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
                if byte[0] == b'\r' {
                    continue;
                }
                if byte[0] == b'\n' {
                    break;
                }
                chars.push(byte[0] as char);
            }
            if chars.is_empty() {
                break;
            }
            if chars.to_lowercase().starts_with("content-length:") {
                let val = chars["content-length:".len()..].trim();
                content_length = val.parse().unwrap_or(0);
            }
        }
        if content_length == 0 {
            continue;
        }

        let mut body = vec![0u8; content_length];
        match reader.read_exact(&mut body) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                if let Some(bridge) = native.take() {
                    bridge.finish();
                }
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        let body_str = String::from_utf8_lossy(&body);

        let msg: serde_json::Value = match serde_json::from_str(&body_str) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let request_seq = msg["seq"].as_i64().unwrap_or(0);
        let command = msg["command"].as_str().unwrap_or("");
        let arguments = msg
            .get("arguments")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        let send = |body: serde_json::Value| -> std::io::Result<()> {
            let mut w = writer.borrow_mut();
            crate::dap_native::write_frame(&mut *w, &body)
        };

        if let Some(bridge) = native.as_mut() {
            match command {
                // IRIS's exception filter ("all" panics) has no native
                // equivalent; acknowledge it rather than fail the request.
                "setExceptionBreakpoints" => {
                    send(serde_json::json!({
                        "seq": seq, "type": "response", "request_seq": request_seq,
                        "success": true, "command": command, "body": {}
                    }))?;
                    seq += 1;
                }
                "stepBack" | "reverseContinue"
                    if !bridge.supports_step_back() && bridge.can_go_back() =>
                {
                    let gone = bridge.go_back(command, &arguments);
                    let message = gone.as_ref().err();
                    send(serde_json::json!({
                        "seq": seq, "type": "response", "request_seq": request_seq,
                        "success": gone.is_ok(), "command": command, "message": message
                    }))?;
                    seq += 1;
                    let (stopped, note) = match gone {
                        Ok(gone) => gone,
                        // It stayed, but the frames that the client has are void.
                        Err(_) if bridge.asked => {
                            let thread = arguments["threadId"].as_i64().unwrap_or(1);
                            let here = serde_json::json!({
                                "reason": "pause", "threadId": thread, "allThreadsStopped": true
                            });
                            (here, None)
                        }
                        Err(_) => continue,
                    };
                    if let Some(note) = note {
                        send(serde_json::json!({
                            "seq": seq, "type": "event", "event": "output",
                            "body": { "category": "console", "output": format!("{note}\n") }
                        }))?;
                        seq += 1;
                    }
                    send(serde_json::json!({
                        "seq": seq, "type": "event", "event": "stopped", "body": stopped
                    }))?;
                    seq += 1;
                }
                "stepBack" | "reverseContinue" if !bridge.supports_step_back() => {
                    send(serde_json::json!({
                        "seq": seq,
                        "type": "response",
                        "request_seq": request_seq,
                        "success": false,
                        "command": command,
                        "message": format!(
                            "{command} is not supported by this native debug adapter (reverse execution requires a target/adapter with supportsStepBack, e.g. rr or trace-based interpreter mode)"
                        )
                    }))?;
                    seq += 1;
                }
                "disconnect" => {
                    let _ = bridge.forward(&msg);
                    if let Some(bridge) = native.take() {
                        bridge.finish();
                    }
                    return Ok(());
                }
                _ => {
                    if let Err(error) = bridge.forward(&msg) {
                        send(serde_json::json!({
                            "seq": seq, "type": "response", "request_seq": request_seq,
                            "success": false, "command": command, "message": error
                        }))?;
                        seq += 1;
                    }
                }
            }
            continue;
        }

        // Only these mean anything to a program that is not being debugged.
        let command = match command {
            "configurationDone" | "restart" if run_only.is_some() => "run",
            "initialize" | "launch" | "disconnect" | "terminate" | "threads" => command,
            _ if run_only.is_some() => "not while running",
            _ => command,
        };

        match command {
            "initialize" => {
                initialize_args = arguments.clone();
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command,
                    "body": {
                        "supportsConfigurationDoneRequest": true,
                        "supportsEvaluateForHovers": true,
                        "supportsStepBack": true,
                        "supportsExceptionInfoRequest": true,
                        "supportsSetVariable": true,
                        "supportsValueFormattingOptions": false,
                        "supportsTerminateRequest": true,
                        "supportsRestartRequest": true,
                        "supportsCompletionsRequest": true,
                        "supportsModulesRequest": false,
                        "supportsLoadedSourcesRequest": true,
                        "supportsLogPoints": true,
                        "supportsConditionalBreakpoints": true,
                        "supportsHitConditionalBreakpoints": true,
                        "supportsBreakpointLocationsRequest": false,
                        "supportsStepInTargetsRequest": false,
                        "supportsSingleThreadExecutionRequests": false,
                        "exceptionBreakpointFilters": [
                            {
                                "filter": "all",
                                "label": "All Exceptions",
                                "description": "Break on all panics and runtime errors",
                                "default": true,
                                "supportsCondition": false,
                            }
                        ],
                    }
                }))?;
                seq += 1;
                // Send initialized event.
                send(serde_json::json!({
                    "seq": seq, "type": "event", "event": "initialized"
                }))?;
                seq += 1;
            }
            "launch" if arguments["native"].as_bool().unwrap_or(false) => {
                match crate::dap_native::NativeBridge::start(
                    &initialize_args,
                    &msg,
                    &recorded_config,
                ) {
                    Ok((bridge, description)) => {
                        // The native adapter answers this launch request.
                        native = Some(bridge);
                        send(serde_json::json!({
                            "seq": seq, "type": "event", "event": "output",
                            "body": {
                                "category": "console",
                                "output": format!("Native debugging via {description}\n")
                            }
                        }))?;
                        seq += 1;
                    }
                    Err(error) => {
                        send(serde_json::json!({
                            "seq": seq, "type": "response", "request_seq": request_seq,
                            "success": false, "command": command, "message": error
                        }))?;
                        seq += 1;
                    }
                }
            }
            "attach"
                if arguments["native"].as_bool().unwrap_or_else(|| {
                    arguments.get("processId").is_some()
                        || arguments.get("pid").is_some()
                        || arguments.get("target").is_some()
                }) =>
            {
                match crate::dap_native::NativeBridge::attach(
                    &initialize_args,
                    &msg,
                    &recorded_config,
                ) {
                    Ok((bridge, description)) => {
                        native = Some(bridge);
                        send(serde_json::json!({
                            "seq": seq, "type": "event", "event": "output",
                            "body": {
                                "category": "console",
                                "output": format!("Native debugging via {description}\n")
                            }
                        }))?;
                        seq += 1;
                    }
                    Err(error) => {
                        send(serde_json::json!({
                            "seq": seq, "type": "response", "request_seq": request_seq,
                            "success": false, "command": command, "message": error
                        }))?;
                        seq += 1;
                    }
                }
            }
            "attach" => {
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": false, "command": command,
                    "message": "attach requires native mode (set \"native\": true with \"processId\"/\"pid\" or \"target\"); trace-based interpreter DAP only supports \"launch\""
                }))?;
                seq += 1;
            }
            "launch" => {
                source_path = arguments["program"].as_str().unwrap_or_default().to_owned();
                if !Path::new(&source_path).is_file() {
                    send(json!({
                        "seq": seq, "type": "response", "request_seq": request_seq,
                        "success": false, "command": command,
                        "message": format!("Cannot open IRIS program '{source_path}'. Choose an existing .iris file.")
                    }))?;
                    seq += 1;
                    continue;
                }
                if arguments["noDebug"].as_bool().unwrap_or(false) {
                    run_only = Some(arguments);
                    send(json!({
                        "seq": seq, "type": "response", "request_seq": request_seq,
                        "success": true, "command": command, "body": {}
                    }))?;
                    seq += 1;
                    continue;
                }
                stop_on_entry = arguments["stopOnEntry"].as_bool().unwrap_or(false);
                session.set_entry_function(arguments["entryFunction"].as_str());
                send(json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command, "body": {}
                }))?;
                seq += 1;
                send(json!({
                    "seq": seq, "type": "event", "event": "output",
                    "body": { "category": "console", "output": format!("Debugging: {source_path}\n") }
                }))?;
                seq += 1;
            }
            "run" => {
                // Ends the one before, for a restart.
                drop(run.take());
                let launch = run_only.as_ref().unwrap_or(&Value::Null);
                let args: Vec<String> = launch["args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|arg| arg.as_str().map(str::to_owned))
                    .collect();
                let command = msg["command"].clone();
                let started =
                    crate::dap_run::ProgramRun::start(&source_path, &args, launch["cwd"].as_str());
                let mut answer = json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": started.is_ok(), "command": command, "body": {}
                });
                if let Err(error) = &started {
                    answer["message"] = json!(format!("Cannot run the program: {error}"));
                }
                send(answer)?;
                seq += 1;
                run = started.ok();
            }
            "not while running" => {
                let breakpoints = arguments["breakpoints"].as_array().map_or(0, Vec::len);
                let idle = json!({
                    "verified": false,
                    "message": "The program runs without the debugger. Start it again to stop here."
                });
                send(json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": msg["command"],
                    "body": {"breakpoints": vec![idle; breakpoints]}
                }))?;
                seq += 1;
            }
            "setBreakpoints" => {
                // DAP replaces the breakpoints for one source only. Keep the
                // original arguments for native hand-off and trace restarts.
                let key = breakpoint_path(&arguments);
                recorded_config.retain(|(_, previous)| breakpoint_path(previous) != key);
                let verified = bind_breakpoints(&mut session, &arguments);
                recorded_config.push((command.to_owned(), arguments));
                send(json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command, "body": {"breakpoints": verified}
                }))?;
                seq += 1;
            }
            "setExceptionBreakpoints" => {
                // Set break_on_exception based on whether "all" filter is active.
                let filters = arguments["filters"].as_array().cloned().unwrap_or_default();
                session.break_on_exception = filters.iter().any(|f| f.as_str() == Some("all"));
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command,
                    "body": {}
                }))?;
                seq += 1;
            }
            "configurationDone" | "restart" | "continue" | "reverseContinue" | "next"
            | "stepIn" | "stepOut" | "stepBack" => {
                let body = if command == "continue" {
                    json!({"allThreadsContinued": true})
                } else {
                    json!({})
                };
                send(json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command, "body": body
                }))?;
                seq += 1;
                let mut event = |name: &str, body: Value| {
                    let result =
                        send(json!({"seq": seq, "type": "event", "event": name, "body": body}));
                    seq += 1;
                    result
                };
                if matches!(command, "configurationDone" | "restart") {
                    playback = Playback::default();
                    if let Err(error) = session.start_file(Path::new(&source_path)) {
                        let source = std::fs::read_to_string(&source_path).unwrap_or_default();
                        let message = crate::diagnostics::render_error_with_file(
                            &source,
                            &error,
                            &source_path,
                        );
                        event("output", json!({"category":"stderr","output":message}))?;
                        playback.finish(1, &mut event)?;
                        continue;
                    }
                    session.clear_breakpoints();
                    for (_, args) in &recorded_config {
                        bind_breakpoints(&mut session, args);
                    }
                }
                playback.resume(&mut session, command, stop_on_entry, &mut event)?;
            }
            "stackTrace" => {
                let stack = session.all_visible_frames();
                let total = stack.len();
                let offset = arguments["startFrame"].as_u64().unwrap_or(0) as usize;
                let levels = arguments["levels"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .map_or(total, |n| n as usize);
                let frames: Vec<Value> = stack
                    .into_iter()
                    .enumerate()
                    .skip(offset)
                    .take(levels)
                    .map(|(idx, f)| {
                        let mut frame = serde_json::json!({
                            "id": idx,
                            "name": f.func_name,
                            "line": f.line,
                            "column": f.column,
                        });
                        if let Some(path) = session.paths.get(f.source_id) {
                            frame["source"] = dap_source(path);
                        }
                        frame
                    })
                    .collect();
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command,
                    "body": { "stackFrames": frames, "totalFrames": total }
                }))?;
                seq += 1;
            }
            "scopes" => {
                let frame_id = arguments["frameId"].as_i64().unwrap_or(0);
                let var_ref = frame_id + 1;
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command,
                    "body": { "scopes": [
                        { "name": "Locals", "variablesReference": var_ref, "expensive": false },
                    ] }
                }))?;
                seq += 1;
            }
            "variables" => {
                let var_ref = arguments["variablesReference"].as_i64().unwrap_or(1);
                let frame_idx = (var_ref - 1) as usize;
                let frames = session.all_visible_frames();
                let vars: Vec<serde_json::Value> = frames
                    .get(frame_idx)
                    .map(|f| {
                        f.variables
                            .iter()
                            .map(|(name, val)| {
                                // Try to determine the type from the value string
                                let ty = if val.parse::<i64>().is_ok() {
                                    "i64"
                                } else if val.parse::<f64>().is_ok() {
                                    "f64"
                                } else if val == "true" || val == "false" {
                                    "bool"
                                } else {
                                    "str"
                                };
                                serde_json::json!({
                                    "name": name,
                                    "value": val,
                                    "type": ty,
                                    "variablesReference": 0,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command,
                    "body": { "variables": vars }
                }))?;
                seq += 1;
            }
            "threads" => {
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command,
                    "body": { "threads": [{ "id": 1, "name": "main" }] }
                }))?;
                seq += 1;
            }
            "evaluate" => {
                let expr = arguments["expression"].as_str().unwrap_or("").to_owned();
                let context = arguments["context"].as_str().unwrap_or("repl");
                let index = arguments["frameId"].as_u64().unwrap_or(0) as usize;
                let frames = session.all_visible_frames();
                let result = frames
                    .get(index)
                    .map(|frame| evaluate_in_context(&frame.variables, &expr))
                    .unwrap_or_default();

                // For hover context, return a cleaner result
                let display_result = if context == "hover" && result.starts_with("(cannot evaluate")
                {
                    // Don't show error on hover
                    String::new()
                } else {
                    result
                };

                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": !display_result.is_empty(),
                    "command": command,
                    "body": { "result": display_result, "variablesReference": 0 }
                }))?;
                seq += 1;
            }
            "loadedSources" => {
                let sources: Vec<_> = session
                    .paths
                    .iter()
                    .filter(|path| !path.starts_with("<stdlib>"))
                    .map(|path| dap_source(path))
                    .collect();
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command,
                    "body": { "sources": sources }
                }))?;
                seq += 1;
            }
            "exceptionInfo" => {
                let desc = session
                    .exception_message
                    .clone()
                    .unwrap_or_else(|| "IRIS runtime panic".to_owned());
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command,
                    "body": {
                        "exceptionId": "panic",
                        "description": desc,
                        "breakMode": if session.break_on_exception { "always" } else { "never" }
                    }
                }))?;
                seq += 1;
            }
            "setVariable" => {
                let name = arguments["name"].as_str().unwrap_or("");
                let value = arguments["value"].as_str().unwrap_or("");
                let reference = arguments["variablesReference"].as_u64().unwrap_or(1);
                let ok = reference
                    .checked_sub(1)
                    .is_some_and(|idx| session.set_frame_variable(idx as usize, name, value));
                if ok {
                    send(serde_json::json!({
                        "seq": seq, "type": "response", "request_seq": request_seq,
                        "success": true, "command": command,
                        "body": { "value": value }
                    }))?;
                } else {
                    send(serde_json::json!({
                        "seq": seq, "type": "response", "request_seq": request_seq,
                        "success": false, "command": command,
                        "message": format!("Variable '{}' not found in current scope", name),
                        "body": {}
                    }))?;
                }
                seq += 1;
            }
            "completions" => {
                let text = arguments["text"].as_str().unwrap_or("");
                let index = arguments["frameId"].as_u64().unwrap_or(0) as usize;
                let frame_vars: Vec<_> = session
                    .all_visible_frames()
                    .get(index)
                    .map(|frame| {
                        frame
                            .variables
                            .iter()
                            .map(|(name, _)| name.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let mut all_items: Vec<(String, &'static str)> = frame_vars
                    .into_iter()
                    .map(|name| (name, "variable"))
                    .collect();
                all_items.extend(
                    DEBUG_STATIC_COMPLETIONS
                        .iter()
                        .map(|(label, kind)| ((*label).to_owned(), *kind)),
                );
                all_items.sort_by(|a, b| a.0.cmp(&b.0));
                all_items.dedup_by(|a, b| a.0 == b.0);
                let items: Vec<serde_json::Value> = all_items
                    .iter()
                    .filter(|(n, _)| text.is_empty() || n.starts_with(text))
                    .map(|n| {
                        serde_json::json!({
                            "label": n.0,
                            "type": n.1,
                        })
                    })
                    .collect();
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command,
                    "body": { "targets": items }
                }))?;
                seq += 1;
            }
            "pause" => {
                // Trace-based debugger: "pause" stops at the current cursor.
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command, "body": {}
                }))?;
                seq += 1;
                if let Some(frame) = session.current_frame() {
                    send(serde_json::json!({
                        "seq": seq, "type": "event", "event": "stopped",
                        "body": { "reason": "pause", "threadId": 1, "line": frame.line }
                    }))?;
                    seq += 1;
                }
            }
            "terminate" if run.is_some() => {
                // The answer first: the end is reported like any other, from
                // another thread, as soon as the program has stopped.
                send(json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command, "body": {}
                }))?;
                seq += 1;
                if let Some(run) = &run {
                    run.stop();
                }
            }
            "disconnect" | "terminate" => {
                drop(run.take());
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command, "body": {}
                }))?;
                if command == "terminate" && !playback.ended {
                    send(json!({"seq": seq + 1, "type":"event", "event":"terminated"}))?;
                }
                break;
            }
            _ => {
                // Unknown command — respond with null body to avoid client stalling.
                send(serde_json::json!({
                    "seq": seq, "type": "response", "request_seq": request_seq,
                    "success": true, "command": command, "body": {}
                }))?;
                seq += 1;
            }
        }
    }
    Ok(())
}

const DEBUG_STATIC_COMPLETIONS: &[(&str, &str)] = &[
    ("print", "function"),
    ("to_str", "function"),
    ("len", "function"),
    ("concat", "function"),
    ("sqrt", "function"),
    ("abs", "function"),
    ("min", "function"),
    ("max", "function"),
    ("some", "function"),
    ("none", "value"),
    ("ok", "function"),
    ("err", "function"),
    ("is_some", "function"),
    ("is_ok", "function"),
    ("unwrap", "function"),
    ("list", "function"),
    ("list_len", "function"),
    ("list_get", "function"),
    ("map", "function"),
    ("map_get", "function"),
    ("channel", "function"),
    ("send", "function"),
    ("recv", "function"),
    ("true", "value"),
    ("false", "value"),
    ("val", "keyword"),
    ("var", "keyword"),
    ("if", "keyword"),
    ("else", "keyword"),
    ("when", "keyword"),
];

/// Evaluates an expression in the context of the current debug frame's variables.
/// Constructs a synthetic IRIS source with the variable bindings, then compiles and runs it.
fn evaluate_in_context(vars: &[(String, String)], expr: &str) -> String {
    if expr.trim().is_empty() {
        return String::new();
    }

    if let Some((_, value)) = vars.iter().find(|(name, _)| name == expr.trim()) {
        return value.clone();
    }
    // Build val bindings from variable snapshot.
    let mut bindings = String::new();
    for (name, val_str) in vars {
        // Skip names that aren't valid identifiers.
        if name.chars().all(|c| c.is_alphanumeric() || c == '_') && !name.is_empty() {
            // Heuristic: if the value looks like a number or bool, use it directly; else wrap as str.
            let v = if val_str.parse::<i64>().is_ok()
                || val_str.parse::<f64>().is_ok()
                || val_str == "true"
                || val_str == "false"
            {
                val_str.clone()
            } else {
                json!(val_str).to_string()
            };
            bindings.push_str(&format!("    val {} = {};\n", name, v));
        }
    }

    // Try each return type.
    for ret_ty in &["i64", "f64", "bool", "str"] {
        let src = format!(
            "def __dbg_eval__() -> {} {{\n{}\n    {}\n}}\n",
            ret_ty, bindings, expr
        );
        if let Ok(result) = crate::compile(&src, "__dbg__", crate::EmitKind::Eval) {
            return result.trim_end_matches('\n').to_owned();
        }
    }

    format!("(cannot evaluate: {})", expr)
}

fn dap_source(path: &Path) -> Value {
    let raw = path.to_string_lossy();
    let path_str = raw
        .strip_prefix(r"\\?\")
        .filter(|s| !s.starts_with(r"UNC\"))
        .unwrap_or(&raw);
    json!({"name": path.file_name().unwrap_or_default().to_string_lossy(), "path": path_str})
}

fn breakpoint_path(args: &Value) -> Option<PathBuf> {
    let path = PathBuf::from(args["source"]["path"].as_str()?);
    Some(path.canonicalize().unwrap_or(path))
}

fn bind_breakpoints(session: &mut DebugSession, args: &Value) -> Vec<Value> {
    let source = match breakpoint_path(args) {
        Some(path) => session.paths.iter().position(|p| *p == path),
        None => Some(0),
    };
    if let Some(id) = source {
        session.clear_source_breakpoints(id);
    }
    let mut response = Vec::new();
    for bp in args["breakpoints"].as_array().into_iter().flatten() {
        let line = bp["line"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let mut result = json!({"verified": true, "line": line});
        if line == 0 || (source.is_none() && !session.paths.is_empty()) {
            result["verified"] = json!(false);
            result["message"] = json!("Line or file outside this program");
        } else if let Some(id) = source {
            session.set_source_breakpoint(
                id,
                line,
                BreakpointInfo {
                    condition: bp["condition"].as_str().map(str::to_owned),
                    hit_condition: bp["hitCondition"].as_str().map(str::to_owned),
                    log_message: bp["logMessage"].as_str().map(str::to_owned),
                    hit_count: 0,
                },
            );
        }
        response.push(result);
    }
    response
}

type EventSink<'a> = dyn FnMut(&str, Value) -> std::io::Result<()> + 'a;

/// Shared replay state for launch, restart, stepping and continue.
#[derive(Default)]
struct Playback {
    printed: usize,
    exception_paused: bool,
    ended: bool,
}

impl Playback {
    fn finish(&mut self, code: i32, event: &mut EventSink<'_>) -> std::io::Result<()> {
        self.ended = true;
        event("exited", json!({"exitCode": code}))?;
        event("terminated", json!({}))
    }

    fn resume(
        &mut self,
        session: &mut DebugSession,
        command: &str,
        stop_on_entry: bool,
        event: &mut EventSink<'_>,
    ) -> std::io::Result<()> {
        if self.ended {
            return Ok(());
        }
        let depth = session.current_frame().map_or(0, |frame| frame.depth);
        let mut reason = match command {
            "configurationDone" | "restart"
                if stop_on_entry && session.current_frame().is_some() =>
            {
                Some("entry")
            }
            "configurationDone" | "restart" if session.break_on_entry_line() => Some("breakpoint"),
            "next" => session.advance(Some(depth)),
            "stepIn" => session.advance(Some(u32::MAX)),
            "stepOut" => session.advance(depth.checked_sub(1)),
            "stepBack" => Some(if session.step_back() { "step" } else { "entry" }),
            "reverseContinue" => Some(if session.reverse_continue().is_some() {
                "breakpoint"
            } else {
                "entry"
            }),
            _ => session.advance(None),
        };
        // Rewinding does not duplicate program output. On a new run the
        // high-water mark resets together with the trace.
        let end = session
            .current_frame()
            .map_or(session.output.len(), |f| f.stdout_len);
        if end > self.printed {
            event(
                "output",
                json!({"category":"stdout", "output": &session.output[self.printed..end]}),
            )?;
            self.printed = end;
        }
        for log in session.pending_logs.drain(..) {
            event(
                "output",
                json!({"category":"console", "output":format!("{log}\n")}),
            )?;
        }
        if reason.is_none() && !self.exception_paused {
            if let Some(error) = &session.exception_message {
                event(
                    "output",
                    json!({"category":"stderr", "output":format!("{error}\n")}),
                )?;
                // At end of replay restore the failing frame for inspection.
                if session.break_on_exception && session.step_back() {
                    reason = Some("exception");
                }
            }
        }
        self.exception_paused = reason == Some("exception");
        if let (Some(reason), Some(frame)) = (reason, session.current_frame()) {
            let mut body =
                json!({"reason":reason, "threadId":1, "allThreadsStopped":true, "line":frame.line});
            if self.exception_paused {
                body["text"] = json!(session.exception_message);
                body["description"] = json!("IRIS runtime error");
            }
            return event("stopped", body);
        }
        self.finish(session.exit_code, event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(msg: serde_json::Value) -> Vec<u8> {
        let s = serde_json::to_string(&msg).unwrap();
        format!("Content-Length: {}\r\n\r\n{}", s.len(), s).into_bytes()
    }

    fn parse_frames(raw: &[u8]) -> Vec<serde_json::Value> {
        let mut msgs = Vec::new();
        let mut rest = raw;
        while !rest.is_empty() {
            let Some(pos) = rest.windows(4).position(|w| w == b"\r\n\r\n") else {
                break;
            };
            let header = std::str::from_utf8(&rest[..pos]).unwrap();
            let len: usize = header
                .lines()
                .find_map(|l| {
                    l.to_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse().ok())
                })
                .unwrap();
            let body_start = pos + 4;
            let body = &rest[body_start..body_start + len];
            msgs.push(serde_json::from_slice(body).unwrap());
            rest = &rest[body_start + len..];
        }
        msgs
    }

    #[test]
    fn dap_initialize_launch_breakpoints_inspect_step_and_disconnect() {
        let dir = std::env::temp_dir().join("iris_dap_unit_test");
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("prog.iris");
        std::fs::write(
            &src_path,
            "def add_one(n: i64) -> i64 {\n    val r = n + 1;\n    r\n}\ndef main() -> i64 {\n    val x = 41;\n    val y = add_one(x);\n    y\n}\n",
        )
        .unwrap();

        let mut input = Vec::new();
        input.extend(frame(serde_json::json!({
            "seq": 1, "type": "request", "command": "initialize", "arguments": {}
        })));
        input.extend(frame(serde_json::json!({
            "seq": 2, "type": "request", "command": "launch",
            "arguments": { "program": src_path.to_string_lossy(), "stopOnEntry": true }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 3, "type": "request", "command": "setBreakpoints",
            "arguments": {
                "source": { "path": src_path.to_string_lossy() },
                "breakpoints": [{ "line": 7, "condition": "x == 41" }]
            }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 4, "type": "request", "command": "configurationDone"
        })));
        input.extend(frame(serde_json::json!({
            "seq": 5, "type": "request", "command": "threads"
        })));
        input.extend(frame(serde_json::json!({
            "seq": 6, "type": "request", "command": "stackTrace", "arguments": { "threadId": 1 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 7, "type": "request", "command": "scopes", "arguments": { "frameId": 0 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 8, "type": "request", "command": "variables", "arguments": { "variablesReference": 1 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 9, "type": "request", "command": "evaluate", "arguments": { "expression": "1 + 2" }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 10, "type": "request", "command": "next", "arguments": { "threadId": 1 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 11, "type": "request", "command": "stepIn", "arguments": { "threadId": 1 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 12, "type": "request", "command": "continue", "arguments": { "threadId": 1 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 13, "type": "request", "command": "disconnect"
        })));

        let mut output = Vec::new();
        run_dap_server_with_io(Cursor::new(input), &mut output).unwrap();

        let msgs = parse_frames(&output);
        let resp = |cmd: &str| {
            msgs.iter()
                .find(|m| m["type"] == "response" && m["command"] == cmd)
                .unwrap_or_else(|| panic!("missing response for {cmd}: {msgs:?}"))
        };

        assert_eq!(resp("initialize")["success"], true);
        assert_eq!(
            resp("initialize")["body"]["supportsEvaluateForHovers"],
            true
        );
        assert_eq!(resp("launch")["success"], true);
        assert_eq!(
            resp("setBreakpoints")["body"]["breakpoints"][0]["verified"],
            true
        );
        assert_eq!(resp("threads")["body"]["threads"][0]["id"], 1);
        assert!(resp("stackTrace")["body"]["stackFrames"]
            .as_array()
            .is_some());
        assert!(resp("scopes")["body"]["scopes"].as_array().is_some());
        assert_eq!(resp("evaluate")["body"]["result"], "3");
        assert_eq!(resp("next")["success"], true);
        assert_eq!(resp("stepIn")["success"], true);
        assert_eq!(resp("continue")["success"], true);
        assert_eq!(resp("disconnect")["success"], true);
        assert!(msgs
            .iter()
            .any(|m| m["type"] == "event" && m["event"] == "initialized"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dap_trace_reverse_continue_and_rejects_non_native_attach() {
        let dir = std::env::temp_dir().join("iris_dap_reverse_unit_test");
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("rev.iris");
        std::fs::write(
            &src_path,
            "def main() -> i64 {\n    var x = 1;\n    x = x + 1;\n    x = x + 2;\n    x = x + 3;\n    x\n}\n",
        )
        .unwrap();

        let mut input = Vec::new();
        input.extend(frame(serde_json::json!({
            "seq": 1, "type": "request", "command": "initialize", "arguments": {}
        })));
        input.extend(frame(serde_json::json!({
            "seq": 2, "type": "request", "command": "launch",
            "arguments": { "program": src_path.to_string_lossy(), "stopOnEntry": true }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 3, "type": "request", "command": "setBreakpoints",
            "arguments": {
                "source": { "path": src_path.to_string_lossy() },
                "breakpoints": [{ "line": 3 }, { "line": 5 }]
            }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 4, "type": "request", "command": "configurationDone"
        })));
        // Continue to line 3, then line 5.
        input.extend(frame(serde_json::json!({
            "seq": 5, "type": "request", "command": "continue", "arguments": { "threadId": 1 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 6, "type": "request", "command": "continue", "arguments": { "threadId": 1 }
        })));
        // Step back one frame, then reverseContinue back to line 3, then to program start.
        input.extend(frame(serde_json::json!({
            "seq": 7, "type": "request", "command": "stepBack", "arguments": { "threadId": 1 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 8, "type": "request", "command": "reverseContinue", "arguments": { "threadId": 1 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 9, "type": "request", "command": "reverseContinue", "arguments": { "threadId": 1 }
        })));
        // Explicit non-native attach must fail cleanly rather than returning {}.
        input.extend(frame(serde_json::json!({
            "seq": 10, "type": "request", "command": "attach",
            "arguments": { "native": false, "processId": 1 }
        })));
        input.extend(frame(serde_json::json!({
            "seq": 11, "type": "request", "command": "disconnect"
        })));

        let mut output = Vec::new();
        run_dap_server_with_io(Cursor::new(input), &mut output).unwrap();
        let msgs = parse_frames(&output);

        let rev_responses: Vec<&serde_json::Value> = msgs
            .iter()
            .filter(|m| m["type"] == "response" && m["command"] == "reverseContinue")
            .collect();
        assert_eq!(rev_responses.len(), 2, "{msgs:?}");
        assert!(rev_responses.iter().all(|r| r["success"] == true));

        let stopped_reasons: Vec<(&str, i64)> = msgs
            .iter()
            .filter(|m| m["type"] == "event" && m["event"] == "stopped")
            .map(|m| {
                (
                    m["body"]["reason"].as_str().unwrap_or_default(),
                    m["body"]["line"].as_i64().unwrap_or(-1),
                )
            })
            .collect();
        assert!(
            stopped_reasons.contains(&("entry", 1)) || stopped_reasons.contains(&("entry", 2)),
            "expected reverseContinue to stop at program entry: {stopped_reasons:?}"
        );
        assert!(
            stopped_reasons.contains(&("breakpoint", 3)),
            "expected breakpoint hit on line 3: {stopped_reasons:?}"
        );

        let attach_resp = msgs
            .iter()
            .find(|m| m["type"] == "response" && m["command"] == "attach")
            .expect("attach response");
        assert_eq!(attach_resp["success"], false);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
