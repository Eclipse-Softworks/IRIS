//! A control loop that keeps running while its controller evolves.
//!
//! [`run_live`] hosts a plant and a controller written in IRIS. Every step it
//! leases the active generation of `policy(error, velocity) -> f64`, asks it
//! for a force, and advances the plant (`plant(input) -> state`, served
//! natively through the record ABI). While the loop runs, candidate
//! controllers are offered to the [`EvolutionCoordinator`] -- hand-written
//! ones on a schedule, and the winner of a float search running on a worker
//! thread when it finishes. Each must pass all seven gates before it is
//! hot-swapped in between two steps; a promoted generation whose output
//! breaks the constitution in the field is rolled back by the coordinator's
//! generation-conditional rollback, and the step is recomputed with the
//! restored controller. Every promotion, rejection and rollback lands in the
//! hash-chained audit log.
//!
//! The result counts, not only the answers. As part of the shadow canary each
//! candidate drives a copy of the plant from fresh random starts to fresh
//! random targets, and must get there better than the running controller.
//! After a swap the replaced controller goes on driving such a copy, and when
//! the real one falls clearly behind it, the swap is undone. Both need a plant
//! that only computes. For one that acts on the outside world, such as a
//! robot, give a model of it in [`LiveConfig::model`].
//!
//! The plant is trusted host code: it is compiled and run, not gated.

use std::collections::{HashSet, VecDeque};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::codegen::hot_swap::HotSwapLease;
use crate::codegen::llvm_orc::{OrcJitEngine, OrcJitModule, RecordField};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};

use super::audit::EvolutionAuditLog;
use super::float_search::{self, FloatSearchConfig};
use super::judge::{Act, PolicyTrials};
use super::watch::Race;
use super::{
    compile_candidate, validate_reachable_safe_subset, ControlCanaryCase, EvolutionCoordinator,
    EvolutionError, EvolutionPolicy, PolicyAbi, PolicyInput, PolicyOutput, PromotionReceipt,
    TrustedConstitution,
};

/// Field names the plant's input and output records must have, in order.
pub const PLANT_INPUT_FIELDS: [&str; 4] = ["position", "velocity", "force", "dt"];
pub const PLANT_STATE_FIELDS: [&str; 2] = ["position", "velocity"];

pub struct LiveConfig {
    /// Compiled plant module exporting `plant(input) -> state`.
    pub plant: IrModule,
    /// The controller installed as generation 1.
    pub baseline: IrModule,
    /// Hand-written candidates `(name, source)`, offered in order.
    pub candidates: Vec<(String, String)>,
    pub cases: Vec<ControlCanaryCase>,
    pub constitution: TrustedConstitution,
    /// The constitution's actuator rating: a force must lie in `low..=high`.
    pub output_low: f64,
    pub output_high: f64,
    /// Setpoints, each held for `hold_seconds` of simulated time.
    pub setpoints: Vec<f64>,
    pub hold_seconds: f64,
    pub dt: f64,
    /// Simulated seconds between candidate offers.
    pub offer_every: f64,
    /// Also search for a control law on a worker thread and offer the winner.
    pub search: Option<FloatSearchConfig>,
    pub policy: EvolutionPolicy,
    /// Pace the loop to the wall clock (one `dt` per `dt`).
    pub realtime: bool,
    /// A model of the plant that only computes, for the fresh trials and the
    /// watch after a swap. Not needed when the plant itself only computes.
    pub model: Option<IrModule>,
    /// Fresh trials for each candidate; 0 for none.
    pub trials: usize,
    /// Repeats the tasks of an earlier run. Leave it out in service: known
    /// tasks can be learned by heart.
    pub trial_seed: Option<u64>,
    /// Undo a swap when the replaced controller would have done clearly better.
    pub watch_result: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveEventKind {
    Installed,
    Offered,
    Rejected,
    Promoted,
    RolledBack,
    Saturated,
    SearchFinished,
}

impl LiveEventKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Offered => "offered",
            Self::Rejected => "rejected",
            Self::Promoted => "promoted",
            Self::RolledBack => "rolled back",
            Self::Saturated => "saturated",
            Self::SearchFinished => "search finished",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LiveEvent {
    /// Simulated time, seconds.
    pub time: f64,
    pub kind: LiveEventKind,
    /// The candidate or generation concerned.
    pub subject: String,
    pub detail: String,
}

/// How the loop tracked one setpoint.
#[derive(Debug, Clone)]
pub struct Segment {
    pub target: f64,
    pub final_error: f64,
    /// When the cart settled for good (within 2% and slow), seconds into the segment.
    pub settled_after: Option<f64>,
    pub peak_force: f64,
    /// Generation active at the end of the segment.
    pub generation: u64,
}

#[derive(Debug, Clone)]
pub struct LiveReport {
    /// Sources generated by the search, in offer order. A queued source may
    /// not have been evaluated if the simulation ended before its offer.
    pub generated: Vec<(String, String)>,
    pub events: Vec<LiveEvent>,
    pub segments: Vec<Segment>,
    pub steps: usize,
    pub active_generation: u64,
    pub mean_call_ns: u128,
    pub worst_call_ns: u128,
}

impl LiveReport {
    pub fn count(&self, kind: LiveEventKind) -> usize {
        self.events.iter().filter(|e| e.kind == kind).count()
    }
}

fn invalid(detail: impl Into<String>) -> EvolutionError {
    EvolutionError::InvalidPolicy(detail.into())
}

/// Checks the plant exports `plant(PlantInput) -> PlantState` with the field
/// names [`PLANT_INPUT_FIELDS`] and [`PLANT_STATE_FIELDS`], all `f64`.
fn check_plant(plant: &IrModule) -> Result<(), EvolutionError> {
    let function = plant
        .functions()
        .iter()
        .find(|f| f.name == "plant")
        .ok_or_else(|| invalid("the plant module has no `plant` function"))?;
    let fields_of = |ty: &IrType, what: &str, expected: &[&str]| -> Result<(), EvolutionError> {
        let IrType::Struct { name, fields } = ty else {
            return Err(invalid(format!(
                "plant's {what} must be a record, found {ty}"
            )));
        };
        let names: Vec<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
        let all_f64 = fields
            .iter()
            .all(|(_, t)| matches!(t, IrType::Scalar(DType::F64)));
        if names != expected || !all_f64 {
            return Err(invalid(format!(
                "plant's {what} record {name} must have f64 fields {}, found {}",
                expected.join(", "),
                names.join(", ")
            )));
        }
        Ok(())
    };
    let [param] = function.params.as_slice() else {
        return Err(invalid("`plant` must take exactly one record"));
    };
    fields_of(&param.ty, "input", &PLANT_INPUT_FIELDS)?;
    fields_of(&function.return_ty, "result", &PLANT_STATE_FIELDS)
}

fn as_f64(field: &RecordField) -> f64 {
    match field {
        RecordField::F64(v) => *v,
        RecordField::I64(v) => *v as f64,
        RecordField::Bool(b) => f64::from(u8::from(*b)),
    }
}

/// One step of a plant: the new position and velocity.
fn step_plant(
    plant: &OrcJitModule,
    (x, v): (f64, f64),
    force: f64,
    dt: f64,
) -> Result<(f64, f64), EvolutionError> {
    let next = plant
        .call_record("plant", &[x, v, force, dt].map(RecordField::F64))
        .map_err(|e| EvolutionError::Runtime(format!("plant: {e}")))?;
    Ok((as_f64(&next[0]), as_f64(&next[1])))
}

/// What the actuator does with a command: it cannot go past its rating.
fn actuator(force: f64, low: f64, high: f64) -> f64 {
    if force.is_finite() {
        force.clamp(low, high)
    } else {
        0.0
    }
}

/// Fresh tasks on a copy of the plant: from a random place and speed to a
/// random target. The cost is the mean distance from the target.
struct PlantTrials {
    plant: Arc<OrcJitModule>,
    /// Where the track is used.
    from: f64,
    span: f64,
    speed: f64,
    steps: usize,
    dt: f64,
    low: f64,
    high: f64,
    trials: usize,
    seed: Option<u64>,
    /// The distance at each step of every run since the last `clear`.
    traces: Mutex<Vec<Vec<f64>>>,
}

impl PlantTrials {
    fn traces(&self) -> std::sync::MutexGuard<'_, Vec<Vec<f64>>> {
        self.traces.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn new_race(&self, limit: f64) -> Race {
        Race::new(0.01 * self.span, limit)
    }

    /// The race for a candidate that has just passed. It may fall behind for a
    /// while, as in its trials. Twice as far as there is too far: at least a
    /// twentieth and at most a quarter of the track for a whole hold time.
    fn race_after_trials(&self) -> Race {
        let most = self
            .traces()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[old, new]| {
                let mut race = self.new_race(f64::INFINITY);
                for (old, new) in old.iter().zip(new) {
                    race.step(*old, *new);
                }
                race.most()
            })
            .fold(0.0, f64::max);
        let whole = self.span * self.steps as f64;
        self.new_race((2.0 * most).clamp(0.05 * whole, 0.25 * whole))
    }
}

impl PolicyTrials for PlantTrials {
    fn trials(&self) -> usize {
        self.trials
    }

    fn fixed_seed(&self) -> Option<u64> {
        self.seed
    }

    fn check(&self, _: &IrModule, _: &EvolutionPolicy) -> Result<(), EvolutionError> {
        Ok(())
    }

    fn run(&self, seed: i64, act: &mut Act) -> Result<f64, EvolutionError> {
        let mut drawn = 0;
        // A number from 0 to 1.
        let mut random = || {
            drawn += 1;
            super::judge::trial_seed(seed as u64, drawn) as f64 / i64::MAX as f64
        };
        let target = self.from + self.span * random();
        let mut state = loop {
            let x = self.from + self.span * random();
            if (target - x).abs() >= 0.1 * self.span {
                break (x, self.speed * (2.0 * random() - 1.0));
            }
        };
        let mut trace = Vec::with_capacity(self.steps);
        for _ in 0..self.steps {
            let answer = act(&PolicyInput::F64(vec![target - state.0, state.1]))?;
            let PolicyOutput::F64(force) = answer else {
                return Err(EvolutionError::Runtime("the policy gave no f64".into()));
            };
            let force = actuator(force, self.low, self.high);
            state = step_plant(&self.plant, state, force, self.dt)?;
            trace.push((target - state.0).abs());
        }
        let cost = trace.iter().sum::<f64>() / self.steps as f64;
        self.traces().push(trace);
        Ok(cost)
    }
}

/// The replaced controller, driving a copy of the plant beside the real one.
struct Shadow {
    controller: HotSwapLease,
    state: (f64, f64),
    race: Race,
}

/// Runs the loop to the end of the setpoint schedule, reporting each event to
/// `on_event` as it happens.
pub fn run_live(
    config: LiveConfig,
    audit: &mut EvolutionAuditLog,
    on_event: impl FnMut(&LiveEvent),
) -> Result<LiveReport, EvolutionError> {
    run_live_with_hot_swap(
        config,
        audit,
        crate::codegen::hot_swap::HotSwapConfig::from_env(),
        on_event,
    )
}

/// Run the live control loop with an explicit hot-swap retention/archiving
/// configuration.
pub fn run_live_with_hot_swap(
    config: LiveConfig,
    audit: &mut EvolutionAuditLog,
    hot_swap: crate::codegen::hot_swap::HotSwapConfig,
    on_event: impl FnMut(&LiveEvent),
) -> Result<LiveReport, EvolutionError> {
    run_loop(config, audit, hot_swap, None, on_event)
}

/// Fit only on `training`, then offer both the raw and output-limited
/// solutions to the normal coordinator on the disjoint `config.cases`.
/// Neither candidate sees validation scores during generation.
///
/// # Errors
/// Rejects invalid splits before installing a baseline. Runtime and audit
/// failures propagate as in [`run_live_with_hot_swap`].
pub fn run_live_with_training(
    config: LiveConfig,
    audit: &mut EvolutionAuditLog,
    hot_swap: crate::codegen::hot_swap::HotSwapConfig,
    training: Vec<ControlCanaryCase>,
    on_event: impl FnMut(&LiveEvent),
) -> Result<LiveReport, EvolutionError> {
    if config.search.as_ref().map(|search| search.inputs) != Some(2) {
        return Err(invalid("separate training requires a two-input search"));
    }
    validate_split(&training, &config.cases)?;
    run_loop(config, audit, hot_swap, Some(training), on_event)
}

fn validate_split(
    training: &[ControlCanaryCase],
    validation: &[ControlCanaryCase],
) -> Result<(), EvolutionError> {
    let mut seen = HashSet::new();
    for (name, cases) in [("training", training), ("validation", validation)] {
        if cases.is_empty() {
            return Err(invalid(format!("{name} cases cannot be empty")));
        }
        for (index, case) in cases.iter().enumerate() {
            let [x, v] = case.inputs.as_slice() else {
                return Err(invalid(format!("{name} case {index} needs two inputs")));
            };
            if !x.is_finite() || !v.is_finite() || !case.expected.is_finite() {
                return Err(invalid(format!("non-finite {name} case {index}")));
            }
            // Positive and negative zero are the same observation.
            let key = |n: f64| if n == 0.0 { 0 } else { n.to_bits() };
            if !seen.insert((key(*x), key(*v))) {
                return Err(invalid(format!(
                    "duplicate or overlapping input at {name} case {index}"
                )));
            }
        }
    }
    Ok(())
}

fn run_loop(
    config: LiveConfig,
    audit: &mut EvolutionAuditLog,
    hot_swap: crate::codegen::hot_swap::HotSwapConfig,
    training: Option<Vec<ControlCanaryCase>>,
    mut on_event: impl FnMut(&LiveEvent),
) -> Result<LiveReport, EvolutionError> {
    if !matches!(config.policy.abi, PolicyAbi::ControlF64 { inputs: 2 }) {
        return Err(invalid(
            "evolve-live drives `policy(error: f64, velocity: f64) -> f64` (--abi f64:2)",
        ));
    }
    if !config.output_low.is_finite()
        || !config.output_high.is_finite()
        || config.output_low > config.output_high
    {
        return Err(invalid("output bounds must be finite and ordered"));
    }
    if config.setpoints.is_empty() || config.hold_seconds <= 0.0 || config.dt <= 0.0 {
        return Err(invalid(
            "give at least one setpoint, a positive hold time and a positive dt",
        ));
    }
    check_plant(&config.plant)?;
    // Each in an engine of its own: the plant and its model have the same names.
    let load = |module: &IrModule| {
        OrcJitEngine::new()
            .and_then(|engine| engine.load_module(module))
            .map(Arc::new)
            .map_err(|e| EvolutionError::Runtime(format!("plant: {e}")))
    };
    let plant = load(&config.plant)?;
    // Trials must not move a real machine, and must not depend on what an
    // earlier one left behind.
    let only_computes = |module: &IrModule| {
        module.state_vars().is_empty()
            && validate_reachable_safe_subset(module, &["plant".to_owned()]).is_ok()
    };
    let copy = match &config.model {
        Some(model) => {
            check_plant(model)?;
            if !only_computes(model) {
                return Err(invalid(
                    "the model of the plant must only compute: no input or output, and no top-level `var`",
                ));
            }
            Some(load(model)?)
        }
        None => only_computes(&config.plant).then(|| Arc::clone(&plant)),
    };
    let steps_per_segment = ((config.hold_seconds / config.dt).round() as usize).max(1);
    let places = || config.setpoints.iter().copied().chain([0.0]);
    let from = places().fold(f64::INFINITY, f64::min);
    let span = places().fold(f64::NEG_INFINITY, f64::max) - from;
    let span = if span > 0.0 { span } else { 1.0 };
    let trials = copy.map(|plant| {
        Arc::new(PlantTrials {
            plant,
            from,
            span,
            speed: span / config.hold_seconds,
            steps: steps_per_segment,
            dt: config.dt,
            low: config.output_low,
            high: config.output_high,
            trials: config.trials,
            seed: config.trial_seed,
            traces: Mutex::new(Vec::new()),
        })
    });

    let mut coordinator =
        EvolutionCoordinator::with_hot_swap_config(config.policy.clone(), hot_swap)?;
    if let Some(trials) = trials.as_ref().filter(|trials| trials.trials > 0) {
        coordinator = coordinator.with_trials(Arc::clone(trials) as Arc<dyn PolicyTrials>);
    }
    let function = config.policy.function.clone();
    let (low, high) = (config.output_low, config.output_high);
    let within = move |_: &[f64], force: f64| force >= low && force <= high;

    let mut events = Vec::new();
    let mut emit = |events: &mut Vec<LiveEvent>, event: LiveEvent| {
        on_event(&event);
        events.push(event);
    };

    let installed = coordinator.install_baseline(&config.baseline)?;
    emit(
        &mut events,
        LiveEvent {
            time: 0.0,
            kind: LiveEventKind::Installed,
            subject: format!("generation {}", installed.generation),
            detail: match &trials {
                None => "baseline controller; no fresh trials and no watch on the result, because the plant acts on the outside world: give a model of it".into(),
                Some(trials) => format!(
                    "baseline controller; {} fresh trials for each candidate, result {}watched after a swap",
                    trials.trials,
                    if config.watch_result { "" } else { "not " }
                ),
            },
        },
    );

    // The search runs beside the loop and hands back the rendered winner.
    let (search_tx, search_rx) = mpsc::channel();
    let mut generated = Vec::new();
    let mut searching = config.search.is_some();
    let split = training.is_some();
    if let Some(search) = config.search.clone() {
        let cases = training.unwrap_or_else(|| config.cases.clone());
        let validation_count = config.cases.len();
        let function = function.clone();
        std::thread::spawn(move || {
            let outcome = float_search::search(&search, &cases, |_| {})
                .map(|result| {
                    let law = result.best.to_iris_expr();
                    let mut detail = format!(
                        "{law}  (mean |error| {:.4} over {} cases, {} generations)",
                        result.score.mean_absolute_error,
                        cases.len(),
                        result.generations_run
                    );
                    let mut sources = vec![(
                        "searched".to_owned(),
                        result.best.to_iris_source(&function, 2),
                    )];
                    if split {
                        detail.push_str(&format!(
                            "; {validation_count} held-out cases; raw and bounded variants"
                        ));
                    }
                    // The same law, kept within the actuator's rating.
                    sources.push((
                        "searched_bounded".to_owned(),
                        result.best.bounded_source(&function, 2, low, high),
                    ));
                    (sources, detail)
                })
                .map_err(|e| e.to_string());
            let _ = search_tx.send(outcome);
        });
    }

    let mut queue: VecDeque<(String, String)> = config.candidates.iter().cloned().collect();
    let mut next_offer = config.offer_every;
    let mut current: Option<PromotionReceipt> = None;

    let mut shadow: Option<Shadow> = None;

    let total_steps = steps_per_segment * config.setpoints.len();
    let (mut x, mut v) = (0.0f64, 0.0f64);
    let mut segments = Vec::new();
    let (mut settled_at, mut peak) = (None::<usize>, 0.0f64);
    let (mut total_ns, mut worst_ns) = (0u128, 0u128);
    let wall_start = Instant::now();

    for step in 0..total_steps {
        let t = step as f64 * config.dt;
        let segment = step / steps_per_segment;
        let target = config.setpoints[segment];

        // A finished search jumps the queue. Paced to the wall clock, its
        // winner arrives whenever the worker finishes; in simulated time the
        // search has no duration of its own, so the loop waits for it at the
        // first offer point -- which also makes such a run reproducible.
        let searched = if !searching {
            None
        } else if config.realtime {
            match search_rx.try_recv() {
                Ok(outcome) => Some(outcome),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(invalid("search worker stopped"))
                }
            }
        } else if t >= config.offer_every {
            Some(
                search_rx
                    .recv()
                    .map_err(|_| invalid("search worker stopped"))?,
            )
        } else {
            None
        };
        if searched.is_some() {
            searching = false;
        }
        if let Some(outcome) = searched {
            match outcome {
                Ok((sources, detail)) => {
                    emit(
                        &mut events,
                        LiveEvent {
                            time: t,
                            kind: LiveEventKind::SearchFinished,
                            subject: "float search".into(),
                            detail,
                        },
                    );
                    generated = sources;
                    for pair in generated.iter().rev() {
                        queue.push_front(pair.clone());
                    }
                    next_offer = t;
                }
                Err(error) => emit(
                    &mut events,
                    LiveEvent {
                        time: t,
                        kind: LiveEventKind::Rejected,
                        subject: "float search".into(),
                        detail: error,
                    },
                ),
            }
        }

        if t >= next_offer {
            if let Some((name, source)) = queue.pop_front() {
                emit(
                    &mut events,
                    LiveEvent {
                        time: t,
                        kind: LiveEventKind::Offered,
                        subject: name.clone(),
                        detail: format!("{} bytes of IRIS", source.len()),
                    },
                );
                let replaced = coordinator
                    .hot_swap()
                    .lease(&function)
                    .map_err(|e| EvolutionError::Runtime(e.to_string()))?;
                if let Some(trials) = &trials {
                    trials.traces().clear();
                }
                let outcome = compile_candidate(&source, &name).and_then(|module| {
                    coordinator.evaluate_and_promote_control(
                        &source,
                        &module,
                        &config.cases,
                        &config.constitution,
                        within,
                        Some(audit),
                    )
                });
                match outcome {
                    Ok(receipt) => {
                        emit(
                            &mut events,
                            LiveEvent {
                                time: t,
                                kind: LiveEventKind::Promoted,
                                subject: name,
                                detail: (if split {
                                    let scale =
                                        super::F64_ERROR_SCALE * receipt.canary.cases as f64;
                                    format!(
                                        "generation {} after {}/7 gates (held-out mean absolute error {:.5} -> {:.5}, improved {}/{})",
                                        receipt.swap.generation, receipt.gates.len(),
                                        receipt.canary.baseline_absolute_error as f64 / scale,
                                        receipt.canary.candidate_absolute_error as f64 / scale,
                                        receipt.canary.improved_cases, receipt.canary.cases
                                    )
                                } else {
                                    format!(
                                        "generation {} after {}/7 gates (canary error {} -> {})",
                                        receipt.swap.generation,
                                        receipt.gates.len(),
                                        receipt.canary.baseline_absolute_error,
                                        receipt.canary.candidate_absolute_error
                                    )
                                }) + &receipt
                                    .fresh
                                    .as_ref()
                                    .map_or_else(String::new, |fresh| format!("; {fresh}")),
                            },
                        );
                        shadow = trials
                            .as_ref()
                            .filter(|_| config.watch_result)
                            .map(|trials| Shadow {
                                controller: replaced,
                                state: (x, v),
                                race: trials.race_after_trials(),
                            });
                        current = Some(receipt);
                    }
                    Err(error) => emit(
                        &mut events,
                        LiveEvent {
                            time: t,
                            kind: LiveEventKind::Rejected,
                            subject: name,
                            detail: match &error {
                                EvolutionError::Gate {
                                    gate: super::EvolutionGate::SafetyConstitution,
                                    detail,
                                } if split => format!(
                                    "safety_constitution: {detail}. Allowed range [{low}, {high}]."
                                ),
                                _ => error.to_string(),
                            },
                        },
                    ),
                }
                next_offer = t + config.offer_every;
            }
        }

        let inputs = [target - x, v];
        let mut force = {
            let lease = coordinator
                .hot_swap()
                .lease(&function)
                .map_err(|e| EvolutionError::Runtime(e.to_string()))?;
            let started = Instant::now();
            let force = lease
                .call_f64_n(&inputs)
                .map_err(|e| EvolutionError::Runtime(e.to_string()))?;
            let elapsed = started.elapsed().as_nanos();
            total_ns += elapsed;
            worst_ns = worst_ns.max(elapsed);
            force
        };
        if !(force.is_finite() && within(&inputs, force)) {
            let generation = coordinator
                .hot_swap()
                .active_generation(&function)
                .unwrap_or(0);
            let rolled_back = match current.take() {
                Some(receipt) => coordinator.observe_or_rollback_control(
                    &receipt,
                    &inputs,
                    force,
                    within,
                    Some(audit),
                )?,
                None => false,
            };
            if rolled_back {
                shadow = None;
                let restored = coordinator
                    .hot_swap()
                    .active_generation(&function)
                    .unwrap_or(0);
                emit(&mut events, LiveEvent {
                    time: t,
                    kind: LiveEventKind::RolledBack,
                    subject: format!("generation {generation}"),
                    detail: format!(
                        "commanded {force:.3} at error {:.3}, velocity {:.3}: outside [{low}, {high}]; generation {restored} restored",
                        inputs[0], inputs[1]
                    ),
                });
                let lease = coordinator
                    .hot_swap()
                    .lease(&function)
                    .map_err(|e| EvolutionError::Runtime(e.to_string()))?;
                force = lease
                    .call_f64_n(&inputs)
                    .map_err(|e| EvolutionError::Runtime(e.to_string()))?;
            }
            if !(force.is_finite() && within(&inputs, force)) {
                // The actuator saturates; the trusted bound, not the controller, decides.
                let limited = actuator(force, low, high);
                emit(
                    &mut events,
                    LiveEvent {
                        time: t,
                        kind: LiveEventKind::Saturated,
                        subject: format!(
                            "generation {}",
                            coordinator
                                .hot_swap()
                                .active_generation(&function)
                                .unwrap_or(0)
                        ),
                        detail: format!("commanded {force:.3}, applied {limited:.3}"),
                    },
                );
                force = limited;
            }
        }

        let in_segment = step - segment * steps_per_segment;
        if let Some(shadow) = shadow.as_mut().filter(|_| in_segment == 0) {
            // Each new target is a new race from the same place.
            shadow.state = (x, v);
        }
        (x, v) = step_plant(&plant, (x, v), force, config.dt)?;
        peak = peak.max(force.abs());

        let error = target - x;
        let settled = error.abs() < 0.02 * target.abs().max(1.0) && v.abs() < 0.05;
        settled_at = match (settled, settled_at) {
            (true, None) => Some(in_segment),
            (false, Some(_)) => None,
            (_, kept) => kept,
        };
        if in_segment + 1 == steps_per_segment {
            segments.push(Segment {
                target,
                final_error: error,
                settled_after: settled_at.map(|s| s as f64 * config.dt),
                peak_force: peak,
                generation: coordinator
                    .hot_swap()
                    .active_generation(&function)
                    .unwrap_or(0),
            });
            settled_at = None;
            peak = 0.0;
        }

        // Would the controller that was replaced have done better?
        let too_far_behind = match (&mut shadow, &trials) {
            (Some(shadow), Some(trials)) => {
                let old = shadow
                    .controller
                    .call_f64_n(&[target - shadow.state.0, shadow.state.1])
                    .map_err(|e| EvolutionError::Runtime(e.to_string()))?;
                let old = actuator(old, low, high);
                shadow.state = step_plant(&trials.plant, shadow.state, old, config.dt)?;
                let distance = (target - shadow.state.0).abs();
                shadow.race.step(distance, error.abs()).then_some(distance)
            }
            _ => None,
        };
        if let Some(distance) = too_far_behind {
            shadow = None;
            if let Some(receipt) = current.take() {
                let detail = format!(
                    "the result got worse: {:.3} from the target, where the controller before would be {distance:.3} from it",
                    error.abs()
                );
                let restored = coordinator.roll_back_for_result(&receipt, &detail, Some(audit))?;
                emit(
                    &mut events,
                    LiveEvent {
                        time: t,
                        kind: LiveEventKind::RolledBack,
                        subject: format!("generation {}", receipt.swap.generation),
                        detail: format!("{detail}; generation {restored} restored"),
                    },
                );
            }
        }

        if config.realtime {
            let due = Duration::from_secs_f64((step + 1) as f64 * config.dt);
            if let Some(wait) = due.checked_sub(wall_start.elapsed()) {
                std::thread::sleep(wait);
            }
        }
    }

    Ok(LiveReport {
        generated,
        events,
        segments,
        steps: total_steps,
        active_generation: coordinator
            .hot_swap()
            .active_generation(&function)
            .unwrap_or(0),
        mean_call_ns: total_ns / total_steps.max(1) as u128,
        worst_call_ns: worst_ns,
    })
}

#[cfg(test)]
mod tests {
    use super::{validate_split, ControlCanaryCase};

    fn sample(x: f64) -> ControlCanaryCase {
        ControlCanaryCase {
            inputs: vec![x, 1.0],
            expected: x,
        }
    }

    #[test]
    fn split_excludes_duplicate_inputs_even_with_different_labels_or_signed_zero() {
        let mut other = sample(-0.0);
        other.expected = 42.0;
        assert!(validate_split(&[sample(0.0)], &[other]).is_err());
        assert!(validate_split(&[sample(1.0)], &[sample(2.0), sample(2.0)]).is_err());
        assert!(validate_split(&[sample(1.0)], &[sample(2.0)]).is_ok());
    }

    #[test]
    fn split_requires_two_nonempty_finite_datasets_with_matching_arity() {
        let valid = [sample(1.0)];
        assert!(validate_split(&valid, &[]).is_err());
        assert!(validate_split(&[], &valid).is_err());
        assert!(validate_split(&valid, &[sample(f64::NAN)]).is_err());
        let mut wrong = sample(2.0);
        wrong.inputs.pop();
        assert!(validate_split(&[wrong], &valid).is_err());
    }
}
