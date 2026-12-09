//! The main window.
//!
//! The app connects to blankonlabs-masterd's admin socket, loads nodes, the PIN
//! and jobs, and reloads whenever the master says something changed. Rows are
//! updated in place when the set of computers stays the same, so open menus
//! aren't closed by every update.

use crate::fmt;
use crate::rt::{run, spawn};
use adw::prelude::*;
use anyhow::{anyhow, Result};
use gtk::{gio, glib};
use blankonlabs_client::Client;
use blankonlabs_proto::{JobInfo, JobState, NodeInfo, PinInfo, VmInfo};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

#[derive(Default)]
pub struct Data {
    pub nodes: Vec<NodeInfo>,
    /// The running PIN for adding computers.
    pub pin: Option<PinInfo>,
    pub jobs: Vec<JobInfo>,
    pub vms: Vec<VmInfo>,
    /// Newest first.
    pub deploys: Vec<blankonlabs_proto::DeployInfo>,
    pub versions: Vec<blankonlabs_proto::VersionInfo>,
}

impl Data {
    pub fn node(&self, name: &str) -> Option<&NodeInfo> {
        self.nodes.iter().find(|n| n.name == name)
    }
    pub fn room(&self, room: &str) -> Vec<&NodeInfo> {
        self.nodes.iter().filter(|n| n.room == room).collect()
    }
    pub fn rooms(&self) -> Vec<String> {
        let mut r: Vec<String> = self.nodes.iter().map(|n| n.room.clone()).collect();
        r.sort();
        r.dedup();
        r
    }
    /// The newest unfinished job of a node.
    fn active_job(&self, node_id: &str) -> Option<&JobInfo> {
        self.jobs.iter().find(|j| j.node_id == node_id && !j.state().is_done())
    }
}

struct NodeRow {
    row: adw::ActionRow,
    dot: gtk::Box,
    activity: gtk::Label,
    /// "Agent outdated", shown when the computer's blankonlabs-agent isn't the master's.
    agent: gtk::Label,
    /// CPU and memory use over the last five minutes; hidden while the
    /// computer is off or its agent doesn't measure.
    usage: gtk::Box,
    cpu: gtk::ProgressBar,
    mem: gtk::ProgressBar,
    /// Reset, Reboot and Power Off in its menu: greyed out while it is off.
    needs_online: Vec<gio::SimpleAction>,
}

/// A short bar for a percentage: green when low, orange in between, red
/// when high.
fn usage_bar(name: &str) -> (gtk::Box, gtk::ProgressBar) {
    let bar = gtk::ProgressBar::builder().valign(gtk::Align::Center).css_classes(["usage"]).build();
    let b = gtk::Box::builder().spacing(4).build();
    b.append(&gtk::Label::builder().label(name).css_classes(["caption", "dim-label"]).build());
    b.append(&bar);
    (b, bar)
}

fn set_usage(bar: &gtk::ProgressBar, what: &str, percent: u32) {
    let level = match percent {
        0..=59 => "low",
        60..=84 => "mid",
        _ => "high",
    };
    bar.set_fraction(f64::from(percent.min(100)) / 100.0);
    bar.set_css_classes(&["usage", level]);
    if let Some(parent) = bar.parent() {
        parent.set_tooltip_text(Some(&format!("{what}: {percent}% on average over the last 5 minutes")));
    }
}

#[derive(Default)]
struct State {
    client: Option<Client>,
    data: Data,
    /// What the computers page was built from (None: not built yet); it is
    /// rebuilt only when this changes.
    shape: Option<Vec<String>>,
    /// Same for the VMs page.
    vm_shape: Option<String>,
    rows: HashMap<String, NodeRow>,
    groups: HashMap<String, adw::PreferencesGroup>,
    /// Per lab: the menu actions that need at least one computer on.
    room_actions: HashMap<String, Vec<gio::SimpleAction>>,
    /// Room used last time computers were added, offered again.
    pub last_room: String,
}

pub struct Ui {
    pub window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    main: gtk::Stack,
    offline: adw::StatusPage,
    /// On the offline page: runs `blankonlabs-masterd setup` through pkexec.
    setup_button: gtk::Button,
    setting_up: std::cell::Cell<bool>,
    computers: gtk::Box,
    /// "Adding computers to Lab 1 — PIN 482 913", while a PIN runs.
    pin_banner: adw::Banner,
    jobs: gtk::Box,
    vms: gtk::Box,
    add_button: gtk::Button,
    /// Next to the add button: green when the master daemon answers, red
    /// when it doesn't, grey while that isn't known yet.
    daemon_dot: gtk::Box,
    /// A check of the daemon is under way.
    checking: std::cell::Cell<bool>,
    /// Labs / Virtual Machines / Deployments.
    pages: adw::ViewStack,
    state: RefCell<State>,
}

/// `BLANKONLABS_MASTER_DEBUG=1` logs connection events and reloads to stderr.
pub fn debug(msg: impl AsRef<str>) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("BLANKONLABS_MASTER_DEBUG").is_some()) {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        eprintln!("[{}.{:03}] {}", t.as_secs() % 100_000, t.subsec_millis(), msg.as_ref());
    }
}

pub fn build(app: &adw::Application) -> Rc<Ui> {
    let stack = adw::ViewStack::new();

    let computers = gtk::Box::new(gtk::Orientation::Vertical, 24);
    let pin_banner = adw::Banner::builder().button_label("_Show PIN").action_name("win.add-computer").build();
    let computers_view = gtk::Box::new(gtk::Orientation::Vertical, 0);
    computers_view.append(&pin_banner);
    let scroller = page(&computers);
    scroller.set_vexpand(true);
    computers_view.append(&scroller);
    stack.add_titled_with_icon(&computers_view, Some("computers"), "Labs", "computer-symbolic");
    let jobs = gtk::Box::new(gtk::Orientation::Vertical, 24);
    let vms = gtk::Box::new(gtk::Orientation::Vertical, 24);
    stack.add_titled_with_icon(&page(&vms), Some("vms"), "Virtual Machines", "applications-system-symbolic");
    stack.add_titled_with_icon(&page(&jobs), Some("jobs"), "Deployments", "view-list-symbolic");

    let switcher = adw::ViewSwitcher::builder().stack(&stack).policy(adw::ViewSwitcherPolicy::Wide).build();
    let header = adw::HeaderBar::builder().title_widget(&switcher).build();
    let add_button = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text("Add Computers")
        .action_name("win.add-computer")
        .build();
    header.pack_start(&add_button);
    let daemon_dot = gtk::Box::builder()
        .valign(gtk::Align::Center)
        .css_classes(["status-dot"])
        .tooltip_text("Master daemon: connecting…")
        .build();
    header.pack_start(&daemon_dot);
    // The + button adds what the page shows.
    stack.connect_visible_child_name_notify(glib::clone!(
        #[weak]
        add_button,
        move |st| {
            let (action, tip) = match st.visible_child_name().as_deref() {
                Some("vms") => ("win.vm-new", "New Virtual Machine"),
                _ => ("win.add-computer", "Add Computers"),
            };
            add_button.set_action_name(Some(action));
            add_button.set_tooltip_text(Some(tip));
        }
    ));
    let menu = gio::Menu::new();
    menu.append(Some("_Refresh"), Some("win.refresh"));
    menu.append(Some("_About BlankOn Labs"), Some("app.about"));
    header.pack_end(
        &gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .primary(true)
            .tooltip_text("Main Menu")
            .build(),
    );

    let connecting = adw::StatusPage::builder()
        .title("Connecting to the Master…")
        .child(&adw::Spinner::builder().width_request(32).height_request(32).build())
        .build();
    let offline = adw::StatusPage::builder()
        .icon_name("network-offline-symbolic")
        .title("Can’t Reach the Master")
        .build();
    let setup_button = gtk::Button::builder()
        .label("Set Up")
        .halign(gtk::Align::Center)
        .visible(false)
        .css_classes(["pill", "suggested-action"])
        .build();
    offline.set_child(Some(&setup_button));

    let main = gtk::Stack::new();
    main.add_named(&connecting, Some("connecting"));
    main.add_named(&offline, Some("offline"));
    main.add_named(&stack, Some("ready"));
    main.set_visible_child_name("connecting");
    // The page switcher only makes sense once connected.
    switcher.set_visible(false);
    main.connect_visible_child_name_notify(glib::clone!(
        #[weak]
        switcher,
        move |m| switcher.set_visible(m.visible_child_name().as_deref() == Some("ready"))
    ));

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&main));
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&toolbar));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("BlankOn Labs")
        .default_width(920)
        .default_height(720)
        .width_request(360)
        .height_request(400)
        .content(&toasts)
        .build();

    // Narrow windows: tab icons above their labels.
    let narrow = adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 520sp").expect("valid condition"));
    narrow.add_setter(&switcher, "policy", Some(&adw::ViewSwitcherPolicy::Narrow.to_value()));
    window.add_breakpoint(narrow);

    let ui = Rc::new(Ui {
        window,
        toasts,
        main,
        offline,
        setup_button,
        setting_up: std::cell::Cell::new(false),
        computers,
        pin_banner,
        jobs,
        vms,
        add_button,
        daemon_dot,
        checking: std::cell::Cell::new(false),
        pages: stack.clone(),
        state: RefCell::new(State::default()),
    });
    crate::actions::install(&ui);
    crate::vms::install(&ui);
    crate::deploy::install(&ui);
    ui.setup_button.connect_clicked(glib::clone!(
        #[weak]
        ui,
        move |_| run_setup(ui)
    ));
    connect_loop(ui.clone());
    // The dot: ask the daemon something small every few seconds. A daemon
    // that is running but stuck keeps the connection open and never answers,
    // so the answer has a time limit.
    let weak = Rc::downgrade(&ui);
    glib::timeout_add_seconds_local(3, move || match weak.upgrade() {
        Some(ui) => {
            check_daemon(ui);
            glib::ControlFlow::Continue
        }
        None => glib::ControlFlow::Break,
    });
    // Keeps "last seen 5 min ago" current.
    let weak = Rc::downgrade(&ui);
    glib::timeout_add_seconds_local(20, move || match weak.upgrade() {
        Some(ui) => {
            ui.render();
            glib::ControlFlow::Continue
        }
        None => glib::ControlFlow::Break,
    });
    ui
}

/// A scrollable, width-limited page whose content is `inner`.
fn page(inner: &gtk::Box) -> gtk::ScrolledWindow {
    inner.set_margin_top(24);
    inner.set_margin_bottom(24);
    inner.set_margin_start(12);
    inner.set_margin_end(12);
    let clamp = adw::Clamp::builder().maximum_size(860).child(inner).build();
    gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).child(&clamp).build()
}

fn clear(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

// ------------------------------------------------------------- connection

enum Problem {
    NoAccess,
    NotRunning,
    Other,
}

/// Matched on error kinds and codes: messages are translated.
fn problem(e: &anyhow::Error) -> Problem {
    use std::io::ErrorKind;
    for c in e.chain() {
        if let Some(st) = c.downcast_ref::<tonic::Status>() {
            if st.code() == tonic::Code::PermissionDenied {
                return Problem::NoAccess;
            }
        }
        if let Some(io) = c.downcast_ref::<std::io::Error>() {
            match io.kind() {
                ErrorKind::PermissionDenied => return Problem::NoAccess,
                ErrorKind::NotFound | ErrorKind::ConnectionRefused => return Problem::NotRunning,
                _ => {}
            }
        }
    }
    Problem::Other
}

/// pkexec and blankonlabs-masterd, if both are installed.
fn setup_command() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let pkexec = ["/usr/bin/pkexec", "/bin/pkexec"].iter().map(std::path::PathBuf::from).find(|p| p.exists())?;
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        candidates.push(dir.join("../sbin/blankonlabs-masterd"));
        candidates.push(dir.join("blankonlabs-masterd"));
    }
    candidates.push("/usr/local/sbin/blankonlabs-masterd".into());
    candidates.push("/usr/sbin/blankonlabs-masterd".into());
    let masterd = candidates.into_iter().find(|p| p.exists())?;
    Some((pkexec, masterd.canonicalize().ok()?))
}

/// Runs `blankonlabs-masterd setup --user <me>` as root, asking for a password.
fn run_setup(ui: Rc<Ui>) {
    let Some((pkexec, masterd)) = setup_command() else { return };
    let user = glib::user_name().to_string_lossy().into_owned();
    ui.setting_up.set(true);
    ui.setup_button.set_sensitive(false);
    ui.setup_button.set_label("Setting Up");
    glib::spawn_future_local(async move {
        let args = [pkexec.as_os_str(), masterd.as_os_str(), "setup".as_ref(), "--user".as_ref(), user.as_ref()];
        let result = gio::Subprocess::newv(&args, gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_MERGE);
        let outcome = match result {
            Ok(p) => match p.communicate_utf8_future(None).await {
                Ok((out, _)) => {
                    let out = out.map(|o| o.to_string()).unwrap_or_default();
                    debug(format!("setup: {out}"));
                    match p.exit_status() {
                        0 => Ok(()),
                        // pkexec: dialog dismissed, or not authorized.
                        126 | 127 => Err("no administrator password was given".to_string()),
                        _ => Err(out.lines().last().unwrap_or("failed").to_string()),
                    }
                }
                Err(e) => Err(e.to_string()),
            },
            Err(e) => Err(e.to_string()),
        };
        ui.setting_up.set(false);
        ui.setup_button.set_sensitive(true);
        match outcome {
            Ok(()) => {
                ui.toast("BlankOn Labs is set up");
                ui.main.set_visible_child_name("connecting");
            }
            Err(e) => ui.toast(format!("Not set up: {e}")),
        }
    });
}

/// The master daemon as the dot shows it.
enum Daemon {
    Ok,
    Problem(String),
}

fn check_daemon(ui: Rc<Ui>) {
    if ui.checking.replace(true) {
        return; // the last question is still out: its time limit decides
    }
    glib::spawn_future_local(async move {
        let client = ui.state.borrow().client.clone();
        let state = match client {
            // Not connected: the page says why; the connect loop retries.
            None => Daemon::Problem("not reachable".into()),
            Some(c) => {
                let asked = run(async move {
                    match tokio::time::timeout(Duration::from_secs(4), c.pin()).await {
                        Ok(r) => r.map(|_| true),
                        Err(_) => Ok(false),
                    }
                })
                .await;
                match asked {
                    Ok(true) => Daemon::Ok,
                    Ok(false) => Daemon::Problem("running, but not answering (it restarts itself when stuck)".into()),
                    Err(e) => Daemon::Problem(format!("{e:#}")),
                }
            }
        };
        ui.set_daemon(&state);
        ui.checking.set(false);
    });
}

fn connect_loop(ui: Rc<Ui>) {
    glib::spawn_future_local(async move {
        loop {
            let socket = blankonlabs_client::default_socket();
            let shown = socket.display().to_string();
            match run(async move { Client::connect(socket).await }).await {
                Ok(client) => {
                    ui.state.borrow_mut().client = Some(client.clone());
                    let lost = session(&ui, client).await;
                    ui.state.borrow_mut().client = None;
                    ui.show_offline(&lost, &shown);
                }
                Err(e) => ui.show_offline(&e, &shown),
            }
            glib::timeout_future_seconds(3).await;
        }
    });
}

/// Loads everything and follows changes until the connection breaks.
async fn session(ui: &Rc<Ui>, client: Client) -> anyhow::Error {
    let (tx, rx) = async_channel::unbounded::<Result<()>>();
    let task = spawn(async move {
        let end = match client.watch().await {
            Ok(mut stream) => loop {
                match stream.message().await {
                    Ok(Some(_)) => {
                        if tx.send(Ok(())).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => break anyhow!("the master closed the connection"),
                    Err(e) => break anyhow!("{}", e.message()),
                }
            },
            Err(e) => e,
        };
        let _ = tx.send(Err(end)).await;
    });

    let err = loop {
        if let Err(e) = ui.reload().await {
            break e;
        }
        ui.main.set_visible_child_name("ready");
        // Wait for a change, then let a burst of them settle.
        match rx.recv().await {
            Ok(Ok(())) => debug("change from the master"),
            Ok(Err(e)) => break e,
            Err(_) => break anyhow!("lost the master"),
        }
        glib::timeout_future(Duration::from_millis(150)).await;
        while let Ok(m) = rx.try_recv() {
            if let Err(e) = m {
                task.abort();
                return e;
            }
        }
    };
    task.abort();
    err
}

impl Ui {
    fn set_daemon(&self, state: &Daemon) {
        let (classes, tip): (&[&str], String) = match state {
            Daemon::Ok => (&["status-dot", "online"], "Master daemon: running".into()),
            Daemon::Problem(why) => (&["status-dot", "problem"], format!("Master daemon: {why}")),
        };
        self.daemon_dot.set_css_classes(classes);
        self.daemon_dot.set_tooltip_text(Some(&tip));
    }

    /// Shows a page: "computers", "vms" or "jobs".
    pub fn show_page(&self, name: &str) {
        self.pages.set_visible_child_name(name);
    }

    pub fn client(&self) -> Result<Client> {
        self.state.borrow().client.clone().ok_or_else(|| anyhow!("not connected to the master"))
    }

    pub fn data<R>(&self, f: impl FnOnce(&Data) -> R) -> R {
        f(&self.state.borrow().data)
    }

    pub fn last_room(&self) -> String {
        self.state.borrow().last_room.clone()
    }

    pub fn set_last_room(&self, room: &str) {
        self.state.borrow_mut().last_room = room.to_string();
    }

    pub fn toast(&self, text: impl AsRef<str>) {
        let t = adw::Toast::builder().title(text.as_ref()).use_markup(false).timeout(4).build();
        self.toasts.add_toast(t);
    }

    pub fn error(&self, what: &str, e: &anyhow::Error) {
        self.toast(format!("{what}: {e:#}"));
    }

    pub async fn reload(&self) -> Result<()> {
        let c = self.client()?;
        let (nodes, pin, jobs, vms, deploys, versions) = run(async move {
            // A master without VM support (or an older one) still works.
            let vms = c.vms().await.unwrap_or_default();
            let deploys = c.deploys().await.unwrap_or_default();
            let versions = c.versions().await.unwrap_or_default();
            Ok((c.nodes().await?, c.pin().await?, c.jobs().await?, vms, deploys, versions))
        })
        .await?;
        debug(format!("reloaded: {} nodes, {} jobs, {} VMs, pin {}", nodes.len(), jobs.len(), vms.len(), pin.is_some()));
        crate::deploy::set_names(&versions, &vms);
        self.state.borrow_mut().data = Data { nodes, pin, jobs, vms, deploys, versions };
        self.render();
        Ok(())
    }

    fn show_offline(&self, e: &anyhow::Error, socket: &str) {
        self.main.set_visible_child_name("offline");
        self.add_button.set_sensitive(false);
        if self.setting_up.get() {
            return;
        }
        let setup = setup_command().is_some();
        let (title, hint, button) = match problem(e) {
            Problem::NoAccess if setup => (
                "Allow Your Account?",
                "Your account can’t manage the labs yet. Allowing it needs an administrator password.".to_string(),
                Some("Allow My Account"),
            ),
            Problem::NotRunning if setup => (
                "Set Up BlankOn Labs?",
                "This computer isn’t a lab master yet, or the master isn’t running. Setting it up needs an administrator password.".to_string(),
                Some("Set Up"),
            ),
            Problem::NoAccess | Problem::NotRunning => (
                "Can’t Reach the Master",
                "Set up the master and allow your account with\n<tt>sudo blankonlabs-masterd setup --user $USER</tt>".to_string(),
                None,
            ),
            Problem::Other => ("Can’t Reach the Master", glib::markup_escape_text(&format!("{e:#}")).to_string(), None),
        };
        self.offline.set_title(title);
        self.offline.set_description(Some(&format!(
            "{hint}\n\n<small>{}</small>\nTrying again every few seconds.",
            glib::markup_escape_text(socket)
        )));
        self.setup_button.set_visible(button.is_some());
        if let Some(label) = button {
            self.setup_button.set_label(label);
        }
    }

    pub fn render(&self) {
        if self.state.borrow().client.is_none() {
            return;
        }
        self.add_button.set_sensitive(true);
        self.render_computers();
        self.render_jobs();
        self.render_vms();
    }

    // ------------------------------------------------------ computers page

    fn render_computers(&self) {
        let shape: Vec<String> =
            self.state.borrow().data.nodes.iter().map(|n| format!("{}:{}", n.room, n.name)).collect();
        match &self.state.borrow().data.pin {
            Some(p) => {
                self.pin_banner.set_title(&format!(
                    "Adding computers to {} — PIN {}",
                    glib::markup_escape_text(&p.room),
                    fmt::pin(&p.pin)
                ));
                self.pin_banner.set_revealed(true);
            }
            None => self.pin_banner.set_revealed(false),
        }
        if self.state.borrow().shape.as_ref() != Some(&shape) {
            self.rebuild_computers();
            self.state.borrow_mut().shape = Some(shape);
        }
        self.update_rows();
    }

    fn rebuild_computers(&self) {
        debug("rebuilding the computers page");
        clear(&self.computers);
        let mut st = self.state.borrow_mut();
        st.rows.clear();
        st.groups.clear();
        st.room_actions.clear();

        if st.data.nodes.is_empty() {
            let add = gtk::Button::builder()
                .label("Add Computers")
                .action_name("win.add-computer")
                .halign(gtk::Align::Center)
                .css_classes(["pill", "suggested-action"])
                .build();
            self.computers.append(
                &adw::StatusPage::builder()
                    .icon_name("computer-symbolic")
                    .title("No Computers Yet")
                    .description("Lab computers you add show up here, grouped by room.")
                    .child(&add)
                    .vexpand(true)
                    .build(),
            );
            return;
        }

        for room in st.data.rooms() {
            let group = adw::PreferencesGroup::builder().title(&room).build();
            let suffix = gtk::Box::builder().spacing(6).build();
            suffix.append(
                &gtk::Button::builder()
                    .icon_name("list-add-symbolic")
                    .tooltip_text(format!("Add a computer to {room}"))
                    .valign(gtk::Align::Center)
                    .css_classes(["flat"])
                    .action_name("win.room-add-computer")
                    .action_target(&room.to_variant())
                    .build(),
            );
            let (menu, needs_online) = room_menu(&room);
            suffix.append(&menu);
            st.room_actions.insert(room.clone(), needs_online);
            group.set_header_suffix(Some(&suffix));
            let names: Vec<String> = st.data.room(&room).iter().map(|n| n.name.clone()).collect();
            for name in names {
                let (row, widgets) = node_row(&name);
                group.add(&row);
                st.rows.insert(name, widgets);
            }
            self.computers.append(&group);
            st.groups.insert(room, group);
        }
    }

    /// Updates texts and states without rebuilding.
    fn update_rows(&self) {
        let st = self.state.borrow();
        for n in &st.data.nodes {
            let Some(w) = st.rows.get(&n.name) else { continue };
            w.row.set_subtitle(&fmt::node_subtitle(n));
            w.row.set_tooltip_text(Some(&fmt::node_details(n)));
            w.dot.set_css_classes(if n.online { &["status-dot", "online"] } else { &["status-dot"] });
            w.dot.set_tooltip_text(Some(if n.online { "Online" } else { "Offline" }));
            for a in &w.needs_online {
                a.set_enabled(n.online);
            }
            let tip = match n.agent() {
                blankonlabs_proto::AgentStatus::Outdated => Some("Its blankonlabs-agent differs from this master’s. It is updated when the computer connects."),
                blankonlabs_proto::AgentStatus::TooOld => Some(
                    "Its blankonlabs-agent is too old to update itself. Install the blankonlabs-agent package on it once (make deb, then dpkg -i on the computer).",
                ),
                _ => None,
            };
            w.agent.set_visible(tip.is_some());
            w.agent.set_tooltip_text(tip);
            let f = n.facts.clone().unwrap_or_default();
            w.usage.set_visible(n.online && f.usage);
            set_usage(&w.cpu, "Processor", f.cpu_percent);
            set_usage(&w.mem, "Memory", f.mem_percent);
            match st.data.active_job(&n.id) {
                Some(j) => {
                    let mut text = fmt::job_activity(j.job.as_ref(), j.state());
                    if j.state() == JobState::Running && j.percent > 0 && j.percent < 100 {
                        text += &format!(" {}%", j.percent);
                    }
                    w.activity.set_label(&text);
                    w.activity.set_visible(true);
                }
                None => w.activity.set_visible(false),
            }
        }
        for (room, group) in &st.groups {
            let nodes = st.data.room(room);
            let online = nodes.iter().filter(|n| n.online).count();
            for a in st.room_actions.get(room).into_iter().flatten() {
                a.set_enabled(online > 0);
            }
            let in_use = nodes.iter().filter(|n| n.online && n.facts.as_ref().is_some_and(|f| !f.users.is_empty())).count();
            let mut d = format!("{online} of {} online", nodes.len());
            if in_use > 0 {
                d += &format!(" · {in_use} in use");
            }
            // The image most of the room runs.
            let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
            for n in &nodes {
                if let Some(img) = n.facts.as_ref().map(|f| f.system_image.as_str()).filter(|s| !s.is_empty()) {
                    *counts.entry(img).or_default() += 1;
                }
            }
            if let Some((img, k)) = counts.iter().max_by_key(|(_, k)| **k) {
                let img = crate::deploy::image_label(img);
                d += &if *k == nodes.len() { format!(" · runs {img}") } else { format!(" · {k} run {img}") };
            }
            group.set_description(Some(&d));
        }
    }

    // ------------------------------------------------------------ VMs page

    fn render_vms(&self) {
        let shape = {
            let st = self.state.borrow();
            crate::vms::shape(&st.data.vms, &st.data.deploys, &st.data.versions)
        };
        if self.state.borrow().vm_shape.as_ref() != Some(&shape) {
            let st = self.state.borrow();
            crate::vms::render(&self.vms, &st.data.vms, &st.data.deploys, &st.data.versions);
            drop(st);
            self.state.borrow_mut().vm_shape = Some(shape);
        }
        crate::vms::update_deploys(&self.state.borrow().data.deploys);
        crate::vms::update_versions(&self.state.borrow().data.versions);
    }

    // ----------------------------------------------------------- jobs page

    fn render_jobs(&self) {
        clear(&self.jobs);
        let st = self.state.borrow();
        if st.data.jobs.is_empty() && st.data.deploys.is_empty() {
            self.jobs.append(
                &adw::StatusPage::builder()
                    .icon_name("view-list-symbolic")
                    .title("Nothing Yet")
                    .description("Deploys, resets, reboots and other actions you send to computers show up here.")
                    .vexpand(true)
                    .build(),
            );
            return;
        }
        // Deploys, newest first: what is going on (with Stop), then the rest.
        if !st.data.deploys.is_empty() {
            let group = adw::PreferencesGroup::builder()
                .title("Deployments")
                .description("A snapshot sent to rooms. One that is still going on can be stopped.")
                .build();
            for d in st.data.deploys.iter().take(20) {
                let active = crate::deploy::is_active(d);
                let row = adw::ActionRow::builder()
                    .title(format!("{}: {}", crate::deploy::state_title(d), crate::deploy::image_label(&d.image)))
                    .subtitle(crate::deploy::summary(d))
                    .subtitle_lines(3)
                    .activatable(true)
                    .action_name("win.deploy-show")
                    .action_target(&d.id.to_string().to_variant())
                    .use_markup(false)
                    .build();
                let icon: gtk::Widget = match d.state() {
                    _ if active => adw::Spinner::new().upcast(),
                    blankonlabs_proto::DeployState::Done => {
                        gtk::Image::builder().icon_name("object-select-symbolic").css_classes(["success"]).build().upcast()
                    }
                    _ => gtk::Image::builder().icon_name("dialog-error-symbolic").css_classes(["error"]).build().upcast(),
                };
                row.add_prefix(&icon);
                if active {
                    row.add_suffix(
                        &gtk::ProgressBar::builder()
                            .fraction(f64::from(d.percent.min(100)) / 100.0)
                            .valign(gtk::Align::Center)
                            .width_request(120)
                            .build(),
                    );
                    row.add_suffix(
                        &gtk::Button::builder()
                            .label("Stop")
                            .tooltip_text("Stop this deploy")
                            .valign(gtk::Align::Center)
                            .css_classes(["destructive-action"])
                            .action_name("win.deploy-stop")
                            .action_target(&d.id.to_string().to_variant())
                            .build(),
                    );
                }
                row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                group.add(&row);
            }
            self.jobs.append(&group);
        }
        if st.data.jobs.is_empty() {
            return;
        }
        let group = adw::PreferencesGroup::builder()
            .title("Recent Jobs")
            .description("Jobs for an offline computer wait until it comes back.")
            .build();
        for j in st.data.jobs.iter().take(150) {
            let state = j.state();
            let mut subtitle = format!("{} · {}", fmt::state_title(state), fmt::ago(j.updated_at));
            if !j.message.is_empty() {
                subtitle += &format!(" · {}", j.message);
            }
            let row = adw::ActionRow::builder()
                .title(format!("{} — {}", j.node_name, fmt::job_title(j.job.as_ref())))
                .subtitle(subtitle)
                .subtitle_lines(2)
                .use_markup(false)
                .build();
            row.add_prefix(&state_icon(state));
            // Image installs report how far they are.
            if state == JobState::Running && j.percent > 0 {
                let bar = gtk::ProgressBar::builder()
                    .fraction(f64::from(j.percent.min(100)) / 100.0)
                    .valign(gtk::Align::Center)
                    .width_request(120)
                    .build();
                row.add_suffix(&gtk::Label::builder().label(format!("{}%", j.percent)).css_classes(["dim-label", "numeric"]).build());
                row.add_suffix(&bar);
            }
            group.add(&row);
        }
        self.jobs.append(&group);
    }
}

pub fn state_icon(state: JobState) -> gtk::Widget {
    let (icon, class, tip) = match state {
        JobState::Running | JobState::Dispatched => {
            let s = adw::Spinner::new();
            s.set_tooltip_text(Some(fmt::state_title(state)));
            return s.upcast();
        }
        JobState::Queued => ("alarm-symbolic", "dim-label", "Waiting for the computer"),
        JobState::Succeeded => ("object-select-symbolic", "success", "Done"),
        JobState::Failed => ("dialog-error-symbolic", "error", "Failed"),
        JobState::Unspecified => ("dialog-question-symbolic", "dim-label", "Unknown"),
    };
    gtk::Image::builder().icon_name(icon).css_classes([class]).tooltip_text(tip).build().upcast()
}

/// Menu actions of one row (or one lab) that only make sense while a
/// computer is on. They live in a group of their own on the menu button
/// ("own.<name>"), so each row can grey out its items by itself; chosen, they
/// pass on to the window's action `win.<prefix><name>` with `target`.
fn own_actions(button: &gtk::MenuButton, prefix: &str, names: &[&str], target: &str) -> Vec<gio::SimpleAction> {
    let group = gio::SimpleActionGroup::new();
    let mut actions = Vec::new();
    for name in names {
        let a = gio::SimpleAction::new(name, None);
        let (weak, win_action, target) = (button.downgrade(), format!("win.{prefix}{name}"), target.to_variant());
        a.connect_activate(move |_, _| {
            if let Some(b) = weak.upgrade() {
                let _ = b.activate_action(&win_action, Some(&target));
            }
        });
        a.set_enabled(false);
        group.add_action(&a);
        actions.push(a);
    }
    button.insert_action_group("own", Some(&group));
    actions
}

fn own_item(label: &str, name: &str) -> gio::MenuItem {
    gio::MenuItem::new(Some(label), Some(&format!("own.{name}")))
}

fn item(label: &str, action: &str, target: &str) -> gio::MenuItem {
    let i = gio::MenuItem::new(Some(label), None);
    i.set_action_and_target_value(Some(action), Some(&target.to_variant()));
    i
}

fn room_menu(room: &str) -> (gtk::MenuButton, Vec<gio::SimpleAction>) {
    let menu = gio::Menu::new();
    let name = gio::Menu::new();
    name.append_item(&own_item("Re_name Lab…", "rename"));
    menu.append_section(None, &name);
    let main = gio::Menu::new();
    main.append_item(&own_item("_Reset All…", "reset"));
    main.append_item(&own_item("Re_boot All…", "reboot"));
    main.append_item(&own_item("_Power Off All…", "poweroff"));
    menu.append_section(None, &main);
    let back = gio::Menu::new();
    back.append_item(&own_item("_Go Back to the Previous System…", "go-back"));
    menu.append_section(None, &back);
    let button = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .menu_model(&menu)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .tooltip_text(format!("Actions for all computers in {room}"))
        .build();
    let actions = own_actions(&button, "room-", &["rename", "reset", "reboot", "poweroff", "go-back"], room);
    (button, actions)
}

fn node_row(name: &str) -> (adw::ActionRow, NodeRow) {
    let row = adw::ActionRow::builder().title(name).use_markup(false).build();
    let dot = gtk::Box::builder().valign(gtk::Align::Center).css_classes(["status-dot"]).build();
    row.add_prefix(&dot);
    let activity = gtk::Label::builder().css_classes(["activity"]).visible(false).build();
    row.add_suffix(&activity);
    let agent = gtk::Label::builder().label("Agent outdated").valign(gtk::Align::Center).css_classes(["tag-warning"]).visible(false).build();
    row.add_suffix(&agent);
    let usage = gtk::Box::builder().spacing(10).valign(gtk::Align::Center).visible(false).build();
    let (cpu_box, cpu) = usage_bar("CPU");
    let (mem_box, mem) = usage_bar("RAM");
    usage.append(&cpu_box);
    usage.append(&mem_box);
    row.add_suffix(&usage);

    let menu = gio::Menu::new();
    let main = gio::Menu::new();
    main.append_item(&item("_Edit…", "win.node-edit", name));
    main.append_item(&own_item("_Reset…", "reset"));
    main.append_item(&own_item("Re_boot", "reboot"));
    main.append_item(&own_item("_Power Off…", "poweroff"));
    menu.append_section(None, &main);
    let danger = gio::Menu::new();
    danger.append_item(&item("Re_move…", "win.node-remove", name));
    menu.append_section(None, &danger);
    let button = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .menu_model(&menu)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .tooltip_text(format!("Actions for {name}"))
        .build();
    let needs_online = own_actions(&button, "node-", &["reset", "reboot", "poweroff"], name);
    row.add_suffix(&button);
    (row.clone(), NodeRow { row, dot, activity, agent, usage, cpu, mem, needs_online })
}
