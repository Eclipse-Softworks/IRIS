//! SQLite for `db_open`, `db_exec`, `db_query` and the two that take
//! parameters. `iris_db_open` and what follows it in `iris_runtime.c` do the
//! same with the SQLite of the machine.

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

/// Runs `work` on an open database. `None` is any failure.
fn with<T>(handle: i64, work: impl FnOnce(&Connection) -> Option<T>) -> Option<T> {
    let shared = table().get(place(handle)?)?.clone()?;
    let conn = shared.lock().unwrap_or_else(|e| e.into_inner());
    work(&conn)
}

pub(super) fn open(path: &str) -> Result<i64, SecurityError> {
    check_ffi("sqlite3")?;
    if path != ":memory:" {
        check_fs_read(path)?;
        check_fs_write(path)?;
    }
    let Ok(conn) = Connection::open(path) else {
        return Ok(0);
    };
    let mut open = table();
    open.push(Some(Arc::new(Mutex::new(conn))));
    Ok(open.len() as i64)
}

pub(super) fn close(handle: i64) -> i64 {
    let taken = place(handle).and_then(|at| table().get_mut(at)?.take());
    status(taken.map(|_| ()))
}

fn status(done: Option<()>) -> i64 {
    match done {
        Some(()) => 0,
        None => -1,
    }
}

pub(super) fn exec(handle: i64, sql: &str) -> i64 {
    status(with(handle, |conn| conn.execute_batch(sql).ok()))
}

/// The one statement of `sql`. More than one is a failure: only the first
/// would run.
fn single<'c>(conn: &'c Connection, sql: &str) -> Option<Statement<'c>> {
    let mut batch = Batch::new(conn, sql);
    let first = batch.next().ok()??;
    match batch.next() {
        Ok(None) => Some(first),
        _ => None,
    }
}

pub(super) fn exec_params(handle: i64, sql: &str, params: &IrValue) -> i64 {
    status(with(handle, |conn| {
        let mut statement = single(conn, sql)?;
        // `query` checks that there is one value for each `?`.
        let mut rows = statement.query(params_from_iter(values(params))).ok()?;
        rows.next().ok().map(|_| ())
    }))
}

/// The rows, each a list with the text of its columns.
pub(super) fn query(handle: i64, sql: &str, params: Option<&IrValue>) -> IrValue {
    let rows = with(handle, |conn| {
        let mut statement = single(conn, sql)?;
        let columns = statement.column_count();
        let bound = params.map(values).unwrap_or_default();
        let mut rows = statement.query(params_from_iter(bound)).ok()?;
        let mut all = Vec::new();
        while let Ok(Some(row)) = rows.next() {
            let texts =
                (0..columns).map(|i| IrValue::Str(row.get_ref(i).map_or(String::new(), text)));
            all.push(list(texts.collect()));
        }
        Some(all)
    });
    list(rows.unwrap_or_default())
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
