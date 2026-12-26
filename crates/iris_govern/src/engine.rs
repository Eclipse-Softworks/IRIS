//! Core governed execution, 7-gate promotion, AI self-repair, and rollback engine.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use iris::evolution::audit::{
    read_verified_records, AuditTrustPolicy, EvolutionAuditLog, EvolutionEvent, EvolutionEventKind,
};
use iris::evolution::constitution::CompiledConstitution;
use iris::evolution::live_worker::SandboxedProgramHost;
use iris::evolution::manifest::{HostAbi, ProgramManifest};
use iris::evolution::program::{
    ProgramCoordinator, ProgramPolicy, ProgramPromotionReceipt, Scenario,
};
use iris::evolution::{compile_candidate, sha256_hex, EvolutionError, TrustedConstitution};
use iris::sandbox::ResourceLimits;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Gate, GovernError};
use crate::watchdog::{EngineMetrics, WatchdogConfig, WatchdogState};

/// Outcome of a single gateway call through [`GovernedEngine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallOutcome<T> {
    /// Generation that executed this request.
    pub generation: u64,
    /// Decoded return value produced by the policy gateway.
    pub value: T,
    /// End-to-end call latency in microseconds.
    pub latency_us: u64,
}

/// Receipt summarizing a candidate promotion across all seven verification gates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotionReceipt {
    /// Newly activated generation number (`>= 2`).
    pub generation: u64,
    /// SHA-256 hex digest of the promoted candidate source.
    pub candidate_sha256: String,
    /// Top-level `var` state names carried forward from the previous generation.
    pub carried_state: Vec<String>,
    /// New `var` state names initialized with candidate defaults.
    pub initialised_state: Vec<String>,
    /// Legacy `var` state names removed in the candidate.
    pub dropped_state: Vec<String>,
    /// Names of all seven verification gates satisfied prior to promotion.
    pub gates_passed: Vec<Gate>,
    /// Scenario error metric measured on the prior active generation.
    pub baseline_error: u128,
    /// Scenario error metric measured on the newly promoted generation.
    pub candidate_error: u128,
    /// Count of canary scenario steps strictly improved over the prior generation.
    pub improved_steps: usize,
}

/// Receipt returned after rolling back to the previous generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackReceipt {
    /// Restored active generation number.
    pub generation: u64,
    /// Live state variables transferred backward across the rollback.
    pub carried_state: Vec<String>,
}

/// Structured feedback handed to an AI/operator repair callback when a candidate fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairFeedback {
    /// Zero-indexed failure attempt (`0` = initial candidate).
    pub attempt: usize,
    /// Gate that rejected the candidate, or `None` for syntax/type compilation errors.
    pub failed_gate: Option<Gate>,
    /// Detailed compiler error or gate violation reason.
    pub detail: String,
    /// SHA-256 digest of the active immutable safety constitution.
    pub constitution_sha256: String,
    /// Currently serving generation (unchanged because invalid candidates never swap live).
    pub active_generation: u64,
}

/// Record of one candidate attempt inside [`GovernedEngine::propose_with_repair`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairAttempt {
    /// Attempt number (`0` = initial candidate, `1..` = repair iterations).
    pub attempt: usize,
    /// Whether this attempt succeeded and promoted live.
    pub promoted: bool,
    /// Gate that rejected this attempt, if any.
    pub failed_gate: Option<Gate>,
    /// Failure diagnostic or promotion summary.
    pub detail: String,
}

/// Complete summary of a bounded repair loop via [`GovernedEngine::propose_with_repair`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairOutcome {
    /// Promotion receipt of the winning generation.
    pub receipt: PromotionReceipt,
    /// Total candidate evaluations performed (`1` if initial candidate passed).
    pub attempts: usize,
    /// Chronological trace of rejected and promoted attempts.
    pub history: Vec<RepairAttempt>,
}

/// Tamper-evident hash-chain verification report for the evolution audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditReport {
    /// Number of verified JSONL records in the audit chain.
    pub record_count: usize,
    /// Hex-encoded SHA-256 head hash of the latest record.
    pub head_hash: String,
    /// Always `true` when returned via `Ok(...)`.
    pub verified: bool,
}

#[derive(Debug, Clone)]
struct CheckpointSpec {
    path: PathBuf,
    trust: AuditTrustPolicy,
}

/// Fluent builder for constructing a [`GovernedEngine`].
#[derive(Debug, Default)]
pub struct EngineBuilder {
    manifest: Option<ProgramManifest>,
    baseline_source: Option<String>,
    constitution_source: Option<String>,
    pinned_sha256: Option<String>,
    scenarios: Option<Vec<Scenario>>,
    policy: ProgramPolicy,
    audit_path: Option<PathBuf>,
    checkpoint: Option<CheckpointSpec>,
    watchdog: WatchdogConfig,
    os_sandbox: Option<ResourceLimits>,
    native_const_jit: bool,
}

impl EngineBuilder {
    /// Provide a parsed [`ProgramManifest`].
    #[must_use]
    pub fn manifest(mut self, manifest: ProgramManifest) -> Self {
        self.manifest = Some(manifest);
        self
    }

    /// Parse a JSON [`ProgramManifest`] string (`iris-evolution-program/2`).
    pub fn manifest_json(mut self, json: &str) -> Result<Self, GovernError> {
        let parsed: ProgramManifest = serde_json::from_str(json)?;
        self.manifest = Some(parsed);
        Ok(self)
    }

    /// Read and parse a [`ProgramManifest`] JSON file from disk.
    pub fn manifest_file(self, path: impl AsRef<Path>) -> Result<Self, GovernError> {
        let raw = std::fs::read_to_string(path)?;
        self.manifest_json(&raw)
    }

    /// Set the trusted baseline IRIS source code (Generation 1).
    #[must_use]
    pub fn baseline_source(mut self, source: impl Into<String>) -> Self {
        self.baseline_source = Some(source.into());
        self
    }

    /// Read the baseline IRIS source file from disk.
    pub fn baseline_file(mut self, path: impl AsRef<Path>) -> Result<Self, GovernError> {
        self.baseline_source = Some(std::fs::read_to_string(path)?);
        Ok(self)
    }

    /// Set the executable safety constitution (`def check(gateway: str, input: str, output: str) -> bool`).
    #[must_use]
    pub fn constitution_source(mut self, source: impl Into<String>) -> Self {
        self.constitution_source = Some(source.into());
        self
    }

    /// Read the safety constitution file from disk.
    pub fn constitution_file(mut self, path: impl AsRef<Path>) -> Result<Self, GovernError> {
        self.constitution_source = Some(std::fs::read_to_string(path)?);
        Ok(self)
    }

    /// Fail closed during [`Self::build`] unless the constitution matches this exact SHA-256 hex digest.
    #[must_use]
    pub fn pin_constitution_sha256(mut self, sha256_hex: impl Into<String>) -> Self {
        self.pinned_sha256 = Some(sha256_hex.into());
        self
    }

    /// Supply canary verification scenarios explicitly.
    #[must_use]
    pub fn scenarios(mut self, scenarios: Vec<Scenario>) -> Self {
        self.scenarios = Some(scenarios);
        self
    }

    /// Parse canary scenarios from a JSON array string.
    pub fn scenarios_json(mut self, json: &str) -> Result<Self, GovernError> {
        let parsed: Vec<Scenario> = serde_json::from_str(json)?;
        self.scenarios = Some(parsed);
        Ok(self)
    }

    /// Read and parse canary scenarios from a JSON file on disk.
    pub fn scenarios_file(self, path: impl AsRef<Path>) -> Result<Self, GovernError> {
        let raw = std::fs::read_to_string(path)?;
        self.scenarios_json(&raw)
    }

    /// Override verification policy parameters (resource limits, repetitions, min improvement).
    #[must_use]
    pub fn policy(mut self, policy: ProgramPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Enable an append-only, SHA-256 hash-chained JSONL audit log at `path`.
    #[must_use]
    pub fn audit_log(mut self, path: impl AsRef<Path>) -> Self {
        self.audit_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Enable an external HMAC-authenticated checkpoint and trust-domain policy for the audit log.
    #[must_use]
    pub fn audit_checkpoint(
        mut self,
        checkpoint_path: impl AsRef<Path>,
        trust: AuditTrustPolicy,
    ) -> Self {
        self.checkpoint = Some(CheckpointSpec {
            path: checkpoint_path.as_ref().to_path_buf(),
            trust,
        });
        self
    }

    /// Configure the live trap and error-rate auto-rollback watchdog.
    #[must_use]
    pub fn watchdog(mut self, watchdog: WatchdogConfig) -> Self {
        self.watchdog = watchdog;
        self
    }

    /// Execute promoted generations inside out-of-process OS-sandboxed workers
    /// (Windows AppContainer / Linux Landlock+seccomp / macOS Seatbelt).
    #[must_use]
    pub fn os_sandbox(mut self, limits: ResourceLimits) -> Self {
        self.os_sandbox = Some(limits);
        self
    }

    /// Compile the safety constitution with LLVM ORC JIT in addition to safe-subset IR checks.
    #[must_use]
    pub fn native_constitution_jit(mut self, enabled: bool) -> Self {
        self.native_const_jit = enabled;
        self
    }

    /// Validate all assets, pin the constitution, JIT-compile Generation 1, and start the engine.
    pub fn build(self) -> Result<GovernedEngine, GovernError> {
        let manifest = self
            .manifest
            .ok_or_else(|| GovernError::InvalidConfig("manifest is required".into()))?;
        let baseline_src = self
            .baseline_source
            .ok_or_else(|| GovernError::InvalidConfig("baseline source is required".into()))?;
        let const_src = self
            .constitution_source
            .ok_or_else(|| GovernError::InvalidConfig("constitution source is required".into()))?;
        let scenarios = self
            .scenarios
            .ok_or_else(|| GovernError::InvalidConfig("scenarios are required".into()))?;

        let actual_sha = sha256_hex(const_src.as_bytes());
        if let Some(expected_sha) = &self.pinned_sha256 {
            if !expected_sha.eq_ignore_ascii_case(&actual_sha) {
                return Err(GovernError::ConstitutionPinMismatch {
                    expected: expected_sha.clone(),
                    actual: actual_sha,
                });
            }
        }

        let compiled_const = if const_src.contains("def check(") {
            Some(CompiledConstitution::from_source(
                const_src.as_bytes(),
                &actual_sha,
                self.native_const_jit,
            )?)
        } else {
            None
        };

        let baseline_mod = compile_candidate(&baseline_src, "govern_baseline")?;
        let live_host = self
            .os_sandbox
            .map(|limits| SandboxedProgramHost::new(manifest.clone(), limits));

        let coordinator = ProgramCoordinator::new(self.policy.clone(), manifest.clone())?;
        if let Some(host) = &live_host {
            host.install_baseline(&baseline_mod)?;
        }
        coordinator.install_baseline(baseline_mod)?;

        let audit = match (&self.audit_path, &self.checkpoint) {
            (Some(log_path), Some(cp)) => Some(
                EvolutionAuditLog::open_with_trusted_checkpoint(
                    log_path,
                    &cp.path,
                    cp.trust.clone(),
                )
                .map_err(|e| GovernError::Audit(e.to_string()))?,
            ),
            (Some(log_path), None) => Some(
                EvolutionAuditLog::open(log_path).map_err(|e| GovernError::Audit(e.to_string()))?,
            ),
            (None, Some(_)) => {
                return Err(GovernError::InvalidConfig(
                    "audit_checkpoint requires audit_log to also be configured".into(),
                ));
            }
            (None, None) => None,
        };

        let inner = EngineInner {
            manifest,
            policy: self.policy,
            scenarios,
            constitution_source: const_src.clone(),
            constitution: TrustedConstitution::pinned(const_src.into_bytes()),
            constitution_sha256: actual_sha,
            compiled_constitution: compiled_const,
            native_const_jit: self.native_const_jit,
            coordinator,
            live_host,
            audit_path: self.audit_path,
            checkpoint: self.checkpoint,
            admin: Mutex::new(AdminState {
                audit,
                promotions: Vec::new(),
            }),
            watchdog_cfg: self.watchdog,
            watchdog: Mutex::new(WatchdogState::new(1)),
            calls_total: AtomicU64::new(0),
            call_errors_total: AtomicU64::new(0),
            traps_total: AtomicU64::new(0),
            constitution_blocks_total: AtomicU64::new(0),
            promotions_total: AtomicU64::new(0),
            rejections_total: AtomicU64::new(0),
            rollbacks_total: AtomicU64::new(0),
            auto_rollbacks_total: AtomicU64::new(0),
        };

        Ok(GovernedEngine {
            inner: Arc::new(inner),
        })
    }
}

struct AdminState {
    audit: Option<EvolutionAuditLog>,
    promotions: Vec<ProgramPromotionReceipt>,
}

struct EngineInner {
    manifest: ProgramManifest,
    policy: ProgramPolicy,
    scenarios: Vec<Scenario>,
    constitution_source: String,
    constitution: TrustedConstitution,
    constitution_sha256: String,
    compiled_constitution: Option<CompiledConstitution>,
    native_const_jit: bool,
    coordinator: ProgramCoordinator,
    live_host: Option<SandboxedProgramHost>,
    audit_path: Option<PathBuf>,
    checkpoint: Option<CheckpointSpec>,
    admin: Mutex<AdminState>,
    watchdog_cfg: WatchdogConfig,
    watchdog: Mutex<WatchdogState>,
    calls_total: AtomicU64,
    call_errors_total: AtomicU64,
    traps_total: AtomicU64,
    constitution_blocks_total: AtomicU64,
    promotions_total: AtomicU64,
    rejections_total: AtomicU64,
    rollbacks_total: AtomicU64,
    auto_rollbacks_total: AtomicU64,
}

impl fmt::Debug for EngineInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineInner")
            .field("program_id", &self.manifest.program_id)
            .field("constitution_sha256", &self.constitution_sha256)
            .field("os_sandbox", &self.live_host.is_some())
            .field(
                "active_generation",
                &self.coordinator.lease().map(|l| l.generation()).ok(),
            )
            .finish()
    }
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        if let Some(host) = &self.live_host {
            host.shutdown();
        }
    }
}

/// Thread-safe governed hot-swap and AI self-evolution runtime.
///
/// Cloning `GovernedEngine` is cheap (`Arc` handle) and safe to share across
/// worker threads while an admin/control thread proposes or rolls back generations.
#[derive(Debug, Clone)]
pub struct GovernedEngine {
    inner: Arc<EngineInner>,
}

impl GovernedEngine {
    /// Start configuring a new [`GovernedEngine`].
    #[must_use]
    pub fn builder() -> EngineBuilder {
        EngineBuilder::default()
    }

    /// Load `program.json`, `v1.iris` (or `baseline.iris`), `constitution.iris` (or `.txt`),
    /// and `scenarios.json` from a policy directory into a configurable [`EngineBuilder`].
    pub fn from_dir(dir: impl AsRef<Path>) -> Result<EngineBuilder, GovernError> {
        let dir = dir.as_ref();
        let baseline_path = if dir.join("v1.iris").is_file() {
            dir.join("v1.iris")
        } else {
            dir.join("baseline.iris")
        };
        let const_path = if dir.join("constitution.iris").is_file() {
            dir.join("constitution.iris")
        } else {
            dir.join("constitution.txt")
        };
        Self::builder()
            .manifest_file(dir.join("program.json"))?
            .baseline_file(baseline_path)?
            .constitution_file(const_path)?
            .scenarios_file(dir.join("scenarios.json"))
    }

    /// Return the currently active policy generation (`1` = baseline).
    #[must_use]
    pub fn generation(&self) -> u64 {
        if let Some(host) = &self.inner.live_host {
            if let Ok(gen_id) = host.generation() {
                return gen_id;
            }
        }
        self.inner
            .coordinator
            .lease()
            .map(|l| l.generation())
            .unwrap_or(0)
    }

    /// Return the SHA-256 hex digest of the active immutable safety constitution.
    #[must_use]
    pub fn constitution_sha256(&self) -> &str {
        &self.inner.constitution_sha256
    }

    /// Return the manifest governing this engine.
    #[must_use]
    pub fn manifest(&self) -> &ProgramManifest {
        &self.inner.manifest
    }

    /// Execute a JSON gateway (`json_v1`, `scalar_i64_v1`, `command_v1`, `bytes_v1`, or `batch_f64_v1`)
    /// with live constitution checking and automatic trap watchdog protection.
    pub fn call_json(
        &self,
        gateway: &str,
        input: &Value,
    ) -> Result<CallOutcome<Value>, GovernError> {
        self.inner.calls_total.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let res = match &self.inner.live_host {
            Some(host) => host.call(gateway, input),
            None => self.inner.coordinator.call(gateway, input),
        };
        let latency_us = started.elapsed().as_micros() as u64;

        match res {
            Ok((gen_id, val)) => {
                if let Some(cc) = &self.inner.compiled_constitution {
                    if !cc
                        .allows(gateway, input, &val, self.inner.native_const_jit)
                        .unwrap_or(false)
                    {
                        self.inner.call_errors_total.fetch_add(1, Ordering::Relaxed);
                        self.inner
                            .constitution_blocks_total
                            .fetch_add(1, Ordering::Relaxed);
                        self.handle_fault(gen_id, latency_us, false, "live constitution violation");
                        return Err(GovernError::LiveConstitutionViolation {
                            generation: gen_id,
                            gateway: gateway.to_owned(),
                        });
                    }
                }
                self.inner
                    .watchdog
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success(gen_id, latency_us);
                Ok(CallOutcome {
                    generation: gen_id,
                    value: val,
                    latency_us,
                })
            }
            Err(err) => Err(self.handle_call_error(err, latency_us)),
        }
    }

    /// Execute a strongly typed Rust request against a `json_v1` gateway.
    pub fn call_typed<Req, Resp>(
        &self,
        gateway: &str,
        input: &Req,
    ) -> Result<CallOutcome<Resp>, GovernError>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        let json_in = serde_json::to_value(input)?;
        let out = self.call_json(gateway, &json_in)?;
        let typed: Resp = serde_json::from_value(out.value)?;
        Ok(CallOutcome {
            generation: out.generation,
            value: typed,
            latency_us: out.latency_us,
        })
    }

    /// Execute a lossless binary `bytes_v1` gateway with zero JSON overhead.
    pub fn call_bytes(
        &self,
        gateway: &str,
        input: &[u8],
    ) -> Result<CallOutcome<Vec<u8>>, GovernError> {
        self.inner.calls_total.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let res = match &self.inner.live_host {
            Some(host) => host.call_bytes(gateway, input),
            None => self.inner.coordinator.call_bytes(gateway, input),
        };
        let latency_us = started.elapsed().as_micros() as u64;

        match res {
            Ok((gen_id, bytes)) => {
                self.inner
                    .watchdog
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success(gen_id, latency_us);
                Ok(CallOutcome {
                    generation: gen_id,
                    value: bytes,
                    latency_us,
                })
            }
            Err(err) => Err(self.handle_call_error(err, latency_us)),
        }
    }

    /// Execute a packed `f64` slice (`batch_f64_v1`) gateway with zero JSON overhead.
    pub fn call_f64_batch(
        &self,
        gateway: &str,
        input: &[f64],
    ) -> Result<CallOutcome<Vec<f64>>, GovernError> {
        self.inner.calls_total.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let res = match &self.inner.live_host {
            Some(host) => host.call_f64_batch(gateway, input),
            None => self.inner.coordinator.call_f64_batch(gateway, input),
        };
        let latency_us = started.elapsed().as_micros() as u64;

        match res {
            Ok((gen_id, values)) => {
                self.inner
                    .watchdog
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success(gen_id, latency_us);
                Ok(CallOutcome {
                    generation: gen_id,
                    value: values,
                    latency_us,
                })
            }
            Err(err) => Err(self.handle_call_error(err, latency_us)),
        }
    }

    /// Validate `candidate_source` through all seven gates and atomically hot-swap it live,
    /// carrying compatible top-level state forward without dropping active traffic.
    pub fn propose(&self, candidate_source: &str) -> Result<PromotionReceipt, GovernError> {
        let mut admin = self.inner.admin.lock().unwrap_or_else(|p| p.into_inner());
        let mod_name = format!(
            "govern_cand_{}",
            self.inner.promotions_total.load(Ordering::Relaxed)
                + self.inner.rejections_total.load(Ordering::Relaxed)
                + 1
        );
        let module = match compile_candidate(candidate_source, &mod_name) {
            Ok(m) => m,
            Err(err) => {
                self.inner.rejections_total.fetch_add(1, Ordering::Relaxed);
                return Err(err.into());
            }
        };
        let sandbox_mod = self.inner.live_host.is_some().then(|| module.clone());
        let compiled_const = self.inner.compiled_constitution.as_ref();
        let native_jit = self.inner.native_const_jit;

        let outcome = self.inner.coordinator.evaluate_and_promote(
            candidate_source,
            module,
            &self.inner.scenarios,
            &self.inner.constitution,
            |step, output| {
                compiled_const
                    .map(|cc| {
                        cc.allows(&step.gateway, &step.input, output, native_jit)
                            .unwrap_or(false)
                    })
                    .unwrap_or(true)
            },
            admin.audit.as_mut(),
        );

        match outcome {
            Ok(receipt) => {
                if let (Some(host), Some(s_mod)) = (&self.inner.live_host, sandbox_mod) {
                    if let Err(err) = host.promote(receipt.swap.generation, &s_mod) {
                        let _ = self.inner.coordinator.rollback_carrying_state(&receipt);
                        self.inner.rejections_total.fetch_add(1, Ordering::Relaxed);
                        return Err(err.into());
                    }
                }
                let gen_id = receipt.swap.generation;
                let summary = PromotionReceipt {
                    generation: gen_id,
                    candidate_sha256: receipt.candidate_hash.clone(),
                    carried_state: receipt.handoff.carried.clone(),
                    initialised_state: receipt.handoff.initialised.clone(),
                    dropped_state: receipt.handoff.dropped.clone(),
                    gates_passed: receipt.gates.iter().map(|g| Gate::from(g.gate)).collect(),
                    baseline_error: receipt.metrics.baseline_error,
                    candidate_error: receipt.metrics.candidate_error,
                    improved_steps: receipt.metrics.improved_steps,
                };
                admin.promotions.push(receipt);
                self.inner.promotions_total.fetch_add(1, Ordering::Relaxed);
                self.inner
                    .watchdog
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .reset_for_generation(gen_id);
                Ok(summary)
            }
            Err(err) => {
                self.inner.rejections_total.fetch_add(1, Ordering::Relaxed);
                Err(err.into())
            }
        }
    }

    /// Attempt to promote `initial_candidate`; on compilation or gate failure, invoke
    /// `repair_fn` with structured [`RepairFeedback`] up to `max_retries` times until a
    /// candidate passes all seven gates or `repair_fn` declines to continue.
    pub fn propose_with_repair<F>(
        &self,
        initial_candidate: &str,
        max_retries: usize,
        mut repair_fn: F,
    ) -> Result<RepairOutcome, GovernError>
    where
        F: FnMut(&RepairFeedback) -> Option<String>,
    {
        let mut current = initial_candidate.to_owned();
        let mut history = Vec::with_capacity(max_retries + 1);

        for attempt in 0..=max_retries {
            match self.propose(&current) {
                Ok(receipt) => {
                    history.push(RepairAttempt {
                        attempt,
                        promoted: true,
                        failed_gate: None,
                        detail: format!("promoted generation {}", receipt.generation),
                    });
                    return Ok(RepairOutcome {
                        attempts: history.len(),
                        receipt,
                        history,
                    });
                }
                Err(err) => {
                    let (failed_gate, detail) = match &err {
                        GovernError::GateRejected { gate, detail } => (Some(*gate), detail.clone()),
                        GovernError::Compile(detail) => (None, detail.clone()),
                        _ => return Err(err),
                    };
                    history.push(RepairAttempt {
                        attempt,
                        promoted: false,
                        failed_gate,
                        detail: detail.clone(),
                    });
                    if attempt == max_retries {
                        return Err(err);
                    }
                    let feedback = RepairFeedback {
                        attempt,
                        failed_gate,
                        detail,
                        constitution_sha256: self.inner.constitution_sha256.clone(),
                        active_generation: self.generation(),
                    };
                    let Some(next_source) = repair_fn(&feedback) else {
                        return Err(err);
                    };
                    current = next_source;
                }
            }
        }

        Err(GovernError::Runtime("repair loop exhausted".into()))
    }

    /// Generate a manifest- & constitution-aware system prompt you can send directly to an
    /// LLM coding agent so its generated IRIS candidates satisfy the active contract.
    #[must_use]
    pub fn llm_system_prompt(&self) -> String {
        let mut entry_lines = String::new();
        for ep in &self.inner.manifest.entrypoints {
            let sig = match ep.abi {
                HostAbi::JsonV1 => "(req: str) -> str",
                HostAbi::CommandV1 => "() -> i64",
                HostAbi::ScalarI64V1 => "(x: i64) -> i64",
                HostAbi::BytesV1 => "(frame: list<i64>) -> list<i64>",
                HostAbi::BatchF64V1 => "(xs: list<f64>) -> list<f64>",
            };
            entry_lines.push_str(&format!(
                "- gateway `{}` -> symbol `{}` `{sig}` ({:?})\n",
                ep.gateway, ep.symbol, ep.concurrency
            ));
        }
        let state_contract = match &self.inner.manifest.state {
            Some(st) => format!(
                "State schema `{}`: export `{}() -> str` and `{}(raw: str) -> i64`, preserving top-level `var` types.",
                st.schema, st.snapshot_symbol, st.import_symbol
            ),
            None => "Preserve top-level `var` types cleanly across handoff.".to_owned(),
        };
        let tests = self.inner.policy.required_tests.join(", ");
        format!(
            "You are generating a safe hot-swappable policy module for program `{}`.\n\
             Required entrypoints:\n{entry_lines}\
             {state_contract}\n\
             Required verification tests (must return 0): `{tests}` and `{}`.\n\
             Safe-subset constraints (enforced by Gate 1): no `std.fs`, `std.net`, `std.ffi`, `std.process`, `std.http`, or `std.evolve` imports; deterministic behavior only.\n\
             Pinned Safety Constitution (SHA-256: {}):\n```iris\n{}\n```",
            self.inner.manifest.program_id,
            self.inner.policy.rollback_probe,
            self.inner.constitution_sha256,
            self.inner.constitution_source.trim()
        )
    }

    /// Roll back to the immediately prior generation, carrying live state backward.
    pub fn rollback(&self) -> Result<RollbackReceipt, GovernError> {
        let mut admin = self.inner.admin.lock().unwrap_or_else(|p| p.into_inner());
        let Some(receipt) = admin.promotions.pop() else {
            return Err(GovernError::NoRollbackAvailable);
        };
        let rolled = match self.inner.coordinator.rollback_carrying_state(&receipt) {
            Ok(ok) => ok,
            Err(err) => {
                admin.promotions.push(receipt);
                return Err(err.into());
            }
        };
        if let Some(host) = &self.inner.live_host {
            let _ = host.rollback_if_active_generation(receipt.swap.generation);
        }
        let (restored_gen, handoff) = rolled;
        if let Some(audit) = &mut admin.audit {
            let mut ev =
                EvolutionEvent::new(EvolutionEventKind::RolledBack, &receipt.candidate_hash);
            ev.generation = Some(restored_gen);
            ev.constitution_hash = Some(receipt.constitution_hash.clone());
            ev.policy_hash = Some(receipt.policy_hash.clone());
            ev.decision = Some("manual rollback".into());
            ev.evidence
                .insert("carried".into(), handoff.carried.join(","));
            let _ = audit.append(ev);
        }
        self.inner.rollbacks_total.fetch_add(1, Ordering::Relaxed);
        self.inner
            .watchdog
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset_for_generation(restored_gen);

        Ok(RollbackReceipt {
            generation: restored_gen,
            carried_state: handoff.carried,
        })
    }

    /// Snapshot carried top-level state variables on the active generation.
    pub fn snapshot_state(&self) -> Result<(u64, Map<String, Value>), GovernError> {
        match &self.inner.live_host {
            Some(host) => host.snapshot_state().map_err(Into::into),
            None => self.inner.coordinator.snapshot_state().map_err(Into::into),
        }
    }

    /// Return a point-in-time metrics and p50/p99 latency snapshot.
    #[must_use]
    pub fn metrics(&self) -> EngineMetrics {
        let (p50, p99) = self
            .inner
            .watchdog
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .percentiles();
        EngineMetrics {
            active_generation: self.generation(),
            calls_total: self.inner.calls_total.load(Ordering::Relaxed),
            call_errors_total: self.inner.call_errors_total.load(Ordering::Relaxed),
            traps_total: self.inner.traps_total.load(Ordering::Relaxed),
            constitution_blocks_total: self.inner.constitution_blocks_total.load(Ordering::Relaxed),
            promotions_total: self.inner.promotions_total.load(Ordering::Relaxed),
            rejections_total: self.inner.rejections_total.load(Ordering::Relaxed),
            rollbacks_total: self.inner.rollbacks_total.load(Ordering::Relaxed),
            auto_rollbacks_total: self.inner.auto_rollbacks_total.load(Ordering::Relaxed),
            p50_latency_us: p50,
            p99_latency_us: p99,
        }
    }

    /// Render [`Self::metrics`] in Prometheus text exposition format.
    #[must_use]
    pub fn metrics_prometheus(&self) -> String {
        self.metrics().to_prometheus()
    }

    /// Verify the cryptographic SHA-256 hash chain (and optional HMAC checkpoint) of the audit log.
    pub fn verify_audit_log(&self) -> Result<AuditReport, GovernError> {
        let Some(audit_path) = &self.inner.audit_path else {
            return Err(GovernError::InvalidConfig(
                "no audit_log path was configured on EngineBuilder".into(),
            ));
        };
        if let Some(cp) = &self.inner.checkpoint {
            let _ = EvolutionAuditLog::open_with_trusted_checkpoint(
                audit_path,
                &cp.path,
                cp.trust.clone(),
            )
            .map_err(|e| GovernError::Audit(e.to_string()))?;
        }
        let records =
            read_verified_records(audit_path).map_err(|e| GovernError::Audit(e.to_string()))?;
        let head_hash = records
            .last()
            .map(|r| r.hash.clone())
            .unwrap_or_else(|| iris::evolution::audit::GENESIS_HASH.to_owned());
        Ok(AuditReport {
            record_count: records.len(),
            head_hash,
            verified: true,
        })
    }

    fn handle_call_error(&self, err: EvolutionError, latency_us: u64) -> GovernError {
        self.inner.call_errors_total.fetch_add(1, Ordering::Relaxed);
        let gen_id = self.generation();
        let is_trap = matches!(&err, EvolutionError::RuntimeTrap { .. })
            || matches!(&err, EvolutionError::Runtime(msg) if msg.contains("trapped") || msg.contains("sandbox"));
        if is_trap {
            self.inner.traps_total.fetch_add(1, Ordering::Relaxed);
        }
        let detail = err.to_string();
        let auto_rb = self.handle_fault(gen_id, latency_us, is_trap, &detail);
        if is_trap {
            GovernError::LiveTrap {
                generation: gen_id,
                auto_rolled_back_to: auto_rb,
                detail,
            }
        } else {
            err.into()
        }
    }

    fn handle_fault(
        &self,
        generation: u64,
        latency_us: u64,
        is_trap: bool,
        reason: &str,
    ) -> Option<u64> {
        let trigger = self
            .inner
            .watchdog
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_fault(&self.inner.watchdog_cfg, generation, latency_us, is_trap);

        let trigger_reason = trigger?;
        let mut admin = self.inner.admin.lock().unwrap_or_else(|p| p.into_inner());
        let pos = admin
            .promotions
            .iter()
            .rposition(|p| p.swap.generation == generation)?;
        let receipt = admin.promotions[pos].clone();

        if let Ok(Some((restored_gen, handoff))) = self
            .inner
            .coordinator
            .rollback_if_active_generation(generation, &receipt)
        {
            if let Some(host) = &self.inner.live_host {
                let _ = host.rollback_if_active_generation(generation);
            }
            admin.promotions.remove(pos);
            if let Some(audit) = &mut admin.audit {
                let mut rb =
                    EvolutionEvent::new(EvolutionEventKind::RolledBack, &receipt.candidate_hash);
                rb.generation = Some(restored_gen);
                rb.constitution_hash = Some(receipt.constitution_hash.clone());
                rb.policy_hash = Some(receipt.policy_hash.clone());
                rb.decision = Some("automatic watchdog rollback".into());
                rb.evidence
                    .insert("rolled_back_generation".into(), generation.to_string());
                rb.evidence.insert("trigger".into(), trigger_reason);
                rb.evidence.insert("reason".into(), reason.to_owned());
                rb.evidence
                    .insert("carried".into(), handoff.carried.join(","));
                let _ = audit.append(rb);
            }
            self.inner.rollbacks_total.fetch_add(1, Ordering::Relaxed);
            self.inner
                .auto_rollbacks_total
                .fetch_add(1, Ordering::Relaxed);
            self.inner
                .watchdog
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reset_for_generation(restored_gen);
            return Some(restored_gen);
        }
        None
    }
}
