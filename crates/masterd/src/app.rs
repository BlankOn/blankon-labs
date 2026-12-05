//! State shared by the node service and the admin service.

use crate::db::{Db, JobRow};
use crate::pki::Pki;
use anyhow::Result;
use labproto::{event, master_msg, Event, JobState, MasterMsg, RunJob};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tokio::sync::{broadcast, mpsc, oneshot};
use tonic::Status;

pub type ToAgent = mpsc::UnboundedSender<Result<MasterMsg, Status>>;

/// One connected agent.
struct Conn {
    /// Distinguishes a reconnect from the connection it replaces.
    serial: u64,
    tx: ToAgent,
    /// Dropping this ends the session (the reader waits on the other end).
    _kill: oneshot::Sender<()>,
}

pub struct App {
    db: Mutex<Db>,
    pub pki: Pki,
    /// Port nodes connect to, for enrollment instructions.
    pub port: u16,
    conns: Mutex<HashMap<String, Conn>>,
    /// Enrollment ids whose node is connected and waiting for an answer.
    pub enroll_waiting: Mutex<HashSet<String>>,
    pub events: broadcast::Sender<event::Kind>,
    next_serial: Mutex<u64>,
}

pub fn log(msg: impl AsRef<str>) {
    eprintln!("{}", msg.as_ref());
}

pub fn ev(kind: event::Kind) -> Event {
    Event { kind: kind as i32 }
}

impl App {
    pub fn new(db: Db, pki: Pki, port: u16) -> App {
        let (events, _) = broadcast::channel(64);
        App {
            db: Mutex::new(db),
            pki,
            port,
            conns: Mutex::new(HashMap::new()),
            enroll_waiting: Mutex::new(HashSet::new()),
            events,
            next_serial: Mutex::new(0),
        }
    }

    pub fn emit(&self, e: event::Kind) {
        let _ = self.events.send(e);
    }

    pub fn db(&self) -> std::sync::MutexGuard<'_, Db> {
        self.db.lock().expect("db lock")
    }

    pub fn is_online(&self, node_id: &str) -> bool {
        self.conns.lock().expect("conns").contains_key(node_id)
    }

    /// Registers a connection, replacing (and so ending) any older one.
    /// The returned receiver fires when the session should end.
    pub fn connect(&self, node_id: &str, tx: ToAgent) -> (u64, oneshot::Receiver<()>) {
        let serial = {
            let mut n = self.next_serial.lock().expect("serial");
            *n += 1;
            *n
        };
        let (kill, killed) = oneshot::channel();
        self.conns.lock().expect("conns").insert(node_id.to_string(), Conn { serial, tx, _kill: kill });
        (serial, killed)
    }

    /// Removes a connection unless a newer one already replaced it.
    pub fn disconnect(&self, node_id: &str, serial: u64) {
        let mut conns = self.conns.lock().expect("conns");
        if conns.get(node_id).is_some_and(|c| c.serial == serial) {
            conns.remove(node_id);
        }
    }

    /// Ends a node's session, e.g. after it was removed.
    pub fn kick(&self, node_id: &str) {
        if let Some(c) = self.conns.lock().expect("conns").remove(node_id) {
            let _ = c.tx.send(Err(Status::permission_denied("this node was removed")));
        }
    }

    pub fn send(&self, node_id: &str, msg: master_msg::Msg) -> bool {
        match self.conns.lock().expect("conns").get(node_id) {
            Some(c) => c.tx.send(Ok(MasterMsg { msg: Some(msg) })).is_ok(),
            None => false,
        }
    }

    /// Sends the node its next queued job, if it is online and idle.
    pub fn dispatch(&self, node_id: &str) -> Result<()> {
        if !self.is_online(node_id) {
            return Ok(());
        }
        let next: Option<JobRow> = {
            let db = self.db();
            if !db.active_jobs(node_id)?.is_empty() {
                return Ok(());
            }
            db.next_queued_job(node_id)?
        };
        if let Some(job) = next {
            let msg = master_msg::Msg::RunJob(RunJob { job_id: job.id, job: Some(job.job.clone()) });
            if self.send(node_id, msg) {
                self.db().set_job_state(job.id, JobState::Dispatched, "")?;
                log(format!("job {} ({}) sent to {}", job.id, job.job.describe(), job.node_name));
                self.emit(event::Kind::Jobs);
            }
        }
        Ok(())
    }
}
