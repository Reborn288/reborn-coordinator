//! The coordinator's data lives in three SQLite files next to each other:
//!
//! * `queue.db` (the connection's `main`): jobs, leases, workers, tokens,
//!   settings, API keys, replica checking and the receipts of manual
//!   uploads (`local_publications`: manifest and idempotency key, details
//!   of the upload protocol). Small and written all the time.
//! * `catalog.db` (attached as `cat`): what has been published — NZBs,
//!   catalog files, TMDB metadata, genres and the catalog's audit trail. The
//!   valuable part: it is what gets backed up.
//! * `history.db` (attached as `hist`): events, down reports, replica
//!   reports, upload samples, grabs and API key usage. Append-mostly and
//!   pruned (see `retention`); losing it loses no published work.
//!
//! Every connection attaches the other two, so SQL keeps using bare table
//! names (they are unique across the three files). SQLite cannot enforce a
//! foreign key or run a stored trigger across files, so references between
//! files are dropped from the schema (the code deletes dependants itself)
//! and the triggers that keep `jobs` in step with the catalog are created as
//! TEMP triggers on every writer connection.
//!
//! The schema of the three files is derived from [`super::MIGRATIONS`], the
//! history of the single-file database every coordinator up to 0.1.53 used
//! (`coordinator.db`). That file is split once, by copying; its data is not
//! written, only its `user_version` is set to [`LEGACY_SPLIT_MARK`] so an
//! older coordinator refuses the out-of-date file.

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::StoreError;

/// Tables of `catalog.db`.
pub const CATALOG_TABLES: &[&str] = &[
    "nzbs",
    "catalog_files",
    "catalog_events",
    "content_meta",
    "content_genres",
    "genres",
    "tmdb_meta",
    "tmdb_episode",
];

/// Tables of `history.db`.
pub const HISTORY_TABLES: &[&str] = &[
    "events",
    "job_unavailable_reports",
    "replica_reports",
    "worker_upload_samples",
    "api_key_usage",
    "nzb_grabs",
];

/// `user_version` of a file just split or created from [`super::MIGRATIONS`];
/// each of its [`UPGRADES`] applied adds one.
const LAYOUT_VERSION: i64 = 1;

/// Schema changes after the split, in order: `(schema, SQL)` with `schema`
/// one of `main`, `cat` or `hist` and the SQL naming its tables with that
/// prefix. Append only. [`super::MIGRATIONS`] is frozen at the last
/// single-file version: the split files are built from it.
pub const UPGRADES: &[(&str, &str)] = &[
    // 1. The catalog's audit trail moves to history.db (see `slim`): the old
    //    table is renamed here and moved over in the background; new events
    //    go to the new one, whose ids continue after the old ones.
    (
        "cat",
        "ALTER TABLE cat.catalog_events RENAME TO catalog_events_old;",
    ),
    (
        "hist",
        "CREATE TABLE hist.catalog_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            catalog_file_id INTEGER,
            nzb_id TEXT,
            event_type TEXT NOT NULL,
            original_name TEXT,
            normalized_name TEXT,
            match_source TEXT,
            detail TEXT,
            created_at INTEGER NOT NULL
        );
        CREATE INDEX hist.catalog_events_file ON catalog_events(catalog_file_id);
        CREATE INDEX hist.catalog_events_nzb ON catalog_events(nzb_id);
        INSERT INTO hist.sqlite_sequence (name, seq)
            SELECT 'catalog_events', COALESCE(MAX(id), 0) FROM cat.catalog_events_old;",
    ),
    ("cat", super::catalog_search::SCHEMA),
    // 4. Filter rows of the uploaders' «Catálogo» tab (see `uploader_browse`),
    //    filled in the background.
    ("cat", super::uploader_browse::SCHEMA),
    // 5. The same filter rows read again: `(R)` is a Remux and codecs are
    //    not audio languages.
    ("cat", super::uploader_browse::RECOMPUTE),
    // 6. Hoster accounts found soft-banned by their worker (see
    //    `Store::fail`): they get no more hoster jobs.
    (
        "main",
        "CREATE TABLE main.banned_source_accounts (
            account TEXT PRIMARY KEY,
            worker_id TEXT NOT NULL,
            reason TEXT NOT NULL,
            banned_at INTEGER NOT NULL
        ) WITHOUT ROWID;",
    ),
    // 7. The queue hands out the newest release first (was oldest first);
    //    jobs without a date (`9999-12-31`) still go last, so the dispatch
    //    indexes order by `dispatch_undated` and then the date descending.
    (
        "main",
        "ALTER TABLE main.jobs ADD COLUMN dispatch_undated INTEGER
            GENERATED ALWAYS AS (dispatch_date = '9999-12-31') VIRTUAL;
        DROP INDEX main.jobs_dispatch;
        CREATE INDEX main.jobs_dispatch ON jobs(state, kind, priority DESC,
            dispatch_undated, dispatch_date DESC, season, episode, quality_rank, created_at);
        DROP INDEX main.jobs_dispatch_new;
        CREATE INDEX main.jobs_dispatch_new ON jobs(state, kind, repeated, priority DESC,
            dispatch_undated, dispatch_date DESC, season, episode, quality_rank, created_at);",
    ),
    // 8. Usenet -> 1Fichier copy queue: one task per catalog entry, a lease
    //    per worker and the reported staging link waiting for verification.
    (
        "main",
        "CREATE TABLE main.copy_tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            catalog_file_id INTEGER NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('pending','assigned','reported','done','failed')),
            worker_id TEXT,
            lease_hash TEXT,
            lease_expires_at INTEGER,
            attempts INTEGER NOT NULL DEFAULT 0,
            last_worker TEXT,
            last_error TEXT,
            available_at INTEGER NOT NULL DEFAULT 0,
            staging_url TEXT,
            remove_code TEXT,
            size INTEGER,
            whirlpool TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX main.copy_tasks_live ON copy_tasks(catalog_file_id) WHERE state IN ('pending','assigned','reported');
        CREATE INDEX main.copy_tasks_claim ON copy_tasks(state, available_at, id);",
    ),
    // 9. The link of the verified copy in the central 1Fichier account.
    (
        "main",
        "ALTER TABLE main.copy_tasks ADD COLUMN central_url TEXT;",
    ),
    // 10. Transient verification failures waited by a reported copy.
    (
        "main",
        "ALTER TABLE main.copy_tasks ADD COLUMN deferred INTEGER NOT NULL DEFAULT 0;",
    ),
];

fn upgrades_of(schema: &str) -> impl Iterator<Item = &'static str> + '_ {
    UPGRADES
        .iter()
        .filter(move |(s, _)| *s == schema)
        .map(|(_, sql)| *sql)
}

/// Schema (as attached on every connection) a table lives in.
pub fn schema_of(table: &str) -> &'static str {
    if CATALOG_TABLES.contains(&table) {
        "cat"
    } else if HISTORY_TABLES.contains(&table) {
        "hist"
    } else {
        "main"
    }
}

/// The three files of a store.
#[derive(Clone, Debug)]
pub struct Layout {
    pub queue: PathBuf,
    pub catalog: PathBuf,
    pub history: PathBuf,
    /// The single-file database of older coordinators, split on first open.
    pub legacy: PathBuf,
}

impl Layout {
    /// Files of the store whose single-file database was (or would have
    /// been) at `legacy`: `queue.db`, `catalog.db` and `history.db` in the
    /// same directory.
    pub fn beside(legacy: &Path) -> Self {
        let dir = legacy.parent().unwrap_or_else(|| Path::new("."));
        Self {
            queue: dir.join("queue.db"),
            catalog: dir.join("catalog.db"),
            history: dir.join("history.db"),
            legacy: legacy.to_path_buf(),
        }
    }
}

/// Opens `queue.db` with the other two files attached as `cat` and `hist`.
pub(crate) fn open_attached(layout: &Layout) -> Result<Connection, StoreError> {
    let conn = Connection::open(&layout.queue)?;
    attach(&conn, &layout.catalog, "cat")?;
    attach(&conn, &layout.history, "hist")?;
    Ok(conn)
}

fn attach(conn: &Connection, path: &Path, schema: &str) -> Result<(), StoreError> {
    conn.execute(
        &format!("ATTACH DATABASE ?1 AS {schema}"),
        [path.to_string_lossy()],
    )?;
    Ok(())
}

/// A plain connection to the store whose single-file database is (or was)
/// at `legacy`, with the three files attached: for tools and tests that
/// read or seed the database beside a running [`super::Store`].
pub fn connect(legacy: &Path) -> Result<Connection, StoreError> {
    let conn = open_attached(&Layout::beside(legacy))?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

/// In-memory store: three in-memory databases on one connection.
pub(crate) fn open_in_memory() -> Result<Connection, StoreError> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch("ATTACH DATABASE ':memory:' AS cat; ATTACH DATABASE ':memory:' AS hist;")?;
    Ok(conn)
}

/// The single-file schema at its latest version, built in memory.
fn reference() -> Result<Connection, StoreError> {
    use rusqlite_migration::{M, Migrations};
    let mut conn = Connection::open_in_memory()?;
    Migrations::new(super::MIGRATIONS.iter().map(|m| M::up(m)).collect()).to_latest(&mut conn)?;
    Ok(conn)
}

/// Rows the single-file migrations seed (TMDB genre names): `(schema,
/// table, columns, rows)`.
type Seed = (
    &'static str,
    String,
    Vec<String>,
    Vec<Vec<rusqlite::types::Value>>,
);

struct Ddl {
    /// `(schema, CREATE TABLE …)` with cross-file references removed.
    tables: Vec<(String, &'static str, String)>,
    seeds: Vec<Seed>,
    /// `CREATE INDEX schema.name ON table …`.
    indexes: Vec<(&'static str, String)>,
    /// `CREATE TEMP TRIGGER … ON schema.table …`.
    triggers: Vec<String>,
}

fn ddl() -> &'static Ddl {
    static DDL: OnceLock<Ddl> = OnceLock::new();
    DDL.get_or_init(|| build_ddl().expect("the coordinator's own schema"))
}

/// How the single-file triggers tell a job's own catalog files apart,
/// and how the split ones do (`catalog_files` no longer names a job).
const OWN_FILES_OLD: &str = "c.job_id IS NOT jobs.id";
pub(crate) const OWN_FILES: &str = "c.nzb_id IS NOT jobs.nzb_id";

/// What the split changes in the single-file schema: the catalog names no
/// job (manual and «Colaborar» uploads look the same there), and which job
/// produced an NZB is kept by the queue in `job_nzbs`.
fn reshape(conn: &Connection) -> Result<(), StoreError> {
    let triggers: Vec<(String, String)> = conn
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' ORDER BY rowid")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (name, _) in &triggers {
        conn.execute_batch(&format!("DROP TRIGGER {name}"))?;
    }
    conn.execute_batch(
        "DROP INDEX catalog_job;
         ALTER TABLE catalog_files DROP COLUMN job_id;
         ALTER TABLE nzbs DROP COLUMN job_id;
         CREATE TABLE job_nzbs (
             nzb_id TEXT PRIMARY KEY,
             job_id TEXT NOT NULL
         ) WITHOUT ROWID;
         CREATE INDEX job_nzbs_job ON job_nzbs(job_id);",
    )?;
    for (name, sql) in triggers {
        let sql = sql
            .replace(OWN_FILES_OLD, OWN_FILES)
            .replace("AFTER UPDATE OF job_id, kind,", "AFTER UPDATE OF kind,");
        assert!(!sql.contains("job_id"), "trigger {name} still names job_id");
        conn.execute_batch(&sql)?;
    }
    Ok(())
}

fn build_ddl() -> Result<Ddl, StoreError> {
    let reference = reference()?;
    reshape(&reference)?;
    let rows: Vec<(String, String, String, String)> = reference
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_master
             WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'
             ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 ELSE 2 END, rowid",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut out = Ddl {
        tables: vec![],
        seeds: vec![],
        indexes: vec![],
        triggers: vec![],
    };
    for (kind, name, table, sql) in rows {
        let schema = schema_of(&table);
        match kind.as_str() {
            "table" => {
                let cols = columns(&reference, "main", &name)?;
                let rows: Vec<Vec<rusqlite::types::Value>> = reference
                    .prepare(&format!("SELECT {} FROM {name}", cols.join(", ")))?
                    .query_map([], |r| {
                        (0..cols.len())
                            .map(|i| r.get(i))
                            .collect::<Result<Vec<_>, _>>()
                    })?
                    .collect::<Result<_, _>>()?;
                if !rows.is_empty() {
                    out.seeds.push((schema, name.clone(), cols, rows));
                }
                let sql = qualify(&sql, "CREATE TABLE ", schema);
                out.tables
                    .push((name, schema, strip_cross_references(&sql, schema)));
            }
            "index" => {
                let sql = if sql.starts_with("CREATE UNIQUE INDEX ") {
                    qualify(&sql, "CREATE UNIQUE INDEX ", schema)
                } else {
                    qualify(&sql, "CREATE INDEX ", schema)
                };
                out.indexes.push((schema, sql));
            }
            "trigger" => out.triggers.push(temp_trigger(&sql, &table, schema)),
            _ => {}
        }
    }
    Ok(out)
}

/// `CREATE TABLE name …` → `CREATE TABLE schema.name …`.
fn qualify(sql: &str, prefix: &str, schema: &str) -> String {
    let rest = sql
        .strip_prefix(prefix)
        .expect("DDL starts with its own prefix");
    format!("{prefix}{schema}.{rest}")
}

/// `CREATE TRIGGER t AFTER … ON table` → `CREATE TEMP TRIGGER IF NOT EXISTS
/// t AFTER … ON schema.table`. A TEMP trigger may reach every attached file.
fn temp_trigger(sql: &str, table: &str, schema: &str) -> String {
    let rest = sql.strip_prefix("CREATE TRIGGER ").expect("trigger DDL");
    let on = format!(" ON {table}\n");
    let qualified = format!(" ON {schema}.{table}\n");
    assert!(rest.contains(&on), "trigger on {table}: {sql}");
    format!(
        "CREATE TEMP TRIGGER IF NOT EXISTS {}",
        rest.replacen(&on, &qualified, 1)
    )
}

/// Removes `REFERENCES other(col) [ON DELETE …]` clauses whose table lives
/// in another file.
fn strip_cross_references(sql: &str, schema: &str) -> String {
    const KEY: &str = " REFERENCES ";
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(i) = rest.find(KEY) {
        out.push_str(&rest[..i]);
        let after = &rest[i + KEY.len()..];
        let name_end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        let target = &after[..name_end];
        // the clause: `name(cols)` and an optional `ON DELETE <action>`
        let mut end = name_end;
        if after[end..].starts_with('(') {
            end += after[end..].find(')').map_or(0, |p| p + 1);
        }
        for action in [
            "CASCADE",
            "SET NULL",
            "SET DEFAULT",
            "RESTRICT",
            "NO ACTION",
        ] {
            let clause = format!(" ON DELETE {action}");
            if after[end..].starts_with(&clause) {
                end += clause.len();
                break;
            }
        }
        if schema_of(target) == schema {
            out.push_str(&rest[i..i + KEY.len() + end]);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Creates the tables and indexes of every file that has none yet, and the
/// TEMP triggers of this connection.
pub(crate) fn ensure_schema(conn: &Connection) -> Result<(), StoreError> {
    let ddl = ddl();
    let mut fresh = vec![];
    for schema in ["main", "cat", "hist"] {
        let v: i64 = conn.query_row(&format!("PRAGMA {schema}.user_version"), [], |r| r.get(0))?;
        let latest = LAYOUT_VERSION + upgrades_of(schema).count() as i64;
        if v == 0 {
            fresh.push(schema);
        } else if v > latest {
            return Err(StoreError::Invalid(format!(
                "{schema} database is at version {v}, newer than this coordinator ({latest})"
            )));
        }
    }
    if !fresh.is_empty() {
        let tx = conn.unchecked_transaction()?;
        for (_, schema, sql) in &ddl.tables {
            if fresh.contains(schema) {
                tx.execute_batch(sql)?;
            }
        }
        for (schema, sql) in &ddl.indexes {
            if fresh.contains(schema) {
                tx.execute_batch(sql)?;
            }
        }
        for (schema, table, cols, rows) in &ddl.seeds {
            if fresh.contains(schema) {
                let marks = vec!["?"; cols.len()].join(", ");
                let mut st = tx.prepare(&format!(
                    "INSERT INTO {schema}.{table} ({}) VALUES ({marks})",
                    cols.join(", ")
                ))?;
                for row in rows {
                    st.execute(rusqlite::params_from_iter(row))?;
                }
            }
        }
        if fresh.contains(&"main") {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            tx.execute(
                "INSERT OR REPLACE INTO main.settings (key, value) VALUES (?1, ?2)",
                rusqlite::params![SPLIT_AT_KEY, now.to_string()],
            )?;
        }
        for schema in &fresh {
            tx.execute_batch(&format!("PRAGMA {schema}.user_version = {LAYOUT_VERSION}"))?;
        }
        tx.commit()?;
    }
    upgrade(conn)?;
    create_triggers(conn)
}

/// Applies the [`UPGRADES`] each file still lacks, one transaction per file.
fn upgrade(conn: &Connection) -> Result<(), StoreError> {
    for schema in ["main", "cat", "hist"] {
        let v: i64 = conn.query_row(&format!("PRAGMA {schema}.user_version"), [], |r| r.get(0))?;
        let pending: Vec<&str> = upgrades_of(schema)
            .skip((v - LAYOUT_VERSION).max(0) as usize)
            .collect();
        if pending.is_empty() {
            continue;
        }
        let tx = conn.unchecked_transaction()?;
        for sql in &pending {
            tx.execute_batch(sql)?;
        }
        tx.execute_batch(&format!(
            "PRAGMA {schema}.user_version = {}",
            v + pending.len() as i64
        ))?;
        tx.commit()?;
    }
    Ok(())
}

/// SQL of the TEMP triggers (for tests).
#[cfg(test)]
pub(crate) fn trigger_sql() -> &'static [String] {
    &ddl().triggers
}

/// The TEMP triggers that keep the queue and search index in step with the
/// catalog. Writer connections only.
pub(crate) fn create_triggers(conn: &Connection) -> Result<(), StoreError> {
    for sql in &ddl().triggers {
        conn.execute_batch(sql)?;
    }
    conn.execute_batch(super::catalog_search::TRIGGERS)?;
    conn.execute_batch(super::uploader_browse::TRIGGERS)?;
    Ok(())
}

/// Columns of `table` that hold data (generated columns are left out).
fn columns(conn: &Connection, schema: &str, table: &str) -> Result<Vec<String>, StoreError> {
    Ok(conn
        .prepare(&format!("PRAGMA {schema}.table_xinfo({table})"))?
        .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(6)?)))?
        .filter_map(|r| match r {
            Ok((name, 0)) => Some(Ok(format!("\"{name}\""))),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        })
        .collect::<Result<_, _>>()?)
}

/// What [`split_legacy`] copied.
#[derive(Debug, Default)]
pub struct SplitReport {
    pub tables: Vec<(String, i64)>,
    pub millis: u128,
}

/// `settings` key holding when the split files were created (from the old
/// database or new): [`super::Store::reconcile`] never looks before it.
pub const SPLIT_AT_KEY: &str = "layout_split_at";

/// Rows of `events` older than this are not carried over (the retention
/// would delete them anyway).
const EVENTS_KEPT_SECS: i64 = super::retention::EVENTS_RETENTION_SECS;

/// Splits the single-file database at `layout.legacy` into the three files,
/// by copying. The old file is only read (an older schema is first brought
/// to the last single-file version, as the previous coordinator would).
/// The new files are built under temporary names and renamed at the end,
/// `queue.db` last: its presence means the split finished.
pub fn split_legacy(layout: &Layout, now: i64) -> Result<SplitReport, StoreError> {
    let started = std::time::Instant::now();
    bring_legacy_up_to_date(&layout.legacy)?;
    let tmp = |p: &Path| PathBuf::from(format!("{}.splitting", p.display()));
    let (q, c, h) = (
        tmp(&layout.queue),
        tmp(&layout.catalog),
        tmp(&layout.history),
    );
    for p in [&q, &c, &h] {
        remove_db(p)?;
    }
    let mut report = SplitReport::default();
    {
        let conn = Connection::open(&q)?;
        attach(&conn, &c, "cat")?;
        attach(&conn, &h, "hist")?;
        // Building throw-away files: no journal until they are complete.
        for schema in ["main", "cat", "hist"] {
            conn.execute_batch(&format!(
                "PRAGMA {schema}.journal_mode = OFF; PRAGMA {schema}.synchronous = OFF;"
            ))?;
        }
        let uri = format!("file:{}?mode=ro", layout.legacy.display());
        conn.execute("ATTACH DATABASE ?1 AS src", [uri])?;
        let ddl = ddl();
        let tx = conn.unchecked_transaction()?;
        for (name, schema, sql) in &ddl.tables {
            tx.execute_batch(sql)?;
            let cols = columns(&tx, schema, name)?.join(", ");
            let copy = match name.as_str() {
                "job_nzbs" => "INSERT INTO main.job_nzbs (nzb_id, job_id)
                     SELECT id, job_id FROM src.nzbs WHERE job_id IS NOT NULL"
                    .to_string(),
                "events" => format!(
                    "INSERT INTO hist.events ({cols}) SELECT {cols} FROM src.events WHERE at >= {}",
                    now - EVENTS_KEPT_SECS
                ),
                _ => format!("INSERT INTO {schema}.{name} ({cols}) SELECT {cols} FROM src.{name}"),
            };
            let n = tx.execute(&copy, [])?;
            report.tables.push((name.clone(), n as i64));
        }
        tx.execute(
            "INSERT OR REPLACE INTO main.settings (key, value) VALUES (?1, ?2)",
            rusqlite::params![SPLIT_AT_KEY, now.to_string()],
        )?;
        // Indexes after the data: one sorted build each instead of
        // millions of random inserts.
        for (_, sql) in &ddl.indexes {
            tx.execute_batch(sql)?;
        }
        for schema in ["main", "cat", "hist"] {
            tx.execute_batch(&format!("PRAGMA {schema}.user_version = {LAYOUT_VERSION}"))?;
        }
        tx.commit()?;
        conn.execute_batch("DETACH DATABASE src")?;
        for schema in ["main", "cat", "hist"] {
            conn.query_row(
                &format!("PRAGMA {schema}.journal_mode = DELETE"),
                [],
                |_| Ok(()),
            )?;
        }
    }
    for p in [&q, &c, &h] {
        std::fs::File::open(p)
            .and_then(|f| f.sync_all())
            .map_err(|e| StoreError::Invalid(format!("split: {e}")))?;
    }
    // Same permissions as the old file (it holds token hashes).
    let mode = std::fs::metadata(&layout.legacy)
        .map_err(|e| StoreError::Invalid(format!("split: {e}")))?
        .permissions();
    for p in [&q, &c, &h] {
        std::fs::set_permissions(p, mode.clone())
            .map_err(|e| StoreError::Invalid(format!("split: {e}")))?;
    }
    for (from, to) in [
        (&h, &layout.history),
        (&c, &layout.catalog),
        (&q, &layout.queue),
    ] {
        std::fs::rename(from, to).map_err(|e| StoreError::Invalid(format!("split: {e}")))?;
    }
    // From here on coordinator.db is out of date. Mark it so a coordinator
    // up to 0.1.53 refuses it ("database too far ahead") instead of running
    // on it and silently dropping what happened since the split; going back
    // on purpose means giving it back the version it had (see
    // docs/deployment.md). Only the header changes: its data is not touched.
    {
        let c = Connection::open(&layout.legacy)?;
        c.busy_timeout(std::time::Duration::from_secs(10))?;
        c.execute_batch(&format!("PRAGMA user_version = {LEGACY_SPLIT_MARK}"))?;
    }
    report.millis = started.elapsed().as_millis();
    Ok(report)
}

/// `user_version` given to `coordinator.db` once it is split.
pub const LEGACY_SPLIT_MARK: i64 = 1000;

/// Applies the single-file migrations the old file still lacks.
fn bring_legacy_up_to_date(legacy: &Path) -> Result<(), StoreError> {
    use rusqlite_migration::{M, Migrations};
    let latest = super::MIGRATIONS.len() as i64;
    let version: i64 = {
        let c = Connection::open_with_flags(legacy, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        c.query_row("PRAGMA user_version", [], |r| r.get(0))?
    };
    if version == latest {
        return Ok(());
    }
    if version == LEGACY_SPLIT_MARK {
        return Err(StoreError::Invalid(
            "coordinator.db was already split and is out of date, but queue.db, catalog.db \
             or history.db are missing: restore them instead of splitting it again"
                .into(),
        ));
    }
    if version > latest {
        return Err(StoreError::Invalid(format!(
            "coordinator.db is at version {version}, newer than this coordinator ({latest})"
        )));
    }
    let mut c = Connection::open(legacy)?;
    c.pragma_update(None, "journal_mode", "WAL")?;
    c.pragma_update(None, "foreign_keys", "ON")?;
    Migrations::new(super::MIGRATIONS.iter().map(|m| M::up(m)).collect()).to_latest(&mut c)?;
    Ok(())
}

fn remove_db(p: &Path) -> Result<(), StoreError> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let f = PathBuf::from(format!("{}{suffix}", p.display()));
        match std::fs::remove_file(&f) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Invalid(format!("split: {e}"))),
        }
    }
    Ok(())
}

/// What to do when opening the store at `layout`.
pub(crate) enum Start {
    /// The three files exist.
    Open,
    /// Only the single-file database exists: split it first.
    Split,
    /// Nothing yet: a new coordinator.
    Fresh,
}

pub(crate) fn start(layout: &Layout) -> Result<Start, StoreError> {
    let exists = |p: &Path| p.is_file();
    // An empty file (e.g. left by opening the path with the sqlite3 shell)
    // next to the old database must not pass for a store: it would start
    // with no queue and no catalog.
    let empty = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.len() == 0);
    if exists(&layout.legacy)
        && [&layout.queue, &layout.catalog, &layout.history]
            .into_iter()
            .any(|p| empty(p))
    {
        return Err(StoreError::Invalid(
            "empty queue.db, catalog.db or history.db next to coordinator.db: remove them to split it".into(),
        ));
    }
    Ok(if exists(&layout.queue) {
        if !exists(&layout.catalog) || !exists(&layout.history) {
            return Err(StoreError::Invalid(
                "queue.db exists without catalog.db and history.db next to it".into(),
            ));
        }
        Start::Open
    } else if exists(&layout.legacy) {
        Start::Split
    } else if exists(&layout.catalog) || exists(&layout.history) {
        return Err(StoreError::Invalid(
            "catalog.db or history.db exists without queue.db: refusing to start over".into(),
        ));
    } else {
        Start::Fresh
    })
}

/// Rows a table has, for reports and tests.
pub fn count(conn: &Connection, table: &str) -> Result<i64, StoreError> {
    Ok(conn
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}

/// How far back [`super::Store::reconcile`] looks: an interrupted write is
/// one of the last before a stop, so only recent rows are checked (a few
/// thousand, read through indexes, not the whole catalog).
pub const RECONCILE_WINDOW_SECS: i64 = 2 * 24 * 60 * 60;

/// What [`super::Store::reconcile`] repaired.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// NZBs written to the catalog that no job or manual upload recorded:
    /// removed, so the worker's or the app's retry publishes them again. The
    /// caller deletes their files.
    pub orphan_nzbs: Vec<String>,
    /// Jobs recorded as completed whose NZB never reached the catalog: back
    /// to `failed`, to be retried.
    pub lost_jobs: Vec<String>,
    /// Manual-upload receipts whose NZB never reached the catalog: removed,
    /// so the app's retry publishes again.
    pub lost_receipts: usize,
}

impl super::Store {
    /// A write that spans files is atomic in each file but not across them:
    /// a crash in the middle of a commit can keep one half. Repairs what such
    /// a stop can leave behind, looking only at the last
    /// [`RECONCILE_WINDOW_SECS`].
    pub fn reconcile(&self, now: i64) -> Result<Reconciled, StoreError> {
        let since = now - RECONCILE_WINDOW_SECS;
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut out = Reconciled::default();
        // Catalog half without its queue half: an NZB we generated that no
        // job produced (`job_nzbs`, kept even when the job is deleted) and no
        // manual upload has a receipt for. Newest first by rowid, stopping
        // at the window, and never before the split (older NZBs may have
        // lost their job in the single-file database).
        let split_at: i64 = tx
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM settings WHERE key = ?1",
                [SPLIT_AT_KEY],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(i64::MAX);
        let since_nzb = since.max(split_at);
        let recent: Vec<String> = {
            let mut st = tx.prepare(
                "SELECT id, created_at, provenance = 'local_generated'
                    AND NOT EXISTS (SELECT 1 FROM job_nzbs o WHERE o.nzb_id = nzbs.id)
                    AND NOT EXISTS (SELECT 1 FROM local_publications p WHERE p.nzb_id = nzbs.id)
                 FROM nzbs ORDER BY rowid DESC",
            )?;
            let mut rows = st.query([])?;
            let mut v = vec![];
            while let Some(r) = rows.next()? {
                if r.get::<_, i64>(1)? < since_nzb {
                    break;
                }
                if r.get(2)? {
                    v.push(r.get(0)?);
                }
            }
            v
        };
        for nzb in recent {
            tx.execute(
                "UPDATE catalog_events SET catalog_file_id = NULL
                 WHERE catalog_file_id IN (SELECT id FROM catalog_files WHERE nzb_id = ?1)",
                [&nzb],
            )?;
            tx.execute("DELETE FROM catalog_files WHERE nzb_id = ?1", [&nzb])?;
            tx.execute("DELETE FROM nzbs WHERE id = ?1", [&nzb])?;
            out.orphan_nzbs.push(nzb);
        }
        // Queue half without its catalog half: completed jobs whose NZB is
        // missing (as when a catalog entry is deleted).
        let lost: Vec<(String, String)> = tx
            .prepare(
                "SELECT j.id, j.nzb_id FROM jobs j
                 WHERE j.state = 'completed' AND j.completed_at >= ?1 AND j.nzb_id IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM nzbs n WHERE n.id = j.nzb_id)",
            )?
            .query_map([since], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (job, nzb) in lost {
            tx.execute(
                "UPDATE jobs SET state = 'failed', nzb_id = NULL, completed_at = NULL,
                    last_error = 'publish interrupted: NZB missing from the catalog', updated_at = ?2
                 WHERE id = ?1",
                rusqlite::params![job, now],
            )?;
            tx.execute("DELETE FROM replica_checks WHERE nzb_id = ?1", [&nzb])?;
            tx.execute("DELETE FROM nzb_replicas WHERE nzb_id = ?1", [&nzb])?;
            out.lost_jobs.push(job);
        }
        out.lost_receipts = tx.execute(
            "DELETE FROM local_publications WHERE created_at >= ?1
                AND NOT EXISTS (SELECT 1 FROM nzbs n WHERE n.id = local_publications.nzb_id)",
            [since],
        )?;
        tx.commit()?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_has_a_home_and_names_are_unique() {
        let d = ddl();
        let mut names: Vec<&str> = d.tables.iter().map(|(n, _, _)| n.as_str()).collect();
        for t in CATALOG_TABLES.iter().chain(HISTORY_TABLES) {
            assert!(names.contains(t), "{t} is not a table");
        }
        names.sort();
        names.dedup();
        assert_eq!(names.len(), d.tables.len());
    }

    #[test]
    fn cross_file_references_are_dropped_and_local_ones_kept() {
        let d = ddl();
        let sql = |t: &str| &d.tables.iter().find(|(n, _, _)| n == t).unwrap().2;
        // queue → catalog
        assert!(!sql("replica_checks").contains("REFERENCES"));
        // history → queue
        assert!(!sql("job_unavailable_reports").contains("REFERENCES"));
        // inside one file
        assert!(sql("assignments").contains("REFERENCES jobs(id)"));
        assert!(sql("catalog_files").contains("REFERENCES nzbs(id)"));
        assert!(sql("replica_tasks").contains("ON DELETE CASCADE"));
        // queue → queue (workers) kept, queue → catalog (nzbs) dropped
        let lp = sql("local_publications");
        assert!(lp.contains("REFERENCES workers(id)"));
        assert!(!lp.contains("REFERENCES nzbs"));
        for (_, schema, s) in &d.tables {
            assert!(s.starts_with(&format!("CREATE TABLE {schema}.")), "{s}");
        }
        assert_eq!(d.triggers.len(), 13);
        assert!(
            d.triggers
                .iter()
                .all(|t| t.starts_with("CREATE TEMP TRIGGER"))
        );
    }
}
