//! Deploying a VM to rooms: the Deploy dialog, its progress, and going back.
//!
//! One button does it all: shut the VM down if needed, check its disk, then
//! the master saves it as the next version and sends it to the rooms.

use crate::rt::run;
use crate::ui::Ui;
use adw::prelude::*;
use gtk::{gio, glib};
use labproto::vm_action_request::Action;
use labproto::{DeployInfo, DeployRequest, DeployState, JobState, VmState};
use std::rc::Rc;
use std::time::Duration;

pub fn install(ui: &Rc<Ui>) {
    with_name(ui, "vm-deploy", deploy_dialog);
    with_name(ui, "deploy-show", |ui, id| {
        if let Ok(id) = id.parse() {
            progress_dialog(ui, id);
        }
    });
    with_name(ui, "room-go-back", go_back);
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

pub fn state_title(d: &DeployInfo) -> String {
    match d.state() {
        DeployState::Saving => format!("Saving {} as version {}", d.vm, d.version),
        DeployState::Testing => "Trying it on one computer".into(),
        DeployState::Sending => "Sending to the computers".into(),
        DeployState::Done => format!("Version {} is deployed", d.version),
        DeployState::Failed => "Deploy failed".into(),
        DeployState::Unspecified => "Deploy".into(),
    }
}

pub fn is_active(d: &DeployInfo) -> bool {
    matches!(d.state(), DeployState::Saving | DeployState::Testing | DeployState::Sending)
}

/// The newest deploy of a VM.
pub fn latest(deploys: &[DeployInfo], vm: &str) -> Option<DeployInfo> {
    deploys.iter().find(|d| d.vm == vm).cloned()
}

/// One line for the VM page: "Version 3 to Lab 1 · 6 Dec, 14:20 · 6 of 6 computers have it".
pub fn summary(d: &DeployInfo) -> String {
    let when = glib::DateTime::from_unix_local(d.created_at)
        .and_then(|t| t.format("%e %b, %H:%M"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let mut s = format!("Version {} to {} · {when}", d.version, d.rooms.join(", "));
    if !d.message.is_empty() {
        s += &format!(" · {}", d.message);
    }
    s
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

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    gtk::Label::builder().label(text).wrap(true).xalign(0.0).css_classes(classes.to_vec()).build()
}

fn deploy_dialog(ui: Rc<Ui>, vm: String) {
    let Some(info) = ui.data(|d| d.vms.iter().find(|v| v.name == vm).cloned()) else { return };
    if !info.busy.is_empty() {
        ui.toast(format!("{vm} is busy: {}", info.busy));
        return;
    }
    if let Some(d) = ui.data(|d| latest(&d.deploys, &vm)).filter(is_active) {
        progress_dialog(ui, d.id);
        return;
    }
    let rooms = ui.data(|d| d.rooms());
    if rooms.is_empty() {
        ui.toast("Add computers first: there is no room to deploy to");
        return;
    }
    let running = !matches!(info.state(), VmState::Off | VmState::Unspecified);

    let page = vbox(18);
    page.append(&label(
        &format!(
            "Saves {vm} as a new version and installs it on every computer in the rooms you choose. \
             Programs and settings come from {vm}; files in home folders stay. Computers that are off get \
             it when they start."
        ),
        &[],
    ));

    let room_group = adw::PreferencesGroup::builder().title("Rooms").build();
    let last = ui.last_room();
    let mut checks: Vec<(String, gtk::CheckButton)> = Vec::new();
    for r in &rooms {
        let (total, online) = ui.data(|d| {
            let n = d.room(r);
            (n.len(), n.iter().filter(|n| n.online).count())
        });
        let check = gtk::CheckButton::builder().valign(gtk::Align::Center).active(rooms.len() == 1 || *r == last).build();
        let row = adw::ActionRow::builder()
            .title(r)
            .subtitle(format!(
                "{total} computer{} · {online} online",
                if total == 1 { "" } else { "s" }
            ))
            .activatable_widget(&check)
            .use_markup(false)
            .build();
        row.add_prefix(&check);
        room_group.add(&row);
        checks.push((r.clone(), check));
    }
    page.append(&room_group);

    let when_group = adw::PreferencesGroup::builder().title("Switching").build();
    let when = adw::ComboRow::builder()
        .title("Computers switch")
        .model(&gtk::StringList::new(&["At their next restart", "Now (they restart)"]))
        .selected(1)
        .build();
    let warn_now = label("Students lose unsaved work when their computer restarts.", &["dim-label", "caption"]);
    when.connect_selected_notify({
        let w = warn_now.clone();
        move |c| w.set_visible(c.selected() == 1)
    });
    let test_first = adw::SwitchRow::builder()
        .title("Try on one computer first")
        .subtitle("It restarts with the new version; the others get it once it is back")
        .build();
    when_group.add(&when);
    when_group.add(&test_first);
    page.append(&when_group);
    page.append(&warn_now);
    if running {
        page.append(&label(&format!("{vm} is running. It shuts down first."), &["warning"]));
    }

    // Why the last try failed, in full.
    let problem_title = gtk::Label::builder().xalign(0.0).css_classes(["heading"]).build();
    let problem_text = gtk::Label::builder()
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .selectable(true)
        .build();
    let problem = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .css_classes(["card", "deploy-problem"])
        .visible(false)
        .build();
    let problem_icon = gtk::Box::builder().spacing(8).build();
    problem_icon.append(&gtk::Image::builder().icon_name("dialog-warning-symbolic").css_classes(["error"]).build());
    problem_icon.append(&problem_title);
    problem.append(&problem_icon);
    problem.append(&problem_text);
    page.append(&problem);

    let go = gtk::Button::builder()
        .label("_Deploy")
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build();
    page.append(&go);

    // While preparing (shutting down, checking).
    let busy = vbox(18);
    busy.set_valign(gtk::Align::Center);
    let spinner = adw::Spinner::builder().width_request(48).height_request(48).halign(gtk::Align::Center).build();
    let busy_text = gtk::Label::builder().wrap(true).justify(gtk::Justification::Center).build();
    busy.append(&spinner);
    busy.append(&busy_text);

    let pages = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).vhomogeneous(false).build();
    pages.add_named(&page, Some("form"));
    pages.add_named(&busy, Some("busy"));
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&pages));
    let dialog = adw::Dialog::builder().title(format!("Deploy {vm}")).content_width(520).child(&toolbar).build();

    let set_ok = {
        let go = go.clone();
        let checks: Vec<gtk::CheckButton> = checks.iter().map(|(_, c)| c.clone()).collect();
        move || go.set_sensitive(checks.iter().any(|c| c.is_active()))
    };
    set_ok();
    for (_, c) in &checks {
        let set_ok = set_ok.clone();
        c.connect_toggled(move |_| set_ok());
    }

    let d2 = dialog.clone();
    let ui0 = ui.clone();
    go.connect_clicked(move |_| {
        let ui = &ui0;
        let chosen: Vec<String> = checks.iter().filter(|(_, c)| c.is_active()).map(|(r, _)| r.clone()).collect();
        let req = DeployRequest {
            vm: vm.clone(),
            rooms: chosen,
            reboot_now: when.selected() == 1,
            test_first: test_first.is_active(),
        };
        pages.set_visible_child_name("busy");
        problem.set_visible(false);
        let (ui, vm, pages, busy_text, dialog) = (ui.clone(), vm.clone(), pages.clone(), busy_text.clone(), d2.clone());
        let (problem, problem_title, problem_text) = (problem.clone(), problem_title.clone(), problem_text.clone());
        glib::spawn_future_local(async move {
            match prepare_and_deploy(&ui, &vm, req, &busy_text).await {
                Ok(d) => {
                    dialog.close();
                    let _ = ui.reload().await;
                    progress_dialog(ui, d.id);
                }
                Err(e) => {
                    pages.set_visible_child_name("form");
                    let (title, text) = explain(&vm, &e);
                    problem_title.set_label(&title);
                    problem_text.set_label(&text);
                    problem.set_visible(true);
                }
            }
        });
    });
    dialog.present(Some(&ui.window));
}

/// A heading and a full explanation for a failed deploy.
fn explain(vm: &str, e: &anyhow::Error) -> (String, String) {
    let msg = format!("{e:#}");
    // gRPC errors read "message (Code)"; people need only the message.
    let msg = match msg.rfind(" (") {
        Some(i) if msg.ends_with(')') && !msg[i + 2..msg.len() - 1].contains(' ') => msg[..i].to_string(),
        _ => msg,
    };
    let title = if msg.contains("is older than this program") {
        "The master needs updating".to_string()
    } else if msg.contains("btrfs") || msg.contains("/boot") {
        "This VM can’t be deployed as it is".to_string()
    } else if msg.contains("shut down") {
        format!("{vm} is still running")
    } else if msg.contains("There are no computers") {
        "No computers to deploy to".to_string()
    } else {
        "Couldn’t deploy".to_string()
    };
    (title, msg)
}

async fn prepare_and_deploy(ui: &Rc<Ui>, vm: &str, req: DeployRequest, status: &gtk::Label) -> anyhow::Result<DeployInfo> {
    let c = ui.client()?;
    // An older master can't deploy: find out before shutting anything down.
    let c0 = c.clone();
    run(async move { c0.deploys().await }).await?;
    let state = |c: labclient::Client, vm: String| async move {
        let vms = c.vms().await?;
        Ok::<_, anyhow::Error>(vms.into_iter().find(|v| v.name == vm).map(|v| v.state()).unwrap_or(VmState::Off))
    };
    if run(state(c.clone(), vm.to_string())).await? != VmState::Off {
        status.set_label(&format!("Shutting down {vm}…"));
        let (c2, n) = (c.clone(), vm.to_string());
        run(async move { c2.vm_action(&n, Action::Shutdown).await }).await?;
        let mut off = false;
        for _ in 0..180 {
            glib::timeout_future(Duration::from_secs(1)).await;
            if run(state(c.clone(), vm.to_string())).await? == VmState::Off {
                off = true;
                break;
            }
        }
        if !off {
            anyhow::bail!(
                "{vm} didn’t shut down by itself. Shut it down from its screen (or force it off), then deploy again."
            );
        }
    }
    status.set_label(&format!("Checking {vm}’s disk…"));
    let (c2, n) = (c.clone(), vm.to_string());
    let check = run(async move { c2.check_deploy(&n).await }).await?;
    if !check.ok {
        anyhow::bail!("{}", check.problem);
    }
    status.set_label(&format!("Starting to save {vm}…"));
    if let Some(r) = req.rooms.first() {
        ui.set_last_room(r);
    }
    run(async move { c.deploy(req).await }).await
}

/// Progress of one deploy, live.
fn progress_dialog(ui: Rc<Ui>, id: i64) {
    let page = vbox(12);
    let title = gtk::Label::builder().wrap(true).xalign(0.0).css_classes(["title-3"]).build();
    let bar = gtk::ProgressBar::builder().show_text(false).build();
    let message = label("", &["dim-label"]);
    let computers = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(320)
        .child(&computers)
        .build();
    let note = label("You can close this window: the deploy carries on.", &["dim-label", "caption"]);
    let close = gtk::Button::builder().label("_Close").use_underline(true).halign(gtk::Align::Center).css_classes(["pill"]).build();
    for w in [title.upcast_ref::<gtk::Widget>(), bar.upcast_ref(), message.upcast_ref(), scroller.upcast_ref(), note.upcast_ref(), close.upcast_ref()] {
        page.append(w);
    }
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&page));
    let dialog = adw::Dialog::builder().title("Deploy").content_width(520).child(&toolbar).build();

    let shown_jobs = std::cell::RefCell::new(String::new());
    let refresh = {
        let ui = ui.clone();
        move || {
            let Some(d) = ui.data(|x| x.deploys.iter().find(|d| d.id == id).cloned()) else { return };
            title.set_label(&state_title(&d));
            bar.set_fraction(f64::from(d.percent.min(100)) / 100.0);
            bar.set_visible(is_active(&d));
            if d.state() == DeployState::Failed {
                message.set_css_classes(&["error"]);
            }
            message.set_label(&d.message);
            note.set_visible(is_active(&d));
            let jobs = ui.data(|x| x.jobs.iter().filter(|j| d.job_ids.contains(&j.id)).cloned().collect::<Vec<_>>());
            let key: String = jobs.iter().map(|j| format!("{}{}{}{}", j.id, j.state, j.percent, j.message)).collect();
            if *shown_jobs.borrow() == key {
                return;
            }
            *shown_jobs.borrow_mut() = key;
            while let Some(c) = computers.first_child() {
                computers.remove(&c);
            }
            scroller.set_visible(!jobs.is_empty());
            let mut jobs = jobs;
            jobs.sort_by(|a, b| a.node_name.cmp(&b.node_name));
            for j in jobs {
                let state = j.state();
                let sub = match state {
                    JobState::Queued => "Waiting for the computer to start".to_string(),
                    JobState::Dispatched => "Starting…".to_string(),
                    JobState::Running => {
                        if j.message.is_empty() {
                            format!("{}%", j.percent)
                        } else {
                            j.message.clone()
                        }
                    }
                    JobState::Succeeded | JobState::Failed => j.message.clone(),
                    JobState::Unspecified => String::new(),
                };
                let row = adw::ActionRow::builder().title(&j.node_name).subtitle(sub).use_markup(false).build();
                row.add_prefix(&crate::ui::state_icon(state));
                computers.append(&row);
            }
        }
    };
    refresh();
    let weak = dialog.downgrade();
    glib::timeout_add_local(Duration::from_millis(500), move || {
        if weak.upgrade().is_none() {
            return glib::ControlFlow::Break;
        }
        refresh();
        glib::ControlFlow::Continue
    });
    let d2 = dialog.clone();
    close.connect_clicked(move |_| {
        d2.close();
    });
    dialog.present(Some(&ui.window));
}

fn go_back(ui: Rc<Ui>, room: String) {
    let body = format!(
        "Every computer in {room} goes back to the version it ran before the last deploy, and restarts. \
         Files in home folders stay; other changes on the computers are lost."
    );
    let ui2 = ui.clone();
    let r2 = room.clone();
    crate::actions::confirm(&ui, &format!("Go Back in {room}?"), &body, ("back", "_Go Back"), true, None, move || {
        let ui = ui2.clone();
        let r = r2.clone();
        glib::spawn_future_local(async move {
            let Ok(c) = ui.client() else { return };
            let r3 = r.clone();
            match run(async move { c.go_back(&r3).await }).await {
                Ok(jobs) => {
                    ui.toast(format!("{r}: going back on {} computers", jobs.len()));
                    let _ = ui.reload().await;
                }
                Err(e) => ui.error("Couldn’t go back", &e),
            }
        });
    });
}
