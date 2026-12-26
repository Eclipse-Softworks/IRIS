//! What a program reads from the keyboard, and the size of the terminal. The
//! native runtime has the same rules (`read_stdin_line`, `iris_read_key` and
//! what follows it).

use std::io::{BufRead, IsTerminal, Read};

/// One line of the input without its line end, "" at the end of the input.
pub(super) fn line() -> std::io::Result<String> {
    if std::io::stdin().is_terminal() {
        super::release_output();
    }
    let mut bytes = Vec::new();
    std::io::stdin().lock().read_until(b'\n', &mut bytes)?;
    for end in *b"\n\r" {
        if bytes.last() == Some(&end) {
            bytes.pop();
        }
    }
    bytes.truncate(bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len()));
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A line that the terminal does not show while it is typed.
pub(super) fn password(prompt: &str) -> String {
    super::emit_text(prompt);
    let typed = unseen(true, || line().unwrap_or_default());
    // The Enter key was not shown; a Windows console shows it.
    if cfg!(not(windows)) && std::io::stdin().is_terminal() {
        super::emit_text("\n");
    }
    typed
}

/// One key of the terminal at once, or else one byte of the input: -1 at its
/// end. On Windows, a key without a character is its scan code below zero.
pub(super) fn key() -> i64 {
    if std::io::stdin().is_terminal() {
        super::release_output();
        #[cfg(windows)]
        return pressed();
    }
    unseen(false, || {
        let mut byte = [0];
        match std::io::stdin().read(&mut byte) {
            Ok(1) => i64::from(byte[0]),
            _ => -1,
        }
    })
}

#[cfg(windows)]
fn pressed() -> i64 {
    extern "C" {
        fn _getch() -> i32;
    }
    // Safety: the C library's own function, which takes nothing.
    unsafe {
        match _getch() {
            0 | 224 => -i64::from(_getch()),
            key => i64::from(key),
        }
    }
}

/// `read` while the terminal does not show what is typed.
#[cfg(windows)]
fn unseen<T>(_lines: bool, read: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
        ENABLE_PROCESSED_INPUT, STD_INPUT_HANDLE,
    };
    let mut mode = 0;
    // Safety: a handle that is no console is refused.
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if unsafe { GetConsoleMode(input, &mut mode) } == 0 {
        return read();
    }
    let hidden = (mode | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT) & !ENABLE_ECHO_INPUT;
    unsafe { SetConsoleMode(input, hidden) };
    let typed = read();
    unsafe { SetConsoleMode(input, mode) };
    typed
}

/// `read` while the terminal does not show what is typed; without `lines`, it
/// also gives each key at once.
#[cfg(not(windows))]
fn unseen<T>(lines: bool, read: impl FnOnce() -> T) -> T {
    // Safety: `tcgetattr` fills the settings in, or says that it did not.
    let mut before: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut before) } != 0 {
        return read();
    }
    let mut hidden = before;
    hidden.c_lflag &= !libc::ECHO;
    if !lines {
        hidden.c_lflag &= !libc::ICANON;
        hidden.c_cc[libc::VMIN] = 1;
        hidden.c_cc[libc::VTIME] = 0;
    }
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &hidden) };
    let typed = read();
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &before) };
    typed
}

/// Rows and columns of the terminal: 24 and 80 when the output is none.
pub(super) fn size() -> (i64, i64) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            GetConsoleScreenBufferInfo, GetStdHandle, CONSOLE_SCREEN_BUFFER_INFO, STD_OUTPUT_HANDLE,
        };
        // Safety: the call fills `info` in, or says that it did not.
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
        if unsafe { GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) } != 0 {
            let seen = info.srWindow;
            return (
                i64::from(seen.Bottom) - i64::from(seen.Top) + 1,
                i64::from(seen.Right) - i64::from(seen.Left) + 1,
            );
        }
    }
    #[cfg(not(windows))]
    {
        // Safety: as above.
        let mut seen: libc::winsize = unsafe { std::mem::zeroed() };
        let asked = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut seen) };
        if asked == 0 && seen.ws_row > 0 && seen.ws_col > 0 {
            return (i64::from(seen.ws_row), i64::from(seen.ws_col));
        }
    }
    (24, 80)
}
