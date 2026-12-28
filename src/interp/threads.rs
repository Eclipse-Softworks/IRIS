//! The threads of a running program.
//!
//! As natively, the first one that fails ends the program with its error,
//! whatever the others are doing, and the threads end with the program.

use super::{async_exec, lock_ignoring_poison, Handlers, IrValue, Kept, HANDLERS, KEPT_OUTPUT};
use crate::error::InterpError;
use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a thread waits before it looks whether the program is over.
pub(super) const LOOK: Duration = Duration::from_millis(20);
/// How long a program that is over waits for its threads to notice, and one
/// whose `main` has ended for them to finish.
const GRACE: Duration = Duration::from_secs(1);

/// The stack of a thread that interprets: as much as the first one has. One call in the
/// program takes many calls here, and more so without optimization.
const STACK_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn with_stack() -> std::thread::Builder {
    std::thread::Builder::new().stack_size(STACK_BYTES)
}

/// What the threads of one running program share.
#[derive(Default)]
struct Program {
    over: AtomicBool,
    /// `main` has ended, and the threads have a moment to finish.
    ending: AtomicBool,
    /// The first error, which ended the program.
    failure: Mutex<Option<InterpError>>,
    /// The threads that still run, besides the first.
    running: Mutex<usize>,
    ended: Condvar,
}

thread_local! {
    static PROGRAM: RefCell<Arc<Program>> = RefCell::default();
}

/// Whether `error` only says that a thread was stopped with the program.
fn stopped(error: &InterpError) -> bool {
    match error {
        InterpError::ProgramOver => true,
        InterpError::Located { inner, .. } => stopped(inner),
        _ => false,
    }
}

impl Program {
    fn fail(&self, error: InterpError) {
        if stopped(&error) {
            return;
        }
        let mut failure = lock_ignoring_poison(&self.failure);
        if !self.over.swap(true, Ordering::SeqCst) {
            *failure = Some(error);
        }
    }

    fn wait_for_threads(&self) {
        let deadline = Instant::now() + GRACE;
        let mut running = lock_ignoring_poison(&self.running);
        while *running > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            running = match self.ended.wait_timeout(running, left) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
    }
}

/// Runs a program: `main` is its first thread.
pub(super) fn run_program<T>(
    main: impl FnOnce() -> Result<T, InterpError>,
) -> Result<T, InterpError> {
    let program = Arc::new(Program::default());
    let around = PROGRAM.replace(Arc::clone(&program));
    let value = match main() {
        Ok(value) => {
            program.ending.store(true, Ordering::SeqCst);
            program.wait_for_threads();
            Some(value)
        }
        Err(error) => {
            program.fail(error);
            None
        }
    };
    program.over.store(true, Ordering::SeqCst);
    program.wait_for_threads();
    PROGRAM.set(around);
    let failure = lock_ignoring_poison(&program.failure).take();
    match (failure, value) {
        (None, Some(value)) => Ok(value),
        (failure, _) => Err(failure.unwrap_or(InterpError::ProgramOver)),
    }
}

/// An error when the program is over, so that the thread asking stops too.
pub(super) fn go_on() -> Result<(), InterpError> {
    if PROGRAM.with_borrow(|program| program.over.load(Ordering::Relaxed)) {
        return Err(InterpError::ProgramOver);
    }
    Ok(())
}

/// Whether only threads still run. One that goes on without end is stopped
/// with the program; it is no error then.
pub(super) fn main_has_ended() -> bool {
    PROGRAM.with_borrow(|program| program.ending.load(Ordering::Relaxed))
}

/// Waits until `condvar` is signalled, or a moment: the caller looks again at
/// what it waits for.
pub(super) fn wait<'a, T>(
    condvar: &Condvar,
    guard: MutexGuard<'a, T>,
) -> Result<MutexGuard<'a, T>, InterpError> {
    go_on()?;
    Ok(match condvar.wait_timeout(guard, LOOK) {
        Ok((guard, _)) => guard,
        Err(poisoned) => poisoned.into_inner().0,
    })
}

/// Sleeps for `ms` milliseconds, or until the program is over.
pub(super) fn pause(ms: i64) -> Result<(), InterpError> {
    let start = Instant::now();
    let whole = Duration::from_millis(ms.max(0) as u64);
    std::thread::yield_now();
    loop {
        go_on()?;
        let left = whole.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(LOOK));
    }
}

/// Starts a thread of the program that runs `body`.
pub(super) fn start(
    body: impl FnOnce() -> Result<Vec<IrValue>, InterpError> + Send + 'static,
) -> JoinHandle<()> {
    let inherited = Inherited::here();
    let program = Arc::clone(&inherited.program);
    *lock_ignoring_poison(&program.running) += 1;
    with_stack()
        .spawn(move || {
            inherited.enter();
            match catch_unwind(AssertUnwindSafe(body)) {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => program.fail(error),
                Err(_) => program.fail(InterpError::Unsupported {
                    detail: "the interpreter failed in a thread the program started".into(),
                }),
            }
            async_exec::notify_channel_activity();
            *lock_ignoring_poison(&program.running) -= 1;
            program.ended.notify_all();
        })
        .expect("a thread for the program")
}

/// What a thread the program starts takes over from the one starting it.
#[derive(Clone)]
pub(super) struct Inherited {
    output: Option<Kept>,
    handlers: Handlers,
    program: Arc<Program>,
    measured: crate::profiler::Joined,
    plans: Option<Arc<super::fast::Plans>>,
}

impl Inherited {
    pub(super) fn here() -> Self {
        Inherited {
            output: KEPT_OUTPUT.with_borrow(Clone::clone),
            handlers: HANDLERS.with_borrow(Clone::clone),
            program: PROGRAM.with_borrow(Clone::clone),
            measured: crate::profiler::here(),
            plans: super::fast::here(),
        }
    }

    pub(super) fn enter(self) {
        KEPT_OUTPUT.set(self.output);
        HANDLERS.set(self.handlers);
        PROGRAM.set(self.program);
        self.measured.enter();
        super::fast::enter(self.plans);
    }
}
