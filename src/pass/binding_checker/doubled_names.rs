//! Names that two of the files a file brings offer (W0006).

use super::BindingChecker;
use crate::diagnostics::Diagnostic;
use crate::parser::ast::AstModule;

/// The code of these warnings.
const DOUBLED_NAME: &str = "W0006";

impl BindingChecker {
    pub(super) fn doubled_names(&mut self, module: &AstModule) {
        for doubled in &module.name_uses.doubled {
            let (item, meant, other) = (&doubled.item, &doubled.meant, &doubled.other);
            self.warnings.push(
                Diagnostic::warning(format!("both `{meant}` and `{other}` have a `{item}`"))
                    .with_code(DOUBLED_NAME)
                    .with_primary_span(
                        doubled.at.start.0,
                        doubled.at.end.0,
                        Some(format!(
                            "this is the one of `{meant}`, which is brought first"
                        )),
                    )
                    .with_help(format!(
                        "say which one is meant: `{meant}.{item}` or `{other}.{item}`"
                    )),
            );
        }
    }
}
