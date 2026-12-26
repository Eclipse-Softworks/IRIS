//! Trace-based debugger for IRIS programs.
//!
//! [`DebugSession`] compiles and executes a program, recording a trace of
//! executed instructions with their source positions and in-scope variable
//! snapshots. The trace can then be replayed step-by-step or advanced to the
//! next breakpoint, providing offline (post-mortem) debugging without requiring
//! coroutines or unsafe threading.
//!
//! ## Features
//!
//! - Source breakpoints with optional **hit-count** and **condition** expressions
//! - **Log-point** messages (evaluated and printed without stopping)
//! - Step forward / backward (time-travel)
//! - Step-over, step-into, step-out with function-level granularity
//! - Watch-expression evaluation against the current frame
//! - Variable mutation via `set_variable`
//! - Debug-console completions drawn from in-scope variables

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::error::Error;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// A single recorded execution step with source position and variable state.
#[derive(Debug, Clone)]
pub struct TraceEntry {
    /// Name of the function being executed.
    pub func_name: String,
    /// Index in the debug build's source map.
    pub source_id: usize,
    /// Bytes of program output produced before reaching this line.
    pub stdout_len: usize,
    /// 1-based source line number.
    pub line: u32,
    /// 1-based source column number.
    pub column: u32,
    /// Snapshot of named variables at this point: (display_name, display_value).
    pub variables: Vec<(String, String)>,
    /// Call depth of this frame (0 = top-level / main).
    pub depth: u32,
}

/// Metadata attached to a breakpoint.
#[derive(Debug, Clone, Default)]
pub struct BreakpointInfo {
    /// Optional condition expression — breakpoint only fires when this evaluates to `true`.
    pub condition: Option<String>,
    /// Optional hit-count threshold (e.g. `">5"`). The breakpoint fires when
    /// the hit count satisfies the expression.
    pub hit_condition: Option<String>,
    /// Optional log message — if set, the breakpoint becomes a log-point:
    /// the message is emitted to the debug console and execution continues.
    pub log_message: Option<String>,
    /// Number of times execution has reached this breakpoint.
    pub hit_count: u64,
}

/// A debug session for a single IRIS source file.
///
/// # Usage
/// ```text
/// let mut session = DebugSession::new();
/// session.set_source(src);
/// session.set_breakpoint(3, None);
/// session.start().unwrap();
/// if let Some(frame) = session.continue_to_breakpoint() {
///     println!("stopped at line {}", frame.line);
/// }
/// ```
pub struct DebugSession {
    source: String,
    entry_function: Option<String>,
    breakpoints: HashMap<(usize, u32), BreakpointInfo>,
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) output: String,
    pub(crate) exit_code: i32,
    visits: Vec<u64>,
    trace: Vec<TraceEntry>,
    cursor: usize,
    /// Log messages emitted by log-points during the last `continue` / `step`.
    pub pending_logs: Vec<String>,
    /// Whether to break on panics / runtime errors.
    pub break_on_exception: bool,
    /// Cached exception message from the last `start()` if the program panicked.
    pub exception_message: Option<String>,
}

impl Default for DebugSession {
    fn default() -> Self {
        Self::new()
    }
}

impl DebugSession {
    /// Creates an empty debug session.
    pub fn new() -> Self {
        Self {
            source: String::new(),
            entry_function: None,
            breakpoints: HashMap::new(),
            paths: Vec::new(),
            output: String::new(),
            exit_code: 0,
            visits: Vec::new(),
            trace: Vec::new(),
            cursor: 0,
            pending_logs: Vec::new(),
            break_on_exception: true,
            exception_message: None,
        }
    }

    /// Sets the IRIS source code to debug.
    pub fn set_source(&mut self, src: &str) {
        self.source = src.to_owned();
        self.trace.clear();
        self.cursor = 0;
        self.exception_message = None;
    }

    /// Selects a zero-argument function as the debug entry point. Passing
    /// `None` restores the normal `main` (or first zero-argument function)
    /// behavior.
    pub fn set_entry_function(&mut self, entry_function: Option<&str>) {
        self.entry_function = entry_function.map(str::to_owned);
        self.trace.clear();
        self.cursor = 0;
    }

    /// Registers a breakpoint at `line` (1-based) with optional metadata.
    pub fn set_breakpoint(&mut self, line: u32, info: Option<BreakpointInfo>) {
        self.set_source_breakpoint(0, line, info.unwrap_or_default());
    }

    pub(crate) fn set_source_breakpoint(&mut self, source: usize, line: u32, info: BreakpointInfo) {
        self.breakpoints.insert((source, line), info);
    }

    /// Removes a breakpoint.
    pub fn remove_breakpoint(&mut self, line: u32) {
        self.breakpoints.remove(&(0, line));
    }

    pub(crate) fn clear_source_breakpoints(&mut self, id: usize) {
        self.breakpoints.retain(|(source, _), _| *source != id);
    }

    /// Removes all breakpoints.
    pub fn clear_breakpoints(&mut self) {
        self.breakpoints.clear();
    }

    /// Compiles the source and runs it, collecting a full execution trace.
    ///
    /// After this call, use `step()` / `continue_to_breakpoint()` to walk the trace.
    pub fn start(&mut self) -> Result<(), Error> {
        self.start_trace(None)
    }

    /// Compile with the same imports, checks and source map as a debug build.
    pub(crate) fn start_file(&mut self, path: &Path) -> Result<(), Error> {
        self.start_trace(Some(path))
    }

    fn start_trace(&mut self, path: Option<&Path>) -> Result<(), Error> {
        self.trace.clear();
        self.paths.clear();
        self.output.clear();
        self.pending_logs.clear();
        self.visits.clear();
        self.cursor = 0;
        self.exception_message = None;
        self.exit_code = 0;
        let source = &self.source;
        let entry = self.entry_function.as_deref();

        // Compilation and nested interpreter calls need a larger stack.
        let (trace, paths, output, result) = std::thread::scope(|scope| {
            let handle = std::thread::Builder::new()
                .name("iris-debugger".into())
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(scope, || {
                    let (module, paths) = if let Some(path) = path {
                        let (module, map) = crate::compile_file_to_module_debug(path)?;
                        let paths = map.files().iter().map(|file| file.path.clone()).collect();
                        (module, paths)
                    } else {
                        (crate::compile_to_module_debug(source, "debug")?, Vec::new())
                    };
                    let trace = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                    let (result, output) = crate::interp::trace_with_output(
                        &module,
                        source,
                        entry,
                        std::rc::Rc::clone(&trace),
                    );
                    let entries = trace.take();
                    Ok::<_, Error>((entries, paths, output, result))
                })?;
            handle
                .join()
                .map_err(|_| std::io::Error::other("debugger thread panicked"))?
        })?;
        // Hit conditions use the original visit number in both directions.
        let mut counts = HashMap::new();
        self.visits = trace
            .iter()
            .map(|frame| {
                let count = counts.entry((frame.source_id, frame.line)).or_insert(0);
                *count += 1;
                *count
            })
            .collect();
        self.trace = trace;
        self.paths = paths;
        self.output = output;
        match result {
            Ok(code) => self.exit_code = code,
            Err(error) => {
                self.exit_code = 101;
                self.exception_message = Some(error.to_string());
            }
        }
        Ok(())
    }

    /// Returns the current trace frame (at `cursor`).
    pub fn current_frame(&self) -> Option<&TraceEntry> {
        self.trace.get(self.cursor)
    }

    /// Returns the total number of trace entries.
    pub fn trace_len(&self) -> usize {
        self.trace.len()
    }

    /// Returns current cursor position.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    // ── Stepping ──────────────────────────────────────────────────────────

    /// Advances the cursor by one step. Returns `false` if already at the end.
    pub fn step(&mut self) -> bool {
        if self.cursor + 1 < self.trace.len() {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    /// Steps backwards by one step. Returns `false` if already at the beginning.
    pub fn step_back(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor -= 1;
            true
        } else {
            false
        }
    }

    /// Step over: advance to the next trace entry at the same or lower call depth,
    /// skipping entries that are deeper (i.e. inside called functions).
    pub fn step_over(&mut self) -> bool {
        if self.cursor + 1 >= self.trace.len() {
            return false;
        }
        let current_depth = self.trace[self.cursor].depth;
        self.cursor += 1;
        while self.cursor < self.trace.len() {
            if self.trace[self.cursor].depth <= current_depth {
                return true;
            }
            self.cursor += 1;
        }
        false
    }

    /// Step into: simply advance one step (enters function calls).
    pub fn step_into(&mut self) -> bool {
        self.step()
    }

    /// Step out: advance until the call depth is strictly lower than the current depth
    /// (i.e. we've returned from the current function).
    pub fn step_out(&mut self) -> bool {
        if self.cursor + 1 >= self.trace.len() {
            return false;
        }
        let current_depth = self.trace[self.cursor].depth;
        self.cursor += 1;
        while self.cursor < self.trace.len() {
            if self.trace[self.cursor].depth < current_depth {
                return true;
            }
            self.cursor += 1;
        }
        false
    }

    // ── Breakpoints ───────────────────────────────────────────────────────

    /// Checks whether a registered breakpoint at `index` should trigger a stop.
    /// Evaluates hit-count and expression conditions, records log-points, and
    /// returns `true` only when execution should pause at `index`.
    fn check_breakpoint_at(&mut self, index: usize) -> bool {
        let Some(entry) = self.trace.get(index) else {
            return false;
        };
        let line = entry.line;
        let Some(bp) = self.breakpoints.get_mut(&(entry.source_id, line)) else {
            return false;
        };
        bp.hit_count = self.visits[index];

        // Check hit-count condition (e.g. ">5", "==3", "10" meaning ==10).
        if let Some(ref hc) = bp.hit_condition {
            if !check_hit_condition(bp.hit_count, hc) {
                return false;
            }
        }

        // Check expression condition.
        if let Some(ref cond) = bp.condition {
            let vars = &self.trace[index].variables;
            if !evaluate_condition(vars, cond) {
                return false;
            }
        }

        // Log-point: emit message, don't stop.
        if let Some(ref msg) = bp.log_message {
            let vars = &self.trace[index].variables;
            let rendered = interpolate_log_message(msg, vars);
            self.pending_logs.push(rendered);
            return false;
        }

        true
    }

    /// On launch the first instruction is eligible for a breakpoint.
    pub(crate) fn break_on_entry_line(&mut self) -> bool {
        self.check_breakpoint_at(0)
    }

    /// Advance to a breakpoint or the next line at the requested call depth.
    /// Step-over and step-out still respect nested breakpoints.
    pub(crate) fn advance(&mut self, max_depth: Option<u32>) -> Option<&'static str> {
        while self.cursor < self.trace.len() {
            self.cursor += 1;
            if self.check_breakpoint_at(self.cursor) {
                return Some("breakpoint");
            }
            if let Some(frame) = self.current_frame() {
                if max_depth.is_some_and(|depth| frame.depth <= depth) {
                    return Some("step");
                }
            }
        }
        None
    }

    /// Advance past the current line to the next matching breakpoint.
    pub fn continue_to_breakpoint(&mut self) -> Option<&TraceEntry> {
        self.pending_logs.clear();
        self.advance(None)?;
        self.current_frame()
    }

    /// Rewind to the previous breakpoint, or to the start of the trace.
    pub fn reverse_continue(&mut self) -> Option<&TraceEntry> {
        self.pending_logs.clear();
        while self.cursor > 0 {
            self.cursor -= 1;
            if self.check_breakpoint_at(self.cursor) {
                return self.current_frame();
            }
        }
        None
    }

    /// Sets a variable's display value in the current frame.
    /// Returns `true` if the variable was found and updated.
    pub fn set_variable(&mut self, name: &str, value: &str) -> bool {
        self.set_frame_variable(0, name, value)
    }

    pub(crate) fn set_frame_variable(&mut self, index: usize, name: &str, value: &str) -> bool {
        let Some(id) = self.visible_indices().nth(index) else {
            return false;
        };
        let frame = &mut self.trace[id];
        for (n, v) in &mut frame.variables {
            if n == name {
                *v = value.to_owned();
                return true;
            }
        }
        false
    }

    // ── Query helpers ─────────────────────────────────────────────────────

    /// Returns all recorded trace entries.
    pub fn all_frames(&self) -> &[TraceEntry] {
        &self.trace
    }

    /// Returns a simulated call stack from the current cursor position.
    /// Walks backwards through the trace to find distinct function frames.
    pub fn all_visible_frames(&self) -> Vec<&TraceEntry> {
        self.visible_indices().map(|id| &self.trace[id]).collect()
    }

    fn visible_indices(&self) -> impl Iterator<Item = usize> + '_ {
        let mut next = self.current_frame().map(|_| self.cursor);
        std::iter::from_fn(move || {
            let index = next?;
            let depth = self.trace[index].depth;
            next = if depth == 0 {
                None
            } else {
                self.trace[..index]
                    .iter()
                    .rposition(|frame| frame.depth < depth)
            };
            Some(index)
        })
    }

    /// Returns a list of variable names in scope at the current frame.
    /// Useful for providing debug-console completions.
    pub fn completions(&self) -> Vec<String> {
        self.current_frame()
            .map(|f| f.variables.iter().map(|(n, _)| n.clone()).collect())
            .unwrap_or_default()
    }

    /// Returns `true` when the cursor is at or past the last trace entry.
    pub fn is_finished(&self) -> bool {
        self.cursor >= self.trace.len()
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Checks whether `count` satisfies a hit-condition string.
/// Supported forms: `"5"` (== 5), `">5"`, `">=5"`, `"<5"`, `"<=5"`, `"==5"`, `"%3"` (every 3rd).
fn check_hit_condition(count: u64, cond: &str) -> bool {
    let cond = cond.trim();
    if cond.is_empty() {
        return true;
    }

    if let Some(rest) = cond.strip_prefix(">=") {
        rest.trim().parse::<u64>().map_or(true, |n| count >= n)
    } else if let Some(rest) = cond.strip_prefix(">") {
        rest.trim().parse::<u64>().map_or(true, |n| count > n)
    } else if let Some(rest) = cond.strip_prefix("<=") {
        rest.trim().parse::<u64>().map_or(true, |n| count <= n)
    } else if let Some(rest) = cond.strip_prefix("<") {
        rest.trim().parse::<u64>().map_or(true, |n| count < n)
    } else if let Some(rest) = cond.strip_prefix("==") {
        rest.trim().parse::<u64>().map_or(true, |n| count == n)
    } else if let Some(rest) = cond.strip_prefix('%') {
        rest.trim()
            .parse::<u64>()
            .map_or(true, |n| n > 0 && count.is_multiple_of(n))
    } else {
        // Plain number means == n.
        cond.parse::<u64>().map_or(true, |n| count == n)
    }
}

/// Evaluates a condition expression against the current variable snapshot.
/// Unknown variables do not satisfy a condition.
fn evaluate_condition(vars: &[(String, String)], expr: &str) -> bool {
    // Try simple comparisons first: "x > 5", "name == \"foo\""
    for op in &["==", "!=", ">=", "<=", ">", "<"] {
        if let Some(idx) = expr.find(op) {
            let lhs = expr[..idx].trim();
            let rhs = expr[idx + op.len()..].trim();
            if let Some(lhs_val) = find_var(vars, lhs) {
                return compare_values(&lhs_val, op, rhs);
            }
        }
    }
    // Fall back: if the expression is a variable name that is "true", fire.
    if let Some(val) = find_var(vars, expr.trim()) {
        return val == "true";
    }
    false
}

fn find_var(vars: &[(String, String)], name: &str) -> Option<String> {
    vars.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())
}

fn compare_values(lhs: &str, op: &str, rhs: &str) -> bool {
    // Try numeric comparison first.
    if let (Ok(l), Ok(r)) = (lhs.parse::<f64>(), rhs.parse::<f64>()) {
        return match op {
            "==" => (l - r).abs() < f64::EPSILON,
            "!=" => (l - r).abs() >= f64::EPSILON,
            ">" => l > r,
            ">=" => l >= r,
            "<" => l < r,
            "<=" => l <= r,
            _ => false,
        };
    }
    // String comparison (strip surrounding quotes from rhs if present).
    let rhs_clean = rhs.trim_matches('"');
    match op {
        "==" => lhs == rhs_clean,
        "!=" => lhs != rhs_clean,
        _ => false,
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    const SIMPLE_SRC: &str = "def main() -> i64 {\n    val x = 1\n    val y = 2\n    x + y\n}\n";

    fn started_session() -> DebugSession {
        let mut s = DebugSession::new();
        s.set_source(SIMPLE_SRC);
        s.start().expect("start failed");
        s
    }

    #[test]
    fn new_session_is_empty() {
        let s = DebugSession::new();
        assert_eq!(s.trace_len(), 0);
        assert!(s.current_frame().is_none());
        assert!(s.is_finished());
    }

    #[test]
    fn set_source_clears_trace() {
        let mut s = started_session();
        assert!(s.trace_len() > 0);
        s.set_source(SIMPLE_SRC);
        assert_eq!(s.trace_len(), 0);
    }

    #[test]
    fn start_populates_trace() {
        let s = started_session();
        assert!(s.trace_len() > 0);
        assert!(s.current_frame().is_some());
    }

    #[test]
    fn named_zero_argument_function_can_be_debug_entry() {
        let src = "def test_selected() -> i64 {\n    val selected = 7;\n    selected\n}\ndef main() -> i64 { 0 }\n";
        let mut session = DebugSession::new();
        session.set_source(src);
        session.set_entry_function(Some("test_selected"));
        session.start().expect("named debug entry should compile");

        assert!(
            session
                .all_frames()
                .iter()
                .any(|frame| frame.func_name == "test_selected"),
            "trace should execute the selected test entry"
        );
        assert!(
            session
                .all_frames()
                .iter()
                .all(|frame| frame.func_name != "main"),
            "main must not replace an explicitly selected entry"
        );
    }

    #[test]
    fn step_advances_cursor() {
        let mut s = started_session();
        let start = s.cursor();
        let advanced = s.step();
        assert!(advanced);
        assert_eq!(s.cursor(), start + 1);
    }

    #[test]
    fn step_back_returns_to_previous() {
        let mut s = started_session();
        s.step();
        let pos = s.cursor();
        let went_back = s.step_back();
        assert!(went_back);
        assert_eq!(s.cursor(), pos - 1);
    }

    #[test]
    fn step_back_at_start_returns_false() {
        let mut s = started_session();
        assert!(!s.step_back());
        assert_eq!(s.cursor(), 0);
    }

    #[test]
    fn continue_to_breakpoint_no_bp_returns_none() {
        let mut s = started_session();
        let result = s.continue_to_breakpoint();
        assert!(result.is_none());
        assert!(s.is_finished());
    }

    #[test]
    fn continue_to_breakpoint_hits_registered_bp() {
        let mut s = started_session();
        // Set breakpoints on every line — at least one should be hit.
        for line in 1..=5 {
            s.set_breakpoint(line, None);
        }
        // Restart cursor to beginning.
        s.set_source(SIMPLE_SRC);
        s.start().unwrap();
        let hit = s.continue_to_breakpoint();
        assert!(hit.is_some());
    }

    #[test]
    fn remove_breakpoint_prevents_stop() {
        let mut s = DebugSession::new();
        s.set_source(SIMPLE_SRC);
        for line in 1..=5 {
            s.set_breakpoint(line, None);
        }
        s.start().unwrap();
        // Remove all breakpoints, then continue should run to end.
        s.clear_breakpoints();
        let result = s.continue_to_breakpoint();
        assert!(result.is_none());
    }

    #[test]
    fn set_variable_updates_display_value() {
        let mut s = started_session();
        // Walk forward until we find a frame with variables.
        let has_vars = (0..s.trace_len()).any(|_| {
            s.step();
            s.current_frame()
                .map(|f| !f.variables.is_empty())
                .unwrap_or(false)
        });
        if !has_vars {
            return; // No named variables in this trace — skip.
        }
        if let Some(frame) = s.current_frame() {
            if let Some((name, _)) = frame.variables.first() {
                let name = name.clone();
                let ok = s.set_variable(&name, "999");
                assert!(ok);
                let updated = s.current_frame().unwrap();
                assert_eq!(
                    updated
                        .variables
                        .iter()
                        .find(|(n, _)| n == &name)
                        .unwrap()
                        .1,
                    "999"
                );
            }
        }
    }

    #[test]
    fn all_visible_frames_nonempty_when_running() {
        let s = started_session();
        let frames = s.all_visible_frames();
        assert!(!frames.is_empty());
    }

    #[test]
    fn step_over_skips_nested_frames() {
        let src = "def inner(x: i64) -> i64 { x + 1 }\ndef main() -> i64 { inner(5) }\n";
        let mut s = DebugSession::new();
        s.set_source(src);
        s.start().unwrap();
        let depth_before = s.current_frame().map(|f| f.depth).unwrap_or(0);
        let advanced = s.step_over();
        if advanced {
            let depth_after = s.current_frame().map(|f| f.depth).unwrap_or(0);
            assert!(depth_after <= depth_before);
        }
    }

    #[test]
    fn hit_condition_count_check() {
        assert!(super::check_hit_condition(5, ">4"));
        assert!(!super::check_hit_condition(3, ">4"));
        assert!(super::check_hit_condition(3, "==3"));
        assert!(super::check_hit_condition(6, "%3"));
        assert!(!super::check_hit_condition(5, "%3"));
        assert!(super::check_hit_condition(10, ">=10"));
        assert!(!super::check_hit_condition(9, ">=10"));
    }

    #[test]
    fn log_message_interpolation() {
        let vars = vec![("x".to_owned(), "42".to_owned())];
        assert_eq!(super::interpolate_log_message("x = {x}", &vars), "x = 42");
        assert_eq!(
            super::interpolate_log_message("no vars here", &vars),
            "no vars here"
        );
        assert_eq!(
            super::interpolate_log_message("{unknown}", &vars),
            "{unknown}"
        );
    }

    #[test]
    fn compare_values_numeric() {
        assert!(super::compare_values("10", ">", "5"));
        assert!(!super::compare_values("3", ">", "5"));
        assert!(super::compare_values("5", "==", "5"));
        assert!(super::compare_values("3.5", "<", "4.0"));
    }

    #[test]
    fn compare_values_string() {
        assert!(super::compare_values("hello", "==", "\"hello\""));
        assert!(!super::compare_values("hello", "==", "\"world\""));
        assert!(super::compare_values("abc", "!=", "\"xyz\""));
    }

    #[test]
    fn start_invalid_source_returns_error() {
        let mut s = DebugSession::new();
        s.set_source("def broken( -> { }");
        assert!(s.start().is_err());
        assert_eq!(s.trace_len(), 0);
    }

    #[test]
    fn test_trace_propagation_and_stack_depth() {
        let src = r#"
            def bar() -> i64 {
                val x = 2
                x
            }
            def foo() -> i64 {
                val y = bar()
                y
            }
            def main() -> i64 {
                val z = foo()
                z
            }
        "#;
        let mut s = DebugSession::new();
        s.set_source(src);
        s.start().unwrap();
        println!("TRACE: {:#?}", s.trace);

        let mut found_bar = false;
        let mut max_depth = 0;
        for _ in 0..s.trace_len() {
            if let Some(frame) = s.current_frame() {
                if frame.func_name == "bar" {
                    found_bar = true;
                    let visible = s.all_visible_frames();
                    assert!(visible.len() >= 3);
                    assert_eq!(visible[0].func_name, "bar");
                    assert_eq!(visible[1].func_name, "foo");
                    assert_eq!(visible[2].func_name, "main");
                }
                if frame.depth > max_depth {
                    max_depth = frame.depth;
                }
            }
            s.step();
        }
        assert!(found_bar);
        assert_eq!(max_depth, 2);
    }

    #[test]
    fn test_exception_message_on_runtime_error() {
        let src = r#"
            def main() -> i64 {
                panic("oops")
            }
        "#;
        let mut s = DebugSession::new();
        s.set_source(src);
        s.start().unwrap();
        assert!(s.exception_message.is_some());
        let msg = s.exception_message.as_ref().unwrap();
        assert!(msg.contains("panic") || msg.contains("oops"));
    }

    #[test]
    fn test_reverse_continue_hits_earlier_breakpoint_and_stops_at_start() {
        let src = r#"
            def main() -> i64 {
                var acc = 1
                acc = acc + 2
                acc = acc + 3
                acc = acc + 4
                acc
            }
        "#;
        let mut s = DebugSession::new();
        s.set_source(src);
        s.start().unwrap();
        s.set_breakpoint(4, None);
        s.set_breakpoint(6, None);

        let hit6 = s.continue_to_breakpoint();
        assert!(hit6.is_some());
        let first_hit_line = hit6.unwrap().line;
        if first_hit_line == 4 {
            let next_hit = s
                .continue_to_breakpoint()
                .expect("second breakpoint at line 6");
            assert_eq!(next_hit.line, 6);
        }

        let rev = s
            .reverse_continue()
            .expect("reverse continue hits earlier breakpoint at line 4");
        assert_eq!(rev.line, 4);

        let rev_start = s.reverse_continue();
        assert!(rev_start.is_none());
        assert_eq!(s.cursor, 0);
    }
}

/// Interpolates `{varname}` placeholders in a log-point message.
fn interpolate_log_message(msg: &str, vars: &[(String, String)]) -> String {
    let mut result = String::new();
    let mut chars = msg.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            let mut name = String::new();
            for ch in chars.by_ref() {
                if ch == '}' {
                    break;
                }
                name.push(ch);
            }
            if let Some(val) = find_var(vars, name.trim()) {
                result.push_str(&val);
            } else {
                result.push('{');
                result.push_str(&name);
                result.push('}');
            }
        } else {
            result.push(c);
        }
    }
    result
}
