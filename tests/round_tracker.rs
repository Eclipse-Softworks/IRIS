//! `projects/round_tracker`: its own tests, with strict ownership and without a
//! leak, the whole demonstration against the truth, and two pictures of the window.
//! No test opens a camera.

use std::path::{Path, PathBuf};
use std::process::Command;

fn project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("projects/round_tracker")
}

fn iris(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_iris"))
        .current_dir(project())
        .env("IRIS_LEAK_CHECK", "1")
        .env("IRIS_NATIVE_TIMEOUT", "300")
        .args(args)
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

fn passes_its_tests(file: &str) {
    let (ok, text) = iris(&["--strict-ownership", "test", file]);
    assert!(ok && text.contains(" passed; 0 failed"), "{file}\n{text}");
}

#[test]
fn it_finds_round_things_only() {
    passes_its_tests("detect.iris");
    passes_its_tests("scene.iris");
}

#[test]
fn it_keeps_their_numbers() {
    passes_its_tests("track.iris");
}

#[test]
fn it_chooses_waits_and_searches() {
    passes_its_tests("pilot.iris");
}

#[test]
fn it_scores_and_measures_itself() {
    passes_its_tests("score.iris");
    passes_its_tests("timing.iris");
}

/// All 67 seconds, once clean and once with webcam noise before a cluttered wall:
/// OBJ-0199 to OBJ-0218, two or three at a time, no number lost behind the pillar or
/// outside the picture, no box on nothing, and bounds for drift and shaking.
#[test]
fn the_whole_demonstration_holds() {
    passes_its_tests("show.iris");
    passes_its_tests("bench.iris");
}

#[test]
fn the_benchmark_writes_its_figures() {
    let json = std::env::temp_dir().join(format!("iris-round-{}.json", std::process::id()));
    let to = json.to_str().unwrap();
    let (ok, text) = iris(&[
        "run",
        "bench.iris",
        "--",
        "--place",
        "soft",
        "--seconds",
        "5",
        "--json",
        to,
    ]);
    assert!(ok && text.contains("number kept while hidden"), "{text}");
    let figures: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    std::fs::remove_file(&json).unwrap();
    assert_eq!(figures[0]["pictures"], 150);
    assert_eq!(figures[0]["first_label"], "OBJ-0199");
    assert!(figures[0]["find_ms"].as_f64().unwrap() > 0.0);
}

#[test]
fn the_window_works() {
    passes_its_tests("app.iris");
    passes_its_tests("camera.iris");
    passes_its_tests("view.iris");
    passes_its_tests("main.iris");
}

#[test]
fn it_saves_a_picture_of_the_window() {
    for (name, options, expected) in [
        (
            "show",
            &["--seconds", "20"][..],
            "2 in view, 7 seen, 6 completed",
        ),
        (
            "balls",
            &["--balls", "--seconds", "3"][..],
            "4 in view, 4 seen",
        ),
    ] {
        let png =
            std::env::temp_dir().join(format!("iris-round-{}-{name}.png", std::process::id()));
        let to = png.to_str().unwrap();
        let (ok, text) =
            iris(&[&["run", "main.iris", "--", "--snapshot", to][..], options].concat());
        assert!(ok && text.contains(expected), "{text}");
        let bytes = std::fs::read(&png).unwrap();
        std::fs::remove_file(&png).unwrap();
        assert_eq!(bytes[..8], *b"\x89PNG\r\n\x1a\n");
        assert!(bytes.len() > 20_000, "{} bytes", bytes.len());
    }
}
