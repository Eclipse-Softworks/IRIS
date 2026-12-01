//! End-to-end native memory-leak, plateau, RAII Drop, and `--strict-ownership`
//! regression tests.
//!
//! Each test writes a temporary `.iris` file in `std::env::temp_dir()` (keeping
//! `tests/` clean so `tests/iris_corpus.rs` does not glob them) and executes it
//! natively via `iris --emit eval`, verifying both steady-state memory plateaus
//! (`gc_stats()["raw_bytes_live"]`) and zero residual allocations at exit under
//! `IRIS_LEAK_CHECK=1`.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn run_native_iris(
    name: &str,
    src: &str,
    extra_args: &[&str],
    leak_check: bool,
) -> (Option<i32>, String) {
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("iris_memleak_{}_{}", std::process::id(), id));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    let path: PathBuf = dir.join(format!("{name}.iris"));
    std::fs::write(&path, src).expect("write temp iris source");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_iris"));
    cmd.args(extra_args).args(["--emit", "eval"]).arg(&path);
    if leak_check {
        cmd.env("IRIS_LEAK_CHECK", "1");
    }
    let out = cmd.output().expect("launch iris binary");
    let _ = std::fs::remove_dir_all(&dir);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code(), combined)
}

fn assert_native_ok(name: &str, src: &str, leak_check: bool) {
    let (code, output) = run_native_iris(name, src, &[], leak_check);
    assert_eq!(code, Some(0), "{name} exited with {:?}:\n{output}", code);
    if leak_check {
        assert!(
            !output.contains("IRIS_LEAK_CHECK:"),
            "{name} reported leaks:\n{output}"
        );
    }
}

#[test]
fn plateau_nominal_records_with_nested_heap_fields() {
    let src = r#"
record Inner {
    tag: str,
    vals: list<i64>,
}

record Node {
    name: str,
    items: list<i64>,
    inner: Inner,
    score: f64,
}

def make_and_use(i: i64) -> i64 {
    val xs: list<i64> = list(i, i + 1, i + 2);
    val ivs: list<i64> = list(i * 2);
    val inn = Inner { tag: concat("tag_", to_str(i)), vals: ivs };
    val node = Node {
        name: concat("node_", to_str(i)),
        items: xs,
        inner: inn,
        score: to_f64(i) * 0.5,
    };
    list_len(node.items) + len(node.name) + len(node.inner.tag)
}

def main() -> i64 {
    var i = 0;
    var acc = 0;
    var base = 0;
    while i < 3500 {
        acc = acc + make_and_use(i);
        if i == 300 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val after = unwrap(map_get(gc_stats(), "raw_bytes_live"));
    assert(acc > 0);
    assert(after <= base + 4096);
    0
}
"#;
    assert_native_ok("plateau_nominal_records", src, true);
}

#[test]
fn plateau_tuples_and_multi_returns() {
    let src = r#"
def step_tuple(i: i64) -> (i64, str, list<i64>) {
    val xs: list<i64> = list(i, i + 1);
    (i * 3, concat("tup_", to_str(i)), xs)
}

def main() -> i64 {
    var i = 0;
    var sum = 0;
    var base = 0;
    while i < 3500 {
        val t = step_tuple(i);
        sum = sum + t.0 + len(t.1) + list_len(t.2);
        if i == 300 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val after = unwrap(map_get(gc_stats(), "raw_bytes_live"));
    assert(sum > 0);
    assert(after <= base + 4096);
    0
}
"#;
    assert_native_ok("plateau_tuples", src, true);
}

#[test]
fn plateau_payload_choice_enums() {
    let src = r#"
choice Packet {
    Empty,
    Data(str, list<i64>),
    Tagged(i64, str),
}

def make_packet(i: i64) -> Packet {
    if i % 3 == 0 {
        Packet.Empty
    } else if i % 3 == 1 {
        val xs: list<i64> = list(i, i + 1);
        Packet.Data(concat("p_", to_str(i)), xs)
    } else {
        Packet.Tagged(i, concat("t_", to_str(i)))
    }
}

def consume(p: Packet) -> i64 {
    when p {
        Packet.Empty => 1,
        Packet.Data(s, xs) => len(s) + list_len(xs),
        Packet.Tagged(n, s) => n + len(s),
    }
}

def main() -> i64 {
    var i = 0;
    var acc = 0;
    var base = 0;
    while i < 3500 {
        val p = make_packet(i);
        acc = acc + consume(p);
        if i == 300 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val after = unwrap(map_get(gc_stats(), "raw_bytes_live"));
    assert(acc > 0);
    assert(after <= base + 4096);
    0
}
"#;
    assert_native_ok("plateau_payload_enums", src, true);
}

#[test]
fn plateau_closures_capturing_heap_values() {
    let src = r#"
record Tag { label: str }

def run_closure(i: i64) -> i64 {
    val label = concat("cls_", to_str(i));
    val xs: list<i64> = list(i, i + 1);
    val tag = Tag { label: concat("rec_", to_str(i)) };
    val f = |delta: i64| len(label) + list_len(xs) + len(tag.label) + delta;
    f(5)
}

def main() -> i64 {
    var i = 0;
    var sum = 0;
    var base = 0;
    while i < 3500 {
        sum = sum + run_closure(i);
        if i == 300 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val after = unwrap(map_get(gc_stats(), "raw_bytes_live"));
    assert(sum > 0);
    assert(after <= base + 4096);
    0
}
"#;
    assert_native_ok("plateau_closures", src, true);
}

#[test]
fn plateau_dyn_trait_objects() {
    let src = r#"
trait Scorable {
    def score(self) -> i64
}

record Item {
    tag: str,
    pts: list<i64>,
}

impl Scorable for Item {
    def score(self) -> i64 {
        len(self.tag) + list_len(self.pts)
    }
}

def make_dyn(i: i64) -> dyn Scorable {
    val pts: list<i64> = list(i, i + 2);
    Item { tag: concat("item_", to_str(i)), pts: pts }
}

def eval_dyn(s: dyn Scorable) -> i64 {
    s.score()
}

def main() -> i64 {
    var i = 0;
    var sum = 0;
    var base = 0;
    while i < 3500 {
        val d = make_dyn(i);
        sum = sum + eval_dyn(d);
        if i == 300 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val after = unwrap(map_get(gc_stats(), "raw_bytes_live"));
    assert(sum > 0);
    assert(after <= base + 4096);
    0
}
"#;
    assert_native_ok("plateau_dyn_trait", src, true);
}

#[test]
fn plateau_maps_keys_and_entries() {
    let src = r#"
def step_maps(i: i64) -> i64 {
    val ms: map<str, i64> = map();
    val k1 = concat("k_", to_str(i));
    val k2 = concat("j_", to_str(i));
    map_set(ms, k1, i);
    map_set(ms, k2, i + 1);
    val has1 = map_contains(ms, k1);
    val g1 = unwrap(map_get(ms, k1));
    val ents = map_entries(ms);
    val n_ents = list_len(ents);
    map_remove(ms, k2);

    val mi: map<i64, str> = map();
    map_set(mi, i, concat("v_", to_str(i)));
    val has_i = map_contains(mi, i);
    val gi = unwrap(map_get(mi, i));
    map_remove(mi, i);
    if has1 && has_i { g1 + n_ents + len(gi) } else { 0 }
}

def main() -> i64 {
    var i = 0;
    var sum = 0;
    var base = 0;
    while i < 2500 {
        sum = sum + step_maps(i);
        if i == 250 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val after = unwrap(map_get(gc_stats(), "raw_bytes_live"));
    assert(sum > 0);
    assert(after <= base + 4096);
    0
}
"#;
    assert_native_ok("plateau_maps", src, true);
}

#[test]
fn plateau_lists_pop_and_contains() {
    let src = r#"
record Entry { name: str }

def step_lists(i: i64) -> i64 {
    val li: list<i64> = list(1, 2, i);
    val has_i = list_contains(li, i);
    val pi = list_pop(li);

    val ls: list<str> = list();
    val s = concat("s_", to_str(i));
    list_push(ls, s);
    val has_s = list_contains(ls, s);
    val ps = list_pop(ls);

    val lr: list<Entry> = list();
    list_push(lr, Entry { name: concat("e_", to_str(i)) });
    val pr = list_pop(lr);

    if has_i && has_s { pi + len(ps) + len(pr.name) } else { 0 }
}

def main() -> i64 {
    var i = 0;
    var sum = 0;
    var base = 0;
    while i < 3500 {
        sum = sum + step_lists(i);
        if i == 300 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val after = unwrap(map_get(gc_stats(), "raw_bytes_live"));
    assert(sum > 0);
    assert(after <= base + 4096);
    0
}
"#;
    assert_native_ok("plateau_lists", src, true);
}

#[test]
fn plateau_tensor_intermediates() {
    let src = r#"
bring std.tensor

def step_tensor(i: i64) -> f64 {
    val v = to_f64(i % 17);
    val a = tensor_ad_from_data(list(v, 1.0, 2.0, 3.0), list(2, 2));
    val b = tensor_ad_from_data(list(1.0, 2.0, 3.0, 4.0), list(2, 2));
    val c = (a + b) * a;
    to_f64(c[0, 0])
}

def main() -> i64 {
    var i = 0;
    var sum = 0.0;
    var base = 0;
    while i < 1500 {
        sum = sum + step_tensor(i);
        if i == 150 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val after = unwrap(map_get(gc_stats(), "raw_bytes_live"));
    assert(sum > 0.0);
    assert(after <= base + 4096);
    0
}
"#;
    assert_native_ok("plateau_tensors", src, true);
}

#[test]
fn plateau_async_tasks_and_task_list() {
    let src = r#"
bring std.async

async def compute(x: i64) -> i64 {
    await async_yield();
    x * 2 + 1
}

async def batch_run(i: i64) -> i64 {
    val tasks: list<task<i64>> = list();
    list_push(tasks, compute(i));
    list_push(tasks, compute(i + 1));
    val a = await list_get(tasks, 0);
    val b = await list_get(tasks, 1);
    a + b
}

def main() -> i64 {
    var i = 0;
    var total = 0;
    var base = 0;
    while i < 300 {
        total = total + await batch_run(i);
        if i == 30 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val stats = gc_stats();
    val after = unwrap(map_get(stats, "raw_bytes_live"));
    val tasks_live = unwrap(map_get(stats, "tasks_live"));
    assert(total > 0);
    assert(tasks_live == 0);
    assert(after <= base + 4096);
    0
}
"#;
    assert_native_ok("plateau_async_tasks", src, true);
}

#[test]
fn plateau_spawn_task_group_and_channels() {
    let src = r#"
def run_group(i: i64) -> i64 {
    val ch: chan<str> = channel();
    val tg = task_group();
    val msg = concat("msg_", to_str(i));
    spawn(tg) {
        send(ch, msg)
    };
    task_group_join(tg);
    val got = recv(ch);
    len(got)
}

def main() -> i64 {
    var i = 0;
    var total = 0;
    var base = 0;
    while i < 200 {
        total = total + run_group(i);
        if i == 25 {
            gc_collect();
            base = unwrap(map_get(gc_stats(), "raw_bytes_live"));
        }
        i = i + 1;
    }
    gc_collect();
    val after = unwrap(map_get(gc_stats(), "raw_bytes_live"));
    assert(total > 0);
    assert(after <= base + 16384);
    0
}
"#;
    assert_native_ok("plateau_spawn_task_group", src, true);
}

#[test]
fn raii_drop_scope_reassignment_loop_and_conditional_move() {
    let src = r#"
record Probe {
    counter: atomic<i64>,
    tag: str,
}

trait Drop {
    def drop(p: Probe) -> i64
}

impl Drop for Probe {
    def drop(p: Probe) -> i64 {
        atomic_add(p.counter, 1);
        0
    }
}

def consume(p: Probe) -> i64 {
    len(p.tag)
}

def test_block_and_reassign(cnt: atomic<i64>) -> i64 {
    {
        val p1 = Probe { counter: cnt, tag: "block" };
    };
    assert(atomic_load(cnt) == 1);

    {
        var p2 = Probe { counter: cnt, tag: "first" };
        p2 = Probe { counter: cnt, tag: "second" };
        assert(atomic_load(cnt) == 2);
    };
    assert(atomic_load(cnt) == 3);
    0
}

def test_loop_drops(cnt: atomic<i64>) -> i64 {
    var i = 0;
    while i < 5 {
        val lp = Probe { counter: cnt, tag: "iter" };
        i = i + 1;
        if i == 2 {
            continue;
        }
        if i == 3 {
            break;
        }
    }
    0
}

def test_conditional_move(flag: bool, cnt: atomic<i64>) -> i64 {
    val p = Probe { counter: cnt, tag: "cond" };
    if flag {
        consume(move p);
    }
    0
}

def main() -> i64 {
    val cnt = atomic(0);
    test_block_and_reassign(cnt);
    assert(atomic_load(cnt) == 3);

    test_loop_drops(cnt);
    // Iterations: i=1 (back-edge), i=2 (continue), i=3 (break) => 3 drops -> 6
    assert(atomic_load(cnt) == 6);

    test_conditional_move(true, cnt);
    assert(atomic_load(cnt) == 7);

    test_conditional_move(false, cnt);
    assert(atomic_load(cnt) == 8);
    0
}
"#;
    assert_native_ok("raii_drop_determinism", src, true);
}

#[test]
fn strict_ownership_cli_allows_copy_and_rejects_moved_reuse() {
    let copy_ok_src = r#"
choice Mode { Fast, Slow }

def use_i64(x: i64) -> i64 { x + 1 }
def use_pair(p: (i64, bool)) -> i64 { if p.1 { p.0 } else { 0 } }
def use_mode(m: Mode) -> i64 { when m { Mode.Fast => 1, Mode.Slow => 2 } }

def main() -> i64 {
    val a = 10;
    val a1 = use_i64(a);
    val a2 = use_i64(a);

    val p = (5, true);
    val p1 = use_pair(p);
    val p2 = use_pair(p);

    val m = Mode.Fast;
    val m1 = use_mode(m);
    val m2 = use_mode(m);

    assert(a1 + a2 + p1 + p2 + m1 + m2 == 34);
    0
}
"#;
    let (ok_code, ok_out) =
        run_native_iris("strict_copy_ok", copy_ok_src, &["--strict-ownership"], true);
    assert_eq!(ok_code, Some(0), "Copy types must reuse cleanly:\n{ok_out}");

    let moved_list_src = r#"
def take_list(xs: list<i64>) -> i64 {
    list_len(xs)
}

def main() -> i64 {
    val xs: list<i64> = list(1, 2, 3);
    val n = take_list(xs);
    n + list_len(xs)
}
"#;
    let (err_code, err_out) = run_native_iris(
        "strict_list_move_err",
        moved_list_src,
        &["--strict-ownership"],
        false,
    );
    assert_ne!(
        err_code,
        Some(0),
        "reusing moved list under --strict-ownership must fail"
    );
    assert!(
        err_out.contains("E0382"),
        "expected E0382 diagnostic under --strict-ownership, got:\n{err_out}"
    );
}

#[test]
fn strict_copy_record_shared_borrows_and_diagnostics() {
    let ok_src = r#"
copy record Pt {
    x: i64,
    y: i64,
}

record Bag {
    tag: str,
    xs: list<i64>,
}

def sum_pt(p: Pt) -> i64 {
    p.x + p.y
}

def inspect_bag(b: &Bag) -> i64 {
    len(b.tag) + list_len(b.xs)
}

def main() -> i64 {
    val p = Pt { x: 10, y: 20 };
    val s1 = sum_pt(p);
    val s2 = sum_pt(p);

    val bag = Bag { tag: "alpha", xs: list(1, 2, 3) };
    val b1 = inspect_bag(&bag);
    val b2 = inspect_bag(&bag);
    assert(s1 + s2 == 60);
    assert(b1 + b2 == 16);
    assert(len(bag.tag) == 5);
    0
}
"#;
    let (code, out) = run_native_iris(
        "strict_copy_and_borrow",
        ok_src,
        &["--strict-ownership"],
        true,
    );
    assert_eq!(
        code,
        Some(0),
        "copy record + &T borrows must succeed:\n{out}"
    );
    assert!(
        !out.contains("IRIS_LEAK_CHECK:"),
        "strict_copy_and_borrow leaked memory:\n{out}"
    );

    let bad_copy_src = r#"
copy record Bad {
    name: str,
}

def main() -> i64 {
    val b = Bad { name: "oops" };
    len(b.name)
}
"#;
    let (bad_code, bad_out) = run_native_iris(
        "strict_copy_bad_field",
        bad_copy_src,
        &["--strict-ownership"],
        false,
    );
    assert_ne!(
        bad_code,
        Some(0),
        "copy record with non-Copy field must fail"
    );
    assert!(
        bad_out.contains("E0204"),
        "expected E0204 for copy record with str field, got:\n{bad_out}"
    );

    let move_borrowed_src = r#"
record Bag {
    tag: str,
}

record Holder {
    bag: Bag,
}

def steal(b: &Bag) -> i64 {
    val h = Holder { bag: b };
    len(h.bag.tag)
}

def main() -> i64 {
    val bag = Bag { tag: "owned" };
    steal(&bag)
}
"#;
    let (e507_code, e507_out) = run_native_iris(
        "strict_move_from_shared_ref",
        move_borrowed_src,
        &["--strict-ownership"],
        false,
    );
    assert_ne!(e507_code, Some(0), "moving out of `&T` param must fail");
    assert!(
        e507_out.contains("E0507"),
        "expected E0507 when moving shared borrow `&Bag`, got:\n{e507_out}"
    );

    let double_move_src = r#"
record Bag {
    tag: str,
}

def take_bag(b: Bag) -> i64 {
    len(b.tag)
}

def main() -> i64 {
    val bag = Bag { tag: "item" };
    val n = take_bag(bag);
    n + take_bag(bag)
}
"#;
    let (e382_code, e382_out) = run_native_iris(
        "strict_move_help_hints",
        double_move_src,
        &["--strict-ownership"],
        false,
    );
    assert_ne!(e382_code, Some(0));
    assert!(
        e382_out.contains("E0382"),
        "expected E0382, got:\n{e382_out}"
    );
    assert!(
        e382_out.contains(".clone()") || e382_out.contains("&bag"),
        "expected clone/borrow help hint in E0382 diagnostic, got:\n{e382_out}"
    );
}

#[test]
fn strict_first_class_clone_zero_leaks() {
    let ok_src = r#"
choice Expr {
    Lit(i64),
    Text(str),
}

record Item {
    title: str,
    vals: list<i64>,
}

def main() -> i64 {
    var i = 0;
    var total = 0;
    while i < 400 {
        val s = concat("iris_", to_str(i));
        val s2 = s.clone();
        total = total + len(s) + len(s2);

        val xs: list<i64> = list(i, i + 1);
        val xs2 = xs.clone();
        total = total + list_len(xs) + list_len(xs2);

        val m: map<str, i64> = map();
        map_set(m, "k", i);
        val m2 = m.clone();
        total = total + unwrap(map_get(m, "k")) + unwrap(map_get(m2, "k"));

        val opt: option<str> = some(concat("o_", to_str(i)));
        val opt2 = opt.clone();
        total = total + len(unwrap(opt)) + len(unwrap(opt2));

        val res: result<str, str> = ok(concat("r_", to_str(i)));
        val res2 = res.clone();
        total = total + len(unwrap(res)) + len(unwrap(res2));

        val pair = (concat("p_", to_str(i)), list(1, 2));
        val pair2 = pair.clone();
        total = total + len(pair.0) + len(pair2.0) + list_len(pair.1) + list_len(pair2.1);

        val arr = [concat("a", to_str(i)), concat("b", to_str(i))];
        val arr2 = arr.clone();
        total = total + len(arr[0]) + len(arr2[1]);

        val e = Expr.Text(concat("e_", to_str(i)));
        val e2 = e.clone();
        val e_n = when e { Expr.Lit(x) => x, Expr.Text(t) => len(t) };
        val e2_n = when e2 { Expr.Lit(x) => x, Expr.Text(t) => len(t) };
        total = total + e_n + e2_n;

        val item = Item { title: concat("it_", to_str(i)), vals: list(i, i + 2) };
        val item2 = item.clone();
        total = total + len(item.title) + len(item2.title) + list_len(item.vals) + list_len(item2.vals);
        i = i + 1;
    }
    assert(total > 0);
    0
}
"#;
    let (code, out) = run_native_iris(
        "strict_first_class_clone",
        ok_src,
        &["--strict-ownership"],
        true,
    );
    assert_eq!(code, Some(0), "first-class .clone() test failed:\n{out}");
    assert!(
        !out.contains("IRIS_LEAK_CHECK:"),
        "strict_first_class_clone leaked memory:\n{out}"
    );

    let drop_clone_src = r#"
record Guard {
    id: i64,
}

trait Drop {
    def drop(self: Guard) -> i64
}

impl Drop for Guard {
    def drop(self: Guard) -> i64 { 0 }
}

def main() -> i64 {
    val g = Guard { id: 1 };
    val g2 = g.clone();
    g.id + g2.id
}
"#;
    let (err_code, err_out) = run_native_iris(
        "strict_drop_no_auto_clone",
        drop_clone_src,
        &["--strict-ownership"],
        false,
    );
    assert_ne!(err_code, Some(0), "auto-cloning a Drop record must fail");
    assert!(
        err_out.contains("E0277"),
        "expected E0277 when auto-cloning a Drop record, got:\n{err_out}"
    );
}

#[test]
fn stack_struct_promotion_and_zero_rc_borrows() {
    let src = r#"
record Vec2 {
    x: f64,
    y: f64,
}

def sum_vec(v: &Vec2) -> f64 {
    v.x + v.y
}

def first_len(xs: &list<str>) -> i64 {
    list_len(xs)
}

def use_local(a: f64, b: f64) -> f64 {
    val p = Vec2 { x: a, y: b };
    sum_vec(&p) + p.x
}

def main() -> i64 {
    val xs: list<str> = list("a", "bc");
    val n = first_len(&xs);
    val s = use_local(1.5, 2.5);
    assert(n == 2);
    assert(s > 5.0);
    0
}
"#;
    let llvm_ir =
        iris::compile(src, "stack_promo", iris::EmitKind::Llvm).expect("compile to LLVM IR");
    let use_local_llvm = llvm_ir
        .split("define double @use_local(")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .expect("find use_local definition in LLVM IR");
    assert!(
        use_local_llvm.contains("alloca %Vec2"),
        "non-escaping scalar MakeStruct should promote to stack alloca:\n{use_local_llvm}"
    );
    assert!(
        !use_local_llvm.contains("@iris_alloc_bytes"),
        "stack-promoted MakeStruct must not call @iris_alloc_bytes:\n{use_local_llvm}"
    );
    assert!(
        !use_local_llvm.contains("@iris_register_native_drop"),
        "stack-promoted MakeStruct must not call @iris_register_native_drop:\n{use_local_llvm}"
    );

    let debug_mod = iris::compile_to_module_debug(src, "zero_rc").expect("compile debug module");
    let first_len_fn = debug_mod
        .functions()
        .iter()
        .find(|f| f.name == "first_len")
        .expect("find first_len in IR module");
    let has_rc = first_len_fn.blocks().iter().any(|b| {
        b.instrs.iter().any(|instr| {
            matches!(
                instr,
                iris::ir::instr::IrInstr::Retain { .. } | iris::ir::instr::IrInstr::Release { .. }
            )
        })
    });
    assert!(
        !has_rc,
        "read-only +0 borrowed param should have zero retain/release in first_len: {first_len_fn:?}"
    );
}

#[test]
fn target_takedown_strict_ownership_zero_leaks() {
    let output = Command::new(env!("CARGO_BIN_EXE_iris"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "--strict-ownership",
            "test",
            "projects/target_takedown/main.iris",
        ])
        .env("IRIS_LEAK_CHECK", "1")
        .output()
        .expect("run iris --strict-ownership test target_takedown");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "target_takedown under --strict-ownership failed:\n{combined}"
    );
    assert!(
        combined.contains("4 passed; 0 failed"),
        "expected all 4 target_takedown tests to pass:\n{combined}"
    );
    assert!(
        !combined.contains("IRIS_LEAK_CHECK:"),
        "target_takedown reported memory leaks:\n{combined}"
    );
}
