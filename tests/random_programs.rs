//! Random programs with known answers.
//!
//! Both backends run the same IR passes, so a pass that changes what a
//! program does changes it on both, and comparing them shows nothing: a loop
//! counting by two printed every number (known-issues #251). Here each
//! program is also run by the small evaluator below, which shares no code
//! with the compiler.
//!
//! `IRIS_PROGRAM_SEEDS=1000..1200` runs other programs than the usual ones.

use std::fmt::Write as _;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

/// Every variable is an `i64` and is known by its number; `NAMES` has fewer
/// names than that, so inner variables often hide outer ones.
type Var = usize;

const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "g"];

enum Expr {
    Number(i64),
    Var(Var),
    Op(&'static str, Box<Expr>, Box<Expr>),
    /// `say(e)`: prints the value and gives it.
    Say(Box<Expr>),
    /// The number of elements of the function's list.
    Count,
    /// `(if e != 0 { a } else { b })`
    If(Box<Expr>, Box<Expr>, Box<Expr>),
}

enum Stmt {
    Declare(Var, Expr),
    Assign(Var, Expr),
    Push(Expr),
    Print(Expr),
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    For(Var, i64, Expr, Vec<Stmt>),
    /// `while v < limit && cond != 0`: `v` starts at the first number, and
    /// each pass begins by adding the second.
    While(Var, i64, i64, i64, Option<Expr>, Vec<Stmt>),
    LeaveLoop(&'static str),
    Return(Expr),
}

struct Writer<'r> {
    random: &'r mut Random,
    names: Vec<&'static str>,
    scope: Vec<(Var, bool)>,
    loops: usize,
    left: i64,
}

impl Writer<'_> {
    fn new_var(&mut self) -> Var {
        self.names.push(self.random.pick(&NAMES));
        self.names.len() - 1
    }

    /// A variable that can be named here: the last one of its name.
    fn seen(&mut self, mutable: bool) -> Option<Var> {
        let last = |at: usize| {
            let name = self.names[self.scope[at].0];
            !self.scope[at + 1..]
                .iter()
                .any(|(var, _)| self.names[*var] == name)
        };
        let known: Vec<Var> = (0..self.scope.len())
            .filter(|at| last(*at) && (!mutable || self.scope[*at].1))
            .map(|at| self.scope[at].0)
            .collect();
        (!known.is_empty()).then(|| self.random.pick(&known))
    }

    fn expr(&mut self, depth: u32) -> Expr {
        let part = |this: &mut Self| Box::new(this.expr(depth + 1));
        match self.random.below(if depth > 2 { 8 } else { 20 }) {
            0..=2 => Expr::Number(self.random.below(13) as i64),
            3..=6 => match self.seen(false) {
                Some(var) => Expr::Var(var),
                None => Expr::Number(3),
            },
            7 => Expr::Count,
            8..=15 => {
                let op = self
                    .random
                    .pick(&["+", "-", "+", "*", "/", "%", "<", "==", ">="]);
                let left = part(self);
                let right = match op {
                    "/" | "%" => Box::new(Expr::Number(2 + self.random.below(7) as i64)),
                    _ => part(self),
                };
                Expr::Op(op, left, right)
            }
            16 | 17 => Expr::Say(part(self)),
            _ => Expr::If(part(self), part(self), part(self)),
        }
    }

    /// A value small enough that sums and products of a few stay in range.
    fn small(&mut self) -> Expr {
        Expr::Op("%", Box::new(self.expr(0)), Box::new(Expr::Number(10007)))
    }

    fn body(&mut self, own: Option<(Var, bool)>) -> Vec<Stmt> {
        let outer = self.scope.len();
        self.scope.extend(own);
        let count = 1 + self.random.below(3);
        let body = (0..count).map(|_| self.stmt()).collect();
        self.scope.truncate(outer);
        body
    }

    fn stmt(&mut self) -> Stmt {
        self.left -= 1;
        let choice = if self.left < 0 {
            0
        } else {
            self.random.below(20)
        };
        match choice {
            0..=2 => Stmt::Print(self.expr(0)),
            3..=5 => {
                let value = self.small();
                let var = self.new_var();
                self.scope.push((var, true));
                Stmt::Declare(var, value)
            }
            6..=8 => match self.seen(true) {
                Some(var) => Stmt::Assign(var, self.small()),
                None => Stmt::Print(self.expr(0)),
            },
            9 => Stmt::Push(self.small()),
            10..=12 => {
                let cond = self.expr(0);
                let yes = self.body(None);
                let no = match self.random.chance(50) {
                    true => self.body(None),
                    false => Vec::new(),
                };
                Stmt::If(cond, yes, no)
            }
            13 | 14 => {
                let start = self.random.below(4) as i64;
                let end = match self.random.chance(60) {
                    true => Expr::Number(self.random.below(8) as i64),
                    false => Expr::Op("%", Box::new(self.expr(1)), Box::new(Expr::Number(6))),
                };
                let var = self.new_var();
                self.loops += 1;
                let body = self.body(Some((var, false)));
                self.loops -= 1;
                Stmt::For(var, start, end, body)
            }
            15..=17 => {
                let var = self.new_var();
                let start = self.random.below(5) as i64 - 2;
                let step = self.random.pick(&[1, 1, 2, 3]);
                let limit = self.random.below(9) as i64;
                self.scope.push((var, false));
                let cond = self.random.chance(30).then(|| self.expr(1));
                self.loops += 1;
                let body = self.body(None);
                self.loops -= 1;
                Stmt::While(var, start, step, limit, cond, body)
            }
            18 if self.loops > 0 => {
                let leave = Stmt::LeaveLoop(self.random.pick(&["break", "continue"]));
                Stmt::If(self.expr(1), vec![leave], Vec::new())
            }
            _ => match self.random.chance(30) {
                true => Stmt::If(self.expr(1), vec![Stmt::Return(self.small())], Vec::new()),
                false => Stmt::Print(self.expr(0)),
            },
        }
    }
}

// ── The program as IRIS source ──────────────────────────────────────────────

fn expr_text(expr: &Expr, names: &[&str]) -> String {
    let text = |e: &Expr| expr_text(e, names);
    match expr {
        Expr::Number(n) => n.to_string(),
        Expr::Var(var) => names[*var].to_string(),
        Expr::Op(op @ ("<" | "==" | ">="), a, b) => {
            format!("(if {} {op} {} {{ 1 }} else {{ 0 }})", text(a), text(b))
        }
        Expr::Op("*", a, b) => format!("(({} % 1000) * ({} % 1000))", text(a), text(b)),
        Expr::Op(op, a, b) => format!("({} {op} {})", text(a), text(b)),
        Expr::Say(e) => format!("say({})", text(e)),
        Expr::Count => "len(xs)".to_string(),
        Expr::If(c, a, b) => format!(
            "(if {} != 0 {{ {} }} else {{ {} }})",
            text(c),
            text(a),
            text(b)
        ),
    }
}

fn block_text(body: &[Stmt], names: &[&str], depth: usize, out: &mut String) {
    let pad = "    ".repeat(depth);
    let text = |e: &Expr| expr_text(e, names);
    for stmt in body {
        let _ = match stmt {
            Stmt::Declare(var, e) => writeln!(out, "{pad}var {} = {}", names[*var], text(e)),
            Stmt::Assign(var, e) => writeln!(out, "{pad}{} = {}", names[*var], text(e)),
            Stmt::Push(e) => writeln!(out, "{pad}push(xs, {})", text(e)),
            Stmt::Print(e) => writeln!(out, "{pad}println({})", text(e)),
            Stmt::LeaveLoop(how) => writeln!(out, "{pad}{how}"),
            Stmt::Return(e) => writeln!(out, "{pad}return {}", text(e)),
            Stmt::If(cond, yes, no) => {
                let _ = writeln!(out, "{pad}if {} != 0 {{", text(cond));
                block_text(yes, names, depth + 1, out);
                if !no.is_empty() {
                    let _ = writeln!(out, "{pad}}} else {{");
                    block_text(no, names, depth + 1, out);
                }
                writeln!(out, "{pad}}}")
            }
            Stmt::For(var, start, end, body) => {
                let _ = writeln!(out, "{pad}for {} in {start}..{} {{", names[*var], text(end));
                block_text(body, names, depth + 1, out);
                writeln!(out, "{pad}}}")
            }
            Stmt::While(var, start, step, limit, cond, body) => {
                let var = names[*var];
                let _ = writeln!(out, "{pad}var {var} = {start}");
                let cond = cond
                    .as_ref()
                    .map(|c| format!(" && {} != 0", text(c)))
                    .unwrap_or_default();
                let _ = writeln!(out, "{pad}while {var} < {limit}{cond} {{");
                let _ = writeln!(out, "{pad}    {var} = {var} + {step}");
                block_text(body, names, depth + 1, out);
                writeln!(out, "{pad}}}")
            }
        };
    }
}

// ── The same program, evaluated here ────────────────────────────────────────

enum Next {
    On,
    Break,
    Continue,
    Return(i64),
}

struct Machine {
    vars: Vec<i64>,
    count: i64,
    out: String,
}

impl Machine {
    fn value(&mut self, expr: &Expr) -> i64 {
        match expr {
            Expr::Number(n) => *n,
            Expr::Var(var) => self.vars[*var],
            Expr::Op(op, a, b) => {
                let (a, b) = (self.value(a), self.value(b));
                match *op {
                    "+" => a + b,
                    "-" => a - b,
                    "*" => (a % 1000) * (b % 1000),
                    "/" => a / b,
                    "%" => a % b,
                    "<" => i64::from(a < b),
                    "==" => i64::from(a == b),
                    _ => i64::from(a >= b),
                }
            }
            Expr::Say(e) => {
                let value = self.value(e);
                let _ = writeln!(self.out, "say {value}");
                value
            }
            Expr::Count => self.count,
            Expr::If(cond, yes, no) => match self.value(cond) {
                0 => self.value(no),
                _ => self.value(yes),
            },
        }
    }

    fn run(&mut self, body: &[Stmt]) -> Next {
        for stmt in body {
            let next = match stmt {
                Stmt::Declare(var, e) | Stmt::Assign(var, e) => {
                    self.vars[*var] = self.value(e);
                    Next::On
                }
                Stmt::Push(e) => {
                    self.value(e);
                    self.count += 1;
                    Next::On
                }
                Stmt::Print(e) => {
                    let value = self.value(e);
                    let _ = writeln!(self.out, "{value}");
                    Next::On
                }
                Stmt::If(cond, yes, no) => match self.value(cond) {
                    0 => self.run(no),
                    _ => self.run(yes),
                },
                Stmt::For(var, start, end, body) => {
                    let end = self.value(end);
                    let mut left = Next::On;
                    for i in *start..end {
                        self.vars[*var] = i;
                        match self.run(body) {
                            Next::On | Next::Continue => {}
                            Next::Break => break,
                            back => {
                                left = back;
                                break;
                            }
                        }
                    }
                    left
                }
                Stmt::While(var, start, step, limit, cond, body) => {
                    self.vars[*var] = *start;
                    let mut left = Next::On;
                    while self.vars[*var] < *limit
                        && cond.as_ref().map_or(1, |c| self.value(c)) != 0
                    {
                        self.vars[*var] += step;
                        match self.run(body) {
                            Next::On | Next::Continue => {}
                            Next::Break => break,
                            back => {
                                left = back;
                                break;
                            }
                        }
                    }
                    left
                }
                Stmt::LeaveLoop("break") => Next::Break,
                Stmt::LeaveLoop(_) => Next::Continue,
                Stmt::Return(e) => Next::Return(self.value(e)),
            };
            if !matches!(next, Next::On) {
                return next;
            }
        }
        Next::On
    }
}

/// The source of the program for `seed`, and what it prints.
fn program(seed: u64) -> (String, String) {
    let mut random = Random(seed);
    let mut source =
        String::from("def say(n: i64) -> i64 { println(\"say \" + to_str(n)); n }\n\n");
    let mut main = String::from("def main() -> i64 {\n");
    let mut printed = String::new();
    for f in 0..8 {
        let mut writer = Writer {
            names: vec!["a", "b"],
            scope: vec![(0, false), (1, false)],
            loops: 0,
            left: 14,
            random: &mut random,
        };
        let mut body = Vec::new();
        while writer.left > 0 {
            body.push(writer.stmt());
        }
        let result = writer.small();
        let names = std::mem::take(&mut writer.names);
        let _ = writeln!(source, "def f{f}(a: i64, b: i64) -> i64 {{");
        source.push_str("    val xs: list<i64> = list()\n");
        block_text(&body, &names, 1, &mut source);
        let _ = writeln!(source, "    {}\n}}\n", expr_text(&result, &names));
        for _ in 0..2 {
            let args = [random.below(25) as i64 - 5, random.below(10) as i64];
            let mut machine = Machine {
                vars: vec![0; names.len()],
                count: 0,
                out: String::new(),
            };
            machine.vars[..2].copy_from_slice(&args);
            let value = match machine.run(&body) {
                Next::Return(value) => value,
                _ => machine.value(&result),
            };
            let _ = writeln!(
                main,
                "    println(\"f{f} \" + to_str(f{f}({}, {})))",
                args[0], args[1]
            );
            let _ = writeln!(printed, "{}f{f} {value}", machine.out);
        }
    }
    let _ = writeln!(source, "{main}    0\n}}");
    printed.push_str("0\n");
    (source, printed)
}

/// What the compiled program for `seed` did wrong, if anything.
fn problem(seed: u64) -> Option<String> {
    let (source, wanted) = program(seed);
    let dir = std::env::temp_dir().join(format!("iris_random_{}_{seed}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temporary folder");
    let file = dir.join("main.iris");
    std::fs::write(&file, &source).expect("program written");
    let wrong = ["native", "interpreter"].into_iter().find_map(|backend| {
        let mut iris = Command::new(env!("CARGO_BIN_EXE_iris"));
        iris.args(["--max-steps", "50000000", "--emit", "eval"])
            .arg(&file)
            .env_remove("IRIS_FORCE_INTERP")
            .env_remove("IRIS_LEAK_CHECK");
        if backend == "interpreter" {
            iris.env("IRIS_FORCE_INTERP", "1");
        }
        let out = iris.output().expect("iris runs");
        let got = String::from_utf8_lossy(&out.stdout).replace('\r', "");
        if got == wanted {
            return None;
        }
        let line = got
            .lines()
            .zip(wanted.lines())
            .position(|(got, wanted)| got != wanted)
            .unwrap_or_else(|| got.lines().count().min(wanted.lines().count()));
        Some(format!(
            "seed {seed}, {backend}, line {}: {:?} instead of {:?}\n{}",
            line + 1,
            got.lines().nth(line),
            wanted.lines().nth(line),
            String::from_utf8_lossy(&out.stderr)
        ))
    });
    let _ = std::fs::remove_dir_all(&dir);
    wrong.map(|wrong| format!("{wrong}\n{source}"))
}

fn seeds() -> std::ops::Range<u64> {
    let Ok(text) = std::env::var("IRIS_PROGRAM_SEEDS") else {
        return 0..24;
    };
    let ends = text
        .split_once("..")
        .and_then(|(from, to)| Some(from.parse().ok()?..to.parse().ok()?));
    ends.unwrap_or_else(|| panic!("IRIS_PROGRAM_SEEDS is `{text}`, not like `1000..1200`"))
}

#[test]
fn random_programs_give_the_answers_worked_out_here() {
    let seeds = seeds();
    let next = AtomicU64::new(seeds.start);
    let wrong: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let mut wrong = Vec::new();
                    loop {
                        let seed = next.fetch_add(1, Ordering::Relaxed);
                        if seed >= seeds.end {
                            return wrong;
                        }
                        wrong.extend(problem(seed));
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("worker"))
            .collect()
    });
    assert!(
        wrong.is_empty(),
        "{} of {} programs went wrong; the first:\n{}",
        wrong.len(),
        seeds.end - seeds.start,
        wrong[0]
    );
}
