//! The master's SQLite database.

use anyhow::{anyhow, bail, Context, Result};
use labproto::{Facts, Job, JobState};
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

pub struct Node {
    pub id: String,
    pub name: String,
    pub room: String,
    pub facts: Facts,
    pub last_seen: Option<i64>,
}

pub struct Enrollment {
    pub id: String,
    pub code: String,
    pub csr_pem: String,
    pub facts: Facts,
    pub state: String,
    pub node_id: Option<String>,
    pub created_at: i64,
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
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tokens (
    token      TEXT PRIMARY KEY,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS enrollments (
    id         TEXT PRIMARY KEY,
    code       TEXT NOT NULL UNIQUE,
    csr_pem    TEXT NOT NULL,
    facts      TEXT NOT NULL,
    state      TEXT NOT NULL,          -- pending | approved | rejected
    node_id    TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS nodes (
    id         TEXT PRIMARY KEY,       -- common name of the node's certificate
    name       TEXT NOT NULL UNIQUE,
    room       TEXT NOT NULL,
    cert_pem   TEXT NOT NULL,
    facts      TEXT NOT NULL,
    last_seen  INTEGER,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS jobs (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id    TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    job        TEXT NOT NULL,
    state      TEXT NOT NULL,
    message    TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS jobs_node_state ON jobs(node_id, state);
";

fn json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("serializable")
}

fn facts_of(s: String) -> Facts {
    serde_json::from_str(&s).unwrap_or_default()
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db { conn })
    }

    #[cfg(test)]
    pub fn memory() -> Db {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        Db { conn }
    }

    // ------------------------------------------------------------ tokens

    pub fn add_token(&self, token: &str, hours: u32) -> Result<i64> {
        let expires = now() + i64::from(hours) * 3600;
        self.conn.execute(
            "INSERT INTO tokens (token, created_at, expires_at) VALUES (?1, ?2, ?3)",
            params![token, now(), expires],
        )?;
        Ok(expires)
    }

    pub fn token_valid(&self, token: &str) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM tokens WHERE token = ?1 AND expires_at > ?2",
            params![token, now()],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    // ------------------------------------------------------- enrollments

    pub fn add_enrollment(&self, id: &str, code: &str, csr_pem: &str, facts: &Facts) -> Result<()> {
        self.conn.execute(
            "INSERT INTO enrollments (id, code, csr_pem, facts, state, created_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            params![id, code, csr_pem, json(facts), now()],
        )?;
        Ok(())
    }

    pub fn code_taken(&self, code: &str) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM enrollments WHERE code = ?1",
            params![code],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    fn enrollment_where(&self, clause: &str, arg: &str) -> Result<Option<Enrollment>> {
        let sql = format!(
            "SELECT id, code, csr_pem, facts, state, node_id, created_at FROM enrollments WHERE {clause}"
        );
        Ok(self
            .conn
            .query_row(&sql, params![arg], |r| {
                Ok(Enrollment {
                    id: r.get(0)?,
                    code: r.get(1)?,
                    csr_pem: r.get(2)?,
                    facts: facts_of(r.get(3)?),
                    state: r.get(4)?,
                    node_id: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })
            .optional()?)
    }

    pub fn enrollment(&self, id: &str) -> Result<Option<Enrollment>> {
        self.enrollment_where("id = ?1", id)
    }

    pub fn enrollment_by_code(&self, code: &str) -> Result<Option<Enrollment>> {
        self.enrollment_where("code = ?1 COLLATE NOCASE", code)
    }

    pub fn pending_enrollments(&self) -> Result<Vec<Enrollment>> {
        let mut st = self.conn.prepare(
            "SELECT id, code, csr_pem, facts, state, node_id, created_at
             FROM enrollments WHERE state = 'pending' ORDER BY created_at",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Enrollment {
                id: r.get(0)?,
                code: r.get(1)?,
                csr_pem: r.get(2)?,
                facts: facts_of(r.get(3)?),
                state: r.get(4)?,
                node_id: r.get(5)?,
                created_at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn finish_enrollment(&self, id: &str, state: &str, node_id: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE enrollments SET state = ?2, node_id = ?3 WHERE id = ?1",
            params![id, state, node_id],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------- nodes

    pub fn add_node(&self, id: &str, name: &str, room: &str, cert_pem: &str, facts: &Facts) -> Result<()> {
        if self.node_by_name(name)?.is_some() {
            bail!("a node named {name} already exists");
        }
        self.conn.execute(
            "INSERT INTO nodes (id, name, room, cert_pem, facts, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, name, room, cert_pem, json(facts), now()],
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
                params![id, now(), json(f)],
            )?,
            None => self
                .conn
                .execute("UPDATE nodes SET last_seen = ?2 WHERE id = ?1", params![id, now()])?,
        };
        Ok(())
    }

    pub fn node_cert(&self, id: &str) -> Result<String> {
        Ok(self.conn.query_row("SELECT cert_pem FROM nodes WHERE id = ?1", params![id], |r| r.get(0))?)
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
            params![node_id, json(job), t],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn set_job_state(&self, id: i64, state: JobState, message: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET state = ?2, message = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, state.as_str(), message, now()],
        )?;
        Ok(())
    }

    fn jobs_where(&self, clause: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<JobRow>> {
        let sql = format!(
            "SELECT j.id, j.node_id, n.name, j.job, j.state, j.message, j.created_at, j.updated_at
             FROM jobs j JOIN nodes n ON n.id = j.node_id WHERE {clause}"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(args, |r| {
            let job: String = r.get(3)?;
            let state: String = r.get(4)?;
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, job, state, r.get(5)?, r.get(6)?, r.get(7)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, node_id, node_name, job, state, message, created_at, updated_at): (
                i64,
                String,
                String,
                String,
                String,
                String,
                i64,
                i64,
            ) = row?;
            out.push(JobRow {
                id,
                node_id,
                node_name,
                job: serde_json::from_str(&job).map_err(|e| anyhow!("job {id}: {e}"))?,
                state: JobState::parse(&state).ok_or_else(|| anyhow!("job {id}: bad state {state}"))?,
                message,
                created_at,
                updated_at,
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

    pub fn next_queued_job(&self, node_id: &str) -> Result<Option<JobRow>> {
        Ok(self
            .jobs_where("j.node_id = ?1 AND j.state = 'queued' ORDER BY j.id LIMIT 1", &[&node_id])?
            .pop())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queues_jobs_per_node_in_order() {
        let db = Db::memory();
        db.add_node("n1", "PC-01", "lab1", "cert", &Facts::default()).unwrap();
        assert!(db.add_node("n2", "pc-01", "lab1", "cert", &Facts::default()).is_err());
        let a = db.add_job("n1", &Job::Reboot).unwrap();
        let b = db.add_job("n1", &Job::Poweroff).unwrap();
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
    fn tokens_expire() {
        let db = Db::memory();
        db.add_token("t1", 1).unwrap();
        assert!(db.token_valid("t1").unwrap());
        assert!(!db.token_valid("nope").unwrap());
        db.add_token("t0", 0).unwrap();
        assert!(!db.token_valid("t0").unwrap());
    }
}
