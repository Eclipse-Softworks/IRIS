//! Integration tests: async/await
//!
//! `async def` returns a `task<T>`. The compiler turns the body into a
//! resumable state machine (`pass::async_lower`) run by a cooperative
//! executor on the calling thread; `await` yields the task's result.

use iris::{compile, EmitKind};

#[test]
fn workers_cannot_take_tasks_from_another_scheduler() {
    for (binding, worker) in [
        ("leaf(8)", "spawn { println(await t) }"),
        ("leaf(8)", "par for i in 0..2 { println(await t) }"),
        ("[leaf(8)]", "spawn { println(await t[0]) }"),
    ] {
        let src = format!(
            "async def leaf(x: i64) -> i64 {{ x + 1 }}\n\
             def main() -> unit {{ val t = {binding}; {worker}; }}"
        );
        let err = compile(&src, "test", EmitKind::Ir).expect_err("cross-thread task capture");
        assert!(err.to_string().contains("thread-local task"), "{err}");
    }
}

// 1. async def compiles to IR (a constructor plus a state-machine poll function)
#[test]
fn test_async_def_compiles_to_ir() {
    let src = r#"
def train() -> i64 {
    val batch = await fetch(0)
    batch
}
async def fetch(id: i64) -> i64 { id * 2 }
"#;
    let out = compile(src, "test", EmitKind::Ir).expect("should compile to IR");
    assert!(
        out.contains("fetch"),
        "IR should contain fetch function, got:\n{}",
        out
    );
    assert!(
        out.contains("__poll_fetch"),
        "IR should contain the task's poll function, got:\n{}",
        out
    );
    assert!(
        out.contains("async_task_new"),
        "the constructor should create a task, got:\n{}",
        out
    );
    assert!(
        out.contains("train"),
        "IR should contain train function, got:\n{}",
        out
    );
}

// 2. await call returns correct value
#[test]
fn test_await_call_returns_value() {
    let src = r#"
def train() -> i64 {
    val batch = await fetch(3)
    batch
}
async def fetch(id: i64) -> i64 { id * 2 }
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(
        out.trim(),
        "6",
        "await fetch(3) should return 6, got: {}",
        out.trim()
    );
}

// 3. await with arithmetic in async body
#[test]
fn test_async_basic_arithmetic() {
    let src = r#"
def run() -> i64 {
    await compute(5)
}
async def compute(x: i64) -> i64 { x + 10 }
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(
        out.trim(),
        "15",
        "await compute(5) should return 15, got: {}",
        out.trim()
    );
}

// 4. multiple awaits in one function
#[test]
fn test_async_multiple_awaits() {
    let src = r#"
def run() -> i64 {
    val a = await double(2)
    val b = await triple(3)
    a + b
}
async def double(x: i64) -> i64 { x * 2 }
async def triple(x: i64) -> i64 { x * 3 }
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(
        out.trim(),
        "13",
        "double(2)+triple(3) should return 13, got: {}",
        out.trim()
    );
}

// 5. an async call returns a task; `recv` on it also waits for the result
#[test]
fn test_async_no_await_still_works() {
    let src = r#"
def run() -> i64 {
    val ch = pure_fn(4)
    recv(ch)
}
async def pure_fn(x: i64) -> i64 { x * x }
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(
        out.trim(),
        "16",
        "pure_fn(4) should return 16, got: {}",
        out.trim()
    );
}

// 6. await in let binding with subsequent use
#[test]
fn test_await_in_let_binding() {
    let src = r#"
def run() -> i64 {
    val x = await get_val()
    x + 1
}
async def get_val() -> i64 { 42 }
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(
        out.trim(),
        "43",
        "await value() + 1 should return 43, got: {}",
        out.trim()
    );
}

// 7. async with conditional body
#[test]
fn test_async_with_conditional() {
    let src = r#"
def run() -> i64 {
    await fetch_cond(1)
}
async def fetch_cond(flag: i64) -> i64 {
    if flag == 1 { 100 } else { 200 }
}
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(
        out.trim(),
        "100",
        "async with conditional should return 100, got: {}",
        out.trim()
    );
}

// 8. chained async calls
#[test]
fn test_async_chain() {
    let src = r#"
def pipeline() -> i64 {
    val a = await step1(5)
    await step2(a)
}
async def step1(x: i64) -> i64 { x + 1 }
async def step2(x: i64) -> i64 { x * 2 }
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(
        out.trim(),
        "12",
        "pipeline should return 12, got: {}",
        out.trim()
    );
}

// 9. Many outstanding tasks all complete. They run on the calling thread's
// cooperative executor, so nothing is queued for the spawn workers.
#[test]
fn test_many_tasks_share_one_executor() {
    let src = r#"
extern def iris_async_queued_tasks() -> i64 effect thread

def run() -> i64 effect thread, alloc {
    val pending: list<task<i64>> = list()
    for i in 0..128 {
        list_push(pending, square(i));
    }
    var total = 0
    for i in 0..128 {
        total = total + await list_get(pending, i)
    }
    if iris_async_queued_tasks() != 0 { return -1 }
    return total
}

async def square(value: i64) -> i64 {
    return value * value
}
"#;
    let out = compile(src, "async_bounded", EmitKind::Eval).expect("native async eval");
    assert_eq!(out.trim(), "690880");
}
