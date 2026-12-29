//! `iris evolve-live` on projects/evolving_cart_controller: a cart keeps
//! running while its controller is replaced under the seven gates.

use std::path::{Path, PathBuf};
use std::process::Command;

use iris::codegen::llvm_orc::is_orc_jit_available;
use iris::evolution::audit::{read_verified_records, EvolutionEventKind};
use iris::evolution::sha256_hex;

fn project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("projects/evolving_cart_controller")
}

fn run(name: &str, extra: &[&str]) -> (String, PathBuf) {
    let dir = std::env::temp_dir().join(format!("iris_evolve_live_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = project();
    let constitution = p.join("constitution.txt");
    let hash = sha256_hex(&std::fs::read(&constitution).unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_iris"))
        .env("IRIS_LEAK_CHECK", "1")
        .arg("evolve-live")
        .arg("--plant")
        .arg(p.join("plant.iris"))
        .arg("--baseline")
        .arg(p.join("baseline.iris"))
        .arg("--cases")
        .arg(p.join(if extra.contains(&"--training-cases") {
            "held_out.json"
        } else {
            "cases.json"
        }))
        .arg("--constitution")
        .arg(&constitution)
        .arg("--constitution-sha256")
        .arg(&hash)
        .arg("--audit")
        .arg(dir.join("audit.jsonl"))
        .arg("--audit-head")
        .arg(dir.join("audit.head.json"))
        .args([
            "--min-output=-10",
            "--max-output",
            "10",
            "--setpoints",
            "1,5,-2,3",
        ])
        .args([
            "--hold",
            "8",
            "--offer-every",
            "4",
            "--require-allocation-free",
        ])
        .args(extra)
        .output()
        .expect("run iris evolve-live");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    assert!(!text.contains("iris leak check:"), "{text}");
    (text, dir)
}

#[test]
fn controller_is_replaced_rejected_and_rolled_back_while_the_cart_runs() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; evolve-live test skipped");
        return;
    }
    let p = project();
    let names = [
        "lqr_with_gap",
        "pd_with_history",
        "lqr_unclamped",
        "lqr_saturated",
    ];
    let candidates: Vec<String> = names
        .iter()
        .flat_map(|name| {
            [
                "--candidate".to_owned(),
                p.join(format!("candidates/{name}.iris"))
                    .display()
                    .to_string(),
            ]
        })
        .collect();
    // Known tasks, so that the law with the gap passes in every run.
    let args: Vec<&str> = candidates
        .iter()
        .map(String::as_str)
        .chain(["--trial-seed", "1"])
        .collect();
    let (out, dir) = run("schedule", &args);

    let line = |needle: &str| {
        out.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{out}"))
            .to_owned()
    };
    // The allocating law is refused by the IR-level proof.
    assert!(
        line("rejected        pd_with_history").contains("allocation-free proof failed"),
        "{out}"
    );
    // The law with a gap is good in every trial. In service it stops four
    // metres from the target, falls behind the law it replaced, and is undone.
    assert!(
        line("promoted        lqr_with_gap").contains("better in 16, worse in 0"),
        "{out}"
    );
    let undone = line("rolled back     generation 2");
    assert!(
        undone.contains("the result got worse") && undone.contains("generation 1 restored"),
        "{out}"
    );
    // The unsaturated optimal law matches every given case, but a fresh task
    // asks for more than the rating. It never drives.
    assert!(
        line("rejected        lqr_unclamped").contains("constitution rejected an answer in fresh"),
        "{out}"
    );
    // The saturated law holds to the end.
    assert!(
        line("promoted        lqr_saturated").contains("generation 3"),
        "{out}"
    );
    assert!(
        out.contains("2 promoted, 2 rejected, 1 rolled back; active generation 3"),
        "{out}"
    );
    // Once generation 3 drives, every later step settles.
    for target in ["-2.000", "3.000"] {
        let row = out
            .lines()
            .find(|l| l.trim_start().starts_with(target))
            .unwrap_or_else(|| panic!("no segment row for {target} in:\n{out}"));
        assert!(row.contains("after"), "{row}");
        assert!(row.trim_end().ends_with(" 3"), "{row}");
    }
    assert!(out.contains("audit chain verified"), "{out}");

    let records = read_verified_records(&dir.join("audit.jsonl")).unwrap();
    let kinds: Vec<EvolutionEventKind> = records.iter().map(|r| r.event.kind).collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|k| **k == EvolutionEventKind::Promoted)
            .count(),
        2
    );
    let undone = records
        .iter()
        .find(|r| r.event.kind == EvolutionEventKind::RolledBack)
        .unwrap_or_else(|| panic!("{kinds:?}"));
    assert!(undone.event.evidence["reason"].contains("the result got worse"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_search_beside_the_loop_rediscovers_the_optimal_law() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; evolve-live search test skipped");
        return;
    }
    let (out, dir) = run("search", &["--search", "--seed", "7"]);
    let found = out
        .lines()
        .find(|l| l.contains("search finished"))
        .unwrap_or_else(|| panic!("the search never finished:\n{out}"));
    // reference.iris's LQR gains, recovered from the 25 canary cases.
    assert!(
        found.contains("4.3401766") && found.contains("3.465343"),
        "{found}"
    );
    // The search fitted the law near the operating point, unsaturated: a fresh
    // task asks for more than the rating. The same law within the rating passes.
    assert!(
        out.contains("[t=   4.00s] rejected        searched:"),
        "{out}"
    );
    assert!(
        out.contains("[t=   8.00s] promoted        searched_bounded: generation 2 after 7/7 gates"),
        "{out}"
    );
    assert!(
        out.contains("1 promoted, 1 rejected, 0 rolled back; active generation 2"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn held_out_cases_reject_the_raw_fit_and_admit_the_bounded_variant() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; held-out search skipped");
        return;
    }
    let training = project().join("cases.json");
    let (out, dir) = run(
        "held_out",
        &[
            "--search",
            "--seed",
            "7",
            "--training-cases",
            training.to_str().unwrap(),
        ],
    );
    assert!(out.contains("12 held-out cases"), "{out}");
    assert!(
        out.contains("held-out mean absolute error") && out.contains("improved 12/12"),
        "{out}"
    );
    assert!(
        out.contains("[t=   4.00s] rejected        searched:"),
        "{out}"
    );
    assert!(out.contains("safety_constitution"), "{out}");
    assert!(
        out.contains("[t=   8.00s] promoted        searched_bounded: generation 2 after 7/7 gates"),
        "{out}"
    );
    assert!(
        out.contains("1 promoted, 1 rejected, 0 rolled back; active generation 2"),
        "{out}"
    );
    let records = read_verified_records(&dir.join("audit.jsonl")).unwrap();
    let failed = records
        .iter()
        .find(|r| r.event.kind == EvolutionEventKind::GateFailed)
        .unwrap();
    assert_eq!(failed.event.gate.as_deref(), Some("safety_constitution"));
    let promoted = records.last().unwrap();
    assert_eq!(promoted.event.kind, EvolutionEventKind::Promoted);
    assert_ne!(promoted.event.candidate_hash, failed.event.candidate_hash);
    assert!(records.iter().any(|r| r
        .event
        .evidence
        .get("detail")
        .is_some_and(|s| s.contains("accepted 12 cases"))));
    let _ = std::fs::remove_dir_all(dir);
}

/// A law that knows the given cases by heart and pushes to one side elsewhere.
#[test]
fn a_law_that_learned_the_cases_by_heart_never_drives() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; evolve-live test skipped");
        return;
    }
    let cases: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(project().join("cases.json")).unwrap()).unwrap();
    let number = |v: &serde_json::Value| format!("{:?}", v.as_f64().unwrap());
    let known: String = cases
        .iter()
        .map(|case| {
            format!(
                "    if error == {} && velocity == {} {{ return {} }}\n",
                number(&case["inputs"][0]),
                number(&case["inputs"][1]),
                number(&case["expected"])
            )
        })
        .collect();
    let file = std::env::temp_dir().join(format!("iris_by_heart_{}.iris", std::process::id()));
    std::fs::write(
        &file,
        format!(
            "def policy(error: f64, velocity: f64) -> f64 effect pure {{\n{known}    -5.0\n}}\n\
             def test_policy() -> i64 {{ 0 }}\n\
             def test_transaction_rollback() -> i64 {{ 0 }}\n"
        ),
    )
    .unwrap();
    let path = file.to_str().unwrap();
    let (out, dir) = run("by_heart", &["--candidate", path]);
    assert!(out.contains("tasks it had not seen"), "{out}");
    assert!(
        out.contains("0 promoted, 1 rejected, 0 rolled back; active generation 1"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(dir);

    // Without the trials it gets in, and the watch on the result undoes it.
    let (out, dir) = run("by_heart_watched", &["--candidate", path, "--trials", "0"]);
    assert!(
        out.contains("the result got worse") && out.contains("1 rolled back; active generation 1"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_file(file);
}
