//! State shared by the agent server and the admin API.

use crate::db::{Db, JobRow};
use crate::pki::Pki;
use anyhow::Result;
use axum::extract::ws::Message;
use labproto::{Event, JobState, MasterMsg};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tokio::sync::{broadcast, mpsc};

/// One connected agent.
pub struct Conn {
    /// Distinguishes a reconnect from the connection it replaces.
    pub serial: u64,
    pub tx: mpsc::UnboundedSender<Message>,
}

pub struct App {
    pub db: Mutex<Db>,
    pub pki: Pki,
    conns: Mutex<HashMap<String, Conn>>,
    /// Enrollment ids whose node is connected and waiting for an answer.
    pub enroll_waiting: Mutex<HashSet<String>>,
    pub events: broadcast::Sender<Event>,
    next_serial: Mutex<u64>,
}

pub fn log(msg: impl AsRef<str>) {
    eprintln!("{}", msg.as_ref());
}

impl App {
    pub fn new(db: Db, pki: Pki) -> App {
        let (events, _) = broadcast::channel(64);
        App {
            db: Mutex::new(db),
            pki,
            conns: Mutex::new(HashMap::new()),
            enroll_waiting: Mutex::new(HashSet::new()),
            events,
            next_serial: Mutex::new(0),
        }
    }

    pub fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    pub fn db(&self) -> std::sync::MutexGuard<'_, Db> {
        self.db.lock().expect("db lock")
    }

    pub fn is_online(&self, node_id: &str) -> bool {
        self.conns.lock().expect("conns").contains_key(node_id)
    }

    /// Registers a connection, replacing (and so closing) any older one.
    pub fn connect(&self, node_id: &str, tx: mpsc::UnboundedSender<Message>) -> u64 {
        let serial = {
            let mut n = self.next_serial.lock().expect("serial");
            *n += 1;
            *n
        };
        self.conns.lock().expect("conns").insert(node_id.to_string(), Conn { serial, tx });
        serial
    }

    /// Removes a connection unless a newer one already replaced it.
    pub fn disconnect(&self, node_id: &str, serial: u64) {
        let mut conns = self.conns.lock().expect("conns");
        if conns.get(node_id).is_some_and(|c| c.serial == serial) {
            conns.remove(node_id);
        }
    }

    /// Closes a node's connection, e.g. after it was removed.
    pub fn kick(&self, node_id: &str) {
        if let Some(c) = self.conns.lock().expect("conns").remove(node_id) {
            let _ = c.tx.send(Message::Close(None));
        }
    }

    pub fn send(&self, node_id: &str, msg: &MasterMsg) -> bool {
        let text = serde_json::to_string(msg).expect("serializable");
        match self.conns.lock().expect("conns").get(node_id) {
            Some(c) => c.tx.send(Message::Text(text.into())).is_ok(),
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
            if self.send(node_id, &MasterMsg::RunJob { job_id: job.id, job: job.job.clone() }) {
                self.db().set_job_state(job.id, JobState::Dispatched, "")?;
                log(format!("job {} ({}) sent to {}", job.id, job.job.describe(), job.node_name));
                self.emit(Event::JobsChanged);
            }
        }
        Ok(())
    }
}
