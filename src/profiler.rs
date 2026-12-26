//! `iris profile`: runs a program in the interpreter and measures each
//! function: calls, time with and without the functions it calls, and
//! instructions. Gives a table, folded stacks and a flame graph.
//!
//! Each thread of the program has a profiler of its own; the report adds them
//! up.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::error::Error;

/// Timing and count data for a single function.
#[derive(Debug, Clone, Default)]
pub struct FunctionProfile {
    /// Function name.
    pub name: String,
    /// Number of times this function was called.
    pub call_count: u64,
    /// Time from entry to exit in microseconds. A function that calls itself
    /// counts from its outermost call.
    pub total_us: u64,
    /// The part of `total_us` outside the functions that it calls.
    pub self_us: u64,
    /// Number of IR instructions executed in this function.
    pub instr_count: u64,
}

/// Accumulated profiling data for an entire program run.
#[derive(Debug, Clone, Default)]
pub struct ProfileResult {
    /// Per-function profiles, keyed by function name.
    pub functions: HashMap<String, FunctionProfile>,
    /// For each path of calls, as in `main;run;step`, the nanoseconds spent in
    /// its last function itself. The calls of a thread that the program started
    /// are under `[threads]`.
    pub folded_stacks: HashMap<String, u64>,
    /// Total program wall-clock time in microseconds.
    pub total_program_us: u64,
    /// Total number of IR instructions executed.
    pub total_instructions: u64,
    /// How many threads the program started.
    pub threads: u64,
    /// How long those ran, added up, in microseconds.
    pub threads_us: u64,
}

/// The box and the path of calls that all threads the program starts are under.
const THREADS: &str = "[threads]";

impl ProfileResult {
    /// Adds what was measured in a thread that the program started.
    fn add_thread(&mut self, thread: ProfileResult) {
        self.threads += 1;
        self.threads_us += thread.total_program_us;
        self.add(thread, |stack| format!("{THREADS};{stack}"));
    }

    /// Adds what was measured in the program's first thread, whose time is the
    /// program's.
    fn add_first(&mut self, first: ProfileResult) {
        self.total_program_us = first.total_program_us;
        self.add(first, |stack| stack);
    }

    fn add(&mut self, measured: ProfileResult, under: impl Fn(String) -> String) {
        for (name, more) in measured.functions {
            let f = self
                .functions
                .entry(name)
                .or_insert_with(|| FunctionProfile {
                    name: more.name,
                    ..Default::default()
                });
            f.call_count += more.call_count;
            f.total_us += more.total_us;
            f.self_us += more.self_us;
            f.instr_count += more.instr_count;
        }
        for (stack, ns) in measured.folded_stacks {
            *self.folded_stacks.entry(under(stack)).or_default() += ns;
        }
        self.total_instructions += measured.total_instructions;
    }
}

#[derive(Debug, Default)]
struct Function {
    name: String,
    calls: u64,
    total_ns: u64,
    self_ns: u64,
    instructions: u64,
    /// Its calls that have not returned.
    open: u32,
}

/// A function as reached through one path of calls.
#[derive(Debug)]
struct Node {
    function: usize,
    caller: Option<usize>,
    self_ns: u64,
}

#[derive(Debug)]
struct Call {
    node: usize,
    entered: Instant,
    in_callees_ns: u64,
}

/// Follows the calls of a program while it runs.
#[derive(Debug)]
pub struct Profiler {
    functions: Vec<Function>,
    by_name: HashMap<String, usize>,
    nodes: Vec<Node>,
    /// The node for a function called from a node.
    by_caller: HashMap<(Option<usize>, usize), usize>,
    stack: Vec<Call>,
    started: Instant,
    total_instructions: u64,
}

impl Default for Profiler {
    fn default() -> Self {
        Self::new()
    }
}

impl Profiler {
    pub fn new() -> Self {
        Self {
            functions: Vec::new(),
            by_name: HashMap::new(),
            nodes: Vec::new(),
            by_caller: HashMap::new(),
            stack: Vec::new(),
            started: Instant::now(),
            total_instructions: 0,
        }
    }

    /// Record a function entry.
    pub fn enter_function(&mut self, name: &str) {
        let function = match self.by_name.get(name) {
            Some(&known) => known,
            None => {
                self.functions.push(Function {
                    name: name.to_owned(),
                    ..Default::default()
                });
                self.by_name
                    .insert(name.to_owned(), self.functions.len() - 1);
                self.functions.len() - 1
            }
        };
        self.functions[function].calls += 1;
        self.functions[function].open += 1;
        let caller = self.stack.last().map(|call| call.node);
        let nodes = &mut self.nodes;
        let node = *self.by_caller.entry((caller, function)).or_insert_with(|| {
            nodes.push(Node {
                function,
                caller,
                self_ns: 0,
            });
            nodes.len() - 1
        });
        self.stack.push(Call {
            node,
            entered: Instant::now(),
            in_callees_ns: 0,
        });
    }

    /// Record the exit of the function entered last. Returns the microseconds
    /// spent in this call.
    pub fn exit_function(&mut self, name: &str) -> u64 {
        let Some(call) = self.stack.pop() else {
            return 0;
        };
        let elapsed = call.entered.elapsed().as_nanos() as u64;
        let own = elapsed.saturating_sub(call.in_callees_ns);
        let node = &mut self.nodes[call.node];
        node.self_ns += own;
        let function = &mut self.functions[node.function];
        debug_assert_eq!(function.name, name);
        function.self_ns += own;
        function.open -= 1;
        if function.open == 0 {
            function.total_ns += elapsed;
        }
        if let Some(caller) = self.stack.last_mut() {
            caller.in_callees_ns += elapsed;
        }
        elapsed / 1000
    }

    /// Record IR instruction execution.
    pub fn record_instruction(&mut self) {
        self.total_instructions += 1;
        if let Some(call) = self.stack.last() {
            self.functions[self.nodes[call.node].function].instructions += 1;
        }
    }

    /// Ends the calls that are still open, as when a program calls `exit`, and
    /// gives what was measured.
    pub fn finalize(&mut self) -> ProfileResult {
        while let Some(call) = self.stack.last() {
            let name = self.functions[self.nodes[call.node].function].name.clone();
            self.exit_function(&name);
        }
        let mut folded_stacks = HashMap::new();
        for node in &self.nodes {
            let mut path = vec![self.functions[node.function].name.as_str()];
            let mut caller = node.caller;
            while let Some(at) = caller {
                path.push(self.functions[self.nodes[at].function].name.as_str());
                caller = self.nodes[at].caller;
            }
            path.reverse();
            folded_stacks.insert(path.join(";"), node.self_ns);
        }
        let profile = |f: &Function| FunctionProfile {
            name: f.name.clone(),
            call_count: f.calls,
            total_us: f.total_ns / 1000,
            self_us: f.self_ns / 1000,
            instr_count: f.instructions,
        };
        ProfileResult {
            functions: self
                .functions
                .iter()
                .map(|f| (f.name.clone(), profile(f)))
                .collect(),
            folded_stacks,
            total_program_us: self.started.elapsed().as_micros() as u64,
            total_instructions: self.total_instructions,
            ..Default::default()
        }
    }
}

/// One box of the flame graph: a function, and what it called.
#[derive(Default)]
struct Flame<'a> {
    self_ns: u64,
    callees: BTreeMap<&'a str, Flame<'a>>,
}

impl Flame<'_> {
    fn total_ns(&self) -> u64 {
        self.self_ns + self.callees.values().map(Flame::total_ns).sum::<u64>()
    }

    fn depth(&self) -> u32 {
        self.callees
            .values()
            .map(|c| 1 + c.depth())
            .max()
            .unwrap_or(0)
    }

    /// Draws the callees from `x` on, each as wide as its share of the time.
    fn draw(&self, x: f64, depth: u32, page: &FlamePage, svg: &mut String) {
        const COLORS: [&str; 5] = ["#ff8a5c", "#ffa94d", "#ffc04d", "#ffd166", "#f7b267"];
        let mut x = x;
        for (name, callee) in &self.callees {
            let ns = callee.total_ns();
            let width = ns as f64 * page.per_ns;
            // Narrower boxes cannot be seen or pointed at.
            if width >= 0.5 {
                let y = page.height - 20 - (depth + 1) * ROW;
                let color = COLORS[name.bytes().map(usize::from).sum::<usize>() % COLORS.len()];
                let percent = width / WIDTH * 100.0;
                let time = format_time(ns / 1000);
                svg.push_str(&format!(
                    "<rect x='{x:.1}' y='{y}' width='{width:.1}' height='{}' fill='{color}' \
                     stroke='#fff' stroke-width='0.5'><title>{} ({time}, {percent:.1}%)</title></rect>\n",
                    ROW - 1,
                    escape_xml(name),
                ));
                if width > 40.0 {
                    let label = truncate_name(name, (width / 7.0) as usize);
                    svg.push_str(&format!(
                        "<text x='{:.1}' y='{}'>{}</text>\n",
                        x + 2.0,
                        y + 13,
                        escape_xml(&label)
                    ));
                }
                callee.draw(x, depth + 1, page, svg);
            }
            x += width;
        }
    }
}

const WIDTH: f64 = 1200.0;
/// The height of one call in the flame graph.
const ROW: u32 = 18;

struct FlamePage {
    height: u32,
    /// How wide a nanosecond is.
    per_ns: f64,
}

impl ProfileResult {
    /// One line for each path of calls, with the nanoseconds spent in its last
    /// function itself: the format of flamegraph.pl and speedscope.
    pub fn to_folded_stacks(&self) -> String {
        let mut lines: Vec<String> = self
            .folded_stacks
            .iter()
            .map(|(stack, ns)| format!("{stack} {ns}\n"))
            .collect();
        lines.sort();
        lines.concat()
    }

    /// Generate a human-readable summary table.
    pub fn summary(&self) -> String {
        const SHOWN: usize = 40;
        let mut funcs: Vec<&FunctionProfile> = self.functions.values().collect();
        funcs.sort_by(|a, b| (b.total_us, &a.name).cmp(&(a.total_us, &b.name)));
        let longest = funcs.iter().take(SHOWN).map(|f| f.name.chars().count());
        let names = longest.max().unwrap_or(0).clamp(30, 60);
        let line = "─".repeat(names + 56);
        let time = |us: u64| {
            let percent = us as f64 / self.total_program_us.max(1) as f64 * 100.0;
            format!("{} {percent:>5.1}%", format_time(us))
        };
        let threads = match self.threads {
            0 => String::new(),
            n => format!(
                "Threads started:    {n}, for {} together; their times are added to those below\n",
                format_time(self.threads_us)
            ),
        };
        let mut out = format!(
            "IRIS Profile Report (interpreter)\n\n\
             Total time:         {}\n\
             Total instructions: {}\n{threads}\n\
             {:<names$} {:>9} {:>17} {:>17} {:>9}\n{line}\n",
            format_time(self.total_program_us),
            self.total_instructions,
            "Function",
            "Calls",
            "Total",
            "Self",
            "Instrs"
        );
        for f in funcs.iter().take(SHOWN) {
            out.push_str(&format!(
                "{:<names$} {:>9} {:>17} {:>17} {:>9}\n",
                truncate_name(&f.name, names),
                f.call_count,
                time(f.total_us),
                time(f.self_us),
                f.instr_count,
            ));
        }
        if funcs.len() > SHOWN {
            let more = funcs.len() - SHOWN;
            out.push_str(&format!("({more} more; --folded writes all of them)\n"));
        }
        out
    }

    /// Generate an SVG flame graph (inline, no external tools needed). A box
    /// is as wide as the time from entry to exit, and stands on its caller.
    pub fn to_flame_svg(&self) -> String {
        let mut all = Flame::default();
        for (stack, ns) in &self.folded_stacks {
            let last = stack.split(';').fold(&mut all, |flame, name| {
                flame.callees.entry(name).or_default()
            });
            last.self_ns += ns;
        }
        let total = all.total_ns();
        let page = FlamePage {
            height: 60 + all.depth() * ROW,
            per_ns: WIDTH / total.max(1) as f64,
        };
        let mut svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='{WIDTH}' height='{}'>\n\
             <style>text{{font-family:monospace;font-size:11px;fill:#333}}</style>\n\
             <text x='10' y='20' style='font-size:14px;font-weight:bold'>IRIS Flame Graph: {}</text>\n",
            page.height,
            format_time(total / 1000)
        );
        all.draw(0.0, 0, &page, &mut svg);
        svg.push_str("</svg>\n");
        svg
    }
}

fn format_time(us: u64) -> String {
    if us >= 1_000_000 {
        format!("{:.3}s", us as f64 / 1_000_000.0)
    } else if us >= 1_000 {
        format!("{:.3}ms", us as f64 / 1_000.0)
    } else {
        format!("{us}µs")
    }
}

fn truncate_name(name: &str, max_len: usize) -> String {
    if name.chars().count() <= max_len {
        return name.to_owned();
    }
    let kept = name.chars().take(max_len.saturating_sub(3));
    kept.chain("...".chars()).take(max_len).collect()
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ---------------------------------------------------------------------------
// CLI: iris profile
// ---------------------------------------------------------------------------

/// What `iris profile` was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileOptions {
    pub file: PathBuf,
    /// Where to write the flame graph.
    pub svg: Option<PathBuf>,
    /// Where to write the folded stacks.
    pub folded: Option<PathBuf>,
    /// The interpreter's limits; 0 is none, and its own.
    pub max_steps: usize,
    pub max_depth: usize,
}

/// A run being measured, with where its results go.
struct Run {
    options: ProfileOptions,
    threads: Mutex<Threads>,
}

#[derive(Default)]
struct Threads {
    /// The profilers of the threads that still run, and which is the first's.
    running: Vec<(bool, Arc<Mutex<Profiler>>)>,
    /// What the others measured, added up.
    ended: ProfileResult,
    reported: bool,
}

/// One thread's part in a run.
struct Session {
    run: Arc<Run>,
    profiler: Arc<Mutex<Profiler>>,
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Session {
    fn new(run: Arc<Run>, first: bool) -> Self {
        let profiler = Arc::new(Mutex::new(Profiler::new()));
        let its_own = Arc::clone(&profiler);
        lock(&run.threads).running.push((first, its_own));
        Session { run, profiler }
    }
}

/// The thread ends.
impl Drop for Session {
    fn drop(&mut self) {
        let mut threads = lock(&self.run.threads);
        let at = threads
            .running
            .iter()
            .position(|(first, profiler)| !first && Arc::ptr_eq(profiler, &self.profiler));
        if let Some(at) = at.filter(|_| !threads.reported) {
            threads.running.swap_remove(at);
            let measured = lock(&self.profiler).finalize();
            threads.ended.add_thread(measured);
        }
    }
}

pub(crate) fn active() -> bool {
    SESSION.with_borrow(Option::is_some)
}

pub(crate) fn measure(event: impl FnOnce(&mut Profiler)) {
    SESSION.with_borrow(|session| {
        if let Some(session) = session {
            event(&mut lock(&session.profiler));
        }
    });
}

/// The run that this thread is part of, for a thread that it starts.
#[derive(Clone, Default)]
pub(crate) struct Joined(Option<Arc<Run>>);

pub(crate) fn here() -> Joined {
    Joined(SESSION.with_borrow(|session| session.as_ref().map(|s| Arc::clone(&s.run))))
}

impl Joined {
    /// Measures the thread that this is called in, until it ends.
    pub(crate) fn enter(self) {
        SESSION.set(self.0.map(|run| Session::new(run, false)));
    }
}

/// Reports the run being measured, if there is one. A program that calls
/// `exit` ends here, without a return from `main`, and maybe in another thread.
pub(crate) fn finish() -> std::io::Result<()> {
    let Some(run) = here().0 else {
        return Ok(());
    };
    // Held to the end: a second thread that calls `exit` waits for the report.
    let mut threads = lock(&run.threads);
    if std::mem::replace(&mut threads.reported, true) {
        return Ok(());
    }
    let mut result = std::mem::take(&mut threads.ended);
    for (first, profiler) in std::mem::take(&mut threads.running) {
        let measured = lock(&profiler).finalize();
        match first {
            true => result.add_first(measured),
            false => result.add_thread(measured),
        }
    }
    eprintln!("\n{}", result.summary());
    let write = |path: &PathBuf, what: &str, text: String| {
        std::fs::write(path, text).map_err(|e| {
            std::io::Error::new(e.kind(), format!("cannot write {}: {e}", path.display()))
        })?;
        eprintln!("wrote {what}: {}", path.display());
        Ok::<(), std::io::Error>(())
    };
    if let Some(path) = &run.options.svg {
        write(path, "flame graph", result.to_flame_svg())?;
    }
    if let Some(path) = &run.options.folded {
        write(path, "folded stacks", result.to_folded_stacks())?;
    }
    Ok(())
}

/// Runs the program and reports, also when it fails. Gives its exit status.
pub fn run_profile_command(options: ProfileOptions) -> Result<i32, Error> {
    let or = |limit: usize, default: usize| if limit == 0 { default } else { limit };
    let limits = crate::interp::InterpOptions {
        max_steps: or(options.max_steps, usize::MAX),
        max_depth: or(options.max_depth, crate::INTERP_DEFAULT_MAX_DEPTH),
    };
    // Without inlining, so that each function of the source is one here.
    let (module, _) = crate::compile_file_to_module_debug(&options.file)?;
    let func = crate::eval_entry(&module).ok_or_else(|| {
        Error::Codegen(crate::error::CodegenError::Unsupported {
            backend: "interpreter".into(),
            detail: "there is no function without parameters to profile".into(),
        })
    })?;
    crate::interp::print_at_once();
    crate::with_compiler_stack(module.source.clone(), || {
        let run = Arc::new(Run {
            options,
            threads: Mutex::default(),
        });
        SESSION.set(Some(Session::new(run, true)));
        let mut interp = crate::interp::Interpreter::new(Some(&module), limits, 0);
        let result = interp.run_program(func, &[]);
        let reported = finish();
        SESSION.set(None);
        reported.map_err(Error::Io)?;
        Ok(match result.map_err(Error::Interp)?.first() {
            Some(crate::interp::IrValue::I64(code)) if *code != 0 => {
                (code.rem_euclid(256) as i32).max(1)
            }
            _ => 0,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_profiler_basic() {
        let mut p = Profiler::new();
        p.enter_function("main");
        p.record_instruction();
        p.record_instruction();
        p.record_instruction();
        p.exit_function("main");
        let result = p.finalize();
        assert_eq!(result.functions["main"].call_count, 1);
        assert_eq!(result.functions["main"].instr_count, 3);
        assert_eq!(result.total_instructions, 3);
    }

    #[test]
    fn test_profiler_nested_calls() {
        let mut p = Profiler::new();
        p.enter_function("main");
        p.record_instruction();
        p.enter_function("helper");
        p.record_instruction();
        p.record_instruction();
        p.exit_function("helper");
        p.record_instruction();
        p.exit_function("main");
        let result = p.finalize();
        assert_eq!(result.functions["main"].call_count, 1);
        assert_eq!(result.functions["helper"].call_count, 1);
        assert_eq!(result.functions["main"].instr_count, 2);
        assert_eq!(result.functions["helper"].instr_count, 2);
    }

    #[test]
    fn test_folded_stacks_format() {
        let mut p = Profiler::new();
        p.enter_function("main");
        p.enter_function("compute");
        p.exit_function("compute");
        p.exit_function("main");
        let result = p.finalize();
        let folded = result.to_folded_stacks();
        assert!(
            folded.contains("main;compute"),
            "folded stacks should contain 'main;compute': {}",
            folded
        );
    }

    #[test]
    fn test_summary_contains_function_names() {
        let mut p = Profiler::new();
        p.enter_function("factorial");
        p.record_instruction();
        p.exit_function("factorial");
        let result = p.finalize();
        let summary = result.summary();
        assert!(summary.contains("factorial"));
        assert!(summary.contains("IRIS Profile Report"));
    }

    #[test]
    fn test_flame_svg_valid() {
        let mut p = Profiler::new();
        p.enter_function("main");
        p.enter_function("inner");
        p.exit_function("inner");
        p.exit_function("main");
        let result = p.finalize();
        let svg = result.to_flame_svg();
        assert!(svg.starts_with("<svg"));
        assert!(svg.contains("</svg>"));
    }

    #[test]
    fn time_belongs_to_the_function_that_spends_it() {
        let wait = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
        let mut p = Profiler::new();
        p.enter_function("main");
        wait(5);
        for _ in 0..2 {
            p.enter_function("slow");
            wait(20);
            p.exit_function("slow");
        }
        p.enter_function("again");
        p.enter_function("again");
        wait(20);
        // The program ends here, with three calls open.
        let result = p.finalize();
        let of = |name: &str| &result.functions[name];
        assert!(of("slow").self_us >= 40_000);
        assert_eq!(of("slow").self_us, of("slow").total_us);
        assert!(of("main").self_us >= 5_000);
        let slow_and_again = of("slow").total_us + of("again").total_us;
        assert!(of("main").total_us >= slow_and_again + of("main").self_us - 2);
        // Once, not once for each of its open calls.
        assert!(of("again").total_us <= result.total_program_us - of("slow").total_us);
        assert!(result.folded_stacks["main;again;again"] >= 20_000_000);
    }

    #[test]
    fn a_flame_is_as_wide_as_its_time() {
        let mut result = ProfileResult::default();
        for (stack, ns) in [
            ("main", 100),
            ("main;a", 300),
            ("main;b", 0),
            ("main;b;c<é>", 600),
        ] {
            result.folded_stacks.insert(stack.to_owned(), ns);
        }
        let svg = result.to_flame_svg();
        for (name, x, width) in [
            ("main", 0.0, 1200.0),
            ("a", 0.0, 360.0),
            ("b", 360.0, 720.0),
            ("c&lt;é&gt;", 360.0, 720.0),
        ] {
            let line = svg
                .lines()
                .find(|l| l.contains(&format!("<title>{name} (")));
            let line = line.unwrap_or_else(|| panic!("no box for {name}: {svg}"));
            let place = format!("x='{x:.1}'");
            assert!(line.contains(&place), "{line}");
            assert!(line.contains(&format!("width='{width:.1}'")), "{line}");
        }
        assert_eq!(truncate_name("déjà_vu_encore", 9), "déjà_v...");
    }

    #[test]
    fn test_format_time() {
        assert_eq!(format_time(500), "500µs");
        assert_eq!(format_time(1500), "1.500ms");
        assert_eq!(format_time(1_500_000), "1.500s");
    }
}
