//! State shared by the node service and the admin service.

use crate::db::{Db, JobRow};
use crate::pki::Pki;
use anyhow::Result;
use blankonlabs_proto::{event, master_msg, Event, JobState, MasterMsg, RunJob};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, oneshot};
use tonic::Status;

pub type ToAgent = mpsc::UnboundedSender<Result<MasterMsg, Status>>;

/// One connected agent.
struct Conn {
    /// Distinguishes a reconnect from the connection it replaces.
    serial: u64,
    tx: ToAgent,
    /// This master's address on the connection: on the node's network.
    local: Option<std::net::SocketAddr>,
    /// Dropping this ends the session (the reader waits on the other end).
    _kill: oneshot::Sender<()>,
}

/// The PIN new computers join with, for one room. Kept in memory only.
#[derive(Clone)]
pub struct Pin {
    pub pin: String,
    pub room: String,
    pub expires_at: i64,
    pub added: u32,
    pub wrong: u32,
}

/// A PIN stops working after this many wrong guesses.
pub const MAX_WRONG_PINS: u32 = 10;

pub struct App {
    /// Re-entrant: code that already holds it may ask again (a helper that
    /// reads the database, called from a closure in a longer expression).
    /// With a plain mutex that froze the whole daemon.
    db: parking_lot::ReentrantMutex<Db>,
    pub pki: Pki,
    /// TLS port nodes connect to.
    pub port: u16,
    conns: Mutex<HashMap<String, Conn>>,
    pin: Mutex<Option<Pin>>,
    pub events: broadcast::Sender<event::Kind>,
    next_serial: Mutex<u64>,
    pub vms: Arc<crate::vm::Vms>,
    pub data_dir: std::path::PathBuf,
    /// Port bases of the multicast sessions running now.
    pub multicast: Mutex<std::collections::HashSet<u32>>,
    /// TCP port of the Admin service for teachers' apps (0: off).
    admin_port: std::sync::atomic::AtomicU16,
    /// The agent program handed to nodes (agent_update.rs).
    pub agent_bin: std::path::PathBuf,
}

pub fn log(msg: impl AsRef<str>) {
    eprintln!("{}", msg.as_ref());
}

pub fn ev(kind: event::Kind) -> Event {
    Event { kind: kind as i32 }
}

impl App {
    pub fn new(db: Db, pki: Pki, port: u16, vms: Arc<crate::vm::Vms>, data_dir: std::path::PathBuf) -> App {
        let (events, _) = broadcast::channel(64);
        App {
            db: parking_lot::ReentrantMutex::new(db),
            pki,
            port,
            conns: Mutex::new(HashMap::new()),
            pin: Mutex::new(None),
            events,
            next_serial: Mutex::new(0),
            vms,
            data_dir,
            multicast: Mutex::new(Default::default()),
            admin_port: std::sync::atomic::AtomicU16::new(0),
            agent_bin: crate::agent_update::default_path(),
        }
    }

    pub fn admin_port(&self) -> u16 {
        self.admin_port.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_admin_port(&self, port: u16) {
        self.admin_port.store(port, std::sync::atomic::Ordering::Relaxed)
    }

    pub fn emit(&self, e: event::Kind) {
        let _ = self.events.send(e);
    }

    pub fn db(&self) -> parking_lot::ReentrantMutexGuard<'_, Db> {
        self.db.lock()
    }

    /// Whether the database can be reached within `wait` (the watchdog's
    /// question: false means some thread holds it and doesn't let go).
    pub fn db_reachable(&self, wait: std::time::Duration) -> bool {
        self.db.try_lock_for(wait).is_some()
    }

    pub fn is_online(&self, node_id: &str) -> bool {
        self.conns.lock().expect("conns").contains_key(node_id)
    }

    /// Registers a connection, replacing (and so ending) any older one.
    /// The returned receiver fires when the session should end.
    pub fn connect(
        &self,
        node_id: &str,
        tx: ToAgent,
        local: Option<std::net::SocketAddr>,
    ) -> (u64, oneshot::Receiver<()>) {
        let serial = {
            let mut n = self.next_serial.lock().expect("serial");
            *n += 1;
            *n
        };
        let (kill, killed) = oneshot::channel();
        self.conns.lock().expect("conns").insert(node_id.to_string(), Conn { serial, tx, local, _kill: kill });
        (serial, killed)
    }

    /// The master's own address on a node's connection.
    pub fn local_addr(&self, node_id: &str) -> Option<std::net::SocketAddr> {
        self.conns.lock().expect("conns").get(node_id).and_then(|c| c.local)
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

    /// Ends a node's session so it reconnects (e.g. to learn a new name).
    pub fn kick_quietly(&self, node_id: &str) {
        self.conns.lock().expect("conns").remove(node_id);
    }

    // ------------------------------------------------------------ the PIN

    pub fn start_pin(&self, room: &str, minutes: u32) -> Pin {
        let pin = Pin {
            pin: blankonlabs_proto::pairing::new_pin(),
            room: room.to_string(),
            expires_at: crate::db::now() + i64::from(minutes) * 60,
            added: 0,
            wrong: 0,
        };
        *self.pin.lock().expect("pin") = Some(pin.clone());
        self.emit(event::Kind::Pin);
        pin
    }

    /// The running PIN, if it hasn't expired.
    pub fn current_pin(&self) -> Option<Pin> {
        let mut p = self.pin.lock().expect("pin");
        if p.as_ref().is_some_and(|p| p.expires_at <= crate::db::now()) {
            *p = None;
        }
        p.clone()
    }

    /// A PIN running for `room` adds computers to `new_name` from now on.
    pub fn rename_pin_room(&self, room: &str, new_name: &str) {
        if let Some(p) = self.pin.lock().expect("pin").as_mut().filter(|p| p.room.eq_ignore_ascii_case(room)) {
            p.room = new_name.to_string();
        }
    }

    pub fn stop_pin(&self) {
        if self.pin.lock().expect("pin").take().is_some() {
            log("stopped adding computers");
            self.emit(event::Kind::Pin);
        }
    }

    /// Counts a wrong guess against `pin`; too many end it.
    pub fn wrong_pin(&self, pin: &str) {
        let mut p = self.pin.lock().expect("pin");
        let Some(cur) = p.as_mut().filter(|c| c.pin == pin) else { return };
        cur.wrong += 1;
        if cur.wrong >= MAX_WRONG_PINS {
            log(format!("{} wrong PINs: stopped adding computers", cur.wrong));
            *p = None;
            drop(p);
            self.emit(event::Kind::Pin);
        }
    }

    /// Counts a computer that joined with `pin`.
    pub fn joined_with_pin(&self, pin: &str) {
        if let Some(cur) = self.pin.lock().expect("pin").as_mut().filter(|c| c.pin == pin) {
            cur.added += 1;
        }
        self.emit(event::Kind::Pin);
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
        if let Some(mut job) = next {
            // A multicast session that is over can't be joined: unicast.
            if let Some(blankonlabs_proto::job::Kind::InstallImage(i)) = job.job.kind.as_mut() {
                let over = i
                    .multicast
                    .as_ref()
                    .is_some_and(|m| !self.multicast.lock().expect("multicast").contains(&m.portbase));
                if over {
                    i.multicast = None;
                    self.db().set_job(job.id, &job.job)?;
                }
            }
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
