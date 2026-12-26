use super::*;
use crate::pass::gc_annotate::{compute_borrowed_params, compute_non_escaping_structs};

const RECORDS: &str = "
    copy record Point { x: i64, y: i64 }
    record Part { name: str, count: i64, at: Point, row: [i64; 2] }
    def new_part() -> Part {
        return Part { name: \"p\", count: 0, at: Point { x: 1, y: 2 }, row: [1, 2] }
    }
";

/// The writes in place found in function `name` of a program.
fn found(program: &str, name: &str) -> Vec<FieldWrite> {
    let source = format!("{RECORDS}{program}");
    let module = crate::compile_to_module(&source, "field_writes").expect("compiles");
    let borrowed = compute_borrowed_params(&module, &module.enum_defs);
    let func = module.functions.iter().find(|f| f.name == name).unwrap();
    let on_stack = compute_non_escaping_structs(func, &module.enum_defs, &borrowed);
    let mut writes: Vec<_> = field_writes(func, &on_stack).writes.into_iter().collect();
    writes.sort_by_key(|((block, at), _)| (block.0, *at));
    writes.into_iter().map(|(_, w)| w).collect()
}

/// Which fields change, with those of inner records in brackets.
fn shape(changes: &Changes) -> String {
    let fields = changes.fields.iter().map(|(i, _, change)| match change {
        Change::Value(_) => i.to_string(),
        Change::Inside(inner) => format!("{i}[{}]", shape(inner)),
    });
    fields.collect::<Vec<_>>().join(" ")
}

fn shapes(program: &str, name: &str) -> Vec<String> {
    let writes = found(program, name);
    writes.iter().map(|w| shape(&w.changes)).collect()
}

#[test]
fn a_field_behind_a_reference_is_written_in_place() {
    let writes = found(
        "def change(p: &mut Part, n: i64) -> unit { p.count = n }",
        "change",
    );
    assert_eq!(writes.len(), 1);
    assert!(matches!(writes[0].place, Place::Cell(_)));
    assert_eq!(shape(&writes[0].changes), "1");
}

#[test]
fn an_inner_record_is_changed_where_it_is_as_well() {
    let program = "def change(p: &mut Part, n: i64) -> unit { p.at.x = n }";
    assert_eq!(shapes(program, "change"), ["2[0]"]);
}

#[test]
fn an_element_of_a_list_is_written_in_place() {
    let program = "def change(ps: &mut list<Part>, i: i64) -> unit { ps[i].count = i }";
    let writes = found(program, "change");
    assert_eq!(writes.len(), 1);
    assert!(matches!(writes[0].place, Place::Element { .. }));
}

#[test]
fn a_local_record_is_reused_when_it_is_used_no_more() {
    let program = "def change(n: i64) -> Part {
        var p = new_part()
        p.count = n
        return p
    }";
    let writes = found(program, "change");
    assert_eq!(writes.len(), 1);
    assert!(matches!(writes[0].place, Place::Last { .. }));
}

/// Program state is empty until its first value: there is nothing to change.
#[test]
fn the_first_value_of_program_state_is_not_a_change() {
    let program = "
        var state: Part = Part { name: \"s\", count: 0, at: Point { x: 0, y: 0 }, row: [0, 0] }
        def change(n: i64) -> unit { state.count = n }
        def main() -> i64 { change(3)
            return state.count }";
    assert_eq!(shapes(program, "change"), ["1"]);
    let first = found(program, "main");
    assert!(first.iter().all(|w| shape(&w.changes) == "1"), "{first:?}");
}

/// The array is read out as a copy, written to, and has to be put back.
#[test]
fn an_array_that_is_written_to_counts_as_changed() {
    let program = "def change(p: &mut Part, n: i64) -> unit { p.row[1] = n }";
    assert_eq!(shapes(program, "change"), ["3"]);
}

/// Another call may change the record between the read and the write.
#[test]
fn what_a_call_may_change_is_not_taken_to_stay() {
    let program = "
        def other(p: &mut Part) -> str { p.count = p.count + 1
            for i in 0..3 { p.name = p.name + \"x\" }
            return p.name.clone() }
        def change(p: &mut Part) -> unit {
            val row = [p.row[0], 7]
            val name = other(p)
            p.row = row
            p.name = name + \"y\"
        }";
    for write in found(program, "change") {
        let changed = shape(&write.changes);
        assert!(changed.contains('0') || changed.contains('3'), "{changed}");
    }
}

/// Each instruction belongs to one write, whatever the records are put into.
#[test]
fn writes_do_not_share_instructions() {
    let source = format!(
        "{RECORDS}
        record Pair {{ a: Part, b: Part }}
        def change(p: &mut Pair, n: i64) -> unit {{
            p.a.at.x = n
            p.b.at = p.a.at
            p.a.name = p.b.name + \"x\"
            p.b = p.a.clone()
            p.b.at.y = p.a.count
        }}"
    );
    let module = crate::compile_to_module(&source, "field_writes").expect("compiles");
    let func = module
        .functions
        .iter()
        .find(|f| f.name == "change")
        .unwrap();
    let found = field_writes(func, &HashSet::new());
    assert!(!found.writes.is_empty());
    for block in func.blocks() {
        let left_out = found.skip.get(&block.id).cloned().unwrap_or_default();
        let made: HashSet<ValueId> = left_out
            .iter()
            .filter_map(|at| block.instrs[*at].result())
            .collect();
        for (at, instr) in block.instrs.iter().enumerate() {
            let write = found.writes.get(&(block.id, at));
            let used = match write {
                Some(write) => write.changes.values(),
                None if left_out.contains(&at) => continue,
                None => instr.operands(),
            };
            for v in used {
                assert!(!made.contains(&v), "%{} is needed by {instr:?}", v.0);
            }
        }
    }
}
