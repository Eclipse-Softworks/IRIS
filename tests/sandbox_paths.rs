//! Which paths a program under a policy may use, on both backends: `..`,
//! links that lead out of an allowed folder, and capitals on Windows.

use iris::security::{set_security_policy, SecurityPolicy};
use std::path::{Path, PathBuf};
use std::process::Command;

const PROGRAM: &str = r#"
bring std.fs
bring std.os
def main() -> i64 {
    val path = getenv("IRIS_CASE_PATH")
    val act = getenv("IRIS_CASE_ACT")
    if act == "read" { println(to_str(read_text(path))) }
    if act == "write" { println(to_str(write_text(path, "new"))) }
    if act == "open" { println(to_str(file_close(file_open(path, "r")))) }
    if act == "exists" { println(to_str(exists(path))) }
    if act == "list" { println(join(readdir(path), ",")) }
    if act == "mkdir" { println(to_str(make_dir(path))) }
    if act == "remove" { println(to_str(remove_file(path))) }
    if act == "delete" { println(to_str(delete_file(path))) }
    if act == "move" { println(to_str(move_file(path, getenv("IRIS_CASE_TO")))) }
    if act == "fetch" { println(to_str(replace_file(getenv("IRIS_CASE_TO"), path))) }
    if act == "copy" { println(to_str(copy_file(path, getenv("IRIS_CASE_TO")))) }
    0
}
"#;

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        // The link first: what it leads to must not be removed through it.
        let link = self.0.join("in/link");
        let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn link_folder(link: &Path, to: &Path) {
    #[cfg(windows)]
    {
        // A junction needs no privilege; `cmd` wants backslashes.
        let back = |p: &Path| p.to_string_lossy().replace('/', "\\");
        let made = Command::new("cmd")
            .args(["/C", "mklink", "/J", &back(link), &back(to)])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(to, link).unwrap();
}

/// What the program prints, or why it was stopped.
fn interpret(module: &iris::ir::module::IrModule) -> String {
    let main = module.functions().iter().find(|f| f.name == "main");
    let (result, printed) = iris::interp::eval_function_in_module_opts_capturing(
        module,
        main.unwrap(),
        &[],
        Default::default(),
    );
    match result {
        Ok(_) => printed,
        Err(e) => format!("{printed}{e:?}"),
    }
}

#[test]
fn a_policy_follows_paths_to_where_they_lead() {
    let root = Folder(std::env::temp_dir().join(format!("iris_paths_{}", std::process::id())));
    let at = |p: &str| root.0.join(p);
    std::fs::create_dir_all(at("in/private")).unwrap();
    std::fs::create_dir_all(at("out")).unwrap();
    std::fs::write(at("in/a.txt"), "inside").unwrap();
    std::fs::write(at("in/private/p.txt"), "private").unwrap();
    std::fs::write(at("out/secret.txt"), "secret").unwrap();
    link_folder(&at("in/link"), &at("out"));

    let source = at("main.iris");
    let exe = at(if cfg!(windows) { "main.exe" } else { "main" });
    std::fs::write(&source, PROGRAM).unwrap();
    let built = Command::new(env!("CARGO_BIN_EXE_iris"))
        .args(["--emit", "binary", "-o"])
        .args([&exe, &source])
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");

    let rules = SecurityPolicy {
        fs_read_allowlist: vec![at("in")],
        fs_write_allowlist: vec![at("in")],
        fs_blocklist: vec![at("in/private"), at("in/later.txt")],
        ..SecurityPolicy::default()
    };
    let inside = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let spec = format!(
        "allow_fs_read=1\nallow_fs_write=1\nallow_network=1\nallow_ffi=1\nallow_process=1\n\
         fs_read_allow={0}\nfs_write_allow={0}\nfs_block={1}\nfs_block={2}\n",
        inside(&at("in")),
        inside(&at("in/private")),
        inside(&at("in/later.txt")),
    );

    let refused = "refused";
    let mut cases = vec![
        ("read", "in/a.txt", "ok(\"inside\")"),
        ("exists", "in/a.txt", "true"),
        ("write", "in/new.txt", "ok(true)"),
        ("copy", "in/a.txt", "ok(true)"),
        ("read", "out/secret.txt", refused),
        ("read", "in/../out/secret.txt", refused),
        ("read", "in/link/secret.txt", refused),
        ("open", "in/link/secret.txt", refused),
        ("copy", "in/link/secret.txt", refused),
        ("exists", "in/link/secret.txt", refused),
        ("list", "in/link", refused),
        ("write", "in/link/new.txt", refused),
        ("mkdir", "in/link/folder", refused),
        ("remove", "in/link/secret.txt", refused),
        ("read", "in/private/p.txt", refused),
        ("read", "in/link/../private/p.txt", refused),
        ("write", "in/later.txt", refused),
        ("delete", "in/link/secret.txt", refused),
        ("delete", "out/secret.txt", refused),
        ("move", "out/secret.txt", refused),
        ("move", "in/link/secret.txt", refused),
        ("fetch", "out/copy.txt", refused),
        ("fetch", "in/later.txt", refused),
        // `in/copy.txt` is there from the copy above.
        ("move", "in/a.txt", "err(\"cannot move"),
    ];
    if cfg!(windows) {
        cases.push(("read", "IN/A.TXT", "ok(\"inside\")"));
        cases.push(("read", "in/PRIVATE/p.txt", refused));
        cases.push(("write", "in/NUL.txt", refused));
        // Dots and spaces at the end of a name are not part of it.
        cases.push(("write", "in/later.txt. .", refused));
        cases.push(("write", "in/private./new.txt", refused));
    }
    let module = iris::compile_file_to_module(&source).unwrap();
    let mut wrong = Vec::new();
    for (act, path, expected) in cases {
        std::env::set_var("IRIS_CASE_ACT", act);
        std::env::set_var("IRIS_CASE_PATH", at(path));
        std::env::set_var("IRIS_CASE_TO", at("in/copy.txt"));
        let run = Command::new(&exe)
            .env("IRIS_SECURITY_POLICY", &spec)
            .output()
            .unwrap();
        let native = format!(
            "{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        set_security_policy(rules.clone());
        let interpreted = interpret(&module);
        set_security_policy(SecurityPolicy::default());
        for (backend, said) in [("native", native), ("interpreter", interpreted)] {
            // E0407 natively, the violation itself from the library.
            let right = if expected == refused {
                said.contains("E0407") || said.contains("SecurityViolation")
            } else {
                said.starts_with(expected)
            };
            if !right {
                wrong.push(format!("{backend}: {act} {path}: {said}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(at("out/secret.txt").exists());
    assert!(!at("out/new.txt").exists() && !at("out/folder").exists());
}
