//! Window actions and the dialogs behind them.

use crate::fmt;
use crate::rt::run;
use crate::ui::Ui;
use adw::prelude::*;
use gtk::{gio, glib};
use blankonlabs_client::Target;
use blankonlabs_proto::{Job, JobState, NodeInfo};
use std::rc::Rc;

pub fn install(ui: &Rc<Ui>) {
    plain(ui, "add-computer", |ui| add_computer(ui, None));
    // The + on a lab's title: straight to the command and PIN for that lab.
    with_name(ui, "room-add-computer", |ui, room| add_computer(ui, Some(room)));
    plain(ui, "refresh", |ui| {
        glib::spawn_future_local(async move {
            if let Err(e) = ui.reload().await {
                ui.error("Couldn’t refresh", &e);
            }
        });
    });
    with_name(ui, "node-edit", edit_node);
    with_name(ui, "node-reset", |ui, n| reset(ui, Scope::Node(n)));
    with_name(ui, "node-reboot", |ui, n| power(ui, Scope::Node(n), Power::Reboot));
    with_name(ui, "node-poweroff", |ui, n| power(ui, Scope::Node(n), Power::Off));
    with_name(ui, "node-remove", remove);
    with_name(ui, "room-rename", rename_room);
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
pub fn confirm(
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

// ------------------------------------------------------- adding computers

/// The room to offer: the last one used, else the first one, else "Lab 1".
fn default_room(ui: &Ui) -> String {
    let last = ui.last_room();
    if !last.is_empty() {
        return last;
    }
    ui.data(|d| d.rooms().into_iter().next()).unwrap_or_else(|| "Lab 1".into())
}

/// `into`: the lab to add to, skipping the page that asks for it.
fn add_computer(ui: Rc<Ui>, into: Option<String>) {
    // Page 1: choose the room.
    let room = adw::EntryRow::builder().title("Room").text(into.clone().unwrap_or_else(|| default_room(&ui))).build();
    let rooms = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    rooms.append(&room);
    let start = gtk::Button::builder()
        .label("_Start Adding")
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build();
    let intro = gtk::Label::builder()
        .label(
            "You get a PIN to type on each computer. They find this computer on the network by themselves \
             and join the room right away. The computers need Debian with blankonlabs-agent, adopted into the lab layout.",
        )
        .wrap(true)
        .xalign(0.0)
        .build();
    let page_start = vbox(18);
    page_start.append(&intro);
    page_start.append(&rooms);
    page_start.append(&start);

    // Page 2: the PIN.
    let lead = gtk::Label::builder().wrap(true).build();
    let pin = gtk::Label::builder().css_classes(["pin-code"]).build();
    let command = gtk::Label::builder()
        .selectable(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .hexpand(true)
        .css_classes(["monospace"])
        .build();
    let copy = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text("Copy")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let command_box = gtk::Box::builder().spacing(6).css_classes(["command"]).build();
    command_box.append(&command);
    command_box.append(&copy);
    let status = gtk::Label::builder().wrap(true).css_classes(["dim-label"]).build();
    let stop = gtk::Button::builder().label("Stop _Adding").use_underline(true).css_classes(["pill", "destructive-action"]).build();
    let done = gtk::Button::builder().label("_Done").use_underline(true).css_classes(["pill"]).build();
    let buttons = gtk::Box::builder().spacing(12).halign(gtk::Align::Center).homogeneous(true).build();
    buttons.append(&stop);
    buttons.append(&done);
    let page_pin = vbox(18);
    for w in [lead.upcast_ref::<gtk::Widget>(), pin.upcast_ref(), command_box.upcast_ref(), status.upcast_ref(), buttons.upcast_ref()] {
        page_pin.append(w);
    }

    let pages = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).vhomogeneous(false).build();
    pages.add_named(&page_start, Some("start"));
    pages.add_named(&page_pin, Some("pin"));
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&pages));
    let dialog = adw::Dialog::builder().title("Add Computers").content_width(520).child(&toolbar).build();

    // Show whatever the master says, now and as it changes.
    let refresh = {
        let ui = ui.clone();
        let (pages, lead, pin, command, status) = (pages.clone(), lead.clone(), pin.clone(), command.clone(), status.clone());
        move || match ui.data(|d| d.pin.clone()) {
            Some(p) => {
                lead.set_label(&format!("To add a computer to {}, run this on it:", p.room));
                pin.set_label(&fmt::pin(&p.pin));
                command.set_label(&format!("sudo blankonlabs-agent enroll --pin {}", p.pin));
                let added = match p.added {
                    0 => "No computers added yet".to_string(),
                    1 => "1 computer added".to_string(),
                    n => format!("{n} computers added"),
                };
                status.set_label(&format!("{added} · The PIN works until {}", fmt::clock(p.expires_at)));
                pages.set_visible_child_name("pin");
            }
            None => pages.set_visible_child_name("start"),
        }
    };
    refresh();
    let weak = dialog.downgrade();
    glib::timeout_add_local(std::time::Duration::from_millis(500), {
        let refresh = refresh.clone();
        move || {
            if weak.upgrade().is_none() {
                return glib::ControlFlow::Break;
            }
            refresh();
            glib::ControlFlow::Continue
        }
    });

    let (ui2, room2) = (ui.clone(), room.clone());
    let begin = move || {
        let r = room2.text().trim().to_string();
        if r.is_empty() {
            return;
        }
        let ui = ui2.clone();
        glib::spawn_future_local(async move {
            let Ok(c) = ui.client() else { return };
            let r2 = r.clone();
            match run(async move { c.start_pin(&r2, 60).await }).await {
                Ok(_) => {
                    ui.set_last_room(&r);
                    let _ = ui.reload().await;
                }
                Err(e) => ui.error("Couldn’t start adding computers", &e),
            }
        });
    };
    start.connect_clicked({
        let begin = begin.clone();
        move |_| begin()
    });
    room.connect_entry_activated({
        let begin = begin.clone();
        move |_| begin()
    });
    // A PIN for this lab unless one is running for it already.
    if into.as_ref().is_some_and(|r| ui.data(|d| d.pin.as_ref().map(|p| p.room.clone())).as_ref() != Some(r)) {
        begin();
    }
    let (ui3, d3) = (ui.clone(), dialog.clone());
    stop.connect_clicked(move |_| {
        let (ui, dialog) = (ui3.clone(), d3.clone());
        glib::spawn_future_local(async move {
            let Ok(c) = ui.client() else { return };
            if let Err(e) = run(async move { c.stop_pin().await }).await {
                return ui.error("Couldn’t stop", &e);
            }
            // Back to the labs, not to the first page of this dialog.
            dialog.close();
            let _ = ui.reload().await;
        });
    });
    let d2 = dialog.clone();
    done.connect_clicked(move |_| {
        d2.close();
    });
    let (ui4, command2) = (ui.clone(), command.clone());
    copy.connect_clicked(move |b| {
        b.clipboard().set_text(&command2.label());
        ui4.toast("Command copied");
    });
    // Enter starts adding, wherever the focus is.
    dialog.set_default_widget(Some(&start));
    dialog.set_focus(Some(&room));
    dialog.present(Some(&ui.window));
}

fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(spacing)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .build()
}

fn edit_node(ui: Rc<Ui>, name: String) {
    let Some(n) = ui.data(|d| d.node(&name).cloned()) else { return };
    let new_name = adw::EntryRow::builder().title("Name").text(&n.name).build();
    let room = adw::EntryRow::builder().title("Room").text(&n.room).build();
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    list.append(&new_name);
    list.append(&room);
    let ui2 = ui.clone();
    let (nn, rr) = (new_name.clone(), room.clone());
    let d = confirm(&ui, &format!("Edit {name}"), "", ("save", "_Save"), false, Some(list.upcast_ref()), move || {
        let (ui, old) = (ui2.clone(), name.clone());
        let (n2, r2) = (nn.text().trim().to_string(), rr.text().trim().to_string());
        glib::spawn_future_local(async move {
            let Ok(c) = ui.client() else { return };
            let (o, n, r) = (old.clone(), n2.clone(), r2.clone());
            match run(async move { c.update_node(&o, &n, &r).await }).await {
                Ok(node) => ui.toast(format!("{old} is now {} in {}", node.name, node.room)),
                Err(e) => ui.error("Couldn’t save", &e),
            }
        });
    });
    let check = glib::clone!(
        #[weak]
        d,
        #[weak]
        new_name,
        #[weak]
        room,
        move || d.set_response_enabled("save", !new_name.text().trim().is_empty() && !room.text().trim().is_empty())
    );
    let c2 = check.clone();
    new_name.connect_changed(move |_| c2());
    room.connect_changed(move |_| check());
}

fn rename_room(ui: Rc<Ui>, room: String) {
    let entry = adw::EntryRow::builder().title("Name").text(&room).build();
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    list.append(&entry);
    let ui2 = ui.clone();
    let e2 = entry.clone();
    let d = confirm(&ui, &format!("Rename {room}"), "", ("rename", "_Rename"), false, Some(list.upcast_ref()), move || {
        let (ui, old, new) = (ui2.clone(), room.clone(), e2.text().trim().to_string());
        glib::spawn_future_local(async move {
            let Ok(c) = ui.client() else { return };
            let (o, n) = (old.clone(), new.clone());
            match run(async move { c.rename_room(&o, &n).await }).await {
                Ok(()) => ui.toast(format!("{old} is now {new}")),
                Err(e) => ui.error("Couldn’t rename the lab", &e),
            }
        });
    });
    entry.connect_changed(glib::clone!(
        #[weak]
        d,
        move |e| d.set_response_enabled("rename", !e.text().trim().is_empty())
    ));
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
    // Shown by the names people gave them; `images` keeps the real ones.
    let shown: Vec<String> = images.iter().map(|i| crate::deploy::image_label(i)).collect();
    let picker = gtk::DropDown::from_strings(&shown.iter().map(String::as_str).collect::<Vec<_>>());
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
        "It can no longer connect, and its job history is deleted. To manage it again, add it again with a PIN; on the computer, add --force to the enroll command.",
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
