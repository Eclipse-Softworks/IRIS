//! Writes to record fields, on both backends, in programs made up at random.
//!
//! Native code changes a record where it is if nothing else refers to it
//! (`src/codegen/field_writes.rs`), and nobody may be able to tell. So the
//! programs here write to fields at every depth, through `&mut`, in lists, in
//! variables and in program state, and keep copies of the records all the
//! while. Native code must print what the interpreter does without any
//! optimisation, and must not leak.
//!
//! `IRIS_DIFF_SEEDS=from..to` runs other seeds (default 1..5). A failing
//! program is kept in target/difftest/.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

const START: &str = r#"
copy record Leaf { x: i64, f: f64 }
record Mid { name: str, n: i64, leaf: Leaf, gains: [i64; 3], words: [str; 2] }
record Top { mid: Mid, other: Mid, items: list<Mid>, count: i64, tag: str, note: option<str> }

def show_mid(m: &Mid) -> str {
    val gains = to_str(m.gains[0]) + "," + to_str(m.gains[1]) + "," + to_str(m.gains[2])
    return m.name + ":" + to_str(m.n) + ":" + to_str(m.leaf.x) + ":" + to_str(m.leaf.f) + ":" + gains + m.words[0] + m.words[1]
}

def show(t: &Top) -> str {
    var s = "[" + show_mid(t.mid) + " " + show_mid(t.other) + " " + to_str(t.count) + t.tag
    for i in 0..len(t.items) { s = s + " " + show_mid(t.items[i]) }
    val note = when t.note { some(n) => n.clone(), none => "-" }
    return s + " " + note + "]"
}

def new_mid(name: str, n: i64) -> Mid {
    return Mid { name: name, n: n, leaf: Leaf { x: n, f: 0.5 }, gains: [n, 1, 2], words: ["y" + to_str(n), "z"] }
}

def new_top(n: i64) -> Top {
    val items: list<Mid> = list()
    for i in 0..3 { push(items, new_mid("i" + to_str(i), n + i)) }
    return Top { mid: new_mid("m", n), other: new_mid("o", n + 2), items: items, count: n, tag: "t", note: none }
}

// Keeps numbers and texts short, however often a program changes them.
def small(n: i64) -> i64 { return n % 1000 }

def short(s: str) -> str { return if len(s) > 12 { slice(s, len(s) - 6, len(s)) } else { s } }

var state: Top = new_top(3)
"#;

struct Gen {
    seed: u64,
    out: String,
    names: usize,
    /// Functions written so far: each takes `(t: &mut Top, k: i64)`.
    functions: usize,
}

/// What the statements of a function can use.
#[derive(Clone)]
struct Scope {
    tops: Vec<String>,
    mids: Vec<String>,
    ints: Vec<String>,
    /// Lists that copies are put in, if there are any.
    saved: bool,
}

impl Gen {
    fn below(&mut self, n: usize) -> usize {
        self.seed ^= self.seed >> 12;
        self.seed ^= self.seed << 25;
        self.seed ^= self.seed >> 27;
        (self.seed.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }

    fn pick(&mut self, of: &[String]) -> String {
        of[self.below(of.len())].clone()
    }

    fn name(&mut self, prefix: &str) -> String {
        self.names += 1;
        format!("{prefix}{}", self.names)
    }

    fn top(&mut self, scope: &Scope) -> String {
        self.pick(&scope.tops)
    }

    /// Somewhere a `Mid` is.
    fn mid(&mut self, scope: &Scope) -> String {
        if !scope.mids.is_empty() && self.below(3) == 0 {
            return self.pick(&scope.mids);
        }
        let top = self.top(scope);
        match self.below(4) {
            0 => format!("{top}.mid"),
            1 => format!("{top}.other"),
            2 => format!("{top}.items[{}]", self.below(3)),
            _ => format!("{top}.items[{} % 3]", self.index(scope)),
        }
    }

    /// A variable that is never negative.
    fn index(&mut self, scope: &Scope) -> String {
        self.pick(&scope.ints)
    }

    fn int(&mut self, scope: &Scope) -> String {
        match self.below(7) {
            0 => self.below(50).to_string(),
            1 | 2 => self.pick(&scope.ints),
            3 => format!("{}.n", self.mid(scope)),
            4 => format!("{}.leaf.x", self.mid(scope)),
            5 => format!("{}.gains[{}]", self.mid(scope), self.below(3)),
            _ => format!("{}.count", self.top(scope)),
        }
    }

    fn sum(&mut self, scope: &Scope) -> String {
        let (a, b) = (self.int(scope), self.int(scope));
        format!("small({a} + {b})")
    }

    fn text(&mut self, scope: &Scope) -> String {
        let a = match self.below(3) {
            0 => format!("{}.tag", self.top(scope)),
            1 => format!("{}.name", self.mid(scope)),
            _ => format!("\"s{}\"", self.below(9)),
        };
        let b = self.int(scope);
        format!("short({a} + to_str({b}))")
    }

    fn statements(&mut self, scope: &mut Scope, indent: usize, count: usize) {
        for _ in 0..count {
            self.statement(scope, indent);
        }
    }

    fn statement(&mut self, scope: &mut Scope, indent: usize) {
        let pad = "    ".repeat(indent);
        let line = match self.below(26) {
            0 | 1 => format!("{}.count = {}", self.top(scope), self.sum(scope)),
            2..=4 => format!("{}.n = {}", self.mid(scope), self.sum(scope)),
            5 | 6 => format!("{}.leaf.x = {}", self.mid(scope), self.sum(scope)),
            7 => {
                let mid = self.mid(scope);
                format!("{mid}.leaf.f = {mid}.leaf.f + 0.25")
            }
            8 => {
                let (mid, from) = (self.mid(scope), self.mid(scope));
                format!("{mid}.leaf = {from}.leaf")
            }
            9 => {
                let (mid, x) = (self.mid(scope), self.sum(scope));
                format!("{mid}.leaf = Leaf {{ x: {x}, f: {mid}.leaf.f }}")
            }
            10 | 11 => format!("{}.name = {}", self.mid(scope), self.text(scope)),
            12 => format!("{}.tag = {}", self.top(scope), self.text(scope)),
            13 => format!("{}.note = some({})", self.top(scope), self.text(scope)),
            14 => {
                let (mid, i, v) = (self.mid(scope), self.below(3), self.sum(scope));
                format!("{mid}.gains[{i}] = {v}")
            }
            15 => {
                let (mid, a, b) = (self.mid(scope), self.sum(scope), self.sum(scope));
                format!("{mid}.gains = [{a}, {b}, 7]")
            }
            16 | 17 => format!("{} = {}.clone()", self.mid(scope), self.mid(scope)),
            18 if scope.saved => format!("push(tops, {}.clone())", self.top(scope)),
            19 if scope.saved => format!("push(mids, {}.clone())", self.mid(scope)),
            18 | 19 => {
                let from = self.mid(scope);
                let name = self.name("q");
                scope.mids.push(name.clone());
                format!("var {name} = {from}.clone()")
            }
            22 => {
                let (mid, i, v) = (self.mid(scope), self.below(2), self.text(scope));
                format!("{mid}.words[{i}] = {v}")
            }
            23 => {
                let (mid, a) = (self.mid(scope), self.text(scope));
                format!("{mid}.words = [{a}, \"w\"]")
            }
            20 if indent < 4 => {
                let i = self.name("at");
                let times = 2 + self.below(3);
                writeln!(self.out, "{pad}for {i} in 0..{times} {{").unwrap();
                let mut inner = scope.clone();
                inner.ints.push(i);
                let count = 1 + self.below(4);
                self.statements(&mut inner, indent + 1, count);
                "}".into()
            }
            21 if indent < 4 => {
                let (a, b) = (self.int(scope), self.int(scope));
                writeln!(self.out, "{pad}if {a} < {b} {{").unwrap();
                let count = 1 + self.below(3);
                self.statements(&mut scope.clone(), indent + 1, count);
                writeln!(self.out, "{pad}}} else {{").unwrap();
                let count = 1 + self.below(2);
                self.statements(&mut scope.clone(), indent + 1, count);
                "}".into()
            }
            _ if self.functions > 0 => {
                // The state is changed in the functions themselves.
                let own: Vec<String> = scope
                    .tops
                    .iter()
                    .filter(|t| *t != "state")
                    .cloned()
                    .collect();
                let (f, top) = (self.below(self.functions), self.pick(&own));
                let k = self.index(scope);
                let pass = if top == "t" {
                    "t".to_owned()
                } else {
                    format!("&mut {top}")
                };
                format!("change{f}({pass}, {k})")
            }
            _ => format!("{}.count = 1", self.top(scope)),
        };
        writeln!(self.out, "{pad}{line}").unwrap();
    }

    /// A function that changes what it is given and the state.
    fn change(&mut self) {
        let mut scope = Scope {
            tops: vec!["t".into(), "t".into(), "state".into()],
            mids: Vec::new(),
            ints: vec!["k".into()],
            saved: false,
        };
        writeln!(
            self.out,
            "\ndef change{}(t: &mut Top, k: i64) -> unit {{",
            self.functions
        )
        .unwrap();
        // Few calls of calls, or the program would run for too long.
        let count = 4 + self.below(6);
        self.statements(&mut scope, 1, count);
        writeln!(self.out, "}}").unwrap();
        self.functions += 1;
    }

    /// A function with variables of its own, that prints all there is.
    fn run(&mut self, index: usize) {
        let mut scope = Scope {
            tops: vec!["a".into(), "b".into(), "state".into()],
            mids: Vec::new(),
            ints: vec!["k".into()],
            saved: true,
        };
        writeln!(
            self.out,
            "\ndef run{index}(k: i64) -> unit {{\n    var a = new_top(k)\n    var b = a.clone()\n    \
             val tops: list<Top> = list()\n    val mids: list<Mid> = list()"
        )
        .unwrap();
        let count = 10 + self.below(10);
        self.statements(&mut scope, 1, count);
        writeln!(
            self.out,
            "    println(\"run{index} \" + show(a) + show(b) + show(state))\n    \
             for i in 0..len(tops) {{ println(show(tops[i])) }}\n    \
             for i in 0..len(mids) {{ println(show_mid(mids[i])) }}"
        )
        .unwrap();
        for mid in scope.mids {
            writeln!(self.out, "    println(show_mid({mid}))").unwrap();
        }
        writeln!(self.out, "}}").unwrap();
    }
}

fn program(seed: u64) -> String {
    let mut g = Gen {
        seed: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
        out: format!("// Generated by tests/field_writes.rs, seed {seed}.\n{START}"),
        names: 0,
        functions: 0,
    };
    for _ in 0..4 {
        g.change();
    }
    let runs = 12;
    for i in 0..runs {
        g.run(i);
    }
    writeln!(g.out, "\ndef main() -> i64 {{").unwrap();
    for i in 0..runs {
        writeln!(g.out, "    run{i}({})", i % 5).unwrap();
    }
    writeln!(g.out, "    return 0\n}}").unwrap();
    g.out
}

fn run(path: &Path, interpreter: bool) -> Result<String, String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_iris"));
    command.args(["--emit", "eval", "--max-steps", "100000000"]);
    command.arg(path).env("IRIS_LEAK_CHECK", "1");
    if interpreter {
        // Without optimisations: an error in one would be the same on both.
        command.env("IRIS_FORCE_INTERP", "1");
        command.env("IRIS_OPTIMIZE", "0");
    }
    let out = command.output().map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    if out.status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let last: Vec<&str> = stderr.lines().take(12).collect();
    Err(format!("{}\n{}", last.join("\n"), stdout.len()))
}

fn seeds() -> std::ops::Range<u64> {
    std::env::var("IRIS_DIFF_SEEDS")
        .ok()
        .and_then(|s| {
            let (from, to) = s.split_once("..")?;
            Some(from.parse().ok()?..to.parse().ok()?)
        })
        .unwrap_or(1..5)
}

/// What is wrong with the program of `seed`, if anything.
fn check(seed: u64, dir: &Path) -> Option<String> {
    let path = dir.join(format!("fields{seed}.iris"));
    std::fs::write(&path, program(seed)).unwrap();
    let (expected, native) = (run(&path, true), run(&path, false));
    let wrong = match (expected, native) {
        (Ok(a), Ok(b)) if a == b => {
            assert!(a.lines().count() > 12, "seed {seed} prints too little: {a}");
            let _ = std::fs::remove_file(&path);
            return None;
        }
        (Ok(a), Ok(b)) => {
            let at = a.lines().zip(b.lines()).position(|(x, y)| x != y);
            let at = at.unwrap_or(a.lines().count().min(b.lines().count()));
            format!(
                "line {} differs\n  interpreter: {:?}\n  native:      {:?}",
                at + 1,
                a.lines().nth(at),
                b.lines().nth(at)
            )
        }
        (a, b) => format!(
            "interpreter: {}\nnative: {}",
            a.err().unwrap_or_else(|| "ok".into()),
            b.err().unwrap_or_else(|| "ok".into())
        ),
    };
    Some(format!("seed {seed} ({}): {wrong}", path.display()))
}

#[test]
fn writes_to_fields_are_the_same_on_both_backends() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/difftest");
    std::fs::create_dir_all(&dir).unwrap();
    let left = std::sync::Mutex::new(seeds());
    let wrong = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| loop {
                let Some(seed) = left.lock().unwrap().next() else {
                    return;
                };
                if let Some(found) = check(seed, &dir) {
                    wrong.lock().unwrap().push(found);
                }
            });
        }
    });
    let wrong = wrong.into_inner().unwrap();
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}
