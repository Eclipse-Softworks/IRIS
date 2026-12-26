//! A debug session that only runs the program (`"noDebug": true`).
//!
//! The trace debugger interprets the whole program before it shows anything,
//! so a program with a window never opened it, and one that prints showed
//! nothing until its end. Without a breakpoint there is nothing to stop at:
//! the program is built and started as `iris run` does, and what it prints
//! is passed on at once.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::dap_native::write_frame;

pub(crate) struct ProgramRun {
    child: Arc<Mutex<Child>>,
    /// Another one takes its place, or nobody listens any more.
    replaced: Arc<AtomicBool>,
}

/// Sends an event. Numbered apart from the replies of the server, which are
/// sent from another thread.
fn send_event(name: &str, body: Value) {
    static SEQ: AtomicI64 = AtomicI64::new(1 << 32);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let event = json!({"seq": seq, "type": "event", "event": name, "body": body});
    let _ = write_frame(&mut std::io::stdout(), &event);
}

/// Passes on what the program writes, as soon as it comes and never half of a
/// character.
fn pass_on(mut from: impl Read, category: &str) {
    let mut held: Vec<u8> = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let read = from.read(&mut buffer).unwrap_or(0);
        held.extend_from_slice(&buffer[..read]);
        let whole = match std::str::from_utf8(&held) {
            Err(e) if e.error_len().is_none() && read > 0 => e.valid_up_to(),
            _ => held.len(),
        };
        if whole > 0 {
            let text = String::from_utf8_lossy(&held[..whole]).into_owned();
            send_event("output", json!({"category": category, "output": text}));
            held.drain(..whole);
        }
        if read == 0 {
            return;
        }
    }
}

impl ProgramRun {
    /// Starts `iris run program -- args` with the settings of this server.
    pub(crate) fn start(
        program: &str,
        args: &[String],
        cwd: Option<&str>,
    ) -> std::io::Result<ProgramRun> {
        let own: Vec<String> = std::env::args().collect();
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(crate::cli::RunSettings::from_args(&own).to_args())
            .arg("run")
            .arg(program);
        if !args.is_empty() {
            command.arg("--").args(args);
        }
        if let Some(cwd) = cwd.filter(|cwd| Path::new(cwd).is_dir()) {
            command.current_dir(cwd);
        }
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let child = Arc::new(Mutex::new(child));
        let watched = child.clone();
        let replaced = Arc::new(AtomicBool::new(false));
        let is_replaced = replaced.clone();
        std::thread::spawn(move || {
            let errors = std::thread::spawn(move || {
                if let Some(stderr) = stderr {
                    pass_on(stderr, "stderr");
                }
            });
            if let Some(stdout) = stdout {
                pass_on(stdout, "stdout");
            }
            let _ = errors.join();
            // Both are closed, so it has ended or is about to.
            let status = loop {
                match watched.lock().map(|mut child| child.try_wait()) {
                    Ok(Ok(None)) => std::thread::sleep(std::time::Duration::from_millis(5)),
                    Ok(Ok(Some(status))) => break status.code(),
                    _ => break None,
                }
            };
            if is_replaced.load(Ordering::Relaxed) {
                return;
            }
            send_event("exited", json!({"exitCode": status.unwrap_or(1)}));
            send_event("terminated", json!({}));
        });
        Ok(ProgramRun { child, replaced })
    }

    /// Ends the program, if it still runs.
    pub(crate) fn stop(&self) {
        let Ok(mut child) = self.child.lock() else {
            return;
        };
        if let Ok(None) = child.try_wait() {
            // `iris` takes its program with it; elsewhere they are a group.
            #[cfg(unix)]
            // SAFETY: the group of a child that has not been waited for.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGTERM);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ProgramRun {
    fn drop(&mut self) {
        self.replaced.store(true, Ordering::Relaxed);
        self.stop();
    }
}
