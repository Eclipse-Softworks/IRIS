//! The libraries that come with the compiler, and that an IRIS program loads
//! when it first needs one.

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};

use crate::ir::module::IrModule;

pub struct Helper {
    /// The name of its crate, and of the library without `lib` and `.dll`.
    pub name: &'static str,
    /// The environment variable that names another copy.
    pub variable: &'static str,
    /// What the names of the functions that load it start with.
    calls: &'static str,
}

/// Windows, for `std.ui`.
pub const UI: Helper = Helper {
    name: "iris_ui_host",
    variable: "IRIS_UI_HOST_LIB",
    calls: "iris_ui_",
};

/// TLS sockets, for `std.net`.
pub const TLS: Helper = Helper {
    name: "iris_net_tls",
    variable: "IRIS_TLS_LIB",
    calls: "iris_tls_",
};

/// Governed policy updates, for `std.evolve`.
pub const EVOLVE: Helper = Helper {
    name: "iris_evolve_host",
    variable: "IRIS_EVOLVE_LIB",
    calls: "iris_evolve_",
};

pub const ALL: [Helper; 3] = [UI, TLS, EVOLVE];

impl Helper {
    pub fn file(&self) -> String {
        format!("{DLL_PREFIX}{}{DLL_SUFFIX}", self.name)
    }

    /// The copy that the environment names, or `None`.
    pub fn named(&self) -> Option<PathBuf> {
        std::env::var_os(self.variable)
            .map(PathBuf::from)
            .filter(|p| p.is_file())
    }

    /// An installed copy: the one that the environment names, one beside the
    /// running `iris`, one in an install prefix, or one in a system folder.
    pub fn installed(&self) -> Option<PathBuf> {
        let file = self.file();
        let beside = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(&file)));
        let prefixes = crate::codegen::build::install_prefix_dirs();
        let in_prefixes = prefixes.iter().flat_map(|prefix| {
            ["bin", "", "lib", "share/iris"]
                .iter()
                .map(|sub| prefix.join(sub).join(&file))
        });
        let system: &[&str] = if cfg!(windows) {
            &[]
        } else {
            &[
                "/usr/local/lib",
                "/usr/lib",
                "/usr/share/iris",
                "/usr/local/share/iris",
            ]
        };
        let in_system = system.iter().map(|dir| Path::new(dir).join(&file));
        self.named().or_else(|| {
            beside
                .into_iter()
                .chain(in_prefixes)
                .chain(in_system)
                .find(|p| p.is_file())
        })
    }

    /// Whether running `module` can load this library.
    pub fn needed_by(&self, module: &IrModule) -> bool {
        let calls = |name: &str| name.starts_with(self.calls);
        // `std.net` declares every call. What matters is which ones run.
        module.extern_fns.iter().any(|f| calls(&f.name))
            && crate::codegen::emit_llvm_ir(module).map_or(true, |llvm| {
                !crate::codegen::build::reachable_calls(&llvm, calls).is_empty()
            })
    }
}
