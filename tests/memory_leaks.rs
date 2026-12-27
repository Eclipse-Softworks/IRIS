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
    cmd.args(extra_args);
    if !extra_args.contains(&"--emit") {
        cmd.args(["--emit", "eval"]);
    }
    cmd.arg(&path);
    if leak_check {
        cmd.env("IRIS_LEAK_CHECK", "1")
            .env("IRIS_MEM_REPORT", "1")
            .env_remove("IRIS_FORCE_INTERP")
            .env_remove("IRIS_INTERP_FALLBACK");
    }
    let out = cmd.output().expect("launch iris binary");
    let _ = std::fs::remove_dir_all(&dir);
    if leak_check && out.status.success() {
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("IRIS_MEM_REPORT:"),
            "{name}: native memory reporting did not run"
        );
    }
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
            !output.contains("iris leak check:"),
            "{name} reported leaks:\n{output}"
        );
    }
}

#[test]
fn handler_results_transfer_one_owned_reference() {
    let src = r#"
extern def echo(s: str) -> str

def main() -> i64 {
    for i in 0..16 {
        val plain = handle { echo("abc") } with {
            echo(s) => to_upper(s)
        }
        val resumed = handle { echo("def") } with {
            echo(s) -> resume(k) => k(to_upper(s))
        }
        val same = handle { echo("value" + to_str(i)) } with {
            echo(s) -> resume(k) => k(s)
        }
        assert(plain == "ABC" && resumed == "DEF")
        assert(same == "value" + to_str(i))
    }
    0
}
"#;
    assert_native_ok("handler_results", src, true);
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
    map_set(ms, k1.clone(), i);
    map_set(ms, k2.clone(), i + 1);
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
    list_push(ls, s.clone());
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
fn tensor_pool_preserves_live_tensors_and_accounts_for_storage() {
    let src = r#"
bring std.tensor

def batch(v: f64) -> DiffTensor {
    val data: list<f64> = list()
    for i in 0..4096 {
        push(data, v)
    }
    tensor_ad_from_data(data, list(4096))
}

def main() -> i64 {
    assert(tensor_pool_init(-1) == -1)
    assert(tensor_pool_init(16384) == 0)
    val first = batch(11.0)
    val bytes = unwrap(map_get(gc_stats(), "raw_bytes_live"))
    assert(bytes >= 16384)
    assert(tensor_pool_destroy() == 0)
    assert(tensor_pool_init(16384) == 0)
    val second = batch(3.0)
    assert(first[0] == 11.0 && first[4095] == 11.0)
    assert(second[0] == 3.0)
    assert(tensor_pool_destroy() == 0)
    assert(second[4095] == 3.0)
    0
}
"#;
    assert_native_ok(
        "tensor_pool_preserves_live_tensors_and_accounts_for_storage",
        src,
        true,
    );
}

#[test]
fn reject_invalid_synchronization_operands_before_native_codegen() {
    for expression in [
        "atomic_store(42, 1)",
        "atomic_store(atomic(1), true)",
        "atomic_add(42, 1)",
        "atomic_add(atomic(1), 2.5)",
        "atomic_add(atomic(true), false)",
        "mutex_unlock(1)",
    ] {
        let source = format!("def main() -> i64 {{ {expression}; 0 }}");
        let err = iris::compile_to_module(&source, "invalid_sync")
            .expect_err("invalid synchronization operands compiled");
        assert_eq!(err.diagnostic_code(), "E0101", "{expression}: {err}");
    }
}

#[test]
fn atomic_snapshots_and_add_temporaries_are_released() {
    let src = r#"
def main() -> i64 {
    val counter = atomic(0)
    val saved = atomic(concat("old", " value"))
    val snapshot = atomic_load(saved)
    atomic_store(saved, concat("new", " value"))
    assert(snapshot == "old value" && atomic_load(saved) == "new value")
    var i = 0
    while i < 4096 {
        assert(atomic_add(counter, 1) == i + 1)
        assert(atomic_load(counter) == i + 1)
        i = i + 1
    }
    0
}
"#;
    assert_native_ok(
        "atomic_snapshots_and_add_temporaries_are_released",
        src,
        true,
    );
}

#[test]
fn mutex_returns_its_original_scalar_and_heap_payloads() {
    let src = r#"
def main() -> i64 {
    val count = mutex_new(42)
    val value = mutex_lock(count)
    mutex_unlock(count)
    assert(value == 42)
    val held = mutex_new(concat("he", "llo"))
    val text = mutex_lock(held)
    mutex_unlock(held)
    assert(text == "hello")
    0
}
"#;
    assert_native_ok(
        "mutex_returns_its_original_scalar_and_heap_payloads",
        src,
        true,
    );
}

#[test]
fn bounded_channel_grows_after_wrap_without_reserving_its_limit() {
    let src = r#"
def main() -> i64 {
    val q = channel(1000000000)
    assert(unwrap(map_get(gc_stats(), "raw_bytes_live")) < 1048576)
    for i in 0..60 { send(q, i) }
    for i in 0..40 { assert(recv(q) == i) }
    for i in 60..200 { send(q, i) }
    for i in 40..200 { assert(recv(q) == i) }
    0
}
"#;
    assert_native_ok(
        "bounded_channel_grows_after_wrap_without_reserving_its_limit",
        src,
        true,
    );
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
fn weak_handles_do_not_keep_native_containers_alive() {
    let src = r#"
def dropped_list(i: i64) -> weak_ref<list<i64>> {
    val xs: list<i64> = list(i, 42)
    val weak = weak_ref(xs)
    val live = unwrap(weak_upgrade(weak))
    assert(list_get(live, 0) == i && list_get(xs, 1) == 42)
    weak
}
def main() -> i64 {
    for i in 0..512 {
        val weak = dropped_list(i)
        assert(!weak_alive(weak))
        assert(!is_some(weak_upgrade(weak)))
        val text = weak_ref(concat("test", to_str(i)))
        assert(unwrap(weak_upgrade(text)) == concat("test", to_str(i)))
    }
    0
}
"#;
    assert_native_ok("native_weak_lifetime", src, true);
}

#[test]
fn awaited_heap_results_survive_task_drop_without_leaking() {
    let src = r#"
record Entry { name: str, id: i64 }
async def text(i: i64) -> str {
    await async_yield()
    concat("entry", to_str(i))
}
async def row(i: i64) -> Entry {
    val label = await text(i)
    Entry { name: label, id: i }
}
def main() -> i64 {
    for i in 0..256 {
        val task = row(i)
        val a = await task
        val b = await task
        assert(a.id == i && b.id == i)
        assert(a.name == concat("entry", to_str(i)) && b.name == a.name)
    }
    0
}
"#;
    assert_native_ok("owned_task_results", src, true);
}

#[test]
fn cancelled_tasks_release_executor_references_without_a_later_poll() {
    let src = r#"
async def pending() -> i64 {
    await async_sleep(60000)
    1
}
def cancel_pair() -> i64 {
    val next = pending()
    val timer = async_sleep(60000)
    task_cancel(next)
    task_cancel(timer)
    assert(task_cancelled(next) && task_cancelled(timer))
    0
}
def main() -> i64 {
    val baseline = unwrap(map_get(gc_stats(), "tasks_live"))
    for i in 0..256 { cancel_pair() }
    assert(unwrap(map_get(gc_stats(), "tasks_live")) == baseline)
    0
}
"#;
    assert_native_ok("cancelled_task_lifetime", src, true);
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
fn concurrency_fixtures_exit_without_live_allocations() {
    // The corpus compares program output. Also check the runtime report before
    // process cleanup can hide outstanding task handles or capture environments.
    for (name, source) in [
        ("concurrency_async", include_str!("concurrency_async.iris")),
        ("test_async_tasks", include_str!("test_async_tasks.iris")),
        (
            "test_contract_channels",
            include_str!("test_contract_channels.iris"),
        ),
        ("test_weak_ref", include_str!("test_weak_ref.iris")),
    ] {
        assert_native_ok(name, source, true);
    }
}

#[test]
fn parallel_loop_captures_are_released_after_join() {
    let src = r#"
def main() -> i64 {
    val total = atomic(0)
    val step = 3
    par for i in 0..0 { atomic_add(total, step) }
    par for j in 0..16 { atomic_add(total, step) }
    assert(atomic_load(total) == 48)
    0
}
"#;
    assert_native_ok("parallel_captures", src, true);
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
fn removed_guard_transfers_once_after_a_shared_list_read() {
    let src = r#"
record Guard { id: i64 }
var trace: list<i64> = list()
impl Drop for Guard {
    def drop(self: Guard) -> i64 {
        list_push(trace, self.id)
        0
    }
}
def make(id: i64) -> Guard { Guard { id: id } }
def first_id(ys: &list<Guard>) -> i64 { ys[0].id }

def work() {
    val xs = list(make(1), make(2))
    {
        val view = list_reverse(xs)
        assert(first_id(&view) == 2)
    }
    assert(list_len(trace) == 0)
    list_insert(xs, 1, make(3))
    {
        val g = list_remove(xs, 1)
        assert(g.id == 3)
    }
    assert(trace == list(3))
    list_pop(xs);
    assert(trace == list(3, 2))
    assert(xs[0].id == 1)
}

def main() -> i64 {
    work()
    assert(trace == list(3, 2, 1), to_str(trace))
    0
}
"#;
    assert_native_ok("removed_guard", src, true);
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
fn strict_shared_references_protect_payloads_and_projections() {
    for (case, source, expected) in [
        ("branch_write", "def bad(xs: &list<i64>, ys: &list<i64>, c: bool) -> i64 { val x = if c { xs } else { ys }; push(x,4); 0 }", "E0596"),
        ("branch_move", "def main() -> i64 { val xs = list(1,2); if true { spawn { println(len(xs)) } }; len(xs) }", "E0382"),
        ("double_spawn", "def main() -> i64 { val xs = list(1,2); spawn { push(xs,1) }; spawn { push(xs,2) }; 0 }", "E0382"),
        ("temporary_write", "def main() -> i64 { val xs = list(1,2); push(&xs,3); 0 }", "E0596"),
        ("closure_write", "def bad(xs: &list<i64>) -> i64 { val f = |i: i64| { push(xs, i); 0 }; f(1) }", "E0596"),
        ("own_parameter", "def take(a: list<i64>) -> i64 { len(a) } def main() -> i64 { val xs = list(1); take(&xs) }", "E0507"),
        ("dual_argument", "def f(a: &mut i64,b: &mut i64) -> i64 { *a + *b } def main() -> i64 { var a = 1; val p = &mut a; f(p,p) }", "E0382"),
        (
            "list_write",
            "def bad(xs: &list<i64>) -> i64 { push(xs, 1); 0 }",
            "E0596",
        ),
        (
            "map_write",
            r#"def bad(m: &map<str,i64>) -> i64 { map_set(m, "k", 1); 0 }"#,
            "E0596",
        ),
        (
            "field_write",
            "record R { items: list<i64> } def bad(r: &R) -> i64 { push(r.items, 1); 0 }",
            "E0596",
        ),
        (
            "nested_write",
            "def bad(xs: &list<list<i64>>) -> i64 { push(list_get(xs,0), 1); 0 }",
            "E0596",
        ),
        (
            "explicit_move",
            "def bad(xs: &list<i64>) -> list<i64> { move xs }",
            "E0507",
        ),
        (
            "reborrow",
            "def bad(xs: &list<i64>) -> i64 { val r = &mut xs; 0 }",
            "E0596",
        ),
        (
            "alias",
            "def main() -> i64 { val xs = list(1,2); val shared = &xs; push(shared,1); len(xs) }",
            "E0596",
        ),
        (
            "typed_alias",
            "def main() -> i64 { val xs = list(1,2); val r: &list<i64> = xs; push(xs,2); len(r) }",
            "E0382",
        ),
        (
            "worker_borrow",
            "def bad(xs: &list<i64>) -> i64 { spawn { println(len(xs)) }; 0 }",
            "E0373",
        ),
        (
            "worker_move",
            "def main() -> i64 { val xs = list(1,2); spawn { push(xs,1) }; len(xs) }",
            "E0382",
        ),
        (
            "worker_loan",
            "def main() -> i64 { val xs = list(1,2); val r = &xs; spawn { push(xs,1) }; len(r) }",
            "E0382",
        ),
    ] {
        let (code, output) =
            run_native_iris(case, source, &["--strict-ownership", "--emit", "ir"], false);
        assert_eq!(code, Some(1), "{case}: {output}");
        assert!(
            output.contains(expected) && output.contains(".iris:1:"),
            "{case}: {output}"
        );
    }
}

#[test]
fn reject_invalid_mutable_arguments_and_escaping_cells_even_in_default_mode() {
    for (case, source, expected) in [
        (
            "generic_cell",
            "def put[T](p: &mut T, v: T) -> i64 { *p = v; 0 } def main() -> i64 { val flag = true; put(&mut flag, 7) }",
            "error[E0101]: expected `&mut i64`, found `&mut bool`",
        ),
        (
            "raw",
            "def f(a: &mut list<i64>) -> i64 { len(a) } def bad(xs: &list<i64>) -> i64 { f(xs) }",
            "E0101",
        ),
        (
            "wrong_cell",
            "def f(a: &mut i64) -> i64 { *a } def main() -> i64 { val b = true; f(&mut b) }",
            "E0101",
        ),
        (
            "escape",
            "def main() -> i64 { var x = 1; val r = &mut x; spawn { println(*r) }; 0 }",
            "E0373",
        ),
    ] {
        let (code, output) = run_native_iris(case, source, &["--emit", "ir"], false);
        assert_eq!(code, Some(1), "{case}: {output}");
        assert!(output.contains(expected), "{case}: {output}");
    }
}

#[test]
fn strict_owned_workers_and_short_loans_release_all_resources() {
    let src = r#"
def append(xs: &mut list<i64>) -> i64 { push(xs, 3); len(xs) }
def main() -> i64 {
    val group = task_group()
    val count = atomic(0)
    val xs = list(1, 2)
    val shared = &xs
    assert(len(shared) == 2)
    assert(append(&mut xs) == 3)
    spawn(group) {
        push(xs, 4)
        atomic_add(count, len(xs))
    }
    par for i in 0..64 { atomic_add(count, 1) }
    task_group_join(group)
    assert(atomic_load(count) == 68)
    0
}
"#;
    let (code, output) = run_native_iris("strict_workers", src, &["--strict-ownership"], true);
    assert_eq!(code, Some(0), "{output}");
    assert!(!output.contains("iris leak check:"), "{output}");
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
        !out.contains("iris leak check:"),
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
        !out.contains("iris leak check:"),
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

// Calls itself, so that it is not inlined: without a call that takes `&p`, no
// record is needed at all.
def sum_vec(v: &Vec2, times: i64) -> f64 {
    if times <= 1 { return v.x + v.y }
    return v.x + v.y + sum_vec(v, times - 1)
}

def first_len(xs: &list<str>) -> i64 {
    list_len(xs)
}

def use_local(a: f64, b: f64) -> f64 {
    val p = Vec2 { x: a, y: b };
    sum_vec(&p, 2) + p.x
}

def main() -> i64 {
    val xs: list<str> = list("a", "bc");
    val n = first_len(&xs);
    val s = use_local(1.5, 2.5);
    assert(n == 2);
    assert(s == 9.5);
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
        combined.contains("6 passed; 0 failed"),
        "expected all 6 target_takedown tests to pass:\n{combined}"
    );
    assert!(
        !combined.contains("iris leak check:"),
        "target_takedown reported memory leaks:\n{combined}"
    );
}

/// Freeing a value frees its parts. For a long chain that may not take a call inside a call
/// for each link: records, options and choices, with compact nodes and without.
#[test]
fn long_chains_are_freed_without_a_deep_stack() {
    let src = r#"
choice Chain { Done, Link(i64, Chain) }
choice Listed { Done, Link(i64, Listed) }
record Cell { number: i64, next: option<Cell> }

def compact(n: i64) -> i64 {
    var all = Chain.Done
    for i in 0..n { all = Chain.Link(i, all) }
    return when all { Chain.Done => -1, Chain.Link(first, rest) => first }
}

def ordinary(n: i64) -> i64 {
    var all = Listed.Done
    for i in 0..n { all = Listed.Link(i, all) }
    val kept: list<Listed> = list()
    push(kept, all)
    return len(kept)
}

def records(n: i64) -> i64 {
    var all = Cell { number: 0, next: none }
    for i in 1..n { all = Cell { number: i, next: some(all) } }
    return all.number
}

def main() -> i64 {
    for _ in 0..3 {
        assert(compact(300000) == 299999)
        assert(ordinary(300000) == 1)
        assert(records(300000) == 299999)
    }
    return 0
}
"#;
    assert_native_ok("long_chains", src, true);
}

/// `IRIS_NO_COMPACT_CHOICES=1` leaves nothing of the compact nodes in a program, also when
/// the same program was run without it just before.
#[test]
fn compact_choices_can_be_turned_off() {
    let dir = std::env::temp_dir().join(format!("iris_compact_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("trees.iris");
    std::fs::write(
        &path,
        r#"
choice Tree { Leaf, Node(Tree, Tree) }
def grow(d: i64) -> Tree {
    return if d == 0 { Tree.Leaf } else { Tree.Node(grow(d - 1), grow(d - 1)) }
}
def count(t: &Tree) -> i64 {
    return when t { Tree.Leaf => 0, Tree.Node(l, r) => 1 + count(l) + count(r) }
}
def main() -> i64 {
    println(count(&grow(12)))
    return 0
}
"#,
    )
    .unwrap();
    // The allocations of a run: every ordinary node is one.
    let allocations = |off: bool| -> u64 {
        let mut command = Command::new(env!("CARGO_BIN_EXE_iris"));
        command.arg("run").arg(&path).env("IRIS_MEM_REPORT", "1");
        command.env_remove("IRIS_FORCE_INTERP");
        command.env_remove("IRIS_NO_COMPACT_CHOICES");
        if off {
            command.env("IRIS_NO_COMPACT_CHOICES", "1");
        }
        let out = command.output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "off {off}: {err}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "4095");
        let report = err.split("total_allocs=").nth(1).expect("a report");
        report.split(' ').next().unwrap().parse().unwrap()
    };
    for _ in 0..2 {
        let (on, off) = (allocations(false), allocations(true));
        assert!(on < 1000 && off >= 4095, "{on} with and {off} without");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
