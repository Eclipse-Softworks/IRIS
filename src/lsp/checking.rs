//! Checking a document beside answering what the editor asks.
//!
//! A check compiles the whole program, which takes part of a second where it brings `std.ui`. The
//! server used to check every version of a text before it answered, so after ten quick letters the
//! list of suggestions came many seconds late. Now a check is a job that needs nothing of the
//! server, runs on a thread of its own, and is only started for the newest text.

use super::*;

/// A text to check.
pub(super) struct Job {
    pub uri: String,
    pub source: String,
    pub hash: u64,
    pub path: Option<std::path::PathBuf>,
    pub max_diagnostics: usize,
}

/// What a check found.
pub(super) struct Checked {
    pub uri: String,
    pub source: String,
    pub hash: u64,
    pub diagnostics: Vec<LspDiagnostic>,
    /// `None` where the check ended before the types were known, as after a syntax error.
    pub findings: Option<SharedFindings>,
}

impl Job {
    pub(super) fn run(self) -> Checked {
        let found = crate::examine(&self.source, self.path.as_deref());
        let diagnostics = self.diagnostics(&found);
        Checked {
            findings: found.typed.then(|| SharedFindings::new(found.findings)),
            uri: self.uri,
            source: self.source,
            hash: self.hash,
            diagnostics,
        }
    }

    fn diagnostics(&self, found: &crate::Examined) -> Vec<LspDiagnostic> {
        let source = &self.source;
        let mut diags = Vec::new();
        // Every diagnostic the compiler reports: all parse errors, an error
        // per function that fails to lower, each with its full span, notes,
        // related locations and fixes.
        if let Some(e) = &found.error {
            let main = self.path.as_ref().map(|p| p.display().to_string());
            for d in crate::diagnostics::error_to_diagnostics(e) {
                match main
                    .as_deref()
                    .and_then(|m| crate::diagnostics::localize(&d, m))
                {
                    Some((path, text, local)) => {
                        diags.push(brought_file_diagnostic(source, &path, &text, &local))
                    }
                    None => diags.push(lsp_diagnostic_from(source, &d)),
                }
            }
        }

        // Collect dead-variable warnings directly from the single-file AST.
        // This works even when bring resolution fails (warnings are per-file).
        if let Some(ast) = parse_source(source) {
            for w in crate::pass::find_source_warnings(&ast) {
                let (line, character, end_line, end_character) = if let Some(sp) = w.span {
                    let (l, c) = byte_to_line_col(source, sp.start.0);
                    let (el, ec) = byte_to_line_col(source, sp.end.0);
                    (
                        l.saturating_sub(1),
                        c.saturating_sub(1),
                        el.saturating_sub(1),
                        ec.saturating_sub(1).max(c),
                    )
                } else {
                    (0u32, 0u32, 0u32, 1u32)
                };
                let (severity, code) = source_warning_metadata(&w.message);
                diags.push(LspDiagnostic {
                    line,
                    character,
                    end_line,
                    end_character,
                    message: w.message,
                    severity,
                    code: Some(code.to_owned()),
                    fixes: Vec::new(),
                    related: Vec::new(),
                });
            }

            for warning in crate::pass::binding_checker::copied_writes(&ast) {
                diags.push(lsp_diagnostic_from(source, &warning));
            }
            // Those about a file that this one brings are shown there.
            let here = |w: &&crate::diagnostics::Diagnostic| {
                w.spans.iter().all(|s| s.end as usize <= source.len())
            };
            for warning in found.findings.warnings.iter().filter(here) {
                diags.push(lsp_diagnostic_from(source, warning));
            }

            // ── Best-practice diagnostics ──

            // BP001: Long function body (> 50 lines) — information hint
            for func in &ast.functions {
                let func_start = byte_to_line_col(source, func.span.start.0).0;
                let func_end = byte_to_line_col(source, func.span.end.0).0;
                let func_lines = func_end.saturating_sub(func_start);
                if func_lines > 50 {
                    let (line, character) = byte_to_lsp_pos(source, func.name.span.start.0);
                    diags.push(LspDiagnostic {
                        line,
                        character,
                        end_line: line,
                        end_character: character + func.name.name.len() as u32,
                        message: format!(
                            "Function '{}' is {} lines long. Consider splitting into smaller functions.",
                            func.name.name, func_lines
                        ),
                        severity: 4, // Hint
                        code: Some("BP001".to_owned()),
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                }
            }

            // BP002: Missing doc comment on pub functions — hint
            let source_lines: Vec<&str> = source.lines().collect();
            for func in &ast.functions {
                if func.is_pub {
                    let (func_line, _) = byte_to_lsp_pos(source, func.span.start.0);
                    let has_doc = if func_line > 0 {
                        let prev_line = source_lines.get((func_line - 1) as usize).unwrap_or(&"");
                        prev_line.trim().starts_with("//")
                    } else {
                        false
                    };
                    if !has_doc {
                        diags.push(LspDiagnostic {
                            line: func_line,
                            character: 0,
                            end_line: func_line,
                            end_character: 3,
                            message: format!(
                                "Public function '{}' is missing a doc comment. Add a // comment above.",
                                func.name.name
                            ),
                            severity: 4, // Hint
                            code: Some("BP002".to_owned()),
                            fixes: Vec::new(),
                            related: Vec::new(),
                        });
                    }
                }
            }

            // BP003: Function with many parameters (> 5) — hint
            for func in &ast.functions {
                if func.params.len() > 5 {
                    let (line, character) = byte_to_lsp_pos(source, func.name.span.start.0);
                    diags.push(LspDiagnostic {
                        line,
                        character,
                        end_line: line,
                        end_character: character + func.name.name.len() as u32,
                        message: format!(
                            "Function '{}' has {} parameters. Consider using a record type.",
                            func.name.name,
                            func.params.len()
                        ),
                        severity: 4,
                        code: Some("BP003".to_owned()),
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                }
            }

            // BP004: Non-snake_case function/variable naming convention — hint
            for func in &ast.functions {
                if !is_snake_case(&func.name.name) && func.name.name != "main" {
                    let (line, character) = byte_to_lsp_pos(source, func.name.span.start.0);
                    diags.push(LspDiagnostic {
                        line,
                        character,
                        end_line: line,
                        end_character: character + func.name.name.len() as u32,
                        message: format!(
                            "Function '{}' should use snake_case naming convention.",
                            func.name.name
                        ),
                        severity: 4,
                        code: Some("BP004".to_owned()),
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                }
            }

            // BP005: Empty function body — warning
            for func in &ast.functions {
                if func.body.stmts.is_empty() && func.body.tail.is_none() {
                    let (line, character) = byte_to_lsp_pos(source, func.name.span.start.0);
                    diags.push(LspDiagnostic {
                        line,
                        character,
                        end_line: line,
                        end_character: character + func.name.name.len() as u32,
                        message: format!(
                            "Function '{}' has an empty body. Add implementation or use `panic(\"todo\")`.",
                            func.name.name
                        ),
                        severity: 2,
                        code: Some("BP005".to_owned()),
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                }
            }

            // BP006: Redundant trailing semicolons on last statement in block — hint
            // Detect lines ending with `;;`
            for (i, line_str) in source_lines.iter().enumerate() {
                let trimmed = line_str.trim();
                if trimmed.ends_with(";;") {
                    let col = line_str.len().saturating_sub(1) as u32;
                    diags.push(LspDiagnostic {
                        line: i as u32,
                        character: col,
                        end_line: i as u32,
                        end_character: col + 1,
                        message: "Redundant double semicolon.".to_owned(),
                        severity: 4,
                        code: Some("BP006".to_owned()),
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                }
            }
        }
        diags.truncate(self.max_diagnostics);
        diags
    }
}

/// `types`, found out for the text `old`, for the names that the text `new` still has: those before
/// and after the place where the two differ.
pub(super) fn moved(types: &Findings, old: &str, new: &str) -> Findings {
    let same = |a: &mut dyn Iterator<Item = u8>, b: &mut dyn Iterator<Item = u8>| {
        a.zip(b).take_while(|(x, y)| x == y).count()
    };
    let start = same(&mut old.bytes(), &mut new.bytes());
    let most = old.len().min(new.len()) - start;
    let end = same(&mut old.bytes().rev(), &mut new.bytes().rev()).min(most);
    let locals = types.locals.iter().filter_map(|((at, name), ty)| {
        let at_byte = *at as usize;
        let to = if at_byte + name.len() <= start {
            at_byte
        } else if at_byte >= old.len() - end && at_byte < old.len() {
            at_byte + new.len() - old.len()
        } else {
            return None;
        };
        Some(((to as u32, name.clone()), ty.clone()))
    });
    Findings {
        locals: locals.collect(),
        warnings: Vec::new(),
    }
}

/// Which texts wait for a check, and whether one runs.
#[derive(Default)]
pub(super) struct Checks {
    waiting: Vec<String>,
    running: bool,
}

impl Checks {
    /// The text of `uri` is new. It is checked first: it is the one that is looked at.
    pub(super) fn ask(&mut self, uri: &str) {
        self.waiting.retain(|u| u != uri);
        self.waiting.push(uri.to_owned());
    }

    pub(super) fn forget(&mut self, uri: &str) {
        self.waiting.retain(|u| u != uri);
    }

    pub(super) fn ended(&mut self) {
        self.running = false;
    }

    pub(super) fn idle(&self) -> bool {
        !self.running && self.waiting.is_empty()
    }

    /// Starts the next check unless one runs. `done` gets what it finds.
    /// Nothing, if the compiler itself failed.
    pub(super) fn start(
        &mut self,
        state: &LspState,
        done: impl FnOnce(Option<Checked>) + Send + 'static,
    ) {
        if self.running {
            return;
        }
        loop {
            let Some(uri) = self.waiting.pop() else {
                return;
            };
            if let Some(job) = state.job(&uri) {
                let check = move || {
                    let run = std::panic::AssertUnwindSafe(|| job.run());
                    done(std::panic::catch_unwind(run).ok());
                };
                // Reading a long sum recurses as deeply as the sum is long.
                let thread = std::thread::Builder::new().stack_size(crate::COMPILER_STACK_BYTES);
                self.running = thread.spawn(check).is_ok();
                return;
            }
        }
    }
}
