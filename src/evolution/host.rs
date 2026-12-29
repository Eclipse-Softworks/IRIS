//! The hosts behind `std.evolve`: a table of coordinators by handle, with JSON
//! in and out. The interpreter calls it directly, and programs that stand on
//! their own through the library `iris_evolve_host`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

use super::audit::{read_verified_records, EvolutionAuditLog};
use super::constitution::CompiledConstitution;
use super::judge::Judge;
use super::manifest::ProgramManifest;
use super::program::{ProgramCoordinator, ProgramPolicy, ProgramPromotionReceipt, Scenario};
use super::watch::OutcomeWatch;
use super::{compile_candidate, sha256_hex, EvolutionError, TrustedConstitution};

struct HostEntry {
    coordinator: ProgramCoordinator,
    constitution: TrustedConstitution,
    compiled_constitution: Option<CompiledConstitution>,
    scenarios: Vec<Scenario>,
    audit: EvolutionAuditLog,
    promotions: Vec<ProgramPromotionReceipt>,
    upgrades: usize,
    watch: OutcomeWatch,
}

impl HostEntry {
    fn running(&self) -> Result<u64, String> {
        self.coordinator
            .lease()
            .map(|lease| lease.generation())
            .map_err(|e| e.to_string())
    }

    /// Notes a cost, and undoes the last upgrade when it made things worse.
    /// Returns the reason when that happened.
    fn outcome(&mut self, generation: u64, cost: f64) -> Result<Option<String>, String> {
        let Some(reason) = self.watch.record(generation, cost)? else {
            return Ok(None);
        };
        let Some(receipt) = self.promotions.pop() else {
            return Ok(None);
        };
        match self.coordinator.rollback_carrying_state(&receipt) {
            Ok((restored, handoff)) => {
                self.watch.rolled_back(restored);
                let event = receipt.undone_event(restored, &handoff, &reason);
                self.audit.append(event).map_err(|e| e.to_string())?;
                Ok(Some(reason))
            }
            Err(e) => {
                self.promotions.push(receipt);
                Err(e.to_string())
            }
        }
    }
}

static NEXT_ID: AtomicI64 = AtomicI64::new(1);
static HOSTS: OnceLock<Mutex<HashMap<i64, Arc<Mutex<HostEntry>>>>> = OnceLock::new();

fn hosts() -> &'static Mutex<HashMap<i64, Arc<Mutex<HostEntry>>>> {
    HOSTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn open(
    manifest_json: &str,
    baseline_source: &str,
    constitution_text: &str,
    scenarios_json: &str,
    audit_path: &str,
) -> i64 {
    let manifest = match serde_json::from_str::<ProgramManifest>(manifest_json) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[std.evolve] open failed (manifest JSON): {e}");
            return -1;
        }
    };
    let baseline = match compile_candidate(baseline_source, "evolve_baseline") {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[std.evolve] open failed (baseline compile): {e}");
            return -1;
        }
    };
    let scenarios = match serde_json::from_str::<Vec<Scenario>>(scenarios_json) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[std.evolve] open failed (scenarios JSON): {e}");
            return -1;
        }
    };
    let audit = match EvolutionAuditLog::open(Path::new(audit_path)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[std.evolve] open failed (audit open): {e}");
            return -1;
        }
    };
    let policy = ProgramPolicy::default();
    let coordinator = match ProgramCoordinator::new(policy, manifest) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[std.evolve] open failed (coordinator): {e}");
            return -1;
        }
    };
    let installed = match coordinator.install_baseline(baseline) {
        Ok(installed) => installed,
        Err(e) => {
            eprintln!("[std.evolve] open failed (install baseline): {e}");
            return -1;
        }
    };
    let compiled_constitution = if constitution_text.contains("def check(") {
        let digest = sha256_hex(constitution_text.as_bytes());
        match CompiledConstitution::from_source(constitution_text.as_bytes(), &digest, false) {
            Ok(cc) => Some(cc),
            Err(e) => {
                eprintln!("[std.evolve] open failed (constitution compile): {e}");
                return -1;
            }
        }
    } else {
        None
    };
    let entry = HostEntry {
        coordinator,
        constitution: TrustedConstitution::pinned(constitution_text.as_bytes().to_vec()),
        compiled_constitution,
        scenarios,
        audit,
        promotions: Vec::new(),
        upgrades: 0,
        watch: OutcomeWatch::new(installed.generation),
    };
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    hosts()
        .lock()
        .unwrap()
        .insert(id, Arc::new(Mutex::new(entry)));
    id
}

pub fn call(id: i64, gateway: &str, input_json: &str) -> String {
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return json!({"ok": false, "error": "invalid evolve handle"}).to_string();
    };
    let input = if input_json.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str::<Value>(input_json)
            .unwrap_or_else(|_| Value::String(input_json.to_owned()))
    };
    let mut guard = entry.lock().unwrap();
    match guard.coordinator.call(gateway, &input) {
        Ok((gen, out)) => {
            if let Some(cc) = &guard.compiled_constitution {
                if !cc.allows(gateway, &input, &out, false).unwrap_or(false) {
                    return json!({"ok": false, "generation": gen, "error": "live safety constitution violation"}).to_string();
                }
            }
            let rated = guard
                .coordinator
                .judge()
                .and_then(|judge| judge.rate(gateway, &input, &out));
            let mut answer = json!({"ok": true, "generation": gen, "output": out});
            let undone = rated.map(|cost| {
                let cost = cost.map_err(|e| e.to_string())?;
                guard.outcome(gen, cost)
            });
            match undone {
                Some(Ok(Some(reason))) => answer["undone"] = Value::String(reason),
                Some(Err(error)) => answer["judge_error"] = Value::String(error),
                Some(Ok(None)) | None => {}
            }
            answer.to_string()
        }
        Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
    }
}

/// Give the host a judge: from now on each candidate must also solve `trials`
/// fresh tasks better than the running version.
pub fn judge(id: i64, source: &str, trials: i64) -> String {
    let refuse = |error: String| json!({"ok": false, "error": error}).to_string();
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return refuse("invalid evolve handle".into());
    };
    let judge = Judge::from_source(source, None)
        .and_then(|judge| judge.with_trials(usize::try_from(trials).unwrap_or(0)));
    let mut guard = entry.lock().unwrap();
    match judge.and_then(|judge| {
        let sha256 = judge.sha256().to_owned();
        guard.coordinator.set_judge(Arc::new(judge))?;
        Ok(sha256)
    }) {
        Ok(sha256) => json!({"ok": true, "sha256": sha256}).to_string(),
        Err(error) => refuse(error.to_string()),
    }
}

/// Take the cost of a piece of work that the running version did, and undo the
/// last upgrade when the costs since then are clearly worse.
pub fn report(id: i64, cost: f64) -> String {
    let refuse = |error: String| json!({"ok": false, "error": error}).to_string();
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return refuse("invalid evolve handle".into());
    };
    let mut guard = entry.lock().unwrap();
    let outcome = guard
        .running()
        .and_then(|generation| guard.outcome(generation, cost));
    match outcome {
        Ok(reason) => json!({
            "ok": true,
            "undone": reason.is_some(),
            "generation": guard.running().unwrap_or(0),
            "reason": reason.unwrap_or_default(),
        })
        .to_string(),
        Err(error) => refuse(error),
    }
}

pub fn propose(id: i64, candidate_source: &str) -> String {
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return json!({"promoted": false, "gate": "handle", "detail": "invalid evolve handle"})
            .to_string();
    };
    let mut guard = entry.lock().unwrap();
    guard.upgrades += 1;
    let mod_name = format!("evolve_cand_{}", guard.upgrades);
    let module = match compile_candidate(candidate_source, &mod_name) {
        Ok(m) => m,
        Err(e) => {
            return json!({"promoted": false, "gate": "compile", "detail": e.to_string()})
                .to_string();
        }
    };
    let HostEntry {
        coordinator,
        constitution,
        compiled_constitution,
        scenarios,
        audit,
        promotions,
        watch,
        ..
    } = &mut *guard;
    let compiled_ref = compiled_constitution.as_ref();
    match coordinator.evaluate_and_promote(
        candidate_source,
        module,
        scenarios,
        constitution,
        |step, output| {
            compiled_ref
                .map(|cc| {
                    cc.allows(&step.gateway, &step.input, output, false)
                        .unwrap_or(false)
                })
                .unwrap_or(true)
        },
        Some(audit),
    ) {
        Ok(receipt) => {
            let gen = receipt.swap.generation;
            promotions.push(receipt);
            watch.promoted(gen);
            json!({"promoted": true, "generation": gen}).to_string()
        }
        Err(err) => {
            let gate = match &err {
                EvolutionError::Gate { gate, .. } => gate.name(),
                EvolutionError::Compile(_) => "compile",
                _ => "runtime",
            };
            json!({"promoted": false, "gate": gate, "detail": err.to_string()}).to_string()
        }
    }
}

pub fn rollback(id: i64) -> String {
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return json!({"rolled_back": false, "error": "invalid evolve handle"}).to_string();
    };
    let mut guard = entry.lock().unwrap();
    let Some(receipt) = guard.promotions.pop() else {
        return json!({"rolled_back": false, "error": "no promotion to roll back"}).to_string();
    };
    match guard.coordinator.rollback_carrying_state(&receipt) {
        Ok((gen, handoff)) => {
            guard.watch.rolled_back(gen);
            json!({"rolled_back": true, "generation": gen, "carried": handoff.carried}).to_string()
        }
        Err(e) => {
            guard.promotions.push(receipt);
            json!({"rolled_back": false, "error": e.to_string()}).to_string()
        }
    }
}

pub fn generation(id: i64) -> i64 {
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return -1;
    };
    let gen = entry
        .lock()
        .unwrap()
        .coordinator
        .lease()
        .map(|l| l.generation() as i64)
        .unwrap_or(-1);
    gen
}

pub fn audit_verify(audit_path: &str) -> String {
    match read_verified_records(Path::new(audit_path)) {
        Ok(recs) => {
            let head = recs.last().map(|r| r.hash.as_str()).unwrap_or("");
            json!({"ok": true, "count": recs.len(), "head_hash": head}).to_string()
        }
        Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
    }
}

pub fn close(id: i64) -> i64 {
    if hosts().lock().unwrap().remove(&id).is_some() {
        0
    } else {
        -1
    }
}
