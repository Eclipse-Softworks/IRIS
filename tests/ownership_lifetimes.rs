//! Exercise the same source-to-module path that runs the CFG borrow checker.
use iris::compile_to_module;

fn rejects(source: &str, code: &str) {
    match compile_to_module(source, "lifetime") {
        Ok(_) => panic!("unexpectedly accepted {source}"),
        Err(err) => assert_eq!(err.diagnostic_code(), code, "{source}\n{err}"),
    }
}

#[test]
fn cannot_return_a_stack_reference_even_via_a_branch_or_helper() {
    for source in [
        "def bad() -> &mut i64 { var x = 1; &mut x }",
        "def bad(a: &mut i64, c: bool) -> &mut i64 {
            var x = 2; if c { a } else { &mut x }
        }",
        "def forward(p: &mut i64) -> &mut i64 { p }
         def relay(p: &mut i64) -> &mut i64 { forward(p) }
         def bad() -> &mut i64 { var x = 3; relay(&mut x) }",
    ] {
        rejects(source, "E0515");
    }
}

#[test]
fn shallow_list_copies_cannot_transfer_drop_responsibility() {
    let program = |source: &str, action: &str| {
        format!(
            "record Guard {{ id: i64 }}
             impl Drop for Guard {{ def drop(self: Guard) -> i64 {{ 0 }} }}
             def make(id: i64) -> Guard {{ Guard {{ id: id }} }}
             def main() -> i64 {{
                 val xs = list(make(1), make(2))
                 val ys = {source}
                 {action}
                 0
             }}"
        )
    };
    // The original still drops both elements. A pop used to drop one twice,
    // while inserting a fresh guard left it with no destructor at all.
    for action in [
        "list_pop(ys);",
        "val g = ys.pop(); assert(g.id == 1)",
        "list_remove(ys, 0);",
        "list_insert(ys, 0, make(3))",
        "list_push(ys, make(3))",
        "ys[0] = make(3)",
    ] {
        rejects(&program("list_reverse(xs)", action), "E0507");
        compile_to_module(&program("list(make(2), make(1))", action), "owning").unwrap();
    }
    for source in [
        "list_take(xs, 1)",
        "list_drop(xs, 1)",
        "list_slice(xs, 0, 1)",
        "list_concat(xs, xs)",
        "if list_len(xs) > 0 { list_reverse(xs) } else { list_take(xs, 1) }",
        "unwrap(some(list_reverse(xs)))",
        "(list_reverse(xs), 2).0",
    ] {
        rejects(&program(source, "list_pop(ys);"), "E0507");
        compile_to_module(&program(source, "assert(ys[0].id > 0)"), "reading").unwrap();
    }
    // Point at the operation even when a later statement reads its result.
    for call in ["list_pop(ys)", "list_remove(ys, 0)"] {
        let src = program(
            "list_reverse(xs)",
            &format!("val g = {call}\nassert(g.id > 0)"),
        );
        let Err(iris::Error::Pass(iris::error::PassError::Diag { code, diag })) =
            compile_to_module(&src, "removal")
        else {
            panic!("expected a removal diagnostic for {call}");
        };
        assert_eq!(code, "E0507");
        assert_eq!(
            diag.primary_span().unwrap().0 as usize,
            src.find(call).unwrap()
        );
    }
    // A shallow copy of scalars has no destructor to run.
    compile_to_module(
        &program("list_reverse(list(1, 2))", "list_pop(ys);"),
        "plain",
    )
    .unwrap();
}

#[test]
fn map_values_cannot_be_removed_as_owned_guards() {
    rejects(
        "record Guard { id: i64 }
         impl Drop for Guard { def drop(self: Guard) -> i64 { 0 } }
         def main() -> i64 {
             val m: map<str, Guard> = map()
             map_set(m, \"a\", Guard { id: 7 })
             val values = map_values(m)
             list_remove(values, 0);
             0
         }",
        "E0507",
    );
}

#[test]
fn a_destructor_keeps_ownership_of_its_fields() {
    let source = "record Guard { id: i64 }
        impl Drop for Guard { def drop(self: Guard) -> i64 { 0 } }
        record Pair { first: Guard }
        impl Drop for Pair { def drop(self: Pair) -> i64 { 0 } }
        def take(g: Guard) -> i64 { g.id }
        def look(g: &Guard) -> i64 { g.id }
        def main() -> i64 {
            val pair = Pair { first: Guard { id: 7 } }
            take(pair.first)
        }";
    rejects(source, "E0509");
    compile_to_module(
        &source.replace("take(pair.first)", "look(&pair.first)"),
        "valid",
    )
    .unwrap();
}

#[test]
fn a_branch_local_guard_cannot_be_borrowed_past_its_drop() {
    let source = "record Guard { id: i64 }
        impl Drop for Guard { def drop(self: Guard) -> i64 { 0 } }
        def look(g: &Guard) -> i64 { g.id }
        def read_guard(ready: bool) -> i64 {
            val spare = Guard { id: 8 }
            val r = if ready { &Guard { id: 7 } } else { &spare }
            look(r)
        }";
    rejects(source, "E0597");
    let valid = source.replace(
        "val r = if ready { &Guard { id: 7 } }",
        "val owner = Guard { id: 7 }; val r = if ready { &owner }",
    );
    compile_to_module(&valid, "valid").unwrap();
}

#[test]
fn returned_borrow_remains_live_until_last_use() {
    rejects(
        "def id(a: &mut i64) -> &mut i64 { a }
        def main() -> i64 { var x = 1; val p = id(&mut x); x = 3; *p }",
        "E0382",
    );
    compile_to_module(
        "def id(a: &mut i64) -> &mut i64 { a }
        def main() -> i64 { var x = 1; val p = id(&mut x); val y = *p; x = 3; x + y }",
        "valid",
    )
    .unwrap();
}

#[test]
fn overlapping_arguments_include_reborrows_join_points_and_returned_references() {
    rejects(include_str!("../fuzz/corpus/seed_alias.iris"), "E0382");
    for args in ["p, &mut *p", "p, id(p)", "id(p), p"] {
        rejects(
            &format!(
                "def f(a: &mut i64, b: &mut i64) -> i64 {{ *a + *b }}
            def id(a: &mut i64) -> &mut i64 {{ a }}
            def main() -> i64 {{ var x = 1; val p = &mut x; f({args}) }}"
            ),
            "E0382",
        );
    }
}

#[test]
fn disjoint_mutable_arguments_and_local_closure_are_valid() {
    compile_to_module(include_str!("../fuzz/corpus/seed_forward.iris"), "valid").unwrap();
    compile_to_module(
        "def main() -> i64 {
        var x = 1; val p = &mut x; val f = |i:i64| *p + i; f(2)
    }",
        "valid",
    )
    .unwrap();
}

#[test]
fn stack_borrow_cannot_hide_in_a_record_or_spawned_closure() {
    rejects(
        "record Saved { p: &mut i64 }
            def bad() -> Saved { var x = 1; Saved { p: &mut x } }",
        "E0515",
    );
    rejects(include_str!("../fuzz/corpus/seed_escape.iris"), "E0373");
}

#[test]
fn parallel_iterations_cannot_mutate_captures_indirectly() {
    rejects(include_str!("../fuzz/corpus/seed_par_write.iris"), "E0507");
    rejects(
        "def f(p: &mut i64) -> i64 { par for i in 0..4 { *p = i }; 0 }",
        "E0108",
    );
}

#[test]
fn forwarded_reference_suspends_the_parent_until_last_use() {
    rejects(
        "def id(a: &mut i64) -> &mut i64 { a }
        def bad(a: &mut i64) -> i64 { val p = id(a); *a = 1; *p }",
        "E0382",
    );
    compile_to_module(
        "def id(a: &mut i64) -> &mut i64 { a }
        def good(a: &mut i64) -> i64 { val p = id(a); *p = 1; *a }",
        "valid",
    )
    .unwrap();
}

#[test]
fn parallel_closures_may_read_but_cannot_mutate_shared_lists() {
    let source = "def main() -> i64 {
        val xs = list(1);
        val f = |i:i64| {push(xs,i); 0};
        par for i in 0..4 { f(i) }; len(xs)
    }";
    rejects(source, "E0108");
    compile_to_module(&source.replace("push(xs,i); 0", "len(xs)+i"), "valid").unwrap();
}

#[test]
fn shared_payloads_stay_read_only_across_calls_and_aggregates() {
    for source in [
        "def edit(x: list<i64>) -> i64 { push(x, 1); 0 }
         def bad(x: &list<i64>) -> i64 { edit(x) }",
        "def id(x: &list<i64>) -> list<i64> { x }
         def bad(x: &list<i64>) -> i64 { push(id(x), 1); 0 }",
        "record R { xs: list<i64> }
         def bad(x: &list<i64>) -> i64 { val r = R { xs: x }; push(r.xs, 1); 0 }",
        "def bad(x: &list<i64>) -> i64 { val t = (x,1); push(t.0, 1); 0 }",
    ] {
        rejects(source, "E0507");
    }
}

#[test]
fn parallel_tensor_access_requires_disjoint_iterations() {
    let program = "def scale(out: tensor<f32, [N]>) -> i64 {
        par for i in 0..8 { out[i] = out[i] * (2.0 to f32) }; 0
    }";
    compile_to_module(program, "partitioned").unwrap();
    rejects(&program.replace("out: tensor", "out: &tensor"), "E0596");
    rejects(&program.replace("out[i] =", "out[0] ="), "E0108");
    rejects(&program.replace("= out[i]", "= out[7 - i]"), "E0108");
}

#[test]
fn nested_plain_copy_result_does_not_extend_a_shared_loan() {
    compile_to_module(
        "copy record Point { x: i64 }
         copy record View { point: Point }
         record Source { point: Point }
         def snapshot(src: &Source) -> View { View { point: src.point } }
         def main() -> i64 {
            var src = Source { point: Point { x: 1 } };
            val view = snapshot(&src);
            src = Source { point: Point { x: 2 } };
            view.point.x + src.point.x
         }",
        "snapshot",
    )
    .unwrap();
}

#[test]
fn moved_list_is_rejected_by_default_in_every_front_end() {
    let source = "def take(xs: list<i64>) -> i64 { len(xs) }
        def main() -> i64 { val xs = list(1); val n = take(xs); n + len(xs) }";
    rejects(source, "E0382");
    let file = std::env::temp_dir().join(format!(
        "iris_default_ownership_{}.iris",
        std::process::id()
    ));
    std::fs::write(&file, source).unwrap();
    for err in [
        iris::compile_file(&file, iris::EmitKind::Eval).unwrap_err(),
        iris::compile_file_to_module(&file).unwrap_err(),
        iris::compile_file_text(source, &file, iris::EmitKind::Ir).unwrap_err(),
    ] {
        assert_eq!(err.diagnostic_code(), "E0382", "{err}");
    }
    for value in [None, Some("0"), Some("false")] {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_iris"));
        cmd.env_remove("IRIS_STRICT_OWNERSHIP");
        if let Some(v) = value {
            cmd.env("IRIS_STRICT_OWNERSHIP", v);
        }
        let out = cmd.args(["--emit", "ir"]).arg(&file).output().unwrap();
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && errors.contains("E0382"),
            "{errors}"
        );
    }
    std::fs::remove_file(file).unwrap();
}

#[test]
fn loop_declarations_reinitialize_only_local_owners() {
    let program = "def take(xs: list<i64>) -> i64 { len(xs) }
        def main() -> i64 {
            var n = 0;
            for i in 0..3 { val xs = list(1); n = n + take(xs) };
            n
        }";
    compile_to_module(program, "local_owner").unwrap();
    rejects(
        &program.replace(
            "for i in 0..3 { val xs = list(1);",
            "val xs = list(1); for i in 0..3 {",
        ),
        "E0382",
    );
}

#[test]
fn tuple_moves_do_not_consume_disjoint_fields() {
    let source = "def take(xs: list<i64>) -> i64 { len(xs) }
        def main() -> i64 {
            val pair = (list(1), list(2));
            val n = take(pair.0);
            n + take(pair.1)
        }";
    compile_to_module(source, "disjoint_fields").unwrap();
    rejects(&source.replace("pair.1", "pair.0"), "E0382");
}

#[test]
fn a_shared_channel_does_not_make_its_payload_copyable() {
    let source = "def post(ch: chan<list<i64>>, xs: list<i64>) -> i64 { send(ch, xs); 0 }
        def main() -> i64 {
            val ch: chan<list<i64>> = channel();
            val xs = list(1);
            val n = post(ch, xs);
            n + len(recv(ch))
        }";
    compile_to_module(source, "shared_channel").unwrap();
    rejects(&source.replace("len(recv(ch))", "len(xs)"), "E0382");
}

#[test]
fn embedded_modules_do_not_relax_user_module_ownership() {
    let code = "bring std.math
        def take(xs: list<i64>) -> i64 { len(xs) }
        pub def bad() -> i64 { val xs = list(1); val n = take(xs); n + len(xs) }";
    let main = "bring \"helper.iris\"
def main() -> i64 { bad() }";
    let mut ast = iris::compile_multi_to_ast(&[("main", main), ("helper", code)], "main").unwrap();
    let err = std::thread::spawn(move || {
        iris::compile_ast_to_module_with_effect_mode(&mut ast, "main", None, false).unwrap_err()
    })
    .join()
    .unwrap();
    assert_eq!(err.diagnostic_code(), "E0382", "{err}");
}
