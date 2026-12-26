//! Where `std.ui_layout` draws a line chart's points, and the values on its
//! axes (known-issues #188).
//!
//! `ChartSeries.xs` used to be ignored: points were spaced evenly by index
//! whatever their x values, so a series sampled unevenly was drawn as if it
//! were even. The functions are private, so this test lifts their own source
//! out of the embedded stdlib and runs it in a small program, on the native
//! backend and the interpreter.

use std::path::PathBuf;
use std::process::Command;

use iris::stdlib::stdlib_source;

/// The full text of the item that starts with `start`, by brace matching.
fn item_text(src: &str, start: &str) -> String {
    let at = src
        .find(&format!("\n{start}"))
        .unwrap_or_else(|| panic!("`{start}` not found in std.ui_layout"))
        + 1;
    let body = at + src[at..].find('{').expect("a body");
    let mut depth = 0usize;
    for (offset, ch) in src[body..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return src[at..=body + offset].to_string();
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced braces in `{start}`");
}

const ITEMS: [&str; 13] = [
    "def number_range(",
    "def is_plain_number(",
    "def all_whole(",
    "def series_x_range(",
    "def normalize_series_points(",
    "copy record AxisTicks {",
    "def axis_ticks(",
    "def axis_tick(",
    "def step_decimals(",
    "def axis_text(",
    "def axis_text_width(",
    "record ChartAxes {",
    "def chart_axes(",
];

const CHECKS: &str = r#"
def fmin(a: f64, b: f64) -> f64 { if a < b { a } else { b } }
def fmax(a: f64, b: f64) -> f64 { if a > b { a } else { b } }

def series(xs: list<f64>, ys: list<f64>) -> ChartSeries { return ChartSeries { xs: xs, ys: ys } }

def texts(t: &AxisTicks) -> str {
    val all: list<str> = list()
    for i in 0..t.count { push(all, axis_text(t, i)) }
    return join(all, " ")
}

/// The y axis of `lo..hi` in four steps, and the x axis in four.
def both(lo: f64, hi: f64) -> str {
    return texts(axis_ticks(lo, hi, 4, true, false)) + " | " + texts(axis_ticks(lo, hi, 4, false, false))
}

def same(got: str, want: str) -> unit { assert(got == want, f"got {got}, want {want}") }

def check_points() -> unit {
    val r = UiRect { x: 10.0, y: 20.0, w: 100.0, h: 50.0 }
    // Uneven xs: the middle point sits a tenth of the way along.
    val (px, py) = normalize_series_points(series(list(0.0, 1.0, 10.0), list(0.0, 5.0, 10.0)), r, 0.0, 10.0)
    assert(px[0] == 10.0 && px[1] == 20.0 && px[2] == 110.0)
    assert(py[0] == 70.0 && py[1] == 45.0 && py[2] == 20.0)
    // An axis that goes on past the values.
    val (_, wide) = normalize_series_points(series(list(), list(0.0, 5.0)), r, -10.0, 10.0)
    assert(wide[0] == 45.0 && wide[1] == 32.5)
    // xs in any order and offset from zero.
    val (qx, _) = normalize_series_points(series(list(150.0, 100.0, 200.0), list(1.0, 2.0, 3.0)), r, 1.0, 3.0)
    assert(qx[0] == 60.0 && qx[1] == 10.0 && qx[2] == 110.0)
    // No xs, xs of another length, or every x equal: even spacing.
    for xs in list(list(), list(0.0, 1.0), list(4.0, 4.0, 4.0)) {
        val (ex, _) = normalize_series_points(series(xs, list(0.0, 5.0, 10.0)), r, 0.0, 10.0)
        assert(ex[0] == 10.0 && ex[1] == 60.0 && ex[2] == 110.0)
    }
    // One point, and a flat series, stay inside the plot.
    val (sx, sy) = normalize_series_points(series(list(3.0), list(7.0)), r, 7.0, 7.0)
    assert(sx[0] == 10.0 && sy[0] == 70.0)
    // A value that is not a number has no place, and does not move the others.
    val zero = 0.0
    val gap = series(list(), list(2.0, zero / zero, 6.0, 1.0 / zero))
    assert(number_range(gap.ys).0 == 2.0 && number_range(gap.ys).1 == 6.0)
    val (gx, gy) = normalize_series_points(gap, r, 2.0, 6.0)
    assert(len(gx) == 2 && gx[1] > 76.6 && gx[1] < 76.7 && gy[1] == 20.0)
    assert(number_range(list()).1 == 1.0)
}

def check_ticks() -> unit {
    same(both(0.0, 10.0), "0 2.5 5.0 7.5 10.0 | 0 2.5 5.0 7.5 10.0")
    same(both(1.4, 3.1), "1.0 1.5 2.0 2.5 3.0 3.5 | 1.5 2.0 2.5 3.0")
    same(both(-37.0, 81.0), "-50 0 50 100 | 0 50")
    same(both(0.012, 0.049), "0.01 0.02 0.03 0.04 0.05 | 0.02 0.03 0.04")
    same(both(0.0, 0.3), "0 0.1 0.2 0.3 | 0 0.1 0.2 0.3")
    same(both(0.0, 8000.0), "0 2000 4000 6000 8000 | 0 2000 4000 6000 8000")
    same(both(0.0, 38000.0), "0 10K 20K 30K 40K | 0 10K 20K 30K")
    same(both(900000.0, 1900000.0), "0.75M 1.00M 1.25M 1.50M 1.75M 2.00M | 1.00M 1.25M 1.50M 1.75M")
    // Large values close together, such as times, are shown whole.
    same(both(1700000000.0, 1700000060.0), "1700000000 1700000020 1700000040 1700000060 | 1700000000 1700000020 1700000040 1700000060")
    same(both(0.0, 0.0000000081), "0 25e-10 50e-10 75e-10 100e-10 | 0 25e-10 50e-10 75e-10")
    same(both(0.0, 3.0e18), "0 1e18 2e18 3e18 | 0 1e18 2e18 3e18")
    // One value: room on both sides, but none below zero for a series of zeros.
    same(both(7.0, 7.0), "6.0 6.5 7.0 7.5 8.0 | 6.5 7.0 7.5")
    same(both(0.0, 0.0), "0 0.25 0.50 0.75 1.00 | 0 0.25 0.50 0.75 1.00")
    // Whole numbers get no ticks between them.
    same(texts(axis_ticks(0.0, 2.0, 8, false, true)), "0 1 2")
    same(texts(axis_ticks(0.0, 11.0, 4, false, true)), "0 5 10")
    assert(axis_ticks(-1.7e308, 1.7e308, 1, true, false).count == 0)
    // Every tick is within the axis, whatever the values.
    seed(7)
    for i in 0..400 {
        val size = pow(10.0, random() * 24.0 - 12.0)
        val lo = (random() - 0.5) * size
        val hi = lo + random() * size
        val want = 1 + i % 8
        val y = axis_ticks(lo, hi, want, true, false)
        val slack = y.step * 1.0e-5
        assert(y.count >= 2 && y.count <= want + 2, f"{lo} {hi} {want}: {y.count}")
        assert(y.first <= lo + slack && axis_tick(y, y.count - 1) >= hi - slack)
        assert(y.first > lo - y.step - slack && axis_tick(y, y.count - 1) < hi + y.step + slack)
        val x = axis_ticks(lo, hi, want, false, false)
        assert(x.count <= want + 1)
        if x.count > 0 { assert(x.first >= lo - slack && axis_tick(x, x.count - 1) <= hi + slack) }
    }
}

def check_axes() -> unit {
    val ys = list(3.0, 11.0, 7.0, 18.0)
    val area = UiRect { x: 100.0, y: 50.0, w: 300.0, h: 140.0 }
    val a = chart_axes(series(list(0.0, 10.0, 20.0, 60.0), ys.clone()), area)
    same(texts(a.y), "0 5 10 15 20")
    same(texts(a.x), "0 20 40 60")
    assert(a.lo == 0.0 && a.hi == 20.0)
    // Everything is inside the area: the texts left of the plot and below it.
    assert(a.plot.x == 120.0 && a.plot.x + a.plot.w < 400.0)
    assert(a.plot.y > 50.0 && a.plot.y + a.plot.h == 173.0)
    // The name of the x axis takes a line.
    val named = chart_axes(ChartSeries { xs: list(), ys: ys.clone(), x_label: "Time (s)" }, area)
    assert(named.plot.y + named.plot.h == 159.0)
    same(texts(named.x), "0 1 2 3")
    // Fewer texts where there is less room, and none in a very small chart.
    val narrow = chart_axes(series(list(0.0, 10.0, 20.0, 60.0), ys.clone()), UiRect { x: 0.0, y: 0.0, w: 130.0, h: 80.0 })
    same(texts(narrow.x), "0 50")
    val low = chart_axes(series(list(), ys.clone()), UiRect { x: 0.0, y: 0.0, w: 300.0, h: 50.0 })
    assert(low.x.count == 0 && low.y.count >= 2)
    val tiny = chart_axes(series(list(), ys.clone()), UiRect { x: 5.0, y: 0.0, w: 80.0, h: 30.0 })
    assert(tiny.x.count == 0 && tiny.y.count == 0 && tiny.plot.x == 5.0 && tiny.lo == 3.0 && tiny.hi == 18.0)
    // An empty series has axes too.
    same(texts(chart_axes(series(list(), list()), area).y), "0 1")
}

def main() -> i64 {
    check_points()
    check_ticks()
    check_axes()
    println("chart points ok")
    return 0
}
"#;

#[test]
fn line_chart_points_follow_xs_and_its_axes_have_round_values() {
    let layout = stdlib_source("ui_layout").expect("std.ui_layout source");
    let layout = layout.replace("\r\n", "\n");
    let items: Vec<String> = ITEMS.iter().map(|i| item_text(&layout, i)).collect();
    let src = format!("bring std.ui_layout\n\n{}\n{CHECKS}", items.join("\n\n"));
    let dir: PathBuf =
        std::env::temp_dir().join(format!("iris_chart_points_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let file = dir.join("chart_points.iris");
    std::fs::write(&file, &src).expect("write program");
    for force_interp in [false, true] {
        let backend = if force_interp {
            "interpreter"
        } else {
            "native"
        };
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iris"));
        cmd.env_remove("IRIS_FORCE_INTERP")
            .args(["--emit", "eval"])
            .arg(&file);
        if force_interp {
            cmd.env("IRIS_FORCE_INTERP", "1");
        }
        let out = cmd.output().expect("run iris");
        let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stdout.contains("chart points ok"),
            "[{backend}] exit {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}\nprogram:\n{src}",
            out.status.code()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
