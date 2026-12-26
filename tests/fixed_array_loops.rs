//! Fixed arrays of scalars read out of containers inside long loops
//! (known-issues #174).
//!
//! Such an array is copied onto the stack when it is read. The copy was an
//! `alloca` at the read itself, which LLVM takes again on every pass of a loop
//! and gives back only when the function returns, so a loop of a few hundred
//! thousand reads overflowed the stack. The storage is now reserved once per
//! frame, and an array kept into the next pass of the loop is copied into
//! storage of its own (tests/test_array_list_values.iris checks that part on
//! both backends; this loop is too long for the interpreter's default step
//! limit, and the overflow was native only).

use iris::{compile, EmitKind};

#[test]
fn reading_arrays_out_of_containers_in_a_long_loop_does_not_grow_the_stack() {
    let src = r#"
def total(a: [i64; 4]) -> i64 {
    return a[0] + a[1] + a[2] + a[3]
}

def main() -> i64 {
    val grid = [[1, 2, 3, 4], [5, 6, 7, 8]]
    val m: map<str, [i64; 4]> = map()
    map_set(m, "k", [1, 1, 1, 1])
    val o: option<[i64; 4]> = some([2, 2, 2, 2])
    var s = 0
    for i in 0..400000 {
        s = s + total(grid[i % 2])
        s = s + total(unwrap(map_get(m, "k")))
        s = s + total(unwrap(o))
    }
    assert(s == 400000 / 2 * (10 + 26) + 400000 * 4 + 400000 * 8)
    return 0
}
"#;
    let result = compile(src, "fixed_array_loops", EmitKind::Eval)
        .unwrap_or_else(|e| panic!("the loop must run to the end: {e}"));
    assert_eq!(result.trim(), "0");
}
