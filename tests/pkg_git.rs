//! `iris pkg` with git dependencies, and with packages that other people wrote:
//! what a manifest may name, which commit an install takes, and that a lock
//! file means the same on another machine.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("iris_{name}_{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        TestDir(dir.canonicalize().unwrap())
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: PathBuf, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn package(dir: &Path, name: &str, dependencies: &str) {
    write(
        dir.join("iris.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nentry = \"main.iris\"\n\n[dependencies]\n{dependencies}\n"
        ),
    );
    write(dir.join("main.iris"), "def main() -> i64 { 0 }\n");
}

fn pkg(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_iris"))
        .arg("pkg")
        .args(args)
        .current_dir(dir)
        .env_remove("IRIS_REGISTRY")
        .output()
        .expect("run iris")
}

#[track_caller]
fn works(out: Output) -> String {
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{text}");
    text
}

#[track_caller]
fn refused(out: Output, why: &str) {
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "accepted: {text}");
    assert!(text.contains(why), "{text}");
}

/// A repository whose `lib.iris` changes with every commit.
struct Repo(PathBuf);

impl Repo {
    fn new(dir: PathBuf) -> Self {
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repo(dir);
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.name", "Test"]);
        repo.git(&["config", "user.email", "test@example.invalid"]);
        // Commit what the test writes, on every system.
        repo.git(&["config", "core.autocrlf", "false"]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.0)
            .output()
            .expect("git is installed");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Commits `lib.iris` with `value` in it, and gives the commit's name.
    fn commit(&self, value: i64) -> String {
        package(&self.0, "lib", "");
        write(
            self.0.join("src").join("lib.iris"),
            &format!("pub def value() -> i64 {{\n    {value}\n}}\n"),
        );
        self.git(&["add", "."]);
        self.git(&["commit", "-q", "-m", &format!("value {value}")]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// The address of a server that, like a remote one, gives a short history.
    fn url(&self) -> String {
        let path = self.0.to_string_lossy().replace('\\', "/");
        format!(
            "file:///{}",
            path.trim_start_matches("//?/").trim_start_matches('/')
        )
    }
}

#[track_caller]
fn installed_value(project: &Path, value: i64) {
    let lib = project.join(".iris/deps/lib/src/lib.iris");
    let text = std::fs::read_to_string(&lib).unwrap();
    assert!(text.contains(&format!("\n    {value}\n")), "{text}");
}

#[test]
fn a_package_cannot_name_a_folder_outside_the_project() {
    let dir = TestDir::new("pkg_names");
    write(dir.0.join("precious/notes.txt"), "keep me");
    package(&dir.0.join("evil"), "evil", "");
    let app = dir.0.join("app");
    package(&app, "app", "lib = { path = \"../lib\" }");
    let absolute = dir.0.join("precious").to_string_lossy().replace('\\', "/");
    // The project asks for `lib`. It is `lib` that names the other folder.
    for name in [
        "../../../precious",
        "..",
        ".",
        "a/b",
        "a\\\\b",
        "",
        &absolute,
    ] {
        package(
            &dir.0.join("lib"),
            "lib",
            &format!("\"{name}\" = {{ path = \"../evil\" }}"),
        );
        refused(pkg(&app, &["install"]), "dependency name");
        let notes = std::fs::read_to_string(dir.0.join("precious/notes.txt"));
        assert_eq!(notes.unwrap(), "keep me", "{name}");
    }
    let before = std::fs::read(app.join("iris.toml")).unwrap();
    refused(
        pkg(&app, &["add", "../x", "--path", "../evil"]),
        "dependency name",
    );
    assert_eq!(std::fs::read(app.join("iris.toml")).unwrap(), before);
}

#[test]
fn git_does_not_read_a_dependency_as_an_option() {
    let dir = TestDir::new("pkg_options");
    let app = dir.0.join("app");
    for dep in [
        "git = \"--upload-pack=touch RAN\"",
        "git = \"file:///x\", rev = \"--upload-pack=touch RAN\"",
        "git = \"file:///x\", branch = \"-b\"",
        "git = \"file:///x\", tag = \"\"",
    ] {
        package(&app, "app", &format!("lib = {{ {dep} }}"));
        refused(pkg(&app, &["install"]), "is not a git address");
    }
    assert!(!app.join("RAN").exists());
}

#[test]
fn an_install_takes_the_commit_tag_or_branch_that_the_manifest_names() {
    let dir = TestDir::new("pkg_versions");
    let repo = Repo::new(dir.0.join("repo"));
    let first = repo.commit(1);
    repo.commit(2);
    repo.git(&["tag", "v2"]);
    repo.git(&["checkout", "-q", "-b", "next"]);
    repo.commit(3);
    repo.git(&["checkout", "-q", "main"]);
    repo.commit(4);

    let fresh = dir.0.join("fresh");
    let kept = dir.0.join("kept");
    let ask = |extra: &str, value: i64| {
        let dep = format!("lib = {{ git = \"{}\"{extra} }}", repo.url());
        // From nothing, and in a project that has another version.
        let _ = std::fs::remove_dir_all(&fresh);
        for project in [&fresh, &kept] {
            package(project, "app", &dep);
            works(pkg(project, &["install"]));
            installed_value(project, value);
            works(pkg(project, &["verify"]));
        }
    };
    ask("", 4);
    ask(&format!(", rev = \"{first}\""), 1);
    ask(&format!(", rev = \"{}\"", &first[..10]), 1);
    ask(", tag = \"v2\"", 2);
    ask(", branch = \"next\"", 3);
    ask("", 4);

    // New commits, a tag that did not exist, and a rewritten branch.
    repo.commit(5);
    repo.git(&["tag", "v5"]);
    works(pkg(&kept, &["update", "lib"]));
    installed_value(&kept, 5);
    ask(", tag = \"v5\"", 5);
    repo.git(&["branch", "-f", "next", "v2"]);
    ask(", branch = \"next\"", 2);

    package(
        &kept,
        "app",
        &format!("lib = {{ git = \"{}\", rev = \"0123456789\" }}", repo.url()),
    );
    refused(pkg(&kept, &["install"]), "0123456789");
    refused(
        pkg(&kept, &["update", "typo"]),
        "'typo' not found in iris.toml",
    );
}

#[test]
fn a_lock_file_means_the_same_on_another_machine() {
    let dir = TestDir::new("pkg_locks");
    let repo = Repo::new(dir.0.join("repo"));
    let locked = repo.commit(1);
    let first = dir.0.join("first");
    package(&first.join("shared"), "shared", "");
    write(
        first.join("shared/src/deep/a.iris"),
        "pub def a() -> i64 { 1 }\n",
    );
    let app = first.join("app");
    package(
        &app,
        "app",
        &format!(
            "lib = {{ git = \"{}\" }}\nshared = {{ path = \"../shared\" }}",
            repo.url()
        ),
    );
    works(pkg(&app, &["install"]));
    let lock = std::fs::read_to_string(app.join("iris.lock")).unwrap();
    assert!(lock.contains(&locked), "{lock}");
    assert!(lock.contains("\"../shared\""), "{lock}");
    assert!(
        !lock.contains("first"),
        "the lock names this machine: {lock}"
    );

    // Upstream moves on. A colleague has the same files in another folder.
    repo.commit(2);
    let second = dir.0.join("second");
    for file in [
        "shared/iris.toml",
        "shared/main.iris",
        "shared/src/deep/a.iris",
        "app/iris.toml",
        "app/main.iris",
        "app/iris.lock",
    ] {
        write(
            second.join(file),
            &std::fs::read_to_string(first.join(file)).unwrap(),
        );
    }
    let app = second.join("app");
    works(pkg(&app, &["install", "--locked"]));
    installed_value(&app, 1);
    works(pkg(&app, &["verify"]));
    // What a build leaves in a local package is not a change to it.
    write(second.join("shared/target/out.txt"), "built");
    write(second.join("shared/.iris/cache/x"), "cached");
    works(pkg(&app, &["install", "--locked"]));

    let same = std::fs::read_to_string(app.join("iris.lock")).unwrap();
    assert_eq!(same, lock);
    write(
        app.join(".iris/deps/lib/src/lib.iris"),
        "pub def value() -> i64 { 9 }\n",
    );
    refused(pkg(&app, &["verify"]), "checksum mismatch");
    // Neither lost nor written to the lock file.
    refused(pkg(&app, &["install"]), "src/lib.iris");
    refused(pkg(&app, &["install", "--locked"]), "iris pkg clean");
    let same = std::fs::read_to_string(app.join("iris.lock")).unwrap();
    assert_eq!(same, lock);
    works(pkg(&app, &["clean"]));
    works(pkg(&app, &["install", "--locked"]));
    installed_value(&app, 1);
    write(
        second.join("shared/src/deep/a.iris"),
        "pub def a() -> i64 { 2 }\n",
    );
    refused(
        pkg(&app, &["install", "--locked"]),
        "checksum mismatch for 'shared'",
    );
}

#[test]
fn iris_install_is_the_short_form() {
    let dir = TestDir::new("pkg_short");
    let repo = Repo::new(dir.0.join("lib"));
    repo.commit(1);
    let install = |args: &[&str], dir: &Path| {
        Command::new(env!("CARGO_BIN_EXE_iris"))
            .arg("install")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run iris")
    };
    // Of `iris pkg install`: any kind of dependency, the lock and the checks.
    let app = dir.0.join("app");
    package(
        &app,
        "app",
        &format!("lib = {{ git = \"{}\" }}", repo.url()),
    );
    works(install(&[], &app));
    installed_value(&app, 1);
    works(pkg(&app, &["verify"]));
    package(
        &app,
        "app",
        "\"../../lib\" = \"https://example.invalid/lib\"",
    );
    refused(install(&[], &app), "dependency name");
    // With an address: a package for a folder that has no `iris.toml`.
    let help = pkg(&app, &["--help"]);
    assert_eq!(help.stdout, pkg(&app, &["help"]).stdout);
    let folder = dir.0.join("scripts");
    write(
        folder.join("main.iris"),
        "bring \"lib\"\n\ndef main() -> i64 {\n    assert(lib.answer() == 42)\n    0\n}\n",
    );
    write(
        repo.0.join("lib.iris"),
        "pub def answer() -> i64 {\n    42\n}\n",
    );
    repo.commit(2);
    works(install(&[&repo.url()], &folder));
    let ran = Command::new(env!("CARGO_BIN_EXE_iris"))
        .args(["--emit", "eval", "main.iris"])
        .env("IRIS_FORCE_INTERP", "1")
        .current_dir(&folder)
        .output()
        .expect("run iris");
    works(ran);
}

#[test]
fn a_project_cannot_be_named_after_a_file_outside_it() {
    let dir = TestDir::new("pkg_own_name");
    let app = dir.0.join("app");
    let mine = dir.0.join(format!("mine{}", std::env::consts::EXE_SUFFIX));
    write(mine.clone(), "keep me");
    let absolute = dir.0.join("mine").to_string_lossy().replace('\\', "/");
    for name in ["../mine", &absolute, "..", ""] {
        package(&app, name, "");
        for command in [&["build"][..], &["clean", "--all"]] {
            refused(pkg(&app, command), "it must be a file name");
        }
        assert_eq!(std::fs::read_to_string(&mine).unwrap(), "keep me");
    }
    package(&app, "My app 2.0", "");
    works(pkg(&app, &["build"]));
    let made = app.join(format!("My app 2.0{}", std::env::consts::EXE_SUFFIX));
    assert!(made.is_file());
    works(pkg(&app, &["clean", "--all"]));
    assert!(!made.exists());
}

/// Someone works on `lib` in a local folder, then goes back to the published
/// one. Their repository stays as it was.
#[test]
fn a_local_repository_is_never_updated_as_a_dependency() {
    let dir = TestDir::new("pkg_local");
    let upstream = Repo::new(dir.0.join("upstream"));
    upstream.commit(1);
    let mine = Repo::new(dir.0.join("mine"));
    mine.git(&["remote", "add", "origin", &upstream.url()]);
    let head = mine.commit(7);

    let app = dir.0.join("app");
    package(&app, "app", "lib = { path = \"../mine\" }");
    works(pkg(&app, &["install"]));
    installed_value(&app, 7);
    assert!(
        std::fs::symlink_metadata(app.join(".iris/deps/lib"))
            .unwrap()
            .is_symlink()
            || !app.join(".iris/deps/lib/.git").exists()
    );
    package(
        &app,
        "app",
        &format!("lib = {{ git = \"{}\" }}", upstream.url()),
    );
    works(pkg(&app, &["install"]));
    installed_value(&app, 1);
    assert_eq!(mine.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(mine.git(&["status", "--porcelain"]), "");
    assert_eq!(mine.git(&["rev-parse", "--abbrev-ref", "HEAD"]), "main");
}

/// A package beside the project's parent holds the project itself.
#[test]
fn a_package_that_contains_the_project_is_copied_once() {
    let dir = TestDir::new("pkg_parent");
    package(&dir.0, "whole", "");
    let app = dir.0.join("app");
    package(&app, "app", "whole = { path = \"..\" }");
    works(pkg(&app, &["install"]));
    works(pkg(&app, &["install"]));
    assert!(app.join(".iris/deps/whole/main.iris").is_file());
}

#[test]
fn add_and_remove_keep_the_rest_of_the_manifest() {
    let dir = TestDir::new("pkg_manifest");
    let before = "# Ask Sam before a release.\n[package]\nname = \"demo\"\nversion = \"1.0.0\" # as in the docs\nentry = \"main.iris\"\nauthors = [\"Sam\"]\n\n[dependencies]\n# because of issue 12\nutils = { path = \"../utils\" }\n\n[tool.linter]\nlevel = \"strict\"\n";
    let file = dir.0.join("iris.toml");
    let add = ["add", "json", "--registry", "json", "--version", "^1.0"];
    for ending in ["\n", "\r\n"] {
        let text = before.replace('\n', ending);
        std::fs::write(&file, &text).unwrap();
        works(pkg(&dir.0, &add));
        let line = "json = { registry = \"json\", version = \"^1.0\" }";
        let added = before.replace(
            "path = \"../utils\" }\n",
            &format!("path = \"../utils\" }}\n{line}\n"),
        );
        let now = std::fs::read_to_string(&file).unwrap();
        assert_eq!(now, added.replace('\n', ending));
        works(pkg(
            &dir.0,
            &[
                "add",
                "json",
                "--git",
                "https://example.invalid/j",
                "--tag",
                "v2",
            ],
        ));
        let now = std::fs::read_to_string(&file).unwrap();
        assert!(
            now.contains("json = { git = \"https://example.invalid/j\", tag = \"v2\" }"),
            "{now}"
        );
        works(pkg(&dir.0, &["remove", "json"]));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }
    // Written as sections of their own, or not there yet.
    for rest in ["\n[dependencies.utils]\npath = \"../utils\"\n", ""] {
        let package = "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nentry = \"main.iris\"\n";
        std::fs::write(&file, format!("{package}{rest}")).unwrap();
        works(pkg(&dir.0, &add));
        let listed = works(pkg(&dir.0, &["list"]));
        assert!(listed.contains("json"), "{listed}");
        assert_eq!(listed.contains("utils"), !rest.is_empty(), "{listed}");
    }
}

#[test]
fn a_downloaded_package_names_only_its_own_folders() {
    let dir = TestDir::new("pkg_inside");
    package(&dir.0.join("secret"), "secret", "");
    let installs = |name: &str, dependencies: &str| {
        let repo = Repo::new(dir.0.join(format!("repo_{name}")));
        package(&repo.0.join("part"), "part", "");
        repo.commit(1);
        package(&repo.0, "lib", dependencies);
        repo.git(&["commit", "-q", "-am", "dependencies"]);
        let app = dir.0.join(name);
        package(
            &app,
            "app",
            &format!("lib = {{ git = \"{}\" }}", repo.url()),
        );
        (pkg(&app, &["install"]), app)
    };
    let (out, app) = installs("inside", "part = { path = \"part\" }");
    works(out);
    assert!(app.join(".iris/deps/part/main.iris").exists());

    let (out, app) = installs("outside", "secret = { path = \"../../../../secret\" }");
    refused(out, "is outside that package");
    assert!(!app.join(".iris/deps/secret").exists());
}
