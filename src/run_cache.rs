//! Programs that `iris run` built earlier.
//!
//! `iris run` used to compile, link and delete a new executable every time,
//! also when nothing had changed since the last run. It now keeps the
//! executable, with a note of every file that went into it, and starts it
//! again when all of them still hold the same text.
//!
//! ```text
//! ~/.iris/cache/runs/
//!   <id>.json        what was read, and the folder of the program
//!   <id>-<n>/x.exe   the program
//! ```
//!
//! `<id>` is a hash of what a build depends on besides its files: this
//! compiler, its settings, the `IRIS_*` variables, the working directory
//! (messages name files relative to it) and the path of the program.
//! `IRIS_NO_CACHE=1` and `--no-cache` turn it off.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Programs kept, and the space they may take: the oldest go first.
const KEPT_PROGRAMS: usize = 48;
const KEPT_BYTES: u64 = 400 << 20;

/// What one build read and said.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Inputs {
    /// Each file, and the SHA-256 of the text that was compiled.
    files: Vec<(PathBuf, String)>,
    /// Each `bring` of a file, and the file it stood for.
    brings: Vec<Brought>,
    /// The warnings that were printed, to be printed again.
    warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Brought {
    name: String,
    from: PathBuf,
    search: Vec<PathBuf>,
    found: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    inputs: Inputs,
    folder: String,
    program: String,
    bytes: u64,
    /// The [`check_value`] of the program.
    check: u64,
}

/// The build being noted, if there is one. One at a time: only `iris run`
/// asks for it.
static NOTED: Mutex<Option<Inputs>> = Mutex::new(None);

fn note(add: impl FnOnce(&mut Inputs)) {
    if let Ok(mut noted) = NOTED.lock() {
        if let Some(inputs) = noted.as_mut() {
            add(inputs);
        }
    }
}

pub(crate) fn note_file(path: &Path, text: &str) {
    note(|inputs| {
        // The program is first opened by the path it was given, a brought file
        // by its full one.
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        inputs.files.push((path, hash(text.as_bytes())));
    });
}

pub(crate) fn note_bring(name: &str, from: &Path, search: &[PathBuf], found: &Path) {
    note(|inputs| {
        inputs.brings.push(Brought {
            name: name.to_owned(),
            from: from.to_path_buf(),
            search: search.to_vec(),
            found: found.to_path_buf(),
        });
    });
}

/// Prints a warning about the program being compiled.
pub(crate) fn warn(text: String) {
    eprintln!("{text}");
    note(|inputs| inputs.warnings.push(text));
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Starts noting what the compiler reads.
pub fn start_noting() {
    if let Ok(mut noted) = NOTED.lock() {
        *noted = Some(Inputs::default());
    }
}

/// What was read since [`start_noting`].
pub fn stop_noting() -> Option<Inputs> {
    NOTED.lock().ok()?.take()
}

impl Inputs {
    /// Whether a build would read the same texts now.
    fn unchanged(&self) -> bool {
        !self.files.is_empty()
            && self
                .files
                .iter()
                .all(|(path, was)| fs::read(path).is_ok_and(|text| hash(&text) == *was))
            // A new file may be found before the one that was used.
            && self.brings.iter().all(|bring| {
                crate::compiler::find_brought(&bring.name, &bring.from, &bring.search)
                    .is_some_and(|found| found == bring.found)
            })
    }
}

/// Where the program of one `iris run` command line is kept.
pub struct Slot {
    folder: PathBuf,
    id: String,
}

/// A program that is still up to date.
pub struct Kept {
    pub program: PathBuf,
    pub warnings: Vec<String>,
    inputs: Inputs,
}

impl Kept {
    /// The lines of the program's files, to place a runtime error in them.
    /// `None` when they were changed while the program ran.
    pub fn lines(&self, main: &Path) -> Option<std::sync::Arc<crate::ir::module::SourceLines>> {
        if !self.inputs.unchanged() {
            return None;
        }
        let compiler = crate::compiler::FileCompiler::new();
        compiler.compile_file_to_ast(main, &[]).ok()?.source_lines
    }
}

/// Variables that change what a compile prints or leaves behind, which a kept
/// program could not repeat.
const NOT_KEPT: [&str; 6] = [
    "IRIS_NO_CACHE",
    "IRIS_KEEP_BUILD_DIR",
    "IRIS_TYPECK",
    "IRIS_MONO",
    "IRIS_DEBUG",
    "IRIS_SANITIZE",
];

impl Slot {
    /// The slot for running `path` with `settings`, or `None` when programs
    /// are not to be kept.
    pub fn new(path: &Path, settings: &[std::ffi::OsString]) -> Option<Slot> {
        if NOT_KEPT.iter().any(|name| std::env::var_os(name).is_some()) {
            return None;
        }
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
        let folder = PathBuf::from(home).join(".iris").join("cache").join("runs");
        Self::at(folder, path, settings)
    }

    fn at(folder: PathBuf, path: &Path, settings: &[std::ffi::OsString]) -> Option<Slot> {
        let compiler = std::env::current_exe().ok()?;
        let file = fs::metadata(&compiler).ok()?;
        let built = file.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH);
        let mut text = format!(
            "{} {compiler:?} {} {:?}\n{:?}\n{:?}\n{settings:?}\n",
            env!("CARGO_PKG_VERSION"),
            file.len(),
            built.ok()?,
            path.canonicalize().ok()?,
            std::env::current_dir().ok()?,
        );
        let mut variables: Vec<_> = std::env::vars_os()
            .filter(|(name, _)| {
                let name = name.to_string_lossy();
                // Those `iris run` sets for its program are not settings.
                let set = ["IRIS_ERROR_FILE", "IRIS_SHOW_OUTPUT"].contains(&&*name);
                name.starts_with("IRIS_") && !set || name == "OPENBLAS_DIR"
            })
            .collect();
        variables.sort();
        text += &format!("{variables:?}{}", Path::new("C:\\openblas").exists());
        let id = hash(text.as_bytes())[..32].to_owned();
        Some(Slot { folder, id })
    }

    fn note_path(&self) -> PathBuf {
        self.folder.join(format!("{}.json", self.id))
    }

    fn entry(&self) -> Option<Entry> {
        serde_json::from_slice(&fs::read(self.note_path()).ok()?).ok()
    }

    /// The kept program, if a build now would make the same one.
    pub fn find(&self) -> Option<Kept> {
        let entry = self.entry()?;
        let program = self.folder.join(&entry.folder).join(&entry.program);
        let whole = || {
            fs::metadata(&program).is_ok_and(|file| file.len() == entry.bytes)
                && fs::read(&program).is_ok_and(|bytes| check_value(&bytes) == entry.check)
        };
        if !entry.inputs.unchanged() || !whole() {
            return None;
        }
        touch(&self.note_path());
        Some(Kept {
            program,
            warnings: entry.inputs.warnings.clone(),
            inputs: entry.inputs,
        })
    }

    /// Moves the program just built from `inputs` here. Returns where it is
    /// now, or `None` when it stayed where it was.
    pub fn keep(&self, inputs: Inputs, built: &Path) -> Option<PathBuf> {
        // Saved while the compiler was reading: which text it saw is unsure.
        if !inputs.unchanged() {
            return None;
        }
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let folder = format!(
            "{}-{:x}-{:x}-{}",
            self.id,
            std::process::id(),
            since.ok()?.as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let program = built.file_name()?.to_str()?.to_owned();
        let place = self.folder.join(&folder);
        fs::create_dir_all(&place).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.folder, fs::Permissions::from_mode(0o700));
        }
        let kept = place.join(&program);
        let before = self.entry();
        let moved = fs::rename(built, &kept)
            .or_else(|_| fs::copy(built, &kept).map(|_| ()))
            .and_then(|()| {
                let bytes = fs::read(&kept)?;
                let entry = Entry {
                    inputs,
                    folder,
                    program,
                    bytes: bytes.len() as u64,
                    check: check_value(&bytes),
                };
                write_whole(&self.note_path(), &serde_json::to_vec(&entry)?)
            });
        if moved.is_err() {
            // The caller still runs the program from here if it was moved.
            let _ = fs::rename(&kept, built);
            let _ = fs::remove_dir_all(&place);
            return None;
        }
        // Fails when that program is still running; `tidy` gets it later.
        if let Some(before) = before {
            let _ = fs::remove_dir_all(self.folder.join(before.folder));
        }
        tidy(&self.folder, KEPT_PROGRAMS, KEPT_BYTES);
        Some(kept)
    }
}

/// A number that changes when `bytes` do. Not for telling an attacker's file
/// from ours, only a damaged one from a whole one, and fast enough to be taken
/// of a program each time it is started.
fn check_value(bytes: &[u8]) -> u64 {
    const ODD: u64 = 0x9E37_79B9_7F4A_7C15;
    let mix = |sum: u64, word: u64| (sum ^ word).wrapping_mul(ODD).rotate_left(29);
    let (words, rest) = bytes.as_chunks::<8>();
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    let sum = words.iter().fold(ODD ^ bytes.len() as u64, |sum, word| {
        mix(sum, u64::from_le_bytes(*word))
    });
    mix(mix(sum, u64::from_le_bytes(last)), ODD)
}

/// Writes `bytes` to a cache, for [`read_checked`].
///
/// A file can be damaged without anyone writing to it: when the computer goes
/// down soon after, its name and its size are on the disk and the text is
/// not. Such a file used to be taken for a whole one from then on.
pub(crate) fn write_checked(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut whole = Vec::with_capacity(bytes.len() + 8);
    whole.extend_from_slice(bytes);
    whole.extend_from_slice(&check_value(bytes).to_le_bytes());
    write_whole(path, &whole)
}

/// What [`write_checked`] wrote, or `None` if it is not there or was damaged.
pub(crate) fn read_checked(path: &Path) -> Option<Vec<u8>> {
    let mut bytes = fs::read(path).ok()?;
    let check = bytes.split_off(bytes.len().checked_sub(8)?);
    (check == check_value(&bytes).to_le_bytes()).then_some(bytes)
}

/// Writes a file so that another process sees all of it or nothing.
pub(crate) fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let pending = pending_name(path);
    fs::write(&pending, bytes)
        .and_then(|()| fs::rename(&pending, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&pending);
        })
}

/// A name beside `path` that no other thread or process uses.
pub(crate) fn pending_name(path: &Path) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("{}-{next}.tmp", std::process::id()))
}

/// Marks a cached file as used now, so that it is removed later than others.
pub(crate) fn touch(path: &Path) {
    let recent = fs::metadata(path)
        .and_then(|file| file.modified())
        .is_ok_and(|used| {
            used.elapsed()
                .is_ok_and(|age| age < Duration::from_secs(60))
        });
    if !recent {
        if let Ok(file) = fs::File::options().write(true).open(path) {
            let _ = file.set_modified(SystemTime::now());
        }
    }
}

/// Removes the programs used longest ago beyond `count` or `bytes`, and
/// folders that no note names.
fn tidy(folder: &Path, count: usize, bytes: u64) {
    let Ok(listing) = fs::read_dir(folder) else {
        return;
    };
    let mut notes = Vec::new();
    let mut others = Vec::new();
    for item in listing.flatten() {
        let path = item.path();
        let used = item.metadata().and_then(|file| file.modified());
        let used = used.unwrap_or(SystemTime::UNIX_EPOCH);
        if path.extension().is_some_and(|ext| ext == "json") {
            let entry = fs::read(&path).ok();
            let entry = entry.and_then(|text| serde_json::from_slice::<Entry>(&text).ok());
            notes.push((used, path, entry));
        } else {
            others.push((used, path));
        }
    }
    notes.sort_by_key(|(used, _, _)| std::cmp::Reverse(*used));
    let (mut kept, mut size) = (std::collections::HashSet::new(), 0);
    for (_, path, entry) in notes {
        let small = entry.as_ref().map_or(0, |entry| entry.bytes);
        match entry {
            Some(entry) if kept.is_empty() || kept.len() < count && size + small <= bytes => {
                size += small;
                kept.insert(folder.join(entry.folder));
            }
            _ => {
                let _ = fs::remove_file(&path);
            }
        }
    }
    for (used, path) in others {
        // A new one may belong to an `iris run` that has not written its note.
        let new = used.elapsed().map_or(true, |age| age.as_secs() < 600);
        if !kept.contains(&path) && !new {
            let _ = fs::remove_dir_all(&path).or_else(|_| fs::remove_file(&path));
        }
    }
}

/// Removes the files of `folder` that were used longest ago until they take
/// at most `bytes`. Looks at most every ten minutes, and removes at most
/// `at_once` files, so no build waits long for it.
pub(crate) fn limit_folder(folder: &Path, bytes: u64, at_once: usize) {
    let stamp = folder.join(".checked");
    let checked = fs::metadata(&stamp).and_then(|file| file.modified());
    if checked.is_ok_and(|at| at.elapsed().is_ok_and(|age| age.as_secs() < 600)) {
        return;
    }
    let _ = fs::write(&stamp, []);
    let Ok(listing) = fs::read_dir(folder) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = listing
        .flatten()
        .filter_map(|item| {
            let file = item.metadata().ok()?;
            Some((file.modified().ok()?, file.len(), item.path()))
        })
        .collect();
    let mut size: u64 = files.iter().map(|(_, len, _)| len).sum();
    if size <= bytes {
        return;
    }
    files.sort_unstable();
    for (removed, (_, len, path)) in files.into_iter().enumerate() {
        if size <= bytes {
            return;
        }
        if removed == at_once {
            // The next build goes on from here.
            let _ = fs::remove_file(&stamp);
            return;
        }
        if path != stamp && fs::remove_file(&path).is_ok() {
            size -= len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_cache_file_is_not_used() {
        let scratch = Scratch::new("damaged");
        let path = scratch.0.join("part.obj");
        for len in [0, 1, 7, 8, 9, 4096, 5001] {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
            write_checked(&path, &bytes).unwrap();
            assert_eq!(read_checked(&path), Some(bytes));

            let whole = fs::read(&path).unwrap();
            let zeros = vec![0; whole.len()];
            let mut half = whole.clone();
            half[whole.len() / 2..].fill(0);
            let mut one = whole.clone();
            one[len / 2] ^= 1;
            let short = whole[..whole.len() - 1].to_vec();
            for damaged in [zeros, half, one, short, Vec::new()] {
                fs::write(&path, damaged).unwrap();
                assert_eq!(read_checked(&path), None);
            }
        }
        assert_eq!(read_checked(&scratch.0.join("missing.obj")), None);
    }

    #[test]
    fn a_damaged_program_is_built_again() {
        let scratch = Scratch::new("damaged-program");
        scratch.file("part.iris", "part");
        let main = scratch.file("main.iris", "main");
        let slot = scratch.slot(&main, &[]);
        let built = scratch.file("build/main.exe", "a whole program");
        let kept = slot.keep(inputs(&main), &built).unwrap();
        assert!(slot.find().is_some());
        fs::write(&kept, vec![0; "a whole program".len()]).unwrap();
        assert!(slot.find().is_none());
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let path =
                std::env::temp_dir().join(format!("iris-runs-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Scratch(path.canonicalize().unwrap())
        }

        fn file(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn slot(&self, main: &Path, settings: &[&str]) -> Slot {
            let settings: Vec<_> = settings.iter().map(Into::into).collect();
            Slot::at(self.0.join("runs"), main, &settings).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// `main`, which brings `part.iris`, as its build would be noted.
    fn inputs(main: &Path) -> Inputs {
        let dir = main.parent().unwrap().to_path_buf();
        let part = crate::compiler::find_brought("part.iris", &dir, &[]).unwrap();
        let text = |path: &Path| hash(&fs::read(path).unwrap());
        Inputs {
            files: vec![
                (main.to_path_buf(), text(main)),
                (part.clone(), text(&part)),
            ],
            brings: vec![Brought {
                name: "part.iris".into(),
                from: dir,
                search: vec![],
                found: part,
            }],
            warnings: vec!["warning: one".into()],
        }
    }

    #[test]
    fn a_kept_program_is_used_until_a_file_changes() {
        let dir = Scratch::new("change");
        let main = dir.file("main.iris", "one");
        dir.file(".iris/deps/part.iris", "two");
        let slot = dir.slot(&main, &[]);
        assert!(slot.find().is_none());

        let built = dir.file("out/main.exe", "program");
        let kept = slot.keep(inputs(&main), &built).unwrap();
        assert!(!built.exists());
        let found = slot.find().unwrap();
        assert_eq!(found.program, kept);
        assert_eq!(found.warnings, ["warning: one"]);

        // The text decides, not the time it was written.
        dir.file("main.iris", "one");
        assert!(slot.find().is_some());
        dir.file(".iris/deps/part.iris", "2");
        assert!(slot.find().is_none());
        dir.file(".iris/deps/part.iris", "two");
        assert!(slot.find().is_some());

        // This one is found before the dependency of the same name.
        let nearer = dir.file("part.iris", "two");
        assert!(slot.find().is_none());
        fs::remove_file(nearer).unwrap();
        assert!(slot.find().is_some());

        // Half a program is none.
        fs::write(&kept, "prog").unwrap();
        assert!(slot.find().is_none());
    }

    #[test]
    fn other_settings_or_another_program_have_their_own() {
        let dir = Scratch::new("settings");
        let main = dir.file("main.iris", "one");
        let other = dir.file("other.iris", "one");
        let id = |main: &Path, settings: &[&str]| dir.slot(main, settings).id;
        assert_eq!(id(&main, &[]), id(&main, &[]));
        assert_ne!(id(&main, &[]), id(&main, &["--simd"]));
        assert_ne!(id(&main, &[]), id(&other, &[]));
    }

    #[test]
    fn a_new_build_replaces_the_old_program() {
        let dir = Scratch::new("replace");
        let main = dir.file("main.iris", "one");
        dir.file("part.iris", "two");
        let slot = dir.slot(&main, &[]);
        let first = slot
            .keep(inputs(&main), &dir.file("a/main.exe", "1"))
            .unwrap();
        dir.file("main.iris", "changed");
        let second = slot
            .keep(inputs(&main), &dir.file("b/main.exe", "22"))
            .unwrap();
        assert!(!first.exists());
        assert_eq!(slot.find().unwrap().program, second);
    }

    #[test]
    fn a_file_saved_during_the_build_is_not_kept() {
        let dir = Scratch::new("saved");
        let main = dir.file("main.iris", "one");
        dir.file("part.iris", "two");
        let noted = inputs(&main);
        dir.file("main.iris", "newer");
        let built = dir.file("out/main.exe", "old program");
        assert!(dir.slot(&main, &[]).keep(noted, &built).is_none());
        assert!(built.exists());
    }

    #[test]
    fn the_programs_used_last_stay() {
        let dir = Scratch::new("tidy");
        dir.file("part.iris", "two");
        let mains: Vec<PathBuf> = (0..4)
            .map(|i| dir.file(&format!("m{i}.iris"), "one"))
            .collect();
        for (i, main) in mains.iter().enumerate() {
            let slot = dir.slot(main, &[]);
            slot.keep(inputs(main), &dir.file("out/p.exe", "program"))
                .unwrap();
            let used = SystemTime::now() - Duration::from_secs(1000 - i as u64);
            let note = fs::File::options().write(true).open(slot.note_path());
            note.unwrap().set_modified(used).unwrap();
        }
        // Being looked up counts as being used.
        assert!(dir.slot(&mains[0], &[]).find().is_some());
        tidy(&dir.0.join("runs"), 2, KEPT_BYTES);
        let left = |i: usize| dir.slot(&mains[i], &[]).find().is_some();
        assert_eq!(
            [left(0), left(1), left(2), left(3)],
            [true, false, false, true]
        );
        tidy(&dir.0.join("runs"), 48, 7);
        assert_eq!([left(0), left(3)].iter().filter(|kept| **kept).count(), 1);
    }

    #[test]
    fn a_folder_is_cut_to_its_limit_oldest_first() {
        let dir = Scratch::new("limit");
        for i in 0..6u64 {
            let path = dir.file(&format!("{i}.o"), "0123456789");
            let used = SystemTime::now() - Duration::from_secs(1000 - i);
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(used).unwrap();
        }
        let left = || (0..6).filter(|i| dir.0.join(format!("{i}.o")).exists());
        limit_folder(&dir.0, 30, 2);
        assert_eq!(left().collect::<Vec<_>>(), [2, 3, 4, 5]);
        limit_folder(&dir.0, 30, 2);
        assert_eq!(left().collect::<Vec<_>>(), [3, 4, 5]);
        // Within the limit it is not looked at again for a while.
        limit_folder(&dir.0, 0, 2);
        assert_eq!(left().count(), 3);
    }
}
