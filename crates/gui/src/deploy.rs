//! Saving a VM as a version, deploying a saved version to rooms, its
//! progress, and going back.
//!
//! Take Snapshot shuts the VM down if needed, checks its disk, and the master
//! saves it. Deploy sends a saved version: computers that already have it
//! only switch, those with the version before get the changes, the rest the
//! whole system.

use crate::rt::run;
use crate::ui::Ui;
use adw::prelude::*;
use gtk::{gio, glib};
use blankonlabs_proto::vm_action_request::Action;
use blankonlabs_proto::{DeployInfo, DeployRequest, DeployState, JobState, NodeInfo, VersionInfo, VersionState, VmState};
use std::rc::Rc;
use std::time::Duration;

pub fn install(ui: &Rc<Ui>) {
    with_name(ui, "vm-save", save_dialog);
    with_name(ui, "vm-deploy", deploy_dialog);
    with_name(ui, "version-delete", delete_version);
    with_name(ui, "deploy-show", |ui, id| {
        if let Ok(id) = id.parse() {
            progress_dialog(ui, id);
        }
    });
    with_name(ui, "deploy-stop", stop_deploy);
    with_name(ui, "room-go-back", go_back);
}

/// Stops a deploy that is still going on (target: its id).
fn stop_deploy(ui: Rc<Ui>, id: String) {
    let Ok(id) = id.parse::<i64>() else { return };
    let ui2 = ui.clone();
    crate::actions::confirm(
        &ui,
        "Stop This Deploy?",
        "Computers that haven’t started receiving it won’t get it. A computer in the middle of receiving can’t be \
         called back and finishes on its own.",
        ("stop", "_Stop Deploy"),
        true,
        None,
        move || {
            let ui = ui2.clone();
            glib::spawn_future_local(async move {
                let Ok(c) = ui.client() else { return };
                match run(async move { c.stop_deploy(id).await }).await {
                    Ok(_) => {
                        ui.toast("Deploy stopped");
                        let _ = ui.reload().await;
                    }
                    Err(e) => ui.error("Couldn’t stop the deploy", &e),
                }
            });
        },
    );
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

/// The versions shown on a VM's page: the ones the master keeps or that
/// computers run, one being saved, and the newest failure if it is newer
/// than every saved one.
pub fn shown_versions(versions: &[VersionInfo], vm: &str) -> Vec<VersionInfo> {
    let mine: Vec<&VersionInfo> = versions.iter().filter(|v| v.vm == vm).collect();
    let newest_ok = mine.iter().filter(|v| v.state() == VersionState::Ready).map(|v| v.version).max().unwrap_or(0);
    mine.into_iter()
        .filter(|v| match v.state() {
            VersionState::Saving => true,
            VersionState::Ready => v.available || v.computers_have > 0,
            VersionState::Deleted => false,
            _ => v.version > newest_ok && v.message != "Its VM was deleted.",
        })
        .take(6)
        .cloned()
        .collect()
}

/// "6 Dec, 14:20 · 338 MB · runs in Lab 1 · 12 computers have it".
pub fn version_subtitle(v: &VersionInfo) -> String {
    match v.state() {
        VersionState::Saving => {
            if v.message.is_empty() {
                format!("Saving… {}%", v.percent)
            } else {
                format!("{} · {}%", v.message, v.percent)
            }
        }
        VersionState::Failed => format!("Couldn’t save: {}", v.message),
        _ => version_subtitle_sized(v, mb(v.full_bytes)),
    }
}

/// A saved version's subtitle, with `size` as its size.
pub fn version_subtitle_sized(v: &VersionInfo, size: String) -> String {
    match v.state() {
        VersionState::Saving | VersionState::Failed => version_subtitle(v),
        _ => {
            let mut parts = vec![when(v.created_at), size];
            if !v.rooms_running.is_empty() {
                parts.push(format!("runs in {}", v.rooms_running.join(", ")));
            }
            if v.computers_have > 0 {
                parts.push(format!("{} computer{} have it", v.computers_have, if v.computers_have == 1 { "" } else { "s" }));
            }
            if !v.available {
                parts.push(if v.computers_have > 0 {
                    "the master no longer has it: only computers that have it can switch to it".into()
                } else {
                    "can’t be deployed: the master no longer has its copy".into()
                });
            }
            parts.join(" · ")
        }
    }
}

fn when(t: i64) -> String {
    glib::DateTime::from_unix_local(t)
        .and_then(|t| t.format("%e %b, %H:%M"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn mb(b: u64) -> String {
    if b >= 10_000_000_000 {
        format!("{:.0} GB", b as f64 / 1e9)
    } else if b >= 1_000_000_000 {
        format!("{:.1} GB", b as f64 / 1e9)
    } else {
        format!("{} MB", b.div_ceil(1_000_000))
    }
}

/// How the computers in the chosen rooms get a version.
#[derive(Debug, Default, PartialEq)]
struct Routes {
    has: usize,
    changes: usize,
    whole: usize,
}

/// `prev`: the image the version's changes are relative to, if any.
fn routes(nodes: &[&NodeInfo], image: &str, prev: Option<&str>) -> Routes {
    let mut r = Routes::default();
    for n in nodes {
        let images = n.facts.as_ref().map(|f| f.images.as_slice()).unwrap_or_default();
        if images.iter().any(|i| i == image) {
            r.has += 1;
        } else if prev.is_some_and(|p| images.iter().any(|i| i == p)) {
            r.changes += 1;
        } else {
            r.whole += 1;
        }
    }
    r
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

thread_local! {
    /// What people call each image: "image-1-v3" → "Lab Komputer — Added GIMP".
    static NAMES: std::cell::RefCell<std::collections::HashMap<String, String>> = Default::default();
}

/// Remembers the names of the snapshots, for `image_label`.
pub fn set_names(versions: &[VersionInfo], vms: &[blankonlabs_proto::VmInfo]) {
    let names = versions.iter().map(|v| (v.image.clone(), version_label(v, vms))).collect();
    NAMES.with(|n| *n.borrow_mut() = names);
}

/// "Lab Komputer — Added GIMP": the VM's title and the snapshot's name.
/// Snapshots from before they had names: "Lab Komputer — snapshot 3".
fn version_label(v: &VersionInfo, vms: &[blankonlabs_proto::VmInfo]) -> String {
    let vm = vms.iter().find(|x| x.name == v.vm).map(|x| x.title.as_str()).filter(|t| !t.is_empty()).unwrap_or(&v.vm);
    if v.name.is_empty() {
        format!("{vm} — snapshot {}", v.version)
    } else {
        format!("{vm} — {}", v.name)
    }
}

/// The name people know an image by; the image's own name if it has none
/// (the computers' own system, an image the master forgot).
pub fn image_label(image: &str) -> String {
    match image {
        "local-baseline" => "the computer’s own system".into(),
        _ => NAMES.with(|n| n.borrow().get(image).cloned()).unwrap_or_else(|| image.to_string()),
    }
}

pub fn state_title(d: &DeployInfo) -> String {
    match d.state() {
        DeployState::Saving => "Securing the snapshot".into(),
        DeployState::Testing => "Trying it on one computer".into(),
        DeployState::Sending => "Sending to the computers".into(),
        DeployState::Done => "Deployed".into(),
        DeployState::Failed if d.message.starts_with("Stopped") => "Deploy stopped".into(),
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

/// One line: "Lab Komputer — Added GIMP to Lab 1 · 6 Dec, 14:20 · 6 of 6 computers have it".
pub fn summary(d: &DeployInfo) -> String {
    let when = glib::DateTime::from_unix_local(d.created_at)
        .and_then(|t| t.format("%e %b, %H:%M"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let mut s = format!("{} to {} · {when}", image_label(&d.image), d.rooms.join(", "));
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

/// A problem box: heading and full text, hidden until something fails.
struct ProblemBox {
    widget: gtk::Box,
    title: gtk::Label,
    text: gtk::Label,
}

impl ProblemBox {
    fn new() -> ProblemBox {
        let title = gtk::Label::builder().xalign(0.0).css_classes(["heading"]).build();
        let text = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .selectable(true)
            .build();
        let widget = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .css_classes(["card", "deploy-problem"])
            .visible(false)
            .build();
        let head = gtk::Box::builder().spacing(8).build();
        head.append(&gtk::Image::builder().icon_name("dialog-warning-symbolic").css_classes(["error"]).build());
        head.append(&title);
        widget.append(&head);
        widget.append(&text);
        ProblemBox { widget, title, text }
    }

    fn show(&self, vm: &str, e: &anyhow::Error) {
        let (title, text) = explain(vm, e);
        self.title.set_label(&title);
        self.text.set_label(&text);
        self.widget.set_visible(true);
    }
}

/// A dialog with a form page and a busy page (spinner and text).
struct Paged {
    dialog: adw::Dialog,
    pages: gtk::Stack,
    busy_text: gtk::Label,
}

fn paged(title: &str, form: &gtk::Box) -> Paged {
    let busy = vbox(18);
    busy.set_valign(gtk::Align::Center);
    let spinner = adw::Spinner::builder().width_request(48).height_request(48).halign(gtk::Align::Center).build();
    let busy_text = gtk::Label::builder().wrap(true).justify(gtk::Justification::Center).build();
    busy.append(&spinner);
    busy.append(&busy_text);
    let pages = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).vhomogeneous(false).build();
    pages.add_named(form, Some("form"));
    pages.add_named(&busy, Some("busy"));
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&pages));
    let dialog = adw::Dialog::builder().title(title).content_width(520).child(&toolbar).build();
    Paged { dialog, pages, busy_text }
}

fn pill(text: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(text)
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build()
}

// ----------------------------------------------------------- Take Snapshot

pub fn save_dialog(ui: Rc<Ui>, vm: String) {
    let Some(info) = ui.data(|d| d.vms.iter().find(|v| v.name == vm).cloned()) else { return };
    if !info.busy.is_empty() {
        ui.toast(format!("{vm} is busy: {}", info.busy));
        return;
    }
    let running = !matches!(info.state(), VmState::Off | VmState::Unspecified);
    let page = vbox(18);
    page.append(&label(
        &format!(
            "Keeps {vm} as it is now: you can restore it to this later, and deploy it to rooms. Computers get \
             its programs and settings; files in its home folders and logs are left out, and each computer keeps \
             its own name and network settings."
        ),
        &[],
    ));
    let group = adw::PreferencesGroup::new();
    let note = adw::EntryRow::builder().title("Name, e.g. “Added GIMP”").build();
    group.add(&note);
    page.append(&group);
    if running {
        page.append(&label(&format!("{vm} is running. It shuts down first."), &["warning"]));
    }
    // A name in use: the new snapshot replaces that one.
    let taken: Vec<VersionInfo> = ui.data(|d| {
        d.versions.iter().filter(|v| v.vm == vm && v.state() != VersionState::Deleted).cloned().collect()
    });
    let replace_note = label("", &["dim-label"]);
    replace_note.set_visible(false);
    page.append(&replace_note);
    let problem = ProblemBox::new();
    page.append(&problem.widget);
    let go = pill("_Take Snapshot");
    go.set_sensitive(false);
    let replace = Rc::new(std::cell::Cell::new(false));
    note.connect_changed({
        let (go, replace, replace_note, vm) = (go.clone(), replace.clone(), replace_note.clone(), vm.clone());
        move |e| {
            let name = e.text().split_whitespace().collect::<Vec<_>>().join(" ");
            let same = taken.iter().find(|v| !name.is_empty() && v.name.eq_ignore_ascii_case(&name));
            replace.set(same.is_some());
            go.set_label(if same.is_some() { "_Replace Snapshot" } else { "_Take Snapshot" });
            match same {
                Some(v) if v.state() == VersionState::Saving => {
                    replace_note.set_label(&format!("The snapshot “{}” is still being saved.", v.name));
                    go.set_sensitive(false);
                }
                Some(v) => {
                    replace_note.set_label(&format!(
                        "{vm} already has a snapshot named “{}”. This one replaces it: the old one is deleted \
                         once this one is saved. Computers that have the old one keep it.",
                        v.name
                    ));
                    go.set_sensitive(true);
                }
                None => go.set_sensitive(!name.is_empty()),
            }
            replace_note.set_visible(same.is_some());
        }
    });
    page.append(&go);
    let p = paged(&format!("Snapshot of {vm}"), &page);
    let parent = crate::vms::screen_in_front(&vm).unwrap_or_else(|| ui.window.clone().upcast());

    let (dialog, pages, busy_text) = (p.dialog.clone(), p.pages.clone(), p.busy_text.clone());
    let ui0 = ui.clone();
    go.connect_clicked(move |_| {
        pages.set_visible_child_name("busy");
        problem.widget.set_visible(false);
        let (ui, vm, pages, busy_text, dialog) = (ui0.clone(), vm.clone(), pages.clone(), busy_text.clone(), dialog.clone());
        let note = note.text().to_string();
        let replace = replace.get();
        let problem = ProblemBox { widget: problem.widget.clone(), title: problem.title.clone(), text: problem.text.clone() };
        glib::spawn_future_local(async move {
            match prepare_and_save(&ui, &vm, &note, replace, &busy_text).await {
                Ok(v) => {
                    dialog.close();
                    ui.toast(format!("Taking snapshot “{}” of {vm}", v.name));
                    let _ = ui.reload().await;
                }
                Err(e) => {
                    pages.set_visible_child_name("form");
                    problem.show(&vm, &e);
                }
            }
        });
    });
    p.dialog.present(Some(&parent));
}

async fn prepare_and_save(ui: &Rc<Ui>, vm: &str, note: &str, replace: bool, status: &gtk::Label) -> anyhow::Result<VersionInfo> {
    let c = ui.client()?;
    // An older master can't save versions: find out before shutting anything down.
    let c0 = c.clone();
    run(async move { c0.versions().await }).await?;
    let state = |c: blankonlabs_client::Client, vm: String| async move {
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
                "{vm} didn’t shut down by itself. Shut it down from its screen (or force it off), then try again."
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
    let (n, note) = (vm.to_string(), note.to_string());
    run(async move { c.save_version(&n, &note, replace).await }).await
}

// ------------------------------------------------------------------ Deploy

/// `target`: "<vm>" (newest version) or "<vm>@<version>".
fn deploy_dialog(ui: Rc<Ui>, target: String) {
    let (vm, want) = match target.split_once('@') {
        Some((vm, v)) => (vm.to_string(), v.parse::<u32>().unwrap_or(0)),
        None => (target.clone(), 0),
    };
    if let Some(d) = ui.data(|d| latest(&d.deploys, &vm)).filter(is_active) {
        progress_dialog(ui, d.id);
        return;
    }
    let versions: Vec<VersionInfo> = ui.data(|d| {
        d.versions.iter().filter(|v| v.vm == vm && v.state() == VersionState::Ready).cloned().collect()
    });
    if versions.is_empty() {
        ui.toast(format!("Take a snapshot of {vm} first"));
        save_dialog(ui, vm);
        return;
    }
    let rooms = ui.data(|d| d.rooms());
    if rooms.is_empty() {
        ui.toast("Add computers first: there is no room to deploy to");
        return;
    }

    let page = vbox(18);
    page.append(&label(
        &format!(
            "Installs a snapshot of {vm} on every computer in the rooms you choose. Files in home folders \
             stay. Computers that are off get it when they start."
        ),
        &[],
    ));

    // The version was chosen already (its row, or the newest).
    let Some(v) = versions.iter().find(|v| v.version == want).or(versions.first()).cloned() else { return };
    let version_group = adw::PreferencesGroup::new();
    let title = if v.name.is_empty() { format!("Snapshot {}", v.version) } else { v.name.clone() };
    let version_row = adw::ActionRow::builder()
        .title(title)
        .subtitle(version_subtitle(&v))
        .subtitle_lines(2)
        .use_markup(false)
        .build();
    version_row.add_prefix(&gtk::Image::from_icon_name("package-x-generic-symbolic"));
    version_group.add(&version_row);
    page.append(&version_group);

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
            .subtitle(format!("{} · {online} online", plural(total, "computer", "computers")))
            .activatable_widget(&check)
            .use_markup(false)
            .build();
        row.add_prefix(&check);
        room_group.add(&row);
        checks.push((r.clone(), check));
    }
    page.append(&room_group);
    // What each computer gets, for the chosen version and rooms.
    let plan = label("", &["dim-label"]);
    page.append(&plan);

    let when_group = adw::PreferencesGroup::builder().title("Switching").build();
    let when_row = adw::ComboRow::builder()
        .title("Computers switch")
        .model(&gtk::StringList::new(&["At their next restart", "Now (they restart)"]))
        .selected(1)
        .build();
    let warn_now = label("Students lose unsaved work when their computer restarts.", &["dim-label", "caption"]);
    when_row.connect_selected_notify({
        let w = warn_now.clone();
        move |c| w.set_visible(c.selected() == 1)
    });
    let test_first = adw::SwitchRow::builder()
        .title("Try on one computer first")
        .subtitle("It restarts with the new system; the others get it once it is back")
        .build();
    let remove_old = adw::SwitchRow::builder()
        .title("Remove old snapshots on the computers first")
        .active(true)
        .subtitle(
            "Makes room on small disks before receiving. Going back to an older snapshot then means \
             sending it again. Frees only what changed since those snapshots.",
        )
        .build();
    when_group.add(&when_row);
    when_group.add(&test_first);
    when_group.add(&remove_old);
    page.append(&when_group);
    page.append(&warn_now);

    let problem = ProblemBox::new();
    page.append(&problem.widget);
    let go = pill("_Deploy");
    page.append(&go);
    let p = paged(&format!("Deploy {vm}"), &page);

    let update = {
        let (go, plan, ui) = (go.clone(), plan.clone(), ui.clone());
        let checks: Vec<(String, gtk::CheckButton)> = checks.clone();
        let (versions, v) = (versions.clone(), v.clone());
        move || {
            let chosen: Vec<&String> = checks.iter().filter(|(_, c)| c.is_active()).map(|(r, _)| r).collect();
            // The changes are relative to the version saved just before it.
            let prev = versions.iter().find(|x| x.version < v.version).map(|x| x.image.clone());
            let prev = prev.filter(|_| v.delta_bytes > 0);
            let r = ui.data(|d| {
                let nodes: Vec<&NodeInfo> = d.nodes.iter().filter(|n| chosen.iter().any(|c| **c == n.room)).collect();
                routes(&nodes, &v.image, prev.as_deref())
            });
            let mut parts = Vec::new();
            if r.has > 0 {
                parts.push(format!("{} already {} it and only {}", plural(r.has, "computer", "computers"), if r.has == 1 { "has" } else { "have" }, if r.has == 1 { "switches" } else { "switch" }));
            }
            if r.changes > 0 {
                parts.push(format!("{} {} the changes ({})", plural(r.changes, "computer", "computers"), if r.changes == 1 { "gets" } else { "get" }, mb(v.delta_bytes)));
            }
            if r.whole > 0 {
                parts.push(format!("{} {} the whole system ({})", plural(r.whole, "computer", "computers"), if r.whole == 1 { "gets" } else { "get" }, mb(v.full_bytes)));
            }
            let blocked = !v.available && r.changes + r.whole > 0;
            if blocked {
                plan.set_css_classes(&["error"]);
                plan.set_label(&format!(
                    "The master no longer keeps “{}”, and {} don’t have it. Choose a newer snapshot.",
                    image_label(&v.image),
                    plural(r.changes + r.whole, "computer", "computers")
                ));
            } else {
                plan.set_css_classes(&["dim-label"]);
                plan.set_label(&parts.join(" · "));
            }
            plan.set_visible(!chosen.is_empty());
            go.set_sensitive(!chosen.is_empty() && !blocked);
        }
    };
    update();
    for (_, c) in &checks {
        let update = update.clone();
        c.connect_toggled(move |_| update());
    }

    let (dialog, pages, busy_text) = (p.dialog.clone(), p.pages.clone(), p.busy_text.clone());
    let ui0 = ui.clone();
    go.connect_clicked(move |_| {
        let chosen: Vec<String> = checks.iter().filter(|(_, c)| c.is_active()).map(|(r, _)| r.clone()).collect();
        if let Some(r) = chosen.first() {
            ui0.set_last_room(r);
        }
        let req = DeployRequest {
            vm: vm.clone(),
            version: v.version,
            rooms: chosen,
            reboot_now: when_row.selected() == 1,
            test_first: test_first.is_active(),
            remove_old: remove_old.is_active(),
        };
        pages.set_visible_child_name("busy");
        busy_text.set_label("Starting…");
        problem.widget.set_visible(false);
        let (ui, vm, pages, dialog) = (ui0.clone(), vm.clone(), pages.clone(), dialog.clone());
        let problem = ProblemBox { widget: problem.widget.clone(), title: problem.title.clone(), text: problem.text.clone() };
        glib::spawn_future_local(async move {
            let r = match ui.client() {
                Ok(c) => run(async move { c.deploy(req).await }).await,
                Err(e) => Err(e),
            };
            match r {
                Ok(d) => {
                    // Follow it on the Deployments page, with its progress on top.
                    dialog.close();
                    ui.show_page("jobs");
                    let _ = ui.reload().await;
                    progress_dialog(ui, d.id);
                }
                Err(e) => {
                    pages.set_visible_child_name("form");
                    problem.show(&vm, &e);
                }
            }
        });
    });
    p.dialog.present(Some(&ui.window));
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
    } else if msg.contains("no longer keeps") {
        "This snapshot can’t be sent any more".to_string()
    } else {
        "Something went wrong".to_string()
    };
    (title, msg)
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

/// `target`: "<vm>@<version>".
fn delete_version(ui: Rc<Ui>, target: String) {
    let Some((vm, v)) = target.split_once('@') else { return };
    let Ok(version) = v.parse::<u32>() else { return };
    let have = ui.data(|d| d.versions.iter().find(|x| x.vm == vm && x.version == version).map(|x| x.computers_have)).unwrap_or(0);
    let title = ui
        .data(|d| d.versions.iter().find(|x| x.vm == vm && x.version == version).map(|x| x.name.clone()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("Snapshot {version}"));
    let mut body = format!(
        "Deletes the copy of {vm}’s disk, so it can’t be restored or deployed any more."
    );
    if have > 0 {
        body += &format!(
            " The {} that have it keep it.",
            if have == 1 { "computer".to_string() } else { format!("{have} computers") }
        );
    }
    let (ui2, vm) = (ui.clone(), vm.to_string());
    crate::actions::confirm(&ui, &format!("Delete “{title}”?"), &body, ("delete", "_Delete"), true, None, move || {
        let (ui, vm) = (ui2.clone(), vm.clone());
        glib::spawn_future_local(async move {
            let Ok(c) = ui.client() else { return };
            let n = vm.clone();
            match run(async move { c.delete_version(&n, version).await }).await {
                Ok(()) => {
                    ui.toast(format!("Deleted the snapshot of {vm}"));
                    let _ = ui.reload().await;
                }
                Err(e) => ui.error("Couldn’t delete the snapshot", &e),
            }
        });
    });
}

fn go_back(ui: Rc<Ui>, room: String) {
    let body = format!(
        "Every computer in {room} goes back to the system it ran before the last deploy, and restarts. \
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
                    let _ = ui.reload().await;
                    if jobs.is_empty() {
                        // A saved version: it goes as a deploy.
                        if let Some(d) = ui.data(|x| x.deploys.first().cloned()) {
                            ui.show_page("jobs");
                            progress_dialog(ui.clone(), d.id);
                        }
                    } else {
                        ui.toast(format!("{r}: going back on {} computers", jobs.len()));
                    }
                }
                Err(e) => ui.error("Couldn’t go back", &e),
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use blankonlabs_proto::Facts;

    fn node(images: &[&str]) -> NodeInfo {
        NodeInfo {
            facts: Some(Facts { images: images.iter().map(|s| s.to_string()).collect(), ..Default::default() }),
            ..Default::default()
        }
    }

    #[test]
    fn counts_routes() {
        let (a, b, c) = (node(&["vm-v2", "vm-v3"]), node(&["vm-v2"]), node(&[]));
        let nodes = vec![&a, &b, &c];
        assert_eq!(routes(&nodes, "vm-v3", Some("vm-v2")), Routes { has: 1, changes: 1, whole: 1 });
        assert_eq!(routes(&nodes, "vm-v3", None), Routes { has: 1, changes: 0, whole: 2 });
    }

    #[test]
    fn picks_versions_to_show() {
        let v = |version, state: VersionState, available, have| VersionInfo {
            vm: "vm".into(),
            version,
            state: state as i32,
            available,
            computers_have: have,
            ..Default::default()
        };
        let all = vec![
            v(5, VersionState::Failed, false, 0),
            v(4, VersionState::Ready, true, 0),
            v(3, VersionState::Failed, false, 0),
            v(2, VersionState::Ready, false, 3),
            v(1, VersionState::Ready, false, 0),
        ];
        let shown: Vec<u32> = shown_versions(&all, "vm").iter().map(|v| v.version).collect();
        assert_eq!(shown, vec![5, 4, 2]);
        assert_eq!(mb(338_000_000), "338 MB");
        assert_eq!(mb(3_400_000_000), "3.4 GB");
    }
}
