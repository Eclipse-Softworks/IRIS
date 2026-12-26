//! Phase 91: REPL — interactive evaluation of IRIS source lines.

use iris::ReplState;

// ── 1. Basic expression ──────────────────────────────────────────────────────

#[test]
fn test_repl_basic_expr() {
    let mut repl = ReplState::new();
    let result = repl.eval("1 + 2").unwrap();
    assert_eq!(result.trim(), "3");
}

// ── 2. Val binding then use ──────────────────────────────────────────────────

#[test]
fn test_repl_val_binding_and_use() {
    let mut repl = ReplState::new();
    repl.eval("val x = 10").unwrap();
    let result = repl.eval("x + 5").unwrap();
    assert_eq!(result.trim(), "15");
}

// ── 3. Function definition then call ────────────────────────────────────────

#[test]
fn test_repl_function_def_and_call() {
    let mut repl = ReplState::new();
    repl.eval("def sq(n: i64) -> i64 { n * n }").unwrap();
    let result = repl.eval("sq(5)").unwrap();
    assert_eq!(result.trim(), "25");
}

// ── 4. Record definition and field access ────────────────────────────────────

#[test]
fn test_repl_record_and_field_access() {
    let mut repl = ReplState::new();
    repl.eval("record Point { x: i64, y: i64 }").unwrap();
    repl.eval("val p = Point { x: 10, y: 20 }").unwrap();
    let result = repl.eval("p.x").unwrap();
    assert_eq!(result.trim(), "10");
}

// ── 5. Reset clears all state ────────────────────────────────────────────────

#[test]
fn test_repl_reset_clears_state() {
    let mut repl = ReplState::new();
    repl.eval("def sq(n: i64) -> i64 { n * n }").unwrap();
    repl.reset();
    // After reset, sq is no longer defined — should error.
    let result = repl.eval("sq(5)");
    assert!(result.is_err(), "expected error after reset but got Ok");
}

// ── 6. Error recovery: bad input leaves state intact ────────────────────────

#[test]
fn test_repl_error_recovery() {
    let mut repl = ReplState::new();
    // Malformed input should return an error.
    let bad = repl.eval("@@@not iris@@@");
    assert!(bad.is_err());
    // Valid input still works afterwards.
    let good = repl.eval("1 + 1").unwrap();
    assert_eq!(good.trim(), "2");
}

// ── 7. Multiple val bindings accumulate ─────────────────────────────────────

#[test]
fn test_repl_multiple_val_bindings() {
    let mut repl = ReplState::new();
    repl.eval("val a = 3").unwrap();
    repl.eval("val b = 7").unwrap();
    let result = repl.eval("a + b").unwrap();
    assert_eq!(result.trim(), "10");
}

// ── 8. choice / enum type usable in REPL session ────────────────────────────

#[test]
fn test_repl_choice_enum() {
    let mut repl = ReplState::new();
    // Defining a choice type returns a "defined: ..." acknowledgement.
    let ack = repl.eval("choice Color { Red, Green, Blue }").unwrap();
    assert!(
        ack.contains("Color"),
        "expected 'Color' in ack, got: {}",
        ack
    );
    // Subsequent arithmetic still works.
    let result = repl.eval("2 * 3").unwrap();
    assert_eq!(result.trim(), "6");
}

// ── 9. What the session keeps ───────────────────────────────────────────────

/// Enters each input and compares what it says.
#[track_caller]
fn session(steps: &[(&str, &str)]) {
    let mut repl = ReplState::new();
    for (input, says) in steps {
        let said = match repl.eval(input) {
            Ok(said) => said,
            Err(error) => iris::diagnostics::render_error(repl.error_source(), &error),
        };
        if let Some(part) = says.strip_prefix("..") {
            assert!(said.contains(part), "{input}\nsaid: {said}\nnot: {part}");
        } else {
            assert_eq!(said, *says, "{input}");
        }
    }
}

#[test]
fn an_input_runs_once() {
    // `val r` was evaluated again by every later input, and the first
    // function without parameters answered for the input itself.
    session(&[
        (
            "def five() -> i64 { println(\"called\"); 5 }",
            "defined: five",
        ),
        ("val n = five()", "called"),
        ("n + 1", "6"),
        ("val r = random()", "defined: r"),
        ("val same = r", "defined: same"),
        ("r == same", "true"),
        ("1 + 1", "2"),
    ]);
}

#[test]
fn changes_last() {
    session(&[
        ("var n = 1", "defined: n"),
        ("n = n + 1", ""),
        ("n += 5", ""),
        ("n", "7"),
        ("for i in 0..3 { n = n + i }", ""),
        ("while n > 8 { n = n - 1 }", ""),
        ("if n > 3 { println(\"big\") }", "big"),
        ("n", "8"),
        ("val xs: list<i64> = list()", "defined: xs"),
        ("push(xs, 4)", ""),
        ("push(xs, n)", ""),
        ("xs", "[4, 8]"),
        ("val m: map<str, i64> = map()", "defined: m"),
        ("map_set(m, \"k\", 1)", ""),
        ("m", "{\"k\": 1}"),
        ("record Point { x: i64, y: i64 }", "defined: Point"),
        ("var p = Point { x: 1, y: 2 }", "defined: p"),
        ("p.x = 9", ""),
        ("p", "Point { x: 9, y: 2 }"),
        ("val count = atomic(3)", "defined: count"),
        ("atomic_add(count, 4)", "7"),
        ("atomic_load(count)", "7"),
        ("val (a, b) = (1, \"two\")", "defined: a, b"),
        ("f\"{a} {b}\"", "1 two"),
        ("val y = 5; y * 2", "10"),
    ]);
}

#[test]
fn values_have_text() {
    session(&[
        ("some(3)", "some(3)"),
        ("(1, \"a\")", "(1, \"a\")"),
        ("[1,\n2]", "[1, 2]"),
        ("\"hi\"", "hi"),
        ("println(\"printed\")", "printed"),
        ("-5", "-5"),
        ("7 // the rest is a comment", "7"),
        ("// only a comment", ""),
        ("list_map(array_to_list([1, 2]), |x: i64| x * 2)", "[2, 4]"),
        ("|x: i64| x + 1", "<|i64| -> i64>"),
        ("choice Op { Halt, Add(i64) }", "defined: Op"),
        ("Op.Add(4)", "Op.Add(4)"),
        ("when Op.Add(4) { Op.Halt => 0, Op.Add(n) => n }", "4"),
    ]);
}

#[test]
fn a_function_value_keeps_what_it_captured() {
    session(&[
        ("var n = 2", "defined: n"),
        ("val f = |x: i64| x * n", "defined: f"),
        ("n = 100", ""),
        ("f(3)", "6"),
        ("f(4)", "8"),
        ("val g = |x: i64| f(x) + 1", "defined: g"),
        ("g(5)", "11"),
        ("g(6)", "13"),
        (
            "def make(k: i64) -> |i64| -> i64 { |x: i64| x + k }",
            "defined: make",
        ),
        ("val fs: list<|i64| -> i64> = list()", "defined: fs"),
        ("push(fs, make(1))", ""),
        ("push(fs, make(2))", ""),
        ("fs[0](10) + fs[1](10)", "23"),
    ]);
}

#[test]
fn a_moved_value_is_gone() {
    session(&[
        ("record Point { x: i64 }", "defined: Point"),
        ("val p = Point { x: 1 }", "defined: p"),
        ("p", "Point { x: 1 }"),
        ("val s = &p", "defined: s"),
        ("s.x", "1"),
        ("val q = p", "defined: q"),
        ("p", "..use of moved value `p`"),
        ("p", "..`val q = p`"),
        ("q.x", "1"),
        ("val p = 3", "defined: p"),
        ("p", "3"),
    ]);
}

#[test]
fn a_later_definition_replaces_an_earlier_one() {
    session(&[
        (
            "def f() -> i64 { 1 }\ndef g() -> i64 { f() * 10 }",
            "defined: f, g",
        ),
        ("g()", "10"),
        ("def f() -> i64 { 2 }", "defined: f"),
        ("g()", "20"),
        // It would leave `g` broken, so nothing changes.
        ("def f() -> str { \"a\" }", "..error"),
        ("g()", "20"),
        ("pub record Point { x: i64 }", "defined: Point"),
        ("val p = Point { x: 1 }", "defined: p"),
        ("val n = 1", "defined: n"),
        (
            "record Point { x: i64, y: i64 }",
            "defined: Point\nremoved: p (made with the earlier definition)",
        ),
        ("n", "1"),
        ("trait Shape { def area(self) -> i64 }", "defined: Shape"),
        (
            "impl Shape for Point { def area(self) -> i64 { self.x * self.y } }",
            "defined: impl Shape for Point",
        ),
        ("val d: dyn Shape = Point { x: 2, y: 3 }", "defined: d"),
        ("d.area()", "6"),
    ]);
}

#[test]
fn modules_are_brought_as_in_a_file() {
    session(&[
        ("bring std.math", "loaded: std.math"),
        ("gcd(12, 8)", "4"),
        ("bring std.nofile", "..there is no module `std.nofile`"),
        (":bring std.nofile", "..there is no module `std.nofile`"),
        ("gcd(9, 6)", "3"),
    ]);
}

#[test]
fn an_error_is_about_the_input() {
    session(&[
        ("val before = 1", "defined: before"),
        ("before + missing", "..cannot find `missing`"),
        ("before + missing", ".. --> 1:10"),
        ("val z = 1 +\nmissing", ".. --> 2:1"),
        ("val z = missing()", "..cannot find `missing`"),
        ("z", "..cannot find `z`"),
        ("1 / 0", "..division by zero"),
        ("1 }", "..found '}'"),
        ("(1", "..unexpected end"),
        ("return 5", "..no function here to return from"),
        ("import foo", "..`bring`, not `import`"),
        ("struct A { x: i64 }", "..`record`, not `struct`"),
        ("before", "1"),
    ]);
}

#[test]
fn commands_say_what_the_session_holds() {
    session(&[
        ("def f() -> i64 { 1 }", "defined: f"),
        ("var n = 41", "defined: n"),
        ("n = n + 1", ""),
        ("val g = |x: i64| x + n", "defined: g"),
        (":env", "..def f() -> i64 { 1 }"),
        (":env", "..var n: i64 = 42"),
        (":env", "..val g: |i64| -> i64"),
        (":type g", ": |i64| -> i64"),
        (":type some(n)", ": option<i64>"),
        (":type read_line()", ": str"),
        (":ir n + 1", "..add"),
        (":reset", "session cleared"),
        (":env", "(empty session)"),
    ]);
}

#[test]
fn a_prompt_knows_when_more_is_to_come() {
    use iris::repl::wants_more;
    for text in ["def f() {", "(1 +", "[1,\n2,", "val x =", "1 +", "{ \"}\""] {
        assert!(wants_more(text), "{text}");
    }
    for text in [
        "1 + 1",
        "\"{\"",
        "def f() { }",
        "f\"{1}\"",
        "// {",
        "}",
        "\"open",
    ] {
        assert!(!wants_more(text), "{text}");
    }
}
