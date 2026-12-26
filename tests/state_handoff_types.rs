//! Program state of every kind that has a text form outlives an upgrade, goes
//! back with a rollback, can be set by a scenario, and is shown as JSON.

use iris::codegen::llvm_orc::is_orc_jit_available;
use iris::evolution::manifest::{
    GatewayConcurrency, HostAbi, ProgramEntrypoint, ProgramManifest, PROGRAM_MANIFEST_SCHEMA,
};
use iris::evolution::program::{ProgramCoordinator, ProgramPolicy, Scenario};
use iris::evolution::{compile_candidate, EvolutionError, TrustedConstitution};
use serde_json::{json, Value};

/// `fill` puts something into every variable, `tell` says what is there, and
/// `score` is what the second version does better.
const PROGRAM: &str = r#"
record Point { x: f64, y: f32 }
record Line { name: str, from: Point, to_: option<Point>, tags: list<str> }
record Box2[T] { held: T, n: u8 }
record Tree { value: i64, children: list<Tree> }
choice Shape { Dot, Circle(f64), Named(str, list<i64>), Many(list<Shape>) }

var counts: map<str, i64> = map()
var lines: list<Line> = list()
var by_id: map<i64, Line> = map()
var last: option<Shape> = none()
var shapes: list<Shape> = list()
var outcome: result<i64, str> = err("nothing yet")
var pair: (i64, str) = (0, "")
var big: u64 = 0
var small: list<i8> = list()
var boxes: list<Box2<list<bool>>> = list()
var tree: Tree = Tree { value: 0, children: list() }
var hits: atomic<i64> = atomic(0)
var log: mutex<list<str>> = mutex_new(list())
var grid: [[i64; 2]; 2] = [[0, 0], [0, 0]]
var deep: option<option<i64>> = none()
var odd: list<f64> = list()
var narrow: f32 = 0.0
var plain: list<i64> = list()

def fill(n: i64) -> i64 effect alloc {
    map_set(counts, "a\nb", n);
    map_set(counts, "back\\slash \\n", 2);
    val p = Point { x: 0.1 + 0.2, y: 1.5 };
    push(lines, Line { name: "é \"x\"", from: p, to_: some(Point { x: -1.0, y: 0.25 }), tags: ["t", ""] });
    push(lines, Line { name: "", from: Point { x: 1.0e300, y: 0.1 }, to_: none(), tags: list() });
    map_set(by_id, -7, Line { name: "seven", from: Point { x: 0.0, y: 0.0 }, to_: none(), tags: ["z"] });
    last = some(Shape.Named("s", [1, -2, 3]));
    push(shapes, Shape.Dot);
    push(shapes, Shape.Circle(2.5));
    push(shapes, Shape.Many([Shape.Dot, Shape.Named("in", list())]));
    outcome = ok(n);
    pair = (9223372036854775807, "end");
    big = 18446744073709551615;
    push(small, -128);
    push(small, 127);
    push(boxes, Box2 { held: [true, false], n: 200 });
    tree = Tree { value: 1, children: [Tree { value: 2, children: list() }, Tree { value: 3, children: [Tree { value: 4, children: list() }] }] };
    atomic_store(hits, 41);
    val lines_ = mutex_lock(log);
    push(lines_, "first");
    mutex_unlock(log);
    grid = [[1, 2], [3, 4]];
    deep = some(none());
    val zero = 0.0;
    push(odd, zero / zero);
    push(odd, 1.0 / zero);
    push(odd, -0.0);
    narrow = 0.1;
    push(plain, 5);
    n
}

def tell(request: str) -> str effect alloc, thread {
    val held = mutex_lock(log);
    val said = to_str(held);
    mutex_unlock(log);
    val all = [to_str(counts), to_str(lines), to_str(by_id), to_str(last), to_str(shapes),
        to_str(outcome), to_str(pair), to_str(big), to_str(small), to_str(boxes), to_str(tree),
        to_str(atomic_load(hits)), said, to_str(grid[1][0]), to_str(deep), to_str(odd),
        to_str(narrow), to_str(plain)];
    val lines_: list<str> = all;
    val text = join(lines_, " ; ");
    val plain_ = str_replace(str_replace(text, "\\", "\\\\"), "\"", "\\\"");
    "\"" + str_replace(plain_, "\n", "\\n") + "\""
}

def test_program() -> i64 effect alloc, throw { assert(score() > 0); 0 }

def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val state: list<i64> = list(10);
    transaction_begin();
    list_push(state, 99);
    transaction_rollback();
    assert(list_len(state) == 1);
    0
}
"#;

fn version(score: i64) -> String {
    format!("{PROGRAM}\ndef score() -> i64 effect alloc {{ {score} + map_len(counts) }}\n")
}

fn manifest() -> ProgramManifest {
    let entry = |name: &str, abi| ProgramEntrypoint {
        gateway: name.to_owned(),
        symbol: name.to_owned(),
        abi,
        concurrency: GatewayConcurrency::Exclusive,
    };
    ProgramManifest {
        schema: PROGRAM_MANIFEST_SCHEMA.to_owned(),
        program_id: "keeper".to_owned(),
        entrypoints: vec![
            entry("fill", HostAbi::ScalarI64V1),
            entry("tell", HostAbi::JsonV1),
            entry("score", HostAbi::CommandV1),
        ],
        state: None,
    }
}

fn scenarios(state: Value, expected: i64) -> Vec<Scenario> {
    serde_json::from_value(json!([{
        "name": "started",
        "state": state,
        "steps": [{ "gateway": "score", "expected": expected }]
    }]))
    .unwrap()
}

fn promote(
    coordinator: &ProgramCoordinator,
    source: &str,
    scenarios: &[Scenario],
) -> Result<iris::evolution::program::ProgramPromotionReceipt, EvolutionError> {
    coordinator.evaluate_and_promote(
        source,
        compile_candidate(source, "candidate")?,
        scenarios,
        &TrustedConstitution::pinned(b"anything".to_vec()),
        |_, _| true,
        None,
    )
}

fn started() -> ProgramCoordinator {
    let coordinator = ProgramCoordinator::new(ProgramPolicy::default(), manifest()).unwrap();
    let baseline = compile_candidate(&version(1), "baseline").unwrap();
    coordinator.install_baseline(baseline).unwrap();
    coordinator
}

const VARIABLES: usize = 18;

#[test]
fn every_kind_of_state_outlives_an_upgrade_and_a_rollback() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; skipped");
        return;
    }
    let coordinator = started();
    coordinator.call("fill", &json!(12)).unwrap();
    let before = coordinator.call("tell", &json!({})).unwrap().1;
    assert!(before.as_str().unwrap().contains("12"), "{before}");

    let scenarios = scenarios(json!({}), 2);
    let receipt = promote(&coordinator, &version(2), &scenarios).unwrap();
    assert_eq!(receipt.handoff.carried.len(), VARIABLES, "{receipt:?}");
    assert!(receipt.handoff.reinitialised.is_empty());
    let (generation, after) = coordinator.call("tell", &json!({})).unwrap();
    assert_eq!(generation, receipt.swap.generation);
    assert_eq!(after, before);

    // The new version works on the state it was given, and it goes back.
    coordinator.call("fill", &json!(30)).unwrap();
    let grown = coordinator.call("tell", &json!({})).unwrap().1;
    assert_ne!(grown, before);
    coordinator.rollback_carrying_state(&receipt).unwrap();
    assert_eq!(coordinator.call("tell", &json!({})).unwrap().1, grown);
}

#[test]
fn state_is_shown_and_set_as_json() {
    if !is_orc_jit_available() {
        return;
    }
    let coordinator = started();
    coordinator.call("fill", &json!(12)).unwrap();
    let (_, state) = coordinator.snapshot_state().unwrap();
    assert_eq!(state.len(), VARIABLES);
    assert_eq!(state["counts"], json!({"a\nb": 12, "back\\slash \\n": 2}));
    assert_eq!(state["last"], json!({"Named": ["s", [1, -2, 3]]}));
    assert_eq!(state["shapes"][0], json!("Dot"));
    assert_eq!(
        state["shapes"][2],
        json!({"Many": [["Dot", {"Named": ["in", []]}]]})
    );
    assert_eq!(state["outcome"], json!({"ok": 12}));
    assert_eq!(state["big"], json!(u64::MAX));
    assert_eq!(state["deep"], json!({"some": null}));
    assert_eq!(state["odd"], json!(["nan", "inf", -0.0]));
    assert_eq!(state["by_id"][0][0], json!(-7));
    assert_eq!(state["lines"][1]["to_"], json!(null));
    assert_eq!(
        state["tree"]["children"][1]["children"][0]["value"],
        json!(4)
    );

    // A scenario may start from what the service showed.
    let shown = Value::Object(state);
    let receipt = promote(&coordinator, &version(2), &scenarios(shown, 4)).unwrap();
    assert_eq!(receipt.metrics.candidate_exact, 1);

    let wrong = scenarios(json!({"last": {"Square": [1]}}), 4);
    let error = promote(&coordinator, &version(3), &wrong).unwrap_err();
    assert!(error.to_string().contains("state 'last'"), "{error}");
}

#[test]
fn a_choice_may_not_change_what_it_holds() {
    if !is_orc_jit_available() {
        return;
    }
    let coordinator = started();
    let changed = version(2)
        .replace("Circle(f64)", "Circle(i64)")
        .replace("Shape.Circle(2.5)", "Shape.Circle(2)");
    let error = promote(&coordinator, &changed, &scenarios(json!({}), 2)).unwrap_err();
    assert!(
        error.to_string().contains("what that is made of changes"),
        "{error}"
    );
}
