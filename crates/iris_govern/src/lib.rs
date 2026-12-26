//! # `iris-govern`
//!
//! Embeddable 7-gate verification, LLVM ORC JIT hot-swap, and automatic rollback runtime
//! for live native policies in Rust services.
//!
//! Instead of adopting a new host language, `iris-govern` embeds inside any existing Rust
//! service as a regular crate dependency so you can safely hot-swap or AI-repair live
//! policy modules (packet filters, fraud rules, feature flags, control laws) without
//! dropping active threads or risking arbitrary I/O.
//!
//! ## Quickstart
//!
//! ```no_run
//! use iris_govern::{GovernedEngine, WatchdogConfig};
//!
//! # fn main() -> Result<(), iris_govern::GovernError> {
//! let engine = GovernedEngine::from_dir("projects/defense_edge_agent")?
//!     .audit_log("target/govern_audit.jsonl")
//!     .watchdog(WatchdogConfig::default())
//!     .build()?;
//!
//! let out = engine.call_bytes("inspect_frame", &[0x00, 0x5a, 0xff])?;
//! assert_eq!(out.value, vec![0x5a, 0x00, 0xa5]);
//!
//! let report = engine.verify_audit_log()?;
//! assert!(report.verified);
//! # Ok(())
//! # }
//! ```

mod engine;
mod error;
mod watchdog;

pub use engine::{
    AuditReport, CallOutcome, EngineBuilder, GovernedEngine, PromotionReceipt, RepairAttempt,
    RepairFeedback, RepairOutcome, RollbackReceipt,
};
pub use error::{Gate, GovernError};
pub use iris::evolution::audit::AuditTrustPolicy;
pub use iris::evolution::manifest::{
    GatewayConcurrency, HostAbi, ProgramEntrypoint, ProgramManifest, StateContract,
};
pub use iris::evolution::program::{ProgramPolicy, Scenario, ScenarioStep};
pub use iris::evolution::ResourceLimits as PolicyResourceLimits;
pub use iris::sandbox::ResourceLimits;
pub use watchdog::{EngineMetrics, WatchdogConfig};
