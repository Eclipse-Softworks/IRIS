//! Argument conversions and dynamic dispatch for calls written with a dot.
use iris::{compile, compile_multi, EmitKind};

#[test]
fn method_called_as_a_function_dispatches_once_and_respects_argument_names() {
    let src = r#"
trait Calc {
    def combine(self: &Self, left: i64, right: i64) -> i64
}
record Adder { bias: i64 }
record Sub { bias: i64 }
impl Calc for Adder {
    def combine(self: &Adder, left: i64, right: i64) -> i64 { self.bias + left * 10 + right }
}
impl Calc for Sub {
    def combine(self: &Sub, left: i64, right: i64) -> i64 { self.bias - left * 10 - right }
}
var seen: list<i64> = list()
def choose() -> dyn Calc {
    list_push(seen, 7)
    Sub { bias: 50 }
}
def main() -> i64 {
    val a: dyn Calc = Adder { bias: 1 }
    assert(combine(a, 4, 3) == 44)
    assert(combine(a, right = 3, left = 4) == 44)
    assert(combine(choose(), 4, 3) == 7)
    assert(seen == list(7))
    0
}
"#;
    assert_eq!(
        compile(src, "dispatch", EmitKind::Eval).unwrap().trim(),
        "0"
    );
}

#[test]
fn a_callable_field_wins_over_an_extension_with_the_same_name() {
    let src = r#"
record Job { apply: (i64) -> i64 }
record Config { scale: i64 }
def apply(job: &Job, n: i64) -> i64 { 100 }
def scale(c: &Config, n: i64) -> i64 { c.scale * n }
def main() -> i64 {
    val job = Job { apply: |n: i64| n + 4 }
    assert(job.apply(3) == 7)
    assert(apply(&job, 3) == 100)
    val c = Config { scale: 2 }
    c.scale(3)
}
"#;
    assert_eq!(compile(src, "field", EmitKind::Eval).unwrap().trim(), "6");
}

#[test]
fn trait_object_in_a_callback_and_a_variant_keeps_its_method_slots() {
    let src = include_str!("test_dotted_conversions.iris");
    let ir = compile(src, "dotted", EmitKind::Llvm).unwrap();
    // Previously the first conversion, through Job.run, produced a table
    // containing only the destructor. The callback then called that slot.
    let table = ir
        .lines()
        .find(|line| line.starts_with("@vt_Calc_Add ="))
        .expect("vtable for Add implementing Calc");
    assert!(
        table.contains("[ptr @Calc__Add__bias, ptr @Calc__Add__apply, ptr "),
        "{table}"
    );
    assert_eq!(compile(src, "dotted", EmitKind::Eval).unwrap().trim(), "0");
}

#[test]
fn qualified_variant_converts_an_array_to_a_list_once() {
    let module = "pub choice Rows { Values(list<i64>), Empty }";
    let main = r#"
bring "rows.iris"
def main() -> i64 {
    val indices = list(2, 3)
    val row = rows.Rows.Values([list_pop(indices), 4])
    assert(len(indices) == 1)
    return when row {
        rows.Rows.Values(xs) => len(xs) + xs[0],
        rows.Rows.Empty => 0,
    }
}
"#;
    let value = compile_multi(&[("rows", module), ("main", main)], "main", EmitKind::Eval).unwrap();
    assert_eq!(value.trim(), "5");
}

#[test]
fn dotted_calls_check_explicit_arguments_against_their_signatures() {
    let program = |call: &str| {
        format!(
            r#"
trait Calc {{ def apply(self: &Self, n: i64) -> i64 }}
record Add {{ n: i64 }}
impl Calc for Add {{
    def apply(self: &Add, n: i64) -> i64 {{ self.n + n }}
}}
record Job {{ run: (i64) -> i64 }}
choice Work {{ Item(i64), Skip }}
def main() -> i64 {{
    val c: dyn Calc = Add {{ n: 4 }}
    val job = Job {{ run: |n: i64| n + 3 }}
    val result = {call}
    0
}}
"#
        )
    };
    for callee in ["c.apply", "job.run", "Work.Item"] {
        let valid = format!("{callee}(7)");
        iris::compile_to_module(&program(&valid), "valid").unwrap();
        for (args, expected) in [
            ("", "E0109"),
            ("7, 8", "E0109"),
            ("\"seven\"", "E0110"),
            ("true", "E0110"),
            ("3.5", "E0110"),
        ] {
            let call = format!("{callee}({args})");
            let Err(err) = iris::compile_to_module(&program(&call), "invalid") else {
                panic!("unexpectedly accepted {call}");
            };
            assert_eq!(err.diagnostic_code(), expected, "{call}\n{err}");
        }
    }
}
