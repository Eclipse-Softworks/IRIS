//! Dynamic ONNX Runtime human pose detector (`YOLOv8n-pose` / `YOLOv8` COCO)
//! with lock-free latest-snapshot handoff and RAII worker lifecycle.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::camera::{CameraSharedState, CAM_MODE_LIVE};

pub const MAX_NEURAL_DETS: usize = 8;
pub const NUM_COCO_KEYPOINTS: usize = 17;
pub const NEURAL_DET_STRIDE_I64: usize = 44;
pub const NEURAL_HEADER_I64: usize = 4;

const ORT_ENABLE_ALL: c_int = 99;
const ORT_LOGGING_LEVEL_WARNING: c_int = 2;
const ORT_ARENA_ALLOCATOR: c_int = 1;
const ORT_MEM_TYPE_DEFAULT: c_int = 0;
const ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT: c_int = 1;
const MIN_ORT_MINOR_FOR_V1: u32 = 12;
const NEWEST_ORT_API: u32 = 24;

#[derive(Debug, Clone, Copy, Default)]
pub struct NeuralKeypoint {
    pub nx: f32,
    pub ny: f32,
    pub vis: f32,
}

#[derive(Debug, Clone)]
pub struct NeuralPersonDet {
    pub nx: f32,
    pub ny: f32,
    pub nw: f32,
    pub nh: f32,
    pub score: f32,
    pub head_nx: f32,
    pub head_ny: f32,
    pub com_nx: f32,
    pub com_ny: f32,
    pub keypoints: [NeuralKeypoint; NUM_COCO_KEYPOINTS],
    pub visible_kps: u8,
}

#[derive(Debug, Clone, Default)]
pub struct NeuralFrameSnapshot {
    pub frame_seq: u64,
    pub infer_us: u64,
    pub status: i32,
    pub detections: Vec<NeuralPersonDet>,
}

type OpaquePtr = *const c_void;

#[cfg(target_os = "windows")]
type OrtChar = u16;
#[cfg(not(target_os = "windows"))]
type OrtChar = c_char;

#[repr(C)]
struct OrtApiBase {
    get_api: unsafe extern "system" fn(u32) -> *const OrtApi,
    get_version_string: unsafe extern "system" fn() -> *const c_char,
}

/// Exact prefix layout (`0..=101`) matching `src/runtime/vendor/onnxruntime_c_api.h`.
#[repr(C)]
struct OrtApi {
    _create_status: OpaquePtr,
    _get_error_code: OpaquePtr,
    get_error_message: unsafe extern "system" fn(*const c_void) -> *const c_char,
    create_env: unsafe extern "system" fn(c_int, *const c_char, *mut *mut c_void) -> *mut c_void,
    _create_env_custom_logger: OpaquePtr,
    _enable_telemetry: OpaquePtr,
    _disable_telemetry: OpaquePtr,
    create_session: unsafe extern "system" fn(
        *const c_void,
        *const OrtChar,
        *const c_void,
        *mut *mut c_void,
    ) -> *mut c_void,
    _create_session_from_array: OpaquePtr,
    run: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        *const *const c_char,
        *const *const c_void,
        usize,
        *const *const c_char,
        usize,
        *mut *mut c_void,
    ) -> *mut c_void,
    create_session_options: unsafe extern "system" fn(*mut *mut c_void) -> *mut c_void,
    _set_opt_path: OpaquePtr,
    _clone_opts: OpaquePtr,
    _set_exec_mode: OpaquePtr,
    _enable_prof: OpaquePtr,
    _disable_prof: OpaquePtr,
    enable_mem_pattern: unsafe extern "system" fn(*mut c_void) -> *mut c_void,
    _disable_mem_pattern: OpaquePtr,
    enable_cpu_mem_arena: unsafe extern "system" fn(*mut c_void) -> *mut c_void,
    _disable_cpu_mem_arena: OpaquePtr,
    _set_log_id: OpaquePtr,
    _set_log_verbosity: OpaquePtr,
    _set_log_severity: OpaquePtr,
    set_session_graph_opt_level: unsafe extern "system" fn(*mut c_void, c_int) -> *mut c_void,
    set_intra_op_num_threads: unsafe extern "system" fn(*mut c_void, c_int) -> *mut c_void,
    set_inter_op_num_threads: unsafe extern "system" fn(*mut c_void, c_int) -> *mut c_void,
    _custom_op_domain_26: OpaquePtr,
    _custom_op_domain_27: OpaquePtr,
    _custom_op_domain_28: OpaquePtr,
    _custom_op_domain_29: OpaquePtr,
    _session_get_input_count: OpaquePtr,
    _session_get_output_count: OpaquePtr,
    _session_get_init_count: OpaquePtr,
    session_get_input_type_info:
        unsafe extern "system" fn(*const c_void, usize, *mut *mut c_void) -> *mut c_void,
    _session_get_output_type_info: OpaquePtr,
    _session_get_init_type_info: OpaquePtr,
    session_get_input_name: unsafe extern "system" fn(
        *const c_void,
        usize,
        *mut c_void,
        *mut *mut c_char,
    ) -> *mut c_void,
    session_get_output_name: unsafe extern "system" fn(
        *const c_void,
        usize,
        *mut c_void,
        *mut *mut c_char,
    ) -> *mut c_void,
    _session_get_init_name: OpaquePtr,
    _run_opts_39: OpaquePtr,
    _run_opts_40: OpaquePtr,
    _run_opts_41: OpaquePtr,
    _run_opts_42: OpaquePtr,
    _run_opts_43: OpaquePtr,
    _run_opts_44: OpaquePtr,
    _run_opts_45: OpaquePtr,
    _run_opts_46: OpaquePtr,
    _run_opts_47: OpaquePtr,
    _create_tensor: OpaquePtr,
    create_tensor_with_data_as_ort_value: unsafe extern "system" fn(
        *const c_void,
        *mut c_void,
        usize,
        *const i64,
        usize,
        c_int,
        *mut *mut c_void,
    ) -> *mut c_void,
    _is_tensor: OpaquePtr,
    get_tensor_mutable_data:
        unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> *mut c_void,
    _fill_string: OpaquePtr,
    _get_str_len: OpaquePtr,
    _get_str_content: OpaquePtr,
    cast_type_info_to_tensor_info:
        unsafe extern "system" fn(*const c_void, *mut *const c_void) -> *mut c_void,
    _get_onnx_type: OpaquePtr,
    _create_tensor_info: OpaquePtr,
    _set_elem_type: OpaquePtr,
    _set_dims: OpaquePtr,
    _get_elem_type: OpaquePtr,
    get_dimensions_count: unsafe extern "system" fn(*const c_void, *mut usize) -> *mut c_void,
    get_dimensions: unsafe extern "system" fn(*const c_void, *mut i64, usize) -> *mut c_void,
    _get_sym_dims: OpaquePtr,
    _get_shape_elem_count: OpaquePtr,
    get_tensor_type_and_shape:
        unsafe extern "system" fn(*const c_void, *mut *mut c_void) -> *mut c_void,
    _get_type_info: OpaquePtr,
    _get_value_type: OpaquePtr,
    _create_mem_info: OpaquePtr,
    create_cpu_memory_info:
        unsafe extern "system" fn(c_int, c_int, *mut *mut c_void) -> *mut c_void,
    _cmp_mem_info: OpaquePtr,
    _mem_info_71: OpaquePtr,
    _mem_info_72: OpaquePtr,
    _mem_info_73: OpaquePtr,
    _mem_info_74: OpaquePtr,
    _alloc_alloc: OpaquePtr,
    allocator_free: unsafe extern "system" fn(*mut c_void, *mut c_void) -> *mut c_void,
    _alloc_info: OpaquePtr,
    get_allocator_with_default_options: unsafe extern "system" fn(*mut *mut c_void) -> *mut c_void,
    _add_free_dim: OpaquePtr,
    _val_80: OpaquePtr,
    _val_81: OpaquePtr,
    _val_82: OpaquePtr,
    _val_83: OpaquePtr,
    _val_84: OpaquePtr,
    _ki_85: OpaquePtr,
    _ki_86: OpaquePtr,
    _ki_87: OpaquePtr,
    _kc_88: OpaquePtr,
    _kc_89: OpaquePtr,
    _kc_90: OpaquePtr,
    _kc_91: OpaquePtr,
    release_env: unsafe extern "system" fn(*mut c_void),
    release_status: unsafe extern "system" fn(*mut c_void),
    release_memory_info: unsafe extern "system" fn(*mut c_void),
    release_session: unsafe extern "system" fn(*mut c_void),
    release_value: unsafe extern "system" fn(*mut c_void),
    _release_run_options: OpaquePtr,
    release_type_info: unsafe extern "system" fn(*mut c_void),
    release_tensor_type_and_shape_info: unsafe extern "system" fn(*mut c_void),
    release_session_options: unsafe extern "system" fn(*mut c_void),
    _release_custom_op_domain: OpaquePtr,
    _ext_102_to_129: [OpaquePtr; 28],
    add_session_config_entry:
        unsafe extern "system" fn(*mut c_void, *const c_char, *const c_char) -> *mut c_void,
}

pub fn is_modern_ort_version(version: &str) -> bool {
    let (major, minor) = ort_version(version);
    major > 1 || (major == 1 && minor >= MIN_ORT_MINOR_FOR_V1)
}

fn ort_version(version: &str) -> (u32, u32) {
    let mut parts = version.trim().split('.').map(|s| s.parse().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// The newest API version to ask a library for. ONNX Runtime 1.N knows the
/// versions up to N and prints an error for each newer one that is asked for.
fn newest_ort_api(version: &str) -> u32 {
    match ort_version(version) {
        (1, minor) => minor.min(NEWEST_ORT_API),
        _ => NEWEST_ORT_API,
    }
}

#[cfg(target_os = "windows")]
mod dynlib {
    use std::ffi::{c_void, CStr};
    use std::path::Path;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    pub struct SharedLib(*mut c_void);

    // SAFETY: Process-wide loaded Win32 HMODULE is thread-safe for lookups and lifetime.
    unsafe impl Send for SharedLib {}
    // SAFETY: Process-wide loaded Win32 HMODULE is thread-safe for lookups and lifetime.
    unsafe impl Sync for SharedLib {}

    impl SharedLib {
        pub fn open(path: &Path) -> Option<Self> {
            use std::os::windows::ffi::OsStrExt;
            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            wide.push(0);
            // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
            let h = unsafe { LoadLibraryW(wide.as_ptr()) };
            if h.is_null() {
                None
            } else {
                Some(Self(h))
            }
        }

        pub fn symbol(&self, name: &CStr) -> *const c_void {
            // SAFETY: `self.0` is a loaded HMODULE and `name` is NUL-terminated ASCII.
            unsafe { GetProcAddress(self.0, name.as_ptr().cast::<u8>()) }
        }
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn GetNamedSecurityInfoW(
            name: *const u16,
            object_type: i32,
            info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            descriptor: *mut *mut c_void,
        ) -> u32;
        fn IsWellKnownSid(sid: *mut c_void, kind: i32) -> i32;
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn GetTokenInformation(
            token: *mut c_void,
            class: i32,
            out: *mut c_void,
            len: u32,
            needed: *mut u32,
        ) -> i32;
        fn EqualSid(a: *mut c_void, b: *mut c_void) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    /// Whether the current user or an administrator owns the file, as
    /// `iris_dl_trusted_owner` in `src/runtime/iris_ml_dynload.h` decides it.
    pub fn has_trusted_owner(path: &Path) -> bool {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::null_mut;
        const SE_FILE_OBJECT: i32 = 1;
        const OWNER_SECURITY_INFORMATION: u32 = 1;
        const WIN_LOCAL_SYSTEM_SID: i32 = 22;
        const WIN_BUILTIN_ADMINISTRATORS_SID: i32 = 26;
        const TOKEN_QUERY: u32 = 8;
        const TOKEN_USER: i32 = 1;

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let (mut owner, mut descriptor) = (null_mut(), null_mut());
        // SAFETY: `wide` ends with NUL, and the call fills in `owner` and
        // `descriptor`, or fails. `owner` points into `descriptor`, which is
        // freed once, after the last use. `me` is aligned and large enough for a
        // TOKEN_USER with the longest SID, and begins with a pointer to the SID.
        unsafe {
            let failed = GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            );
            if failed != 0 {
                return false;
            }
            let mut trusted = IsWellKnownSid(owner, WIN_BUILTIN_ADMINISTRATORS_SID) != 0
                || IsWellKnownSid(owner, WIN_LOCAL_SYSTEM_SID) != 0;
            let mut token = null_mut();
            if !trusted && OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) != 0 {
                let mut me = [null_mut::<c_void>(); 16];
                let size = std::mem::size_of_val(&me) as u32;
                let mut needed = 0;
                let out = me.as_mut_ptr().cast();
                trusted = GetTokenInformation(token, TOKEN_USER, out, size, &mut needed) != 0
                    && EqualSid(owner, me[0]) != 0;
                CloseHandle(token);
            }
            LocalFree(descriptor);
            trusted
        }
    }

    impl Drop for SharedLib {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` came from `LoadLibraryW`.
                let _ = unsafe { FreeLibrary(self.0) };
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod dynlib {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::path::Path;

    const RTLD_LAZY: c_int = 1;

    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *const c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
    }

    pub struct SharedLib(*mut c_void);

    // SAFETY: Process-wide dlopen handle is safe across threads.
    unsafe impl Send for SharedLib {}
    // SAFETY: Process-wide dlopen handle is safe across threads.
    unsafe impl Sync for SharedLib {}

    impl SharedLib {
        pub fn open(path: &Path) -> Option<Self> {
            let cstr = CString::new(path.to_string_lossy().as_bytes()).ok()?;
            // SAFETY: `cstr` is a valid NUL-terminated UTF-8 path.
            let h = unsafe { dlopen(cstr.as_ptr(), RTLD_LAZY) };
            if h.is_null() {
                None
            } else {
                Some(Self(h))
            }
        }

        pub fn symbol(&self, name: &CStr) -> *const c_void {
            // SAFETY: `self.0` is a loaded dlopen handle and `name` is NUL-terminated.
            unsafe { dlsym(self.0, name.as_ptr()) }
        }
    }

    impl Drop for SharedLib {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` came from `dlopen`.
                let _ = unsafe { dlclose(self.0) };
            }
        }
    }
}

fn push_python_ort_candidates(out: &mut Vec<PathBuf>, root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.reverse();
    for dir in dirs {
        #[cfg(target_os = "windows")]
        {
            out.push(
                dir.join("Lib")
                    .join("site-packages")
                    .join("onnxruntime")
                    .join("capi")
                    .join("onnxruntime.dll"),
            );
            out.push(
                dir.join("site-packages")
                    .join("onnxruntime")
                    .join("capi")
                    .join("onnxruntime.dll"),
            );
        }
        #[cfg(not(target_os = "windows"))]
        {
            let lib = if cfg!(target_os = "macos") {
                "libonnxruntime.dylib"
            } else {
                "libonnxruntime.so"
            };
            out.push(
                dir.join("lib")
                    .join("python3")
                    .join("site-packages")
                    .join("onnxruntime")
                    .join("capi")
                    .join(lib),
            );
        }
    }
}

/// Whether `dir` is `parent` or inside it, in upper or lower case.
#[cfg(target_os = "windows")]
fn within(dir: &Path, parent: &Path) -> bool {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    lower(dir).starts_with(lower(parent))
}

fn collect_ort_dll_candidates() -> Vec<PathBuf> {
    let mut cands = Vec::new();
    let lib_name = if cfg!(target_os = "windows") {
        "onnxruntime.dll"
    } else if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else {
        "libonnxruntime.so"
    };

    if let Some(p) = std::env::var_os("IRIS_ORT_DLL").filter(|v| !v.is_empty()) {
        cands.push(PathBuf::from(p));
    }
    for env_key in ["IRIS_HOME", "USERPROFILE", "HOME"] {
        if let Some(base) = std::env::var_os(env_key).filter(|v| !v.is_empty()) {
            let root = if env_key == "IRIS_HOME" {
                PathBuf::from(base)
            } else {
                PathBuf::from(base).join(".iris")
            };
            cands.push(
                root.join("sdks")
                    .join("onnxruntime")
                    .join("lib")
                    .join(lib_name),
            );
            cands.push(root.join("sdks").join("onnxruntime").join(lib_name));
        }
    }
    if !cfg!(target_os = "windows") {
        cands.push(PathBuf::from(lib_name));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join(lib_name));
        }
    }
    #[cfg(target_os = "windows")]
    {
        // Any user of the computer may create a folder in C:\\, so its place alone proves nothing.
        let windows = std::env::var_os("SystemRoot").map(PathBuf::from);
        let on_path = std::env::var_os("PATH").unwrap_or_default();
        cands.extend(
            std::env::split_paths(&on_path)
                .filter(|dir| dir.is_absolute())
                .filter(|dir| windows.as_ref().is_none_or(|w| !within(dir, w)))
                .chain([PathBuf::from(r"C:\onnxruntime\lib")])
                .map(|dir| dir.join(lib_name))
                .filter(|file| file.is_file() && dynlib::has_trusted_owner(file)),
        );
        if let Some(local_app) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            push_python_ort_candidates(
                &mut cands,
                &PathBuf::from(local_app).join("Programs").join("Python"),
            );
        }
        if let Some(app_data) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            push_python_ort_candidates(&mut cands, &PathBuf::from(app_data).join("Python"));
        }
        if let Some(conda) = std::env::var_os("CONDA_PREFIX").filter(|v| !v.is_empty()) {
            cands.push(
                PathBuf::from(conda)
                    .join("Lib")
                    .join("site-packages")
                    .join("onnxruntime")
                    .join("capi")
                    .join(lib_name),
            );
        }
        // By name alone, Windows finds the old copy that it brings itself.
        cands.push(PathBuf::from(lib_name));
    }
    #[cfg(target_os = "macos")]
    {
        cands.push(PathBuf::from("/opt/homebrew/lib/libonnxruntime.dylib"));
        cands.push(PathBuf::from("/usr/local/lib/libonnxruntime.dylib"));
    }
    #[cfg(target_os = "linux")]
    {
        cands.push(PathBuf::from("/usr/local/lib/libonnxruntime.so"));
        cands.push(PathBuf::from("/usr/lib/libonnxruntime.so"));
    }
    cands
}

fn collect_model_candidates() -> Vec<PathBuf> {
    let mut cands = Vec::new();
    if let Some(p) = std::env::var_os("IRIS_HUMAN_MODEL").filter(|v| !v.is_empty()) {
        cands.push(PathBuf::from(p));
    }
    cands.push(PathBuf::from(
        "projects/target_takedown/models/yolov8n-pose.onnx",
    ));
    cands.push(PathBuf::from(
        "../projects/target_takedown/models/yolov8n-pose.onnx",
    ));
    cands.push(PathBuf::from(
        "../../projects/target_takedown/models/yolov8n-pose.onnx",
    ));
    cands.push(PathBuf::from("models/yolov8n-pose.onnx"));
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        cands.push(
            PathBuf::from(home)
                .join(".iris")
                .join("models")
                .join("yolov8n-pose.onnx"),
        );
    }
    cands
}

fn load_modern_ort_library() -> Result<(dynlib::SharedLib, &'static OrtApi, String), String> {
    type FnOrtGetApiBase = unsafe extern "system" fn() -> *const OrtApiBase;

    for cand in collect_ort_dll_candidates() {
        // Explicit path check prevents LoadLibrary from falling back to ancient System32 DLLs
        // when relative names aren't present on disk.
        if cand.components().count() > 1 && !cand.is_file() {
            continue;
        }
        let Some(lib) = dynlib::SharedLib::open(&cand) else {
            continue;
        };
        let sym = lib.symbol(c"OrtGetApiBase");
        if sym.is_null() {
            continue;
        }
        // SAFETY: `OrtGetApiBase` is the standard C-API entry point verified non-null above.
        let get_base: FnOrtGetApiBase = unsafe { std::mem::transmute(sym) };
        // SAFETY: `get_base` takes no arguments and returns a static `OrtApiBase` pointer.
        let base_ptr = unsafe { get_base() };
        if base_ptr.is_null() {
            continue;
        }
        // SAFETY: `base_ptr` was checked non-null.
        let base = unsafe { &*base_ptr };
        // SAFETY: `get_version_string` returns a static NUL-terminated UTF-8 version string.
        let ver_ptr = unsafe { (base.get_version_string)() };
        let ver = if ver_ptr.is_null() {
            String::new()
        } else {
            // SAFETY: `ver_ptr` is non-null and NUL-terminated.
            unsafe { CStr::from_ptr(ver_ptr) }
                .to_string_lossy()
                .into_owned()
        };
        if !is_modern_ort_version(&ver) {
            continue;
        }
        for api_ver in (MIN_ORT_MINOR_FOR_V1..=newest_ort_api(&ver)).rev() {
            // SAFETY: `get_api` returns either NULL or a valid static `OrtApi` table for `api_ver`.
            let api_ptr = unsafe { (base.get_api)(api_ver) };
            if !api_ptr.is_null() {
                // SAFETY: `OrtApi` returned by `OrtApiBase::GetApi` is static for library lifetime.
                let api: &'static OrtApi = unsafe { &*api_ptr };
                return Ok((lib, api, ver));
            }
        }
    }
    Err("no ONNX Runtime >= 1.12 shared library found".to_owned())
}

unsafe fn take_ort_status(api: &OrtApi, status: *mut c_void) -> Result<(), String> {
    if status.is_null() {
        return Ok(());
    }
    // SAFETY: Caller guarantees `status` is a non-null `OrtStatus*` returned by ORT.
    let msg_ptr = unsafe { (api.get_error_message)(status) };
    let msg = if msg_ptr.is_null() {
        "ONNX Runtime error".to_owned()
    } else {
        // SAFETY: `get_error_message` returns NUL-terminated text owned by `status`.
        unsafe { CStr::from_ptr(msg_ptr) }
            .to_string_lossy()
            .into_owned()
    };
    // SAFETY: Release status before returning error.
    unsafe {
        (api.release_status)(status);
    }
    Err(msg)
}

unsafe fn query_tensor_name(
    api: &OrtApi,
    session: *const c_void,
    allocator: *mut c_void,
    is_input: bool,
) -> Result<CString, String> {
    let mut raw_name: *mut c_char = ptr::null_mut();
    // SAFETY: `session` and `allocator` are valid live ORT handles.
    let st = unsafe {
        if is_input {
            (api.session_get_input_name)(session, 0, allocator, &mut raw_name)
        } else {
            (api.session_get_output_name)(session, 0, allocator, &mut raw_name)
        }
    };
    // SAFETY: `st` came from `SessionGet{Input,Output}Name`.
    unsafe { take_ort_status(api, st) }?;
    if raw_name.is_null() {
        return Err("missing ORT tensor name".to_owned());
    }
    // SAFETY: `raw_name` is a NUL-terminated C string allocated by `allocator`.
    let owned = unsafe { CStr::from_ptr(raw_name) }.to_owned();
    // SAFETY: Free C string with the same ORT default allocator.
    let _ = unsafe { (api.allocator_free)(allocator, raw_name.cast()) };
    Ok(owned)
}

unsafe fn query_input_dims(api: &OrtApi, session: *const c_void) -> (usize, usize) {
    let mut type_info: *mut c_void = ptr::null_mut();
    // SAFETY: `session` is a live `OrtSession*`.
    let st = unsafe { (api.session_get_input_type_info)(session, 0, &mut type_info) };
    if !st.is_null() || type_info.is_null() {
        if !st.is_null() {
            // SAFETY: Valid `OrtStatus*`.
            unsafe { (api.release_status)(st) };
        }
        return (320, 320);
    }
    let mut tensor_info: *const c_void = ptr::null();
    // SAFETY: `type_info` is a live `OrtTypeInfo*`.
    let st2 = unsafe { (api.cast_type_info_to_tensor_info)(type_info, &mut tensor_info) };
    let mut dims_out = (320usize, 320usize);
    if st2.is_null() && !tensor_info.is_null() {
        let mut ndim = 0usize;
        // SAFETY: `tensor_info` is borrowed from `type_info`.
        let st3 = unsafe { (api.get_dimensions_count)(tensor_info, &mut ndim) };
        if st3.is_null() && ndim == 4 {
            let mut dims = [0i64; 4];
            // SAFETY: `dims` holds 4 `i64`s matching `ndim == 4`.
            let st4 = unsafe { (api.get_dimensions)(tensor_info, dims.as_mut_ptr(), 4) };
            if st4.is_null() && dims[2] > 0 && dims[3] > 0 {
                dims_out = (
                    (dims[3] as usize).clamp(160, 1280),
                    (dims[2] as usize).clamp(160, 1280),
                );
            } else if !st4.is_null() {
                // SAFETY: Valid `OrtStatus*`.
                unsafe { (api.release_status)(st4) };
            }
        } else if !st3.is_null() {
            // SAFETY: Valid `OrtStatus*`.
            unsafe { (api.release_status)(st3) };
        }
    } else if !st2.is_null() {
        // SAFETY: Valid `OrtStatus*`.
        unsafe { (api.release_status)(st2) };
    }
    // SAFETY: Release owned `type_info`.
    unsafe { (api.release_type_info)(type_info) };
    dims_out
}

pub struct OrtPoseEngine {
    _lib: dynlib::SharedLib,
    api: &'static OrtApi,
    env: *mut c_void,
    session: *mut c_void,
    mem_info: *mut c_void,
    input_name: CString,
    output_name: CString,
    pub input_w: usize,
    pub input_h: usize,
    pub version: String,
    pub model_path: PathBuf,
}

// SAFETY: `OrtSession::Run` and immutable metadata lookups in ORT C-API are thread-safe.
unsafe impl Send for OrtPoseEngine {}
// SAFETY: `OrtSession::Run` and immutable metadata lookups in ORT C-API are thread-safe.
unsafe impl Sync for OrtPoseEngine {}

impl Drop for OrtPoseEngine {
    fn drop(&mut self) {
        // SAFETY: Release owned ORT handles in reverse dependency order.
        unsafe {
            if !self.mem_info.is_null() {
                (self.api.release_memory_info)(self.mem_info);
            }
            if !self.session.is_null() {
                (self.api.release_session)(self.session);
            }
            if !self.env.is_null() {
                (self.api.release_env)(self.env);
            }
        }
    }
}

struct SessionOptsGuard {
    api: &'static OrtApi,
    ptr: *mut c_void,
}

impl Drop for SessionOptsGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: Owned `OrtSessionOptions*`.
            unsafe { (self.api.release_session_options)(self.ptr) };
        }
    }
}

struct ValueGuard {
    api: &'static OrtApi,
    ptr: *mut c_void,
}

impl Drop for ValueGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: Owned `OrtValue*`.
            unsafe { (self.api.release_value)(self.ptr) };
        }
    }
}

struct TypeInfoGuard {
    api: &'static OrtApi,
    ptr: *mut c_void,
}

impl Drop for TypeInfoGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: Owned `OrtTensorTypeAndShapeInfo*`.
            unsafe { (self.api.release_tensor_type_and_shape_info)(self.ptr) };
        }
    }
}

impl OrtPoseEngine {
    pub fn load_default() -> Result<Self, String> {
        let model_path = collect_model_candidates()
            .into_iter()
            .find(|p| p.is_file())
            .ok_or_else(|| "yolov8n-pose.onnx not found".to_owned())?;
        Self::load_from_path(&model_path)
    }

    pub fn load_from_path(model_path: &Path) -> Result<Self, String> {
        let (lib, api, version) = load_modern_ort_library()?;
        let mut env: *mut c_void = ptr::null_mut();
        // SAFETY: Valid static log id and output pointer.
        let st_env =
            unsafe { (api.create_env)(ORT_LOGGING_LEVEL_WARNING, c"iris_pose".as_ptr(), &mut env) };
        // SAFETY: `st_env` returned from `CreateEnv`.
        unsafe { take_ort_status(api, st_env) }?;

        let mut opts_ptr: *mut c_void = ptr::null_mut();
        // SAFETY: Valid output pointer.
        let st_opts = unsafe { (api.create_session_options)(&mut opts_ptr) };
        if let Err(err) = unsafe { take_ort_status(api, st_opts) } {
            // SAFETY: Release partially initialized `env`.
            unsafe { (api.release_env)(env) };
            return Err(err);
        }
        let opts = SessionOptsGuard { api, ptr: opts_ptr };
        // SAFETY: `opts.ptr` is a live `OrtSessionOptions*`; slot 130 (`AddSessionConfigEntry`) exists on ORT >= 1.12.
        unsafe {
            let _ = take_ort_status(
                api,
                (api.set_session_graph_opt_level)(opts.ptr, ORT_ENABLE_ALL),
            );
            let _ = take_ort_status(api, (api.set_intra_op_num_threads)(opts.ptr, 2));
            let _ = take_ort_status(api, (api.set_inter_op_num_threads)(opts.ptr, 1));
            let _ = take_ort_status(api, (api.enable_cpu_mem_arena)(opts.ptr));
            let _ = take_ort_status(api, (api.enable_mem_pattern)(opts.ptr));
            let _ = take_ort_status(
                api,
                (api.add_session_config_entry)(
                    opts.ptr,
                    c"session.intra_op.allow_spinning".as_ptr(),
                    c"0".as_ptr(),
                ),
            );
            let _ = take_ort_status(
                api,
                (api.add_session_config_entry)(
                    opts.ptr,
                    c"session.inter_op.allow_spinning".as_ptr(),
                    c"0".as_ptr(),
                ),
            );
        }

        let mut session: *mut c_void = ptr::null_mut();
        #[cfg(target_os = "windows")]
        let st_sess = {
            use std::os::windows::ffi::OsStrExt;
            let mut wide: Vec<u16> = model_path.as_os_str().encode_wide().collect();
            wide.push(0);
            // SAFETY: `env`, `wide`, and `opts.ptr` are valid.
            unsafe { (api.create_session)(env, wide.as_ptr(), opts.ptr, &mut session) }
        };
        #[cfg(not(target_os = "windows"))]
        let st_sess = {
            let path_c = CString::new(model_path.to_string_lossy().as_bytes())
                .map_err(|e| format!("invalid model path: {e}"))?;
            // SAFETY: `env`, `path_c`, and `opts.ptr` are valid.
            unsafe { (api.create_session)(env, path_c.as_ptr(), opts.ptr, &mut session) }
        };
        if let Err(err) = unsafe { take_ort_status(api, st_sess) } {
            // SAFETY: `session` was not created; release `env`.
            unsafe { (api.release_env)(env) };
            return Err(err);
        }

        let mut allocator: *mut c_void = ptr::null_mut();
        // SAFETY: Query process default allocator owned by ORT.
        let st_alloc = unsafe { (api.get_allocator_with_default_options)(&mut allocator) };
        if let Err(err) = unsafe { take_ort_status(api, st_alloc) } {
            // SAFETY: Clean up `session` and `env` on init error.
            unsafe {
                (api.release_session)(session);
                (api.release_env)(env);
            }
            return Err(err);
        }

        let input_name = match unsafe { query_tensor_name(api, session, allocator, true) } {
            Ok(name) => name,
            Err(err) => {
                unsafe {
                    (api.release_session)(session);
                    (api.release_env)(env);
                }
                return Err(err);
            }
        };
        let output_name = match unsafe { query_tensor_name(api, session, allocator, false) } {
            Ok(name) => name,
            Err(err) => {
                unsafe {
                    (api.release_session)(session);
                    (api.release_env)(env);
                }
                return Err(err);
            }
        };
        let (input_w, input_h) = unsafe { query_input_dims(api, session) };

        let mut mem_info: *mut c_void = ptr::null_mut();
        // SAFETY: Allocate persistent CPU `OrtMemoryInfo*`.
        let st_mem = unsafe {
            (api.create_cpu_memory_info)(ORT_ARENA_ALLOCATOR, ORT_MEM_TYPE_DEFAULT, &mut mem_info)
        };
        if let Err(err) = unsafe { take_ort_status(api, st_mem) } {
            unsafe {
                (api.release_session)(session);
                (api.release_env)(env);
            }
            return Err(err);
        }

        Ok(Self {
            _lib: lib,
            api,
            env,
            session,
            mem_info,
            input_name,
            output_name,
            input_w,
            input_h,
            version,
            model_path: model_path.to_path_buf(),
        })
    }

    pub fn global() -> Option<&'static Arc<Self>> {
        static ENGINE: OnceLock<Option<Arc<OrtPoseEngine>>> = OnceLock::new();
        ENGINE
            .get_or_init(|| Self::load_default().ok().map(Arc::new))
            .as_ref()
    }

    pub fn infer_rgba(
        &self,
        rgba: &[u8],
        sw: usize,
        sh: usize,
        scratch: &mut Vec<f32>,
    ) -> Result<Vec<NeuralPersonDet>, String> {
        if sw == 0 || sh == 0 || rgba.len() < sw * sh * 4 {
            return Ok(Vec::new());
        }
        let lb = letterbox_rgba_to_nchw(rgba, sw, sh, self.input_w, self.input_h, scratch);
        let in_shape = [1i64, 3, self.input_h as i64, self.input_w as i64];
        let mut in_val_ptr: *mut c_void = ptr::null_mut();
        // SAFETY: `scratch` stays alive for the duration of `Run` and holds `3 * in_h * in_w` floats.
        let st_in = unsafe {
            (self.api.create_tensor_with_data_as_ort_value)(
                self.mem_info,
                scratch.as_mut_ptr().cast(),
                scratch.len() * std::mem::size_of::<f32>(),
                in_shape.as_ptr(),
                in_shape.len(),
                ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT,
                &mut in_val_ptr,
            )
        };
        // SAFETY: `st_in` came from `CreateTensorWithDataAsOrtValue`.
        unsafe { take_ort_status(self.api, st_in) }?;
        let _in_guard = ValueGuard {
            api: self.api,
            ptr: in_val_ptr,
        };

        let in_names = [self.input_name.as_ptr()];
        let out_names = [self.output_name.as_ptr()];
        let in_vals = [in_val_ptr.cast_const()];
        let mut out_val_ptr: *mut c_void = ptr::null_mut();
        // SAFETY: All tensor names and value arrays match length 1.
        let st_run = unsafe {
            (self.api.run)(
                self.session,
                ptr::null(),
                in_names.as_ptr(),
                in_vals.as_ptr(),
                1,
                out_names.as_ptr(),
                1,
                &mut out_val_ptr,
            )
        };
        // SAFETY: `st_run` came from `Run`.
        unsafe { take_ort_status(self.api, st_run) }?;
        let _out_guard = ValueGuard {
            api: self.api,
            ptr: out_val_ptr,
        };

        let mut shape_info_ptr: *mut c_void = ptr::null_mut();
        // SAFETY: `out_val_ptr` is a live `OrtValue*`.
        let st_shape =
            unsafe { (self.api.get_tensor_type_and_shape)(out_val_ptr, &mut shape_info_ptr) };
        unsafe { take_ort_status(self.api, st_shape) }?;
        let _shape_guard = TypeInfoGuard {
            api: self.api,
            ptr: shape_info_ptr,
        };

        let mut ndim = 0usize;
        // SAFETY: `shape_info_ptr` is valid.
        let st_ndim = unsafe { (self.api.get_dimensions_count)(shape_info_ptr, &mut ndim) };
        unsafe { take_ort_status(self.api, st_ndim) }?;
        if ndim != 3 {
            return Ok(Vec::new());
        }
        let mut dims = [0i64; 3];
        // SAFETY: `dims` matches `ndim == 3`.
        let st_dims = unsafe { (self.api.get_dimensions)(shape_info_ptr, dims.as_mut_ptr(), 3) };
        unsafe { take_ort_status(self.api, st_dims) }?;

        let total = (dims[0].max(0) as usize)
            .saturating_mul(dims[1].max(0) as usize)
            .saturating_mul(dims[2].max(0) as usize);
        if total == 0 {
            return Ok(Vec::new());
        }
        let mut data_ptr: *mut c_void = ptr::null_mut();
        // SAFETY: `out_val_ptr` holds float tensor data owned by `_out_guard`.
        let st_data = unsafe { (self.api.get_tensor_mutable_data)(out_val_ptr, &mut data_ptr) };
        unsafe { take_ort_status(self.api, st_data) }?;
        if data_ptr.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: Tensor element count equals `total` and data stays valid until `_out_guard` drops.
        let raw = unsafe { std::slice::from_raw_parts(data_ptr.cast::<f32>(), total) };
        Ok(decode_yolo_output(
            raw,
            dims[1] as usize,
            dims[2] as usize,
            lb,
        ))
    }
}

#[derive(Debug, Clone, Copy)]
struct LetterboxTransform {
    pad_x: f32,
    pad_y: f32,
    scaled_w: f32,
    scaled_h: f32,
}

fn letterbox_rgba_to_nchw(
    rgba: &[u8],
    sw: usize,
    sh: usize,
    in_w: usize,
    in_h: usize,
    out: &mut Vec<f32>,
) -> LetterboxTransform {
    let plane = in_w * in_h;
    let total = plane * 3;
    if out.len() != total {
        out.resize(total, 114.0 / 255.0);
    } else {
        out.fill(114.0 / 255.0);
    }
    let scale = (in_w as f32 / sw as f32).min(in_h as f32 / sh as f32);
    let nw = ((sw as f32 * scale).round() as usize).clamp(1, in_w);
    let nh = ((sh as f32 * scale).round() as usize).clamp(1, in_h);
    let pad_x = (in_w - nw) / 2;
    let pad_y = (in_h - nh) / 2;
    let inv_255 = 1.0f32 / 255.0f32;
    let max_sx = (sw - 1) as f32;
    let max_sy = (sh - 1) as f32;
    let sx_scale = sw as f32 / nw as f32;
    let sy_scale = sh as f32 / nh as f32;

    let (r_plane, rest) = out.split_at_mut(plane);
    let (g_plane, b_plane) = rest.split_at_mut(plane);

    for dy in 0..nh {
        let fy = ((dy as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, max_sy);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        let row0 = y0 * sw * 4;
        let row1 = y1 * sw * 4;
        let dst_row = (pad_y + dy) * in_w + pad_x;

        for dx in 0..nw {
            let fx = ((dx as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, max_sx);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;
            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;

            let p00 = row0 + x0 * 4;
            let p10 = row0 + x1 * 4;
            let p01 = row1 + x0 * 4;
            let p11 = row1 + x1 * 4;

            let dst = dst_row + dx;
            r_plane[dst] = (rgba[p00] as f32 * w00
                + rgba[p10] as f32 * w10
                + rgba[p01] as f32 * w01
                + rgba[p11] as f32 * w11)
                * inv_255;
            g_plane[dst] = (rgba[p00 + 1] as f32 * w00
                + rgba[p10 + 1] as f32 * w10
                + rgba[p01 + 1] as f32 * w01
                + rgba[p11 + 1] as f32 * w11)
                * inv_255;
            b_plane[dst] = (rgba[p00 + 2] as f32 * w00
                + rgba[p10 + 2] as f32 * w10
                + rgba[p01 + 2] as f32 * w01
                + rgba[p11 + 2] as f32 * w11)
                * inv_255;
        }
    }

    LetterboxTransform {
        pad_x: pad_x as f32,
        pad_y: pad_y as f32,
        scaled_w: nw as f32,
        scaled_h: nh as f32,
    }
}

fn iou_norm(a: &NeuralPersonDet, b: &NeuralPersonDet) -> f32 {
    let ax0 = a.nx - a.nw * 0.5;
    let ay0 = a.ny - a.nh * 0.5;
    let ax1 = a.nx + a.nw * 0.5;
    let ay1 = a.ny + a.nh * 0.5;
    let bx0 = b.nx - b.nw * 0.5;
    let by0 = b.ny - b.nh * 0.5;
    let bx1 = b.nx + b.nw * 0.5;
    let by1 = b.ny + b.nh * 0.5;
    let ix = (ax1.min(bx1) - ax0.max(bx0)).max(0.0);
    let iy = (ay1.min(by1) - ay0.max(by0)).max(0.0);
    let inter = ix * iy;
    let union = (a.nw * a.nh + b.nw * b.nh - inter).max(1e-6);
    inter / union
}

fn decode_yolo_output(
    raw: &[f32],
    d1: usize,
    d2: usize,
    lb: LetterboxTransform,
) -> Vec<NeuralPersonDet> {
    let (channels, anchors, channels_first) = if d1 == 56 || d1 == 84 {
        (d1, d2, true)
    } else if d2 == 56 || d2 == 84 {
        (d2, d1, false)
    } else {
        return Vec::new();
    };
    let read_val = |c: usize, a: usize| -> f32 {
        if channels_first {
            raw[c * anchors + a]
        } else {
            raw[a * channels + c]
        }
    };

    let has_pose = channels == 56;
    let mut cands = Vec::new();
    for a in 0..anchors {
        let score = read_val(4, a);
        if score < 0.24 {
            continue;
        }
        let cx = ((read_val(0, a) - lb.pad_x) / lb.scaled_w).clamp(0.01, 0.99);
        let cy = ((read_val(1, a) - lb.pad_y) / lb.scaled_h).clamp(0.01, 0.99);
        let bw = (read_val(2, a) / lb.scaled_w).clamp(0.02, 1.0);
        let bh = (read_val(3, a) / lb.scaled_h).clamp(0.03, 1.0);
        if bw * bh < 0.0012 {
            continue;
        }

        let mut keypoints = [NeuralKeypoint::default(); NUM_COCO_KEYPOINTS];
        let mut visible_kps = 0u8;
        if has_pose {
            for (k, kp) in keypoints.iter_mut().enumerate() {
                let base = 5 + k * 3;
                let kx = ((read_val(base, a) - lb.pad_x) / lb.scaled_w).clamp(0.0, 1.0);
                let ky = ((read_val(base + 1, a) - lb.pad_y) / lb.scaled_h).clamp(0.0, 1.0);
                let vis = read_val(base + 2, a).clamp(0.0, 1.0);
                *kp = NeuralKeypoint {
                    nx: kx,
                    ny: ky,
                    vis,
                };
                if vis >= 0.35 {
                    visible_kps += 1;
                }
            }
        }

        let (head_nx, head_ny) = compute_head_aimpoint(cx, cy, bh, &keypoints, has_pose);
        let (com_nx, com_ny) = compute_com_aimpoint(cx, cy, bh, &keypoints, has_pose);

        cands.push(NeuralPersonDet {
            nx: cx,
            ny: cy,
            nw: bw,
            nh: bh,
            score: score.clamp(0.0, 1.0),
            head_nx,
            head_ny,
            com_nx,
            com_ny,
            keypoints,
            visible_kps,
        });
    }

    cands.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<NeuralPersonDet> = Vec::with_capacity(MAX_NEURAL_DETS);
    for det in cands {
        if kept.iter().any(|k| iou_norm(k, &det) > 0.45) {
            continue;
        }
        kept.push(det);
        if kept.len() >= MAX_NEURAL_DETS {
            break;
        }
    }
    kept
}

fn compute_head_aimpoint(
    cx: f32,
    cy: f32,
    bh: f32,
    kps: &[NeuralKeypoint; NUM_COCO_KEYPOINTS],
    has_pose: bool,
) -> (f32, f32) {
    if has_pose {
        const WEIGHTS: [(usize, f32); 5] = [(0, 2.4), (1, 1.7), (2, 1.7), (3, 0.9), (4, 0.9)];
        let mut sx = 0.0f32;
        let mut sy = 0.0f32;
        let mut wsum = 0.0f32;
        for (idx, w) in WEIGHTS {
            let kp = kps[idx];
            if kp.vis >= 0.35 {
                let eff = w * kp.vis;
                sx += kp.nx * eff;
                sy += kp.ny * eff;
                wsum += eff;
            }
        }
        if wsum > 0.0 {
            return ((sx / wsum).clamp(0.01, 0.99), (sy / wsum).clamp(0.01, 0.99));
        }
    }
    let top = (cy - bh * 0.5).max(0.0);
    (cx.clamp(0.01, 0.99), (top + bh * 0.14).clamp(0.01, 0.99))
}

fn compute_com_aimpoint(
    cx: f32,
    cy: f32,
    bh: f32,
    kps: &[NeuralKeypoint; NUM_COCO_KEYPOINTS],
    has_pose: bool,
) -> (f32, f32) {
    let top = (cy - bh * 0.5).max(0.0);
    let bottom = (cy + bh * 0.5).min(1.0);
    if has_pose {
        let ls = kps[5];
        let rs = kps[6];
        let lh = kps[11];
        let rh = kps[12];
        let has_sh = ls.vis >= 0.35 && rs.vis >= 0.35;
        let has_hip = lh.vis >= 0.35 && rh.vis >= 0.35;
        if has_sh {
            let sx = (ls.nx + rs.nx) * 0.5;
            let sy = (ls.ny + rs.ny) * 0.5;
            if has_hip {
                let hx = (lh.nx + rh.nx) * 0.5;
                let hy = (lh.ny + rh.ny) * 0.5;
                return (
                    (0.68 * sx + 0.32 * hx).clamp(0.01, 0.99),
                    (0.68 * sy + 0.32 * hy).clamp(0.01, 0.99),
                );
            }
            return (
                sx.clamp(0.01, 0.99),
                (sy + bh * 0.14).min(bottom - bh * 0.12).clamp(0.01, 0.99),
            );
        }
    }
    (cx.clamp(0.01, 0.99), (top + bh * 0.38).clamp(0.01, 0.99))
}

pub(crate) struct NeuralBus {
    trigger_lock: Mutex<u64>,
    trigger_cv: Condvar,
    latest: Mutex<NeuralFrameSnapshot>,
    done_cv: Condvar,
    sync_waiters: AtomicUsize,
    global_status: i32,
}

struct SyncWaiterGuard<'a>(&'a AtomicUsize);

impl Drop for SyncWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl NeuralBus {
    pub fn new(global_status: i32) -> Arc<Self> {
        Arc::new(Self {
            trigger_lock: Mutex::new(0),
            trigger_cv: Condvar::new(),
            latest: Mutex::new(NeuralFrameSnapshot {
                frame_seq: 0,
                infer_us: 0,
                status: global_status,
                detections: Vec::new(),
            }),
            done_cv: Condvar::new(),
            sync_waiters: AtomicUsize::new(0),
            global_status,
        })
    }

    pub fn notify_frame(&self, seq: u64) {
        if let Ok(mut pending) = self.trigger_lock.lock() {
            *pending = (*pending).max(seq);
            self.trigger_cv.notify_all();
        }
    }

    pub fn notify_stop(&self) {
        self.trigger_cv.notify_all();
        self.done_cv.notify_all();
    }

    pub fn read_snapshot(&self, wait_ms: u64, target_seq: u64) -> NeuralFrameSnapshot {
        let _wait_guard = if wait_ms > 0 {
            self.sync_waiters.fetch_add(1, Ordering::AcqRel);
            self.trigger_cv.notify_all();
            Some(SyncWaiterGuard(&self.sync_waiters))
        } else {
            None
        };
        let Ok(mut guard) = self.latest.lock() else {
            return NeuralFrameSnapshot {
                status: self.global_status,
                ..Default::default()
            };
        };
        if wait_ms > 0 && self.global_status == 1 && guard.frame_seq < target_seq {
            let deadline = Duration::from_millis(wait_ms.min(500));
            let res = self
                .done_cv
                .wait_timeout_while(guard, deadline, |snap| snap.frame_seq < target_seq);
            if let Ok((g, _)) = res {
                guard = g;
            } else {
                return NeuralFrameSnapshot {
                    status: self.global_status,
                    ..Default::default()
                };
            }
        }
        guard.clone()
    }
}

pub(crate) fn spawn_neural_worker(
    cam_id: i64,
    shared: Arc<Mutex<CameraSharedState>>,
    stop: Arc<AtomicBool>,
    bus: Arc<NeuralBus>,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name(format!("iris-neural-{cam_id}"))
        .spawn(move || run_neural_worker(shared, stop, bus))
        .ok()
}

fn run_neural_worker(
    shared: Arc<Mutex<CameraSharedState>>,
    stop: Arc<AtomicBool>,
    bus: Arc<NeuralBus>,
) {
    const MIN_INFER_INTERVAL: Duration = Duration::from_millis(80);
    let Some(engine) = OrtPoseEngine::global() else {
        return;
    };
    let mut local_rgba = Vec::<u8>::new();
    let mut scratch = vec![0.0f32; engine.input_w * engine.input_h * 3];
    let mut last_processed_seq = 0u64;
    let mut last_infer_started = Instant::now() - Duration::from_millis(200);

    while !stop.load(Ordering::Acquire) {
        let target_seq = {
            let Ok(mut pending) = bus.trigger_lock.lock() else {
                break;
            };
            while !stop.load(Ordering::Acquire) && *pending <= last_processed_seq {
                let res = bus
                    .trigger_cv
                    .wait_timeout(pending, Duration::from_millis(120));
                match res {
                    Ok((g, _)) => pending = g,
                    Err(_) => return,
                }
            }
            while !stop.load(Ordering::Acquire) && bus.sync_waiters.load(Ordering::Acquire) == 0 {
                let elapsed = last_infer_started.elapsed();
                if elapsed >= MIN_INFER_INTERVAL {
                    break;
                }
                let wait_rem = MIN_INFER_INTERVAL.saturating_sub(elapsed);
                match bus.trigger_cv.wait_timeout(pending, wait_rem) {
                    Ok((g, _)) => pending = g,
                    Err(_) => return,
                }
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            *pending
        };

        let frame_info = {
            let Ok(guard) = shared.lock() else {
                break;
            };
            if guard.mode != CAM_MODE_LIVE
                || guard.width == 0
                || guard.height == 0
                || guard.seq <= last_processed_seq
            {
                None
            } else {
                let need = (guard.width as usize) * (guard.height as usize) * 4;
                if guard.rgba.len() < need {
                    None
                } else {
                    local_rgba.resize(need, 255);
                    local_rgba.copy_from_slice(&guard.rgba[..need]);
                    Some((guard.seq, guard.width as usize, guard.height as usize))
                }
            }
        };

        let Some((seq, sw, sh)) = frame_info else {
            last_processed_seq = last_processed_seq.max(target_seq);
            continue;
        };
        last_processed_seq = seq;

        let t0 = Instant::now();
        last_infer_started = t0;
        let dets = engine
            .infer_rgba(&local_rgba, sw, sh, &mut scratch)
            .unwrap_or_default();
        let infer_us = t0.elapsed().as_micros().min(i64::MAX as u128) as u64;

        if let Ok(mut snap) = bus.latest.lock() {
            snap.frame_seq = seq;
            snap.infer_us = infer_us;
            snap.status = 1;
            snap.detections = dets;
            bus.done_cv.notify_all();
        }
    }
}

pub(crate) fn write_neural_snapshot_to_buf(
    snap: &NeuralFrameSnapshot,
    mirror: bool,
    out_buf: &mut [u8],
) -> usize {
    const PAIR_SWAPS: [(usize, usize); 8] = [
        (1, 2),
        (3, 4),
        (5, 6),
        (7, 8),
        (9, 10),
        (11, 12),
        (13, 14),
        (15, 16),
    ];
    let min_bytes = (NEURAL_HEADER_I64 + MAX_NEURAL_DETS * NEURAL_DET_STRIDE_I64) * 8;
    if out_buf.len() < min_bytes {
        return 0;
    }
    let write_i64 = |buf: &mut [u8], slot: usize, val: i64| {
        let off = slot * 8;
        buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
    };
    let to_e4 = |v: f32| -> i64 { (v.clamp(0.0, 1.0) * 10_000.0).round() as i64 };
    let flip_x = |x: f32| -> f32 {
        if mirror {
            (1.0 - x).clamp(0.0, 1.0)
        } else {
            x
        }
    };

    let count = snap.detections.len().min(MAX_NEURAL_DETS);
    write_i64(out_buf, 0, count as i64);
    write_i64(out_buf, 1, (snap.frame_seq & 0x7FFF_FFFF) as i64);
    write_i64(out_buf, 2, snap.infer_us.min(i64::MAX as u64) as i64);
    write_i64(out_buf, 3, i64::from(snap.status));

    for (idx, det) in snap.detections.iter().take(count).enumerate() {
        let base = NEURAL_HEADER_I64 + idx * NEURAL_DET_STRIDE_I64;
        write_i64(out_buf, base, to_e4(flip_x(det.nx)));
        write_i64(out_buf, base + 1, to_e4(det.ny));
        write_i64(out_buf, base + 2, to_e4(det.nw));
        write_i64(out_buf, base + 3, to_e4(det.nh));
        write_i64(out_buf, base + 4, to_e4(det.score));
        write_i64(out_buf, base + 5, to_e4(flip_x(det.head_nx)));
        write_i64(out_buf, base + 6, to_e4(det.head_ny));
        write_i64(out_buf, base + 7, to_e4(flip_x(det.com_nx)));
        write_i64(out_buf, base + 8, to_e4(det.com_ny));

        let mut kps = det.keypoints;
        if mirror {
            for (l, r) in PAIR_SWAPS {
                kps.swap(l, r);
            }
        }
        for (k, kp) in kps.iter().enumerate() {
            let slot = base + 9 + k * 2;
            if kp.vis >= 0.32 {
                write_i64(out_buf, slot, to_e4(flip_x(kp.nx)));
                write_i64(out_buf, slot + 1, to_e4(kp.ny));
            } else {
                write_i64(out_buf, slot, -1);
                write_i64(out_buf, slot + 1, -1);
            }
        }
        write_i64(out_buf, base + 43, i64::from(det.visible_kps));
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_legacy_winml_ort_version() {
        assert!(!is_modern_ort_version("1.0.191121-1121.1.vb.a4b1446"));
        assert!(!is_modern_ort_version("1.10.0"));
        assert!(is_modern_ort_version("1.12.0"));
        assert!(is_modern_ort_version("1.24.4"));
    }

    #[test]
    fn asks_a_library_only_for_versions_that_it_knows() {
        assert_eq!(newest_ort_api("1.17.1"), 17);
        assert_eq!(newest_ort_api("1.24.4"), 24);
        assert_eq!(newest_ort_api("1.26.0"), NEWEST_ORT_API);
        assert_eq!(newest_ort_api("2.0.0"), NEWEST_ORT_API);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn tries_the_copy_that_comes_with_windows_last() {
        let cands = collect_ort_dll_candidates();
        let by_name = Path::new("onnxruntime.dll");
        assert_eq!(
            cands.iter().position(|c| c == by_name),
            Some(cands.len() - 1)
        );
        assert!(within(
            Path::new(r"c:\windows\System32"),
            Path::new(r"C:\Windows")
        ));
        assert!(!within(
            Path::new(r"C:\Windows Kits"),
            Path::new(r"C:\Windows")
        ));
    }

    #[test]
    fn loads_modern_ort_and_decodes_synthetic_or_empty_frame() {
        let model_cand = collect_model_candidates().into_iter().find(|p| p.is_file());
        let Some(model_path) = model_cand else {
            panic!("expected downloaded yolov8n-pose.onnx model file");
        };
        let engine = OrtPoseEngine::load_from_path(&model_path)
            .expect("modern ONNX Runtime >= 1.12 should load yolov8n-pose.onnx");
        assert!(
            is_modern_ort_version(&engine.version),
            "got {}",
            engine.version
        );
        assert_eq!(engine.input_w, 320);
        assert_eq!(engine.input_h, 192);

        let rgba = vec![114u8; 640 * 360 * 4];
        let mut scratch = Vec::new();
        let dets = engine
            .infer_rgba(&rgba, 640, 360, &mut scratch)
            .expect("empty gray frame inference should succeed");
        assert!(
            dets.is_empty(),
            "uniform frame must yield 0 human detections"
        );
    }

    #[test]
    fn pose_aimpoints_prefer_visible_head_and_chest_keypoints() {
        let mut kps = [NeuralKeypoint::default(); NUM_COCO_KEYPOINTS];
        kps[0] = NeuralKeypoint {
            nx: 0.42,
            ny: 0.22,
            vis: 0.96,
        };
        kps[1] = NeuralKeypoint {
            nx: 0.43,
            ny: 0.20,
            vis: 0.92,
        };
        kps[2] = NeuralKeypoint {
            nx: 0.41,
            ny: 0.20,
            vis: 0.90,
        };
        kps[5] = NeuralKeypoint {
            nx: 0.36,
            ny: 0.34,
            vis: 0.95,
        };
        kps[6] = NeuralKeypoint {
            nx: 0.48,
            ny: 0.34,
            vis: 0.95,
        };
        kps[11] = NeuralKeypoint {
            nx: 0.38,
            ny: 0.58,
            vis: 0.88,
        };
        kps[12] = NeuralKeypoint {
            nx: 0.46,
            ny: 0.58,
            vis: 0.88,
        };

        let (hx, hy) = compute_head_aimpoint(0.42, 0.50, 0.70, &kps, true);
        let (cx, cy) = compute_com_aimpoint(0.42, 0.50, 0.70, &kps, true);
        assert!((hx - 0.42).abs() < 0.01 && (hy - 0.21).abs() < 0.02);
        assert!((cx - 0.42).abs() < 0.01 && (cy - (0.68 * 0.34 + 0.32 * 0.58)).abs() < 0.01);
    }

    #[test]
    fn mirror_swaps_left_right_keypoints_and_flips_x() {
        let mut kps = [NeuralKeypoint::default(); NUM_COCO_KEYPOINTS];
        kps[5] = NeuralKeypoint {
            nx: 0.25,
            ny: 0.40,
            vis: 0.95,
        }; // left shoulder
        kps[6] = NeuralKeypoint {
            nx: 0.45,
            ny: 0.42,
            vis: 0.90,
        }; // right shoulder
        let snap = NeuralFrameSnapshot {
            frame_seq: 9,
            infer_us: 34_000,
            status: 1,
            detections: vec![NeuralPersonDet {
                nx: 0.35,
                ny: 0.50,
                nw: 0.24,
                nh: 0.60,
                score: 0.92,
                head_nx: 0.35,
                head_ny: 0.25,
                com_nx: 0.35,
                com_ny: 0.45,
                keypoints: kps,
                visible_kps: 2,
            }],
        };
        let mut buf = vec![0u8; 4096];
        let written = write_neural_snapshot_to_buf(&snap, true, &mut buf);
        assert_eq!(written, 1);
        let read_i64 = |slot: usize| -> i64 {
            i64::from_le_bytes(buf[slot * 8..slot * 8 + 8].try_into().expect("8 bytes"))
        };
        assert_eq!(read_i64(4), 6500); // flipped center nx = 1.0 - 0.35
                                       // Left shoulder slot (kp 5 -> base + 9 + 10 = slot 23) should now hold flipped right shoulder (1.0 - 0.45 = 0.55)
        assert_eq!(read_i64(23), 5500);
        // Right shoulder slot (kp 6 -> base + 9 + 12 = slot 25) should now hold flipped left shoulder (1.0 - 0.25 = 0.75)
        assert_eq!(read_i64(25), 7500);
    }
}
