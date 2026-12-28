//! The same source gives the same output, however often it is compiled.
//!
//! The order of a hash table differs from run to run. Where the compiler let
//! one decide the order of functions, or of the places on the stack for values
//! read from maps, each build of a program was another.

use iris::{compile_file, EmitKind};
use std::path::Path;

#[path = "support/parallel.rs"]
mod parallel;

#[test]
fn compiling_again_gives_the_same_output() {
    let mut files: Vec<_> = std::fs::read_dir("tests")
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy();
            name.ends_with(".iris")
                && ["generic", "hkt", "trait", "closure", "dyn", "derive", "map"]
                    .iter()
                    .any(|word| name.contains(word))
        })
        .collect();
    files.sort();
    assert!(files.len() > 10, "{files:?}");
    let ir = |path: &Path| compile_file(path, EmitKind::LlvmComplete).map_err(|e| e.to_string());
    let varies = parallel::each(&files, |path| {
        let first = ir(path);
        (0..4)
            .any(|_| ir(path) != first)
            .then(|| path.display().to_string())
    });
    let varies: Vec<String> = varies.into_iter().flatten().collect();
    assert!(varies.is_empty(), "{varies:?}");
}
