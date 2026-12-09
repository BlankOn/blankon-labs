//! The master's SQLite database.

use anyhow::{anyhow, bail, Context, Result};
use blankonlabs_proto::{Facts, Job, JobState, Message};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub struct Db {
    conn: Connection,
}

#[derive(Default)]
pub struct Node {
    pub id: String,
    pub name: String,
    pub room: String,
    pub facts: Facts,
    pub last_seen: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeployState {
    Saving,
    Testing,
    Sending,
    Done,
    Failed,
}

impl DeployState {
    pub fn short(self) -> &'static str {
        match self {
            DeployState::Saving => "saving",
            DeployState::Testing => "testing",
            DeployState::Sending => "sending",
            DeployState::Done => "done",
            DeployState::Failed => "failed",
        }
    }
    fn from_short(s: &str) -> DeployState {
        match s {
            "saving" => DeployState::Saving,
            "testing" => DeployState::Testing,
            "sending" => DeployState::Sending,
            "done" => DeployState::Done,
            _ => DeployState::Failed,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeployRow {
    pub id: i64,
    pub vm: String,
    pub version: u32,
    pub image: String,
    pub rooms: Vec<String>,
    pub state: DeployState,
    pub message: String,
    pub percent: u32,
    pub reboot_now: bool,
    pub test_first: bool,
    pub full_bytes: u64,
    pub delta_bytes: u64,
    pub job_ids: Vec<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub already_had: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionState {
    Saving,
    Ready,
    Failed,
    Deleted,
}

impl VersionState {
    pub fn short(self) -> &'static str {
        match self {
            VersionState::Saving => "saving",
            VersionState::Ready => "ready",
            VersionState::Failed => "failed",
            VersionState::Deleted => "deleted",
        }
    }
    fn from_short(s: &str) -> VersionState {
        match s {
            "saving" => VersionState::Saving,
            "ready" => VersionState::Ready,
            "deleted" => VersionState::Deleted,
            _ => VersionState::Failed,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VersionRow {
    pub vm: String,
    pub version: u32,
    pub image: String,
    pub state: VersionState,
    pub message: String,
    pub percent: u32,
    pub note: String,
    pub snapshot_id: String,
    pub os: String,
    pub full_bytes: u64,
    pub delta_bytes: u64,
    pub created_at: i64,
    #[allow(dead_code)]
    pub updated_at: i64,
}

impl VersionRow {
    fn from_row(r: &rusqlite::Row) -> rusqlite::Result<VersionRow> {
        let state: String = r.get(3)?;
        Ok(VersionRow {
            vm: r.get(0)?,
            version: r.get(1)?,
            image: r.get(2)?,
            state: VersionState::from_short(&state),
            message: r.get(4)?,
            percent: r.get(5)?,
            note: r.get(6)?,
            snapshot_id: r.get(12)?,
            os: r.get(7)?,
            full_bytes: r.get(8)?,
            delta_bytes: r.get(9)?,
            created_at: r.get(10)?,
            updated_at: r.get(11)?,
        })
    }
}

const VERSION_COLS: &str =
    "vm, version, image, state, message, percent, note, os, full_bytes, delta_bytes, created_at, updated_at, snapshot_id";

#[derive(Debug, Clone)]
pub struct StreamRow {
    pub id: String,
    pub image: String,
    pub parent: String,
    pub path: String,
    pub size: u64,
    pub sha256: Vec<u8>,
    pub key: Vec<u8>,
    pub nonce: Vec<u8>,
}

pub struct JobRow {
    pub id: i64,
    pub node_id: String,
    pub node_name: String,
    pub job: Job,
    pub state: JobState,
    pub message: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub percent: u32,
}

const SCHEMA: &str = "
-- Left from the token/approval enrollment of early versions.
DROP TABLE IF EXISTS tokens;
DROP TABLE IF EXISTS enrollments;
CREATE TABLE IF NOT EXISTS nodes (
    id         TEXT PRIMARY KEY,       -- common name of the node's certificate
    name       TEXT NOT NULL UNIQUE,
    room       TEXT NOT NULL,
    cert_pem   TEXT NOT NULL,
    facts      BLOB NOT NULL,
    last_seen  INTEGER,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS jobs (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id    TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    job        BLOB NOT NULL,
    state      TEXT NOT NULL,
    message    TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS jobs_node_state ON jobs(node_id, state);
-- A VM saved as an image version and sent to rooms.
CREATE TABLE IF NOT EXISTS deploys (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    vm          TEXT NOT NULL,
    version     INTEGER NOT NULL,
    image       TEXT NOT NULL,
    rooms       TEXT NOT NULL,          -- one per line
    state       TEXT NOT NULL,          -- saving, testing, sending, done, failed
    message     TEXT NOT NULL DEFAULT '',
    percent     INTEGER NOT NULL DEFAULT 0,
    reboot_now  INTEGER NOT NULL,
    test_first  INTEGER NOT NULL,
    full_bytes  INTEGER NOT NULL DEFAULT 0,
    delta_bytes INTEGER NOT NULL DEFAULT 0,
    job_ids     TEXT NOT NULL DEFAULT '',  -- comma-separated
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
-- Image stream files nodes fetch (Node.FetchImage) or get by multicast.
CREATE TABLE IF NOT EXISTS streams (
    id      TEXT PRIMARY KEY,
    image   TEXT NOT NULL,
    parent  TEXT NOT NULL,   -- '' for a whole system
    path    TEXT NOT NULL,
    size    INTEGER NOT NULL,
    sha256  BLOB NOT NULL,
    key     BLOB NOT NULL,
    nonce   BLOB NOT NULL
);
";

/// Tables added after the first release (CREATE ... IF NOT EXISTS).
const SCHEMA_VERSIONS: &str = "
-- Saved versions of VMs (SaveVersion); their stream files are in streams.
CREATE TABLE IF NOT EXISTS versions (
    vm          TEXT NOT NULL,
    version     INTEGER NOT NULL,
    image       TEXT NOT NULL,
    state       TEXT NOT NULL,          -- saving, ready, failed
    message     TEXT NOT NULL DEFAULT '',
    percent     INTEGER NOT NULL DEFAULT 0,
    note        TEXT NOT NULL DEFAULT '',
    os          TEXT NOT NULL DEFAULT '',
    full_bytes  INTEGER NOT NULL DEFAULT 0,
    delta_bytes INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    snapshot_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (vm, version)
);
";

const SCHEMA_TEACHERS: &str = "
CREATE TABLE IF NOT EXISTS teachers (
    name       TEXT PRIMARY KEY,
    account    TEXT NOT NULL,
    cert_sha256 TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    last_seen  INTEGER NOT NULL DEFAULT 0
);
";

/// Columns added after the first release.
fn migrate(conn: &Connection) -> Result<()> {
    let has = |table: &str, col: &str| -> Result<bool> {
        let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let names = st.query_map([], |r| r.get::<_, String>(1))?.collect::<Result<Vec<_>, _>>()?;
        Ok(names.iter().any(|n| n == col))
    };
    conn.execute_batch(SCHEMA_TEACHERS)?;
    if has("versions", "vm")? && !has("versions", "snapshot_id")? {
        conn.execute_batch("ALTER TABLE versions ADD COLUMN snapshot_id TEXT NOT NULL DEFAULT ''")?;
    }
    if !has("deploys", "already_had")? {
        conn.execute_batch("ALTER TABLE deploys ADD COLUMN already_had INTEGER NOT NULL DEFAULT 0")?;
    }
    let new_versions = conn
        .query_row("SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'versions'", [], |_| Ok(()))
        .optional()?
        .is_none();
    conn.execute_batch(SCHEMA_VERSIONS)?;
    if new_versions {
        // Deploys used to save the version themselves.
        conn.execute_batch(
            "INSERT OR IGNORE INTO versions (vm, version, image, state, full_bytes, delta_bytes, created_at, updated_at)
             SELECT vm, version, image, 'ready', full_bytes, delta_bytes, created_at, updated_at
             FROM deploys WHERE state IN ('sending', 'done') OR full_bytes > 0",
        )?;
    }
    if !has("jobs", "percent")? {
        conn.execute_batch("ALTER TABLE jobs ADD COLUMN percent INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}

// Facts and jobs are stored as protobuf bytes.
fn enc<T: Message>(v: &T) -> Vec<u8> {
    v.encode_to_vec()
}

fn facts_of(b: Vec<u8>) -> Facts {
    Facts::decode(b.as_slice()).unwrap_or_default()
}

#[derive(Debug, Clone)]
pub struct TeacherRow {
    pub name: String,
    pub account: String,
    pub cert_sha256: String,
    pub created_at: i64,
    pub last_seen: i64,
}

impl TeacherRow {
    fn from_row(r: &rusqlite::Row) -> rusqlite::Result<TeacherRow> {
        Ok(TeacherRow { name: r.get(0)?, account: r.get(1)?, cert_sha256: r.get(2)?, created_at: r.get(3)?, last_seen: r.get(4)? })
    }
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        // The data directory was /var/lib/labmaster before the programs were
        // renamed; `make install` moves it, and the files recorded here with it.
        conn.execute(
            "UPDATE streams SET path = '/var/lib/blankonlabs-master/' || substr(path, length('/var/lib/labmaster/') + 1)
             WHERE path LIKE '/var/lib/labmaster/%'",
            [],
        )?;
        Ok(Db { conn })
    }

    #[cfg(test)]
    pub fn memory() -> Db {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        migrate(&conn).unwrap();
        Db { conn }
    }

    // ---------------------------------------------------------- teachers

    pub fn add_teacher(&self, name: &str, account: &str, cert_sha256: &str) -> Result<()> {
        if self.teacher(name)?.is_some() {
            bail!("a teacher named {name} already exists; remove them first to make a new connection file");
        }
        self.conn.execute(
            "INSERT INTO teachers (name, account, cert_sha256, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![name, account, cert_sha256, now()],
        )?;
        Ok(())
    }

    pub fn teacher(&self, name: &str) -> Result<Option<TeacherRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT name, account, cert_sha256, created_at, last_seen FROM teachers WHERE name = ?1",
                [name],
                TeacherRow::from_row,
            )
            .optional()?)
    }

    pub fn teachers(&self) -> Result<Vec<TeacherRow>> {
        let mut st = self
            .conn
            .prepare("SELECT name, account, cert_sha256, created_at, last_seen FROM teachers ORDER BY name")?;
        let rows = st.query_map([], TeacherRow::from_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Whether this certificate belongs to this teacher (not removed).
    pub fn teacher_cert_ok(&self, name: &str, cert_sha256: &str) -> Result<Option<TeacherRow>> {
        Ok(self.teacher(name)?.filter(|t| t.cert_sha256 == cert_sha256))
    }

    pub fn touch_teacher(&self, name: &str) -> Result<()> {
        self.conn.execute("UPDATE teachers SET last_seen = ?2 WHERE name = ?1", params![name, now()])?;
        Ok(())
    }

    pub fn remove_teacher(&self, name: &str) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM teachers WHERE name = ?1", [name])? > 0)
    }

    // ------------------------------------------------------------- nodes

    pub fn add_node(&self, id: &str, name: &str, room: &str, cert_pem: &str, facts: &Facts) -> Result<()> {
        if self.node_by_name(name)?.is_some() {
            bail!("a node named {name} already exists");
        }
        self.conn.execute(
            "INSERT INTO nodes (id, name, room, cert_pem, facts, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, name, room, cert_pem, enc(facts), now()],
        )?;
        Ok(())
    }

    fn node_where(&self, clause: &str, arg: &str) -> Result<Option<Node>> {
        let sql = format!("SELECT id, name, room, facts, last_seen FROM nodes WHERE {clause}");
        Ok(self
            .conn
            .query_row(&sql, params![arg], |r| {
                Ok(Node {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    room: r.get(2)?,
                    facts: facts_of(r.get(3)?),
                    last_seen: r.get(4)?,
                })
            })
            .optional()?)
    }

    pub fn node(&self, id: &str) -> Result<Option<Node>> {
        self.node_where("id = ?1", id)
    }

    pub fn node_by_name(&self, name: &str) -> Result<Option<Node>> {
        self.node_where("name = ?1 COLLATE NOCASE", name)
    }

    pub fn nodes(&self) -> Result<Vec<Node>> {
        let mut st = self
            .conn
            .prepare("SELECT id, name, room, facts, last_seen FROM nodes ORDER BY room, name")?;
        let rows = st.query_map([], |r| {
            Ok(Node {
                id: r.get(0)?,
                name: r.get(1)?,
                room: r.get(2)?,
                facts: facts_of(r.get(3)?),
                last_seen: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn node_seen(&self, id: &str, facts: Option<&Facts>) -> Result<()> {
        match facts {
            Some(f) => self.conn.execute(
                "UPDATE nodes SET last_seen = ?2, facts = ?3 WHERE id = ?1",
                params![id, now(), enc(f)],
            )?,
            None => self
                .conn
                .execute("UPDATE nodes SET last_seen = ?2 WHERE id = ?1", params![id, now()])?,
        };
        Ok(())
    }

    /// Renames a room: on its computers and in the deploy history (so going
    /// back still finds its deploys). Returns how many computers it has.
    pub fn rename_room(&self, room: &str, new_name: &str) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute("UPDATE nodes SET room = ?2 WHERE room = ?1 COLLATE NOCASE", params![room, new_name])?;
        let deploys: Vec<(i64, String)> = {
            let mut st = tx.prepare("SELECT id, rooms FROM deploys")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        for (id, rooms) in deploys {
            if !rooms.lines().any(|r| r.eq_ignore_ascii_case(room)) {
                continue;
            }
            let renamed: Vec<&str> =
                rooms.lines().map(|r| if r.eq_ignore_ascii_case(room) { new_name } else { r }).collect();
            tx.execute("UPDATE deploys SET rooms = ?2 WHERE id = ?1", params![id, renamed.join("\n")])?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Renames a node and/or moves it to another room.
    pub fn update_node(&self, id: &str, name: &str, room: &str) -> Result<()> {
        if let Some(other) = self.node_by_name(name)? {
            if other.id != id {
                bail!("a computer named {name} already exists");
            }
        }
        self.conn.execute("UPDATE nodes SET name = ?2, room = ?3 WHERE id = ?1", params![id, name, room])?;
        Ok(())
    }

    /// Deleting a node revokes it: its certificate is no longer accepted.
    pub fn delete_node(&self, id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM nodes WHERE id = ?1", params![id])?;
        Ok(())
    }

    // -------------------------------------------------------------- jobs

    pub fn add_job(&self, node_id: &str, job: &Job) -> Result<i64> {
        let t = now();
        self.conn.execute(
            "INSERT INTO jobs (node_id, job, state, created_at, updated_at) VALUES (?1, ?2, 'queued', ?3, ?3)",
            params![node_id, enc(job), t],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn set_job_state(&self, id: i64, state: JobState, message: &str) -> Result<()> {
        self.set_job_progress(id, state, message, 0)
    }

    pub fn set_job_progress(&self, id: i64, state: JobState, message: &str, percent: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET state = ?2, message = ?3, updated_at = ?4, percent = ?5 WHERE id = ?1",
            params![id, state.short(), message, now(), percent.min(100)],
        )?;
        Ok(())
    }

    /// Replaces a queued job's content (e.g. dropping a multicast session
    /// that is over).
    pub fn set_job(&self, id: i64, job: &Job) -> Result<()> {
        self.conn.execute("UPDATE jobs SET job = ?2 WHERE id = ?1", params![id, enc(job)])?;
        Ok(())
    }

    fn jobs_where(&self, clause: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<JobRow>> {
        let sql = format!(
            "SELECT j.id, j.node_id, n.name, j.job, j.state, j.message, j.created_at, j.updated_at, j.percent
             FROM jobs j JOIN nodes n ON n.id = j.node_id WHERE {clause}"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(args, |r| {
            let job: Vec<u8> = r.get(3)?;
            let state: String = r.get(4)?;
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, job, state, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            #[allow(clippy::type_complexity)]
            let (id, node_id, node_name, job, state, message, created_at, updated_at, percent): (
                i64,
                String,
                String,
                Vec<u8>,
                String,
                String,
                i64,
                i64,
                u32,
            ) = row?;
            out.push(JobRow {
                id,
                node_id,
                node_name,
                job: Job::decode(job.as_slice()).map_err(|e| anyhow!("job {id}: {e}"))?,
                state: JobState::from_short(&state),
                message,
                created_at,
                updated_at,
                percent,
            });
        }
        Ok(out)
    }

    pub fn job(&self, id: i64) -> Result<Option<JobRow>> {
        Ok(self.jobs_where("j.id = ?1", &[&id])?.pop())
    }

    pub fn recent_jobs(&self, limit: i64) -> Result<Vec<JobRow>> {
        self.jobs_where("1 ORDER BY j.id DESC LIMIT ?1", &[&limit])
    }

    /// Jobs sent to a node that hasn't reported a result.
    pub fn active_jobs(&self, node_id: &str) -> Result<Vec<JobRow>> {
        self.jobs_where("j.node_id = ?1 AND j.state IN ('dispatched', 'running')", &[&node_id])
    }

    /// A node's latest jobs, newest first.
    pub fn jobs_for_node(&self, node_id: &str, limit: i64) -> Result<Vec<JobRow>> {
        self.jobs_where("j.node_id = ?1 ORDER BY j.id DESC LIMIT ?2", &[&node_id, &limit])
    }

    /// Queued jobs of a node (not yet sent).
    pub fn queued_jobs(&self, node_id: &str) -> Result<Vec<JobRow>> {
        self.jobs_where("j.node_id = ?1 AND j.state = 'queued' ORDER BY j.id", &[&node_id])
    }

    pub fn jobs_by_ids(&self, ids: &[i64]) -> Result<Vec<JobRow>> {
        let mut out = Vec::new();
        for id in ids {
            if let Some(j) = self.job(*id)? {
                out.push(j);
            }
        }
        Ok(out)
    }

    pub fn next_queued_job(&self, node_id: &str) -> Result<Option<JobRow>> {
        Ok(self
            .jobs_where("j.node_id = ?1 AND j.state = 'queued' ORDER BY j.id LIMIT 1", &[&node_id])?
            .pop())
    }
}

impl Db {
    // ----------------------------------------------------------- deploys

    /// The next version number for a VM's images.
    /// Never reuses a number, even of a failed or deleted version.
    pub fn next_version(&self, vm: &str) -> Result<u32> {
        let max: Option<u32> = self.conn.query_row(
            "SELECT MAX(v) FROM (SELECT MAX(version) AS v FROM deploys WHERE vm = ?1
                                 UNION ALL SELECT MAX(version) FROM versions WHERE vm = ?1)",
            params![vm],
            |r| r.get(0),
        )?;
        Ok(max.unwrap_or(0) + 1)
    }

    // ---------------------------------------------------------- versions

    pub fn add_version(&self, vm: &str, version: u32, image: &str, note: &str) -> Result<()> {
        let t = now();
        self.conn.execute(
            "INSERT INTO versions (vm, version, image, state, message, note, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'saving', 'Starting', ?4, ?5, ?5)",
            params![vm, version, image, note, t],
        )?;
        Ok(())
    }

    pub fn set_version_state(&self, vm: &str, version: u32, state: VersionState, message: &str, percent: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE versions SET state = ?3, message = ?4, percent = ?5, updated_at = ?6 WHERE vm = ?1 AND version = ?2",
            params![vm, version, state.short(), message, percent.min(100), now()],
        )?;
        Ok(())
    }

    pub fn set_version_snapshot(&self, vm: &str, version: u32, snapshot_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE versions SET snapshot_id = ?3 WHERE vm = ?1 AND version = ?2",
            params![vm, version, snapshot_id],
        )?;
        Ok(())
    }

    pub fn set_version_saved(&self, vm: &str, version: u32, os: &str, full: u64, delta: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE versions SET state = 'ready', message = '', percent = 100, os = ?3, full_bytes = ?4,
                    delta_bytes = ?5, updated_at = ?6 WHERE vm = ?1 AND version = ?2",
            params![vm, version, os, full, delta, now()],
        )?;
        Ok(())
    }

    pub fn version(&self, vm: &str, version: u32) -> Result<Option<VersionRow>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {VERSION_COLS} FROM versions WHERE vm = ?1 AND version = ?2"),
                params![vm, version],
                VersionRow::from_row,
            )
            .optional()?)
    }

    /// The newest saved (ready) version of `vm`.
    pub fn newest_version(&self, vm: &str) -> Result<Option<VersionRow>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {VERSION_COLS} FROM versions WHERE vm = ?1 AND state = 'ready' ORDER BY version DESC LIMIT 1"
                ),
                params![vm],
                VersionRow::from_row,
            )
            .optional()?)
    }

    /// All versions, by VM, newest first.
    pub fn versions(&self) -> Result<Vec<VersionRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {VERSION_COLS} FROM versions ORDER BY vm, version DESC"))?;
        let rows = st.query_map([], VersionRow::from_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// When a VM is deleted its versions can't be sent any more. The rows
    /// stay so a new VM of the same name never reuses a version number
    /// (computers may still have the old images under those names).
    pub fn retire_versions(&self, vm: &str) -> Result<Vec<String>> {
        let images: Vec<String> = {
            let mut st = self.conn.prepare("SELECT image FROM versions WHERE vm = ?1")?;
            let rows = st.query_map(params![vm], |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        self.conn.execute(
            "UPDATE versions SET state = 'failed', message = 'Its VM was deleted.', updated_at = ?2 WHERE vm = ?1",
            params![vm, now()],
        )?;
        Ok(images)
    }

    pub fn set_deploy_already_had(&self, id: i64, n: u32) -> Result<()> {
        self.conn.execute("UPDATE deploys SET already_had = ?2 WHERE id = ?1", params![id, n])?;
        Ok(())
    }

    pub fn add_deploy(&self, vm: &str, version: u32, image: &str, rooms: &[String], reboot_now: bool, test_first: bool) -> Result<i64> {
        let t = now();
        self.conn.execute(
            "INSERT INTO deploys (vm, version, image, rooms, state, message, reboot_now, test_first, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'sending', 'Preparing', ?5, ?6, ?7, ?7)",
            params![vm, version, image, rooms.join("\n"), reboot_now, test_first, t],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn set_deploy_state(&self, id: i64, state: DeployState, message: &str, percent: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE deploys SET state = ?2, message = ?3, percent = ?4, updated_at = ?5 WHERE id = ?1",
            params![id, state.short(), message, percent.min(100), now()],
        )?;
        Ok(())
    }

    pub fn set_deploy_sizes(&self, id: i64, full: u64, delta: u64) -> Result<()> {
        self.conn
            .execute("UPDATE deploys SET full_bytes = ?2, delta_bytes = ?3 WHERE id = ?1", params![id, full, delta])?;
        Ok(())
    }

    pub fn add_deploy_jobs(&self, id: i64, jobs: &[i64]) -> Result<()> {
        let mut all = self.deploy(id)?.map(|d| d.job_ids).unwrap_or_default();
        all.extend_from_slice(jobs);
        let s: Vec<String> = all.iter().map(|j| j.to_string()).collect();
        self.conn.execute("UPDATE deploys SET job_ids = ?2 WHERE id = ?1", params![id, s.join(",")])?;
        Ok(())
    }

    fn deploys_where(&self, clause: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<DeployRow>> {
        let sql = format!(
            "SELECT id, vm, version, image, rooms, state, message, percent, reboot_now, test_first,
                    full_bytes, delta_bytes, job_ids, created_at, updated_at, already_had FROM deploys WHERE {clause}"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(args, |r| {
            let rooms: String = r.get(4)?;
            let state: String = r.get(5)?;
            let jobs: String = r.get(12)?;
            Ok(DeployRow {
                id: r.get(0)?,
                vm: r.get(1)?,
                version: r.get(2)?,
                image: r.get(3)?,
                rooms: rooms.lines().map(String::from).collect(),
                state: DeployState::from_short(&state),
                message: r.get(6)?,
                percent: r.get(7)?,
                reboot_now: r.get(8)?,
                test_first: r.get(9)?,
                full_bytes: r.get(10)?,
                delta_bytes: r.get(11)?,
                job_ids: jobs.split(',').filter_map(|j| j.parse().ok()).collect(),
                created_at: r.get(13)?,
                updated_at: r.get(14)?,
                already_had: r.get(15)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn deploy(&self, id: i64) -> Result<Option<DeployRow>> {
        Ok(self.deploys_where("id = ?1", &[&id])?.pop())
    }

    pub fn recent_deploys(&self, limit: i64) -> Result<Vec<DeployRow>> {
        self.deploys_where("1 ORDER BY id DESC LIMIT ?1", &[&limit])
    }

    /// Deploys the master was in the middle of when it stopped.
    pub fn fail_unfinished_saves(&self) -> Result<()> {
        self.conn.execute(
            "UPDATE deploys SET state = 'failed', message = 'The master stopped while saving the version.'
             WHERE state IN ('saving', 'testing')",
            [],
        )?;
        self.conn.execute(
            "UPDATE versions SET state = 'failed', message = 'The master stopped while saving this version.'
             WHERE state = 'saving'",
            [],
        )?;
        Ok(())
    }

    // ----------------------------------------------------------- streams

    pub fn add_stream(&self, s: &StreamRow) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO streams (id, image, parent, path, size, sha256, key, nonce)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![s.id, s.image, s.parent, s.path, s.size, s.sha256, s.key, s.nonce],
        )?;
        Ok(())
    }

    pub fn stream(&self, id: &str) -> Result<Option<StreamRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, image, parent, path, size, sha256, key, nonce FROM streams WHERE id = ?1",
                params![id],
                |r| {
                    Ok(StreamRow {
                        id: r.get(0)?,
                        image: r.get(1)?,
                        parent: r.get(2)?,
                        path: r.get(3)?,
                        size: r.get(4)?,
                        sha256: r.get(5)?,
                        key: r.get(6)?,
                        nonce: r.get(7)?,
                    })
                },
            )
            .optional()?)
    }

    /// The stream files of `image`: the whole system first, then changes.
    pub fn streams_of(&self, image: &str) -> Result<Vec<StreamRow>> {
        let ids: Vec<String> = {
            let mut st = self.conn.prepare("SELECT id FROM streams WHERE image = ?1 ORDER BY parent")?;
            let rows = st.query_map(params![image], |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let mut out = Vec::new();
        for id in ids {
            out.extend(self.stream(&id)?);
        }
        Ok(out)
    }

    /// Forgets streams whose files are gone (capture keeps only the newest
    /// version's files per VM). A file that isn't where it was saved but is
    /// in `images_dir` (the data directory was moved, e.g. by a rename) is
    /// pointed at instead: without its row, its key is lost for good.
    pub fn prune_streams(&self, images_dir: &Path) -> Result<()> {
        let ids: Vec<(String, String)> = {
            let mut st = self.conn.prepare("SELECT id, path FROM streams")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        for (id, path) in ids {
            let path = Path::new(&path);
            if path.exists() {
                continue;
            }
            let moved = path.file_name().map(|f| images_dir.join(f)).filter(|p| p.exists());
            match moved {
                Some(p) => {
                    self.conn.execute(
                        "UPDATE streams SET path = ?1 WHERE id = ?2",
                        params![p.to_string_lossy(), id],
                    )?;
                }
                None => {
                    self.conn.execute("DELETE FROM streams WHERE id = ?1", params![id])?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teachers() {
        let db = Db::memory();
        db.add_teacher("budi", "herpiko", "aa").unwrap();
        assert!(db.add_teacher("budi", "x", "bb").is_err());
        assert!(db.teacher_cert_ok("budi", "aa").unwrap().is_some());
        assert!(db.teacher_cert_ok("budi", "bb").unwrap().is_none());
        db.touch_teacher("budi").unwrap();
        assert!(db.teachers().unwrap()[0].last_seen > 0);
        assert!(db.remove_teacher("budi").unwrap());
        assert!(db.teacher_cert_ok("budi", "aa").unwrap().is_none());
        assert!(!db.remove_teacher("budi").unwrap());
    }

    #[test]
    fn deploys_and_streams() {
        let db = Db::memory();
        assert_eq!(db.next_version("image-1").unwrap(), 1);
        let rooms = vec!["Lab 1".to_string(), "Lab 2".to_string()];
        let id = db.add_deploy("image-1", 1, "image-1-v1", &rooms, true, false).unwrap();
        assert_eq!(db.next_version("image-1").unwrap(), 2);
        assert_eq!(db.next_version("other").unwrap(), 1);
        db.set_deploy_state(id, DeployState::Sending, "sending", 150).unwrap();
        db.add_deploy_jobs(id, &[3, 4]).unwrap();
        db.add_deploy_jobs(id, &[5]).unwrap();
        let d = db.deploy(id).unwrap().unwrap();
        assert_eq!(d.rooms, rooms);
        assert_eq!((d.state, d.percent, d.reboot_now, d.test_first), (DeployState::Sending, 100, true, false));
        assert_eq!(d.job_ids, vec![3, 4, 5]);
        let s = StreamRow {
            id: "image-1-v1.full".into(),
            image: "image-1-v1".into(),
            parent: String::new(),
            path: "/nonexistent/x".into(),
            size: 10,
            sha256: vec![1; 32],
            key: vec![2; 32],
            nonce: vec![3; 12],
        };
        db.add_stream(&s).unwrap();
        assert_eq!(db.stream("image-1-v1.full").unwrap().unwrap().nonce, vec![3; 12]);
        assert_eq!(db.streams_of("image-1-v1").unwrap().len(), 1);
        db.prune_streams(Path::new("/nonexistent-images")).unwrap();
        assert!(db.stream("image-1-v1.full").unwrap().is_none());
        db.set_deploy_already_had(id, 7).unwrap();
        assert_eq!(db.deploy(id).unwrap().unwrap().already_had, 7);
    }

    #[test]
    fn stream_files_follow_a_moved_data_dir() {
        let db = Db::memory();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("image-1-v1.full"), b"x").unwrap();
        let row = |id: &str| StreamRow {
            id: id.into(),
            image: "image-1-v1".into(),
            parent: String::new(),
            path: format!("/var/lib/labmaster/images/{id}"),
            size: 1,
            sha256: vec![1; 32],
            key: vec![2; 32],
            nonce: vec![3; 12],
        };
        db.add_stream(&row("image-1-v1.full")).unwrap();
        db.add_stream(&row("image-1-v0.full")).unwrap();
        db.prune_streams(dir.path()).unwrap();
        let kept = db.stream("image-1-v1.full").unwrap().unwrap();
        assert_eq!(Path::new(&kept.path), dir.path().join("image-1-v1.full"));
        assert_eq!(kept.key, vec![2; 32]);
        assert!(db.stream("image-1-v0.full").unwrap().is_none(), "its file is gone everywhere");
    }

    #[test]
    fn renames_rooms() {
        let db = Db::memory();
        db.add_node("n1", "pc-01", "Lab 1", "pem", &Facts::default()).unwrap();
        db.add_node("n2", "pc-02", "lab 1", "pem", &Facts::default()).unwrap();
        db.add_node("n3", "pc-03", "Lab 2", "pem", &Facts::default()).unwrap();
        let rooms = vec!["Lab 1".to_string(), "Lab 2".to_string()];
        let id = db.add_deploy("image-1", 1, "image-1-v1", &rooms, true, false).unwrap();
        assert_eq!(db.rename_room("LAB 1", "Ruang Komputer").unwrap(), 2);
        let mut got: Vec<String> = db.nodes().unwrap().into_iter().map(|n| format!("{}:{}", n.name, n.room)).collect();
        got.sort();
        assert_eq!(got, vec!["pc-01:Ruang Komputer", "pc-02:Ruang Komputer", "pc-03:Lab 2"]);
        assert_eq!(db.deploy(id).unwrap().unwrap().rooms, vec!["Ruang Komputer".to_string(), "Lab 2".to_string()]);
    }

    #[test]
    fn versions() {
        let db = Db::memory();
        db.add_version("image-1", 1, "image-1-v1", "first").unwrap();
        assert_eq!(db.next_version("image-1").unwrap(), 2);
        assert!(db.newest_version("image-1").unwrap().is_none(), "still saving");
        db.set_version_saved("image-1", 1, "Debian", 100, 0).unwrap();
        db.add_version("image-1", 2, "image-1-v2", "").unwrap();
        db.set_version_state("image-1", 2, VersionState::Failed, "disk full", 40).unwrap();
        let newest = db.newest_version("image-1").unwrap().unwrap();
        assert_eq!((newest.version, newest.os.as_str(), newest.note.as_str()), (1, "Debian", "first"));
        assert_eq!(db.next_version("image-1").unwrap(), 3, "failed numbers aren't reused");
        let all = db.versions().unwrap();
        assert_eq!(all.iter().map(|v| v.version).collect::<Vec<_>>(), vec![2, 1]);
        db.add_version("image-1", 3, "image-1-v3", "").unwrap();
        db.fail_unfinished_saves().unwrap();
        assert_eq!(db.version("image-1", 3).unwrap().unwrap().state, VersionState::Failed);
        assert_eq!(db.retire_versions("image-1").unwrap().len(), 3);
        assert!(db.newest_version("image-1").unwrap().is_none());
        assert_eq!(db.next_version("image-1").unwrap(), 4, "a new VM of that name doesn't reuse numbers");
    }

    #[test]
    fn old_deploys_become_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let db = Db::open(&path).unwrap();
            let id = db.add_deploy("image-1", 1, "image-1-v1", &["Lab 1".into()], true, false).unwrap();
            db.set_deploy_sizes(id, 1000, 0).unwrap();
            db.conn.execute_batch("DROP TABLE versions").unwrap();
        }
        let db = Db::open(&path).unwrap();
        let v = db.newest_version("image-1").unwrap().unwrap();
        assert_eq!((v.image.as_str(), v.full_bytes), ("image-1-v1", 1000));
    }

    #[test]
    fn queues_jobs_per_node_in_order() {
        let db = Db::memory();
        db.add_node("n1", "PC-01", "lab1", "cert", &Facts::default()).unwrap();
        assert!(db.add_node("n2", "pc-01", "lab1", "cert", &Facts::default()).is_err());
        let a = db.add_job("n1", &Job::reboot()).unwrap();
        let b = db.add_job("n1", &Job::poweroff()).unwrap();
        assert_eq!(db.next_queued_job("n1").unwrap().unwrap().id, a);
        db.set_job_state(a, JobState::Dispatched, "").unwrap();
        assert_eq!(db.active_jobs("n1").unwrap().len(), 1);
        assert_eq!(db.next_queued_job("n1").unwrap().unwrap().id, b);
        db.set_job_state(a, JobState::Succeeded, "ok").unwrap();
        assert!(db.active_jobs("n1").unwrap().is_empty());
        let recent = db.recent_jobs(10).unwrap();
        assert_eq!(recent[0].id, b);
        assert_eq!(recent[1].node_name, "PC-01");
    }

    #[test]
    fn renames_nodes() {
        let db = Db::memory();
        db.add_node("n1", "pc-01", "lab1", "cert", &Facts::default()).unwrap();
        db.add_node("n2", "pc-02", "lab1", "cert", &Facts::default()).unwrap();
        assert!(db.update_node("n2", "PC-01", "lab1").is_err());
        db.update_node("n2", "pc-03", "lab2").unwrap();
        let n = db.node("n2").unwrap().unwrap();
        assert_eq!((n.name.as_str(), n.room.as_str()), ("pc-03", "lab2"));
        db.update_node("n2", "PC-03", "lab2").unwrap();
    }
}
