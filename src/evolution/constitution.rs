//! SHA-256-pinned executable IRIS safety constitutions.
//!
//! A compiled constitution exports:
//! ```iris
//! def check(gateway: str, input: str, output: str) -> bool
//! ```
//! It is verified against a pinned SHA-256 digest, compiled with strict
//! effects, and restricted to the pure/alloc safe subset (no I/O, files,
//! network, FFI, or state access).

use std::sync::Arc;

use serde_json::Value;

use crate::codegen::llvm_orc::{is_orc_jit_available, OrcJitEngine, OrcJitModule};
use crate::interp::{InterpOptions, IrValue};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};

use super::{
    compile_candidate, validate_reachable_safe_subset, EvolutionError, EvolutionGate,
    TrustedConstitution,
};

pub struct CompiledConstitution {
    sha256: String,
    module: Arc<IrModule>,
    orc: Option<Arc<OrcJitModule>>,
}

impl CompiledConstitution {
    /// Verify `expected_sha256`, compile `source` with strict effects, check the
    /// `check(gateway: str, input: str, output: str) -> bool` ABI and safe
    /// subset, and optionally materialize an ORC JIT instance for fast live checks.
    pub fn from_source(
        source: &[u8],
        expected_sha256: &str,
        with_orc: bool,
    ) -> Result<Self, EvolutionError> {
        let trusted = TrustedConstitution {
            source: source.to_vec(),
            expected_sha256: expected_sha256.to_owned(),
        };
        let sha256 = trusted.verify()?;
        let text = std::str::from_utf8(source).map_err(|_| EvolutionError::Gate {
            gate: EvolutionGate::SafetyConstitution,
            detail: "IRIS constitution source is not valid UTF-8".to_owned(),
        })?;
        let module =
            compile_candidate(text, "trusted_constitution").map_err(|e| EvolutionError::Gate {
                gate: EvolutionGate::SafetyConstitution,
                detail: format!("IRIS constitution failed to compile: {e}"),
            })?;
        let check_fn = module.function_by_name("check").ok_or_else(|| {
            EvolutionError::Gate {
                gate: EvolutionGate::SafetyConstitution,
                detail: "IRIS constitution must define `def check(gateway: str, input: str, output: str) -> bool`".to_owned(),
            }
        })?;
        let expected_params = [IrType::Str, IrType::Str, IrType::Str];
        let actual_params: Vec<_> = check_fn.params.iter().map(|p| p.ty.clone()).collect();
        if actual_params != expected_params || check_fn.return_ty != IrType::Scalar(DType::Bool) {
            return Err(EvolutionError::Gate {
                gate: EvolutionGate::SafetyConstitution,
                detail: format!(
                    "IRIS constitution `check` must have signature (str, str, str) -> bool, found ({}) -> {}",
                    actual_params
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                    check_fn.return_ty
                ),
            });
        }
        validate_reachable_safe_subset(&module, &["check".to_owned()]).map_err(|e| {
            EvolutionError::Gate {
                gate: EvolutionGate::SafetyConstitution,
                detail: format!("IRIS constitution violated safe subset: {e}"),
            }
        })?;
        let orc = if with_orc && is_orc_jit_available() {
            let engine = OrcJitEngine::new().map_err(|e| EvolutionError::Gate {
                gate: EvolutionGate::SafetyConstitution,
                detail: format!("failed to create ORC JIT for constitution: {e}"),
            })?;
            let loaded = engine
                .load_module(&module)
                .map_err(|e| EvolutionError::Gate {
                    gate: EvolutionGate::SafetyConstitution,
                    detail: format!("failed to load constitution into ORC JIT: {e}"),
                })?;
            loaded
                .materialize_symbols(["check"])
                .map_err(|e| EvolutionError::Gate {
                    gate: EvolutionGate::SafetyConstitution,
                    detail: format!("failed to materialize constitution `check`: {e}"),
                })?;
            Some(Arc::new(loaded))
        } else {
            None
        };
        Ok(Self {
            sha256,
            module: Arc::new(module),
            orc,
        })
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Evaluate the constitution rule on a `(gateway, input, output)` triple.
    pub fn allows(
        &self,
        gateway: &str,
        input: &Value,
        output: &Value,
        prefer_native: bool,
    ) -> Result<bool, EvolutionError> {
        let input_str = value_to_str(input);
        let output_str = value_to_str(output);
        if prefer_native {
            if let Some(orc) = &self.orc {
                return orc
                    .call_str_3_bool("check", gateway, &input_str, &output_str)
                    .map_err(|e| EvolutionError::Gate {
                        gate: EvolutionGate::SafetyConstitution,
                        detail: format!("native constitution check failed: {e}"),
                    });
            }
        }
        let function = self
            .module
            .function_by_name("check")
            .ok_or_else(|| EvolutionError::Runtime("constitution `check` missing".into()))?;
        let args = [
            IrValue::Str(gateway.to_owned()),
            IrValue::Str(input_str),
            IrValue::Str(output_str),
        ];
        let result = crate::interp::eval_untrusted(
            &self.module,
            function,
            &args,
            InterpOptions {
                max_steps: 200_000,
                max_depth: 64,
            },
        )
        .map_err(|e| EvolutionError::Gate {
            gate: EvolutionGate::SafetyConstitution,
            detail: format!("constitution evaluation failed: {e}"),
        })?;
        match result.as_slice() {
            [IrValue::Bool(allowed)] => Ok(*allowed),
            other => Err(EvolutionError::Gate {
                gate: EvolutionGate::SafetyConstitution,
                detail: format!("constitution `check` returned {other:?}, expected bool"),
            }),
        }
    }
}

fn value_to_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
