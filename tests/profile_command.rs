//! `iris profile`: what it measures, writes and returns.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct TestDir(PathBuf);

impl TestDir {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!("iris_prof_{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        TestDir(dir)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn profile(dir: &Path, args: &[&str]) -> (Output, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_iris"))
        .arg("profile")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run iris");
    let report = String::from_utf8_lossy(&out.stderr).into_owned();
    (out, report)
}

/// The calls and instructions of `function` in the table.
#[track_caller]
fn row(report: &str, function: &str) -> (u64, u64) {
    let cells: Vec<&str> = report
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .find(|cells| cells.first() == Some(&function))
        .unwrap_or_else(|| panic!("no row for {function}:\n{report}"));
    (
        cells[1].parse().unwrap(),
        cells.last().unwrap().parse().unwrap(),
    )
}

const SHAPES: &str = r#"pub trait Shape {
    def area(self) -> i64
}

pub record Square { side: i64 }

impl Shape for Square {
    def area(self) -> i64 {
        self.side * self.side
    }
}
"#;

const PROGRAM: &str = r#"bring "shapes.iris"

def spin(n: i64) -> i64 {
    var total = 0
    for i in 0..n {
        total = total + i % 7
    }
    total
}

def twice(f: |i64| -> i64, x: i64) -> i64 {
    f(f(x))
}

def down(n: i64) -> i64 {
    if n == 0 { 0 } else { 1 + down(n - 1) }
}

def main() -> i64 {
    var sum = 0
    for i in 0..5 {
        sum = sum + spin(2000)
    }
    sum = sum + down(9) + twice(|x: i64| spin(x), 10)
    val shape: dyn Shape = Square { side: 3 }
    println(f"area {shape.area()}")
    assert(sum > 0)
    0
}
"#;

#[test]
fn every_kind_of_call_is_measured() {
    let dir = TestDir::new(&[("shapes.iris", SHAPES), ("app.iris", PROGRAM)]);
    let (out, report) = profile(
        &dir.0,
        &["app.iris", "--svg", "flame.svg", "--folded", "stacks.txt"],
    );
    assert!(out.status.success(), "{report}");
    // The program's own output is apart from the report.
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "area 9");
    assert_eq!(row(&report, "main").0, 1);
    assert_eq!(row(&report, "spin").0, 7);
    assert_eq!(row(&report, "down").0, 10);
    assert_eq!(row(&report, "twice").0, 1);
    assert!(row(&report, "spin").1 > 5 * 2000, "{report}");
    assert!(report.contains("area"), "{report}");

    // `spin` does the work. The time of `main` is not its own.
    let folded = dir.read("stacks.txt");
    let own = |path: &str| -> u64 {
        folded
            .lines()
            .find_map(|line| line.strip_prefix(path)?.strip_prefix(' ')?.parse().ok())
            .unwrap_or_else(|| panic!("no stack {path}:\n{folded}"))
    };
    assert!(own("main;spin") > own("main"), "{folded}");
    let deepest = format!("main{}", ";down".repeat(10));
    own(&deepest);
    let svg = dir.read("flame.svg");
    assert!(svg.starts_with("<svg") && svg.trim_end().ends_with("</svg>"));
    assert!(svg.contains("<title>spin ("), "{svg}");
}

#[test]
fn a_program_that_does_not_return_is_reported_too() {
    let work =
        "def work() -> i64 {\n    var n = 0\n    for i in 0..100 { n = n + i }\n    n\n}\n\n";
    let dir = TestDir::new(&[
        (
            "leaves.iris",
            &format!("{work}def main() -> i64 {{\n    val n = work()\n    exit(3)\n    n\n}}\n"),
        ),
        (
            "fails.iris",
            &format!("{work}def main() -> i64 {{\n    assert(work() == 1)\n    0\n}}\n"),
        ),
        (
            "status.iris",
            &format!("{work}def main() -> i64 {{\n    assert(work() > 0)\n    7\n}}\n"),
        ),
    ]);
    for (file, status, says) in [
        ("leaves.iris", 3, ""),
        ("fails.iris", 101, "assertion failed: work() == 1"),
        ("status.iris", 7, ""),
    ] {
        let (out, report) = profile(&dir.0, &[file]);
        assert_eq!(out.status.code(), Some(status), "{file}: {report}");
        assert_eq!(row(&report, "work").0, 1, "{file}");
        assert!(report.contains(says), "{file}: {report}");
    }
}

#[test]
fn a_program_that_cannot_run_has_no_report() {
    let dir = TestDir::new(&[("bad.iris", "def main() -> i64 {\n    \"text\"\n}\n")]);
    let (out, report) = profile(&dir.0, &["bad.iris", "--svg", "flame.svg"]);
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert!(report.contains("bad.iris:2:5"), "{report}");
    assert!(!report.contains("IRIS Profile Report"), "{report}");
    assert!(!dir.0.join("flame.svg").exists());
    let (out, report) = profile(&dir.0, &["missing.iris"]);
    assert_eq!(out.status.code(), Some(1), "{report}");
}
