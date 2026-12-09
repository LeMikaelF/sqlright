//! AFL++ target: run a SQLRight test case on a fresh in-memory tursopg
//! database and write the results as text.
//!
//! The test case is a list of SQL statements. The line `-- SQLRIGHT RUN n`
//! starts a new run on a fresh database (multi-run oracles). The output has
//! one line per result row (values separated by spaces, NULLs left out),
//! one `ERROR:  message` line per failed statement, and the run marker line
//! repeated at the start of each run after the first. This is the format
//! the C++ SQLRight read from PostgreSQL, so the oracles compare it the
//! same way.
//!
//! Modes:
//! - `sqlright-harness-tursopg --replay <file>`: print the output to stdout.
//! - no arguments: AFL++ persistent mode. The output goes to the file named
//!   by `SQLRIGHT_OUTPUT` (the custom mutator reads it after each run).
//!
//! Variables:
//! - `SQLRIGHT_DIALECT=sqlite`: run the statements on the SQLite frontend of
//!   turso, not on tursopg. The test cases are PostgreSQL syntax, so both
//!   frontends split them with the PostgreSQL splitter.
//! - `SQLRIGHT_FOREIGN_KEYS=1`: turn foreign key enforcement on. It is off
//!   by default in both frontends, and tursopg has no SQL statement for it.
//!   The FKEY oracle needs it.
//! - `SQLRIGHT_STMT_TIMEOUT_MS`: the time limit of one statement.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use turso_core::{DatabaseOpts, OpenFlags, OpenOptions, Value};

/// The line that separates runs. Must match `sqlright_oracle::result::RUN_MARKER`.
const RUN_MARKER: &str = "-- SQLRIGHT RUN";

/// Statements that take longer than this are stopped and reported as errors.
/// The variable `SQLRIGHT_STMT_TIMEOUT_MS` replaces this value.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(2);

/// The first output line: this marker and the FNV-1a hash of the input.
/// Must match `sqlright_afl::engine::INPUT_MARKER`.
const INPUT_MARKER: &str = "-- SQLRIGHT INPUT";

/// 64-bit FNV-1a. Must match `sqlright_afl::engine::fnv1a`.
fn fnv1a(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--replay" {
        let data = std::fs::read(&args[2]).expect("read the test case");
        let mut out = Vec::new();
        run_case(&data, &mut out);
        std::io::stdout().write_all(&out).expect("write stdout");
        return;
    }
    if args.len() >= 2 && args[1] == "--help" {
        eprintln!("usage: sqlright-harness-tursopg [--replay <file>]");
        return;
    }
    let out_path = std::env::var("SQLRIGHT_OUTPUT").unwrap_or_else(|_| "/tmp/sqlright_output.txt".to_string());
    afl::fuzz!(|data: &[u8]| {
        let mut out = Vec::with_capacity(4096);
        run_case(data, &mut out);
        // The mutator reads this file in its post_run hook.
        if let Err(e) = std::fs::write(&out_path, &out) {
            eprintln!("sqlright-harness-tursopg: cannot write {out_path}: {e}");
        }
    });
}

/// Run every run of the test case, each on a fresh database. The first
/// output line names the hash of the input, so the mutator can tell that
/// the output belongs to the test case it sent.
fn run_case(data: &[u8], out: &mut Vec<u8>) {
    let _ = writeln!(out, "{INPUT_MARKER} {:016x}", fnv1a(data));
    let text = String::from_utf8_lossy(data);
    for (run_idx, run_text) in split_runs(&text).iter().enumerate() {
        if run_idx > 0 {
            let _ = writeln!(out, "{RUN_MARKER} {run_idx}");
        }
        run_statements(run_text, out);
    }
}

/// The runs of a test case: the text between the run marker lines.
fn split_runs(text: &str) -> Vec<String> {
    let mut runs = vec![String::new()];
    for line in text.lines() {
        if line.starts_with(RUN_MARKER) {
            runs.push(String::new());
            continue;
        }
        let cur = runs.last_mut().unwrap();
        cur.push_str(line);
        cur.push('\n');
    }
    runs
}

/// A connection to a fresh in-memory database of one frontend.
enum Session {
    Postgres(turso_pg::Connection),
    Sqlite(Arc<turso_core::Connection>),
}

/// Run the statements of one run, in order. An error does not stop the run.
fn run_statements(sql: &str, out: &mut Vec<u8>) {
    let (_io, session) = match open_session() {
        Ok(v) => v,
        Err(message) => {
            let _ = writeln!(out, "ERROR:  {message}");
            return;
        }
    };
    let statements = turso_pg::split_statements(sql).unwrap_or_else(|_| vec![sql.trim().to_string()]);
    for stmt in statements {
        if stmt.trim().is_empty() {
            continue;
        }
        run_one(&session, &stmt, out);
    }
    let _ = match &session {
        Session::Postgres(conn) => conn.close().map_err(|e| e.message.clone()),
        Session::Sqlite(conn) => conn.close().map_err(|e| e.to_string()),
    };
}

/// Open a fresh database and connect to it. The IO must live as long as
/// the connection.
fn open_session() -> Result<(Arc<dyn turso_core::IO>, Session), String> {
    let (io, session) = if use_sqlite() {
        let io: Arc<dyn turso_core::IO> = Arc::new(turso_core::MemoryIO::new());
        let options = OpenOptions::new(Arc::new(turso_sqlite::SqliteDialect)).db_opts(database_opts(true));
        let db = turso_core::Database::open(io.clone(), ":memory:", options).map_err(|e| format!("cannot open the database: {e}"))?;
        let conn = db.connect(turso_core::ConnectOpts::new(turso_core::SessionRole::Superuser)).map_err(|e| format!("cannot connect: {e}"))?;
        (io, Session::Sqlite(conn))
    } else {
        let (io, db) = turso_pg::open_database(":memory:", None, OpenFlags::default(), database_opts(false)).map_err(|e| format!("cannot open the database: {e}"))?;
        let conn = turso_pg::Connection::connect(&db).map_err(|e| format!("cannot connect: {e}"))?;
        (io, Session::Postgres(conn))
    };
    let core = match &session {
        Session::Postgres(conn) => conn.inner(),
        Session::Sqlite(conn) => conn,
    };
    core.set_foreign_keys_enabled(foreign_keys());
    Ok((io, session))
}

/// The experimental features that the test cases use. Custom types exist
/// only in tursopg: the SQLite frontend does not open a database with the
/// custom types flag.
fn database_opts(sqlite: bool) -> DatabaseOpts {
    DatabaseOpts::new().with_views(true).with_custom_types(!sqlite).with_index_method(true).with_autovacuum(true)
}

/// Run one statement and append its rows or its error. A result marker
/// (`SELECT 'BEGIN VERI n'`) is printed without running it: inside an
/// aborted transaction the SELECT would fail and the marker would be lost.
fn run_one(session: &Session, sql: &str, out: &mut Vec<u8>) {
    if let Some(marker) = result_marker(sql) {
        let _ = writeln!(out, "{marker} ");
        return;
    }
    let error = match session {
        Session::Postgres(conn) => match conn.query(sql) {
            Ok(Some(mut stmt)) => {
                stmt.set_query_timeout_override(Some(Some(statement_timeout())));
                let num_columns = stmt.num_columns();
                stmt.run_with_row_callback(|row| {
                    write_row(out, num_columns, row.get_values());
                    Ok(())
                })
                .err()
                .map(|e| e.message.clone())
            }
            Ok(None) => None,
            Err(e) => Some(e.message.clone()),
        },
        Session::Sqlite(conn) => match conn.query(sql) {
            Ok(Some(mut stmt)) => {
                stmt.set_query_timeout_override(Some(Some(statement_timeout())));
                let num_columns = stmt.num_columns();
                stmt.run_with_row_callback(|row| {
                    write_row(out, num_columns, row.get_values());
                    Ok(())
                })
                .err()
                .map(|e| e.to_string())
            }
            Ok(None) => None,
            Err(e) => Some(e.to_string()),
        },
    };
    if let Some(message) = error {
        write_error(out, &message);
    }
}

/// One output line: the values that are not NULL, each one with a space.
fn write_row<'a>(out: &mut Vec<u8>, num_columns: usize, values: impl Iterator<Item = &'a Value>) {
    if num_columns == 0 {
        return;
    }
    for value in values {
        if !matches!(value, Value::Null) {
            let _ = write!(out, "{value} ");
        }
    }
    out.push(b'\n');
}

/// True when `SQLRIGHT_DIALECT=sqlite`.
fn use_sqlite() -> bool {
    static SQLITE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SQLITE.get_or_init(|| std::env::var("SQLRIGHT_DIALECT").map(|v| v.eq_ignore_ascii_case("sqlite")).unwrap_or(false))
}

/// True when `SQLRIGHT_FOREIGN_KEYS=1`.
fn foreign_keys() -> bool {
    static FOREIGN_KEYS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOREIGN_KEYS.get_or_init(|| std::env::var("SQLRIGHT_FOREIGN_KEYS").map(|v| v == "1").unwrap_or(false))
}

/// The time limit of one statement. A multi-run test case runs many
/// statements, so a slow statement makes the whole case slow. The variable
/// `SQLRIGHT_STMT_TIMEOUT_MS` sets a lower limit for such a campaign.
fn statement_timeout() -> Duration {
    static TIMEOUT: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        std::env::var("SQLRIGHT_STMT_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
            .unwrap_or(STATEMENT_TIMEOUT)
    })
}

/// `BEGIN VERI n` or `END VERI n` when the statement is `SELECT '<that>'`.
fn result_marker(sql: &str) -> Option<&str> {
    let s = sql.trim().trim_end_matches(';').trim();
    let rest = s.get(..6).filter(|p| p.eq_ignore_ascii_case("select"))?;
    let _ = rest;
    let quoted = s[6..].trim();
    let inner = quoted.strip_prefix('\'')?.strip_suffix('\'')?;
    let is_marker = inner.strip_prefix("BEGIN VERI ").or_else(|| inner.strip_prefix("END VERI ")).map(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).unwrap_or(false);
    is_marker.then_some(inner)
}

fn write_error(out: &mut Vec<u8>, message: &str) {
    // Errors never contain a newline so that one line is one result row.
    let message = message.replace('\n', " ");
    let _ = writeln!(out, "ERROR:  {message}");
}
