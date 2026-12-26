//! Out-of-process OS-sandboxed live execution host for `iris evolve-serve --live-sandbox`.
//!
//! Each promoted generation is compiled to a self-contained worker executable
//! (`build_live_worker_binary`) and launched inside an enforced native OS
//! sandbox (Windows LPAC + Job Object, Linux Landlock + seccomp-bpf, macOS
//! Seatbelt) over length-framed binary `stdin`/`stdout` JSON pipes.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::manifest::{HostAbi, ProgramManifest};
use super::EvolutionError;
use crate::codegen::build::build_live_worker_binary;
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::sandbox::{CommandSpec, NativeSandbox, ResourceLimits, SandboxedSession};

#[derive(Serialize)]
struct WorkerRpcRequest<'a> {
    op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    gateway: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<&'a str>,
}

#[derive(Deserialize)]
struct WorkerRpcReply {
    ok: bool,
    #[serde(default)]
    trapped: bool,
    #[serde(default)]
    result: String,
    #[serde(default)]
    error: String,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
enum SavedState {
    None,
    Contract(String),
    Vars(BTreeMap<String, (IrType, String)>),
}

struct LiveWorkerHandle {
    generation: u64,
    binary_path: PathBuf,
    state_vars: Vec<(String, IrType)>,
    session: Mutex<SandboxedSession>,
    _temp_dir: Arc<TempDirGuard>,
}

struct PreviousWorkerSpec {
    generation: u64,
    binary_path: PathBuf,
    state_vars: Vec<(String, IrType)>,
    _temp_dir: Arc<TempDirGuard>,
    fallback_snapshot: SavedState,
}

#[derive(Debug, Clone, Default)]
pub struct SandboxedHandoffSummary {
    pub carried: Vec<String>,
    pub initialised: Vec<String>,
    pub dropped: Vec<String>,
}

/// Manages the active OS-sandboxed live execution worker and its rollback
/// predecessor across generation upgrades.
pub struct SandboxedProgramHost {
    manifest: ProgramManifest,
    limits: ResourceLimits,
    active: RwLock<Option<Arc<LiveWorkerHandle>>>,
    previous: Mutex<Option<PreviousWorkerSpec>>,
}

impl SandboxedProgramHost {
    pub fn new(manifest: ProgramManifest, limits: ResourceLimits) -> Self {
        Self {
            manifest,
            limits,
            active: RwLock::new(None),
            previous: Mutex::new(None),
        }
    }

    pub fn install_baseline(&self, module: &IrModule) -> Result<u64, EvolutionError> {
        let handle = self.spawn_generation(1, module)?;
        *self.active.write().unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(1)
    }

    pub fn generation(&self) -> Result<u64, EvolutionError> {
        let guard = self.active.read().unwrap_or_else(|p| p.into_inner());
        let handle = guard.as_ref().ok_or_else(|| {
            EvolutionError::Runtime("sandboxed host has no active generation".into())
        })?;
        Ok(handle.generation)
    }

    pub fn call(&self, gateway: &str, input: &Value) -> Result<(u64, Value), EvolutionError> {
        let ep = self
            .manifest
            .entrypoints
            .iter()
            .find(|e| e.gateway == gateway)
            .ok_or_else(|| EvolutionError::InvalidPolicy(format!("unknown gateway '{gateway}'")))?;
        let payload = match ep.abi {
            HostAbi::JsonV1 => serde_json::to_string(input)
                .map_err(|e| EvolutionError::Runtime(format!("serialize json_v1 input: {e}")))?,
            HostAbi::CommandV1 => String::new(),
            HostAbi::ScalarI64V1 => input
                .as_i64()
                .ok_or_else(|| {
                    EvolutionError::InvalidPolicy(format!(
                        "gateway '{gateway}' expects integer scalar"
                    ))
                })?
                .to_string(),
            HostAbi::BytesV1 | HostAbi::BatchF64V1 => {
                return Err(EvolutionError::InvalidPolicy(format!(
                    "gateway '{gateway}' requires binary endpoint"
                )));
            }
        };

        let handle = self.active_handle()?;
        let reply = self.rpc_in_handle(
            &handle,
            WorkerRpcRequest {
                op: "call",
                gateway: Some(gateway),
                payload: Some(&payload),
            },
        )?;
        let out = match ep.abi {
            HostAbi::JsonV1 => {
                serde_json::from_str::<Value>(&reply.result).unwrap_or(Value::String(reply.result))
            }
            HostAbi::CommandV1 | HostAbi::ScalarI64V1 => {
                let n = reply.result.trim().parse::<i64>().map_err(|e| {
                    EvolutionError::Runtime(format!(
                        "sandboxed worker returned invalid integer '{}': {e}",
                        reply.result
                    ))
                })?;
                Value::from(n)
            }
            HostAbi::BytesV1 | HostAbi::BatchF64V1 => unreachable!(),
        };
        Ok((handle.generation, out))
    }

    pub fn call_bytes(
        &self,
        gateway: &str,
        input: &[u8],
    ) -> Result<(u64, Vec<u8>), EvolutionError> {
        let ep = self
            .manifest
            .entrypoints
            .iter()
            .find(|e| e.gateway == gateway)
            .ok_or_else(|| EvolutionError::InvalidPolicy(format!("unknown gateway '{gateway}'")))?;
        if ep.abi != HostAbi::BytesV1 {
            return Err(EvolutionError::InvalidPolicy(format!(
                "gateway '{gateway}' does not accept bytes_v1"
            )));
        }
        let hex_in = hex_encode(input);
        let handle = self.active_handle()?;
        let reply = self.rpc_in_handle(
            &handle,
            WorkerRpcRequest {
                op: "call",
                gateway: Some(gateway),
                payload: Some(&hex_in),
            },
        )?;
        let bytes = hex_decode(&reply.result).map_err(|e| {
            EvolutionError::Runtime(format!("sandboxed worker returned invalid hex bytes: {e}"))
        })?;
        Ok((handle.generation, bytes))
    }

    pub fn call_f64_batch(
        &self,
        gateway: &str,
        input: &[f64],
    ) -> Result<(u64, Vec<f64>), EvolutionError> {
        let ep = self
            .manifest
            .entrypoints
            .iter()
            .find(|e| e.gateway == gateway)
            .ok_or_else(|| EvolutionError::InvalidPolicy(format!("unknown gateway '{gateway}'")))?;
        if ep.abi != HostAbi::BatchF64V1 {
            return Err(EvolutionError::InvalidPolicy(format!(
                "gateway '{gateway}' does not accept batch_f64_v1"
            )));
        }
        let mut raw = Vec::with_capacity(input.len() * 8);
        for v in input {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        let hex_in = hex_encode(&raw);
        let handle = self.active_handle()?;
        let reply = self.rpc_in_handle(
            &handle,
            WorkerRpcRequest {
                op: "call",
                gateway: Some(gateway),
                payload: Some(&hex_in),
            },
        )?;
        let bytes = hex_decode(&reply.result).map_err(|e| {
            EvolutionError::Runtime(format!("sandboxed worker returned invalid f64 hex: {e}"))
        })?;
        if bytes.len() % 8 != 0 {
            return Err(EvolutionError::Runtime(
                "sandboxed worker returned mis-sized f64 buffer".into(),
            ));
        }
        let floats = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c))
            .collect();
        Ok((handle.generation, floats))
    }

    pub fn snapshot_state(&self) -> Result<(u64, Map<String, Value>), EvolutionError> {
        let handle = self.active_handle()?;
        let saved = self.capture_state(&handle)?;
        Ok((handle.generation, saved_state_to_json_map(&saved)))
    }

    pub fn promote(
        &self,
        generation: u64,
        module: &IrModule,
    ) -> Result<SandboxedHandoffSummary, EvolutionError> {
        let new_handle = self.spawn_generation(generation, module)?;
        let mut active_guard = self.active.write().unwrap_or_else(|p| p.into_inner());
        let old_handle = active_guard.take();
        let mut summary = SandboxedHandoffSummary::default();

        if let Some(old) = old_handle {
            let snapshot = self.capture_state(&old).unwrap_or(SavedState::None);
            summary = self.apply_state(&new_handle, Some(&old.state_vars), &snapshot)?;
            let prev_spec = PreviousWorkerSpec {
                generation: old.generation,
                binary_path: old.binary_path.clone(),
                state_vars: old.state_vars.clone(),
                _temp_dir: Arc::clone(&old._temp_dir),
                fallback_snapshot: snapshot,
            };
            *self.previous.lock().unwrap_or_else(|p| p.into_inner()) = Some(prev_spec);
            *active_guard = Some(new_handle);
            drop(active_guard);
            shutdown_handle(&old);
        } else {
            *active_guard = Some(new_handle);
        }
        Ok(summary)
    }

    pub fn rollback_if_active_generation(
        &self,
        expected_gen: u64,
    ) -> Result<Option<(u64, SandboxedHandoffSummary)>, EvolutionError> {
        let mut active_guard = self.active.write().unwrap_or_else(|p| p.into_inner());
        let current = match active_guard.as_ref() {
            Some(h) if h.generation == expected_gen => Arc::clone(h),
            _ => return Ok(None),
        };
        let mut prev_guard = self.previous.lock().unwrap_or_else(|p| p.into_inner());
        let Some(prev_spec) = prev_guard.take() else {
            return Err(EvolutionError::Runtime(
                "no previous sandboxed worker generation to roll back to".into(),
            ));
        };

        let live_state = self
            .capture_state(&current)
            .unwrap_or_else(|_| prev_spec.fallback_snapshot.clone());
        let restored = self.launch_existing(
            prev_spec.generation,
            &prev_spec.binary_path,
            prev_spec.state_vars.clone(),
            Arc::clone(&prev_spec._temp_dir),
        )?;
        let summary = self
            .apply_state(&restored, Some(&current.state_vars), &live_state)
            .unwrap_or_default();

        let restored_gen = restored.generation;
        *active_guard = Some(restored);
        drop(active_guard);
        shutdown_handle(&current);
        Ok(Some((restored_gen, summary)))
    }

    pub fn shutdown(&self) {
        let current = self
            .active
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        *self.previous.lock().unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(h) = current {
            shutdown_handle(&h);
        }
    }

    fn active_handle(&self) -> Result<Arc<LiveWorkerHandle>, EvolutionError> {
        let guard = self.active.read().unwrap_or_else(|p| p.into_inner());
        guard
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| EvolutionError::Runtime("sandboxed host has no active worker".into()))
    }

    fn spawn_generation(
        &self,
        generation: u64,
        module: &IrModule,
    ) -> Result<Arc<LiveWorkerHandle>, EvolutionError> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "iris_live_gen_{}_{}_{}",
            generation,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir)
            .map_err(|e| EvolutionError::Runtime(format!("create worker build dir: {e}")))?;
        let guard = Arc::new(TempDirGuard(dir.clone()));
        let ext = if cfg!(windows) { ".exe" } else { "" };
        let binary_path = dir.join(format!("worker_gen_{generation}{ext}"));
        build_live_worker_binary(module, &self.manifest, &binary_path).map_err(|e| {
            EvolutionError::Compile(format!("build live sandbox worker binary: {e}"))
        })?;
        self.launch_existing(
            generation,
            &binary_path,
            module.state_vars().to_vec(),
            guard,
        )
    }

    fn launch_existing(
        &self,
        generation: u64,
        binary_path: &PathBuf,
        state_vars: Vec<(String, IrType)>,
        temp_dir: Arc<TempDirGuard>,
    ) -> Result<Arc<LiveWorkerHandle>, EvolutionError> {
        let sandbox = NativeSandbox::detect();
        let spec = CommandSpec::new(binary_path, Vec::new())
            .map_err(|e| EvolutionError::Runtime(format!("sandbox command spec: {e}")))?;
        let launch = sandbox
            .prepare_launch(&spec, self.limits)
            .map_err(|e| EvolutionError::Runtime(format!("prepare sandbox worker: {e}")))?;
        let session = launch
            .spawn_piped()
            .map_err(|e| EvolutionError::Runtime(format!("spawn piped sandbox worker: {e}")))?;
        Ok(Arc::new(LiveWorkerHandle {
            generation,
            binary_path: binary_path.clone(),
            state_vars,
            session: Mutex::new(session),
            _temp_dir: temp_dir,
        }))
    }

    fn rpc_in_handle(
        &self,
        handle: &LiveWorkerHandle,
        req: WorkerRpcRequest<'_>,
    ) -> Result<WorkerRpcReply, EvolutionError> {
        let mut session = handle.session.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(err) = session.write_frame(&req) {
            let stderr = String::from_utf8_lossy(&session.stderr_snapshot()).into_owned();
            return Err(EvolutionError::RuntimeTrap {
                detail: format!(
                    "sandboxed worker write failed (process exited/trapped): {err}; {stderr}"
                ),
            });
        }
        let reply: WorkerRpcReply = match session.read_frame() {
            Ok(r) => r,
            Err(err) => {
                let stderr = String::from_utf8_lossy(&session.stderr_snapshot()).into_owned();
                return Err(EvolutionError::RuntimeTrap {
                    detail: format!(
                        "sandboxed worker aborted cleanly inside OS sandbox: {err}; {stderr}"
                    ),
                });
            }
        };
        if !reply.ok {
            if reply.trapped {
                return Err(EvolutionError::RuntimeTrap {
                    detail: reply.error,
                });
            }
            return Err(EvolutionError::Runtime(reply.error));
        }
        Ok(reply)
    }

    fn capture_state(&self, handle: &LiveWorkerHandle) -> Result<SavedState, EvolutionError> {
        if self.manifest.state.is_some() {
            let reply = self.rpc_in_handle(
                handle,
                WorkerRpcRequest {
                    op: "snapshot_state",
                    gateway: None,
                    payload: None,
                },
            )?;
            return Ok(SavedState::Contract(reply.result));
        }
        if handle.state_vars.is_empty() {
            return Ok(SavedState::None);
        }
        let mut map = BTreeMap::new();
        for (name, ty) in &handle.state_vars {
            let reply = self.rpc_in_handle(
                handle,
                WorkerRpcRequest {
                    op: "get_var",
                    gateway: Some(name),
                    payload: None,
                },
            )?;
            map.insert(name.clone(), (ty.clone(), reply.result));
        }
        Ok(SavedState::Vars(map))
    }

    fn apply_state(
        &self,
        target: &LiveWorkerHandle,
        source_vars: Option<&[(String, IrType)]>,
        saved: &SavedState,
    ) -> Result<SandboxedHandoffSummary, EvolutionError> {
        let mut summary = SandboxedHandoffSummary::default();
        match saved {
            SavedState::None => {
                for (name, _) in &target.state_vars {
                    summary.initialised.push(name.clone());
                }
            }
            SavedState::Contract(raw) => {
                self.rpc_in_handle(
                    target,
                    WorkerRpcRequest {
                        op: "import_state",
                        gateway: None,
                        payload: Some(raw),
                    },
                )?;
                summary.carried.push("contract".to_owned());
            }
            SavedState::Vars(map) => {
                for (name, ty) in &target.state_vars {
                    if let Some((old_ty, encoded)) = map.get(name) {
                        if old_ty == ty {
                            self.rpc_in_handle(
                                target,
                                WorkerRpcRequest {
                                    op: "set_var",
                                    gateway: Some(name),
                                    payload: Some(encoded),
                                },
                            )?;
                            summary.carried.push(name.clone());
                            continue;
                        }
                    }
                    summary.initialised.push(name.clone());
                }
                if let Some(old_vars) = source_vars {
                    for (old_name, _) in old_vars {
                        if !target.state_vars.iter().any(|(n, _)| n == old_name) {
                            summary.dropped.push(old_name.clone());
                        }
                    }
                }
            }
        }
        Ok(summary)
    }
}

impl Drop for SandboxedProgramHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn shutdown_handle(handle: &LiveWorkerHandle) {
    let mut session = handle.session.lock().unwrap_or_else(|p| p.into_inner());
    if session.is_alive() {
        let _ = session.write_frame(&WorkerRpcRequest {
            op: "shutdown",
            gateway: None,
            payload: None,
        });
        let _: Result<WorkerRpcReply, _> = session.read_frame();
    }
    session.terminate();
}

fn saved_state_to_json_map(saved: &SavedState) -> Map<String, Value> {
    let mut out = Map::new();
    match saved {
        SavedState::None => {}
        SavedState::Contract(raw) => {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
                return obj;
            }
            out.insert("contract".to_owned(), Value::String(raw.clone()));
        }
        SavedState::Vars(vars) => {
            for (name, (ty, encoded)) in vars {
                let val = match ty {
                    IrType::Scalar(DType::I64) => encoded
                        .parse::<i64>()
                        .map(Value::from)
                        .unwrap_or(Value::Null),
                    IrType::Scalar(DType::F64) => hex_decode(encoded)
                        .ok()
                        .and_then(|b| b.try_into().ok().map(f64::from_le_bytes))
                        .and_then(serde_json::Number::from_f64)
                        .map(Value::Number)
                        .unwrap_or(Value::Null),
                    IrType::Scalar(DType::Bool) => Value::Bool(encoded == "1"),
                    IrType::Str => hex_decode(encoded)
                        .ok()
                        .map(|b| Value::String(String::from_utf8_lossy(&b).into_owned()))
                        .unwrap_or(Value::Null),
                    _ => Value::String(encoded.clone()),
                };
                out.insert(name.clone(), val);
            }
        }
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn hex_decode(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.as_chunks::<2>().0 {
        let hi = (chunk[0] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit".to_owned())?;
        let lo = (chunk[1] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit".to_owned())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}
