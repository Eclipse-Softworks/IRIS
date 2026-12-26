//! Where `std.ui_layout` draws a line chart's points (known-issues #188).
//!
//! `ChartSeries.xs` used to be ignored: points were spaced evenly by index
//! whatever their x values, so a series sampled unevenly was drawn as if it
//! were even. The mapping lives in the private `normalize_series_points`, so
//! this test lifts that function's own source out of the embedded stdlib and
//! runs it in a small program, on the native backend and the interpreter.

use std::path::PathBuf;
use std::process::Command;

use iris::stdlib::stdlib_source;

/// The full text of `def name(...) { ... }` in `src`, by brace matching.
fn function_text(src: &str, name: &str) -> String {
    let start = src
        .find(&format!("\ndef {name}("))
        .unwrap_or_else(|| panic!("`{name}` not found in std.ui_layout"))
        + 1;
    let body = start + src[start..].find('{').expect("function body");
    let mut depth = 0usize;
    for (offset, ch) in src[body..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return src[start..=body + offset].to_string();
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced braces in `{name}`");
}

#[test]
fn line_chart_points_follow_xs_and_fall_back_to_even_spacing() {
    let layout = stdlib_source("ui_layout").expect("std.ui_layout source");
    let points = function_text(layout, "normalize_series_points");
    let src = format!(
        r#"bring std.ui_layout

def fmin(a: f64, b: f64) -> f64 {{ if a < b {{ a }} else {{ b }} }}
def fmax(a: f64, b: f64) -> f64 {{ if a > b {{ a }} else {{ b }} }}

{points}

def main() -> i64 {{
    val r = UiRect {{ x: 10.0, y: 20.0, w: 100.0, h: 50.0 }}
    // Uneven xs: the middle point sits a tenth of the way along.
    val (px, py) = normalize_series_points(ChartSeries {{ xs: list(0.0, 1.0, 10.0), ys: list(0.0, 5.0, 10.0) }}, r)
    assert(px[0] == 10.0 && px[1] == 20.0 && px[2] == 110.0)
    assert(py[0] == 70.0 && py[1] == 45.0 && py[2] == 20.0)
    // xs in any order and offset from zero.
    val (qx, _qy) = normalize_series_points(ChartSeries {{ xs: list(150.0, 100.0, 200.0), ys: list(1.0, 2.0, 3.0) }}, r)
    assert(qx[0] == 60.0 && qx[1] == 10.0 && qx[2] == 110.0)
    // No xs, xs of another length, or every x equal: even spacing.
    for xs in list(list(), list(0.0, 1.0), list(4.0, 4.0, 4.0)) {{
        val (ex, _ey) = normalize_series_points(ChartSeries {{ xs: xs, ys: list(0.0, 5.0, 10.0) }}, r)
        assert(ex[0] == 10.0 && ex[1] == 60.0 && ex[2] == 110.0)
    }}
    // One point, and a flat series, stay inside the plot.
    val (sx, sy) = normalize_series_points(ChartSeries {{ xs: list(3.0), ys: list(7.0) }}, r)
    assert(sx[0] == 10.0 && sy[0] == 70.0)
    println("chart points ok")
    return 0
}}
"#
    );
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
