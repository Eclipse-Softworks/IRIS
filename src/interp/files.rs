//! Files a program holds open, by handle, and serial ports. The native runtime
//! has the same rules (`iris_file_open` and what follows it).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, OnceLock};

use crate::security::{self, SecurityError};

/// Handles are not used again: one that was closed is refused.
#[derive(Default)]
struct Files {
    opened: i64,
    open: HashMap<i64, Arc<File>>,
}

fn files() -> std::sync::MutexGuard<'static, Files> {
    static FILES: OnceLock<Mutex<Files>> = OnceLock::new();
    let files = FILES.get_or_init(Mutex::default);
    files.lock().unwrap_or_else(|e| e.into_inner())
}

fn held(handle: i64) -> Option<Arc<File>> {
    files().open.get(&handle).cloned()
}

/// Modes are "r", "w" and "a", with "+" to both read and write and, after "w",
/// "x" for a file that must be new. "b" and "t" are allowed and change nothing.
/// Also: whether the mode reads, and whether it writes.
fn options(mode: &str) -> Option<(OpenOptions, bool, bool)> {
    let mut letters = mode.chars();
    let kind = letters.next().filter(|c| "rwa".contains(*c))?;
    let (mut plus, mut fresh) = (false, false);
    for letter in letters {
        match letter {
            '+' => plus = true,
            'x' if kind == 'w' => fresh = true,
            'b' | 't' => {}
            _ => return None,
        }
    }
    let (reads, writes) = (kind == 'r' || plus, kind != 'r' || plus);
    let mut options = OpenOptions::new();
    options.read(reads);
    match kind {
        'r' => options.write(plus),
        'w' if fresh => options.write(true).create_new(true),
        'w' => options.write(true).create(true).truncate(true),
        _ => options.append(true).create(true),
    };
    Some((options, reads, writes))
}

/// The handle of the file, 0 when it cannot be opened.
pub(super) fn open(path: &str, mode: &str) -> Result<i64, SecurityError> {
    let Some((options, reads, writes)) = options(mode) else {
        return Ok(0);
    };
    if reads {
        security::check_fs_read(path)?;
    }
    if writes {
        security::check_fs_write(path)?;
    }
    let limit = security::get_security_policy().max_open_files;
    let mut files = files();
    let current = files.open.len() as u32;
    if limit > 0 && current >= limit {
        return Err(SecurityError::TooManyOpenFiles { current, limit });
    }
    let Ok(file) = options.open(path) else {
        return Ok(0);
    };
    files.opened += 1;
    let handle = files.opened;
    files.open.insert(handle, Arc::new(file));
    Ok(handle)
}

pub(super) fn close(handle: i64) -> bool {
    files().open.remove(&handle).is_some()
}

/// Up to `bytes` bytes, as text: it ends at a zero byte.
pub(super) fn read(handle: i64, bytes: i64) -> String {
    let mut text = Vec::new();
    if let (Some(file), Ok(bytes)) = (held(handle), u64::try_from(bytes)) {
        // What was read before an error still counts.
        let _ = file.as_ref().take(bytes).read_to_end(&mut text);
    }
    text.truncate(text.iter().position(|b| *b == 0).unwrap_or(text.len()));
    String::from_utf8_lossy(&text).into_owned()
}

pub(super) fn write(handle: i64, text: &str) -> Result<bool, SecurityError> {
    let limit = security::get_security_policy().max_file_write_bytes;
    let size = text.len() as u64;
    if limit > 0 && size > limit {
        return Err(SecurityError::FileSizeLimitExceeded { size, limit });
    }
    Ok(held(handle).is_some_and(|file| file.as_ref().write_all(text.as_bytes()).is_ok()))
}

/// At most `most` bytes that a port or a pipe has, after waiting at most
/// `wait_ms` for the first; the next bytes of a plain file.
pub(super) fn receive(handle: i64, most: i64, wait_ms: i64) -> Vec<u8> {
    let Some(file) = held(handle) else {
        return Vec::new();
    };
    let most = usize::try_from(most).unwrap_or(0).min(65536);
    let wait_ms = i32::try_from(wait_ms.max(0)).unwrap_or(i32::MAX);
    let mut bytes = vec![0; most];
    let got = match most {
        0 => 0,
        _ if has_bytes(&file, wait_ms) => file.as_ref().read(&mut bytes).unwrap_or(0),
        _ => 0,
    };
    bytes.truncate(got);
    bytes
}

/// Waits until a read gives at least one byte without waiting, or the time is over.
#[cfg(windows)]
fn has_bytes(file: &File, wait_ms: i32) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Devices::Communication::{ClearCommError, COMSTAT};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let handle = file.as_raw_handle();
    let until = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms as u64);
    loop {
        // Safety: the handle is open while `file` is, and the rest are plain numbers.
        let waiting = unsafe {
            let mut port: COMSTAT = std::mem::zeroed();
            let (mut errors, mut in_pipe) = (0, 0);
            if ClearCommError(handle, &mut errors, &mut port) != 0 {
                port.cbInQue
            } else if PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut in_pipe,
                std::ptr::null_mut(),
            ) != 0
            {
                in_pipe
            } else {
                return true; // a plain file, or an end that a read will tell
            }
        };
        if waiting > 0 || std::time::Instant::now() >= until {
            return waiting > 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[cfg(unix)]
fn has_bytes(file: &File, wait_ms: i32) -> bool {
    use std::os::fd::AsRawFd;
    let mut ready = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // Safety: one descriptor, open while `file` is.
    unsafe { libc::poll(&mut ready, 1, wait_ms) > 0 }
}

/// Writes bytes of any value.
pub(super) fn transmit(handle: i64, bytes: &[u8]) -> Result<bool, SecurityError> {
    let limit = security::get_security_policy().max_file_write_bytes;
    let size = bytes.len() as u64;
    if limit > 0 && size > limit {
        return Err(SecurityError::FileSizeLimitExceeded { size, limit });
    }
    Ok(held(handle).is_some_and(|file| file.as_ref().write_all(bytes).is_ok()))
}

/// The handle of a serial port, set up; 0 when it cannot be opened, -1 when it
/// is no serial port or refuses the speed.
pub(super) fn open_serial(port: &str, baud: i64) -> Result<i64, SecurityError> {
    // From COM10 on, only the long form names a port.
    let named = port
        .get(..3)
        .is_some_and(|start| start.eq_ignore_ascii_case("COM"));
    let handle = if cfg!(windows) && named && port.len() < 8 {
        open(&format!(r"\\.\{port}"), "r+")?
    } else {
        open(port, "r+")?
    };
    let Some(file) = held(handle) else {
        return Ok(0);
    };
    if set_up_serial(&file, baud).is_some() {
        return Ok(handle);
    }
    close(handle);
    Ok(-1)
}

/// 8 data bits, no parity, one stop bit, no flow control, every byte passed on
/// as it is. A read waits up to two seconds for a byte.
#[cfg(windows)]
fn set_up_serial(file: &File, baud: i64) -> Option<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Devices::Communication::{
        GetCommState, SetCommState, SetCommTimeouts, COMMTIMEOUTS, DCB, NOPARITY, ONESTOPBIT,
    };
    let port = file.as_raw_handle();
    // Safety: both are plain numbers, and the handle is open while `file` is.
    unsafe {
        let mut state: DCB = std::mem::zeroed();
        state.DCBlength = std::mem::size_of::<DCB>() as u32;
        if GetCommState(port, &mut state) == 0 {
            return None;
        }
        state.BaudRate = u32::try_from(baud).ok()?;
        state.ByteSize = 8;
        state.Parity = NOPARITY;
        state.StopBits = ONESTOPBIT;
        // Binary, with DTR and RTS on (bits 0, 4 and 12) and all else off:
        // boards with their own USB stay silent without DTR.
        state._bitfield = 1 | 1 << 4 | 1 << 12;
        let mut waits: COMMTIMEOUTS = std::mem::zeroed();
        waits.ReadTotalTimeoutConstant = 2000;
        waits.WriteTotalTimeoutConstant = 5000;
        (SetCommState(port, &state) != 0 && SetCommTimeouts(port, &waits) != 0).then_some(())
    }
}

#[cfg(unix)]
fn set_up_serial(file: &File, baud: i64) -> Option<()> {
    use std::os::fd::AsRawFd;
    let speed = match baud {
        300 => libc::B300,
        1200 => libc::B1200,
        2400 => libc::B2400,
        4800 => libc::B4800,
        9600 => libc::B9600,
        19200 => libc::B19200,
        38400 => libc::B38400,
        57600 => libc::B57600,
        115200 => libc::B115200,
        230400 => libc::B230400,
        #[cfg(target_os = "linux")]
        460800 => libc::B460800,
        #[cfg(target_os = "linux")]
        500000 => libc::B500000,
        #[cfg(target_os = "linux")]
        921600 => libc::B921600,
        #[cfg(target_os = "linux")]
        1000000 => libc::B1000000,
        #[cfg(target_os = "linux")]
        2000000 => libc::B2000000,
        _ => return None,
    };
    let port = file.as_raw_fd();
    // Safety: a termios is plain numbers, and the descriptor is open while
    // `file` is.
    unsafe {
        let mut state: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(port, &mut state) != 0 {
            return None;
        }
        libc::cfmakeraw(&mut state);
        state.c_iflag &= !(libc::IXOFF);
        state.c_cflag &= !(libc::CSTOPB);
        state.c_cflag |= libc::CREAD | libc::CLOCAL;
        state.c_cc[libc::VMIN] = 0;
        state.c_cc[libc::VTIME] = 20;
        let set = libc::cfsetispeed(&mut state, speed) == 0
            && libc::cfsetospeed(&mut state, speed) == 0
            && libc::tcsetattr(port, libc::TCSANOW, &state) == 0
            // It answers "done" when it could change anything at all.
            && libc::tcgetattr(port, &mut state) == 0
            && libc::cfgetospeed(&state) == speed;
        set.then_some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_read_and_written_in_turn_and_closed_once() {
        let path = std::env::temp_dir().join(format!("iris_files_né_{}", std::process::id()));
        let path = path.to_str().unwrap();
        let file = open(path, "w+").unwrap();
        assert!(write(file, "abcdef").unwrap());
        assert!(close(file) && !close(file));
        assert!(!write(file, "x").unwrap() && read(file, 1).is_empty());
        let file = open(path, "r+b").unwrap();
        assert_eq!(read(file, 2), "ab");
        assert!(write(file, "XY").unwrap());
        assert_eq!(read(file, 100), "ef");
        assert!(close(file));
        assert_eq!(std::fs::read(path).unwrap(), b"abXYef");
        assert_eq!(open(path, "wx").unwrap(), 0, "the file is not new");
        for bad in ["", "q", "+r", "rx", "rw"] {
            assert_eq!(open(path, bad).unwrap(), 0, "{bad:?}");
        }
        assert_eq!(open_serial(path, 9600).unwrap(), -1, "a file is no port");
        std::fs::remove_file(path).unwrap();
        assert_eq!(open_serial(path, 9600).unwrap(), 0);
    }
}
