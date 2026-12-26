//! The interactive prompt, `iris repl`.
//!
//! A [`ReplState`] holds the definitions entered so far, as text, and the
//! session's variables, as values. Each input is compiled as the body of a
//! function that takes the variables it mentions and gives them back, and runs
//! in the interpreter, so nothing entered before runs again: `val r =
//! random()` keeps its number, `push(xs, 2)` and `n = n + 1` last.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use crate::compiler::FileCompiler;
use crate::diagnostics::Diagnostic;
use crate::error::{Error, LowerError, ParseError};
use crate::interp::IrValue;
use crate::ir::module::IrModule;
use crate::ir::types::IrType;
use crate::parser::ast::{AstBlock, AstExpr, AstStmt};
use crate::parser::lexer::{Lexer, Span, Spanned, Token};
use crate::pass::derive_ops::{find_part, part_without_text};
use crate::CompiledInput;

/// What an input may run for: a few minutes, so that an endless loop ends and
/// the session goes on.
const MAX_STEPS: usize = 1_000_000_000;

/// What the names of the functions that inputs become start with.
const ENTRY: &str = "__eval_";

/// One definition: `def`, `record`, `impl`, `bring` and so on.
struct Item {
    /// What a later definition with the same key replaces.
    key: String,
    text: String,
}

/// A variable of the session.
struct Binding {
    name: String,
    mutable: bool,
    kept: Kept,
    /// `val x = 10`, as entered.
    text: String,
}

enum Kept {
    Value {
        value: IrValue,
        ty: IrType,
        /// The type as written in source.
        written: String,
        /// The program that made a value with functions in it, which later
        /// inputs may call.
        made_by: Option<Arc<IrModule>>,
    },
    /// The statement, entered again where the variable is used: it holds a
    /// borrow, or a type that this session cannot name.
    Statement(Arc<str>),
}

/// The input, parsed.
struct Input {
    /// Its statements' variables: name, whether `var`, and the statement.
    binds: Vec<(String, bool, Arc<str>)>,
    /// Where the expression that gives its value starts, if it has one.
    tail: Option<usize>,
    /// The expression is there for what it does: `println(x)`, or an `if`
    /// without `else`.
    acts: bool,
}

/// Builtins whose result only says that they are done.
const ACTIONS: [&str; 12] = [
    "print",
    "println",
    "eprint",
    "eprintln",
    "assert",
    "push",
    "list_push",
    "list_set",
    "map_set",
    "send",
    "sleep_ms",
    "seed",
];

/// What becomes of the input's last expression.
#[derive(Clone, Copy, PartialEq)]
enum Tail {
    /// It is the function's result, whatever its type.
    Result,
    /// Its text is the function's first result.
    Shown,
    /// It is given a name, so that an error in it is reported as usual.
    Named,
    /// It runs for what it does.
    Unused,
}

/// Persistent REPL session state.
pub struct ReplState {
    items: Vec<Item>,
    bindings: Vec<Binding>,
    /// `items` and `bindings` as text, for the callers that list them.
    item_texts: Vec<String>,
    binding_texts: Vec<String>,
    /// Variables whose value an input took, and that input.
    moved: Vec<(String, String)>,
    eval_counter: usize,
    next_closure: u32,
    /// What the last error's positions refer to.
    source: String,
    /// History of inputs for the `:history` command.
    history: Vec<String>,
    /// Elapsed time of the last evaluation.
    last_elapsed: Option<std::time::Duration>,
}

impl Default for ReplState {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplState {
    /// Creates an empty REPL session.
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            bindings: Vec::new(),
            item_texts: Vec::new(),
            binding_texts: Vec::new(),
            moved: Vec::new(),
            eval_counter: 0,
            next_closure: 0,
            source: String::new(),
            history: Vec::new(),
            last_elapsed: None,
        }
    }

    /// Clears all accumulated state, returning the session to its initial empty form.
    pub fn reset(&mut self) {
        let history = std::mem::take(&mut self.history);
        *self = Self {
            history,
            ..Self::new()
        };
    }

    /// Evaluates one line (or a multi-line block) of IRIS input.
    ///
    /// Returns what it printed, then its value (for an expression) or a short
    /// acknowledgement (for definitions, variables and commands). Under
    /// [`crate::interp::print_at_once`] what it prints goes to stdout instead.
    pub fn eval(&mut self, input: &str) -> Result<String, Error> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(String::new());
        }
        self.history.push(trimmed.to_owned());

        // REPL meta-commands start with `:`.
        if let Some(cmd) = trimmed.strip_prefix(':') {
            return Ok(self.run_command(cmd.trim()));
        }

        // Positions in an error count from the text as it was typed.
        let input = input.trim_end();
        let start = std::time::Instant::now();
        let result = self.eval_input(input);
        self.last_elapsed = Some(start.elapsed());
        result
    }

    /// Returns the list of active top-level definitions (for `:env`).
    pub fn top_level_defs(&self) -> &[String] {
        &self.item_texts
    }

    /// Returns the list of active context bindings (for `:env`).
    pub fn context_bindings(&self) -> &[String] {
        &self.binding_texts
    }

    /// Returns the elapsed time of the last evaluation.
    pub fn last_elapsed(&self) -> Option<std::time::Duration> {
        self.last_elapsed
    }

    /// The text that the positions in the last error refer to: the input,
    /// with what the session put around it after it.
    pub fn error_source(&self) -> &str {
        &self.source
    }

    fn eval_input(&mut self, input: &str) -> Result<String, Error> {
        self.source = input.to_owned();
        let tokens = Lexer::new(input).tokenize().map_err(Error::Parse)?;
        if let Some(span) = unopened_bracket(&tokens) {
            let shown = input.get(span.start.0 as usize..span.end.0 as usize);
            return Err(Error::Parse(ParseError::UnexpectedToken {
                expected: "a statement or an expression".into(),
                found: shown.unwrap_or_default().to_owned(),
                span,
            }));
        }
        if starts_item(&tokens) {
            self.define(input, &tokens)
        } else {
            self.run(input)
        }
    }

    // ------------------------------------------------------------------
    // Definitions
    // ------------------------------------------------------------------

    /// Adds the definitions in `input`; one that is there already is replaced.
    fn define(&mut self, input: &str, tokens: &[Spanned<Token>]) -> Result<String, Error> {
        let new = split_items(input, tokens);
        let keys: HashSet<&str> = new.iter().map(|item| item.key.as_str()).collect();
        let others: Vec<&Item> = self
            .items
            .iter()
            .filter(|item| !keys.contains(item.key.as_str()))
            .collect();
        let mut rest = String::new();
        for item in &others {
            rest.push_str(&item.text);
            rest.push('\n');
        }
        self.compile_text(input, vec![(input.len(), rest)], "")?;

        let mut names: Vec<String> = Vec::new();
        for item in new {
            if !names.contains(&item.key) {
                names.push(item.key.clone());
            }
            match self.items.iter_mut().find(|old| old.key == item.key) {
                Some(old) => old.text = item.text,
                None => self.items.push(item),
            }
        }
        // A value keeps the fields its type had when it was made.
        let mut stale = Vec::new();
        self.bindings.retain(|binding| {
            let uses = match &binding.kept {
                Kept::Value { ty, .. } => names_type(ty, &names),
                Kept::Statement(_) => false,
            };
            if uses {
                stale.push(binding.name.clone());
            }
            !uses
        });
        self.list_state();
        let loaded: Vec<&str> = names
            .iter()
            .filter_map(|name| name.strip_prefix("bring "))
            .collect();
        let mut said = if loaded.len() == names.len() {
            format!("loaded: {}", loaded.join(", "))
        } else {
            format!("defined: {}", names.join(", "))
        };
        if !stale.is_empty() {
            said.push_str(&format!(
                "\nremoved: {} (made with the earlier definition)",
                stale.join(", ")
            ));
        }
        Ok(said)
    }

    /// The definitions, as they stand after an input.
    fn items_text(&self) -> String {
        let mut text = String::new();
        for item in &self.items {
            text.push_str(&item.text);
            text.push('\n');
        }
        text
    }

    fn list_state(&mut self) {
        self.item_texts = self.items.iter().map(|item| item.text.clone()).collect();
        self.binding_texts = self
            .bindings
            .iter()
            .map(|binding| binding.text.clone())
            .collect();
    }

    // ------------------------------------------------------------------
    // Statements and expressions
    // ------------------------------------------------------------------

    /// Runs statements, keeping the variables they make, and gives the text of
    /// the expression they end with.
    fn run(&mut self, input: &str) -> Result<String, Error> {
        let parsed = self.parse(input)?;
        let used = self.used_by(input);

        // What the expression is decides how it is shown.
        let mut tail = Tail::Unused;
        let mut nameless = None;
        if parsed.tail.is_some() && !parsed.acts {
            match self.compile(input, &parsed, &used, Tail::Result, &[]) {
                Ok(probe) if is_unit(&probe.returns) => {}
                Ok(probe) if part_without_text(&probe.returns, &probe.module).is_some() => {
                    nameless = Some(crate::lower::hints::source_type(
                        &probe.returns,
                        &probe.generic_types,
                    ));
                }
                Ok(_) => tail = Tail::Shown,
                // A call may have no value to give.
                Err(error) => {
                    self.compile(input, &parsed, &used, Tail::Unused, &[])
                        .map_err(|_| self.clearest(input, &parsed, &used, error))?;
                }
            }
        }

        // Every variable the input makes or mentions comes back, but for those
        // whose value it takes.
        let mut returned: Vec<String> = Vec::new();
        for (name, _, _) in &parsed.binds {
            if !returned.contains(name) {
                returned.push(name.clone());
            }
        }
        for &i in &used {
            let binding = &self.bindings[i];
            if matches!(binding.kept, Kept::Value { .. }) && !returned.contains(&binding.name) {
                returned.push(binding.name.clone());
            }
        }
        let compiled = match self.compile(input, &parsed, &used, tail, &returned) {
            Ok(compiled) => compiled,
            Err(error) => {
                self.compile(input, &parsed, &used, tail, &[])
                    .map_err(|plain| self.clearest(input, &parsed, &used, plain))?;
                returned.retain(|name| {
                    let one = std::slice::from_ref(name);
                    self.compile(input, &parsed, &used, tail, one).is_ok()
                });
                self.compile(input, &parsed, &used, tail, &returned)
                    .map_err(|_| error)?
            }
        };

        self.next_closure = self.next_closure.max(closures_end(&compiled.module));
        let compiled = self.with_earlier_functions(compiled, &used);
        let (printed, values) = self.execute(&compiled.module, &used)?;
        let mut values = values.into_iter();
        let types = match &compiled.returns {
            IrType::Tuple(types) if usize::from(tail == Tail::Shown) + returned.len() > 1 => {
                types.clone()
            }
            one => vec![one.clone()],
        };
        let mut types = types.into_iter();
        let mut said = printed;
        if tail == Tail::Shown {
            types.next();
            if let Some(IrValue::Str(text)) = values.next() {
                said.push_str(&text);
            }
        } else if let Some(ty) = nameless {
            said.push_str(&format!("<{ty}>"));
        }

        let module = Arc::new(compiled.module);
        let mut kept: Vec<(String, Kept)> = Vec::new();
        for ((name, value), ty) in returned.iter().zip(values).zip(types) {
            let written = crate::lower::hints::source_type(&ty, &compiled.generic_types);
            if written.contains("__") || !self.can_be_named(&ty, &written) {
                continue;
            }
            let made_by = holds_functions(&ty, &module).then(|| module.clone());
            kept.push((
                name.clone(),
                Kept::Value {
                    value,
                    ty,
                    written,
                    made_by,
                },
            ));
        }
        self.keep(input, &parsed, &used, kept);
        if said.is_empty() && tail != Tail::Shown && !parsed.binds.is_empty() {
            let mut names: Vec<&str> = Vec::new();
            for (name, _, _) in &parsed.binds {
                if !names.contains(&name.as_str()) {
                    names.push(name);
                }
            }
            said = format!("defined: {}", names.join(", "));
        }
        Ok(said.trim_end_matches('\n').to_owned())
    }

    /// Takes the variables' new values into the session.
    fn keep(&mut self, input: &str, parsed: &Input, used: &[usize], mut kept: Vec<(String, Kept)>) {
        let mut take = |name: &str| {
            let at = kept.iter().position(|(n, _)| n == name)?;
            Some(kept.swap_remove(at).1)
        };
        // The last statement that makes a name is the one it means.
        let mut made: Vec<Binding> = Vec::new();
        for (name, mutable, statement) in &parsed.binds {
            made.retain(|binding| binding.name != *name);
            made.push(Binding {
                name: name.clone(),
                mutable: *mutable,
                kept: Kept::Statement(statement.clone()),
                text: statement.to_string(),
            });
        }
        for binding in &mut made {
            if let Some(value) = take(&binding.name) {
                binding.kept = value;
            }
        }
        let mut lost = Vec::new();
        for &i in used {
            let old = &mut self.bindings[i];
            if matches!(old.kept, Kept::Statement(_)) || made.iter().any(|b| b.name == old.name) {
                continue;
            }
            match take(&old.name) {
                Some(value) => old.kept = value,
                None => lost.push(old.name.clone()),
            }
        }
        self.bindings.retain(|old| {
            !lost.contains(&old.name) && !made.iter().any(|new| new.name == old.name)
        });
        self.moved
            .retain(|(name, _)| !made.iter().any(|new| new.name == *name));
        self.moved
            .extend(lost.into_iter().map(|name| (name, input.trim().to_owned())));
        self.bindings.extend(made);
        self.list_state();
    }

    /// Adds the functions that the variables' values refer to by name.
    fn with_earlier_functions(&self, mut compiled: CompiledInput, used: &[usize]) -> CompiledInput {
        let module = &mut compiled.module;
        for &i in used {
            let Kept::Value {
                made_by: Some(earlier),
                ..
            } = &self.bindings[i].kept
            else {
                continue;
            };
            for func in earlier.functions() {
                if !func.name.starts_with(ENTRY) && module.function_by_name(&func.name).is_none() {
                    let mut func = func.clone();
                    // Its positions are in another input's text.
                    func.span_table = Default::default();
                    let _ = module.add_function(func);
                }
            }
        }
        compiled
    }

    /// Runs the compiled input on its own stack: what it printed and returned.
    fn execute(
        &mut self,
        module: &IrModule,
        used: &[usize],
    ) -> Result<(String, Vec<IrValue>), Error> {
        let name = self.entry();
        self.eval_counter += 1;
        let func = module
            .function_by_name(&name)
            .cloned()
            .ok_or_else(|| internal("the input was not compiled"))?;
        let args: Vec<IrValue> = used
            .iter()
            .filter_map(|&i| match &self.bindings[i].kept {
                Kept::Value { value, .. } => Some(value.clone()),
                Kept::Statement(_) => None,
            })
            .collect();
        let options = crate::interp::InterpOptions {
            max_steps: MAX_STEPS,
            max_depth: crate::INTERP_DEFAULT_MAX_DEPTH,
        };
        let (result, printed) = crate::with_compiler_stack(module.source.clone(), || {
            crate::interp::eval_function_in_module_opts_capturing(module, &func, &args, options)
        });
        match result {
            Ok(mut values) => {
                if let [IrValue::Tuple(_)] = values.as_slice() {
                    if matches!(&func.return_ty, IrType::Tuple(_)) {
                        if let Some(IrValue::Tuple(parts)) = values.pop() {
                            values = parts;
                        }
                    }
                }
                Ok((printed, values))
            }
            Err(error) => {
                // What it printed before it failed is still its output.
                use std::io::Write;
                print!("{printed}");
                let _ = std::io::stdout().flush();
                Err(Error::Interp(error))
            }
        }
    }

    /// The name of the function that the next input becomes.
    fn entry(&self) -> String {
        format!("{ENTRY}{}", self.eval_counter)
    }

    /// The input's statements, found without knowing what its names mean.
    fn parse(&mut self, input: &str) -> Result<Input, Error> {
        let added = vec![
            (0, format!("def {}() {{\n", self.entry())),
            (input.len(), "}\n".to_owned()),
        ];
        let (_, ast) = FileCompiler::new().compile_input_to_ast(input, &added, &here());
        let ast = ast.map_err(|error| {
            // The rest of the function is not the user's.
            let after = crate::diagnostics::error_byte_offset(&error)
                .is_some_and(|byte| byte as usize >= input.len());
            if after {
                Error::Parse(ParseError::UnexpectedEof {
                    context: "the input".into(),
                })
            } else {
                error
            }
        })?;
        let Some(func) = ast.functions.first() else {
            return Err(internal("the input is not a function body"));
        };
        let start = |at: u32| (at as usize).min(input.len());
        let body: &AstBlock = &func.body;
        for stmt in &body.stmts {
            if let AstStmt::Return { span, .. } = stmt {
                let found = Diagnostic::error("there is no function here to return from")
                    .with_primary_span(span.start.0, span.end.0, None)
                    .with_help("an expression on its own shows its value");
                return Err(Error::Lower(LowerError::rich("E0103", found)));
            }
        }
        let tail = body.tail.as_ref().map(|e| start(e.span().start.0));
        let starts: Vec<usize> = body
            .stmts
            .iter()
            .map(|stmt| start(statement_start(stmt)))
            .chain([tail.unwrap_or(input.len())])
            .collect();
        let mut binds = Vec::new();
        for (i, stmt) in body.stmts.iter().enumerate() {
            let (names, mutable) = match stmt {
                AstStmt::Let { name, is_var, .. } => (vec![name], *is_var),
                AstStmt::LetTuple { names, is_var, .. } => (names.iter().collect(), *is_var),
                _ => continue,
            };
            // A pattern becomes several statements that start at one place.
            let from = starts[i];
            let to = starts[i + 1..]
                .iter()
                .copied()
                .find(|&next| next > from)
                .unwrap_or(input.len());
            let text: Arc<str> = input.get(from..to).unwrap_or(input).trim().into();
            for name in names {
                if name.name != "_" && !name.name.starts_with("__") {
                    binds.push((name.name.clone(), mutable, text.clone()));
                }
            }
        }
        let acts = match body.tail.as_deref() {
            Some(AstExpr::If { else_block, .. }) => else_block.is_none(),
            Some(AstExpr::Call { callee, .. }) => {
                ACTIONS.contains(&callee.name.as_str())
                    && !self.items.iter().any(|item| item.key == callee.name)
            }
            _ => false,
        };
        Ok(Input { binds, tail, acts })
    }

    /// The session's variables that `input` needs, in the order they were made.
    fn used_by(&self, input: &str) -> Vec<usize> {
        let mut used = vec![false; self.bindings.len()];
        let mut texts: Vec<Arc<str>> = vec![input.into()];
        while let Some(text) = texts.pop() {
            for (i, binding) in self.bindings.iter().enumerate() {
                if !used[i] && find_word(&text, &binding.name).is_some() {
                    used[i] = true;
                    if let Kept::Statement(statement) = &binding.kept {
                        texts.push(statement.clone());
                    }
                }
            }
        }
        (0..used.len()).filter(|&i| used[i]).collect()
    }

    /// Compiles the input as a function that returns its value's text, if
    /// `tail` says so, and the variables in `returned`.
    fn compile(
        &mut self,
        input: &str,
        parsed: &Input,
        used: &[usize],
        tail: Tail,
        returned: &[String],
    ) -> Result<CompiledInput, Error> {
        let mut params: Vec<String> = Vec::new();
        let mut before = String::new();
        for &i in used {
            let Binding {
                name,
                mutable,
                kept,
                ..
            } = &self.bindings[i];
            match kept {
                Kept::Value { written, .. } if *mutable => {
                    params.push(format!("__in_{name}: {written}"));
                    before.push_str(&format!("var {name} = __in_{name}\n"));
                }
                Kept::Value { written, .. } => params.push(format!("{name}: {written}")),
                Kept::Statement(statement) => {
                    before.push_str(statement);
                    before.push('\n');
                }
            }
        }
        let mut results: Vec<&str> = returned.iter().map(String::as_str).collect();
        let mut after = String::new();
        if parsed.tail.is_some() && tail == Tail::Unused {
            after.push_str(";\n");
        }
        let mut added = Vec::new();
        if let Some(at) = parsed.tail {
            match tail {
                Tail::Result | Tail::Unused => {}
                Tail::Named => added.push((at, "val __value =".to_owned())),
                Tail::Shown => {
                    added.push((at, "val __shown = to_str(".to_owned()));
                    after.push_str(")\n");
                    results.insert(0, "__shown");
                }
            }
        }
        match results.as_slice() {
            [] => {}
            [one] => after.push_str(one),
            many => after.push_str(&format!("({})", many.join(", "))),
        }
        after.push_str("\n}\n");
        after.push_str(&self.items_text());
        let returns = if tail == Tail::Result || !results.is_empty() {
            " -> Infer"
        } else {
            ""
        };
        let entry = self.entry();
        let head = format!("def {entry}({}){returns} {{\n{before}", params.join(", "));
        added.insert(0, (0, head));
        added.push((input.len(), after));
        self.compile_text(input, added, &entry)
    }

    fn compile_text(
        &mut self,
        input: &str,
        added: Vec<(usize, String)>,
        entry: &str,
    ) -> Result<CompiledInput, Error> {
        let mut compiler = FileCompiler::new();
        compiler.enable_source_map();
        let (text, ast) = compiler.compile_input_to_ast(input, &added, &here());
        self.source = text;
        crate::compile_input(&mut ast?, entry, self.next_closure)
    }

    /// The best account of why the input does not compile: `error` may only
    /// say that a type is not known.
    fn clearest(&mut self, input: &str, parsed: &Input, used: &[usize], error: Error) -> Error {
        if let Some((name, by)) = self
            .moved
            .iter()
            .find(|(name, _)| find_word(input, name).is_some())
        {
            let at = find_word(input, name).unwrap_or_default() as u32;
            let found = Diagnostic::error(format!("use of moved value `{name}`"))
                .with_primary_span(
                    at,
                    at + name.len() as u32,
                    Some("it has no value now".into()),
                )
                .with_note(format!("an earlier input took its value: `{by}`"))
                .with_help("`.clone()` gives a copy and leaves the variable as it is");
            self.source = input.to_owned();
            return Error::Lower(LowerError::rich("E0382", found));
        }
        if parsed.tail.is_none() {
            return error;
        }
        match self.compile(input, parsed, used, Tail::Named, &[]) {
            Err(named) => named,
            Ok(_) => error,
        }
    }

    /// Whether a parameter written with type `written` has type `ty`: a type of
    /// a brought file may be private, or hidden behind another of its name.
    fn can_be_named(&mut self, ty: &IrType, written: &str) -> bool {
        let brought = find_part(ty, &IrModule::new(""), &mut HashSet::new(), &|part| {
            matches!(part, IrType::Struct { name, .. } | IrType::Enum { name, .. }
                | IrType::TraitObject { name, .. } if name.contains("__"))
        });
        if brought.is_none() {
            return true;
        }
        let entry = self.entry();
        let text = format!("def {entry}(it: {written}) {{}}\n{}", self.items_text());
        let source = std::mem::take(&mut self.source);
        let same = self
            .compile_text("", vec![(0, text)], &entry)
            .is_ok_and(|c| {
                c.module
                    .function_by_name(&entry)
                    .is_some_and(|func| func.params.first().is_some_and(|p| p.ty == *ty))
            });
        self.source = source;
        same
    }

    // ------------------------------------------------------------------
    // REPL meta-command dispatch
    // ------------------------------------------------------------------

    fn run_command(&mut self, cmd: &str) -> String {
        let (name, arg) = cmd
            .split_once(' ')
            .map(|(n, a)| (n, a.trim()))
            .unwrap_or((cmd, ""));

        match name {
            "help" | "h" => concat!(
                "IRIS REPL commands:\n",
                "  :help, :h      — show this message\n",
                "  :env           — list the session's definitions and variables\n",
                "  :type <expr>   — show the type of an expression, without running it\n",
                "  :bring <mod>   — load a module, as `bring std.math` or `bring \"file.iris\"` does\n",
                "  :time          — show elapsed time of the last evaluation\n",
                "  :history       — show input history for this session\n",
                "  :clear         — clear the terminal screen\n",
                "  :ir <expr>     — show the compiled IR for an expression\n",
                "  :reset         — clear all session state\n",
                "  :quit, :q      — exit the REPL",
            )
            .to_owned(),

            "env" | "e" => self.describe(),

            "type" | "t" => {
                if arg.is_empty() {
                    return "usage: :type <expr>".to_owned();
                }
                match self.probe(arg) {
                    Ok(c) => format!(
                        ": {}",
                        crate::lower::hints::source_type(&c.returns, &c.generic_types)
                    ),
                    Err(e) => self.error_text(&e),
                }
            }

            "bring" | "b" => {
                if arg.is_empty() {
                    return "usage: :bring <module>".to_owned();
                }
                // `math` is short for `std.math`.
                let module = if arg.starts_with("std.") || arg.starts_with('"') {
                    arg.to_owned()
                } else {
                    format!("std.{arg}")
                };
                match self.eval_input(&format!("bring {module}")) {
                    Ok(said) => said,
                    Err(e) => self.error_text(&e),
                }
            }

            "time" => match self.last_elapsed {
                Some(d) => format!("last evaluation took {:.3}ms", d.as_secs_f64() * 1000.0),
                None => "no evaluation has been performed yet".to_owned(),
            },

            "history" => {
                let mut out = String::new();
                for (i, h) in self.history.iter().enumerate() {
                    let first_line = h.lines().next().unwrap_or(h);
                    out.push_str(&format!("  [{}] {}\n", i + 1, first_line));
                }
                out.trim_end().to_owned()
            }

            // The ANSI clear screen sequence.
            "clear" => "\x1b[2J\x1b[H".to_owned(),

            "ir" => {
                if arg.is_empty() {
                    return "usage: :ir <expr>".to_owned();
                }
                let compiled = match self.probe(arg) {
                    Ok(compiled) => compiled,
                    Err(e) => return self.error_text(&e),
                };
                let mut only = IrModule::new("repl");
                if let Some(func) = compiled.module.function_by_name(&self.entry()) {
                    let _ = only.add_function(func.clone());
                }
                match crate::codegen::printer::emit_ir_text(&only) {
                    Ok(ir) => ir.trim_end().to_owned(),
                    Err(e) => format!("error: {e}"),
                }
            }

            "reset" => {
                self.reset();
                "session cleared".to_owned()
            }

            "quit" | "exit" | "q" => {
                std::process::exit(0);
            }

            _ => format!(
                "unknown command: :{} — try :help for available commands",
                name
            ),
        }
    }

    /// `input` compiled with its last expression as the result, not run.
    fn probe(&mut self, input: &str) -> Result<CompiledInput, Error> {
        let parsed = self.parse(input)?;
        let used = self.used_by(input);
        self.compile(input, &parsed, &used, Tail::Result, &[])
            .map_err(|error| self.clearest(input, &parsed, &used, error))
    }

    fn error_text(&self, error: &Error) -> String {
        crate::diagnostics::render_error(&self.source, error)
            .trim_end()
            .to_owned()
    }

    /// The definitions, and each variable with its type and value.
    fn describe(&mut self) -> String {
        if self.items.is_empty() && self.bindings.is_empty() {
            return "(empty session)".to_owned();
        }
        let mut out = String::new();
        if !self.items.is_empty() {
            out.push_str("  Definitions:\n");
            for item in &self.items {
                let first = item.text.lines().next().unwrap_or(&item.text);
                out.push_str(&format!("    {first}\n"));
            }
        }
        if !self.bindings.is_empty() {
            out.push_str("  Variables:\n");
        }
        for i in 0..self.bindings.len() {
            let Binding {
                name,
                mutable,
                kept,
                text,
            } = &self.bindings[i];
            let Kept::Value { written, .. } = kept else {
                out.push_str(&format!("    {text}\n"));
                continue;
            };
            let word = if *mutable { "var" } else { "val" };
            let line = format!("    {word} {name}: {written}");
            let name = name.clone();
            let text = Input {
                binds: Vec::new(),
                tail: Some(0),
                acts: false,
            };
            let value = self
                .compile(&name, &text, &[i], Tail::Shown, &[])
                .map(|compiled| self.with_earlier_functions(compiled, &[i]))
                .and_then(|compiled| self.execute(&compiled.module, &[i]));
            match value.as_ref().map(|(_, values)| values.as_slice()) {
                Ok([IrValue::Str(value)]) => out.push_str(&format!("{line} = {value}\n")),
                _ => out.push_str(&format!("{line}\n")),
            }
        }
        out.trim_end().to_owned()
    }
}

/// Whether what has been typed so far goes on in the next line: a bracket is
/// open, or it ends where an expression has to follow.
pub fn wants_more(text: &str) -> bool {
    let Ok(tokens) = Lexer::new(text).tokenize() else {
        return false;
    };
    let mut open = 0i64;
    let mut last = None;
    for token in &tokens {
        match token.node {
            Token::LParen | Token::LBrace | Token::LBracket => open += 1,
            Token::RParen | Token::RBrace | Token::RBracket => open -= 1,
            Token::Eof => continue,
            _ => {}
        }
        last = Some(&token.node);
    }
    open > 0
        || open == 0
            && matches!(
                last,
                Some(
                    Token::Eq
                        | Token::Comma
                        | Token::Plus
                        | Token::Minus
                        | Token::Star
                        | Token::Slash
                        | Token::Dot
                        | Token::Arrow
                )
            )
}

/// Files are brought from the current directory.
fn here() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn internal(message: &str) -> Error {
    Error::Lower(LowerError::Unsupported {
        detail: message.to_owned(),
        span: Span::at(0),
    })
}

fn is_unit(ty: &IrType) -> bool {
    matches!(ty, IrType::Struct { name, fields } if fields.is_empty() && (name == "unit" || name.is_empty()))
        || matches!(ty, IrType::Tuple(parts) if parts.is_empty())
}

/// Whether a value of `ty` may refer to a function of its program by name.
fn holds_functions(ty: &IrType, module: &IrModule) -> bool {
    find_part(ty, module, &mut HashSet::new(), &|part| {
        matches!(
            part,
            IrType::Fn { .. }
                | IrType::TraitObject { .. }
                | IrType::Chan(_)
                | IrType::Task(_)
                | IrType::Atomic(_)
                | IrType::Mutex(_)
                | IrType::WeakRef(_)
        )
    })
    .is_some()
}

/// Whether `ty` is made with one of the types in `names`.
fn names_type(ty: &IrType, names: &[String]) -> bool {
    let named = |full: &str| {
        names.iter().any(|name| {
            full == name
                || full
                    .strip_prefix(name.as_str())
                    .is_some_and(|rest| rest.starts_with("__"))
                || full.contains(&format!("__{name}"))
        })
    };
    match ty {
        IrType::Struct { name, fields } => {
            named(name) || fields.iter().any(|(_, ty)| names_type(ty, names))
        }
        IrType::Enum { name, .. } | IrType::TraitObject { name, .. } => named(name),
        IrType::Tuple(parts) => parts.iter().any(|ty| names_type(ty, names)),
        IrType::Fn { params, ret } => {
            names_type(ret, names) || params.iter().any(|ty| names_type(ty, names))
        }
        IrType::Map(a, b) | IrType::ResultType(a, b) => {
            names_type(a, names) || names_type(b, names)
        }
        IrType::Array { elem: inner, .. }
        | IrType::Option(inner)
        | IrType::List(inner)
        | IrType::Chan(inner)
        | IrType::Task(inner)
        | IrType::Atomic(inner)
        | IrType::Mutex(inner)
        | IrType::WeakRef(inner)
        | IrType::Sparse(inner)
        | IrType::Grad(inner)
        | IrType::MutRef(inner) => names_type(inner, names),
        _ => false,
    }
}

/// The first number that no closure of `module` has.
fn closures_end(module: &IrModule) -> u32 {
    module
        .functions()
        .iter()
        .filter_map(|func| {
            let digits: String = func
                .name
                .rsplit_once("__lambda_")?
                .1
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse::<u32>().ok()
        })
        .max()
        .map_or(0, |last| last + 1)
}

/// Where `name` stands as a word of `text`.
fn find_word(text: &str, name: &str) -> Option<usize> {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name)
        .map(|(at, _)| at)
        .find(|&at| !text[..at].ends_with(part) && !text[at + name.len()..].starts_with(part))
}

/// The first closing bracket that nothing opened.
fn unopened_bracket(tokens: &[Spanned<Token>]) -> Option<Span> {
    let mut open = 0i64;
    for token in tokens {
        match token.node {
            Token::LParen | Token::LBrace | Token::LBracket => open += 1,
            Token::RParen | Token::RBrace | Token::RBracket => open -= 1,
            _ => {}
        }
        if open < 0 {
            return Some(token.span);
        }
    }
    None
}

fn statement_start(stmt: &AstStmt) -> u32 {
    match stmt {
        AstStmt::Let { span, .. }
        | AstStmt::LetTuple { span, .. }
        | AstStmt::While { span, .. }
        | AstStmt::Loop { span, .. }
        | AstStmt::Break { span, .. }
        | AstStmt::Continue { span, .. }
        | AstStmt::ForRange { span, .. }
        | AstStmt::Assign { span, .. }
        | AstStmt::Return { span, .. }
        | AstStmt::Spawn { span, .. }
        | AstStmt::ParFor { span, .. }
        | AstStmt::ForEach { span, .. }
        | AstStmt::MaskStmt { span, .. }
        | AstStmt::HandleStmt { span, .. }
        | AstStmt::Defer { span, .. }
        | AstStmt::Select { span, .. }
        | AstStmt::Yield { span, .. } => span.start.0,
        AstStmt::Expr(expr) => expr.span().start.0,
    }
}

/// Whether a definition starts with `token`, or a word that goes before one.
fn begins_item(tokens: &[Spanned<Token>], at: usize) -> bool {
    let next = tokens.get(at + 1).map(|token| &token.node);
    match &tokens[at].node {
        Token::Def
        | Token::DefMacro
        | Token::Record
        | Token::Choice
        | Token::Model
        | Token::Const
        | Token::Type
        | Token::Trait
        | Token::Impl
        | Token::Effect
        | Token::Bring
        | Token::Extern
        | Token::Pub
        | Token::At
        | Token::Mod
        | Token::DocComment(_) => true,
        Token::Async => matches!(next, Some(Token::Def)),
        Token::Ident(word) => word == "copy" && matches!(next, Some(Token::Record)),
        _ => false,
    }
}

fn starts_item(tokens: &[Spanned<Token>]) -> bool {
    // Definitions in other languages, which the parser knows how to answer.
    const FOREIGN: [&str; 9] = [
        "import",
        "struct",
        "enum",
        "class",
        "interface",
        "fn",
        "func",
        "function",
        "use",
    ];
    let foreign = match tokens {
        [first, second, ..] => {
            matches!(&first.node, Token::Ident(word) if FOREIGN.contains(&word.as_str()))
                && matches!(second.node, Token::Ident(_))
                && !second.newline_before
        }
        _ => false,
    };
    foreign || !tokens.is_empty() && begins_item(tokens, 0)
}

/// The definitions of `input`, one by one, so that each can be replaced later.
fn split_items(input: &str, tokens: &[Spanned<Token>]) -> Vec<Item> {
    let mut starts = Vec::new();
    let mut open = 0;
    // `pub`, `@test` and doc comments belong to what follows them.
    let mut leading = false;
    for (i, token) in tokens.iter().enumerate() {
        let begins = open == 0 && (i == 0 || token.newline_before) && begins_item(tokens, i);
        if begins && !leading {
            starts.push(i);
        }
        if begins || leading {
            leading = matches!(
                token.node,
                Token::DocComment(_) | Token::At | Token::Pub | Token::Async
            ) || leading && !begins_item(tokens, i);
        }
        match token.node {
            Token::LParen | Token::LBrace | Token::LBracket => open += 1,
            Token::RParen | Token::RBrace | Token::RBracket => open -= 1,
            _ => {}
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &first)| {
            let last = starts.get(n + 1).copied().unwrap_or(tokens.len());
            let from = tokens[first].span.start.0 as usize;
            let to = tokens
                .get(last)
                .map_or(input.len(), |next| next.span.start.0 as usize);
            Item {
                key: item_key(input, &tokens[first..last]),
                text: input.get(from..to).unwrap_or(input).trim_end().to_owned(),
            }
        })
        .collect()
}

/// What a definition defines: its name, `impl Shape for Square`, or `bring
/// std.math`.
fn item_key(input: &str, tokens: &[Spanned<Token>]) -> String {
    let words = |from: usize, to: usize| {
        let mut key = String::new();
        for token in &tokens[from..to] {
            let (start, end) = (token.span.start.0 as usize, token.span.end.0 as usize);
            let word = input.get(start..end).unwrap_or_default();
            let part = |c: char| c.is_alphanumeric() || c == '_' || c == '"';
            if key.ends_with(part) && word.starts_with(part) {
                key.push(' ');
            }
            key.push_str(word);
        }
        key
    };
    for (i, token) in tokens.iter().enumerate() {
        match token.node {
            Token::Impl => {
                let end = tokens[i..]
                    .iter()
                    .position(|token| matches!(token.node, Token::LBrace))
                    .map_or(tokens.len(), |brace| i + brace);
                return words(i, end);
            }
            Token::Bring => {
                let end = tokens
                    .iter()
                    .position(|token| matches!(token.node, Token::Eof | Token::Semi))
                    .unwrap_or(tokens.len());
                return words(i, end);
            }
            Token::Def
            | Token::DefMacro
            | Token::Record
            | Token::Choice
            | Token::Model
            | Token::Type
            | Token::Trait
            | Token::Effect
            | Token::Mod => {
                return words((i + 1).min(tokens.len()), (i + 2).min(tokens.len()));
            }
            Token::Const if !matches!(tokens.get(i + 1).map(|t| &t.node), Some(Token::Def)) => {
                return words((i + 1).min(tokens.len()), (i + 2).min(tokens.len()));
            }
            _ => {}
        }
    }
    words(0, tokens.len().min(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repl() -> ReplState {
        ReplState::new()
    }

    #[test]
    fn eval_integer_literal() {
        let mut r = repl();
        assert_eq!(r.eval("42").unwrap(), "42");
    }

    #[test]
    fn eval_float_literal() {
        let mut r = repl();
        assert_eq!(r.eval("3.14").unwrap(), "3.14");
    }

    #[test]
    fn eval_bool_literal() {
        let mut r = repl();
        assert_eq!(r.eval("true").unwrap(), "true");
        assert_eq!(r.eval("false").unwrap(), "false");
    }

    #[test]
    fn eval_arithmetic() {
        let mut r = repl();
        assert_eq!(r.eval("2 + 3").unwrap(), "5");
        assert_eq!(r.eval("10 - 4").unwrap(), "6");
        assert_eq!(r.eval("3 * 7").unwrap(), "21");
    }

    #[test]
    fn add_context_val() {
        let mut r = repl();
        assert!(r.eval("val x = 10").is_ok());
        // x should now be in scope
        assert_eq!(r.eval("x + 1").unwrap(), "11");
    }

    #[test]
    fn add_context_var() {
        let mut r = repl();
        assert!(r.eval("var y = 5").is_ok());
        assert_eq!(r.eval("y * 2").unwrap(), "10");
    }

    #[test]
    fn add_top_level_def() {
        let mut r = repl();
        r.eval("def double(x: i64) -> i64 { x * 2 }").unwrap();
        assert_eq!(r.eval("double(7)").unwrap(), "14");
    }

    #[test]
    fn add_invalid_def_rolls_back() {
        let mut r = repl();
        // This def references an undefined function — should fail.
        let result = r.eval("def bad() -> i64 { totally_undefined_fn() }");
        assert!(result.is_err());
        // Top-level should be empty after rollback.
        assert!(r.top_level_defs().is_empty());
    }

    #[test]
    fn add_invalid_context_rolls_back() {
        let mut r = repl();
        let result = r.eval("val z = totally_undefined_fn()");
        assert!(result.is_err());
        assert!(r.context_bindings().is_empty());
    }

    #[test]
    fn command_help() {
        let mut r = repl();
        let out = r.eval(":help").unwrap();
        assert!(out.contains(":help"));
        assert!(out.contains(":quit"));
    }

    #[test]
    fn command_env_empty() {
        let mut r = repl();
        let out = r.eval(":env").unwrap();
        assert_eq!(out, "(empty session)");
    }

    #[test]
    fn command_env_with_state() {
        let mut r = repl();
        r.eval("val a = 1").unwrap();
        let out = r.eval(":env").unwrap();
        assert!(out.contains("a"));
    }

    #[test]
    fn command_reset() {
        let mut r = repl();
        r.eval("val x = 99").unwrap();
        r.eval(":reset").unwrap();
        assert!(r.context_bindings().is_empty());
        assert!(r.top_level_defs().is_empty());
    }

    #[test]
    fn command_type_integer() {
        let mut r = repl();
        let out = r.eval(":type 42").unwrap();
        assert_eq!(out, ": i64");
    }

    #[test]
    fn command_type_integer_expr() {
        let mut r = repl();
        let out = r.eval(":type 10 + 5").unwrap();
        assert_eq!(out, ": i64");
    }

    #[test]
    fn command_history() {
        let mut r = repl();
        r.eval("1 + 1").unwrap();
        r.eval("2 + 2").unwrap();
        let out = r.eval(":history").unwrap();
        assert!(out.contains("1 + 1"));
        assert!(out.contains("2 + 2"));
    }

    #[test]
    fn bring_std_math() {
        let mut r = repl();
        // :bring should load stdlib and make its functions available
        let out = r.eval(":bring std.math").unwrap();
        assert!(out.contains("std.math"), "expected 'std.math' in: {}", out);
        // After bring, stdlib functions must be callable
        let result = r.eval("gcd(12, 8)");
        assert!(
            result.is_ok(),
            "gcd unavailable after :bring std.math: {:?}",
            result
        );
    }

    #[test]
    fn bring_short_form() {
        let mut r = repl();
        // `:bring math` should auto-prefix to `std.math`
        let out = r.eval(":bring math").unwrap();
        assert!(out.contains("std.math"), "expected 'std.math' in: {}", out);
    }

    #[test]
    fn elapsed_time_set_after_eval() {
        let mut r = repl();
        assert!(r.last_elapsed().is_none());
        r.eval("1 + 1").unwrap();
        assert!(r.last_elapsed().is_some());
    }

    #[test]
    fn empty_input_returns_empty() {
        let mut r = repl();
        assert_eq!(r.eval("").unwrap(), "");
        assert_eq!(r.eval("   ").unwrap(), "");
    }

    #[test]
    fn multiline_def_via_eval() {
        let mut r = repl();
        r.eval("def add(a: i64, b: i64) -> i64 {\n    a + b\n}")
            .unwrap();
        assert_eq!(r.eval("add(3, 4)").unwrap(), "7");
    }
}
