//! File-based module compiler with bring resolution.
//!
//! [`FileCompiler`] resolves `bring "path.iris"` and `bring std.name`
//! declarations by reading files from disk (and the embedded stdlib).
//! It performs BFS resolution with cycle detection.
//!
//! Supports **incremental compilation** via [`crate::cache::BuildCache`]:
//! files whose content hash has not changed since the last build are
//! skipped during re-parsing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

pub(crate) mod aliases;
pub(crate) mod kept_parts;
mod library;
pub(crate) mod state_codec;
pub(crate) mod which_file;

use crate::cache::BuildCache;
use crate::error::Error;
use crate::lower::substitute_ast_type;
use crate::parser::ast::{
    AstBinOp, AstBlock, AstExpr, AstFunction, AstGenericParam, AstHandlerArm, AstMacroDef,
    AstModule, AstModuleDef, AstParam, AstStmt, AstTraitDef, AstType, AstWhenArm, AstWhenPattern,
    BringPath, Ident,
};
use crate::parser::lexer::Span;
use crate::parser::parse::Parser;

/// One file's text as the lexer saw it, placed at `base` in a [`SourceMap`].
#[derive(Debug, Clone)]
pub struct SourceFile {
    pub base: u32,
    /// Path on disk, or `<stdlib>/<name>.iris` for an embedded module.
    pub path: PathBuf,
    /// Preprocessed text; spans index into it after subtracting `base`.
    pub text: String,
}

/// Gives every file of a multi-file program its own disjoint span range, so
/// a byte offset in the merged program identifies one file and position.
/// The main file is first, at base 0, so its offsets are its own; a brought
/// file's diagnostics are rendered in that file (`diagnostics::localize`).
#[derive(Debug, Clone, Default)]
pub struct SourceMap {
    files: Vec<SourceFile>,
    next_base: u32,
}

impl SourceMap {
    fn add(&mut self, path: PathBuf, text: String) -> u32 {
        let base = self.next_base;
        // A one-byte gap keeps a file's end-of-text span out of the next file.
        self.next_base = base.saturating_add(text.len() as u32).saturating_add(1);
        self.files.push(SourceFile { base, path, text });
        base
    }

    /// The file containing `byte`, and the offset within that file's text.
    pub fn lookup(&self, byte: u32) -> Option<(&SourceFile, u32)> {
        let index = self.files.partition_point(|file| file.base <= byte);
        let file = self.files.get(index.checked_sub(1)?)?;
        let offset = byte - file.base;
        (offset as usize <= file.text.len()).then_some((file, offset))
    }

    pub fn files(&self) -> &[SourceFile] {
        &self.files
    }

    /// The lines of every file, for native runtime errors. The standard
    /// library's are not reported: a failure inside it is reported at the
    /// line that called it.
    pub fn lines(&self) -> crate::ir::module::SourceLines {
        crate::ir::module::SourceLines::from_files(
            self.files
                .iter()
                .map(|f| {
                    let reported = !f.path.starts_with("<stdlib>");
                    crate::ir::module::SourceFileLines::new(
                        display_path(&f.path),
                        f.base,
                        &f.text,
                        reported,
                    )
                })
                .collect(),
        )
    }

    /// A map holding just one file at base 0, for single-source compiles.
    pub fn single(path: PathBuf, text: String) -> Self {
        let mut map = Self::default();
        map.add(path, text);
        map
    }
}

/// The source maps of recent compiles, by canonical main-file path, so an
/// error can be rendered in the file it is in after the compiler is gone.
/// Bounded: each holds every file's text.
static SOURCE_MAPS: std::sync::Mutex<Vec<(PathBuf, std::sync::Arc<SourceMap>)>> =
    std::sync::Mutex::new(Vec::new());
const SOURCE_MAPS_KEPT: usize = 16;

fn register_source_map(main: &Path, map: SourceMap) {
    let Ok(mut maps) = SOURCE_MAPS.lock() else {
        return;
    };
    maps.retain(|(path, _)| path != main);
    if maps.len() >= SOURCE_MAPS_KEPT {
        maps.remove(0);
    }
    maps.push((main.to_path_buf(), std::sync::Arc::new(map)));
}

/// The files of the latest compile of `main`, if it is one of the recent ones.
pub fn source_map_for(main: &Path) -> Option<std::sync::Arc<SourceMap>> {
    let key = main.canonicalize().unwrap_or_else(|_| main.to_path_buf());
    let maps = SOURCE_MAPS.lock().ok()?;
    maps.iter()
        .rev()
        .find(|(path, _)| *path == key)
        .map(|(_, map)| map.clone())
}

/// A path as a message shows it: relative to the working directory when it is
/// inside it, without Windows' `\\?\` prefix, with `/` separators.
pub(crate) fn display_path(path: &Path) -> String {
    let without_prefix = |path: &Path| {
        let text = path.to_string_lossy();
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
    };
    let plain = without_prefix(path);
    // The path may be the real one while the working directory is a link, or has a short name.
    let cwd = std::env::current_dir().unwrap_or_default();
    let real = cwd.canonicalize().map(|cwd| without_prefix(&cwd));
    let inside = [Ok(cwd), real]
        .into_iter()
        .flatten()
        .filter(|cwd| !cwd.as_os_str().is_empty())
        .find_map(|cwd| Some(plain.strip_prefix(cwd).ok()?.to_path_buf()));
    let shown = inside.unwrap_or(plain);
    shown.to_string_lossy().replace('\\', "/")
}

/// Compiles `.iris` files from disk, resolving all `bring` declarations.
pub struct FileCompiler {
    /// Extra search directories for bring resolution (beyond the file's directory).
    search_paths: Vec<PathBuf>,
    /// Incremental build cache.
    cache: BuildCache,
    /// When set, each parsed file is placed at its own base offset and
    /// recorded here (see [`SourceMap`]).
    source_map: Option<std::cell::RefCell<SourceMap>>,
    /// Demand-driven incremental query engine for memoized compilation.
    query: std::cell::RefCell<crate::query::QueryEngine>,
    /// What the files parsed so far name.
    words: std::cell::RefCell<library::Words>,
}

/// The text of a source file. The error names the file.
fn read_source(path: &Path) -> Result<String, Error> {
    if path.is_dir() {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "`{}` is a folder; name a file in it, such as `{}`",
                display_path(path),
                display_path(&path.join("main.iris"))
            ),
        )));
    }
    let text = std::fs::read_to_string(path).map_err(|e| cannot_read(path, e))?;
    crate::run_cache::note_file(path, &text);
    Ok(text)
}

fn cannot_read(path: &Path, e: std::io::Error) -> Error {
    Error::Io(std::io::Error::new(
        e.kind(),
        format!("cannot read `{}`: {e}", display_path(path)),
    ))
}

impl FileCompiler {
    pub fn new() -> Self {
        // Try to locate a project root from CWD.
        let cache = if let Ok(cwd) = std::env::current_dir() {
            BuildCache::open(&cwd)
        } else {
            BuildCache::disabled()
        };
        Self {
            search_paths: Vec::new(),
            cache,
            source_map: Some(std::cell::RefCell::new(SourceMap::default())),
            query: std::cell::RefCell::new(crate::query::QueryEngine::new()),
            words: Default::default(),
        }
    }

    /// Create a compiler with an explicit cache.
    pub fn with_cache(cache: BuildCache) -> Self {
        Self {
            search_paths: Vec::new(),
            cache,
            source_map: Some(std::cell::RefCell::new(SourceMap::default())),
            query: std::cell::RefCell::new(crate::query::QueryEngine::new()),
            words: Default::default(),
        }
    }

    pub fn with_search_paths(paths: Vec<PathBuf>) -> Self {
        Self {
            search_paths: paths,
            cache: BuildCache::disabled(),
            source_map: Some(std::cell::RefCell::new(SourceMap::default())),
            query: std::cell::RefCell::new(crate::query::QueryEngine::new()),
            words: Default::default(),
        }
    }

    /// Give every parsed file a disjoint span range and record it. Always
    /// on now; kept so a caller that needs the map says so.
    pub fn enable_source_map(&mut self) {
        self.source_map = Some(std::cell::RefCell::new(SourceMap::default()));
    }

    /// The files parsed so far, if [`Self::enable_source_map`] was called.
    pub fn take_source_map(&mut self) -> Option<SourceMap> {
        self.source_map.take().map(std::cell::RefCell::into_inner)
    }

    /// Set extra search paths (used by LSP / builder to find packages/libraries).
    pub fn set_search_paths(&mut self, paths: Vec<PathBuf>) {
        self.search_paths = paths;
    }

    /// Compile a file on disk, BFS-resolving all brings and returning the full merged AST.
    pub fn compile_file_to_ast(
        &self,
        path: &Path,
        extra_paths: &[&Path],
    ) -> Result<AstModule, Error> {
        let src = read_source(path)?;
        self.compile_file_to_ast_with_text(path, &src, extra_paths)
    }

    /// Like [`Self::compile_file_to_ast`] but uses the provided `source` text for the
    /// main file instead of reading from disk.  Brings are still resolved from
    /// disk relative to `path`'s directory.
    pub fn compile_file_to_ast_with_text(
        &self,
        path: &Path,
        source: &str,
        extra_paths: &[&Path],
    ) -> Result<AstModule, Error> {
        let canonical = path.canonicalize().map_err(|e| cannot_read(path, e))?;
        let base_dir = canonical.parent().unwrap_or(Path::new(".")).to_path_buf();

        let mut search: Vec<PathBuf> = vec![base_dir.clone()];
        search.extend(extra_paths.iter().map(|p| p.to_path_buf()));
        search.extend(self.search_paths.iter().cloned());

        *self.words.borrow_mut() = Default::default();
        // The main file first, at base 0, whatever this compiler parsed before.
        if let Some(map) = &self.source_map {
            *map.borrow_mut() = SourceMap::default();
        }
        let mut result = self
            .parse_source_from(source, &canonical)
            .and_then(|main_ast| self.resolve_brings(main_ast, &canonical, &base_dir, &search));
        if let Some(map) = &self.source_map {
            if let Ok(ast) = &mut result {
                ast.source_lines = Some(std::sync::Arc::new(map.borrow().lines()));
            }
            register_source_map(&canonical, map.borrow().clone());
        }
        result
    }

    /// Parses what was typed at a prompt together with the text it needs
    /// around it. `added` holds, in order, the texts and the byte of `input`
    /// each is read before. In the text that spans refer to, returned with
    /// the module, `input` comes first, so an error names the line and column
    /// that were typed. Files are brought from `dir`.
    pub(crate) fn compile_input_to_ast(
        &self,
        input: &str,
        added: &[(usize, String)],
        dir: &Path,
    ) -> (String, Result<AstModule, Error>) {
        let mut text = input.to_owned();
        let mut starts = Vec::new();
        for (_, more) in added {
            text.push('\n');
            starts.push(text.len());
            text.push_str(more);
        }
        let path = dir.join("<repl>");
        let module = self
            .parse_input(&text, input.len(), added, &starts)
            .and_then(|ast| self.resolve_brings(ast, &path, dir, &[dir.to_path_buf()]))
            .map(|mut ast| {
                ast.source_lines = self
                    .source_map
                    .as_ref()
                    .map(|map| std::sync::Arc::new(map.borrow().lines()));
                ast
            });
        (text, module)
    }

    fn parse_input(
        &self,
        text: &str,
        input_len: usize,
        added: &[(usize, String)],
        starts: &[usize],
    ) -> Result<AstModule, Error> {
        const NAME: &str = "<repl>";
        if let Some(map) = &self.source_map {
            *map.borrow_mut() = SourceMap::default();
            map.borrow_mut().add(PathBuf::from(NAME), text.to_owned());
        }
        let processed = crate::preprocessor::Preprocessor::new()
            .process_full(text, NAME)
            .map_err(Error::Preprocessor)?;
        let mut tokens = processed.tokenize()?;
        let end = tokens.pop();
        // Where a token is read: the texts added at a byte of the input come
        // before the token there, in the order given.
        let place = |start: usize| match starts.iter().rposition(|&s| s <= start) {
            Some(i) if start > input_len => (added[i].0, i),
            _ => (start, usize::MAX),
        };
        tokens.sort_by_key(|token| place(token.span.start.0 as usize));
        let mut previous = None;
        for token in &mut tokens {
            let (_, part) = place(token.span.start.0 as usize);
            token.newline_before |= previous != Some(part);
            previous = Some(part);
        }
        tokens.extend(end);
        let mut parser = Parser::new(&tokens).with_source(NAME.to_owned(), text, 0);
        let (module, errors) = parser.parse_module_recovering();
        if errors.is_empty() {
            return Ok(module);
        }
        let errors = crate::parser::hints::improve(text, &tokens, errors);
        Err(Error::Parse(
            crate::error::ParseError::collect(errors).expect("errors is non-empty, checked above"),
        ))
    }

    /// Takes the functions of the library that the program cannot use out of
    /// `ast`, which this compiler made last. Returns whether there were any.
    pub(crate) fn leave_out_unused_library(&self, ast: &mut AstModule) -> bool {
        let words = self.words.borrow();
        let unused = words.unused();
        let all = ast.functions.len();
        ast.functions
            .retain(|function| !unused.contains(function.name.name.as_str()));
        ast.functions.len() < all
    }

    /// Disable the incremental cache for this compiler instance.
    pub fn disable_cache(&mut self) {
        self.cache = BuildCache::disabled();
    }

    /// Add an extra search path for bring resolution.
    pub fn add_search_path(&mut self, path: PathBuf) {
        self.search_paths.push(path);
    }

    /// Flush the build cache manifest to disk.
    pub fn flush_cache(&mut self) {
        self.cache.flush();
    }

    /// Incrementally compiles `source` under `name`, reusing memoized AST/IR/emit
    /// results when content or AST structure is unchanged.
    pub fn compile_incremental(
        &self,
        name: &str,
        source: &str,
        emit: crate::EmitKind,
    ) -> Result<String, Error> {
        let mut qe = self.query.borrow_mut();
        let sid = qe.set_source(name, source);
        qe.compile(sid, name, emit)
    }

    /// Returns cumulative incremental query statistics for this compiler instance.
    pub fn query_stats(&self) -> crate::query::QueryStats {
        self.query.borrow().stats()
    }

    /// BFS-resolve all `bring` declarations and merge dependencies into `main_ast`.
    fn resolve_brings(
        &self,
        main_ast: AstModule,
        canonical: &Path,
        base_dir: &Path,
        search: &[PathBuf],
    ) -> Result<AstModule, Error> {
        let mut merged = main_ast;
        let mut brought = Brought::default();
        let mut visited: HashSet<PathBuf> = HashSet::new();
        visited.insert(canonical.to_path_buf());

        let mut queue: VecDeque<(BringPath, PathBuf)> = VecDeque::new();
        for bring in &merged.brings.clone() {
            queue.push_back((bring.path.clone(), base_dir.to_path_buf()));
        }

        while let Some((bring_path, from_dir)) = queue.pop_front() {
            match &bring_path {
                BringPath::File(rel_path) => {
                    // If the stem matches an inline module name, skip —
                    // flatten_inline_modules will handle it later.
                    let stem = rel_path.trim_end_matches(".iris");
                    if merged.modules.iter().any(|m| m.name.name == stem) {
                        continue;
                    }
                    // Resolve relative to `from_dir`, then search_paths.
                    let resolved = self.resolve_file_path(rel_path, &from_dir, search)?;
                    if !visited.contains(&resolved) {
                        visited.insert(resolved.clone());
                        let dep_src = read_source(&resolved)?;
                        let dep_ast = self.parse_source_from(&dep_src, &resolved)?;
                        let dep_dir = resolved.parent().unwrap_or(Path::new(".")).to_path_buf();
                        for dep_bring in &dep_ast.brings {
                            queue.push_back((dep_bring.path.clone(), dep_dir.clone()));
                        }
                        let stem = {
                            let path_str = resolved.to_string_lossy();
                            let marker_fwd = "iris_packages/";
                            let marker_bwd = "iris_packages\\";
                            let marker_pos = path_str
                                .rfind(marker_fwd)
                                .or_else(|| path_str.rfind(marker_bwd));
                            if let Some(pos) = marker_pos {
                                let after = &path_str[pos + "iris_packages/".len()..];
                                after
                                    .split(['/', '\\'])
                                    .next()
                                    .unwrap_or("module")
                                    .replace(['.', '-'], "_")
                            } else {
                                resolved
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("module")
                                    .replace(['.', '-'], "_")
                            }
                        };
                        brought.add(dep_ast, &stem);
                    }
                }
                BringPath::Stdlib(name) => {
                    let _ = self.merge_stdlib_bring(
                        name,
                        &mut visited,
                        &mut brought,
                        &mut queue,
                        base_dir.to_path_buf(),
                    )?;
                }
            }
        }

        brought.merge_into(&mut merged);
        qualify_impl_trait_names(&mut merged);
        Ok(merged)
    }

    /// Resolve an embedded `std.*` bring and add it to the files brought.
    fn merge_stdlib_bring<T: Clone>(
        &self,
        name: &str,
        visited: &mut HashSet<PathBuf>,
        brought: &mut Brought,
        queue: &mut VecDeque<(BringPath, T)>,
        ctx: T,
    ) -> Result<bool, Error> {
        let key_path = PathBuf::from(format!("__stdlib:{name}"));
        if !visited.insert(key_path) {
            return Ok(true);
        }
        let Some(src) = crate::stdlib::stdlib_source(name) else {
            return Ok(false);
        };
        let dep_ast =
            self.parse_source_from(src, &PathBuf::from(format!("<stdlib>/{name}.iris")))?;
        for dep_bring in &dep_ast.brings {
            queue.push_back((dep_bring.path.clone(), ctx.clone()));
        }
        brought.add(dep_ast, &name.replace(['.', '-'], "_"));
        Ok(true)
    }

    /// Compile an in-memory IRIS source string into a merged [`AstModule`],
    /// resolving embedded `bring std.*` imports while failing closed on
    /// arbitrary filesystem `bring` paths.
    pub fn compile_source_stdlib_only_to_ast(
        &self,
        source: &str,
        module_name: &str,
    ) -> Result<AstModule, Error> {
        let virtual_path = PathBuf::from(format!("<candidate>/{module_name}.iris"));
        let mut merged = self.parse_source_from(source, &virtual_path)?;
        let mut brought = Brought::default();
        let mut visited: HashSet<PathBuf> = HashSet::new();
        visited.insert(virtual_path);

        let mut queue: VecDeque<(BringPath, ())> = VecDeque::new();
        for bring in &merged.brings {
            queue.push_back((bring.path.clone(), ()));
        }

        while let Some((bring_path, ())) = queue.pop_front() {
            match &bring_path {
                BringPath::File(rel_path) => {
                    let stem = rel_path.trim_end_matches(".iris");
                    if merged.modules.iter().any(|m| m.name.name == stem) {
                        continue;
                    }
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "local file bring \"{rel_path}\" is not permitted in in-memory candidate compilation"
                        ),
                    )));
                }
                BringPath::Stdlib(name) => {
                    if !self.merge_stdlib_bring(name, &mut visited, &mut brought, &mut queue, ())? {
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("unknown standard library module `std.{name}`"),
                        )));
                    }
                }
            }
        }

        brought.merge_into(&mut merged);
        merged.source_lines = self
            .source_map
            .as_ref()
            .map(|map| std::sync::Arc::new(map.borrow().lines()));
        Ok(merged)
    }

    /// Parse one file. With a source map enabled, its tokens are shifted to
    /// the file's base offset so its spans stay distinct after merging.
    pub(crate) fn parse_source_from(&self, src: &str, path: &Path) -> Result<AstModule, Error> {
        // Run preprocessor to resolve #if/#ifdef/#define directives; its
        // tokens carry the macros' values.
        let pp = crate::preprocessor::Preprocessor::new();
        let processed = pp
            .process_full(src, &display_path(path))
            .map_err(Error::Preprocessor)?;
        let mut tokens = processed.tokenize()?;
        let processed = processed.text;
        let mut base = 0;
        if let Some(map) = &self.source_map {
            base = map.borrow_mut().add(path.to_path_buf(), processed.clone());
            for token in &mut tokens {
                token.span.start.0 += base;
                token.span.end.0 += base;
            }
        }
        let mut parser = Parser::new(&tokens).with_source(display_path(path), &processed, base);
        let (module, errors) = parser.parse_module_recovering();
        if errors.is_empty() {
            self.words.borrow_mut().note(path, &tokens, &module);
            return Ok(module);
        }
        // Every independent error travels in the result; the caller renders
        // them. Printing here put raw, unlocated copies on stderr ahead of the
        // rendered diagnostic -- and into the language server's and JSON
        // output, which must contain nothing else.
        // Spans of brought files are shifted by the file's base offset; the
        // hints index this file's own text, so they apply to the main file.
        let errors = if base == 0 {
            crate::parser::hints::improve(&processed, &tokens, errors)
        } else {
            errors
        };
        Err(Error::Parse(
            crate::error::ParseError::collect(errors).expect("errors is non-empty, checked above"),
        ))
    }

    fn resolve_file_path(
        &self,
        rel_path: &str,
        from_dir: &Path,
        search: &[PathBuf],
    ) -> Result<PathBuf, Error> {
        let Some(found) = find_brought(rel_path, from_dir, search) else {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("cannot find brought module: {}", rel_path),
            )));
        };
        crate::run_cache::note_bring(rel_path, from_dir, search, &found);
        Ok(found)
    }
}

/// The file that `bring "rel_path"` stands for in a file of `from_dir`.
pub(crate) fn find_brought(rel_path: &str, from_dir: &Path, search: &[PathBuf]) -> Option<PathBuf> {
    let find_entry_point = |dir: &Path| -> Option<PathBuf> {
        if dir.is_file() {
            return Some(dir.to_path_buf());
        }
        if dir.is_dir() {
            let lib = dir.join("lib.iris");
            if lib.exists() {
                return Some(lib);
            }
            let main = dir.join("main.iris");
            if main.exists() {
                return Some(main);
            }
            let name = dir.file_name().and_then(|s| s.to_str()).unwrap_or("lib");
            let named = dir.join(format!("{}.iris", name));
            if named.exists() {
                return Some(named);
            }
        }
        if dir.extension().is_none() {
            let with_ext = dir.with_extension("iris");
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
        None
    };

    if let Some(res) = find_entry_point(&from_dir.join(rel_path)) {
        return res.canonicalize().ok();
    }

    let mut cur = Some(from_dir.to_path_buf());
    while let Some(dir) = cur {
        let dep_dir = dir.join(".iris").join("deps").join(rel_path);
        if let Some(res) = find_entry_point(&dep_dir) {
            return res.canonicalize().ok();
        }
        cur = dir.parent().map(|p| p.to_path_buf());
    }

    for dir in search {
        if let Some(res) = find_entry_point(&dir.join(rel_path)) {
            return res.canonicalize().ok();
        }
    }

    // Check iris_packages/ directories (up to 3 parent levels).
    {
        // Try both the raw rel_path and with .iris stripped (for directory packages).
        let stem = rel_path.trim_end_matches(".iris");
        let mut cur = Some(from_dir.to_path_buf());
        let mut depth = 0;
        while let Some(dir) = cur {
            let pkg_dir = dir.join("iris_packages").join(stem);
            if let Some(res) = find_entry_point(&pkg_dir) {
                return res.canonicalize().ok();
            }
            cur = dir.parent().map(|p| p.to_path_buf());
            depth += 1;
            if depth >= 3 {
                break;
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Module Namespace Mangling AST Rewriter
// ---------------------------------------------------------------------------

/// The full names, under the prefix `$file`, of what `$items` does not make
/// `pub`: the items of a file, or of a `mod` block.
macro_rules! private_names {
    ($items:expr, $file:expr) => {{
        let items = &$items;
        let functions = items.functions.iter().map(|f| (f.is_pub, &f.name.name));
        functions
            .chain(items.structs.iter().map(|s| (s.is_pub, &s.name.name)))
            .chain(items.enums.iter().map(|e| (e.is_pub, &e.name.name)))
            .chain(items.consts.iter().map(|c| (c.is_pub, &c.name.name)))
            .chain(items.type_aliases.iter().map(|a| (a.is_pub, &a.name)))
            .filter(|(is_pub, _)| !is_pub)
            .map(|(_, name)| format!("{}__{name}", $file))
            .collect::<Vec<String>>()
    }};
}

/// The full names of items a file writes by a bare one: `LIMIT` stands for
/// `shapes__LIMIT`.
#[derive(Clone, Default)]
struct Names {
    full: HashMap<String, String>,
    /// Those of constants. In a pattern `Circle` alone may be one, but not
    /// the record of that name.
    constants: HashSet<String>,
    /// Those of items that have the name of a file, which `name.item` means.
    also_files: HashMap<String, String>,
    kept: Option<std::rc::Rc<Kept>>,
    /// Generic parameters in force that other files have items named like.
    hidden: HashSet<String>,
    aliases: aliases::Aliases,
    /// Only where `val r = &mut h.n` is written out.
    kept_parts: Option<kept_parts::Kept>,
    /// How the full names of the items of `mod` blocks begin. In their code a
    /// built-in function's name means that function.
    in_blocks: Vec<String>,
    /// The `mod` blocks in others, as `outer__inner`, which is written
    /// `outer.inner`.
    inner_blocks: HashSet<String>,
}

/// What other files keep to themselves, and where this one names it.
struct Kept {
    /// The full names of all items that are not `pub`.
    private: HashSet<String>,
    /// Those of constants this file may mistake for its own in a pattern.
    constants: HashMap<String, String>,
    /// How this file's own full names begin; empty for the program's file.
    own: String,
    /// The files it brings, by what it calls them.
    files: HashMap<String, String>,
    others: which_file::Others,
    used: std::cell::RefCell<which_file::NameUses>,
}

impl Kept {
    fn note(&self, full: &str, at: Span) {
        let own = !self.own.is_empty() && full.starts_with(&self.own);
        if !own && self.private.contains(full) {
            let mut used = self.used.borrow_mut();
            used.private.push((full.to_owned(), at));
        }
    }
}

impl Names {
    /// `name`, a type or a function written at `at`, in full.
    fn item(&self, name: &mut String, at: Span) {
        self.note_bare(name, at);
        self.rename_item(name);
        if let Some(kept) = &self.kept {
            kept.note(name, at);
        }
    }

    /// `name`, written at `at` without the file it is from.
    fn note_bare(&self, name: &str, at: Span) {
        if let Some(kept) = &self.kept {
            if !self.hidden.contains(name) {
                kept.used.borrow_mut().note(name, at, &kept.others);
            }
        }
    }

    fn is_file(&self, name: &str) -> bool {
        self.kept
            .as_ref()
            .is_some_and(|kept| kept.files.contains_key(name))
    }

    /// `file.item`, written at `at`.
    fn member(&self, file: &str, item: &str, at: Span) {
        if let Some(kept) = &self.kept {
            if let Some(file) = kept.files.get(file) {
                kept.note(&format!("{file}__{item}"), at);
            }
        }
    }

    /// The items `ast` declares, under the prefix `file`.
    fn declared(ast: &AstModule, file: &str) -> Self {
        let items = ast
            .functions
            .iter()
            .map(|f| &f.name.name)
            .chain(ast.structs.iter().map(|s| &s.name.name))
            .chain(ast.enums.iter().map(|e| &e.name.name))
            .chain(ast.consts.iter().map(|c| &c.name.name))
            .chain(ast.type_aliases.iter().map(|a| &a.name))
            .chain(ast.traits.iter().map(|t| &t.name.name))
            .chain(ast.models.iter().map(|m| &m.name.name));
        Self {
            full: items
                .map(|name| (name.clone(), format!("{file}__{name}")))
                .collect(),
            constants: ast.consts.iter().map(|c| c.name.name.clone()).collect(),
            ..Self::default()
        }
    }

    fn rename(&self, name: &mut String) {
        if let Some(full) = self.full.get(name.as_str()) {
            *name = full.clone();
        }
    }

    /// As `rename`, where `name` cannot be that of a file.
    fn rename_item(&self, name: &mut String) {
        let item = (self.full.get(name.as_str())).or_else(|| self.also_files.get(name.as_str()));
        if let Some(full) = item {
            *name = full.clone();
        }
    }

    /// For the code of the item `name`.
    fn in_item(&self, name: &str) -> std::borrow::Cow<'_, Self> {
        if !self.in_blocks.iter().any(|block| name.starts_with(block)) {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut names = self.clone();
        names
            .full
            .retain(|name, _| !crate::lower::typeck::is_builtin_call_name(name));
        std::borrow::Cow::Owned(names)
    }

    /// Without the names an item's own generic parameters hide.
    fn outside(&self, params: &[AstGenericParam]) -> std::borrow::Cow<'_, Self> {
        let hides = |p: &AstGenericParam| match p {
            AstGenericParam::Type(name, ..)
            | AstGenericParam::Hkt(name, ..)
            | AstGenericParam::Const { name, .. } => {
                self.full.contains_key(name)
                    || self.aliases.has(name)
                    || self.kept.as_ref().is_some_and(|k| k.others.has(name))
            }
        };
        if !params.iter().any(hides) {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut names = self.clone();
        for p in params {
            let (AstGenericParam::Type(name, ..)
            | AstGenericParam::Hkt(name, ..)
            | AstGenericParam::Const { name, .. }) = p;
            names.full.remove(name);
            names.constants.remove(name);
            names.aliases.hide(name);
            names.hidden.insert(name.clone());
        }
        std::borrow::Cow::Owned(names)
    }
}

fn rewrite_type(ty: &mut AstType, names: &Names) {
    match ty {
        AstType::Scalar(_, _) => {}
        AstType::Tensor { .. } => {}
        AstType::Named(ref mut name, at) => {
            if let Some(of) = names.aliases.written(name, &[], *at) {
                *ty = of;
                return;
            }
            names.item(name, *at);
        }
        AstType::Tuple(ref mut tys, _) => {
            for t in tys {
                rewrite_type(t, names);
            }
        }
        AstType::Array { ref mut elem, .. } => {
            rewrite_type(elem, names);
        }
        AstType::Option(ref mut elem, _) => {
            rewrite_type(elem, names);
        }
        AstType::Result(ref mut ok, ref mut err, _) => {
            rewrite_type(ok, names);
            rewrite_type(err, names);
        }
        AstType::Chan(ref mut elem, _) => {
            rewrite_type(elem, names);
        }
        AstType::Atomic(ref mut elem, _) => {
            rewrite_type(elem, names);
        }
        AstType::Mutex(ref mut elem, _) => {
            rewrite_type(elem, names);
        }
        AstType::Grad(ref mut elem, _) => {
            rewrite_type(elem, names);
        }
        AstType::Sparse(ref mut elem, _) => {
            rewrite_type(elem, names);
        }
        AstType::List(ref mut elem, _) => {
            rewrite_type(elem, names);
        }
        AstType::Map(ref mut k, ref mut v, _) => {
            rewrite_type(k, names);
            rewrite_type(v, names);
        }
        AstType::Generic {
            ref mut name,
            ref mut args,
            span,
        } => {
            for arg in args.iter_mut() {
                rewrite_type(arg, names);
            }
            if let Some(of) = names.aliases.written(name, args, *span) {
                *ty = of;
                return;
            }
            names.item(name, *span);
        }
        AstType::Fn {
            ref mut params,
            ref mut ret,
            ..
        } => {
            for p in params {
                rewrite_type(p, names);
            }
            rewrite_type(ret, names);
        }
        AstType::ConstInt(_, _) => {}
        AstType::AssocType { .. } => {}
        AstType::WeakRef(ref mut elem, _) => {
            rewrite_type(elem, names);
        }
        AstType::DynTrait {
            ref mut trait_name, ..
        } => {
            names.rename(trait_name);
        }
        AstType::MaskEffectType { .. } => {}
        AstType::Ref(inner, _) => {
            rewrite_type(inner, names);
        }
        AstType::RefMut(inner, _) => {
            rewrite_type(inner, names);
        }
        AstType::Slice(inner, _) => {
            rewrite_type(inner, names);
        }
    }
}

/// Names bound by the local scopes enclosing the code being rewritten.
///
/// Merging a brought module renames its items to `module__name`, but only
/// where a name still refers to the item: a parameter or local named like one
/// of the module's functions shadows it, as it does during lowering
/// (`resolve_unqualified_name` consults the scope first). Rewriting the
/// shadowed uses too turned `std.ros2`'s `msg_type: str` parameters into
/// references to its `msg_type` function.
///
/// Each binding records whether it is callable -- a parameter of function
/// type, or a `val`/`var` annotated with one or initialised by a lambda --
/// because a call `name(...)` only reaches the local when it holds a closure;
/// otherwise the lowerer calls the function of that name, and so must find
/// it under its mangled name.
type BoundNames = Vec<(String, bool)>;

fn is_bound(bound: &BoundNames, name: &str) -> bool {
    bound.iter().any(|(b, _)| b == name)
}

/// Whether the innermost binding of `name` holds a function value.
fn is_callable_binding(bound: &BoundNames, name: &str) -> bool {
    bound
        .iter()
        .rev()
        .find(|(b, _)| b == name)
        .is_some_and(|(_, callable)| *callable)
}

fn is_fn_type(ty: &AstType) -> bool {
    matches!(ty, AstType::Fn { .. })
}

fn plain(name: &str) -> (String, bool) {
    (name.to_string(), false)
}

fn qualify(ident: &mut Ident, names: &Names, bound: &BoundNames) {
    if !is_bound(bound, &ident.name) {
        if !names.is_file(&ident.name) {
            names.note_bare(&ident.name, ident.span);
        }
        names.rename(&mut ident.name);
    }
}

fn qualify_callee(callee: &mut Ident, names: &Names, bound: &BoundNames) {
    if !is_bound(bound, &callee.name) {
        names.note_bare(&callee.name, callee.span);
    }
    if !is_callable_binding(bound, &callee.name) {
        names.rename_item(&mut callee.name);
    }
}

/// The scope a function body starts in: its parameters.
fn param_bindings(params: &[crate::parser::ast::AstParam]) -> BoundNames {
    params
        .iter()
        .map(|p| (p.name.name.clone(), is_fn_type(&p.ty)))
        .collect()
}

/// The variables a `when` pattern binds.
pub(crate) fn pattern_bindings(pat: &AstWhenPattern, out: &mut BoundNames) {
    match pat {
        AstWhenPattern::EnumVariant {
            enum_name,
            variant_name,
            bindings,
        } => {
            if enum_name.is_empty() && bindings.is_empty() {
                out.push(plain(variant_name));
            }
            out.extend(bindings.iter().map(|b| plain(b)))
        }
        AstWhenPattern::OptionSome { binding }
        | AstWhenPattern::ResultOk { binding }
        | AstWhenPattern::ResultErr { binding } => {
            if let Some(b) = binding {
                out.push(plain(b));
            }
        }
        AstWhenPattern::Tuple(pats) | AstWhenPattern::Or(pats) => {
            for p in pats {
                pattern_bindings(p, out);
            }
        }
        AstWhenPattern::Slice { prefix, rest } => {
            for p in prefix {
                pattern_bindings(p, out);
            }
            if let Some(r) = rest {
                out.push(plain(r));
            }
        }
        AstWhenPattern::Binding { name, pattern, .. } => {
            out.push(plain(name));
            pattern_bindings(pattern, out);
        }
        AstWhenPattern::Struct { fields, .. } => {
            for (_, p) in fields {
                pattern_bindings(p, out);
            }
        }
        AstWhenPattern::OptionNone
        | AstWhenPattern::Wildcard
        | AstWhenPattern::IntLit(_)
        | AstWhenPattern::FloatLit(_)
        | AstWhenPattern::BoolLit(_)
        | AstWhenPattern::StringLit(_)
        | AstWhenPattern::Range { .. }
        | AstWhenPattern::FloatRange { .. } => {}
    }
}

fn rewrite_handler_arms(arms: &mut [AstHandlerArm], names: &Names, bound: &mut BoundNames) {
    for arm in arms {
        let mark = bound.len();
        bound.extend(arm.params.iter().map(|p| plain(&p.name)));
        if let Some(resume) = &arm.resume_param {
            // `resume(v)` calls it, so it is callable.
            bound.push((resume.name.clone(), true));
        }
        rewrite_expr(&mut arm.body, names, bound);
        bound.truncate(mark);
    }
}

/// The names in `symbols` that `expr` refers to, leaving out uses that a
/// binding inside `expr` shadows (`val Y = 2; Y` does not refer to a constant
/// `Y`). It uses the same scoping as merging a brought module, by renaming a
/// copy of `expr` and collecting the renamed names.
pub(crate) fn free_symbol_uses(expr: &AstExpr, symbols: &HashSet<String>) -> HashSet<String> {
    // Not a name the lexer can produce, so nothing in `expr` starts with it.
    const MARK: &str = "\u{0}free";
    let mut copy = expr.clone();
    let names = Names {
        full: symbols
            .iter()
            .map(|name| (name.clone(), format!("{MARK}__{name}")))
            .collect(),
        constants: HashSet::new(),
        ..Names::default()
    };
    rewrite_expr(&mut copy, &names, &mut Vec::new());
    let prefix = format!("{MARK}__");
    let mut found = HashSet::new();
    crate::pass::lint::walk_expr_tree(&copy, &mut |e| {
        let name = match e {
            AstExpr::Ident(id) => &id.name,
            AstExpr::Call { callee, .. } => &callee.name,
            _ => return,
        };
        if let Some(n) = name.strip_prefix(&prefix) {
            found.insert(n.to_owned());
        }
    });
    found
}

fn rewrite_expr(expr: &mut AstExpr, names: &Names, bound: &mut BoundNames) {
    if let Some(parts) = &names.kept_parts {
        if kept_parts::write_arms(expr, names, bound) {
            return;
        }
        if parts.write(expr, bound) {
            return;
        }
        match expr {
            AstExpr::Call { args, .. } | AstExpr::MethodCall { args, .. } => {
                parts.lend(args, bound);
            }
            AstExpr::Lambda { span, .. } => {
                let at = *span;
                parts.leaves(expr, at, bound);
            }
            _ => {}
        }
    }
    match expr {
        AstExpr::Ident(ref mut ident) => {
            qualify(ident, names, bound);
        }
        AstExpr::IntLit { .. }
        | AstExpr::FloatLit { .. }
        | AstExpr::BoolLit { .. }
        | AstExpr::StringLit { .. } => {}
        AstExpr::BinOp {
            ref mut lhs,
            ref mut rhs,
            ..
        } => {
            rewrite_expr(lhs, names, bound);
            rewrite_expr(rhs, names, bound);
        }
        AstExpr::Call {
            ref mut callee,
            ref mut args,
            ref mut named_args,
            ..
        } => {
            // Only a local holding a closure shadows a module function here.
            qualify_callee(callee, names, bound);
            for arg in args {
                rewrite_expr(arg, names, bound);
            }
            for (_, arg) in named_args {
                rewrite_expr(arg, names, bound);
            }
        }
        AstExpr::UnaryOp { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstExpr::If {
            ref mut cond,
            ref mut then_block,
            ref mut else_block,
            ..
        } => {
            rewrite_expr(cond, names, bound);
            rewrite_block(then_block, names, bound);
            if let Some(ref mut else_b) = else_block {
                rewrite_block(else_b, names, bound);
            }
        }
        AstExpr::Block(ref mut block) => {
            rewrite_block(block, names, bound);
        }
        AstExpr::Index {
            ref mut base,
            ref mut indices,
            ..
        } => {
            rewrite_expr(base, names, bound);
            for idx in indices {
                rewrite_expr(idx, names, bound);
            }
        }
        AstExpr::Cast {
            ref mut expr,
            ref mut ty,
            ..
        } => {
            rewrite_expr(expr, names, bound);
            rewrite_type(ty, names);
        }
        AstExpr::StructLit {
            ref mut name,
            ref mut fields,
            ref mut spread,
            span,
            ..
        } => {
            if let Some(ref mut s) = spread {
                rewrite_expr(s, names, bound);
            }
            // A type name, which no local can shadow.
            names.item(name, *span);
            names.aliases.made(name, *span);
            for (_, ref mut val) in fields {
                rewrite_expr(val, names, bound);
            }
        }
        AstExpr::FieldAccess {
            ref mut base,
            field,
            span,
        } => {
            if let AstExpr::Ident(outer) = &**base {
                let block = format!("{}__{field}", outer.name);
                if names.inner_blocks.contains(&block) && !is_bound(bound, &outer.name) {
                    *expr = AstExpr::Ident(Ident {
                        name: block,
                        span: *span,
                    });
                    return;
                }
            }
            note_member(base, field, *span, names, bound);
            rewrite_expr(base, names, bound);
        }
        AstExpr::When {
            ref mut scrutinee,
            ref mut arms,
            ..
        } => {
            rewrite_expr(scrutinee, names, bound);
            for arm in arms {
                rewrite_when_pattern(&mut arm.pattern, arm.pattern_span, names);
                for (_, nested) in &mut arm.nested {
                    rewrite_when_pattern(nested, arm.pattern_span, names);
                }
                let mark = bound.len();
                pattern_bindings(&arm.pattern, bound);
                if let Some(ref mut guard) = arm.guard {
                    rewrite_expr(guard, names, bound);
                }
                rewrite_expr(&mut arm.body, names, bound);
                bound.truncate(mark);
            }
        }
        AstExpr::Tuple {
            ref mut elements, ..
        } => {
            for elem in elements {
                rewrite_expr(elem, names, bound);
            }
        }
        AstExpr::TupleIndex { ref mut base, .. } => {
            rewrite_expr(base, names, bound);
        }
        AstExpr::ArrayLit { ref mut elems, .. } => {
            for elem in elems {
                rewrite_expr(elem, names, bound);
            }
        }
        AstExpr::Lambda {
            ref mut params,
            ref mut body,
            ..
        } => {
            for param in params.iter_mut() {
                rewrite_type(&mut param.ty, names);
                if let Some(ref mut def_val) = param.default {
                    rewrite_expr(def_val, names, bound);
                }
            }
            let mark = bound.len();
            bound.extend(param_bindings(params));
            rewrite_expr(body, names, bound);
            bound.truncate(mark);
        }
        AstExpr::Await { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstExpr::Try { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstExpr::MethodCall {
            ref mut base,
            method,
            ref mut args,
            span,
            ..
        } => {
            note_member(base, method, *span, names, bound);
            rewrite_expr(base, names, bound);
            for arg in args {
                rewrite_expr(arg, names, bound);
            }
        }
        AstExpr::Mask { ref mut body, .. } => {
            rewrite_block(body, names, bound);
        }
        AstExpr::Handle {
            ref mut expr,
            ref mut arms,
            ..
        } => {
            rewrite_expr(expr, names, bound);
            rewrite_handler_arms(arms, names, bound);
        }
        AstExpr::NullCoal {
            ref mut expr,
            ref mut default,
            ..
        } => {
            rewrite_expr(expr, names, bound);
            rewrite_expr(default, names, bound);
        }
        AstExpr::MapLiteral {
            ref mut entries, ..
        } => {
            for (k, v) in entries {
                rewrite_expr(k, names, bound);
                rewrite_expr(v, names, bound);
            }
        }
        AstExpr::Ref { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstExpr::RefMut { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstExpr::TryCatch {
            ref mut body,
            ref catch_param,
            ref mut catch_body,
            ..
        } => {
            rewrite_expr(body, names, bound);
            let mark = bound.len();
            bound.push(plain(catch_param));
            rewrite_expr(catch_body, names, bound);
            bound.truncate(mark);
        }
        AstExpr::Raise { ref mut args, .. } => {
            for a in args {
                rewrite_expr(a, names, bound);
            }
        }
        AstExpr::Deref { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstExpr::Move { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstExpr::Unsafe { ref mut body, .. } => {
            rewrite_expr(body, names, bound);
        }
        AstExpr::Splat { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstExpr::MacroCall { .. } => {
            // Macro calls should have been expanded before rewriting;
            // if one remains, leave it (will be caught downstream or expanded on next pass).
        }
    }
}

/// `base.item`, which may be an item of the file `base`.
fn note_member(base: &AstExpr, item: &str, at: Span, names: &Names, bound: &BoundNames) {
    if let AstExpr::Ident(file) = base {
        if !is_bound(bound, &file.name) {
            names.member(&file.name, item, at);
        }
    }
}

/// `pat`, written at `at`.
fn rewrite_when_pattern(pat: &mut AstWhenPattern, at: Span, names: &Names) {
    match pat {
        AstWhenPattern::EnumVariant {
            enum_name,
            variant_name,
            bindings,
        } => {
            names.item(enum_name, at);
            names.member(enum_name, variant_name, at);
            // Keep the module qualifier separate, as in a written `m.LIMIT`.
            // A lowercase prefix on `LIMIT` would turn it into a binding
            // when compare_constants checks the initial letter.
            if enum_name.is_empty()
                && bindings.is_empty()
                && crate::parser::names_a_value(variant_name)
            {
                if names.constants.contains(variant_name.as_str()) {
                    *enum_name = file_of(&names.full[variant_name.as_str()]).to_owned();
                } else if let Some(kept) = &names.kept {
                    if let Some(full) = kept.constants.get(variant_name.as_str()) {
                        kept.note(full, at);
                    }
                }
            }
        }
        AstWhenPattern::Struct { struct_name, .. } => names.item(struct_name, at),
        _ => {}
    }
    for part in pattern_parts_mut(pat) {
        rewrite_when_pattern(part, at, names);
    }
}

/// The patterns directly inside `pat`.
fn pattern_parts_mut(pat: &mut AstWhenPattern) -> Vec<&mut AstWhenPattern> {
    match pat {
        AstWhenPattern::Tuple(parts) | AstWhenPattern::Or(parts) => parts.iter_mut().collect(),
        AstWhenPattern::Slice { prefix, .. } => prefix.iter_mut().collect(),
        AstWhenPattern::Struct { fields, .. } => fields.iter_mut().map(|(_, p)| p).collect(),
        AstWhenPattern::Binding { pattern, .. } => vec![pattern],
        _ => Vec::new(),
    }
}

/// A block is a scope: its `val`/`var` bindings end with it.
fn rewrite_block(block: &mut AstBlock, names: &Names, bound: &mut BoundNames) {
    if kept_parts::split_block(block, names, bound) {
        return;
    }
    let mark = bound.len();
    for stmt in &mut block.stmts {
        rewrite_stmt(stmt, names, bound);
    }
    if let Some(ref mut tail) = block.tail {
        rewrite_expr(tail, names, bound);
    }
    bound.truncate(mark);
}

/// Rewrites one statement; a binding it introduces stays in `bound` for the
/// rest of the enclosing block.
fn rewrite_stmt(stmt: &mut AstStmt, names: &Names, bound: &mut BoundNames) {
    if let Some(parts) = &names.kept_parts {
        parts.leave_in(stmt, bound);
        if kept_parts::write_loop(stmt, names, bound) {
            return;
        }
    }
    match stmt {
        AstStmt::Let {
            ref name,
            ref mut ty,
            ref mut init,
            ..
        } => {
            if let Some(ref mut t) = ty {
                rewrite_type(t, names);
            }
            rewrite_expr(init, names, bound);
            let callable = ty.as_ref().is_some_and(is_fn_type)
                || matches!(init.as_ref(), AstExpr::Lambda { .. });
            bound.push((name.name.clone(), callable));
        }
        AstStmt::Expr(ref mut expr) => {
            rewrite_expr(expr, names, bound);
        }
        AstStmt::While {
            ref mut cond,
            ref mut body,
            ..
        } => {
            rewrite_expr(cond, names, bound);
            rewrite_block(body, names, bound);
        }
        AstStmt::Loop { ref mut body, .. } => {
            rewrite_block(body, names, bound);
        }
        AstStmt::Break { .. } | AstStmt::Continue { .. } => {}
        AstStmt::Yield { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstStmt::ForRange {
            ref var,
            ref mut start,
            ref mut end,
            ref mut step,
            ref mut body,
            ..
        } => {
            rewrite_expr(start, names, bound);
            rewrite_expr(end, names, bound);
            if let Some(ref mut s) = step {
                rewrite_expr(s, names, bound);
            }
            let mark = bound.len();
            bound.push(plain(&var.name));
            rewrite_block(body, names, bound);
            bound.truncate(mark);
        }
        AstStmt::Assign {
            ref mut target,
            ref mut value,
            ..
        } => {
            rewrite_expr(target, names, bound);
            rewrite_expr(value, names, bound);
        }
        AstStmt::LetTuple {
            names: ref parts,
            ref mut init,
            ..
        } => {
            rewrite_expr(init, names, bound);
            bound.extend(parts.iter().map(|n| plain(&n.name)));
        }
        AstStmt::Return { ref mut value, .. } => {
            if let Some(ref mut val) = value {
                rewrite_expr(val, names, bound);
            }
        }
        AstStmt::Spawn {
            ref mut body,
            ref mut group,
            ..
        } => {
            if let Some(ref mut g) = group {
                rewrite_expr(g, names, bound);
            }
            let mark = bound.len();
            for s in body {
                rewrite_stmt(s, names, bound);
            }
            bound.truncate(mark);
        }
        AstStmt::ParFor {
            ref var,
            ref mut start,
            ref mut end,
            ref mut body,
            ..
        } => {
            rewrite_expr(start, names, bound);
            rewrite_expr(end, names, bound);
            let mark = bound.len();
            bound.push(plain(&var.name));
            rewrite_block(body, names, bound);
            bound.truncate(mark);
        }
        AstStmt::ForEach {
            ref var,
            ref mut iter,
            ref mut body,
            ..
        } => {
            rewrite_expr(iter, names, bound);
            let mark = bound.len();
            bound.push(plain(&var.name));
            rewrite_block(body, names, bound);
            bound.truncate(mark);
        }
        AstStmt::MaskStmt { ref mut body, .. } => {
            rewrite_block(body, names, bound);
        }
        AstStmt::HandleStmt {
            ref mut expr,
            ref mut arms,
            ..
        } => {
            rewrite_expr(expr, names, bound);
            rewrite_handler_arms(arms, names, bound);
        }
        AstStmt::Defer { ref mut expr, .. } => {
            rewrite_expr(expr, names, bound);
        }
        AstStmt::Select {
            ref mut arms,
            ref mut default,
            ..
        } => {
            for arm in arms {
                rewrite_expr(&mut arm.channel, names, bound);
                let mark = bound.len();
                bound.push(plain(&arm.binding));
                rewrite_block(&mut arm.body, names, bound);
                bound.truncate(mark);
            }
            if let Some(ref mut d) = default {
                rewrite_block(d, names, bound);
            }
        }
    }
}

/// Records the mangled names of this module's non-`pub` items **onto the module
/// itself**, so the information survives the merge into the flat AST.
///
/// Brought modules are merged into one flat AST and every symbol is renamed to
/// `module__name`. References *inside* the defining module are rewritten to the
/// mangled name directly, so they keep working; a reference from another module
/// goes through `resolve_unqualified_name`, which used to accept any
/// `prefix__name` match regardless of visibility. That is how a private function
/// stayed callable across a module boundary (#13).
///
/// This lived in a `thread_local` first, which silently never fired: compilation
/// runs on a spawned thread (`lib.rs` gives it a larger stack), so the mangling
/// and the resolution happen on *different* threads and the set read back was
/// always empty. A process-global would have worked but is shared by tests
/// compiling concurrently. Carrying it on the AST is both thread-safe and
/// correct when the merged AST is served from cache.
///
/// Traits are absent because `AstTraitDef` carries no `is_pub` — a trait cannot
/// currently be declared private, so there is nothing to enforce.
fn record_private_items(ast: &mut AstModule, mod_name: &str) {
    let found = private_names!(ast, mod_name);
    ast.private_items.extend(found);
}

/// The full names of the items of the program's `mod` blocks that are not
/// `pub`.
fn private_in_blocks(ast: &AstModule) -> Vec<String> {
    let blocks = ast.modules.iter();
    blocks
        .flat_map(|m| private_names!(m, m.name.name))
        .collect()
}

/// Records, on the brought module itself, the prefixes of the modules it
/// brings, so they survive the merge into the flat AST as `private_items`
/// does. See #199.
pub(crate) fn record_module_brings(ast: &mut AstModule, mod_name: &str) {
    let prefixes = crate::lower::bring_prefixes(&ast.brings);
    // What it has so far are its own `mod` blocks.
    let blocks = std::mem::take(&mut ast.module_brings);
    let blocks = blocks.into_iter();
    ast.module_brings
        .extend(blocks.map(|(block, brings)| (format!("{mod_name}__{block}"), brings)));
    ast.module_brings.insert(mod_name.to_string(), prefixes);
}

/// Operator and runtime traits the compiler itself knows by their bare name.
const BUILTIN_TRAITS: &[&str] = &[
    "Add", "Sub", "Mul", "Div", "Rem", "Neg", "Eq", "Ord", "Drop", "Clone",
];

/// `impl Shape for Circle` in one file, for a trait declared in a brought
/// file, names the trait as `Shape`, but the trait was renamed `shapes__Shape`
/// when its file was merged (#175). Point such impls at the one merged trait
/// whose name ends in `__Shape`. A trait declared under the bare name, a
/// built-in trait, or an ambiguous name is left as written.
fn qualify_impl_trait_names(merged: &mut AstModule) {
    let declared: HashSet<String> = merged.traits.iter().map(|t| t.name.name.clone()).collect();
    for imp in &mut merged.impls {
        if imp.trait_name.is_empty()
            || declared.contains(&imp.trait_name)
            || BUILTIN_TRAITS.contains(&imp.trait_name.as_str())
        {
            continue;
        }
        let suffix = format!("__{}", imp.trait_name);
        let mut found = declared.iter().filter(|name| name.ends_with(&suffix));
        if let (Some(only), None) = (found.next(), found.next()) {
            imp.trait_name = only.clone();
        }
    }
}

/// Gives the items of `ast` their full names, as `mod_name__item`. `blocks` are
/// the `mod` blocks that were in it.
fn mangle_module_symbols(ast: &mut AstModule, mod_name: &str, blocks: &[String]) {
    // Before renaming, while the original names are still in place.
    record_private_items(ast, mod_name);
    let mut names = Names::declared(ast, mod_name);
    for block in blocks {
        let full = format!("{mod_name}__{block}");
        names.in_blocks.push(format!("{full}__"));
        names.full.entry(block.clone()).or_insert(full);
    }
    if names.full.is_empty() {
        return;
    }
    for f in &mut ast.functions {
        names.rename(&mut f.name.name);
    }
    for s in &mut ast.structs {
        names.rename(&mut s.name.name);
    }
    for e in &mut ast.enums {
        names.rename(&mut e.name.name);
    }
    for c in &mut ast.consts {
        names.rename(&mut c.name.name);
    }
    for a in &mut ast.type_aliases {
        names.rename(&mut a.name);
    }
    for t in &mut ast.traits {
        names.rename(&mut t.name.name);
    }
    for m in &mut ast.models {
        names.rename(&mut m.name.name);
    }
    for m in ast.impls.iter_mut().flat_map(|i| &mut i.methods) {
        names.rename(&mut m.name.name);
    }
    rewrite_uses(ast, &names);
}

/// Writes the items `names` stands for by their full names, wherever the
/// items of `ast` use them.
fn rewrite_uses(ast: &mut AstModule, names: &Names) {
    fn bounds(params: &mut [AstGenericParam], names: &Names) {
        for p in params {
            match p {
                AstGenericParam::Type(_, bounds, _) | AstGenericParam::Hkt(_, _, bounds, _) => {
                    bounds.iter_mut().for_each(|b| names.rename(b));
                }
                AstGenericParam::Const { kind, .. } => rewrite_type(kind, names),
            }
        }
    }
    fn params(params: &mut [AstParam], names: &Names) {
        for p in params {
            rewrite_type(&mut p.ty, names);
            if let Some(default) = &mut p.default {
                rewrite_expr(default, names, &mut BoundNames::new());
            }
        }
    }
    fn function(f: &mut AstFunction, names: &Names) {
        let names = names.in_item(&f.name.name);
        let names = &*names.outside(&f.type_params);
        bounds(&mut f.type_params, names);
        rewrite_block(&mut f.body, names, &mut param_bindings(&f.params));
        params(&mut f.params, names);
        rewrite_type(&mut f.return_ty, names);
    }

    for f in &mut ast.functions {
        function(f, names);
    }
    for s in &mut ast.structs {
        let names = &*names.outside(&s.type_params);
        bounds(&mut s.type_params, names);
        for f in &mut s.fields {
            rewrite_type(&mut f.ty, names);
            if let Some(default) = &mut f.default {
                rewrite_expr(default, names, &mut BoundNames::new());
            }
        }
    }
    for e in &mut ast.enums {
        for ty in e.variants.iter_mut().flat_map(|v| &mut v.fields) {
            rewrite_type(ty, names);
        }
    }
    for c in &mut ast.consts {
        if let Some(ty) = &mut c.ty {
            rewrite_type(ty, names);
        }
        rewrite_expr(&mut c.value, names, &mut BoundNames::new());
    }
    for v in &mut ast.state_vars {
        rewrite_type(&mut v.ty, names);
        rewrite_expr(&mut v.init, names, &mut BoundNames::new());
    }
    for a in &mut ast.type_aliases {
        let mut names = names.clone();
        for param in &a.params {
            names.aliases.hide(param);
            names.full.remove(param);
            names.hidden.insert(param.clone());
        }
        rewrite_type(&mut a.ty, &names);
    }
    for t in &mut ast.traits {
        let names = &*names.outside(&t.type_params);
        bounds(&mut t.type_params, names);
        for m in &mut t.methods {
            if let Some(body) = &mut m.body {
                rewrite_block(body, names, &mut param_bindings(&m.params));
            }
            params(&mut m.params, names);
            rewrite_type(&mut m.return_ty, names);
        }
    }
    for i in &mut ast.impls {
        let names = &*names.outside(&i.generic_params);
        bounds(&mut i.generic_params, names);
        names.rename(&mut i.trait_name);
        names.aliases.target(i);
        if i.target_ty.is_none() {
            names.item(&mut i.type_name, i.span);
        } else {
            names.rename(&mut i.type_name);
        }
        let bound = i.assoc_type_bindings.iter_mut().map(|(_, ty)| ty);
        for ty in bound.chain(&mut i.trait_args).chain(&mut i.target_ty) {
            rewrite_type(ty, names);
        }
        for f in &mut i.methods {
            function(f, names);
        }
    }
    for f in &mut ast.extern_fns {
        params(&mut f.params, names);
        rewrite_type(&mut f.ret_ty, names);
    }
    for op in ast.effects.iter_mut().flat_map(|e| &mut e.operations) {
        params(&mut op.params, names);
        rewrite_type(&mut op.ret_ty, names);
    }
}

/// The files a program brings, each under its prefix, until they are merged
/// into it.
///
/// Merging puts every item in one module, where a bare name no longer says
/// which file wrote it. So first each file's names are given in full, for its
/// own items and those of the files it brings itself: `helper()` in a library
/// was the program's `helper` where it had one, and `LIMIT` its constant.
#[derive(Default)]
pub(crate) struct Brought {
    files: Vec<(String, AstModule)>,
}

impl Brought {
    pub(crate) fn add(&mut self, mut file: AstModule, name: &str) {
        // Its own `mod` blocks become items of it first. What they keep to
        // themselves is noted with the rest.
        let private = std::mem::take(&mut file.private_items);
        let blocks = flatten_blocks(&mut file);
        file.private_items = private;
        mangle_module_symbols(&mut file, name, &blocks);
        record_module_brings(&mut file, name);
        for imp in &mut file.impls {
            imp.file = match imp.file.as_str() {
                "" => name.to_owned(),
                block => format!("{name}__{block}"),
            };
        }
        self.files.push((name.to_owned(), file));
    }

    /// What the file `name` offers to those that bring it, by bare name.
    fn exports(&self) -> HashMap<String, Names> {
        let public = |file: &AstModule, names: Names| {
            let own = |full: &String| !file.private_items.contains(full);
            Names {
                full: names.full.into_iter().filter(|(_, f)| own(f)).collect(),
                constants: names.constants,
                ..Names::default()
            }
        };
        let bare = |file: &AstModule, prefix: &str| {
            let prefix = format!("{prefix}__");
            let declared = Names::declared(file, "");
            let own = |full: &String| full.strip_prefix(&prefix).map(str::to_owned);
            Names {
                full: declared
                    .full
                    .keys()
                    .filter_map(|full| Some((own(full)?, full.clone())))
                    .collect(),
                constants: declared.constants.iter().filter_map(own).collect(),
                ..Names::default()
            }
        };
        self.files
            .iter()
            .map(|(name, file)| (name.clone(), public(file, bare(file, name))))
            .collect()
    }

    /// What the files brought keep from the file `own`, which is `ast`.
    fn kept_from(
        &self,
    ) -> impl Fn(&str, &AstModule, &[String], which_file::Others) -> std::rc::Rc<Kept> {
        let private = self.files.iter().flat_map(|(_, f)| &f.private_items);
        let private: HashSet<String> = private.cloned().collect();
        let consts: Vec<(String, String, String)> = self
            .files
            .iter()
            .filter(|(name, _)| crate::stdlib::stdlib_source(name).is_none())
            .flat_map(|(name, f)| f.consts.iter().map(move |c| (name, c)))
            .filter(|(_, c)| !c.is_pub)
            .map(|(name, c)| {
                let full = c.name.name.clone();
                (name.clone(), full[name.len() + 2..].to_owned(), full)
            })
            .collect();
        move |own, ast, brings, others| {
            let values = ast.enums.iter().flat_map(|e| &e.variants);
            let own_values: HashSet<&str> = values
                .map(|v| v.name.name.as_str())
                .chain(ast.consts.iter().map(|c| c.name.name.as_str()))
                .collect();
            let mut files = crate::lower::bring_qualifiers(&ast.brings);
            let mut private = private.clone();
            private.extend(private_in_blocks(ast));
            let blocks = ast.modules.iter().map(|m| &m.name.name);
            files.extend(blocks.map(|name| (name.clone(), name.clone())));
            // `counter.n` is a field of the program's own `counter`.
            for own in &ast.state_vars {
                files.remove(&own.name.name);
            }
            std::rc::Rc::new(Kept {
                private,
                constants: consts
                    .iter()
                    .filter(|(file, bare, _)| {
                        brings.contains(file) && !own_values.contains(bare.as_str())
                    })
                    .map(|(_, bare, full)| (bare.clone(), full.clone()))
                    .collect(),
                own: match own {
                    "" => String::new(),
                    file => format!("{file}__"),
                },
                files,
                others,
                used: std::cell::RefCell::default(),
            })
        }
    }

    pub(crate) fn merge_into(mut self, main: &mut AstModule) {
        let exports = self.exports();
        let kept_from = self.kept_from();
        let every_file = which_file::Files::new(main, &self.files);
        let doubled = |file: &AstModule, brings: &[String]| {
            let offers = brings.iter().filter_map(|b| exports.get_key_value(b));
            which_file::doubled(offers, &which_file::declared_anywhere(file))
        };
        // The names `file` may write for items of the files it brings, the
        // first brought first; its own have been renamed already.
        let brought = |file: &AstModule, brings: &[&str]| {
            let mut names = Names::default();
            for from in brings.iter().filter_map(|b| exports.get(*b)) {
                for (bare, full) in &from.full {
                    if !names.full.contains_key(bare) {
                        names.full.insert(bare.clone(), full.clone());
                        if from.constants.contains(bare) {
                            names.constants.insert(bare.clone());
                        }
                    }
                }
            }
            let hidden = (file.state_vars.iter().map(|v| &v.name.name))
                .chain(file.extern_fns.iter().map(|f| &f.name.name))
                .chain(file.effects.iter().flat_map(|e| {
                    std::iter::once(&e.name.name).chain(e.operations.iter().map(|o| &o.name.name))
                }))
                .chain(file.macros.iter().map(|m| &m.name.name));
            for name in hidden {
                names.full.remove(name);
                names.constants.remove(name);
            }
            // `counter.step()` names the file, whatever it declares.
            for name in brings {
                if let Some(full) = names.full.remove(*name) {
                    names.also_files.insert((*name).to_owned(), full);
                }
                names.constants.remove(*name);
            }
            names
                .full
                .retain(|name, _| !which_file::is_the_languages(name));
            // In a pattern, a variant of the file's own choices comes first.
            let own = file.enums.iter().flat_map(|e| &e.variants);
            let own: HashSet<&str> = own.map(|v| v.name.name.as_str()).collect();
            names
                .constants
                .retain(|c| names.full.contains_key(c) && !own.contains(c.as_str()));
            names
        };
        let mut name_uses = which_file::NameUses::default();
        for (name, file) in &mut self.files {
            let brings = file.module_brings.get(name).cloned().unwrap_or_default();
            // What a file brings may bring more, which the file sees too.
            let mut names = brought(file, &every_file.reached_from(name));
            let others = every_file.unseen_from(name).with(doubled(file, &brings));
            let kept = kept_from(name, file, &brings, others);
            names.kept = Some(kept.clone());
            rewrite_uses(file, &names);
            name_uses.append(kept.used.take());
            // Lowering finds out what a built-in's name means, from these.
            let in_sight = file.module_brings.entry(name.clone()).or_default();
            for passed_on in every_file.before_the_languages(name) {
                if !in_sight.iter().any(|file| file == passed_on) {
                    in_sight.push(passed_on.to_owned());
                }
            }
        }
        let brings = crate::lower::bring_prefixes(&main.brings);
        let others = which_file::Others::default().with(doubled(main, &brings));
        let kept = kept_from("", main, &brings, others);
        let names = Names {
            kept: Some(kept.clone()),
            ..Names::default()
        };
        rewrite_uses(main, &names);
        name_uses.append(kept.used.take());
        name_uses.files = self.files.iter().map(|(name, _)| name.clone()).collect();
        main.name_uses = name_uses;
        // The program's constants are ordered by the ones they name.
        let brings: Vec<&str> = brings.iter().map(String::as_str).collect();
        let mut names = brought(main, &brings);
        for own in Names::declared(main, "").full.keys() {
            names.full.remove(own);
            names.constants.remove(own);
        }
        for c in &mut main.consts {
            rewrite_expr(&mut c.value, &names, &mut BoundNames::new());
        }
        for (_, file) in self.files {
            merge_file(main, file);
        }
    }
}

fn merge_file(main: &mut AstModule, file: AstModule) {
    main.private_items.extend(file.private_items);
    main.module_brings.extend(file.module_brings);
    main.extern_fns.extend(file.extern_fns);
    main.functions.extend(file.functions);
    main.structs.extend(file.structs);
    main.enums.extend(file.enums);
    main.consts.extend(file.consts);
    // Program state is merged by name; a clash is reported by the lowerer.
    main.state_vars.extend(file.state_vars);
    main.type_aliases.extend(file.type_aliases);
    main.traits.extend(file.traits);
    main.impls.extend(file.impls);
    main.models.extend(file.models);
}

/// Check if an AST block contains any `yield` statements (recursive).
fn block_has_yield(block: &AstBlock) -> bool {
    stmts_have_yield(&block.stmts) || block.tail.as_ref().is_some_and(|e| expr_has_yield(e))
}

fn stmts_have_yield(stmts: &[AstStmt]) -> bool {
    stmts.iter().any(stmt_has_yield)
}

fn stmt_has_yield(stmt: &AstStmt) -> bool {
    match stmt {
        AstStmt::Yield { .. } => true,
        AstStmt::While { body, .. } => block_has_yield(body),
        AstStmt::Loop { body, .. } => block_has_yield(body),
        AstStmt::ForRange { body, .. } => block_has_yield(body),
        AstStmt::ForEach { body, .. } => block_has_yield(body),
        AstStmt::ParFor { body, .. } => block_has_yield(body),
        AstStmt::Spawn { body, .. } => body.iter().any(stmt_has_yield),
        AstStmt::MaskStmt { body, .. } => block_has_yield(body),
        AstStmt::Expr(e) => expr_has_yield(e),
        AstStmt::Return { value, .. } => value.as_ref().is_some_and(|e| expr_has_yield(e)),
        AstStmt::Let { init, .. } => expr_has_yield(init),
        AstStmt::LetTuple { init, .. } => expr_has_yield(init),
        AstStmt::Assign { target, value, .. } => expr_has_yield(target) || expr_has_yield(value),
        AstStmt::Defer { expr, .. } => expr_has_yield(expr),
        AstStmt::HandleStmt { expr, .. } => expr_has_yield(expr),
        AstStmt::Select { arms, default, .. } => {
            arms.iter()
                .any(|a| block_has_yield(&a.body) || expr_has_yield(&a.channel))
                || default.as_ref().is_some_and(|d| block_has_yield(d))
        }
        AstStmt::Break { .. } | AstStmt::Continue { .. } => false,
    }
}

fn expr_has_yield(expr: &AstExpr) -> bool {
    match expr {
        AstExpr::Block(b) => block_has_yield(b),
        AstExpr::If {
            cond,
            then_block,
            else_block,
            ..
        } => {
            expr_has_yield(cond)
                || block_has_yield(then_block)
                || else_block.as_ref().is_some_and(block_has_yield)
        }
        AstExpr::When {
            scrutinee, arms, ..
        } => {
            expr_has_yield(scrutinee)
                || arms.iter().any(|arm| {
                    arm.guard.as_deref().is_some_and(expr_has_yield) || expr_has_yield(&arm.body)
                })
        }
        AstExpr::BinOp { lhs, rhs, .. } => expr_has_yield(lhs) || expr_has_yield(rhs),
        AstExpr::Call { args, .. } => args.iter().any(expr_has_yield),
        AstExpr::MethodCall { args, .. } => args.iter().any(expr_has_yield),
        AstExpr::Index { base, indices, .. } => {
            expr_has_yield(base) || indices.iter().any(expr_has_yield)
        }
        AstExpr::Tuple { elements, .. } => elements.iter().any(expr_has_yield),
        AstExpr::ArrayLit { elems, .. } => elems.iter().any(expr_has_yield),
        AstExpr::StructLit { fields, .. } => fields.iter().any(|(_, e)| expr_has_yield(e)),
        AstExpr::UnaryOp { expr: inner, .. } => expr_has_yield(inner),
        AstExpr::Lambda { body, .. } => expr_has_yield(body),
        AstExpr::Await { expr: inner, .. } => expr_has_yield(inner),
        AstExpr::Cast { expr: inner, .. } => expr_has_yield(inner),
        AstExpr::NullCoal {
            expr: inner,
            default,
            ..
        } => expr_has_yield(inner) || expr_has_yield(default),
        AstExpr::Mask { body, .. } => block_has_yield(body),
        AstExpr::Handle {
            expr: inner, arms, ..
        } => expr_has_yield(inner) || arms.iter().any(|arm| expr_has_yield(&arm.body)),
        AstExpr::TryCatch {
            body, catch_body, ..
        } => expr_has_yield(body) || expr_has_yield(catch_body),
        AstExpr::Raise { args, .. } => args.iter().any(expr_has_yield),
        AstExpr::Move { expr: inner, .. } => expr_has_yield(inner),
        AstExpr::Unsafe { body, .. } => expr_has_yield(body),
        AstExpr::Ref { expr: inner, .. }
        | AstExpr::RefMut { expr: inner, .. }
        | AstExpr::Deref { expr: inner, .. } => expr_has_yield(inner),
        AstExpr::Try { expr: inner, .. } => expr_has_yield(inner),
        AstExpr::FieldAccess { base, .. } => expr_has_yield(base),
        AstExpr::TupleIndex { base, .. } => expr_has_yield(base),
        AstExpr::MapLiteral { entries, .. } => entries
            .iter()
            .any(|(k, v)| expr_has_yield(k) || expr_has_yield(v)),
        _ => false,
    }
}

/// Replace `yield expr` with `push(__acc, expr)` in a block (recursive).
fn replace_yield_in_block(block: &mut AstBlock, acc: &str) {
    replace_yield_in_stmts(&mut block.stmts, acc);
    if let Some(ref mut tail) = block.tail {
        replace_yield_in_expr(tail, acc);
    }
}

fn replace_yield_in_stmts(stmts: &mut [AstStmt], acc: &str) {
    for stmt in stmts.iter_mut() {
        replace_yield_in_stmt(stmt, acc);
    }
}

fn replace_yield_in_stmt(stmt: &mut AstStmt, acc: &str) {
    match stmt {
        AstStmt::Yield { expr, .. } => {
            let yielded = std::mem::replace(
                expr,
                Box::new(AstExpr::IntLit {
                    value: 0,
                    span: Span::new(0, 0),
                }),
            );
            *stmt = AstStmt::Expr(Box::new(AstExpr::Call {
                callee: Ident {
                    name: "push".to_string(),
                    span: Span::new(0, 0),
                },
                args: vec![
                    AstExpr::Ident(Ident {
                        name: acc.to_string(),
                        span: Span::new(0, 0),
                    }),
                    *yielded,
                ],
                named_args: vec![],
                span: Span::new(0, 0),
            }));
        }
        AstStmt::While { body, .. } => replace_yield_in_block(body, acc),
        AstStmt::Loop { body, .. } => replace_yield_in_block(body, acc),
        AstStmt::ForRange { body, .. } => replace_yield_in_block(body, acc),
        AstStmt::ForEach { body, .. } => replace_yield_in_block(body, acc),
        AstStmt::ParFor { body, .. } => replace_yield_in_block(body, acc),
        AstStmt::Spawn { body, .. } => {
            for s in body.iter_mut() {
                replace_yield_in_stmt(s, acc);
            }
        }
        AstStmt::MaskStmt { body, .. } => replace_yield_in_block(body, acc),
        AstStmt::Select { arms, default, .. } => {
            for arm in arms.iter_mut() {
                replace_yield_in_block(&mut arm.body, acc);
            }
            if let Some(ref mut d) = default {
                replace_yield_in_block(d, acc);
            }
        }
        AstStmt::Expr(ref mut e) => replace_yield_in_expr(e, acc),
        AstStmt::Let { init, .. } => replace_yield_in_expr(init, acc),
        AstStmt::LetTuple { init, .. } => replace_yield_in_expr(init, acc),
        AstStmt::Return { value, .. } => {
            if let Some(ref mut v) = value {
                replace_yield_in_expr(v, acc);
            }
        }
        AstStmt::Assign { target, value, .. } => {
            replace_yield_in_expr(target, acc);
            replace_yield_in_expr(value, acc);
        }
        AstStmt::Defer { expr, .. } => replace_yield_in_expr(expr, acc),
        AstStmt::HandleStmt { expr, .. } => replace_yield_in_expr(expr, acc),
        AstStmt::Break { .. } | AstStmt::Continue { .. } => {}
    }
}

fn replace_yield_in_expr(expr: &mut AstExpr, acc: &str) {
    match expr {
        AstExpr::Block(b) => replace_yield_in_block(b, acc),
        AstExpr::If {
            cond,
            then_block,
            else_block,
            ..
        } => {
            replace_yield_in_expr(cond, acc);
            replace_yield_in_block(then_block, acc);
            if let Some(ref mut b) = else_block {
                replace_yield_in_block(b, acc);
            }
        }
        AstExpr::When {
            scrutinee, arms, ..
        } => {
            replace_yield_in_expr(scrutinee, acc);
            for arm in arms.iter_mut() {
                if let Some(guard) = &mut arm.guard {
                    replace_yield_in_expr(guard, acc);
                }
                replace_yield_in_expr(&mut arm.body, acc);
            }
        }
        AstExpr::BinOp { lhs, rhs, .. } => {
            replace_yield_in_expr(lhs, acc);
            replace_yield_in_expr(rhs, acc);
        }
        AstExpr::Call { args, .. } => {
            for a in args.iter_mut() {
                replace_yield_in_expr(a, acc);
            }
        }
        AstExpr::MethodCall { args, .. } => {
            for a in args.iter_mut() {
                replace_yield_in_expr(a, acc);
            }
        }
        AstExpr::Index { base, indices, .. } => {
            replace_yield_in_expr(base, acc);
            for i in indices.iter_mut() {
                replace_yield_in_expr(i, acc);
            }
        }
        AstExpr::Tuple { elements, .. } => {
            for e in elements.iter_mut() {
                replace_yield_in_expr(e, acc);
            }
        }
        AstExpr::ArrayLit { elems, .. } => {
            for e in elems.iter_mut() {
                replace_yield_in_expr(e, acc);
            }
        }
        AstExpr::StructLit { fields, .. } => {
            for (_, e) in fields.iter_mut() {
                replace_yield_in_expr(e, acc);
            }
        }
        AstExpr::UnaryOp { expr: inner, .. } => replace_yield_in_expr(inner, acc),
        AstExpr::Lambda { body, .. } => replace_yield_in_expr(body, acc),
        AstExpr::Await { expr: inner, .. } => replace_yield_in_expr(inner, acc),
        AstExpr::Cast { expr: inner, .. } => replace_yield_in_expr(inner, acc),
        AstExpr::NullCoal {
            expr: inner,
            default,
            ..
        } => {
            replace_yield_in_expr(inner, acc);
            replace_yield_in_expr(default, acc);
        }
        AstExpr::Mask { body, .. } => replace_yield_in_block(body, acc),
        AstExpr::Handle {
            expr: inner, arms, ..
        } => {
            replace_yield_in_expr(inner, acc);
            for arm in arms.iter_mut() {
                replace_yield_in_expr(&mut arm.body, acc);
            }
        }
        AstExpr::TryCatch {
            body, catch_body, ..
        } => {
            replace_yield_in_expr(body, acc);
            replace_yield_in_expr(catch_body, acc);
        }
        AstExpr::Raise { args, .. } => {
            for a in args.iter_mut() {
                replace_yield_in_expr(a, acc);
            }
        }
        AstExpr::Move { expr: inner, .. } => replace_yield_in_expr(inner, acc),
        AstExpr::Unsafe { body, .. } => replace_yield_in_expr(body, acc),
        AstExpr::Ref { expr: inner, .. }
        | AstExpr::RefMut { expr: inner, .. }
        | AstExpr::Deref { expr: inner, .. } => replace_yield_in_expr(inner, acc),
        AstExpr::Try { expr: inner, .. } => replace_yield_in_expr(inner, acc),
        AstExpr::FieldAccess { base, .. } => replace_yield_in_expr(base, acc),
        AstExpr::TupleIndex { base, .. } => replace_yield_in_expr(base, acc),
        AstExpr::MapLiteral { entries, .. } => {
            for (k, v) in entries.iter_mut() {
                replace_yield_in_expr(k, acc);
                replace_yield_in_expr(v, acc);
            }
        }
        _ => {}
    }
}

/// Desugar `yield <expr>` statements into list accumulator pattern:
///   `var __iris_yield = list()` prepended
///   `yield x` → `push(__iris_yield, x)`
///   tail becomes `__iris_yield`
pub(crate) fn desugar_yield(ast: &mut AstModule) {
    let acc_name = "__iris_yield";
    let mk_list_call = || -> AstExpr {
        AstExpr::Call {
            callee: Ident {
                name: "list".to_string(),
                span: Span::new(0, 0),
            },
            args: vec![],
            named_args: vec![],
            span: Span::new(0, 0),
        }
    };
    let mk_acc_ident = || -> AstExpr {
        AstExpr::Ident(Ident {
            name: acc_name.to_string(),
            span: Span::new(0, 0),
        })
    };
    // The accumulator has the type the function declares it returns
    // (`-> list<i64>`), which nothing else would tell its empty `list()`.
    let mk_init_stmt = |ret: &AstType| -> AstStmt {
        AstStmt::Let {
            name: Ident {
                name: acc_name.to_string(),
                span: Span::new(0, 0),
            },
            ty: matches!(ret, AstType::List(..)).then(|| ret.clone()),
            init: Box::new(mk_list_call()),
            is_var: false,
            span: Span::new(0, 0),
        }
    };
    for f in &mut ast.functions {
        if stmts_have_yield(&f.body.stmts)
            || f.body.tail.as_ref().is_some_and(|e| expr_has_yield(e))
        {
            f.body.stmts.insert(0, mk_init_stmt(&f.return_ty));
            replace_yield_in_stmts(&mut f.body.stmts, acc_name);
            if let Some(ref mut tail) = f.body.tail {
                replace_yield_in_expr(tail, acc_name);
            }
            if f.body.tail.is_none() {
                f.body.tail = Some(Box::new(mk_acc_ident()));
            }
        }
    }
    for i in &mut ast.impls {
        for f in &mut i.methods {
            if stmts_have_yield(&f.body.stmts)
                || f.body.tail.as_ref().is_some_and(|e| expr_has_yield(e))
            {
                f.body.stmts.insert(0, mk_init_stmt(&f.return_ty));
                replace_yield_in_stmts(&mut f.body.stmts, acc_name);
                if let Some(ref mut tail) = f.body.tail {
                    replace_yield_in_expr(tail, acc_name);
                }
                if f.body.tail.is_none() {
                    f.body.tail = Some(Box::new(mk_acc_ident()));
                }
            }
        }
    }
}

/// Walk every expression in a block, replacing `Self` type references with `concrete`.
fn replace_self_in_block(
    block: &mut AstBlock,
    type_subs: &HashMap<String, AstType>,
    concrete: &str,
) {
    for stmt in &mut block.stmts {
        replace_self_in_stmt(stmt, type_subs, concrete);
    }
    if let Some(ref mut tail) = block.tail {
        replace_self_in_expr(tail, type_subs, concrete);
    }
}

fn replace_self_in_stmt(stmt: &mut AstStmt, type_subs: &HashMap<String, AstType>, concrete: &str) {
    match stmt {
        AstStmt::Let { ty, init, .. } => {
            if let Some(ref mut t) = ty {
                *t = substitute_ast_type(t, type_subs, &HashMap::new());
            }
            replace_self_in_expr(init, type_subs, concrete);
        }
        AstStmt::Expr(e) => replace_self_in_expr(e, type_subs, concrete),
        AstStmt::While { body, cond, .. } => {
            replace_self_in_expr(cond, type_subs, concrete);
            replace_self_in_block(body, type_subs, concrete);
        }
        AstStmt::Loop { body, .. } => {
            replace_self_in_block(body, type_subs, concrete);
        }
        AstStmt::ForRange {
            start,
            end,
            step,
            body,
            ..
        } => {
            replace_self_in_expr(start, type_subs, concrete);
            replace_self_in_expr(end, type_subs, concrete);
            if let Some(ref mut s) = step {
                replace_self_in_expr(s, type_subs, concrete);
            }
            replace_self_in_block(body, type_subs, concrete);
        }
        AstStmt::Assign { target, value, .. } => {
            replace_self_in_expr(target, type_subs, concrete);
            replace_self_in_expr(value, type_subs, concrete);
        }
        AstStmt::LetTuple { init, .. } => {
            replace_self_in_expr(init, type_subs, concrete);
        }
        AstStmt::Return { value, .. } => {
            if let Some(ref mut v) = value {
                replace_self_in_expr(v, type_subs, concrete);
            }
        }
        AstStmt::Spawn { body, group, .. } => {
            if let Some(ref mut g) = group {
                replace_self_in_expr(g, type_subs, concrete);
            }
            // Spawn body is Vec<AstStmt> not AstBlock
            let mut temp_block = AstBlock {
                scope_id: 0,
                stmts: std::mem::take(body),
                tail: None,
                span: Span::new(0, 0),
            };
            replace_self_in_block(&mut temp_block, type_subs, concrete);
            *body = temp_block.stmts;
        }
        AstStmt::ParFor { body, .. } => {
            replace_self_in_block(body, type_subs, concrete);
        }
        AstStmt::ForEach { iter, body, .. } => {
            replace_self_in_expr(iter, type_subs, concrete);
            replace_self_in_block(body, type_subs, concrete);
        }
        AstStmt::MaskStmt { body, .. } => {
            replace_self_in_block(body, type_subs, concrete);
        }
        AstStmt::HandleStmt {
            expr,
            arms: _,
            return_ty,
            ..
        } => {
            replace_self_in_expr(expr, type_subs, concrete);
            **return_ty = substitute_ast_type(return_ty, type_subs, &HashMap::new());
        }
        AstStmt::Defer { expr, .. } => {
            replace_self_in_expr(expr, type_subs, concrete);
        }
        AstStmt::Select { arms, default, .. } => {
            for arm in arms.iter_mut() {
                replace_self_in_expr(&mut arm.channel, type_subs, concrete);
                replace_self_in_block(&mut arm.body, type_subs, concrete);
            }
            if let Some(ref mut d) = default {
                replace_self_in_block(d, type_subs, concrete);
            }
        }
        AstStmt::Yield { expr, .. } => {
            replace_self_in_expr(expr, type_subs, concrete);
        }
        AstStmt::Break { .. } | AstStmt::Continue { .. } => {}
    }
}

fn replace_self_in_expr(expr: &mut AstExpr, type_subs: &HashMap<String, AstType>, concrete: &str) {
    match expr {
        AstExpr::StructLit {
            name,
            fields,
            spread,
            ..
        } => {
            if name == "Self" {
                *name = concrete.to_string();
            }
            for (_, val) in fields.iter_mut() {
                replace_self_in_expr(val, type_subs, concrete);
            }
            if let Some(ref mut s) = spread {
                replace_self_in_expr(s, type_subs, concrete);
            }
        }
        AstExpr::BinOp { lhs, rhs, .. } => {
            replace_self_in_expr(lhs, type_subs, concrete);
            replace_self_in_expr(rhs, type_subs, concrete);
        }
        AstExpr::Call {
            args, named_args, ..
        } => {
            for a in args.iter_mut() {
                replace_self_in_expr(a, type_subs, concrete);
            }
            for (_, v) in named_args.iter_mut() {
                replace_self_in_expr(v, type_subs, concrete);
            }
        }
        AstExpr::UnaryOp { expr: e, .. } => replace_self_in_expr(e, type_subs, concrete),
        AstExpr::If {
            cond,
            then_block,
            else_block,
            ..
        } => {
            replace_self_in_expr(cond, type_subs, concrete);
            replace_self_in_block(then_block, type_subs, concrete);
            if let Some(ref mut eb) = else_block {
                replace_self_in_block(eb, type_subs, concrete);
            }
        }
        AstExpr::Block(b) => replace_self_in_block(b, type_subs, concrete),
        AstExpr::Index { base, indices, .. } => {
            replace_self_in_expr(base, type_subs, concrete);
            for i in indices.iter_mut() {
                replace_self_in_expr(i, type_subs, concrete);
            }
        }
        AstExpr::Cast { expr: e, ty, .. } => {
            replace_self_in_expr(e, type_subs, concrete);
            *ty = substitute_ast_type(ty, type_subs, &HashMap::new());
        }
        AstExpr::FieldAccess { base, .. } => replace_self_in_expr(base, type_subs, concrete),
        // `Self.Red`, `Self.make()`.
        AstExpr::Ident(id) if id.name == "Self" => concrete.clone_into(&mut id.name),
        AstExpr::When {
            scrutinee, arms, ..
        } => {
            replace_self_in_expr(scrutinee, type_subs, concrete);
            for arm in arms.iter_mut() {
                replace_self_in_pattern(&mut arm.pattern, concrete);
                if let Some(ref mut g) = arm.guard {
                    replace_self_in_expr(g, type_subs, concrete);
                }
                replace_self_in_expr(&mut arm.body, type_subs, concrete);
            }
        }
        AstExpr::Tuple { elements, .. } => {
            for e in elements.iter_mut() {
                replace_self_in_expr(e, type_subs, concrete);
            }
        }
        AstExpr::TupleIndex { base, .. } => replace_self_in_expr(base, type_subs, concrete),
        AstExpr::ArrayLit { elems, .. } => {
            for e in elems.iter_mut() {
                replace_self_in_expr(e, type_subs, concrete);
            }
        }
        AstExpr::Lambda { params, body, .. } => {
            for p in params.iter_mut() {
                p.ty = substitute_ast_type(&p.ty, type_subs, &HashMap::new());
            }
            replace_self_in_expr(body, type_subs, concrete);
        }
        AstExpr::Await { expr: e, .. } => replace_self_in_expr(e, type_subs, concrete),
        AstExpr::Try { expr: e, .. } => replace_self_in_expr(e, type_subs, concrete),
        AstExpr::NullCoal {
            expr: e, default, ..
        } => {
            replace_self_in_expr(e, type_subs, concrete);
            replace_self_in_expr(default, type_subs, concrete);
        }
        AstExpr::MethodCall { base, args, .. } => {
            replace_self_in_expr(base, type_subs, concrete);
            for a in args.iter_mut() {
                replace_self_in_expr(a, type_subs, concrete);
            }
        }
        AstExpr::Mask { body, .. } => replace_self_in_block(body, type_subs, concrete),
        AstExpr::Handle {
            expr: e,
            arms: _,
            return_ty,
            ..
        } => {
            replace_self_in_expr(e, type_subs, concrete);
            **return_ty = substitute_ast_type(return_ty, type_subs, &HashMap::new());
        }
        AstExpr::MapLiteral { entries, .. } => {
            for (k, v) in entries.iter_mut() {
                replace_self_in_expr(k, type_subs, concrete);
                replace_self_in_expr(v, type_subs, concrete);
            }
        }
        AstExpr::Ref { expr: e, .. } => replace_self_in_expr(e, type_subs, concrete),
        AstExpr::RefMut { expr: e, .. } => replace_self_in_expr(e, type_subs, concrete),
        AstExpr::Deref { expr: e, .. } => replace_self_in_expr(e, type_subs, concrete),
        AstExpr::TryCatch {
            body, catch_body, ..
        } => {
            replace_self_in_expr(body, type_subs, concrete);
            replace_self_in_expr(catch_body, type_subs, concrete);
        }
        AstExpr::Raise { args, .. } => {
            for a in args.iter_mut() {
                replace_self_in_expr(a, type_subs, concrete);
            }
        }
        AstExpr::Move { expr: e, .. } => replace_self_in_expr(e, type_subs, concrete),
        AstExpr::Unsafe { body, .. } => replace_self_in_expr(body, type_subs, concrete),
        AstExpr::Splat { expr: e, .. } => replace_self_in_expr(e, type_subs, concrete),
        AstExpr::MacroCall { args, .. } => {
            for a in args.iter_mut() {
                replace_self_in_expr(a, type_subs, concrete);
            }
        }
        AstExpr::Ident(_)
        | AstExpr::IntLit { .. }
        | AstExpr::FloatLit { .. }
        | AstExpr::BoolLit { .. }
        | AstExpr::StringLit { .. } => {}
    }
}

fn replace_self_in_pattern(pattern: &mut AstWhenPattern, concrete: &str) {
    match pattern {
        AstWhenPattern::EnumVariant { enum_name, .. } if enum_name == "Self" => {
            concrete.clone_into(enum_name);
        }
        AstWhenPattern::Struct {
            struct_name,
            fields,
            ..
        } => {
            if struct_name == "Self" {
                concrete.clone_into(struct_name);
            }
            for (_, part) in fields {
                replace_self_in_pattern(part, concrete);
            }
        }
        AstWhenPattern::Binding { pattern, .. } => replace_self_in_pattern(pattern, concrete),
        AstWhenPattern::Tuple(parts)
        | AstWhenPattern::Or(parts)
        | AstWhenPattern::Slice { prefix: parts, .. } => {
            for part in parts {
                replace_self_in_pattern(part, concrete);
            }
        }
        _ => {}
    }
}

/// For each `impl TraitName for TypeName { ... }`, inject default method bodies from the trait
/// definition for any methods the impl does not provide. Runs after parsing but before lowering.
pub(crate) fn inject_default_impl_methods(ast: &mut AstModule) {
    let trait_map: HashMap<String, &AstTraitDef> = ast
        .traits
        .iter()
        .map(|t| (t.name.name.clone(), t))
        .collect();
    for impl_def in &mut ast.impls {
        if impl_def.trait_name.is_empty() {
            continue;
        }
        let Some(trait_def) = trait_map.get(&impl_def.trait_name) else {
            continue;
        };
        let concrete_ty_name = impl_def.type_name.clone();
        let type_subs = [(
            String::from("Self"),
            AstType::Named(concrete_ty_name.clone(), Span::new(0, 0)),
        )]
        .into_iter()
        .collect::<HashMap<_, _>>();
        for trait_method in &trait_def.methods {
            let Some(body) = &trait_method.body else {
                continue;
            };
            if impl_def
                .methods
                .iter()
                .any(|m| m.name.name == trait_method.name.name)
            {
                continue;
            }
            let mut params = trait_method.params.clone();
            for param in &mut params {
                if param.name.name == "self" {
                    if let AstType::Named(ref n, _) = param.ty {
                        if n == "self" || n == "Self" {
                            param.ty = AstType::Named(concrete_ty_name.clone(), param.ty.span());
                            continue;
                        }
                    }
                }
                param.ty = substitute_ast_type(&param.ty, &type_subs, &HashMap::new());
            }
            let return_ty =
                substitute_ast_type(&trait_method.return_ty, &type_subs, &HashMap::new());
            let mut method_body = body.clone();
            replace_self_in_block(&mut method_body, &type_subs, &concrete_ty_name);
            impl_def.methods.push(AstFunction {
                name: trait_method.name.clone(),
                is_pub: false,
                type_params: vec![],
                params,
                return_ty,
                effects: trait_method.effects.clone(),
                body: method_body,
                span: trait_method.span,
                is_async: false,
                is_const: false,
                attrs: vec![],
                doc_comment: None,
            });
        }
    }
}

/// Recursively substitute macro param names with argument expressions in a body AST.
fn substitute_macro_args(body: &AstExpr, params: &[String], args: &[AstExpr]) -> AstExpr {
    match body {
        AstExpr::Ident(ident) => {
            if let Some(pos) = params.iter().position(|p| p == &ident.name) {
                args[pos].clone()
            } else {
                body.clone()
            }
        }
        AstExpr::IntLit { .. }
        | AstExpr::FloatLit { .. }
        | AstExpr::BoolLit { .. }
        | AstExpr::StringLit { .. } => body.clone(),
        AstExpr::BinOp { op, lhs, rhs, span } => AstExpr::BinOp {
            op: *op,
            lhs: Box::new(substitute_macro_args(lhs, params, args)),
            rhs: Box::new(substitute_macro_args(rhs, params, args)),
            span: *span,
        },
        AstExpr::UnaryOp { op, expr, span } => AstExpr::UnaryOp {
            op: *op,
            expr: Box::new(substitute_macro_args(expr, params, args)),
            span: *span,
        },
        AstExpr::Call {
            callee,
            args: call_args,
            named_args,
            span,
        } => AstExpr::Call {
            callee: callee.clone(),
            args: call_args
                .iter()
                .map(|a| substitute_macro_args(a, params, args))
                .collect(),
            named_args: named_args
                .iter()
                .map(|(n, a)| (n.clone(), substitute_macro_args(a, params, args)))
                .collect(),
            span: *span,
        },
        AstExpr::If {
            cond,
            then_block,
            else_block,
            span,
        } => AstExpr::If {
            cond: Box::new(substitute_macro_args(cond, params, args)),
            then_block: substitute_macro_block(then_block, params, args),
            else_block: else_block
                .as_ref()
                .map(|b| substitute_macro_block(b, params, args)),
            span: *span,
        },
        AstExpr::Block(block) => AstExpr::Block(substitute_macro_block(block, params, args)),
        AstExpr::Index {
            base,
            indices,
            span,
        } => AstExpr::Index {
            base: Box::new(substitute_macro_args(base, params, args)),
            indices: indices
                .iter()
                .map(|i| substitute_macro_args(i, params, args))
                .collect(),
            span: *span,
        },
        AstExpr::Cast { expr, ty, span } => AstExpr::Cast {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            ty: ty.clone(),
            span: *span,
        },
        AstExpr::StructLit {
            name,
            fields,
            field_spans,
            spread,
            span,
        } => AstExpr::StructLit {
            name: name.clone(),
            fields: fields
                .iter()
                .map(|(n, f)| (n.clone(), substitute_macro_args(f, params, args)))
                .collect(),
            field_spans: field_spans.clone(),
            spread: spread
                .as_ref()
                .map(|s| Box::new(substitute_macro_args(s, params, args))),
            span: *span,
        },
        AstExpr::FieldAccess { base, field, span } => AstExpr::FieldAccess {
            base: Box::new(substitute_macro_args(base, params, args)),
            field: field.clone(),
            span: *span,
        },
        AstExpr::When {
            scrutinee,
            arms,
            span,
        } => AstExpr::When {
            scrutinee: Box::new(substitute_macro_args(scrutinee, params, args)),
            arms: arms
                .iter()
                .map(|arm| crate::parser::ast::AstWhenArm {
                    guard: arm
                        .guard
                        .as_ref()
                        .map(|g| Box::new(substitute_macro_args(g, params, args))),
                    body: Box::new(substitute_macro_args(&arm.body, params, args)),
                    ..arm.clone()
                })
                .collect(),
            span: *span,
        },
        AstExpr::Tuple { elements, span } => AstExpr::Tuple {
            elements: elements
                .iter()
                .map(|e| substitute_macro_args(e, params, args))
                .collect(),
            span: *span,
        },
        AstExpr::TupleIndex { base, index, span } => AstExpr::TupleIndex {
            base: Box::new(substitute_macro_args(base, params, args)),
            index: *index,
            span: *span,
        },
        AstExpr::ArrayLit { elems, span } => AstExpr::ArrayLit {
            elems: elems
                .iter()
                .map(|e| substitute_macro_args(e, params, args))
                .collect(),
            span: *span,
        },
        AstExpr::Lambda {
            params: lam_params,
            body: lam_body,
            span,
        } => AstExpr::Lambda {
            params: lam_params.clone(),
            body: Box::new(substitute_macro_args(lam_body, params, args)),
            span: *span,
        },
        AstExpr::Await { expr, span } => AstExpr::Await {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            span: *span,
        },
        AstExpr::Try { expr, span } => AstExpr::Try {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            span: *span,
        },
        AstExpr::NullCoal {
            expr,
            default,
            span,
        } => AstExpr::NullCoal {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            default: Box::new(substitute_macro_args(default, params, args)),
            span: *span,
        },
        AstExpr::MethodCall {
            base,
            method,
            args: mc_args,
            names,
            span,
        } => AstExpr::MethodCall {
            base: Box::new(substitute_macro_args(base, params, args)),
            method: method.clone(),
            args: mc_args
                .iter()
                .map(|a| substitute_macro_args(a, params, args))
                .collect(),
            names: names.clone(),
            span: *span,
        },
        AstExpr::Mask {
            effects,
            body: mask_body,
            span,
        } => AstExpr::Mask {
            effects: effects.clone(),
            body: substitute_macro_block(mask_body, params, args),
            span: *span,
        },
        AstExpr::Handle {
            expr,
            arms,
            return_ty,
            span,
        } => AstExpr::Handle {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            arms: arms.clone(),
            return_ty: return_ty.clone(),
            span: *span,
        },
        AstExpr::MapLiteral { entries, span } => AstExpr::MapLiteral {
            entries: entries
                .iter()
                .map(|(k, v)| {
                    (
                        substitute_macro_args(k, params, args),
                        substitute_macro_args(v, params, args),
                    )
                })
                .collect(),
            span: *span,
        },
        AstExpr::Ref { expr: e, span } => AstExpr::Ref {
            expr: Box::new(substitute_macro_args(e, params, args)),
            span: *span,
        },
        AstExpr::RefMut { expr: e, span } => AstExpr::RefMut {
            expr: Box::new(substitute_macro_args(e, params, args)),
            span: *span,
        },
        AstExpr::Deref { expr: e, span } => AstExpr::Deref {
            expr: Box::new(substitute_macro_args(e, params, args)),
            span: *span,
        },
        AstExpr::TryCatch {
            body,
            catch_param,
            catch_body,
            span,
        } => AstExpr::TryCatch {
            body: Box::new(substitute_macro_args(body, params, args)),
            catch_param: catch_param.clone(),
            catch_body: Box::new(substitute_macro_args(catch_body, params, args)),
            span: *span,
        },
        AstExpr::Raise {
            effect_name,
            args: r_args,
            span,
        } => AstExpr::Raise {
            effect_name: effect_name.clone(),
            args: r_args
                .iter()
                .map(|a| substitute_macro_args(a, params, args))
                .collect(),
            span: *span,
        },
        AstExpr::Move { expr, span } => AstExpr::Move {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            span: *span,
        },
        AstExpr::Unsafe { body, span } => AstExpr::Unsafe {
            body: Box::new(substitute_macro_args(body, params, args)),
            span: *span,
        },
        AstExpr::Splat { expr, span } => AstExpr::Splat {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            span: *span,
        },
        AstExpr::MacroCall { .. } => body.clone(), // Already expanded, shouldn't reach here
    }
}

fn substitute_macro_block(
    block: &crate::parser::ast::AstBlock,
    params: &[String],
    args: &[AstExpr],
) -> crate::parser::ast::AstBlock {
    crate::parser::ast::AstBlock {
        scope_id: block.scope_id,
        stmts: block
            .stmts
            .iter()
            .map(|s| substitute_macro_stmt(s, params, args))
            .collect(),
        tail: block
            .tail
            .as_ref()
            .map(|t| Box::new(substitute_macro_args(t, params, args))),
        span: block.span,
    }
}

fn substitute_macro_stmt(
    stmt: &crate::parser::ast::AstStmt,
    params: &[String],
    args: &[AstExpr],
) -> crate::parser::ast::AstStmt {
    match stmt {
        crate::parser::ast::AstStmt::Let {
            name,
            ty,
            init,
            is_var,
            span,
        } => crate::parser::ast::AstStmt::Let {
            name: name.clone(),
            ty: ty.clone(),
            init: Box::new(substitute_macro_args(init, params, args)),
            is_var: *is_var,
            span: *span,
        },
        crate::parser::ast::AstStmt::Expr(expr) => {
            crate::parser::ast::AstStmt::Expr(Box::new(substitute_macro_args(expr, params, args)))
        }
        crate::parser::ast::AstStmt::While {
            label,
            cond,
            body,
            span,
        } => crate::parser::ast::AstStmt::While {
            label: label.clone(),
            cond: Box::new(substitute_macro_args(cond, params, args)),
            body: substitute_macro_block(body, params, args),
            span: *span,
        },
        crate::parser::ast::AstStmt::Loop { label, body, span } => {
            crate::parser::ast::AstStmt::Loop {
                label: label.clone(),
                body: substitute_macro_block(body, params, args),
                span: *span,
            }
        }
        crate::parser::ast::AstStmt::Break { label, span } => crate::parser::ast::AstStmt::Break {
            label: label.clone(),
            span: *span,
        },
        crate::parser::ast::AstStmt::Continue { label, span } => {
            crate::parser::ast::AstStmt::Continue {
                label: label.clone(),
                span: *span,
            }
        }
        crate::parser::ast::AstStmt::ForRange {
            label,
            var,
            start,
            end,
            inclusive,
            step,
            body,
            span,
        } => crate::parser::ast::AstStmt::ForRange {
            label: label.clone(),
            var: var.clone(),
            start: Box::new(substitute_macro_args(start, params, args)),
            end: Box::new(substitute_macro_args(end, params, args)),
            inclusive: *inclusive,
            step: step
                .as_ref()
                .map(|s| Box::new(substitute_macro_args(s, params, args))),
            body: substitute_macro_block(body, params, args),
            span: *span,
        },
        crate::parser::ast::AstStmt::Assign {
            target,
            op,
            value,
            span,
        } => crate::parser::ast::AstStmt::Assign {
            target: Box::new(substitute_macro_args(target, params, args)),
            op: *op,
            value: Box::new(substitute_macro_args(value, params, args)),
            span: *span,
        },
        crate::parser::ast::AstStmt::LetTuple {
            names,
            init,
            is_var,
            span,
        } => crate::parser::ast::AstStmt::LetTuple {
            names: names.clone(),
            init: Box::new(substitute_macro_args(init, params, args)),
            is_var: *is_var,
            span: *span,
        },
        crate::parser::ast::AstStmt::Return { value, span } => {
            crate::parser::ast::AstStmt::Return {
                value: value
                    .as_ref()
                    .map(|v| Box::new(substitute_macro_args(v, params, args))),
                span: *span,
            }
        }
        crate::parser::ast::AstStmt::Spawn {
            body: spawn_body,
            span,
            group,
        } => crate::parser::ast::AstStmt::Spawn {
            body: spawn_body
                .iter()
                .map(|s| substitute_macro_stmt(s, params, args))
                .collect(),
            span: *span,
            group: group
                .as_ref()
                .map(|g| Box::new(substitute_macro_args(g, params, args))),
        },
        crate::parser::ast::AstStmt::ParFor {
            label,
            var,
            start,
            end,
            inclusive,
            body,
            span,
        } => crate::parser::ast::AstStmt::ParFor {
            label: label.clone(),
            var: var.clone(),
            start: Box::new(substitute_macro_args(start, params, args)),
            end: Box::new(substitute_macro_args(end, params, args)),
            inclusive: *inclusive,
            body: substitute_macro_block(body, params, args),
            span: *span,
        },
        crate::parser::ast::AstStmt::ForEach {
            label,
            var,
            iter,
            body,
            span,
        } => crate::parser::ast::AstStmt::ForEach {
            label: label.clone(),
            var: var.clone(),
            iter: Box::new(substitute_macro_args(iter, params, args)),
            body: substitute_macro_block(body, params, args),
            span: *span,
        },
        crate::parser::ast::AstStmt::MaskStmt {
            effects,
            body,
            span,
        } => crate::parser::ast::AstStmt::MaskStmt {
            effects: effects.clone(),
            body: substitute_macro_block(body, params, args),
            span: *span,
        },
        crate::parser::ast::AstStmt::HandleStmt {
            expr,
            arms,
            return_ty,
            span,
        } => crate::parser::ast::AstStmt::HandleStmt {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            arms: arms.clone(),
            return_ty: return_ty.clone(),
            span: *span,
        },
        crate::parser::ast::AstStmt::Defer { expr, span } => crate::parser::ast::AstStmt::Defer {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            span: *span,
        },
        crate::parser::ast::AstStmt::Select {
            arms,
            default,
            span,
        } => crate::parser::ast::AstStmt::Select {
            arms: arms.clone(),
            default: default.clone(),
            span: *span,
        },
        crate::parser::ast::AstStmt::Yield { expr, span } => crate::parser::ast::AstStmt::Yield {
            expr: Box::new(substitute_macro_args(expr, params, args)),
            span: *span,
        },
    }
}

/// Walk an expression tree and expand all `MacroCall` nodes using macro definitions.
/// Keeps iterating until no more MacroCall nodes remain (handles nested macros).
pub(crate) fn expand_macros(ast: &mut AstModule) {
    /// The macros, and the constants a pattern written here may name.
    struct Sources<'a> {
        macros: &'a HashMap<String, &'a AstMacroDef>,
        consts: &'a HashSet<String>,
    }

    let constants = PatternConstants::of(ast);
    let by_name: HashMap<String, &AstMacroDef> = ast
        .macros
        .iter()
        .map(|m| (m.name.name.clone(), m))
        .collect();
    let written_in = |item: &str| Sources {
        macros: &by_name,
        consts: constants.seen_from(item),
    };

    fn expand_in_expr(expr: &mut AstExpr, macros: &Sources) {
        match expr {
            AstExpr::MacroCall { name, args, .. } => {
                if let Some(macro_def) = macros.macros.get(&name.name) {
                    if macro_def.params.len() != args.len() {
                        return; // Skip malformed macro calls
                    }
                    let expanded = substitute_macro_args(&macro_def.body, &macro_def.params, args);
                    *expr = expanded;
                    // Recurse to handle nested macros in the expanded result
                    expand_in_expr(expr, macros);
                }
            }
            _ => {
                // Recurse into all sub-expressions
                expand_in_expr_recurse(expr, macros);
            }
        }
    }

    fn expand_in_expr_recurse(expr: &mut AstExpr, macros: &Sources) {
        match expr {
            AstExpr::Ident(_)
            | AstExpr::IntLit { .. }
            | AstExpr::FloatLit { .. }
            | AstExpr::BoolLit { .. }
            | AstExpr::StringLit { .. } => {}
            AstExpr::BinOp { lhs, rhs, .. } => {
                expand_in_expr(lhs, macros);
                expand_in_expr(rhs, macros);
            }
            AstExpr::UnaryOp { expr: e, .. }
            | AstExpr::Cast { expr: e, .. }
            | AstExpr::Await { expr: e, .. }
            | AstExpr::Try { expr: e, .. } => {
                expand_in_expr(e, macros);
            }
            AstExpr::Call { args, .. } | AstExpr::Tuple { elements: args, .. } => {
                for a in args.iter_mut() {
                    expand_in_expr(a, macros);
                }
            }
            AstExpr::MethodCall { base, args, .. } => {
                expand_in_expr(base, macros);
                for a in args.iter_mut() {
                    expand_in_expr(a, macros);
                }
            }
            AstExpr::If {
                cond,
                then_block,
                else_block,
                ..
            } => {
                expand_in_expr(cond, macros);
                for s in then_block.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut then_block.tail {
                    expand_in_expr(t, macros);
                }
                if let Some(eb) = else_block {
                    for s in eb.stmts.iter_mut() {
                        expand_in_stmt(s, macros);
                    }
                    if let Some(t) = &mut eb.tail {
                        expand_in_expr(t, macros);
                    }
                }
            }
            AstExpr::Block(block) => {
                for s in block.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut block.tail {
                    expand_in_expr(t, macros);
                }
            }
            AstExpr::Index { base, indices, .. } => {
                expand_in_expr(base, macros);
                for i in indices.iter_mut() {
                    expand_in_expr(i, macros);
                }
            }
            AstExpr::StructLit { fields, spread, .. } => {
                for (_, f) in fields.iter_mut() {
                    expand_in_expr(f, macros);
                }
                if let Some(s) = spread {
                    expand_in_expr(s, macros);
                }
            }
            AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => {
                expand_in_expr(base, macros);
            }
            AstExpr::When {
                scrutinee, arms, ..
            } => {
                expand_in_expr(scrutinee, macros);
                compare_constants(arms, macros.consts);
                for arm in arms.iter_mut() {
                    if let Some(g) = &mut arm.guard {
                        expand_in_expr(g, macros);
                    }
                    expand_in_expr(&mut arm.body, macros);
                }
            }
            AstExpr::ArrayLit { elems, .. } => {
                for e in elems.iter_mut() {
                    expand_in_expr(e, macros);
                }
            }
            AstExpr::Lambda { body, .. } => {
                expand_in_expr(body, macros);
            }
            AstExpr::NullCoal {
                expr: e, default, ..
            } => {
                expand_in_expr(e, macros);
                expand_in_expr(default, macros);
            }
            AstExpr::MapLiteral { entries, .. } => {
                for (k, v) in entries.iter_mut() {
                    expand_in_expr(k, macros);
                    expand_in_expr(v, macros);
                }
            }
            AstExpr::Mask { body, .. } => {
                for s in body.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut body.tail {
                    expand_in_expr(t, macros);
                }
            }
            AstExpr::Handle { expr: e, arms, .. } => {
                expand_in_expr(e, macros);
                for arm in arms.iter_mut() {
                    expand_in_expr(&mut arm.body, macros);
                }
            }
            AstExpr::Ref { expr: e, .. }
            | AstExpr::RefMut { expr: e, .. }
            | AstExpr::Deref { expr: e, .. }
            | AstExpr::Move { expr: e, .. } => {
                expand_in_expr(e, macros);
            }
            AstExpr::Unsafe { body, .. } => {
                expand_in_expr(body, macros);
            }
            AstExpr::Splat { expr: e, .. } => {
                expand_in_expr(e, macros);
            }
            AstExpr::TryCatch {
                body, catch_body, ..
            } => {
                expand_in_expr(body, macros);
                expand_in_expr(catch_body, macros);
            }
            AstExpr::Raise { args, .. } => {
                for a in args.iter_mut() {
                    expand_in_expr(a, macros);
                }
            }
            AstExpr::MacroCall { .. } => {
                expand_in_expr(expr, macros);
            }
        }
    }

    fn expand_in_stmt(stmt: &mut crate::parser::ast::AstStmt, macros: &Sources) {
        match stmt {
            crate::parser::ast::AstStmt::Let { init, .. } => expand_in_expr(init, macros),
            crate::parser::ast::AstStmt::Expr(expr) => expand_in_expr(expr, macros),
            crate::parser::ast::AstStmt::While { cond, body, .. } => {
                expand_in_expr(cond, macros);
                for s in body.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut body.tail {
                    expand_in_expr(t, macros);
                }
            }
            crate::parser::ast::AstStmt::Loop { body, .. } => {
                for s in body.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut body.tail {
                    expand_in_expr(t, macros);
                }
            }
            crate::parser::ast::AstStmt::Break { .. }
            | crate::parser::ast::AstStmt::Continue { .. } => {}
            crate::parser::ast::AstStmt::ForRange {
                start, end, body, ..
            } => {
                expand_in_expr(start, macros);
                expand_in_expr(end, macros);
                for s in body.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut body.tail {
                    expand_in_expr(t, macros);
                }
            }
            crate::parser::ast::AstStmt::Assign { target, value, .. } => {
                expand_in_expr(target, macros);
                expand_in_expr(value, macros);
            }
            crate::parser::ast::AstStmt::LetTuple { init, .. } => expand_in_expr(init, macros),
            crate::parser::ast::AstStmt::Return { value, .. } => {
                if let Some(v) = value {
                    expand_in_expr(v, macros);
                }
            }
            crate::parser::ast::AstStmt::Spawn { body, group, .. } => {
                if let Some(g) = group {
                    expand_in_expr(g, macros);
                }
                for s in body.iter_mut() {
                    expand_in_stmt(s, macros);
                }
            }
            crate::parser::ast::AstStmt::ParFor {
                start, end, body, ..
            } => {
                expand_in_expr(start, macros);
                expand_in_expr(end, macros);
                for s in body.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut body.tail {
                    expand_in_expr(t, macros);
                }
            }
            crate::parser::ast::AstStmt::ForEach { iter, body, .. } => {
                expand_in_expr(iter, macros);
                for s in body.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut body.tail {
                    expand_in_expr(t, macros);
                }
            }
            crate::parser::ast::AstStmt::MaskStmt { body, .. } => {
                for s in body.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut body.tail {
                    expand_in_expr(t, macros);
                }
            }
            crate::parser::ast::AstStmt::HandleStmt { expr, arms, .. } => {
                expand_in_expr(expr, macros);
                for arm in arms.iter_mut() {
                    expand_in_expr(&mut arm.body, macros);
                }
            }
            crate::parser::ast::AstStmt::Defer { expr, .. } => expand_in_expr(expr, macros),
            crate::parser::ast::AstStmt::Select { arms, default, .. } => {
                for arm in arms.iter_mut() {
                    expand_in_expr(&mut arm.channel, macros);
                    for s in arm.body.stmts.iter_mut() {
                        expand_in_stmt(s, macros);
                    }
                    if let Some(t) = &mut arm.body.tail {
                        expand_in_expr(t, macros);
                    }
                }
                if let Some(d) = default {
                    for s in d.stmts.iter_mut() {
                        expand_in_stmt(s, macros);
                    }
                    if let Some(t) = &mut d.tail {
                        expand_in_expr(t, macros);
                    }
                }
            }
            crate::parser::ast::AstStmt::Yield { expr, .. } => expand_in_expr(expr, macros),
        }
    }

    // Expand in all function bodies
    for func in &mut ast.functions {
        let macros = &written_in(&func.name.name);
        for s in func.body.stmts.iter_mut() {
            expand_in_stmt(s, macros);
        }
        if let Some(t) = &mut func.body.tail {
            expand_in_expr(t, macros);
        }
    }
    // Expand in all const initializers
    for c in &mut ast.consts {
        expand_in_expr(&mut c.value, &written_in(&c.name.name));
    }
    // Expand in all trait method bodies (default implementations)
    for trait_def in &mut ast.traits {
        let macros = &written_in(&trait_def.name.name);
        for method in &mut trait_def.methods {
            if let Some(body) = &mut method.body {
                for s in body.stmts.iter_mut() {
                    expand_in_stmt(s, macros);
                }
                if let Some(t) = &mut body.tail {
                    expand_in_expr(t, macros);
                }
            }
        }
    }
    // Expand in all impl method bodies
    for impl_def in &mut ast.impls {
        let macros = &written_in(&impl_def.type_name);
        for method in &mut impl_def.methods {
            for s in method.body.stmts.iter_mut() {
                expand_in_stmt(s, macros);
            }
            if let Some(t) = &mut method.body.tail {
                expand_in_expr(t, macros);
            }
        }
    }
}

/// The file an item was declared in, by the prefix of its full name; `""`
/// for the program's own file.
fn file_of(full: &str) -> &str {
    // The item's own name may begin with `_`: `plib___helper`.
    full.rsplit_once("__")
        .map_or("", |(file, _)| file.trim_end_matches('_'))
}

/// The two parts of an item's full name. An item of the program's own file
/// has no file in its name: `("", "MyT")`.
pub(crate) fn file_and_item(full: &str) -> (&str, &str) {
    let file = file_of(full);
    match full.get(file.len() + 2..) {
        Some(item) if !file.is_empty() => (file, item),
        _ => (file, full),
    }
}

/// The names a pattern may write a constant by, for each file: its full name,
/// and its own name where the file brings it. A variant of a choice of the
/// same file comes before a constant of another.
struct PatternConstants {
    by_file: HashMap<String, HashSet<String>>,
}

impl PatternConstants {
    fn of(ast: &AstModule) -> Self {
        let items = ast
            .functions
            .iter()
            .map(|f| f.name.name.as_str())
            .chain(ast.consts.iter().map(|c| c.name.name.as_str()))
            .chain(ast.traits.iter().map(|t| t.name.name.as_str()))
            .chain(ast.impls.iter().map(|i| i.type_name.as_str()));
        let files: HashSet<&str> = items.map(file_of).chain([""]).collect();
        let seen = |file: &str| {
            let brings = ast.module_brings.get(file);
            let variants: HashSet<&str> = ast
                .enums
                .iter()
                .filter(|e| file_of(&e.name.name) == file)
                .flat_map(|e| e.variants.iter().map(|v| v.name.name.as_str()))
                .collect();
            let mut names = HashSet::new();
            for c in &ast.consts {
                let full = c.name.name.as_str();
                let Some((_, own)) = full.rsplit_once("__") else {
                    // The program's own file is never brought.
                    if brings.is_none() {
                        names.insert(full.to_string());
                    }
                    continue;
                };
                names.insert(full.to_string());
                // A brought file's patterns name them in full by now.
                if brings.is_none() && c.is_pub && !variants.contains(own) {
                    names.insert(own.to_string());
                }
            }
            names
        };
        Self {
            by_file: files.iter().map(|f| (f.to_string(), seen(f))).collect(),
        }
    }

    /// Those a pattern in the item named `item` may use.
    fn seen_from(&self, item: &str) -> &HashSet<String> {
        self.by_file
            .get(file_of(item))
            .unwrap_or_else(|| &self.by_file[""])
    }
}

/// A constant in a pattern is compared with: `LIMIT => a` is
/// `n @ _ if n == LIMIT => a`.
fn compare_constants(arms: &mut Vec<AstWhenArm>, consts: &HashSet<String>) {
    let constant = |p: &AstWhenPattern| match p {
        AstWhenPattern::EnumVariant {
            enum_name,
            variant_name,
            bindings,
        } if bindings.is_empty() && crate::parser::names_a_value(variant_name) => {
            let full = match enum_name.as_str() {
                "" => variant_name.clone(),
                module => format!("{module}__{variant_name}"),
            };
            consts.contains(&full)
        }
        _ => false,
    };
    fn mentions(p: &AstWhenPattern, constant: &dyn Fn(&AstWhenPattern) -> bool) -> bool {
        constant(p)
            || match p {
                AstWhenPattern::Tuple(ps) | AstWhenPattern::Or(ps) => {
                    ps.iter().any(|p| mentions(p, constant))
                }
                AstWhenPattern::Slice { prefix, .. } => {
                    prefix.iter().any(|p| mentions(p, constant))
                }
                AstWhenPattern::Struct { fields, .. } => {
                    fields.iter().any(|(_, p)| mentions(p, constant))
                }
                AstWhenPattern::Binding { pattern, .. } => mentions(pattern, constant),
                _ => false,
            }
    }
    /// Names each constant in `p`, and what the names must equal.
    fn take(
        p: &mut AstWhenPattern,
        at: Span,
        constant: &dyn Fn(&AstWhenPattern) -> bool,
        tests: &mut Vec<AstExpr>,
    ) {
        if !constant(p) {
            for part in pattern_parts_mut(p) {
                take(part, at, constant, tests);
            }
            return;
        }
        let ident = |name: &str| {
            AstExpr::Ident(Ident {
                name: name.to_string(),
                span: at,
            })
        };
        let name = format!("__constant_{}", tests.len());
        let named = AstWhenPattern::Binding {
            name: name.clone(),
            pattern: Box::new(AstWhenPattern::Wildcard),
            span: at,
        };
        let AstWhenPattern::EnumVariant {
            enum_name,
            variant_name,
            ..
        } = std::mem::replace(p, named)
        else {
            return;
        };
        let value = match enum_name.as_str() {
            "" => ident(&variant_name),
            module => AstExpr::FieldAccess {
                base: Box::new(ident(module)),
                field: variant_name,
                span: at,
            },
        };
        tests.push(AstExpr::BinOp {
            op: AstBinOp::CmpEq,
            lhs: Box::new(ident(&name)),
            rhs: Box::new(value),
            span: at,
        });
    }

    let mentioned = |p: &AstWhenPattern| mentions(p, &constant);
    if !arms
        .iter()
        .any(|a| mentioned(&a.pattern) || a.nested.iter().any(|(_, p)| mentioned(p)))
    {
        return;
    }
    let mut out = Vec::with_capacity(arms.len());
    for mut arm in std::mem::take(arms) {
        // What fits a constant is not known here.
        if arm.nested.iter().any(|(_, p)| mentioned(p)) {
            arm.nested.clear();
        }
        // Types are kept by span: what is written here has a place, not one.
        let at = Span::at(arm.pattern_span.start.0);
        for mut pattern in crate::parser::alternatives(&arm.pattern, &mentioned) {
            let mut tests = Vec::new();
            take(&mut pattern, at, &constant, &mut tests);
            let mut arm = AstWhenArm {
                pattern,
                ..arm.clone()
            };
            if !tests.is_empty() {
                arm.nested.clear();
                tests.extend(arm.guard.take().map(|g| *g));
                arm.guard = tests
                    .into_iter()
                    .reduce(|lhs, rhs| AstExpr::BinOp {
                        op: AstBinOp::And,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                        span: at,
                    })
                    .map(Box::new);
            }
            out.push(arm);
        }
    }
    *arms = out;
}

/// Flatten all inline `mod name { ... }` blocks into the parent module.
/// Each item is prefixed with `modname__` (same convention as `bring`).
/// Also resolves `bring` declarations that reference inline modules.
pub(crate) fn flatten_inline_modules(ast: &mut AstModule) {
    flatten_blocks(ast);
    name_impl_targets(ast);
    name_self(ast);
}

/// Takes the impls out of the block `m`, noting that they are from there.
fn impls_of(m: &mut AstModuleDef) -> Vec<crate::parser::ast::AstImplDef> {
    let mut impls = std::mem::take(&mut m.impls);
    for imp in &mut impls {
        imp.file = match imp.file.as_str() {
            "" => m.name.name.clone(),
            inner => format!("{}__{inner}", m.name.name),
        };
    }
    impls
}

/// Makes the items of the `mod` blocks in `ast` its own, as `block__item`, and
/// gives the names of the blocks, those in others too.
fn flatten_blocks(ast: &mut AstModule) -> Vec<String> {
    let blocks = blocks_in(&ast.modules, "");
    ast.private_items.extend(private_in_blocks(ast));
    // First, resolve `bring` declarations that reference inline modules.
    resolve_inline_module_bring(ast);

    // Process recursively: flatten nested modules.
    let mut all_modules = std::mem::take(&mut ast.modules);
    for m in &mut all_modules {
        flatten_inline_modules_for(m);
        // After flattening, merge the module's items into the parent.
        ast.enums.extend(std::mem::take(&mut m.enums));
        ast.structs.extend(std::mem::take(&mut m.structs));
        ast.functions.extend(std::mem::take(&mut m.functions));
        ast.models.extend(std::mem::take(&mut m.models));
        ast.consts.extend(std::mem::take(&mut m.consts));
        ast.type_aliases.extend(std::mem::take(&mut m.type_aliases));
        ast.traits.extend(std::mem::take(&mut m.traits));
        ast.impls.extend(impls_of(m));
        ast.effects.extend(std::mem::take(&mut m.effects));
        ast.extern_fns.extend(std::mem::take(&mut m.extern_fns));
        ast.macros.extend(std::mem::take(&mut m.macros));
    }
    for block in &blocks {
        ast.module_brings.entry(block.clone()).or_default();
    }
    name_inner_blocks(ast);
    blocks
}

/// Writes `outer.inner` for a `mod` block in another, or in a brought file, by
/// its full name.
fn name_inner_blocks(ast: &mut AstModule) {
    let inner_blocks: HashSet<String> = ast
        .module_brings
        .keys()
        .filter(|name| name.contains("__"))
        .cloned()
        .collect();
    if !inner_blocks.is_empty() {
        let names = Names {
            inner_blocks,
            ..Names::default()
        };
        rewrite_uses(ast, &names);
    }
}

/// `impl Box[T] { .. }` is for every `Box<T>`, and `impl Box[i64]` for one of
/// them: a name in the brackets that is no type is a parameter.
fn name_impl_targets(ast: &mut AstModule) {
    let types: HashSet<&str> = (ast.structs.iter().map(|s| s.name.name.as_str()))
        .chain(ast.enums.iter().map(|e| e.name.name.as_str()))
        .chain(ast.type_aliases.iter().map(|a| a.name.as_str()))
        .collect();
    let known = |name: &str| {
        let brought = |full: &&str| file_and_item(full).1 == name;
        let builtin = crate::lower::hints::BUILTIN_TYPES.contains(&name);
        builtin || types.contains(name) || types.iter().any(brought)
    };
    for imp in &mut ast.impls {
        if !imp.trait_name.is_empty() || imp.trait_args.is_empty() {
            continue;
        }
        let args = std::mem::take(&mut imp.trait_args);
        for arg in &args {
            if let AstType::Named(name, _) = arg {
                if !known(name) {
                    let variance = crate::parser::ast::Variance::Invariant;
                    let param = AstGenericParam::Type(name.clone(), Vec::new(), variance);
                    imp.generic_params.push(param);
                }
            }
        }
        imp.target_ty = Some(AstType::Generic {
            name: imp.type_name.clone(),
            args,
            span: imp.span,
        });
    }
}

/// `Self` in the methods of an impl is the type the impl is for. Of the
/// receiver's type it always was: `-> Self` and `Self { .. }` were refused.
fn name_self(ast: &mut AstModule) {
    for imp in &mut ast.impls {
        let target = imp
            .target_ty
            .clone()
            .unwrap_or_else(|| AstType::Named(imp.type_name.clone(), imp.span));
        let itself = HashMap::from([("Self".to_owned(), target)]);
        for method in &mut imp.methods {
            let params = method.params.iter_mut().filter(|p| p.name.name != "self");
            for ty in params.map(|p| &mut p.ty).chain([&mut method.return_ty]) {
                *ty = substitute_ast_type(ty, &itself, &HashMap::new());
            }
            replace_self_in_block(&mut method.body, &itself, &imp.type_name);
        }
    }
}

/// The names of `blocks` and of the blocks in them, after `within`.
fn blocks_in(blocks: &[AstModuleDef], within: &str) -> Vec<String> {
    blocks
        .iter()
        .flat_map(|m| {
            let name = format!("{within}{}", m.name.name);
            let mut names = blocks_in(&m.modules, &format!("{name}__"));
            names.push(name);
            names
        })
        .collect()
}

fn flatten_inline_modules_for(m: &mut AstModuleDef) {
    // Recurse into nested modules first.
    let mut sub_modules = std::mem::take(&mut m.modules);
    let blocks = blocks_in(&sub_modules, "");
    for sub in &mut sub_modules {
        flatten_inline_modules_for(sub);
        // Merge sub-module items into this module.
        m.enums.extend(std::mem::take(&mut sub.enums));
        m.structs.extend(std::mem::take(&mut sub.structs));
        m.functions.extend(std::mem::take(&mut sub.functions));
        m.models.extend(std::mem::take(&mut sub.models));
        m.consts.extend(std::mem::take(&mut sub.consts));
        m.type_aliases.extend(std::mem::take(&mut sub.type_aliases));
        m.traits.extend(std::mem::take(&mut sub.traits));
        m.impls.extend(impls_of(sub));
        m.effects.extend(std::mem::take(&mut sub.effects));
        m.extern_fns.extend(std::mem::take(&mut sub.extern_fns));
        m.macros.extend(std::mem::take(&mut sub.macros));
    }

    // Build a module-level AstModule from this module's items for mangling.
    let mut mod_ast = AstModule {
        source_lines: None,
        is_trial: false,
        carries_state: false,
        private_items: std::collections::HashSet::new(),
        name_uses: which_file::NameUses::default(),
        module_brings: std::collections::HashMap::new(),
        enums: std::mem::take(&mut m.enums),
        structs: std::mem::take(&mut m.structs),
        functions: std::mem::take(&mut m.functions),
        models: std::mem::take(&mut m.models),
        consts: std::mem::take(&mut m.consts),
        type_aliases: std::mem::take(&mut m.type_aliases),
        traits: std::mem::take(&mut m.traits),
        impls: std::mem::take(&mut m.impls),
        effects: std::mem::take(&mut m.effects),
        brings: vec![],
        extern_fns: std::mem::take(&mut m.extern_fns),
        modules: vec![],
        macros: std::mem::take(&mut m.macros),
        state_vars: vec![],
    };

    mangle_module_symbols(&mut mod_ast, &m.name.name, &blocks);

    // Move mangled items back.
    m.enums = mod_ast.enums;
    m.structs = mod_ast.structs;
    m.functions = mod_ast.functions;
    m.models = mod_ast.models;
    m.consts = mod_ast.consts;
    m.type_aliases = mod_ast.type_aliases;
    m.traits = mod_ast.traits;
    m.impls = mod_ast.impls;
    m.effects = mod_ast.effects;
    m.extern_fns = mod_ast.extern_fns;
    m.macros = mod_ast.macros;
    m.modules = sub_modules;
}

/// Resolve `bring` declarations that reference inline modules.
/// `bring math` → if `mod math { ... }` exists in the AST, flatten and merge it.
fn resolve_inline_module_bring(ast: &mut AstModule) {
    let brings = std::mem::take(&mut ast.brings);
    for bring in brings {
        let mod_name = match &bring.path {
            crate::parser::ast::BringPath::File(p) => {
                p.trim_end_matches(".iris").replace(['.', '-'], "_")
            }
            crate::parser::ast::BringPath::Stdlib(name) => name.replace(['.', '-'], "_"),
        };
        // Check if this bring references an inline module.
        if let Some(pos) = ast.modules.iter().position(|m| m.name.name == mod_name) {
            let mut found = ast.modules.remove(pos);
            // Names its items `math__item`, as for a brought file.
            flatten_inline_modules_for(&mut found);
            ast.functions.extend(found.functions);
            ast.structs.extend(found.structs);
            ast.enums.extend(found.enums);
            ast.consts.extend(found.consts);
            ast.type_aliases.extend(found.type_aliases);
            ast.traits.extend(found.traits);
            ast.impls.extend(found.impls);
            ast.models.extend(found.models);
            ast.effects.extend(found.effects);
            ast.extern_fns.extend(found.extern_fns);
            ast.macros.extend(found.macros);
        } else {
            // Not an inline module — put the bring back (handled elsewhere).
            ast.brings.push(bring);
        }
    }
}

impl Default for FileCompiler {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FileCompiler {
    fn drop(&mut self) {
        self.cache.flush();
    }
}
