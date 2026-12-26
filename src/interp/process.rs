//! The shell and Python, run as programs of their own. The native runtime has
//! the same rules (`iris_exec_cmd`, `python_run`).

use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// What a command printed, with "\n" line ends. Its errors go to this
/// program's error output, and it may read this program's input.
fn output(command: &mut Command) -> Option<String> {
    super::release_output();
    let done = command
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .ok()?;
    let mut bytes = done.stdout;
    bytes.truncate(bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len()));
    let text = String::from_utf8(bytes).unwrap_or_else(|e| from_console(e.as_bytes()));
    Some(if cfg!(windows) {
        text.replace("\r\n", "\n")
    } else {
        text
    })
}

/// Programs of Windows itself print in the console's own code page.
#[cfg(windows)]
fn from_console(bytes: &[u8]) -> String {
    use windows_sys::Win32::Globalization::{GetOEMCP, MultiByteToWideChar, CP_UTF8};
    use windows_sys::Win32::System::Console::GetConsoleOutputCP;
    let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
    let mut wide = vec![0u16; bytes.len()];
    // Safety: no code page gives more units than the text has bytes.
    let size = unsafe {
        let page = match GetConsoleOutputCP() {
            0 | CP_UTF8 => GetOEMCP(),
            page => page,
        };
        MultiByteToWideChar(page, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), len)
    };
    String::from_utf16_lossy(&wide[..size.max(0) as usize])
}

#[cfg(not(windows))]
fn from_console(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// What a shell command printed.
pub(super) fn shell(line: &str) -> String {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let shell = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
        let mut command = Command::new(shell);
        // As it is: the shell has its own rules for quotes.
        command.raw_arg("/c").raw_arg(line);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("sh");
        command.args(["-c", line]);
        command
    };
    output(&mut command).unwrap_or_default()
}

/// Python gets the program, its code, the module and so on in variables of its
/// environment, as natively, where they cannot be put on the command line.
const PYTHON_TAKE: &str = "import os; exec(os.environ.pop('IRIS_PYTHON_RUN'))";

const PYTHON_EVAL: &str = "import sys
sys.stdout.write(str(eval(os.environ.pop('IRIS_PYTHON_CODE').strip())))
";

const PYTHON_EXEC: &str = "import sys
code = os.environ.pop('IRIS_PYTHON_CODE')
if os.path.isfile(code):
    import runpy
    sys.argv[0] = code
    sys.path[0] = os.path.dirname(os.path.abspath(code))
    runpy.run_path(code, run_name='__main__')
else:
    exec(code)
";

const PYTHON_CALL: &str = "import functools, importlib, importlib.util, sys, traceback
module, func, arg = (os.environ.pop('IRIS_PYTHON_' + name) for name in ('CODE', 'FUNC', 'ARG'))
try:
    if os.path.isfile(module):
        name = os.path.splitext(os.path.basename(module))[0]
        spec = importlib.util.spec_from_file_location(name, module)
        found = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(found)
    else:
        found = importlib.import_module(module)
    out = str(functools.reduce(getattr, func.split('.'), found)(arg))
except Exception:
    out = 'error: ' + traceback.format_exc()
sys.stdout.write(out)
";

const NO_PYTHON: &str = "error: python not found";

/// The name Python goes by on this machine.
fn python() -> Option<&'static str> {
    static NAME: OnceLock<Option<&'static str>> = OnceLock::new();
    *NAME.get_or_init(|| {
        let names = if cfg!(windows) {
            ["python", "python3"]
        } else {
            ["python3", "python"]
        };
        names.into_iter().find(|name| {
            let probe = Command::new(name).arg("--version").output();
            probe.is_ok_and(|probe| probe.status.success())
        })
    })
}

fn python_run(run: &str, code: &str) -> Option<Command> {
    let mut command = Command::new(python()?);
    command
        .args(["-X", "utf8", "-c", PYTHON_TAKE])
        .env("IRIS_PYTHON_RUN", run)
        .env("IRIS_PYTHON_CODE", code);
    Some(command)
}

/// The value of a Python expression, as text.
pub(super) fn python_eval(code: &str) -> String {
    python_run(PYTHON_EVAL, code)
        .and_then(|mut command| output(&mut command))
        .unwrap_or_else(|| NO_PYTHON.to_owned())
}

/// Runs a Python file, or code: its exit code.
pub(super) fn python_exec(code: &str) -> i64 {
    super::release_output();
    python_run(PYTHON_EXEC, code)
        .and_then(|mut command| command.status().ok()?.code())
        .map_or(-1, i64::from)
}

/// What `func` of a module, or of a Python file, answers for the text `arg`.
pub(super) fn python_call(module: &str, func: &str, arg: &str) -> String {
    python_run(PYTHON_CALL, module)
        .and_then(|mut command| {
            output(
                command
                    .env("IRIS_PYTHON_FUNC", func)
                    .env("IRIS_PYTHON_ARG", arg),
            )
        })
        .unwrap_or_else(|| NO_PYTHON.to_owned())
}

pub(super) fn python_version() -> String {
    python()
        .and_then(|name| output(Command::new(name).arg("--version")))
        .map_or("Python not found".to_owned(), |text| {
            text.lines().next().unwrap_or("").to_owned()
        })
}
