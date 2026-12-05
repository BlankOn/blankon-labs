//! Window actions and the dialogs behind them.

use crate::fmt;
use crate::rt::run;
use crate::ui::Ui;
use adw::prelude::*;
use gtk::{gio, glib};
use labclient::Target;
use labproto::{Job, JobState, NodeInfo};
use std::rc::Rc;

pub fn install(ui: &Rc<Ui>) {
    plain(ui, "add-computer", add_computer);
    plain(ui, "refresh", |ui| {
        glib::spawn_future_local(async move {
            if let Err(e) = ui.reload().await {
                ui.error("Couldn’t refresh", &e);
            }
        });
    });
    with_name(ui, "approve", approve);
    with_name(ui, "reject", reject);
    with_name(ui, "node-reset", |ui, n| reset(ui, Scope::Node(n)));
    with_name(ui, "node-reboot", |ui, n| power(ui, Scope::Node(n), Power::Reboot));
    with_name(ui, "node-poweroff", |ui, n| power(ui, Scope::Node(n), Power::Off));
    with_name(ui, "node-remove", remove);
    with_name(ui, "room-reset", |ui, r| reset(ui, Scope::Room(r)));
    with_name(ui, "room-reboot", |ui, r| power(ui, Scope::Room(r), Power::Reboot));
    with_name(ui, "room-poweroff", |ui, r| power(ui, Scope::Room(r), Power::Off));
}

fn plain(ui: &Rc<Ui>, name: &str, f: fn(Rc<Ui>)) {
    let a = gio::SimpleAction::new(name, None);
    let ui2 = ui.clone();
    a.connect_activate(move |_, _| f(ui2.clone()));
    ui.window.add_action(&a);
}

fn with_name(ui: &Rc<Ui>, name: &str, f: fn(Rc<Ui>, String)) {
    let a = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
    let ui2 = ui.clone();
    a.connect_activate(move |_, p| {
        if let Some(s) = p.and_then(|p| p.get::<String>()) {
            f(ui2.clone(), s);
        }
    });
    ui.window.add_action(&a);
}

/// An alert with Cancel and one other response; `then` runs if it's chosen.
fn confirm(
    ui: &Rc<Ui>,
    heading: &str,
    body: &str,
    (id, label): (&str, &str),
    destructive: bool,
    extra: Option<&gtk::Widget>,
    then: impl Fn() + 'static,
) -> adw::AlertDialog {
    let d = adw::AlertDialog::builder().heading(heading).body(body).build();
    d.add_response("cancel", "_Cancel");
    d.add_response(id, label);
    d.set_response_appearance(
        id,
        if destructive { adw::ResponseAppearance::Destructive } else { adw::ResponseAppearance::Suggested },
    );
    d.set_default_response(Some(if destructive { "cancel" } else { id }));
    d.set_close_response("cancel");
    if let Some(w) = extra {
        d.set_extra_child(Some(w));
    }
    let id = id.to_string();
    d.connect_response(None, move |_, r| {
        if r == id {
            then();
        }
    });
    d.present(Some(&ui.window));
    d
}

// ------------------------------------------------------------ enrollment

fn approve(ui: Rc<Ui>, code: String) {
    let Some((e, taken, rooms)) = ui.data(|d| {
        let e = d.enrollments.iter().find(|e| e.code == code)?.clone();
        Some((e, d.nodes.iter().map(|n| n.name.clone()).collect::<Vec<_>>(), d.rooms()))
    }) else {
        return;
    };
    let f = e.facts.clone().unwrap_or_default();
    let name = adw::EntryRow::builder().title("Name").text(fmt::suggest_name(&f.hostname, &taken)).build();
    let room_text = match ui.last_room() {
        r if !r.is_empty() => r,
        _ => rooms.first().cloned().unwrap_or_else(|| "Lab 1".into()),
    };
    let room = adw::EntryRow::builder().title("Room").text(room_text).build();
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    list.append(&name);
    list.append(&room);

    let host = if f.hostname.is_empty() { "A computer".to_string() } else { format!("“{}”", f.hostname) };
    let body = format!(
        "{host} wants to join. Approve it only if its screen shows the code {code}.\n\nOnce approved, it can be reset and switched off from here."
    );
    let (name2, room2, ui2, code2) = (name.clone(), room.clone(), ui.clone(), code.clone());
    let d = confirm(&ui, &format!("Approve {code}?"), &body, ("approve", "_Approve"), false, Some(list.upcast_ref()), move || {
        let (n, r) = (name2.text().trim().to_string(), room2.text().trim().to_string());
        let (ui, code) = (ui2.clone(), code2.clone());
        ui.set_last_room(&r);
        glib::spawn_future_local(async move {
            let c = match ui.client() {
                Ok(c) => c,
                Err(e) => return ui.error("Couldn’t approve", &e),
            };
            let (n2, r2) = (n.clone(), r.clone());
            crate::ui::debug("approving");
            match run(async move { c.approve(&code, &n2, &r2).await }).await {
                Ok(node) => ui.toast(format!("{} added to {}", node.name, node.room)),
                Err(e) => ui.error("Couldn’t approve", &e),
            }
        });
    });
    // Both fields are needed.
    let check = {
        let (d, name, room) = (d.clone(), name.clone(), room.clone());
        move || d.set_response_enabled("approve", !name.text().trim().is_empty() && !room.text().trim().is_empty())
    };
    let c1 = check.clone();
    name.connect_changed(move |_| c1());
    room.connect_changed(move |_| check());
    name.grab_focus();
}

fn reject(ui: Rc<Ui>, code: String) {
    let ui2 = ui.clone();
    confirm(
        &ui,
        &format!("Reject {code}?"),
        "The computer won’t be added. It can ask again later.",
        ("reject", "_Reject"),
        true,
        None,
        move || {
            let (ui, code) = (ui2.clone(), code.clone());
            glib::spawn_future_local(async move {
                let Ok(c) = ui.client() else { return };
                if let Err(e) = run(async move { c.reject(&code).await }).await {
                    ui.error("Couldn’t reject", &e);
                }
            });
        },
    );
}

fn add_computer(ui: Rc<Ui>) {
    glib::spawn_future_local(async move {
        let c = match ui.client() {
            Ok(c) => c,
            Err(e) => return ui.error("Couldn’t create a token", &e),
        };
        let token = match run(async move { c.create_token(24).await }).await {
            Ok(t) => t,
            Err(e) => return ui.error("Couldn’t create a token", &e),
        };
        add_computer_dialog(&ui, token);
    });
}

fn add_computer_dialog(ui: &Rc<Ui>, token: labproto::Token) {
    // Prefer an address other PCs can reach.
    let master = token
        .master_addresses
        .iter()
        .find(|a| !matches!(a.as_str(), "localhost" | "127.0.0.1" | "::1"))
        .or(token.master_addresses.first())
        .cloned()
        .unwrap_or_else(|| "<master address>".into());
    let master = match token.master_port {
        0 => master,
        p if p == u32::from(labproto::MASTER_PORT) => master,
        p if master.contains(':') => format!("[{master}]:{p}"),
        p => format!("{master}:{p}"),
    };
    let command = format!("sudo labagent enroll --master {master} --token {} --ca lab-ca.pem", token.token);

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .build();
    content.append(
        &gtk::Label::builder()
            .label("The computer needs Debian with labagent, adopted into the lab layout. Then:")
            .wrap(true)
            .xalign(0.0)
            .build(),
    );

    let step1 = adw::PreferencesGroup::builder()
        .title("1. Copy the Lab Certificate to It")
        .description("For example with a USB stick, into the folder you run the command from.")
        .build();
    let save = gtk::Button::builder().label("Save…").valign(gtk::Align::Center).build();
    let cert_row = adw::ActionRow::builder().title("lab-ca.pem").use_markup(false).build();
    cert_row.add_prefix(&gtk::Image::from_icon_name("application-certificate-symbolic"));
    cert_row.add_suffix(&save);
    step1.add(&cert_row);
    content.append(&step1);

    let step2 = adw::PreferencesGroup::builder().title("2. Run This on the Computer").build();
    let copy = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text("Copy")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    step2.set_header_suffix(Some(&copy));
    let cmd = gtk::Label::builder()
        .label(&command)
        .selectable(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .css_classes(["monospace", "command"])
        .build();
    step2.add(&cmd);
    content.append(&step2);

    let step3 = adw::PreferencesGroup::builder()
        .title("3. Approve It Here")
        .description(
            "It shows a code and appears under Waiting for Approval. Check the codes match, then approve. \
             The token works for 24 hours, for any number of computers.",
        )
        .build();
    content.append(&step3);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&content));
    let dialog = adw::Dialog::builder().title("Add a Computer").content_width(600).child(&toolbar).build();

    let (ui2, command2) = (ui.clone(), command.clone());
    copy.connect_clicked(move |b| {
        b.clipboard().set_text(&command2);
        ui2.toast("Command copied");
    });
    let (ui3, pem) = (ui.clone(), token.ca_pem.clone());
    save.connect_clicked(move |_| {
        let fd = gtk::FileDialog::builder().title("Save Lab Certificate").initial_name("lab-ca.pem").build();
        let (ui, pem) = (ui3.clone(), pem.clone());
        fd.save(Some(&ui3.window), None::<&gio::Cancellable>, move |res| {
            let Ok(file) = res else { return };
            match file.path().map(|p| std::fs::write(&p, &pem).map(|_| p)) {
                Some(Ok(p)) => ui.toast(format!("Saved {}", p.display())),
                Some(Err(e)) => ui.toast(format!("Couldn’t save: {e}")),
                None => ui.toast("Couldn’t save there"),
            }
        });
    });
    dialog.present(Some(&ui.window));
}

// --------------------------------------------------------------- jobs

#[derive(Clone)]
enum Scope {
    Node(String),
    Room(String),
}

impl Scope {
    fn target(&self) -> Target {
        match self {
            Scope::Node(n) => Target { nodes: vec![n.clone()], room: None },
            Scope::Room(r) => Target { nodes: vec![], room: Some(r.clone()) },
        }
    }
    fn nodes(&self, ui: &Ui) -> Vec<NodeInfo> {
        ui.data(|d| match self {
            Scope::Node(n) => d.node(n).into_iter().cloned().collect(),
            Scope::Room(r) => d.room(r).into_iter().cloned().collect(),
        })
    }
}

/// "pc-01", or "all 12 computers in Lab 1".
fn scope_text(scope: &Scope, nodes: &[NodeInfo]) -> String {
    match scope {
        Scope::Node(n) => n.clone(),
        Scope::Room(r) if nodes.len() == 1 => format!("the computer in {r}"),
        Scope::Room(r) => format!("all {} computers in {r}", nodes.len()),
    }
}

/// "Someone is using it" style warning, or "".
fn in_use_warning(nodes: &[NodeInfo]) -> String {
    let busy: Vec<&NodeInfo> =
        nodes.iter().filter(|n| n.online && n.facts.as_ref().is_some_and(|f| !f.users.is_empty())).collect();
    match busy.as_slice() {
        [] => String::new(),
        [n] if nodes.len() == 1 => {
            format!("\n\n{} is logged in now and will lose unsaved work.", n.facts.clone().unwrap_or_default().users.join(", "))
        }
        _ => format!("\n\n{} of them are in use now; unsaved work will be lost.", busy.len()),
    }
}

fn offline_note(nodes: &[NodeInfo]) -> String {
    match nodes.iter().filter(|n| !n.online).count() {
        0 => String::new(),
        n if nodes.len() == 1 && n == 1 => "\n\nIt’s offline now; this happens when it comes back.".into(),
        1 => "\n\n1 of them is offline; it does this when it comes back.".into(),
        n => format!("\n\n{n} of them are offline; they do this when they come back."),
    }
}

fn submit(ui: &Rc<Ui>, scope: Scope, job: Job, verb: &'static str) {
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        let c = match ui.client() {
            Ok(c) => c,
            Err(e) => return ui.error(&format!("Couldn’t {verb}"), &e),
        };
        let target = scope.target();
        match run(async move { c.submit(target, job).await }).await {
            Ok(jobs) => {
                let queued = jobs.iter().filter(|j| j.state() == JobState::Queued).count();
                let who = match (&scope, jobs.len()) {
                    (Scope::Node(n), _) => n.clone(),
                    (_, 1) => "1 computer".into(),
                    (_, k) => format!("{k} computers"),
                };
                let mut msg = format!("Sent “{verb}” to {who}");
                if queued == 1 && jobs.len() > 1 {
                    msg += "; 1 is offline and gets it when it’s back";
                } else if queued > 1 && jobs.len() > 1 {
                    msg += &format!("; {queued} are offline and get it when they’re back");
                } else if queued > 0 {
                    msg = format!("{who} is offline; it will {verb} when it’s back");
                }
                ui.toast(msg);
            }
            Err(e) => ui.error(&format!("Couldn’t {verb}"), &e),
        }
    });
}

fn reset(ui: Rc<Ui>, scope: Scope) {
    let nodes = scope.nodes(&ui);
    if nodes.is_empty() {
        return;
    }
    // Images every target has; offer a choice when there's more than one.
    let mut images: Vec<String> = nodes[0].facts.clone().unwrap_or_default().images;
    for n in &nodes[1..] {
        let theirs = n.facts.clone().unwrap_or_default().images;
        images.retain(|i| theirs.contains(i));
    }
    if images.is_empty() {
        images.push("local-baseline".into());
    }
    let default = images.iter().position(|i| i == "local-baseline").unwrap_or(0);
    let picker = gtk::DropDown::from_strings(&images.iter().map(String::as_str).collect::<Vec<_>>());
    picker.set_selected(default as u32);
    let row = adw::ActionRow::builder().title("Image").build();
    row.add_suffix(&picker);
    picker.set_valign(gtk::Align::Center);
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    list.append(&row);

    let who = scope_text(&scope, &nodes);
    let body = format!(
        "Everything changed on {} since the image was made is discarded, and {} restart{}. Home folders are kept.{}{}",
        if nodes.len() == 1 { "it" } else { "them" },
        if nodes.len() == 1 { "it" } else { "they" },
        if nodes.len() == 1 { "s" } else { "" },
        in_use_warning(&nodes),
        offline_note(&nodes),
    );
    let ui2 = ui.clone();
    confirm(
        &ui,
        &format!("Reset {who}?"),
        &body,
        ("reset", "_Reset"),
        true,
        (images.len() > 1).then_some(list.upcast_ref()),
        move || {
            let image = images.get(picker.selected() as usize).cloned().unwrap_or_else(|| "local-baseline".into());
            submit(&ui2, scope.clone(), Job::reset_system(image), "reset");
        },
    );
}

#[derive(Clone, Copy)]
enum Power {
    Reboot,
    Off,
}

fn power(ui: Rc<Ui>, scope: Scope, p: Power) {
    let nodes = scope.nodes(&ui);
    if nodes.is_empty() {
        return;
    }
    let warning = in_use_warning(&nodes);
    let (job, verb) = match p {
        Power::Reboot => (Job::reboot(), "reboot"),
        Power::Off => (Job::poweroff(), "power off"),
    };
    // A reboot of an unused computer needs no question.
    if matches!(p, Power::Reboot) && warning.is_empty() && matches!(scope, Scope::Node(_)) {
        return submit(&ui, scope, job, verb);
    }
    let who = scope_text(&scope, &nodes);
    let (heading, body, button) = match p {
        Power::Reboot => (format!("Reboot {who}?"), format!("They restart now.{warning}{}", offline_note(&nodes)), "Re_boot"),
        Power::Off => (
            format!("Power off {who}?"),
            format!("Someone has to switch {} on again by hand.{warning}", if nodes.len() == 1 { "it" } else { "them" }),
            "_Power Off",
        ),
    };
    let body = if nodes.len() == 1 { body.replace("They restart", "It restarts") } else { body };
    let ui2 = ui.clone();
    confirm(&ui, &heading, &body, ("go", button), true, None, move || {
        submit(&ui2, scope.clone(), job.clone(), verb)
    });
}

fn remove(ui: Rc<Ui>, name: String) {
    let ui2 = ui.clone();
    let n2 = name.clone();
    confirm(
        &ui,
        &format!("Remove {name}?"),
        "It can no longer connect, and its job history is deleted. To manage it again, add it again; on the computer, use labagent enroll --force.",
        ("remove", "_Remove"),
        true,
        None,
        move || {
            let (ui, name) = (ui2.clone(), n2.clone());
            glib::spawn_future_local(async move {
                let Ok(c) = ui.client() else { return };
                let n = name.clone();
                match run(async move { c.remove_node(&n).await }).await {
                    Ok(()) => ui.toast(format!("Removed {name}")),
                    Err(e) => ui.error("Couldn’t remove", &e),
                }
            });
        },
    );
}
