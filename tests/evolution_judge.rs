//! Judging by the result: every candidate solves fresh tasks that it cannot
//! know, and an upgrade whose results are worse is undone.
//!
//! The cheaters here answer the given cases perfectly and nothing else.

use std::sync::Arc;

use iris::codegen::llvm_orc::is_orc_jit_available;
use iris::evolution::audit::{read_verified_records, EvolutionAuditLog, EvolutionEventKind};
use iris::evolution::judge::Judge;
use iris::evolution::manifest::ProgramManifest;
use iris::evolution::program::{ProgramCoordinator, ProgramPolicy, Scenario};
use iris::evolution::serve::{serve, ServeConfig, ServeEventKind, ServeOptions};
use iris::evolution::{
    compile_candidate, CanaryCase, ControlCanaryCase, EvolutionCoordinator, EvolutionError,
    EvolutionGate, EvolutionPolicy, PolicyAbi, RecordCanaryCase, TrustedConstitution,
};
use serde_json::json;

const PROBES: &str = r#"
def test_policy() -> i64 { 0 }
def test_program() -> i64 { 0 }
def test_transaction_rollback() -> i64 { 0 }
"#;

fn ready() -> bool {
    let ready = is_orc_jit_available();
    if !ready {
        eprintln!("LLVM ORC is unavailable; judge test skipped");
    }
    ready
}

fn policy(abi: PolicyAbi) -> EvolutionPolicy {
    EvolutionPolicy {
        abi,
        ..EvolutionPolicy::default()
    }
}

fn judge(source: &str) -> Judge {
    Judge::from_source(source, None).unwrap()
}

/// What the shadow canary said to a candidate it refused.
fn refusal<T: std::fmt::Debug>(outcome: Result<T, EvolutionError>) -> String {
    match outcome {
        Err(EvolutionError::Gate {
            gate: EvolutionGate::ShadowCanary,
            detail,
        }) => detail,
        other => panic!("expected a refusal by the shadow canary, got {other:?}"),
    }
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("iris_judge_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Tasks: double a number that nobody saw before.
const DOUBLING: &str = r#"
record World { asked: i64, answer: i64, done: bool }
def begin(seed: i64) -> World { World { asked: 100 + seed % 1000, answer: 0, done: false } }
def observe(w: World) -> i64 { w.asked }
def advance(w: World, answer: i64) -> World { World { asked: w.asked, answer: answer, done: true } }
def done(w: World) -> bool { w.done }
def cost(w: World) -> f64 { abs((w.answer - 2 * w.asked) to f64) }
"#;

#[test]
fn a_policy_that_learned_the_cases_by_heart_is_refused() {
    if !ready() {
        return;
    }
    let source = |body: &str| format!("def policy(x: i64) -> i64 {{ {body} }}\n{PROBES}");
    let baseline = compile_candidate(&source("x + 1"), "baseline").unwrap();
    let cheat = source("if x == 5 { 10 } else { if x == 9 { 18 } else { 0 } }");
    let honest = source("x * 2");
    let cases = [(5, 10), (9, 18)].map(|(input, expected)| CanaryCase { input, expected });
    let constitution = TrustedConstitution::pinned("numbers");
    let offer = |judge: Option<Judge>, source: &str, log: Option<&mut EvolutionAuditLog>| {
        let mut coordinator = EvolutionCoordinator::new(policy(PolicyAbi::ScalarI64)).unwrap();
        if let Some(judge) = judge {
            coordinator = coordinator.with_judge(judge);
        }
        coordinator.install_baseline(&baseline).unwrap();
        let module = compile_candidate(source, "candidate").unwrap();
        coordinator.evaluate_and_promote(source, &module, &cases, &constitution, |_, _| true, log)
    };

    // The given cases alone let it through, and the evidence says so.
    let receipt = offer(None, &cheat, None).unwrap();
    assert!(receipt.fresh.is_none());
    assert!(receipt.gates[5].detail.contains("no fresh trials"));

    let dir = scratch("scalar");
    let path = dir.join("audit.jsonl");
    let mut log = EvolutionAuditLog::open(&path).unwrap();
    let said = refusal(offer(Some(judge(DOUBLING)), &cheat, Some(&mut log)));
    assert!(said.contains("tasks it had not seen"), "{said}");
    assert!(
        !said.contains("seed"),
        "the offerer must not learn the tasks: {said}"
    );
    let failed = read_verified_records(&path).unwrap().pop().unwrap();
    assert_eq!(failed.event.kind, EvolutionEventKind::GateFailed);
    assert!(
        failed
            .event
            .evidence
            .values()
            .any(|v| v.contains("trial seed")),
        "{:?}",
        failed.event.evidence
    );

    let seeds: Vec<u64> = (0..2)
        .map(|_| {
            let fresh = offer(Some(judge(DOUBLING)), &honest, None)
                .unwrap()
                .fresh
                .unwrap();
            assert_eq!((fresh.trials, fresh.better, fresh.worse), (16, 16, 0));
            assert_eq!(fresh.candidate_cost, 0.0);
            fresh.seed
        })
        .collect();
    assert_ne!(seeds[0], seeds[1], "each candidate gets tasks of its own");
    // An audited seed gives the same tasks again.
    let again = |seed| {
        offer(Some(judge(DOUBLING).with_seed(Some(seed))), &honest, None)
            .unwrap()
            .fresh
    };
    assert_eq!(again(seeds[0]), again(seeds[0]));
    let _ = std::fs::remove_dir_all(dir);
}

/// Tasks: bring a mass to rest at a place. It takes many answers in a row.
const PARKING: &str = r#"
record World { x: f64, v: f64, goal: f64, left: i64, far: f64 }
def begin(seed: i64) -> World {
    World { x: 0.0, v: 0.0, goal: 1.0 + ((seed % 1000) to f64) / 100.0, left: 200, far: 0.0 }
}
def observe(w: World) -> list<f64> { list(w.goal - w.x, w.v) }
def advance(w: World, force: f64) -> World {
    val v = w.v + force * 0.05
    val x = w.x + v * 0.05
    World { x: x, v: v, goal: w.goal, left: w.left - 1, far: w.far + abs(w.goal - x) }
}
def done(w: World) -> bool { w.left == 0 }
def cost(w: World) -> f64 { w.far / 200.0 }
"#;

#[test]
fn control_and_record_policies_are_judged_by_where_they_get() {
    if !ready() {
        return;
    }
    let constitution = TrustedConstitution::pinned("finite");
    let law =
        |body: &str| format!("def policy(error: f64, speed: f64) -> f64 {{ {body} }}\n{PROBES}");
    let cases = [ControlCanaryCase {
        inputs: vec![1.0, 0.0],
        expected: 2.0,
    }];
    let coordinator = EvolutionCoordinator::new(policy(PolicyAbi::ControlF64 { inputs: 2 }))
        .unwrap()
        .with_judge(judge(PARKING));
    coordinator
        .install_baseline(&compile_candidate(&law("0.1 * error - 0.5 * speed"), "b").unwrap())
        .unwrap();
    let offer = |source: String, limit: f64| {
        let module = compile_candidate(&source, "c").unwrap();
        coordinator.evaluate_and_promote_control(
            &source,
            &module,
            &cases,
            &constitution,
            |_, force| force.abs() <= limit,
            None,
        )
    };
    let cheat = law("if error == 1.0 && speed == 0.0 { 2.0 } else { 0.0 }");
    assert!(refusal(offer(cheat, 100.0)).contains("worse in 16"));
    let good = "2.0 * error - 2.0 * speed";
    // The rules count in the fresh trials, too: the only given case needs a
    // force of 2, the tasks need more than 2.
    assert!(refusal(offer(law(good), 2.0)).contains("constitution rejected"));
    let receipt = offer(law(good), 100.0).unwrap();
    assert_eq!(receipt.fresh.unwrap().better, 16);

    let records = "record In { a: i64, b: f64 }\nrecord Out { sum: f64, even: bool }\n";
    let source = |body: &str| format!("{records}def policy(i: In) -> Out {{ {body} }}\n{PROBES}");
    let tasks = format!(
        "{records}{}",
        r#"
record World { asked: In, off: f64, done: bool }
def begin(seed: i64) -> World {
    World { asked: In { a: seed % 97, b: ((seed % 89) to f64) + 0.5 }, off: 0.0, done: false }
}
def observe(w: World) -> In { w.asked }
def advance(w: World, said: Out) -> World {
    val right = said.even == (w.asked.a % 2 == 0)
    val off = abs(said.sum - ((w.asked.a to f64) + w.asked.b)) + if right { 0.0 } else { 1.0 }
    World { asked: w.asked, off: off, done: true }
}
def done(w: World) -> bool { w.done }
def cost(w: World) -> f64 { w.off }
"#
    );
    let coordinator = EvolutionCoordinator::new(policy(PolicyAbi::Record))
        .unwrap()
        .with_judge(judge(&tasks));
    coordinator
        .install_baseline(
            &compile_candidate(&source("Out { sum: i.b, even: false }"), "b").unwrap(),
        )
        .unwrap();
    let case: RecordCanaryCase = serde_json::from_value(
        json!({"input": {"a": 2, "b": 0.5}, "expected": {"sum": 2.5, "even": true}}),
    )
    .unwrap();
    let offer = |source: String| {
        let module = compile_candidate(&source, "c").unwrap();
        coordinator.evaluate_and_promote_record(
            &source,
            &module,
            std::slice::from_ref(&case),
            &constitution,
            |_, _| true,
            None,
        )
    };
    refusal(offer(source("Out { sum: 2.5, even: true }")));
    offer(source(
        "Out { sum: (i.a to f64) + i.b, even: i.a % 2 == 0 }",
    ))
    .unwrap();
}

#[test]
fn a_judge_must_have_the_right_functions_and_touch_nothing() {
    let refused = |source: &str, hash: Option<&str>| match Judge::from_source(source, hash) {
        Err(error) => error.to_string(),
        Ok(_) => panic!("accepted:\n{source}"),
    };
    assert!(refused("def begin(seed: i64) -> i64 { seed }", None).contains("`observe`"));
    let wrong = DOUBLING.replace(
        "def done(w: World) -> bool { w.done }",
        "def done(w: World) -> i64 { 1 }",
    );
    assert!(refused(&wrong, None).contains("`done` must be"));
    let keeps = format!("var seen: i64 = 0\n{DOUBLING}");
    assert!(refused(&keeps, None).contains("top-level `var`"));
    let clock = format!(
        "bring std.time\n{}",
        DOUBLING.replace("{ w.asked }", "{ now_ms() }")
    );
    let said = refused(&clock, None);
    assert!(said.contains("wall-clock"), "{said}");
    assert!(refused(DOUBLING, Some("0000")).contains("hash mismatch"));
    let own = iris::evolution::sha256_hex(DOUBLING.as_bytes());
    assert!(Judge::from_source(DOUBLING, Some(&own)).is_ok());
    assert!(judge(DOUBLING).with_trials(0).is_err());

    if !ready() {
        return;
    }
    // A judge for another kind of policy, and one that never ends.
    let source = format!("def policy(x: i64) -> i64 {{ x }}\n{PROBES}");
    let module = compile_candidate(&source, "same").unwrap();
    let better = format!("def policy(x: i64) -> i64 {{ 2 * x }}\n{PROBES}");
    let endless = DOUBLING.replace("{ w.done }", "{ false }");
    for (tasks, expected) in [
        (PARKING, "needs `observe`"),
        (endless.as_str(), "not done after"),
    ] {
        let coordinator = EvolutionCoordinator::new(policy(PolicyAbi::ScalarI64))
            .unwrap()
            .with_judge(judge(tasks).with_trials(1).unwrap());
        coordinator.install_baseline(&module).unwrap();
        let error = coordinator
            .evaluate_and_promote(
                &better,
                &compile_candidate(&better, "better").unwrap(),
                &[CanaryCase {
                    input: 1,
                    expected: 2,
                }],
                &TrustedConstitution::pinned("any"),
                |_, _| true,
                None,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }
}

/// A till: `add` puts something on the bill, `total` tells what it comes to.
const MANIFEST: &str = r#"{"schema":"iris-evolution-program/2","program_id":"till","entrypoints":[
    {"gateway":"add","symbol":"add","abi":"json_v1"},
    {"gateway":"total","symbol":"total","abi":"json_v1"}]}"#;

fn till(total: &str) -> String {
    format!(
        r#"
var sum: i64 = 0
def add(request: str) -> str effect alloc, throw {{
    sum = sum + when parse_i64(request) {{ some(n) => n, none => 0 }}
    "null"
}}
def total(request: str) -> str effect alloc {{ {total} }}
{PROBES}"#
    )
}

const TILL_TASKS: &str = r#"
bring std.json
record World { state: i64, step: i64, sum: i64, off: f64 }
record Ask { gateway: str, input: str }
def next(state: i64) -> i64 { (state * 1103515245 + 12345) % 2147483648 }
def begin(seed: i64) -> World { World { state: next(seed % 2147483648), step: 0, sum: 0, off: 0.0 } }
def amount(w: &World) -> i64 { w.state % 500 + 100 }
def observe(w: World) -> Ask {
    if w.step < 5 { Ask { gateway: "add", input: to_str(amount(&w)) } } else { Ask { gateway: "total", input: "null" } }
}
def advance(w: World, reply: str) -> World {
    if w.step < 5 {
        World { state: next(w.state), step: w.step + 1, sum: w.sum + amount(&w), off: 0.0 }
    } else {
        val said = when parse_i64(json_query(reply, "")) { some(n) => n, none => 0 }
        World { state: w.state, step: 6, sum: w.sum, off: abs((said - w.sum) to f64) }
    }
}
def done(w: World) -> bool { w.step == 6 }
def cost(w: World) -> f64 { w.off }
def rate(gateway: str, input: str, reply: str) -> f64 {
    if gateway == "total" && len(reply) > 6 { 9.0 } else { 1.0 }
}
"#;

fn till_scenarios() -> Vec<Scenario> {
    serde_json::from_value(json!([{ "name": "two things", "steps": [
        { "gateway": "add", "input": 3 },
        { "gateway": "add", "input": 4 },
        { "gateway": "total", "input": null, "expected": 7 }
    ]}]))
    .unwrap()
}

#[test]
fn a_program_that_learned_the_scenarios_by_heart_is_refused() {
    if !ready() {
        return;
    }
    let mut coordinator = ProgramCoordinator::new(
        ProgramPolicy::default(),
        serde_json::from_str::<ProgramManifest>(MANIFEST).unwrap(),
    )
    .unwrap();
    // A judge for a policy cannot ask a program.
    assert!(coordinator.set_judge(Arc::new(judge(DOUBLING))).is_err());
    coordinator.set_judge(Arc::new(judge(TILL_TASKS))).unwrap();
    coordinator
        .install_baseline(compile_candidate(&till("\"0\""), "v1").unwrap())
        .unwrap();
    // Work that is under way is not disturbed by the trials.
    coordinator.call("add", &json!(5)).unwrap();
    let offer = |source: String| {
        coordinator.evaluate_and_promote(
            &source,
            compile_candidate(&source, "next").unwrap(),
            &till_scenarios(),
            &TrustedConstitution::pinned("any"),
            |_, _| true,
            None,
        )
    };
    let said = refusal(offer(till("\"7\"")));
    assert!(said.contains("tasks it had not seen"), "{said}");
    let fresh = offer(till("to_str(sum)")).unwrap().fresh.unwrap();
    assert_eq!((fresh.better, fresh.candidate_cost), (16, 0.0));
    assert_eq!(
        coordinator.call("total", &json!(null)).unwrap(),
        (2, json!(5))
    );
}

#[test]
fn as_good_is_good_enough_only_when_asked_for() {
    if !ready() {
        return;
    }
    let offer = |min_improved_steps: usize, next: &str| {
        let mut coordinator = ProgramCoordinator::new(
            ProgramPolicy {
                min_improved_steps,
                ..ProgramPolicy::default()
            },
            serde_json::from_str::<ProgramManifest>(MANIFEST).unwrap(),
        )
        .unwrap();
        coordinator.set_judge(Arc::new(judge(TILL_TASKS))).unwrap();
        coordinator
            .install_baseline(compile_candidate(&till("to_str(sum)"), "v1").unwrap())
            .unwrap();
        let source = till(next);
        coordinator.evaluate_and_promote(
            &source,
            compile_candidate(&source, "v2").unwrap(),
            &till_scenarios(),
            &TrustedConstitution::pinned("any"),
            |_, _| true,
            None,
        )
    };
    let rewrite = "val s = sum\n f\"{s}\"";
    refusal(offer(1, rewrite));
    offer(0, rewrite).unwrap();
    refusal(offer(0, "\"7\""));
}

fn http(address: std::net::SocketAddr, path: &str, body: &str) -> (u16, serde_json::Value) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (
        head[9..12].parse().unwrap(),
        serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
    )
}

#[test]
fn a_service_undoes_an_upgrade_whose_results_are_worse() {
    if !ready() {
        return;
    }
    let dir = scratch("serve");
    let path = dir.join("audit.jsonl");
    let config = ServeConfig {
        manifest: serde_json::from_str(MANIFEST).unwrap(),
        baseline: compile_candidate(&till("\"0\""), "v1").unwrap(),
        scenarios: till_scenarios(),
        constitution: TrustedConstitution::pinned("any"),
        min_output: f64::NEG_INFINITY,
        max_output: f64::INFINITY,
        tests: Vec::new(),
        port: 0,
        max_body_bytes: 1 << 20,
        options: ServeOptions {
            judge: Some(Arc::new(judge(TILL_TASKS))),
            ..ServeOptions::default()
        },
    };
    let audit = EvolutionAuditLog::open(&path).unwrap();
    let (ready, address) = std::sync::mpsc::channel();
    let server =
        std::thread::spawn(move || serve(config, audit, move |a| ready.send(a).unwrap(), |_| {}));
    let address = address.recv().unwrap();
    let total = || http(address, "/call/total", "null").1;

    for _ in 0..10 {
        assert_eq!(total(), json!(0));
    }
    let (status, body) = http(address, "/upgrade", &till("\"7\""));
    assert_eq!(
        (status, &body["gate"]),
        (409, &json!("shadow_canary")),
        "{body}"
    );

    // It adds up well, and passes. What it says in long bills costs more to
    // read, which only the judge's `rate` sees in service.
    let right = till("to_str(sum)");
    let (status, body) = http(address, "/upgrade", &right);
    assert_eq!(
        (status, &body["fresh"]["better"]),
        (200, &json!(16)),
        "{body}"
    );
    assert_eq!(total(), json!(0));
    http(address, "/call/add", "5000000");
    // Eight costly replies are enough to be sure.
    let replies: Vec<_> = (0..12).map(|_| total()).collect();
    assert_eq!(replies.last(), Some(&json!(0)), "{replies:?}");
    assert!(replies.contains(&json!(5_000_000)), "{replies:?}");

    // Somebody who learns of the result later can report it.
    let (status, body) = http(address, "/upgrade", &right);
    assert_eq!(status, 200, "{body}");
    let reports: Vec<bool> = (0..10)
        .map(|_| {
            let (status, body) = http(address, "/outcome", r#"{"cost": 50, "generation": 3}"#);
            assert_eq!(status, 200, "{body}");
            body["undone"].as_bool().unwrap()
        })
        .collect();
    assert_eq!(
        reports.iter().filter(|undone| **undone).count(),
        1,
        "{reports:?}"
    );
    assert_eq!(total(), json!(0));
    for bad in [
        "",
        "{}",
        r#"{"cost": -1}"#,
        r#"{"cost": 1, "generation": 99}"#,
    ] {
        assert_eq!(http(address, "/outcome", bad).0, 400, "{bad}");
    }

    http(address, "/shutdown", "");
    let report = server.join().unwrap().unwrap();
    assert_eq!(report.generation, 1);
    assert_eq!(
        report.state["sum"],
        json!(5_000_000),
        "the state came back, too"
    );
    let undone: Vec<_> = report
        .events
        .iter()
        .filter(|e| e.kind == ServeEventKind::RolledBack)
        .collect();
    assert_eq!(undone.len(), 2);
    assert!(undone
        .iter()
        .all(|e| e.detail.contains("the result got worse")));
    let records = read_verified_records(&path).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| r.event.kind == EvolutionEventKind::RolledBack)
            .count(),
        2
    );
    let _ = std::fs::remove_dir_all(dir);
}
