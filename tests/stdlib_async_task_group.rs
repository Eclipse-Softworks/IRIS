use iris::compile_to_module;
use iris::ir::types::IrType;

#[test]
fn std_async_task_group_wrapper_uses_the_builtin_nominal_type() {
    let async_stdlib = include_str!("../src/stdlib/async.iris");
    let source = format!(
        "{}\n{}",
        async_stdlib,
        r#"
def main() -> i64 {
    val group: task_group = task_group()
    task_group_join(group);
    0
}
"#
    );
    let module = compile_to_module(&source, "stdlib_async_task_group")
        .expect("std.async must compile with the task_group builtin type");

    let wrapper = module
        .function_by_name("new_task_group")
        .expect("std.async wrapper");
    assert_eq!(wrapper.return_ty, IrType::TaskGroup);
}

// A successful print followed by a CRT abort must still fail the test.
#[cfg(windows)]
#[test]
fn task_group_workers_exit_cleanly_on_windows() {
    use std::process::Command;

    let binary = std::env::temp_dir().join(format!("iris_group_exit_{}.exe", std::process::id()));
    let build = Command::new(env!("CARGO_BIN_EXE_iris"))
        .args(["build", "examples/05_concurrency/task_groups.iris", "-o"])
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    for _ in 0..8 {
        let result = Command::new(&binary).output().unwrap();
        assert!(
            result.status.success()
                && String::from_utf8_lossy(&result.stdout).contains("task groups: ok"),
            "{}\n{}\n{}",
            result.status,
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let _ = std::fs::remove_file(binary);
}
