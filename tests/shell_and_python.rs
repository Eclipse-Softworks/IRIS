//! What a program gets from the command line, from the shell and from Python:
//! text with quotes, line ends and accents arrives as it was written, and both
//! backends agree. The Python part is left out where Python is not installed.

use std::process::Command;

const PROGRAM: &str = r##"bring std.ffi
bring std.os
bring std.string

def main() -> i64 {
    val given = args()
    for at in 1..list_len(given) {
        println("[" + given[at] + "]")
    }
    assert(trim(shell("echo hello")) == "hello")
    assert(trim(shell("exit 3")) == "")
    if python_version() == "Python not found" {
        println("no Python")
        return 0
    }
    assert(starts_with(python_version(), "Python 3."), python_version())
    assert(python_eval("1 + 2") == "3")
    assert(python_eval("'a\"b' + \"c'd\" + '%PATH%$HOME'") == "a\"bc'd%PATH%$HOME")
    assert(python_eval("'é漢' * 2") == "é漢é漢")
    assert(python_eval("'x\\ny'") == "x\ny")
    assert(python_eval("len('" + repeat("z", 9000) + "')") == "9000")
    assert(python_call("os.path", "basename", "x/a \"b\" & c.txt") == "a \"b\" & c.txt")
    assert(python_call("builtins", "str.upper", "abc") == "ABC")
    // Any arguments, in order or by name.
    assert(py_call_json("math", "pow", "[2, 10]") == "1024.0")
    assert(py_call_json("json", "dumps", "{\"obj\": [1, \"é'\\\\\"], \"separators\": [\"-\", \":\"], \"ensure_ascii\": false}") == "\"[1-\\\"é'\\\\\\\\\\\"]\"")
    assert(starts_with(py_call_json("math", "sqrt", "[-1]"), "error: "))
    val wrong = python_call("no_such_module_here", "f", "")
    assert(starts_with(wrong, "error: ") && contains(wrong, "ModuleNotFoundError"), wrong)
    // A script's exit code, and what it prints, in order with our own lines.
    println("before")
    assert(python_exec("import sys\nprint('from Python')\nsys.exit(3)") == 3)
    println("after")
    val file = getenv("IRIS_TEST_SCRIPT")
    assert(python_exec(file) == 5)
    assert(python_call(file, "twice", "ab") == "abab")
    assert(py_call_json(file, "twice", "[[1, 2]]") == "[1, 2, 1, 2]")
    println("checked")
    return 0
}
"##;

const SCRIPT: &str = "import sys
def twice(s): return s * 2
if __name__ == '__main__':
    sys.exit(5)
";

const ARGUMENTS: [&str; 7] = [
    "one",
    "two words",
    "q\"uote",
    "",
    "back\\slash\\",
    "%PATH%",
    "é漢",
];

#[test]
fn text_arrives_as_written_on_both_backends() {
    // The space and the quote in the names are part of the test.
    let dir = std::env::temp_dir().join(format!("iris it's here {}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the test folder");
    let source = dir.join("program.iris");
    let script = dir.join("a script.py");
    std::fs::write(&source, PROGRAM).expect("write the program");
    std::fs::write(&script, SCRIPT).expect("write the script");

    let mut outputs = Vec::new();
    for interpreted in [false, true] {
        let mut iris = Command::new(env!("CARGO_BIN_EXE_iris"));
        iris.arg("run").arg(&source).arg("--").args(ARGUMENTS);
        iris.env("IRIS_TEST_SCRIPT", &script);
        iris.env_remove("IRIS_FORCE_INTERP");
        if interpreted {
            iris.env("IRIS_FORCE_INTERP", "1");
        }
        let ran = iris.output().expect("run the program");
        let text = String::from_utf8_lossy(&ran.stdout).replace('\r', "");
        assert!(
            ran.status.success(),
            "interpreted: {interpreted}\n{text}\n{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        outputs.push(text);
    }
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(outputs[0], outputs[1], "the backends differ");
    let lines: Vec<&str> = outputs[0].lines().collect();
    let given: Vec<String> = ARGUMENTS.iter().map(|a| format!("[{a}]")).collect();
    assert_eq!(lines[..given.len()], given[..]);
    if lines[given.len()] != "no Python" {
        assert_eq!(
            lines[given.len()..],
            ["before", "from Python", "after", "checked"]
        );
    }
}
