//! Small Windows desktop adapter for the same live controller engine as the CLI.
//! All executable inputs are built in. The UI only supplies a seed and noise mode.

use iris::codegen::hot_swap::HotSwapConfig;
use iris::evolution::audit::EvolutionAuditLog;
use iris::evolution::judge::DEFAULT_TRIALS;
use iris::evolution::live::{run_live_with_training, LiveConfig, LiveEventKind};
use iris::evolution::{
    compile_candidate, ControlCanaryCase, EvolutionPolicy, FloatSearchConfig, PolicyAbi,
    TrustedConstitution,
};
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::fs;
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

const FIT: &str = include_str!("../evolving_cart_controller/cases.json");
const CHECK: &str = include_str!("../evolving_cart_controller/held_out.json");
const RULE: &[u8] = include_bytes!("../evolving_cart_controller/constitution.txt");
const BASE: &str = include_str!("../evolving_cart_controller/baseline.iris");
const PLANT: &str = include_str!("../evolving_cart_controller/plant.iris");

fn trial(seed: u64, noisy: bool) -> Result<String, Box<dyn std::error::Error>> {
    let mut training: Vec<ControlCanaryCase> = serde_json::from_str(FIT)?;
    if noisy {
        let mut rng = StdRng::seed_from_u64(seed);
        for row in &mut training {
            row.expected += rng.gen_range(-0.15..=0.15);
        }
    }
    let config = LiveConfig {
        plant: iris::compile_to_module(PLANT, "cart").map_err(|e| e.to_string())?,
        baseline: compile_candidate(BASE, "baseline")?,
        candidates: Vec::new(),
        cases: serde_json::from_str(CHECK)?,
        constitution: TrustedConstitution::pinned(RULE),
        output_low: -10.0,
        output_high: 10.0,
        setpoints: vec![1.0, 5.0, -2.0, 3.0],
        hold_seconds: 8.0,
        dt: 0.02,
        offer_every: 4.0,
        search: Some(FloatSearchConfig {
            inputs: 2,
            population_size: 60,
            generations: 20,
            seed: Some(seed),
            ..FloatSearchConfig::default()
        }),
        policy: EvolutionPolicy {
            abi: PolicyAbi::ControlF64 { inputs: 2 },
            require_allocation_free: true,
            ..EvolutionPolicy::default()
        },
        realtime: false,
        model: None,
        trials: DEFAULT_TRIALS,
        trial_seed: None,
        watch_result: true,
    };
    let root = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("IRIS")
        .join("Lab");
    fs::create_dir_all(&root)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = root.join(format!("trial-{seed}-{stamp}"));
    fs::create_dir(&dir)?;
    fs::write(
        dir.join("training.json"),
        serde_json::to_vec_pretty(&training)?,
    )?;
    fs::write(dir.join("validation.json"), CHECK)?;
    let mut audit =
        EvolutionAuditLog::open_with_checkpoint(dir.join("audit.jsonl"), dir.join("head.json"))?;
    let report = run_live_with_training(
        config,
        &mut audit,
        HotSwapConfig::bounded(4),
        training,
        |_| {},
    )?;
    let head = audit.verify()?;
    if report.generated.len() != 2 {
        return Err("Search did not produce both candidates. No decision to display.".into());
    }
    for (name, source) in &report.generated {
        fs::write(dir.join(format!("{name}.iris")), source)?;
    }
    let mut lines = vec![format!(
        "Seed {seed}    /    {}",
        if noisy {
            "Noisy training"
        } else {
            "Clean training"
        }
    )];
    for (name, _) in &report.generated {
        let decision = report
            .events
            .iter()
            .find(|e| {
                e.subject == *name
                    && matches!(e.kind, LiveEventKind::Rejected | LiveEventKind::Promoted)
            })
            .ok_or("Missing candidate decision")?;
        lines.push(decision.kind.label().into());
        lines.push(decision.detail.clone());
    }
    let search = report
        .events
        .iter()
        .find(|e| e.kind == LiveEventKind::SearchFinished)
        .ok_or("Missing search result")?;
    lines.push(search.detail.clone());
    lines.push(format!("Generation {}", report.active_generation));
    lines.push(format!(
        "{} steps    /    {} rollbacks",
        report.steps,
        report.count(LiveEventKind::RolledBack)
    ));
    lines.push(format!("{} records verified", head.sequence));
    lines.push(head.hash);
    lines.push(dir.display().to_string());
    let text = lines
        .into_iter()
        .map(|s| s.replace(['\r', '\n'], " "))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(dir.join("result.txt"), &text)?;
    Ok(text)
}

// A single job per window. The UI joins before unloading the library.
static JOB: Mutex<Option<JoinHandle<String>>> = Mutex::new(None);

/// Start a trial. Returns zero on success and a negative value if unavailable.
#[no_mangle]
pub extern "C" fn iris_lab_start(seed: i64, noise: i64) -> i64 {
    let Ok(mut slot) = JOB.lock() else { return -1 };
    if slot.is_some() || seed < 0 {
        return -1;
    }
    let job = thread::Builder::new().stack_size(8 << 20).spawn(move || {
        trial(seed as u64, noise != 0).unwrap_or_else(|e| format!("Trial failed: {e}"))
    });
    match job {
        Ok(job) => {
            *slot = Some(job);
            0
        }
        Err(_) => -1,
    }
}

/// Return zero while running, a UTF-8 byte count on completion, or -1 on failure.
/// A nonzero wait flag joins the worker even while it is running.
///
/// # Safety
/// The caller must provide a writable buffer of at least capacity bytes.
#[no_mangle]
pub unsafe extern "C" fn iris_lab_poll(dst: *mut u8, capacity: i64, wait: i64) -> i64 {
    let Ok(mut slot) = JOB.lock() else { return -1 };
    if wait == 0 && slot.as_ref().is_some_and(|job| !job.is_finished()) {
        return 0;
    }
    let Some(job) = slot.take() else { return -1 };
    let Ok(text) = job.join() else { return -1 };
    if dst.is_null() || capacity < 0 || text.len() > capacity as usize {
        return -1;
    }
    // SAFETY: the destination is caller-owned and the size was checked above.
    unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), dst, text.len()) };
    text.len() as i64
}
