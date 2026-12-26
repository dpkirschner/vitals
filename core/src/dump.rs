//! A plaintext SQL dump of the DB, and the restore that loads one back, for
//! the nightly off-machine backup (ho-5nv).
//!
//! Why not the encrypted file copy (`backup`): SQLCipher re-encrypts every
//! page with fresh IVs, so two copies of nearly the same data share no bytes
//! and restic uploads the whole DB again. The dump is streamed straight into
//! `restic backup --stdin-from-command`, which encrypts it on this side; the
//! plaintext only ever lives in the pipe. Because the dump is stable text
//! (fixed table order, rows in key order, no indexes, no timestamps), a night
//! that adds a few rows changes a few chunks, and restic uploads only those.
//!
//! Format: plain SQLite SQL that the stock `sqlite3` shell also loads.
//! 1. A header line, `-- vitals dump v1`.
//! 2. `PRAGMA foreign_keys=OFF; BEGIN; PRAGMA user_version=N;`
//! 3. Each table by name: its `CREATE TABLE`, then one `INSERT` per row,
//!    ordered by rowid (or by primary key for WITHOUT ROWID tables). Values
//!    come from SQLite's `quote()`, which round-trips REALs and blobs exactly.
//!    Rowids that aren't an `INTEGER PRIMARY KEY` are not kept; nothing
//!    refers to them.
//! 4. Indexes, then views, then triggers (after the data, so triggers don't
//!    fire on load).
//! 5. `COMMIT;` and an end line, `-- vitals dump end: {json}`, holding the
//!    schema version and every table's row count. A dump without it was cut
//!    off, and `restore_dump` refuses it.
//!
//! `Scope::Oura` keeps every table but writes only the rows that came from
//! Oura (ho-h6l). The rest is an Apple Health import, which can be loaded
//! again from its export. The end line counts the rows written, so
//! `restore_dump` verifies either kind the same way.
//!
//! The dump opens the DB without migrating (like `backup`) and reads it in
//! one transaction, so it is a consistent snapshot while the server writes.

use crate::backup::{
    check_key_support, create_private, open_existing, remove_with_sidecars, schema_version,
    table_counts, BackupReport, TableCount,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Write};
use std::path::Path;

pub const HEADER: &str = "-- vitals dump v1";
const END: &str = "-- vitals dump end: ";
/// Complete statements are run in batches of about this many bytes.
const BATCH_BYTES: usize = 1 << 20;

/// Which rows a dump holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Every row of every table.
    All,
    /// Oura documents, the sync log and the `oura_*` daily metrics.
    Oura,
}

impl Scope {
    /// The SQL condition for `table`'s rows; None = all of them.
    fn filter(self, table: &str) -> Option<&'static str> {
        match (self, table) {
            (Scope::All, _) | (Scope::Oura, "oura_docs" | "oura_sync_log") => None,
            (Scope::Oura, "daily") => Some("substr(metric, 1, 5) = 'oura_'"),
            (Scope::Oura, _) => Some("0"),
        }
    }
}

/// What a dump holds: the end line's contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpSummary {
    pub schema_version: i64,
    pub tables: Vec<TableCount>,
}

impl DumpSummary {
    pub fn total_rows(&self) -> i64 {
        self.tables.iter().map(|t| t.rows).sum()
    }
}

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Write a dump of `src` to `out`. `key` is the SQLCipher key (None =
/// plaintext DB).
pub fn dump_db(
    src: &str,
    key: Option<&str>,
    scope: Scope,
    out: &mut dyn Write,
) -> Result<DumpSummary, String> {
    check_key_support(key)?;
    if !Path::new(src).is_file() {
        return Err(format!("{src}: no such database"));
    }
    // Read-write without CREATE: a WAL reader writes the -shm file, and a
    // mistyped path must not create an empty DB. Nothing is written.
    let conn = open_existing(
        src,
        key,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("BEGIN")
        .map_err(|e| format!("dump {src}: {e}"))?;
    let result = write_dump(&conn, scope, out);
    let _ = conn.execute_batch("COMMIT");
    result
}

fn write_dump(conn: &Connection, scope: Scope, out: &mut dyn Write) -> Result<DumpSummary, String> {
    let db = |e: rusqlite::Error| format!("dump: {e}");
    let io = |e: std::io::Error| format!("dump: write: {e}");

    let version = schema_version(conn).map_err(db)?;
    let counts = table_counts(conn).map_err(db)?;
    writeln!(out, "{HEADER}").map_err(io)?;
    writeln!(
        out,
        "PRAGMA foreign_keys=OFF;\nBEGIN;\nPRAGMA user_version={version};"
    )
    .map_err(io)?;

    let tables: Vec<(String, String)> = conn
        .prepare(
            "SELECT name, sql FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(db)?;

    let mut written = Vec::with_capacity(tables.len());
    for (name, sql) in &tables {
        writeln!(out, "{sql};").map_err(io)?;
        let rows = write_rows(conn, name, scope.filter(name), out)?;
        written.push(TableCount {
            table: name.clone(),
            rows,
        });
    }
    if scope == Scope::All && written != counts {
        return Err("dump: rows written differ from the table counts".into());
    }

    let rest: Vec<String> = conn
        .prepare(
            "SELECT sql FROM sqlite_master \
             WHERE type IN ('index', 'view', 'trigger') AND sql IS NOT NULL \
             ORDER BY CASE type WHEN 'index' THEN 0 WHEN 'view' THEN 1 ELSE 2 END, name",
        )
        .and_then(|mut s| {
            s.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(db)?;
    for sql in &rest {
        writeln!(out, "{sql};").map_err(io)?;
    }

    let summary = DumpSummary {
        schema_version: version,
        tables: written,
    };
    let json = serde_json::to_string(&summary).map_err(|e| format!("dump: {e}"))?;
    writeln!(out, "COMMIT;\n{END}{json}").map_err(io)?;
    out.flush().map_err(io)?;
    Ok(summary)
}

/// One `INSERT` line per row matching `filter`, in key order. Returns the
/// row count.
fn write_rows(
    conn: &Connection,
    table: &str,
    filter: Option<&str>,
    out: &mut dyn Write,
) -> Result<i64, String> {
    let db = |e: rusqlite::Error| format!("dump {table}: {e}");
    let cols: Vec<(String, i64)> = conn
        .prepare("SELECT name, pk FROM pragma_table_info(?1) ORDER BY cid")
        .and_then(|mut s| {
            s.query_map([table], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(db)?;
    let without_rowid: bool = conn
        .query_row(
            "SELECT wr FROM pragma_table_list WHERE schema = 'main' AND name = ?1",
            [table],
            |r| r.get(0),
        )
        .map_err(db)?;
    let order = if without_rowid {
        let mut pk: Vec<&(String, i64)> = cols.iter().filter(|c| c.1 > 0).collect();
        pk.sort_by_key(|c| c.1);
        pk.iter()
            .map(|c| ident(&c.0))
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        "rowid".to_string()
    };
    let values = cols
        .iter()
        .map(|c| format!("quote({})", ident(&c.0)))
        .collect::<Vec<_>>()
        .join(" || ',' || ");
    let sql = format!(
        "SELECT 'INSERT INTO ' || ?1 || ' VALUES(' || {values} || ');' FROM {} WHERE {} ORDER BY {order}",
        ident(table),
        filter.unwrap_or("1")
    );
    let mut stmt = conn.prepare(&sql).map_err(db)?;
    let mut rows = stmt.query([ident(table)]).map_err(db)?;
    let mut n = 0i64;
    while let Some(row) = rows.next().map_err(db)? {
        let line: String = row.get(0).map_err(db)?;
        writeln!(out, "{line}").map_err(|e| format!("dump: write: {e}"))?;
        n += 1;
    }
    Ok(n)
}

/// True when `sql` ends a complete statement (SQLite's own tokenizer, so a
/// `;` inside a quoted string doesn't count).
fn is_complete(sql: &str) -> Result<bool, String> {
    let c = std::ffi::CString::new(sql).map_err(|_| "restore: NUL byte in the dump".to_string())?;
    // SAFETY: `c` is a valid NUL-terminated string for the whole call.
    Ok(unsafe { rusqlite::ffi::sqlite3_complete(c.as_ptr()) } != 0)
}

/// Load a dump from `input` into a new DB at `to`, keyed with `key`, and
/// verify it against the dump's end line. Refuses to overwrite `to`; on any
/// failure `to` does not exist.
pub fn restore_dump(
    input: &mut dyn BufRead,
    to: &str,
    key: Option<&str>,
) -> Result<BackupReport, String> {
    check_key_support(key)?;
    if Path::new(to).exists() {
        return Err(format!("{to} already exists; restore never overwrites"));
    }
    let partial = format!("{to}.partial");
    create_private(&partial)?;
    let result = load_and_verify(input, &partial, key).and_then(|mut report| {
        std::fs::rename(&partial, to).map_err(|e| format!("rename {partial} → {to}: {e}"))?;
        report.path = to.to_string();
        Ok(report)
    });
    if result.is_err() {
        remove_with_sidecars(&partial);
    }
    result
}

fn read_line(input: &mut dyn BufRead, buf: &mut Vec<u8>) -> Result<Option<String>, String> {
    buf.clear();
    let n = input
        .read_until(b'\n', buf)
        .map_err(|e| format!("restore: read: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    String::from_utf8(std::mem::take(buf))
        .map(Some)
        .map_err(|_| "restore: the dump is not UTF-8".to_string())
}

fn load_and_verify(
    input: &mut dyn BufRead,
    dst: &str,
    key: Option<&str>,
) -> Result<BackupReport, String> {
    let conn = open_existing(
        dst,
        key,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let run = |sql: &str| conn.execute_batch(sql).map_err(|e| format!("restore: {e}"));

    let mut raw = Vec::new();
    match read_line(input, &mut raw)? {
        Some(l) if l.trim_end() == HEADER => {}
        _ => return Err(format!("restore: not a vitals dump (no `{HEADER}` line)")),
    }

    let (mut stmt, mut batch) = (String::new(), String::new());
    let mut summary: Option<DumpSummary> = None;
    while let Some(line) = read_line(input, &mut raw)? {
        if summary.is_some() {
            return Err("restore: text after the dump's end line".into());
        }
        if stmt.is_empty() {
            if let Some(json) = line.strip_prefix(END) {
                run(&batch)?;
                batch.clear();
                summary = Some(
                    serde_json::from_str(json.trim_end())
                        .map_err(|e| format!("restore: bad end line: {e}"))?,
                );
                continue;
            }
        }
        stmt.push_str(&line);
        if stmt.trim_end().ends_with(';') && is_complete(&stmt)? {
            batch.push_str(&stmt);
            stmt.clear();
            if batch.len() >= BATCH_BYTES {
                run(&batch)?;
                batch.clear();
            }
        }
    }
    let Some(summary) = summary else {
        return Err("restore: the dump has no end line; it was cut off".into());
    };
    if !conn.is_autocommit() {
        return Err("restore: the dump left a transaction open".into());
    }
    drop(conn);

    let check = open_existing(dst, key, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let fail = |e: rusqlite::Error| format!("verify {dst}: {e}");
    let integrity: String = check
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(fail)?;
    if integrity != "ok" {
        return Err(format!("verify {dst}: integrity_check said {integrity}"));
    }
    let version = schema_version(&check).map_err(fail)?;
    if version != summary.schema_version {
        return Err(format!(
            "verify {dst}: schema version {version}, the dump says {}",
            summary.schema_version
        ));
    }
    let tables = table_counts(&check).map_err(fail)?;
    if tables != summary.tables {
        return Err(format!(
            "verify {dst}: row counts differ from the dump's end line"
        ));
    }
    drop(check);
    let bytes = std::fs::metadata(dst)
        .map_err(|e| format!("stat {dst}: {e}"))?
        .len();
    Ok(BackupReport {
        path: dst.to_string(),
        bytes,
        schema_version: version,
        encrypted: key.is_some(),
        tables,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::tests::{add_sources, TempDir};
    use crate::Store;

    fn dump(src: &str) -> String {
        let mut out = Vec::new();
        dump_db(src, None, Scope::All, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn restore(text: &str, to: &str) -> Result<BackupReport, String> {
        restore_dump(&mut text.as_bytes(), to, None)
    }

    /// A store with awkward values: REALs that need all 17 digits, a blob,
    /// text with quotes, `;` and newlines, NULLs, and a WITHOUT ROWID table.
    fn sample(path: &str) -> Store {
        let s = Store::open(path).unwrap();
        add_sources(&s, &["Synthetic Watch", "it's; a\nphone"]);
        s.conn
            .execute_batch(
                "CREATE TABLE extra (id INTEGER PRIMARY KEY, r REAL, b BLOB, t TEXT);
                 INSERT INTO extra VALUES (1, 0.1, X'00ff10', NULL);
                 INSERT INTO extra VALUES (2, 1.0/3.0, NULL, 'x'';--\n');
                 INSERT INTO extra VALUES (3, 1e-300, X'', '');
                 INSERT INTO extra VALUES (4, -123456789.123456789, NULL, 'naïve 🏃');
                 INSERT INTO daily (date, metric, value) VALUES ('2024-01-02', 'steps', 1234.5);
                 INSERT INTO daily (date, metric, value) VALUES ('2024-01-01', 'steps', 99);",
            )
            .unwrap();
        s
    }

    fn all_rows(path: &str, sql: &str) -> Vec<String> {
        let c = Connection::open(path).unwrap();
        let mut st = c.prepare(sql).unwrap();
        let v = st
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        v
    }

    #[test]
    fn round_trips_exact_values() {
        let dir = TempDir::new("dump-rt");
        let (src, to) = (dir.path("live.db"), dir.path("restored.db"));
        let live = sample(&src);
        let text = dump(&src);
        assert!(text.starts_with(HEADER));
        let r = restore(&text, &to).unwrap();
        assert_eq!(r.path, to);
        assert!(!r.encrypted);
        assert!(!Path::new(&format!("{to}.partial")).exists());

        let q = "SELECT id || '|' || quote(r) || '|' || quote(b) || '|' || quote(t) FROM extra ORDER BY id";
        assert_eq!(all_rows(&src, q), all_rows(&to, q));
        let q = "SELECT id || '|' || name FROM sources ORDER BY id";
        assert_eq!(all_rows(&src, q), all_rows(&to, q));
        let q = "SELECT date || metric || quote(value) FROM daily";
        assert_eq!(all_rows(&src, q), all_rows(&to, q));
        // Indexes come back too, and the restored DB opens as a store.
        let q =
            "SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL ORDER BY name";
        assert_eq!(all_rows(&src, q), all_rows(&to, q));
        Store::open(&to).unwrap();
        drop(live);
    }

    #[test]
    fn oura_scope_leaves_out_everything_else() {
        let dir = TempDir::new("dump-oura");
        let (src, to) = (dir.path("live.db"), dir.path("restored.db"));
        let live = sample(&src);
        live.conn
            .execute_batch(
                "INSERT INTO oura_docs VALUES ('sleep', 'synthetic-1', '2024-01-02', '{\"a\":1}', 5);
                 INSERT INTO oura_sync_log VALUES (1, 5, NULL, 1, 0, 0, NULL, 9);
                 INSERT INTO daily (date, metric, value) VALUES ('2024-01-02', 'oura_steps', 7);",
            )
            .unwrap();
        let mut out = Vec::new();
        let s = dump_db(&src, None, Scope::Oura, &mut out).unwrap();
        assert_eq!(s.total_rows(), 3);
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("Synthetic Watch"));

        let r = restore(&text, &to).unwrap();
        assert_eq!(r.tables, s.tables);
        let q = "SELECT kind || id || day || json || fetched_ts FROM oura_docs";
        assert_eq!(all_rows(&src, q), all_rows(&to, q));
        let q = "SELECT date || metric || quote(value) FROM daily";
        assert_eq!(all_rows(&to, q), ["2024-01-02oura_steps7.0"]);
        // Every table is there, and the result opens as a store.
        let q = "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name";
        assert_eq!(all_rows(&src, q), all_rows(&to, q));
        Store::open(&to).unwrap();
    }

    #[test]
    fn same_data_gives_the_same_dump() {
        let dir = TempDir::new("dump-stable");
        let (src, to) = (dir.path("live.db"), dir.path("restored.db"));
        let live = sample(&src);
        let first = dump(&src);
        assert_eq!(first, dump(&src));
        // A dump of the restored copy is byte-identical: nothing in it
        // depends on the file's layout.
        restore(&first, &to).unwrap();
        assert_eq!(first, dump(&to));
        // A new row changes the dump by that line (plus the end counts).
        add_sources(&live, &["Scale"]);
        let second = dump(&src);
        let added: Vec<&str> = second
            .lines()
            .filter(|l| !first.lines().any(|f| f == *l))
            .collect();
        assert_eq!(added.len(), 2, "{added:?}");
        assert!(added[0].contains("'Scale'"));
        assert!(added[1].starts_with(END));
    }

    #[test]
    fn refuses_a_cut_off_dump() {
        let dir = TempDir::new("dump-cut");
        let src = dir.path("live.db");
        sample(&src);
        let text = dump(&src);
        let end = text.find(END).unwrap();
        for mut cut in [end, end / 2, HEADER.len() + 1] {
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            let to = dir.path("restored.db");
            let err = restore(&text[..cut], &to).unwrap_err();
            assert!(err.contains("cut off"), "{err}");
            assert!(!Path::new(&to).exists());
            assert!(!Path::new(&format!("{to}.partial")).exists());
        }
    }

    #[test]
    fn refuses_wrong_counts_garbage_and_overwrite() {
        let dir = TempDir::new("dump-bad");
        let (src, to) = (dir.path("live.db"), dir.path("restored.db"));
        sample(&src);
        let text = dump(&src);
        let lied = text.replace(
            "\"table\":\"sources\",\"rows\":2",
            "\"table\":\"sources\",\"rows\":3",
        );
        assert_ne!(lied, text);
        assert!(restore(&lied, &to).unwrap_err().contains("row counts"));
        assert!(restore("hello\n", &to)
            .unwrap_err()
            .contains("not a vitals dump"));
        let trailing = format!("{text}more\n");
        assert!(restore(&trailing, &to).unwrap_err().contains("after"));
        assert!(!Path::new(&to).exists());
        std::fs::write(&to, "keep me").unwrap();
        assert!(restore(&text, &to).unwrap_err().contains("already exists"));
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "keep me");
    }

    #[test]
    fn missing_source_creates_nothing() {
        let dir = TempDir::new("dump-missing");
        let src = dir.path("nope.db");
        assert!(dump_db(&src, None, Scope::All, &mut Vec::new()).is_err());
        assert!(!Path::new(&src).exists());
    }
}

#[cfg(all(test, feature = "encryption"))]
mod encryption_tests {
    use super::*;
    use crate::backup::tests::{add_sources, count_sources, TempDir};
    use crate::Store;

    #[test]
    fn encrypted_round_trip_stays_encrypted() {
        let dir = TempDir::new("dump-enc");
        let (src, to) = (dir.path("live.db"), dir.path("restored.db"));
        let live = Store::open_encrypted(&src, "correct horse").unwrap();
        add_sources(&live, &["Synthetic Watch"]);
        let mut out = Vec::new();
        assert!(dump_db(&src, Some("wrong key"), Scope::All, &mut out).is_err());
        out.clear();
        dump_db(&src, Some("correct horse"), Scope::All, &mut out).unwrap();
        let r = restore_dump(&mut out.as_slice(), &to, Some("correct horse")).unwrap();
        assert!(r.encrypted);
        let restored = Store::open_encrypted(&to, "correct horse").unwrap();
        assert_eq!(count_sources(&restored), 1);
        assert!(Store::open(&to).is_err(), "the restore must be encrypted");
        drop(live);
    }
}
