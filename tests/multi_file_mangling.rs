//! Integration tests for multi-crossfile project namespace mangling and qualified references.

use iris::{compile_multi, EmitKind};

fn eval_measurements(main: &str) -> Result<String, iris::Error> {
    let left = r#"
pub trait Measure { def value(self) -> i64 }
pub record First { n: i64 }
impl Measure for First { def value(self) -> i64 { self.n + 1 } }
pub def first(m: dyn Measure) -> i64 { m.value() }
"#;
    let right = r#"
pub trait Measure { def value(self) -> i64 }
pub record Second { n: i64 }
impl Measure for Second { def value(self) -> i64 { self.n + 10 } }
pub def second(m: dyn Measure) -> i64 { m.value() }
"#;
    compile_multi(
        &[("left", left), ("right", right), ("main", main)],
        "main",
        EmitKind::Eval,
    )
}

#[test]
fn ambiguous_dyn_trait_is_rejected_in_either_import_order() {
    for (a, b) in [("left", "right"), ("right", "left")] {
        for body in [
            "def main() -> i64 { val a: dyn Measure = First { n: 2 }; a.value() }",
            "record Pair { a: dyn Measure, b: dyn right.Measure } def main() -> i64 { 0 }",
        ] {
            let source = format!("bring \"{a}.iris\"\nbring \"{b}.iris\"\n{body}");
            let err = eval_measurements(&source).expect_err("bare trait must be ambiguous");
            assert_eq!(err.diagnostic_code(), "E0108", "{err}");
            assert!(
                err.message().contains("trait `Measure` is ambiguous"),
                "{err}"
            );
        }
    }
}

#[test]
fn qualified_dyn_traits_dispatch_to_their_own_modules() {
    let source = r#"
bring "left.iris"
bring "right.iris"
record Pair { a: dyn left.Measure, b: dyn right.Measure }
def main() -> i64 {
    val pair = Pair { a: First { n: 2 }, b: Second { n: 2 } }
    val a: dyn left.Measure = First { n: 4 }
    val b: dyn right.Measure = Second { n: 4 }
    assert(pair.a.value() == 3 && pair.b.value() == 12)
    assert(a.value() == 5 && b.value() == 14)
    assert(first(First { n: 7 }) == 8 && second(Second { n: 7 }) == 17)
    0
}
"#;
    assert_eq!(eval_measurements(source).unwrap().trim(), "0");
}

#[test]
fn a_local_dyn_trait_wins_over_imported_traits() {
    let source = r#"
bring "left.iris"
bring "right.iris"
trait Measure { def value(self) -> i64 }
record Local { n: i64 }
impl Measure for Local { def value(self) -> i64 { self.n + 100 } }
def main() -> i64 {
    val v: dyn Measure = Local { n: 4 }
    assert(v.value() == 104)
    0
}
"#;
    assert_eq!(eval_measurements(source).unwrap().trim(), "0");
}

#[test]
fn test_qualified_function_and_struct() {
    let utils_src = r#"
pub record Circle {
    radius: f64
}
pub def get_pi() -> f64 {
    3.14
}
pub def area(c: Circle) -> f64 {
    c.radius * c.radius * get_pi()
}
"#;
    let main_src = r#"
bring utils
def f() -> f64 {
    val c = utils.Circle { radius: 2.0 }
    utils.area(c)
}
"#;
    let result = compile_multi(
        &[("utils", utils_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    // 2.0 * 2.0 * 3.14 = 12.56
    assert_eq!(result.trim(), "12.56");
}

#[test]
fn test_qualified_constants() {
    let utils_src = r#"
pub const VAL: i64 = 42
"#;
    let main_src = r#"
bring utils
def f() -> i64 {
    utils.VAL
}
"#;
    let result = compile_multi(
        &[("utils", utils_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    assert_eq!(result.trim(), "42");
}

#[test]
fn test_qualified_enum_variants() {
    let utils_src = r#"
pub choice Shape {
    Circle(i64),
    Square(i64),
    Unknown
}
"#;
    let main_src = r#"
bring utils
def f() -> i64 {
    val s1 = utils.Shape.Circle(10)
    val s2 = utils.Shape.Unknown
    when s1 {
        utils.Shape.Circle(x) => x,
        utils.Shape.Square(s) => s * s,
        _ => 0
    }
}
"#;
    let result = compile_multi(
        &[("utils", utils_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    assert_eq!(result.trim(), "10");
}
