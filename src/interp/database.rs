//! SQLite for `db_open`, `db_exec`, `db_query` and the two that take
//! parameters. `iris_db_open` and what follows it in `iris_runtime.c` do the
//! same with the SQLite of the machine.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params_from_iter, Batch, Connection, Statement};

use super::IrValue;
use crate::security::{check_ffi, check_fs_read, check_fs_write, SecurityError};

type Shared = Arc<Mutex<Connection>>;

/// The databases a program has open. A handle is a place in this table plus
/// one, never an address, so a closed or an invented handle fails like any
/// other database error. A place is not used again.
static OPEN: Mutex<Vec<Option<Shared>>> = Mutex::new(Vec::new());

fn table() -> MutexGuard<'static, Vec<Option<Shared>>> {
    OPEN.lock().unwrap_or_else(|e| e.into_inner())
}

fn place(handle: i64) -> Option<usize> {
    usize::try_from(handle).ok()?.checked_sub(1)
}

thread_local! {
    /// Why the last call of this thread failed; empty if it did not.
    static FAILURE: RefCell<String> = const { RefCell::new(String::new()) };
}

const NO_HANDLE: &str = "no open database has this handle";

pub(super) fn error() -> String {
    FAILURE.with(|f| f.borrow().clone())
}

/// What a call gives, and nothing of why it failed: that is kept.
fn noted<T>(done: Result<T, String>) -> Option<T> {
    let (value, why) = match done {
        Ok(value) => (Some(value), String::new()),
        Err(why) => (None, why),
    };
    FAILURE.with(|f| *f.borrow_mut() = why);
    value
}

/// SQLite's own words, as `sqlite3_errmsg` has them.
fn told(error: rusqlite::Error) -> String {
    match error {
        rusqlite::Error::SqliteFailure(_, Some(message)) => message,
        rusqlite::Error::SqlInputError { msg, .. } => msg,
        rusqlite::Error::InvalidParameterCount(..) => {
            "there must be one value for each `?`".to_owned()
        }
        other => other.to_string(),
    }
}

/// Runs `work` on an open database.
fn with<T>(handle: i64, work: impl FnOnce(&Connection) -> Result<T, String>) -> Result<T, String> {
    let shared = place(handle).and_then(|at| table().get(at)?.clone());
    let shared = shared.ok_or(NO_HANDLE)?;
    let conn = shared.lock().unwrap_or_else(|e| e.into_inner());
    work(&conn)
}

pub(super) fn open(path: &str) -> Result<i64, SecurityError> {
    check_ffi("sqlite3")?;
    if path != ":memory:" {
        check_fs_read(path)?;
        check_fs_write(path)?;
    }
    let Some(conn) = noted(Connection::open(path).map_err(told)) else {
        return Ok(0);
    };
    let mut open = table();
    open.push(Some(Arc::new(Mutex::new(conn))));
    Ok(open.len() as i64)
}

pub(super) fn close(handle: i64) -> i64 {
    let taken = place(handle).and_then(|at| table().get_mut(at)?.take());
    status(taken.map(|_| ()).ok_or_else(|| NO_HANDLE.to_owned()))
}

fn status(done: Result<(), String>) -> i64 {
    match noted(done) {
        Some(()) => 0,
        None => -1,
    }
}

pub(super) fn exec(handle: i64, sql: &str) -> i64 {
    status(with(handle, |conn| conn.execute_batch(sql).map_err(told)))
}

/// The one statement of `sql`. More than one is a failure: only the first
/// would run.
fn single<'c>(conn: &'c Connection, sql: &str) -> Result<Statement<'c>, String> {
    let mut batch = Batch::new(conn, sql);
    let first = batch.next().map_err(told)?;
    let first = first.ok_or("there is no statement to run")?;
    match batch.next().map_err(told)? {
        None => Ok(first),
        Some(_) => Err("only one statement can run at a time".to_owned()),
    }
}

pub(super) fn exec_params(handle: i64, sql: &str, params: &IrValue) -> i64 {
    status(with(handle, |conn| {
        let mut statement = single(conn, sql)?;
        // `query` checks that there is one value for each `?`.
        let bound = params_from_iter(values(params));
        let mut rows = statement.query(bound).map_err(told)?;
        rows.next().map(|_| ()).map_err(told)
    }))
}

/// The rows, each a list with the text of its columns.
pub(super) fn query(handle: i64, sql: &str, params: Option<&IrValue>) -> IrValue {
    let mut all = Vec::new();
    let done = with(handle, |conn| {
        let mut statement = single(conn, sql)?;
        let columns = statement.column_count();
        let bound = params.map(values).unwrap_or_default();
        let mut rows = statement.query(params_from_iter(bound)).map_err(told)?;
        while let Some(row) = rows.next().map_err(told)? {
            let texts =
                (0..columns).map(|i| IrValue::Str(row.get_ref(i).map_or(String::new(), text)));
            all.push(list(texts.collect()));
        }
        Ok(())
    });
    noted(done);
    list(all)
}

fn list(items: Vec<IrValue>) -> IrValue {
    IrValue::List(Arc::new(Mutex::new(items)))
}

fn text(column: ValueRef<'_>) -> String {
    match column {
        ValueRef::Null => String::new(),
        ValueRef::Integer(n) => n.to_string(),
        ValueRef::Real(x) => {
            let mut shown = IrValue::F64(x).to_string();
            // A whole number of a REAL column keeps its `.0`, as in SQLite.
            if shown.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
                shown.push_str(".0");
            }
            shown
        }
        // Text ends at its first zero byte, as every `str` does.
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        }
    }
}

/// The values for the `?` of a statement: whole numbers and `bool` as INTEGER,
/// floats as REAL, anything else as its text.
fn values(params: &IrValue) -> Vec<SqlValue> {
    let IrValue::List(items) = params else {
        return Vec::new();
    };
    let items = items.lock().unwrap_or_else(|e| e.into_inner());
    items
        .iter()
        .map(|value| match value {
            IrValue::I64(n) => SqlValue::Integer(*n),
            IrValue::I32(n) => SqlValue::Integer(i64::from(*n)),
            // SQLite has no wider integer.
            IrValue::U64(n) => SqlValue::Integer(*n as i64),
            IrValue::F64(x) => SqlValue::Real(*x),
            IrValue::F32(x) => SqlValue::Real(f64::from(*x)),
            IrValue::Bool(b) => SqlValue::Integer(i64::from(*b)),
            IrValue::Str(s) => SqlValue::Text(s.clone()),
            other => SqlValue::Text(other.to_string()),
        })
        .collect()
}
