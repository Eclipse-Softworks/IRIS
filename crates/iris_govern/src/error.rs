//! Error and gate classification types for `iris-govern`.

use std::fmt;

use iris::evolution::{EvolutionError, EvolutionGate};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The seven sequential verification gates enforced before a candidate policy
/// replaces the active generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    /// Gate 1: Full compiler, strict effect check, and safe-subset reachability
    /// (forbids arbitrary file I/O, sockets, FFI, process execution, and evolution self-import).
    LanguageSafety,
    /// Gate 2: Resource bounds (bytes/functions/blocks/IR ops), manifest ABI match,
    /// and state variable type preservation across generation handoff.
    ResourceAndAbi,
    /// Gate 3: Repeated deterministic execution of `test_program` and canary scenarios
    /// in a bounded interpreter.
    DeterministicTests,
    /// Gate 4: Speculative `test_transaction_rollback` probe passes cleanly.
    TransactionRollback,
    /// Gate 5: SHA-256-pinned executable safety constitution approves every canary step.
    SafetyConstitution,
    /// Gate 6: Shadow canary proves candidate matches or beats the active generation on scenarios.
    ShadowCanary,
    /// Gate 7: Live LLVM ORC JIT activation, state transfer, and health check.
    Activation,
}

impl Gate {
    /// Return the stable snake-case identifier of this verification gate.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LanguageSafety => "language_safety",
            Self::ResourceAndAbi => "resource_and_abi",
            Self::DeterministicTests => "deterministic_tests",
            Self::TransactionRollback => "transaction_rollback",
            Self::SafetyConstitution => "safety_constitution",
            Self::ShadowCanary => "shadow_canary",
            Self::Activation => "verified_activation",
        }
    }
}

impl fmt::Display for Gate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<EvolutionGate> for Gate {
    fn from(value: EvolutionGate) -> Self {
        match value {
            EvolutionGate::LanguageSafety => Self::LanguageSafety,
            EvolutionGate::ResourceAndAbi => Self::ResourceAndAbi,
            EvolutionGate::DeterministicTests => Self::DeterministicTests,
            EvolutionGate::TransactionRollback => Self::TransactionRollback,
            EvolutionGate::SafetyConstitution => Self::SafetyConstitution,
            EvolutionGate::ShadowCanary => Self::ShadowCanary,
            EvolutionGate::VerifiedActivation => Self::Activation,
        }
    }
}

/// Errors returned by [`crate::EngineBuilder`] and [`crate::GovernedEngine`].
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum GovernError {
    /// Builder configuration, manifest, or gateway invocation input was invalid.
    #[error("invalid governed engine configuration: {0}")]
    InvalidConfig(String),

    /// Filesystem I/O failed while reading policy assets or audit logs.
    #[error("governed engine I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization failed.
    #[error("governed engine JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Caller pinned a SHA-256 digest that does not match the provided constitution.
    #[error("constitution SHA-256 mismatch: expected {expected}, found {actual}")]
    ConstitutionPinMismatch {
        /// Digest expected by the caller.
        expected: String,
        /// Actual SHA-256 digest of the constitution bytes.
        actual: String,
    },

    /// Candidate or baseline source failed to compile cleanly.
    #[error("policy compilation failed: {0}")]
    Compile(String),

    /// Candidate policy was rejected at one of the seven verification gates.
    #[error("candidate rejected at gate '{gate}': {detail}")]
    GateRejected {
        /// Verification gate that rejected the candidate.
        gate: Gate,
        /// Human- and agent-readable explanation of the violation.
        detail: String,
    },

    /// Live call output violated the SHA-256-pinned safety constitution.
    #[error("live safety constitution blocked output from generation {generation} on gateway '{gateway}'")]
    LiveConstitutionViolation {
        /// Active generation whose output was suppressed.
        generation: u64,
        /// Gateway name invoked.
        gateway: String,
    },

    /// Live policy execution trapped at runtime (handled cleanly without crashing the host).
    #[error(
        "live trap in generation {generation} (auto_rolled_back_to={auto_rolled_back_to:?}): {detail}"
    )]
    LiveTrap {
        /// Generation active when the fault occurred.
        generation: u64,
        /// If the watchdog auto-rolled back, the generation now serving traffic.
        auto_rolled_back_to: Option<u64>,
        /// Underlying trap or runtime fault message.
        detail: String,
    },

    /// Rollback requested at baseline or without any retained prior promotion.
    #[error("no prior generation is available for rollback")]
    NoRollbackAvailable,

    /// Audit log or HMAC checkpoint verification failed.
    #[error("audit verification failed: {0}")]
    Audit(String),

    /// Internal runtime or sandbox worker error.
    #[error("governed runtime error: {0}")]
    Runtime(String),
}

impl From<EvolutionError> for GovernError {
    fn from(value: EvolutionError) -> Self {
        match value {
            EvolutionError::InvalidPolicy(msg) => Self::InvalidConfig(msg),
            EvolutionError::Compile(msg) => Self::Compile(msg),
            EvolutionError::Runtime(msg) => Self::Runtime(msg),
            EvolutionError::RuntimeTrap { detail } => Self::LiveTrap {
                generation: 0,
                auto_rolled_back_to: None,
                detail,
            },
            EvolutionError::Audit(msg) => Self::Audit(msg),
            EvolutionError::Gate { gate, detail } => Self::GateRejected {
                gate: gate.into(),
                detail,
            },
        }
    }
}
