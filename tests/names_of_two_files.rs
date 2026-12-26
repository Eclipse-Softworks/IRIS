//! A name that two brought files offer is the first one's, and `iris` says so
//! (W0006). A brought file sees only its own items and those of the files it
//! brings, not the program's (E0100).

use std::path::PathBuf;
use std::process::Command;

/// Checks the program in `files`, whose first is the main one, in a folder of
/// its own. Gives whether that succeeded, and what `iris check` printed.
fn check(name: &str, files: &[(&str, &str)]) -> (bool, String) {
    let dir: PathBuf = std::env::temp_dir().join(format!("iris_two_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a folder for the test");
    for (file, text) in files {
        std::fs::write(dir.join(file), text).expect("a source file");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_iris"))
        .arg("check")
        .arg(files[0].0)
        .current_dir(&dir)
        .output()
        .expect("iris runs");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    let _ = std::fs::remove_dir_all(&dir);
    (out.status.success(), said)
}

const A: (&str, &str) = (
    "a.iris",
    "pub const SIZE: i64 = 1\npub record Rec { n: i64 }\n\
     pub def area(n: i64) -> i64 { return n * SIZE }\n",
);
const B: (&str, &str) = (
    "b.iris",
    "pub const SIZE: i64 = 100\npub record Rec { n: str }\n\
     pub def area(n: i64) -> i64 { return n * SIZE }\n",
);

#[test]
fn a_name_of_two_files_is_pointed_out_once() {
    let main = "bring \"a.iris\"\nbring \"b.iris\"\ndef main() -> i64 {\n    \
                assert(area(3) == 3)\n    assert(area(4) == 4)\n    return 0\n}\n";
    let (ok, said) = check("twice", &[("main.iris", main), A, B]);
    assert!(ok, "{said}");
    let warning = "warning[W0006]: both `a` and `b` have a `area`";
    assert_eq!(said.matches(warning).count(), 1, "{said}");
    assert!(said.contains("main.iris:4:12"), "{said}");
    assert!(said.contains("`a.area` or `b.area`"), "{said}");
}

#[test]
fn types_and_constants_are_pointed_out_too() {
    let main = "bring \"a.iris\"\nbring \"b.iris\"\ndef main() -> i64 {\n    \
                val r = Rec { n: SIZE }\n    assert(r.n == 1)\n    return 0\n}\n";
    let (ok, said) = check("types", &[("main.iris", main), A, B]);
    assert!(ok, "{said}");
    assert_eq!(said.matches("W0006").count(), 2, "{said}");
}

#[test]
fn a_name_that_says_which_one_is_meant_gets_no_warning() {
    let main = "bring \"a.iris\"\nbring \"b.iris\"\n\
                def id[Rec](v: Rec) -> Rec { return v }\n\
                def own(SIZE: i64) -> i64 {\n    val area = SIZE\n    return area\n}\n\
                def main() -> i64 {\n    assert(a.area(3) == 3 && b.area(3) == 300)\n    \
                assert(own(5) == 5 && id(2) == 2)\n    return 0\n}\n";
    let (ok, said) = check("said", &[("main.iris", main), A, B]);
    assert!(ok, "{said}");
    assert!(!said.contains("W0006"), "{said}");
}

#[test]
fn the_programs_own_item_comes_first() {
    let main = "bring \"a.iris\"\nbring \"b.iris\"\ndef area(n: i64) -> i64 { return 0 - n }\n\
                def main() -> i64 {\n    assert(area(3) == -3)\n    return 0\n}\n";
    let (ok, said) = check("own", &[("main.iris", main), A, B]);
    assert!(ok, "{said}");
    assert!(!said.contains("W0006"), "{said}");
}

#[test]
fn a_brought_file_does_not_see_the_programs_items() {
    let main = "bring \"lib.iris\"\npub record Conf { n: i64 }\npub const LIMIT: i64 = 9\n\
                var total: i64 = 0\ndef helper() -> i64 { return 7 }\n\
                def main() -> i64 {\n    return uses()\n}\n";
    let lib = "pub def uses() -> i64 {\n    total = total + LIMIT\n    \
               val c = Conf { n: 1 }\n    return helper() + c.n\n}\n";
    let (ok, said) = check("unseen", &[("main.iris", main), ("lib.iris", lib)]);
    assert!(!ok, "{said}");
    for (name, at) in [
        ("total", "lib.iris:2:5"),
        ("LIMIT", "lib.iris:2:21"),
        ("Conf", "lib.iris:3:13"),
        ("helper", "lib.iris:4:12"),
    ] {
        let error = format!("error[E0100]: cannot find `{name}` in module `lib`");
        assert!(said.contains(&error), "{name}: {said}");
        assert!(said.contains(at), "{at}: {said}");
    }
}

#[test]
fn a_brought_file_does_not_see_a_file_it_does_not_bring() {
    let main = "bring \"one.iris\"\nbring \"two.iris\"\n\
                def main() -> i64 {\n    return first() + second()\n}\n";
    let one = ("one.iris", "pub def first() -> i64 { return second() }\n");
    let two = ("two.iris", "pub def second() -> i64 { return 0 }\n");
    let (ok, said) = check("sibling", &[("main.iris", main), one, two]);
    assert!(!ok, "{said}");
    assert!(
        said.contains("cannot find `second` in module `one`"),
        "{said}"
    );
    assert!(said.contains("add `bring \"two.iris\"` to `one`"), "{said}");

    let one = (
        "one.iris",
        "bring \"two.iris\"\npub def first() -> i64 { return second() }\n",
    );
    let (ok, said) = check("brings", &[("main.iris", main), one, two]);
    assert!(ok, "{said}");
}

#[test]
fn a_library_module_is_named_as_it_is_brought() {
    let main = "bring std.json\nbring \"lib.iris\"\ndef main() -> i64 {\n    return uses()\n}\n";
    let lib = "pub def uses() -> i64 {\n    val v = json_parse(\"1\")\n    return 0\n}\n";
    let (ok, said) = check("std", &[("main.iris", main), ("lib.iris", lib)]);
    assert!(!ok, "{said}");
    assert!(said.contains("add `bring std.json` to `lib`"), "{said}");
}

#[test]
fn a_brought_files_own_names_are_its_own() {
    let main = "bring \"lib.iris\"\npub record T { n: i64 }\npub const LIMIT: i64 = 9\n\
                def helper() -> i64 { return 7 }\ndef shadowed() -> i64 { return 7 }\n\
                def main() -> i64 {\n    return uses()\n}\n";
    let lib = "pub def id[T](v: T) -> T { return v }\npub def uses() -> i64 {\n    \
               val shadowed = 3\n    val f = |helper: i64| helper + 1\n    var n = 0\n    \
               for LIMIT in 0..2 { n = n + LIMIT }\n    return id(shadowed) + f(n)\n}\n";
    let (ok, said) = check("local", &[("main.iris", main), ("lib.iris", lib)]);
    assert!(ok, "{said}");
}
