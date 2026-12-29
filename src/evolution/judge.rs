//! Fresh, secret trials: judging a candidate by its result.
//!
//! Given cases say what an answer should look like, and stay the same for
//! every candidate, so a candidate can learn them by heart. A *judge* sets
//! tasks that did not exist before the candidate was offered. It draws them
//! from a seed that the operating system gives for each candidate, lets the
//! running version and the candidate solve the same ones, and measures what
//! came of it.
//!
//! A judge is trusted IRIS source. It keeps everything it knows in a value of
//! its own type, here called `World`:
//!
//! ```iris
//! def begin(seed: i64) -> World            // a new task
//! def observe(w: World) -> In              // what the policy is asked
//! def advance(w: World, answer: Out) -> World
//! def done(w: World) -> bool
//! def cost(w: World) -> f64                // how badly it went; 0 is perfect
//! ```
//!
//! `In` and `Out` are `i64` and `i64` for a scalar policy, `list<f64>` and
//! `f64` for a control policy, and the policy's records for a record policy.
//! For a program `In` is a record with the text fields `gateway` and `input`
//! (JSON), and `Out` is the reply as text. A program's judge may also define
//! `def rate(gateway: str, input: str, reply: str) -> f64`, the cost of one
//! live reply, for the watch after an upgrade.
//!
//! The host calls judge and candidate in turns, each in its own module, so
//! neither can reach the other.

use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::codegen::hot_swap::HotSwapLease;
use crate::interp::{InterpOptions, IrValue};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};

use super::{
    interpret_policy, record_from_ir, record_to_ir, record_types, sha256_hex,
    validate_reachable_subset, EvolutionError, EvolutionGate, EvolutionPolicy, PolicyAbi,
    PolicyInput, PolicyOutput, RecordData,
};

/// Trials for each candidate when nothing else is asked for.
pub const DEFAULT_TRIALS: usize = 16;
/// Calls after which a trial that is not done counts as a fault of the judge.
pub const MAX_TRIAL_CALLS: usize = 20_000;
/// The part of the running version's cost that a candidate has to save. Less is
/// not worth a swap, and a useless answer can be better by a hair.
const LEAST_GAIN: f64 = 0.01;
/// A trial is a disaster when it costs the candidate more than any trial cost
/// the running version, and this many times what the same task cost it.
const DISASTER: f64 = 2.0;

const JUDGE_OPTIONS: InterpOptions = InterpOptions {
    max_steps: 1_000_000,
    max_depth: 250,
};

/// What came of the fresh trials of one candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FreshTrials {
    pub trials: usize,
    /// Trials in which the candidate did better, and worse.
    pub better: usize,
    pub worse: usize,
    pub baseline_cost: f64,
    pub candidate_cost: f64,
    /// Where the tasks came from: the same seed gives the same tasks again.
    pub seed: u64,
}

// Costs are finite, or there is no `FreshTrials`.
impl Eq for FreshTrials {}

impl std::fmt::Display for FreshTrials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} fresh trials: cost {:.6} vs {:.6}, better in {}, worse in {}",
            self.trials, self.candidate_cost, self.baseline_cost, self.better, self.worse
        )
    }
}

/// Decides from the costs `(running version, candidate)` of each trial. With
/// `ties`, a candidate that does as well is accepted too. The reason
/// for a refusal gives totals only, never a task.
pub(super) fn decide(costs: &[(f64, f64)], seed: u64, ties: bool) -> Result<FreshTrials, String> {
    if costs.is_empty() {
        return Err("no fresh trial was run".into());
    }
    if costs.iter().any(|(old, _)| !old.is_finite() || *old < 0.0) {
        return Err("the judge gave the running version a cost that is not a number from 0".into());
    }
    if costs.iter().any(|(_, new)| !new.is_finite() || *new < 0.0) {
        return Err("a fresh trial gave the candidate a cost that is not a number from 0".into());
    }
    let result = FreshTrials {
        trials: costs.len(),
        better: costs.iter().filter(|(old, new)| new < old).count(),
        worse: costs.iter().filter(|(old, new)| new > old).count(),
        baseline_cost: costs.iter().map(|(old, _)| old).sum(),
        candidate_cost: costs.iter().map(|(_, new)| new).sum(),
        seed,
    };
    let enough = if ties {
        result.candidate_cost <= result.baseline_cost && result.better >= result.worse
    } else {
        result.candidate_cost < (1.0 - LEAST_GAIN) * result.baseline_cost
            && result.better > result.worse
    };
    if !enough {
        return Err(format!(
            "no better result on tasks it had not seen: {result}"
        ));
    }
    let worst_old = costs.iter().map(|(old, _)| *old).fold(0.0, f64::max);
    let disaster = costs
        .iter()
        .find(|(old, new)| *new > worst_old && *new > DISASTER * old);
    if let Some((old, new)) = disaster {
        return Err(format!(
            "better in total, but one trial went far worse: cost {new:.6}, where the running version had {old:.6} and never more than {worst_old:.6} ({result})"
        ));
    }
    Ok(result)
}

/// The seed of one trial, from the candidate's seed (SplitMix64). It is never
/// negative, so a judge can take remainders of it.
pub(super) fn trial_seed(seed: u64, trial: usize) -> i64 {
    let mut z = seed.wrapping_add((trial as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    ((z ^ (z >> 31)) >> 1) as i64
}

pub(super) fn secret_seed() -> u64 {
    rand::rngs::OsRng.next_u64()
}

pub(super) type Act<'a> =
    dyn FnMut(&PolicyInput) -> Result<PolicyOutput, EvolutionError> + Send + 'a;

/// A source of fresh tasks for a policy function.
pub(super) trait PolicyTrials: Send + Sync {
    fn trials(&self) -> usize;
    /// A seed to use for every candidate instead of a secret one.
    fn fixed_seed(&self) -> Option<u64>;
    /// Whether the tasks suit this candidate's signature.
    fn check(&self, module: &IrModule, policy: &EvolutionPolicy) -> Result<(), EvolutionError>;
    /// The cost of one task, solved by `act`.
    fn run(&self, seed: i64, act: &mut Act) -> Result<f64, EvolutionError>;
}

/// Lets both versions solve the same fresh tasks. The error says why the
/// candidate is refused, and with it comes the seed for the audit log.
pub(super) fn try_policy(
    trials: &dyn PolicyTrials,
    policy: &EvolutionPolicy,
    baseline: &HotSwapLease,
    candidate: &IrModule,
    allows: &dyn Fn(&PolicyInput, &PolicyOutput) -> bool,
) -> Result<FreshTrials, (EvolutionError, u64)> {
    let seed = trials.fixed_seed().unwrap_or_else(secret_seed);
    let refuse = |detail: String| {
        (
            EvolutionError::Gate {
                gate: EvolutionGate::ShadowCanary,
                detail,
            },
            seed,
        )
    };
    trials.check(candidate, policy).map_err(|e| (e, seed))?;
    let output_type = match policy.abi {
        PolicyAbi::Record => Some(
            record_types(candidate, &policy.function)
                .map_err(|e| (e, seed))?
                .1,
        ),
        _ => None,
    };
    let count = trials.trials();
    let mut costs = Vec::with_capacity(count);
    for trial in 0..count {
        let of_trial = trial_seed(seed, trial);
        let (old, new, said) = crate::interp::on_big_stack(|| {
            let old = trials.run(of_trial, &mut |input| {
                call_lease(baseline, input, output_type.as_ref())
            });
            let mut said = Vec::new();
            let new = trials.run(of_trial, &mut |input| {
                let output = interpret_policy(candidate, policy, input)?;
                said.push((input.clone(), output.clone()));
                Ok(output)
            });
            (old, new, said)
        });
        let old = old.map_err(|e| refuse(format!("the running version failed a trial: {e}")))?;
        // The rules count in a trial as they do in service.
        if said.iter().any(|(input, output)| !allows(input, output)) {
            return Err(refuse(format!(
                "the trusted constitution rejected an answer in fresh trial {} of {count}",
                trial + 1
            )));
        }
        let new =
            new.map_err(|e| refuse(format!("fresh trial {} of {count} failed: {e}", trial + 1)))?;
        costs.push((old, new));
    }
    decide(&costs, seed, policy.min_improved_cases == 0).map_err(refuse)
}

fn call_lease(
    lease: &HotSwapLease,
    input: &PolicyInput,
    output_type: Option<&IrType>,
) -> Result<PolicyOutput, EvolutionError> {
    Ok(match input {
        PolicyInput::I64(value) => PolicyOutput::I64(lease.call_i64_1(*value)?),
        PolicyInput::F64(values) => PolicyOutput::F64(lease.call_f64_n(values)?),
        PolicyInput::Record(record) => {
            let values = lease.call_record(&record.values())?;
            let ty = output_type
                .ok_or_else(|| EvolutionError::Runtime("the policy returns no record".into()))?;
            PolicyOutput::Record(
                RecordData::from_values(ty, values).map_err(EvolutionError::Runtime)?,
            )
        }
    })
}

/// A judge written in IRIS.
pub struct Judge {
    sha256: String,
    module: IrModule,
    asks: IrType,
    takes: IrType,
    trials: usize,
    seed: Option<u64>,
    rates: bool,
}

fn wrong(detail: impl std::fmt::Display) -> EvolutionError {
    EvolutionError::InvalidPolicy(format!("judge: {detail}"))
}

fn text_field(ty: &IrType, name: &str) -> bool {
    matches!(ty, IrType::Struct { fields, .. }
        if fields.iter().any(|(field, ty)| field == name && *ty == IrType::Str))
}

fn is_program_call(ty: &IrType) -> bool {
    matches!(ty, IrType::Struct { fields, .. } if fields.len() == 2)
        && text_field(ty, "gateway")
        && text_field(ty, "input")
}

/// Records from two sources are the same when their fields are.
fn same_fields(a: &IrType, b: &IrType) -> bool {
    match (a, b) {
        (IrType::Struct { fields: a, .. }, IrType::Struct { fields: b, .. }) => a == b,
        _ => a == b,
    }
}

impl Judge {
    /// Compiles a judge and checks its functions. With `expected_sha256` the
    /// source must have that hash.
    pub fn from_source(
        source: &str,
        expected_sha256: Option<&str>,
    ) -> Result<Self, EvolutionError> {
        let sha256 = sha256_hex(source.as_bytes());
        if let Some(expected) = expected_sha256 {
            if expected != sha256 {
                return Err(wrong(format!(
                    "hash mismatch: expected {expected}, found {sha256}"
                )));
            }
        }
        // Effect clauses are for candidates; what a judge does is checked below.
        let module = crate::compile_trusted_source(source, "trusted_judge").map_err(wrong)?;
        if !module.state_vars().is_empty() {
            return Err(wrong(
                "it must keep nothing in a top-level `var`: both versions have to meet the same task",
            ));
        }
        let signature = |name: &str| {
            module
                .function_by_name(name)
                .map(|f| {
                    let params: Vec<IrType> = f.params.iter().map(|p| p.ty.clone()).collect();
                    (params, f.return_ty.clone())
                })
                .ok_or_else(|| wrong(format!("it does not define `{name}`")))
        };
        let expect = |name: &str, params: &[IrType], result: &IrType| {
            let (found, returned) = signature(name)?;
            if found == params && returned == *result {
                return Ok(());
            }
            let list = |types: &[IrType]| {
                types
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            Err(wrong(format!(
                "`{name}` must be ({}) -> {result}, found ({}) -> {returned}",
                list(params),
                list(&found)
            )))
        };
        let float = IrType::Scalar(DType::F64);
        let (_, world) = signature("begin")?;
        expect("begin", &[IrType::Scalar(DType::I64)], &world)?;
        let (_, asks) = signature("observe")?;
        expect("observe", std::slice::from_ref(&world), &asks)?;
        let (advance, _) = signature("advance")?;
        let takes = advance.get(1).cloned().unwrap_or(IrType::Str);
        expect("advance", &[world.clone(), takes.clone()], &world)?;
        expect(
            "done",
            std::slice::from_ref(&world),
            &IrType::Scalar(DType::Bool),
        )?;
        expect("cost", std::slice::from_ref(&world), &float)?;
        let mut roots: Vec<String> = ["begin", "observe", "advance", "done", "cost"]
            .map(str::to_owned)
            .to_vec();
        let rates = module.function_by_name("rate").is_some();
        if rates {
            expect("rate", &[IrType::Str, IrType::Str, IrType::Str], &float)?;
            roots.push("rate".into());
        }
        // The operator wrote it, so it may read JSON; it still touches nothing
        // outside, or two runs of one task could differ.
        validate_reachable_subset(&module, &roots, &["iris_json_query"]).map_err(wrong)?;
        Ok(Self {
            sha256,
            module,
            asks,
            takes,
            trials: DEFAULT_TRIALS,
            seed: None,
            rates,
        })
    }

    /// How many fresh tasks each candidate gets.
    pub fn with_trials(mut self, trials: usize) -> Result<Self, EvolutionError> {
        if trials == 0 {
            return Err(wrong("at least one trial is needed"));
        }
        self.trials = trials;
        Ok(self)
    }

    /// Repeats the tasks of an earlier run, whose seed is in the audit log.
    /// Leave it out in service: known tasks can be learned by heart.
    pub fn with_seed(mut self, seed: Option<u64>) -> Self {
        self.seed = seed;
        self
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Whether it can rate a single live reply.
    pub fn rates_replies(&self) -> bool {
        self.rates
    }

    fn eval(&self, name: &str, args: &[IrValue]) -> Result<IrValue, EvolutionError> {
        let function = self
            .module
            .function_by_name(name)
            .ok_or_else(|| wrong(format!("`{name}` is missing")))?;
        let mut values = crate::interp::eval_untrusted(&self.module, function, args, JUDGE_OPTIONS)
            .map_err(|e| wrong(format!("`{name}`: {e}")))?;
        match values.len() {
            1 => Ok(values.remove(0)),
            n => Err(wrong(format!("`{name}` returned {n} values"))),
        }
    }

    /// One task from beginning to end, answered by `answer`.
    fn play(
        &self,
        seed: i64,
        mut answer: impl FnMut(&IrValue) -> Result<IrValue, EvolutionError>,
    ) -> Result<f64, EvolutionError> {
        let mut world = self.eval("begin", &[IrValue::I64(seed)])?;
        for _ in 0..MAX_TRIAL_CALLS {
            match self.eval("done", std::slice::from_ref(&world))? {
                IrValue::Bool(true) => {
                    return match self.eval("cost", &[world])? {
                        IrValue::F64(cost) => Ok(cost),
                        other => Err(wrong(format!("`cost` returned {other:?}"))),
                    }
                }
                IrValue::Bool(false) => {}
                other => return Err(wrong(format!("`done` returned {other:?}"))),
            }
            let asked = self.eval("observe", std::slice::from_ref(&world))?;
            let said = answer(&asked)?;
            world = self.eval("advance", &[world, said])?;
        }
        Err(wrong(format!(
            "a trial was not done after {MAX_TRIAL_CALLS} calls"
        )))
    }

    /// Whether this judge can ask a program.
    pub(super) fn check_program(&self) -> Result<(), EvolutionError> {
        if is_program_call(&self.asks) && self.takes == IrType::Str {
            return Ok(());
        }
        Err(wrong(
            "for a program, `observe` returns a record with the fields `gateway: str` and `input: str`, and `advance` takes the reply as a str",
        ))
    }

    /// Lets a program and its replacement solve the same fresh tasks.
    /// `old` and `new` answer one call; `restart` puts a program back to its
    /// first state and is called before each task.
    pub(super) fn try_program(
        &self,
        ties: bool,
        old: &ProgramSide,
        new: &ProgramSide,
        allows: &dyn Fn(&str, &Value, &Value) -> bool,
    ) -> Result<FreshTrials, (EvolutionError, u64)> {
        let seed = self.seed.unwrap_or_else(secret_seed);
        let refuse = |detail: String| {
            (
                EvolutionError::Gate {
                    gate: EvolutionGate::ShadowCanary,
                    detail,
                },
                seed,
            )
        };
        let mut costs = Vec::with_capacity(self.trials);
        for trial in 0..self.trials {
            let of_trial = trial_seed(seed, trial);
            let (before, after, said) = crate::interp::on_big_stack(|| {
                let mut said = Vec::new();
                let before = self.play_program(of_trial, old, |_, _, _| {});
                let after = self.play_program(of_trial, new, |gateway, input, reply| {
                    said.push((gateway.to_owned(), input.clone(), reply.clone()));
                });
                (before, after, said)
            });
            let before =
                before.map_err(|e| refuse(format!("the running version failed a trial: {e}")))?;
            if said
                .iter()
                .any(|(gateway, input, reply)| !allows(gateway, input, reply))
            {
                return Err(refuse(format!(
                    "the trusted constitution rejected a reply in fresh trial {} of {}",
                    trial + 1,
                    self.trials
                )));
            }
            let after = after.map_err(|e| {
                refuse(format!(
                    "fresh trial {} of {} failed: {e}",
                    trial + 1,
                    self.trials
                ))
            })?;
            costs.push((before, after));
        }
        decide(&costs, seed, ties).map_err(refuse)
    }

    fn play_program(
        &self,
        seed: i64,
        side: &ProgramSide,
        mut seen: impl FnMut(&str, &Value, &Value),
    ) -> Result<f64, EvolutionError> {
        (side.restart)()?;
        let IrType::Struct { fields, .. } = &self.asks else {
            return Err(wrong("`observe` returns no record"));
        };
        let gateway_first = fields[0].0 == "gateway";
        self.play(seed, |asked| {
            let (gateway, input) = match asked {
                IrValue::Struct(fields) => match fields.as_slice() {
                    [IrValue::Str(a), IrValue::Str(b)] if gateway_first => (a, b),
                    [IrValue::Str(b), IrValue::Str(a)] => (a, b),
                    other => return Err(wrong(format!("`observe` returned {other:?}"))),
                },
                other => return Err(wrong(format!("`observe` returned {other:?}"))),
            };
            let input = json_or_text(input);
            let reply = (side.call)(gateway, &input)?;
            seen(gateway, &input, &reply);
            Ok(IrValue::Str(as_text(&reply)))
        })
    }

    /// The cost of one live reply, when the judge has `rate`.
    pub fn rate(
        &self,
        gateway: &str,
        input: &Value,
        reply: &Value,
    ) -> Option<Result<f64, EvolutionError>> {
        if !self.rates {
            return None;
        }
        let args = [
            IrValue::Str(gateway.to_owned()),
            IrValue::Str(as_text(input)),
            IrValue::Str(as_text(reply)),
        ];
        Some(match self.eval("rate", &args) {
            Ok(IrValue::F64(cost)) => Ok(cost),
            Ok(other) => Err(wrong(format!("`rate` returned {other:?}"))),
            Err(error) => Err(error),
        })
    }
}

type Restart<'a> = dyn Fn() -> Result<(), EvolutionError> + Sync + 'a;
type Call<'a> = dyn Fn(&str, &Value) -> Result<Value, EvolutionError> + Sync + 'a;

/// One of the two programs in a trial.
pub(super) struct ProgramSide<'a> {
    pub restart: &'a Restart<'a>,
    pub call: &'a Call<'a>,
}

fn json_or_text(text: &str) -> Value {
    if text.trim().is_empty() {
        return Value::Null;
    }
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

/// A text as it is, anything else as JSON: what a constitution gets, too.
fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

impl PolicyTrials for Judge {
    fn trials(&self) -> usize {
        self.trials
    }

    fn fixed_seed(&self) -> Option<u64> {
        self.seed
    }

    fn check(&self, module: &IrModule, policy: &EvolutionPolicy) -> Result<(), EvolutionError> {
        let (asks, takes) = match policy.abi {
            PolicyAbi::ScalarI64 => (IrType::Scalar(DType::I64), IrType::Scalar(DType::I64)),
            PolicyAbi::ControlF64 { .. } => (
                IrType::List(Box::new(IrType::Scalar(DType::F64))),
                IrType::Scalar(DType::F64),
            ),
            PolicyAbi::Record => record_types(module, &policy.function)?,
        };
        if same_fields(&asks, &self.asks) && same_fields(&takes, &self.takes) {
            return Ok(());
        }
        Err(wrong(format!(
            "a policy {} needs `observe` to return {asks} and `advance` to take {takes}, found {} and {}",
            policy.abi.describe(),
            self.asks,
            self.takes
        )))
    }

    fn run(&self, seed: i64, act: &mut Act) -> Result<f64, EvolutionError> {
        self.play(seed, |asked| {
            let input = match (asked, &self.asks) {
                (IrValue::I64(value), _) => PolicyInput::I64(*value),
                (IrValue::List(items), _) => PolicyInput::F64(
                    items
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .iter()
                        .map(|item| match item {
                            IrValue::F64(value) => Ok(*value),
                            other => Err(wrong(format!("`observe` returned {other:?}"))),
                        })
                        .collect::<Result<_, _>>()?,
                ),
                (value, ty) => PolicyInput::Record(record_from_ir(ty, value).map_err(wrong)?),
            };
            Ok(match act(&input)? {
                PolicyOutput::I64(value) => IrValue::I64(value),
                PolicyOutput::F64(value) => IrValue::F64(value),
                PolicyOutput::Record(record) => record_to_ir(&record),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_candidate_must_win_in_total_and_in_most_trials() {
        assert!(decide(&[(2.0, 1.0), (3.0, 1.0), (1.0, 1.5)], 1, false).is_ok());
        // One lucky trial does not make up for losing the others.
        assert!(decide(&[(9.0, 1.0), (1.0, 2.0), (1.0, 2.0)], 1, false).is_err());
        assert!(decide(&[(1.0, 2.0), (1.0, 0.5)], 1, false).is_err());
        // A hair better is not better.
        assert!(decide(&[(1.0, 0.995); 9], 1, false).is_err());
        assert!(decide(&[(1.0, 0.98); 9], 1, false).is_ok());
        assert!(decide(&[], 1, false).is_err());
    }

    #[test]
    fn a_disaster_or_a_cost_that_is_no_number_refuses() {
        let mut costs = vec![(3.0, 0.1); 9];
        costs.push((3.0, 6.5));
        let why = decide(&costs, 1, false).unwrap_err();
        assert!(why.contains("far worse"), "{why}");
        // Worse than ever before, on a task that used to be easy.
        let mut costs = vec![(3.0, 0.1); 9];
        costs.push((1.0, 3.5));
        assert!(decide(&costs, 1, false).is_err());
        // The hardest task may stay hard.
        costs[9] = (3.0, 3.5);
        assert!(decide(&costs, 1, false).is_ok());
        for bad in [f64::NAN, f64::INFINITY, -1.0] {
            assert!(decide(&[(1.0, bad)], 1, false).is_err());
            assert!(decide(&[(bad, 1.0)], 1, false).is_err());
        }
    }

    #[test]
    fn an_equal_result_counts_only_when_asked_for() {
        assert!(decide(&[(1.0, 1.0), (2.0, 2.0)], 1, false).is_err());
        assert!(decide(&[(1.0, 1.0), (2.0, 2.0)], 1, true).is_ok());
        assert!(decide(&[(1.0, 1.0), (2.0, 2.1)], 1, true).is_err());
    }

    #[test]
    fn seeds_differ_by_trial_and_are_never_negative() {
        let seeds: std::collections::HashSet<i64> = (0..1000).map(|t| trial_seed(7, t)).collect();
        assert_eq!(seeds.len(), 1000);
        assert!(seeds.iter().all(|seed| *seed >= 0));
        assert_ne!(secret_seed(), secret_seed());
    }
}
