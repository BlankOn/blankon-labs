//! The Virtual Machines page: VMs on the master for preparing lab images by
//! hand, their disk-only snapshots, and a window with a VM's screen.

use crate::rt::run;
use crate::ui::Ui;
use crate::vnc::VncView;
use adw::prelude::*;
use gtk::{gio, glib};
use blankonlabs_proto::vm_action_request::Action;
use blankonlabs_proto::{CreateVmRequest, DeployInfo, VersionInfo, VersionState, VmInfo, VmState};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

thread_local! {
    /// Open screen windows, one per VM.
    static SCREENS: RefCell<HashMap<String, adw::Window>> = RefCell::new(HashMap::new());
}

pub fn install(ui: &Rc<Ui>) {
    plain(ui, "vm-new", new_vm);
    with_name(ui, "vm-start", start);
    with_name(ui, "vm-shutdown", |ui, n| action(ui, n, Action::Shutdown, "Couldn’t shut down"));
    with_name(ui, "vm-force-off", force_off);
    with_name(ui, "vm-delete", delete_vm);
    with_name(ui, "vm-rename", rename_vm);
    with_name(ui, "vm-screen", open_screen);
    // One kind of snapshot: a copy of the disk that is also a version to deploy.
    with_name(ui, "vm-snapshot", crate::deploy::save_dialog);
    with_name(ui, "vm-iso", choose_iso);
    with_name(ui, "vm-eject", |ui, n| set_iso(ui, n, String::new()));
    // Target: "<vm>/<snapshot id>".
    with_name(ui, "snapshot-restore", restore_snapshot);
    with_name(ui, "snapshot-delete", delete_snapshot);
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

fn state_text(s: VmState) -> &'static str {
    match s {
        VmState::Off | VmState::Unspecified => "Off",
        VmState::Starting => "Starting…",
        VmState::Running => "Running",
        VmState::Paused => "Paused",
        VmState::Stopping => "Shutting down…",
    }
}

fn gb(bytes: u64) -> String {
    let g = bytes as f64 / 1e9;
    if g < 10.0 {
        format!("{g:.1} GB")
    } else {
        format!("{g:.0} GB")
    }
}

/// "4 CPUs\n8 GB memory\n40 GB storage (10 GB used)".
fn specs(v: &VmInfo) -> String {
    let mem = if v.memory_mb.is_multiple_of(1024) { format!("{} GB", v.memory_mb / 1024) } else { format!("{} MB", v.memory_mb) };
    format!(
        "{} CPU{}\n{mem} memory\n{} GB storage ({} used)",
        v.cpus,
        if v.cpus == 1 { "" } else { "s" },
        v.disk_gb,
        gb(v.disk_used_bytes)
    )
}

/// The VM's dot: green running, grey off, amber in between, red a problem.
fn dot_class(v: &VmInfo, problem: bool) -> &'static str {
    if problem {
        return "problem";
    }
    match v.state() {
        VmState::Running => "online",
        VmState::Starting | VmState::Stopping | VmState::Paused => "busy",
        VmState::Off | VmState::Unspecified => "",
    }
}

fn when(t: i64) -> String {
    glib::DateTime::from_unix_local(t)
        .and_then(|d| d.format("%e %b, %H:%M"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn flat_button(label: &str, action: &str, target: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(label)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .action_name(action)
        .action_target(&target.to_variant())
        .build()
}

fn trash_button(tooltip: &str, action: &str, target: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name("user-trash-symbolic")
        .tooltip_text(tooltip)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .action_name(action)
        .action_target(&target.to_variant())
        .build()
}

fn item(label: &str, action: &str, target: &str) -> gio::MenuItem {
    let i = gio::MenuItem::new(Some(label), None);
    i.set_action_and_target_value(Some(action), Some(&target.to_variant()));
    i
}

/// What the page shows depends on this; it is rebuilt only when it changes
/// (so an open menu survives unrelated updates).
pub fn shape(vms: &[VmInfo], deploys: &[DeployInfo], versions: &[VersionInfo]) -> String {
    vms.iter()
        .map(|v| {
            let snaps: Vec<&str> = v.snapshots.iter().map(|s| s.id.as_str()).collect();
            let d = crate::deploy::latest(deploys, &v.name).map(|d| format!("{}:{:?}", d.id, d.state()));
            let d = format!("{d:?}{:?}", deploying(deploys, &v.name));
            // Saving progress is updated in place; the rest rebuilds.
            let vs: Vec<String> = listed_versions(versions, v)
                .iter()
                .map(|x| format!("{}:{}:{}:{}:{}:{}", x.version, x.state, x.available, x.computers_have, x.computers_running, x.rooms_running.join("+")))
                .collect();
            format!(
                "{}|{}|{}|{}|{}|{}|{}|{:?}|{}",
                v.name,
                v.state,
                v.iso,
                v.memory_mb,
                v.disk_gb,
                snaps.join(","),
                v.busy,
                d,
                vs.join(",")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Deploy status rows, updated in place as progress comes in.
struct DeployRow {
    id: i64,
    row: adw::ActionRow,
    bar: gtk::ProgressBar,
}

/// Rows of versions being saved, updated in place.
struct VersionRow {
    vm: String,
    version: u32,
    row: adw::ActionRow,
    bar: gtk::ProgressBar,
}

thread_local! {
    static DEPLOY_ROWS: RefCell<Vec<DeployRow>> = const { RefCell::new(Vec::new()) };
    static VERSION_ROWS: RefCell<Vec<VersionRow>> = const { RefCell::new(Vec::new()) };
}

pub fn update_versions(versions: &[VersionInfo]) {
    VERSION_ROWS.with(|rows| {
        for r in rows.borrow().iter() {
            if let Some(v) = versions.iter().find(|v| v.vm == r.vm && v.version == r.version) {
                r.row.set_subtitle(&crate::deploy::version_subtitle(v));
                r.bar.set_fraction(f64::from(v.percent.min(100)) / 100.0);
            }
        }
    });
}

pub fn update_deploys(deploys: &[DeployInfo]) {
    DEPLOY_ROWS.with(|rows| {
        for r in rows.borrow().iter() {
            if let Some(d) = deploys.iter().find(|d| d.id == r.id) {
                r.row.set_title(&crate::deploy::state_title(d));
                r.row.set_subtitle(&crate::deploy::summary(d));
                r.bar.set_fraction(f64::from(d.percent.min(100)) / 100.0);
                r.bar.set_visible(crate::deploy::is_active(d));
            }
        }
    });
}

pub fn render(container: &gtk::Box, vms: &[VmInfo], deploys: &[DeployInfo], versions: &[VersionInfo]) {
    DEPLOY_ROWS.with(|r| r.borrow_mut().clear());
    VERSION_ROWS.with(|r| r.borrow_mut().clear());
    while let Some(c) = container.first_child() {
        container.remove(&c);
    }
    if vms.is_empty() {
        let add = gtk::Button::builder()
            .label("New Virtual Machine")
            .action_name("win.vm-new")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        container.append(
            &adw::StatusPage::builder()
                .icon_name("computer-symbolic")
                .title("No Virtual Machines")
                .description(
                    "Prepare a lab computer by hand in a virtual machine: install software, set up the desktop, \
                     and take snapshots to undo mistakes.",
                )
                .child(&add)
                .vexpand(true)
                .build(),
        );
        return;
    }
    for v in vms {
        container.append(&vm_group(
            v,
            crate::deploy::latest(deploys, &v.name),
            listed_versions(versions, v),
            deploying(deploys, &v.name),
        ));
    }
}

/// The versions a VM's frame lists: those worth deploying, and every saved
/// one whose snapshot is still there. A snapshot is listed as its version
/// either way, so it never looks like a plain snapshot because its version
/// can no longer be deployed.
fn listed_versions(versions: &[VersionInfo], v: &VmInfo) -> Vec<VersionInfo> {
    let mut out = crate::deploy::shown_versions(versions, &v.name);
    for x in versions.iter().filter(|x| x.vm == v.name && x.state() == VersionState::Ready) {
        let has_snapshot = v.snapshots.iter().any(|s| s.id == x.snapshot_id);
        if has_snapshot && !out.iter().any(|o| o.version == x.version) {
            out.push(x.clone());
        }
    }
    out
}

/// Versions of a VM that a deploy is sending right now: (version, deploy id).
fn deploying(deploys: &[DeployInfo], vm: &str) -> Vec<(u32, i64)> {
    deploys.iter().filter(|d| d.vm == vm && crate::deploy::is_active(d)).map(|d| (d.version, d.id)).collect()
}

/// A bar that keeps moving while it is shown: something is going on, with
/// no end to measure.
fn busy_bar() -> gtk::ProgressBar {
    let bar = gtk::ProgressBar::builder().valign(gtk::Align::Center).width_request(90).css_classes(["deploying"]).build();
    bar.set_pulse_step(0.08);
    let weak = bar.downgrade();
    glib::timeout_add_local(std::time::Duration::from_millis(60), move || match weak.upgrade() {
        // Stops with the row (rows are rebuilt when something changes).
        Some(bar) if bar.parent().is_some() || bar.root().is_none() => {
            bar.pulse();
            glib::ControlFlow::Continue
        }
        _ => glib::ControlFlow::Break,
    });
    bar
}

fn vm_group(v: &VmInfo, deploy: Option<DeployInfo>, versions: Vec<VersionInfo>, deploying: Vec<(u32, i64)>) -> gtk::Box {
    let name = v.name.as_str();
    // A message under the specs: what the master is doing with it, or why
    // the newest version failed.
    let failed = versions.first().filter(|x| x.state() == VersionState::Failed).map(|x| format!("Version {} couldn’t be saved: {}", x.version, x.message));
    let message = if !v.busy.is_empty() { Some((v.busy.clone(), false)) } else { failed.map(|m| (m, true)) };
    let problem = message.as_ref().is_some_and(|(_, bad)| *bad);

    let title_line = gtk::Box::builder().spacing(8).build();
    title_line.append(
        &gtk::Label::builder()
            .label(title_of(v))
            .xalign(0.0)
            .wrap(true)
            .css_classes(["title-4"])
            .tooltip_text(format!("Id: {name}"))
            .build(),
    );
    let dot = gtk::Box::builder().valign(gtk::Align::Center).css_classes(["status-dot"]).build();
    let cls = dot_class(v, problem);
    if !cls.is_empty() {
        dot.add_css_class(cls);
    }
    title_line.append(&dot);
    title_line.append(&gtk::Label::builder().label(state_text(v.state())).css_classes(["dim-label"]).build());
    let info = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(4).hexpand(true).build();
    info.append(&title_line);
    info.append(&gtk::Label::builder().label(specs(v)).xalign(0.0).css_classes(["dim-label"]).build());
    if let Some((text, bad)) = &message {
        info.append(
            &gtk::Label::builder()
                .label(text)
                .xalign(0.0)
                .wrap(true)
                .css_classes([if *bad { "error" } else { "warning" }])
                .build(),
        );
    }
    let header = gtk::Box::builder().spacing(12).build();
    header.append(&info);

    let group = adw::PreferencesGroup::new();
    let suffix = gtk::Box::builder().spacing(6).valign(gtk::Align::Start).build();
    let saving = versions.iter().any(|x| x.state() == VersionState::Saving);
    suffix.append(
        &gtk::Button::builder()
            .label("Take Snapshot")
            .tooltip_text("Keep the VM as it is now: to restore it later, and to deploy to rooms")
            .action_name("win.vm-save")
            .action_target(&name.to_variant())
            .sensitive(v.busy.is_empty() && !saving)
            .build(),
    );
    match v.state() {
        VmState::Off | VmState::Unspecified => suffix.append(
            &gtk::Button::builder()
                .label("Start")
                .action_name("win.vm-start")
                .action_target(&name.to_variant())
                .css_classes(["suggested-action"])
                .build(),
        ),
        VmState::Starting | VmState::Stopping => suffix.append(&adw::Spinner::new()),
        VmState::Running | VmState::Paused => suffix.append(
            &gtk::Button::builder()
                .label("Open Screen")
                .action_name("win.vm-screen")
                .action_target(&name.to_variant())
                .css_classes(["suggested-action"])
                .build(),
        ),
    }
    let off = matches!(v.state(), VmState::Off | VmState::Unspecified);
    let menu = gio::Menu::new();
    if !off {
        let power = gio::Menu::new();
        power.append_item(&item("_Shut Down", "win.vm-shutdown", name));
        power.append_item(&item("_Force Off…", "win.vm-force-off", name));
        menu.append_section(None, &power);
    }
    let media = gio::Menu::new();
    media.append_item(&item("_Insert Installer ISO…", "win.vm-iso", name));
    if !v.iso.is_empty() {
        media.append_item(&item("_Eject ISO", "win.vm-eject", name));
    }
    menu.append_section(None, &media);
    let edit = gio::Menu::new();
    edit.append_item(&item("_Rename…", "win.vm-rename", name));
    menu.append_section(None, &edit);
    if off {
        let danger = gio::Menu::new();
        danger.append_item(&item("_Delete…", "win.vm-delete", name));
        menu.append_section(None, &danger);
    }
    suffix.append(
        &gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .menu_model(&menu)
            .tooltip_text("More")
            .css_classes(["flat"])
            .build(),
    );
    header.append(&suffix);

    // A finished deploy is on the Deployments page; here only one that is
    // going on or failed.
    if let Some(d) = deploy.filter(|d| d.state() != blankonlabs_proto::DeployState::Done) {
        let row = adw::ActionRow::builder()
            .title(crate::deploy::state_title(&d))
            .subtitle(crate::deploy::summary(&d))
            .subtitle_lines(2)
            .activatable(true)
            .action_name("win.deploy-show")
            .action_target(&d.id.to_string().to_variant())
            .use_markup(false)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("send-to-symbolic"));
        let bar = gtk::ProgressBar::builder().valign(gtk::Align::Center).width_request(90).build();
        bar.set_fraction(f64::from(d.percent.min(100)) / 100.0);
        bar.set_visible(crate::deploy::is_active(&d));
        row.add_suffix(&bar);
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        group.add(&row);
        DEPLOY_ROWS.with(|r| r.borrow_mut().push(DeployRow { id: d.id, row, bar }));
    }

    if !v.iso.is_empty() {
        let file = std::path::Path::new(&v.iso).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        let row = adw::ActionRow::builder()
            .title("Installer ISO")
            .subtitle(if file.is_empty() { v.iso.clone() } else { file })
            .use_markup(false)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("media-optical-symbolic"));
        row.add_suffix(
            &gtk::Button::builder()
                .label("Eject")
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .action_name("win.vm-eject")
                .action_target(&name.to_variant())
                .build(),
        );
        group.add(&row);
    }

    // Snapshots, newest first: each is a copy of the disk (Restore) and,
    // when it was saved as a version, something to deploy.
    let linked: Vec<&str> = versions.iter().map(|x| x.snapshot_id.as_str()).filter(|id| !id.is_empty()).collect();
    let mut items: Vec<(i64, gtk::Widget)> = Vec::new();
    for x in &versions {
        let title = if x.name.is_empty() { format!("Snapshot {}", x.version) } else { x.name.clone() };
        // The size of the snapshot when there is one, as on the other
        // snapshot rows; else of what computers download.
        let snapshot = v.snapshots.iter().find(|s| s.id == x.snapshot_id);
        let subtitle = match snapshot {
            Some(s) if x.state() == VersionState::Ready => crate::deploy::version_subtitle_sized(x, gb(s.size_bytes)),
            _ => crate::deploy::version_subtitle(x),
        };
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(subtitle)
            .subtitle_lines(2)
            .use_markup(false)
            .build();
        let icon = match x.state() {
            VersionState::Failed => "dialog-warning-symbolic",
            _ => "camera-photo-symbolic",
        };
        row.add_prefix(&gtk::Image::from_icon_name(icon));
        if x.state() == VersionState::Saving {
            let bar = gtk::ProgressBar::builder().valign(gtk::Align::Center).width_request(90).build();
            bar.set_fraction(f64::from(x.percent.min(100)) / 100.0);
            row.add_suffix(&bar);
            VERSION_ROWS.with(|r| {
                r.borrow_mut().push(VersionRow { vm: x.vm.clone(), version: x.version, row: row.clone(), bar })
            });
        } else if let Some((_, deploy_id)) = deploying.iter().find(|(version, _)| *version == x.version) {
            // In use: it can't be deleted or deployed again until the deploy
            // is over (or stopped, on the Deployments page).
            row.add_suffix(&busy_bar());
            let b = flat_button("Being deployed", "win.deploy-show", &deploy_id.to_string());
            b.set_tooltip_text(Some("This snapshot is being sent to computers. Show the deploy; it can be stopped on the Deployments page."));
            row.add_suffix(&b);
        } else {
            if snapshot.is_some() {
                row.add_suffix(&flat_button("Restore", "win.snapshot-restore", &format!("{name}/{}", x.snapshot_id)));
            }
            if x.state() == VersionState::Ready && (x.available || x.computers_have > 0) {
                row.add_suffix(&flat_button("Deploy", "win.vm-deploy", &format!("{name}@{}", x.version)));
            }
            row.add_suffix(&trash_button("Delete Snapshot", "win.version-delete", &format!("{name}@{}", x.version)));
        }
        items.push((x.created_at, row.upcast()));
    }
    // Snapshots taken before snapshots were also versions: Restore only.
    for s in v.snapshots.iter().filter(|s| !linked.contains(&s.id.as_str())) {
        let target = format!("{name}/{}", s.id);
        let row = adw::ActionRow::builder()
            .title(&s.label)
            .subtitle(format!(
                "{} · {}{}",
                when(s.created),
                gb(s.size_bytes),
                if s.consistent { "" } else { " · may miss the last seconds of changes" }
            ))
            .use_markup(false)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("camera-photo-symbolic"));
        row.add_suffix(&flat_button("Restore", "win.snapshot-restore", &target));
        row.add_suffix(&trash_button("Delete Snapshot", "win.snapshot-delete", &target));
        items.push((s.created, row.upcast()));
    }
    items.sort_by_key(|i| std::cmp::Reverse(i.0));
    for (_, w) in items {
        group.add(&w);
    }

    // Each VM in its own frame, so one VM's rows don't run into the next.
    let section = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).css_classes(["vm-item"]).build();
    section.append(&header);
    section.append(&group);
    section
}

// ------------------------------------------------------------------ actions

fn call<F, Fut, T>(ui: &Rc<Ui>, what: &'static str, f: F, done: impl FnOnce(&Rc<Ui>, T) + 'static)
where
    F: FnOnce(blankonlabs_client::Client) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
    T: Send + 'static,
{
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        let c = match ui.client() {
            Ok(c) => c,
            Err(e) => return ui.error(what, &e),
        };
        match run(f(c)).await {
            Ok(v) => done(&ui, v),
            Err(e) => ui.error(what, &e),
        }
    });
}

fn action(ui: Rc<Ui>, name: String, a: Action, what: &'static str) {
    call(&ui, what, move |c| async move { c.vm_action(&name, a).await }, |_, _| {});
}

/// Starts the VM and shows its screen right away.
fn start(ui: Rc<Ui>, name: String) {
    let n = name.clone();
    call(&ui, "Couldn’t start", move |c| async move { c.vm_action(&n, Action::Start).await }, move |ui, _| {
        open_screen(ui.clone(), name)
    });
}

fn vm(ui: &Ui, name: &str) -> Option<VmInfo> {
    ui.data(|d| d.vms.iter().find(|v| v.name == name).cloned())
}

fn force_off(ui: Rc<Ui>, name: String) {
    let ui2 = ui.clone();
    let n2 = name.clone();
    crate::actions::confirm(
        &ui,
        &format!("Force {name} Off?"),
        "Like pulling the plug: unsaved work in the virtual machine is lost, and its disk may need checking at the next start.",
        ("off", "_Force Off"),
        true,
        None,
        move || action(ui2.clone(), n2.clone(), Action::ForceOff, "Couldn’t force off"),
    );
}

/// The name people see.
pub fn title_of(v: &VmInfo) -> String {
    if v.title.is_empty() { v.name.clone() } else { v.title.clone() }
}

/// The name people see of the VM with this id.
pub fn vm_title(ui: &Ui, name: &str) -> String {
    ui.data(|d| d.vms.iter().find(|v| v.name == name).map(title_of)).unwrap_or_else(|| name.to_string())
}

fn rename_vm(ui: Rc<Ui>, name: String) {
    let entry = adw::EntryRow::builder().title("Name").text(vm_title(&ui, &name)).build();
    let list = gtk::ListBox::builder().css_classes(["boxed-list"]).selection_mode(gtk::SelectionMode::None).build();
    list.append(&entry);
    let ui2 = ui.clone();
    let e2 = entry.clone();
    let d = crate::actions::confirm(
        &ui,
        "Rename VM",
        "Spaces and other characters are fine.",
        ("rename", "_Rename"),
        false,
        Some(list.upcast_ref()),
        move || {
            let (n, t) = (name.clone(), e2.text().trim().to_string());
            call(&ui2, "Couldn’t rename", move |c| async move { c.rename_vm(&n, &t).await }, |ui, ()| {
                ui.toast("Renamed");
            });
        },
    );
    entry.connect_changed({
        let d = d.clone();
        move |e| d.set_response_enabled("rename", !e.text().trim().is_empty())
    });
    entry.grab_focus();
}

fn delete_vm(ui: Rc<Ui>, name: String) {
    let snaps = vm(&ui, &name).map(|v| v.snapshots.len()).unwrap_or(0);
    let body = match snaps {
        0 => "Its disk is deleted. This can’t be undone.".to_string(),
        1 => "Its disk and its snapshot are deleted. This can’t be undone.".to_string(),
        n => format!("Its disk and its {n} snapshots are deleted. This can’t be undone."),
    };
    let ui2 = ui.clone();
    let n2 = name.clone();
    crate::actions::confirm(&ui, &format!("Delete {}?", vm_title(&ui, &name)), &body, ("delete", "_Delete"), true, None, move || {
        let n3 = n2.clone();
        call(&ui2, "Couldn’t delete", move |c| async move { c.vm_action(&n3, Action::Delete).await }, {
            let n = n2.clone();
            move |ui, _| ui.toast(format!("Deleted {n}"))
        });
    });
}

fn split_target(t: &str) -> Option<(String, String)> {
    let (vm, id) = t.split_once('/')?;
    Some((vm.to_string(), id.to_string()))
}

fn snapshot_label(ui: &Ui, vm_name: &str, id: &str) -> String {
    vm(ui, vm_name)
        .and_then(|v| v.snapshots.into_iter().find(|s| s.id == id))
        .map(|s| s.label)
        .unwrap_or_else(|| "this snapshot".into())
}

fn restore_snapshot(ui: Rc<Ui>, target: String) {
    let Some((name, id)) = split_target(&target) else { return };
    let label = snapshot_label(&ui, &name, &id);
    let running = vm(&ui, &name).is_some_and(|v| !matches!(v.state(), VmState::Off | VmState::Unspecified));
    let mut body = format!("The disk goes back to how it was at “{label}”. Changes made since then are lost.");
    if running {
        body += &format!("\n\n{name} is running: it is forced off first.");
    }
    let ui2 = ui.clone();
    crate::actions::confirm(&ui, &format!("Restore {name}?"), &body, ("restore", "_Restore"), true, None, move || {
        let (n, i) = (name.clone(), id.clone());
        call(
            &ui2,
            "Couldn’t restore",
            move |c| async move {
                if running {
                    c.vm_action(&n, Action::ForceOff).await?;
                }
                c.restore_snapshot(&n, &i).await
            },
            {
                let (n, l) = (name.clone(), label.clone());
                move |ui, _| ui.toast(format!("{n} is back at “{l}”"))
            },
        );
    });
}

fn delete_snapshot(ui: Rc<Ui>, target: String) {
    let Some((name, id)) = split_target(&target) else { return };
    let label = snapshot_label(&ui, &name, &id);
    let ui2 = ui.clone();
    crate::actions::confirm(
        &ui,
        &format!("Delete “{label}”?"),
        "The virtual machine can no longer go back to this snapshot.",
        ("delete", "_Delete"),
        true,
        None,
        move || {
            let (n, i) = (name.clone(), id.clone());
            call(&ui2, "Couldn’t delete the snapshot", move |c| async move { c.delete_snapshot(&n, &i).await }, |_, _| {});
        },
    );
}

/// The VM's screen window, if open and in front: dialogs about the VM open
/// over it.
pub fn screen_in_front(name: &str) -> Option<gtk::Widget> {
    SCREENS.with(|s| s.borrow().get(name).filter(|w| w.is_active()).map(|w| w.clone().upcast()))
}

fn set_iso(ui: Rc<Ui>, name: String, iso: String) {
    let ejecting = iso.is_empty();
    call(&ui, "Couldn’t change the ISO", move |c| async move { c.set_vm_iso(&name, &iso).await }, move |ui, _| {
        ui.toast(if ejecting { "ISO ejected; takes effect at the next start" } else { "ISO inserted; used at the next start" })
    });
}

fn iso_filter() -> gio::ListStore {
    let f = gtk::FileFilter::new();
    f.set_name(Some("Disc images (ISO)"));
    f.add_suffix("iso");
    let all = gtk::FileFilter::new();
    all.set_name(Some("All files"));
    all.add_pattern("*");
    let store = gio::ListStore::new::<gtk::FileFilter>();
    store.append(&f);
    store.append(&all);
    store
}

fn choose_iso(ui: Rc<Ui>, name: String) {
    let fd = gtk::FileDialog::builder().title("Choose an Installer ISO").filters(&iso_filter()).build();
    let ui2 = ui.clone();
    fd.open(Some(&ui.window), None::<&gio::Cancellable>, move |res| {
        let Ok(file) = res else { return };
        let Some(path) = file.path() else { return ui2.toast("Choose a file on this computer") };
        set_iso(ui2.clone(), name.clone(), path.to_string_lossy().into_owned());
    });
}

// ------------------------------------------------------------- new VM

fn new_vm(ui: Rc<Ui>) {
    let taken: Vec<String> = ui.data(|d| d.vms.iter().flat_map(|v| [v.name.to_lowercase(), v.title.to_lowercase()]).collect());
    let suggested =
        (1..100).map(|i| format!("Lab Image {i}")).find(|n| !taken.contains(&n.to_lowercase())).unwrap_or_default();
    let name = adw::EntryRow::builder().title("Name").text(&suggested).build();
    let memory = adw::SpinRow::with_range(1.0, 64.0, 1.0);
    memory.set_title("Memory (GB)");
    memory.set_value(4.0);
    let cpus = adw::SpinRow::with_range(1.0, 32.0, 1.0);
    cpus.set_title("Processors");
    cpus.set_value(2.0);
    let disk = adw::SpinRow::with_range(8.0, 2000.0, 1.0);
    disk.set_title("Disk (GB)");
    disk.set_value(40.0);
    let machine = adw::PreferencesGroup::new();
    for w in [name.upcast_ref::<gtk::Widget>(), memory.upcast_ref(), cpus.upcast_ref(), disk.upcast_ref()] {
        machine.add(w);
    }

    let source = adw::ComboRow::builder()
        .title("Start From")
        .model(&gtk::StringList::new(&["An installer ISO", "An existing disk image", "An empty disk"]))
        .build();
    let file_row = adw::ActionRow::builder().title("File").subtitle("None chosen").use_markup(false).build();
    let choose = gtk::Button::builder().label("Choose").valign(gtk::Align::Center).build();
    file_row.add_suffix(&choose);
    let start_group = adw::PreferencesGroup::new();
    start_group.add(&source);
    start_group.add(&file_row);

    // Capture finds the system on one btrfs filesystem (capture.rs:
    // NOT_BTRFS); an install that splits it can't be deployed.
    let note = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).css_classes(["install-note"]).build();
    let head = gtk::Box::builder().spacing(8).build();
    head.append(&gtk::Image::builder().icon_name("dialog-warning-symbolic").css_classes(["warning"]).build());
    head.append(&gtk::Label::builder().label("Install with btrfs").xalign(0.0).css_classes(["heading"]).build());
    note.append(&head);
    note.append(
        &gtk::Label::builder()
            .label(
                "When you install the system in this VM, choose btrfs for / and keep all its files in one \
                 partition: no separate /home or /var partition, no LVM, no disk encryption. Otherwise its \
                 snapshots can’t be deployed to the computers.",
            )
            .wrap(true)
            .xalign(0.0)
            .build(),
    );
    let note_group = adw::PreferencesGroup::new();
    note_group.add(&note);

    let page = adw::PreferencesPage::new();
    page.add(&machine);
    page.add(&start_group);
    page.add(&note_group);
    let create = gtk::Button::builder().label("_Create").use_underline(true).css_classes(["suggested-action"]).build();
    let header = adw::HeaderBar::builder().show_end_title_buttons(false).show_start_title_buttons(false).build();
    let cancel = gtk::Button::builder().label("_Cancel").use_underline(true).build();
    header.pack_start(&cancel);
    header.pack_end(&create);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title("New Virtual Machine")
        .content_width(480)
        .content_height(700)
        .child(&toolbar)
        .build();

    let chosen: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let validate = {
        let (name, source, chosen, create) = (name.clone(), source.clone(), chosen.clone(), create.clone());
        move || {
            let needs_file = source.selected() != 2;
            create.set_sensitive(!name.text().trim().is_empty() && (!needs_file || chosen.borrow().is_some()));
        }
    };
    validate();
    {
        let v = validate.clone();
        name.connect_changed(move |_| v());
    }
    {
        let (v, file_row, chosen) = (validate.clone(), file_row.clone(), chosen.clone());
        source.connect_selected_notify(move |s| {
            file_row.set_visible(s.selected() != 2);
            *chosen.borrow_mut() = None;
            file_row.set_subtitle("None chosen");
            v();
        });
    }
    {
        let (ui, source, file_row, chosen, v, dialog) =
            (ui.clone(), source.clone(), file_row.clone(), chosen.clone(), validate.clone(), dialog.clone());
        choose.connect_clicked(move |_| {
            let iso = source.selected() == 0;
            let fd = gtk::FileDialog::builder()
                .title(if iso { "Choose an Installer ISO" } else { "Choose a Disk Image" })
                .build();
            if iso {
                fd.set_filters(Some(&iso_filter()));
            }
            let (ui, file_row, chosen, v) = (ui.clone(), file_row.clone(), chosen.clone(), v.clone());
            let parent = dialog.root().and_downcast::<gtk::Window>();
            fd.open(parent.as_ref(), None::<&gio::Cancellable>, move |res| {
                let Ok(file) = res else { return };
                let Some(path) = file.path() else { return ui.toast("Choose a file on this computer") };
                let p = path.to_string_lossy().into_owned();
                file_row.set_subtitle(&p);
                *chosen.borrow_mut() = Some(p);
                v();
            });
        });
    }
    let d2 = dialog.clone();
    cancel.connect_clicked(move |_| {
        d2.close();
    });
    let d3 = dialog.clone();
    let ui_c = ui.clone();
    create.connect_clicked(move |b| {
        let ui = ui_c.clone();
        let file = chosen.borrow().clone().unwrap_or_default();
        let (iso, import_path) = match source.selected() {
            0 => (file, String::new()),
            1 => (String::new(), file),
            _ => (String::new(), String::new()),
        };
        let req = CreateVmRequest {
            name: String::new(),
            title: name.text().trim().to_string(),
            memory_mb: memory.value() as u32 * 1024,
            cpus: cpus.value() as u32,
            disk_gb: disk.value() as u32,
            iso,
            import_path,
        };
        let importing = !req.import_path.is_empty();
        b.set_sensitive(false);
        if importing {
            ui.toast("Copying the disk image; this can take a few minutes…");
        }
        let (d, b) = (d3.clone(), b.clone());
        let ui2 = ui.clone();
        glib::spawn_future_local(async move {
            let c = match ui2.client() {
                Ok(c) => c,
                Err(e) => return ui2.error("Couldn’t create", &e),
            };
            match run(async move { c.create_vm(req).await }).await {
                Ok(v) => {
                    d.close();
                    ui2.toast(format!("Created {}", v.title));
                }
                Err(e) => {
                    b.set_sensitive(true);
                    ui2.error("Couldn’t create", &e);
                }
            }
        });
    });
    dialog.present(Some(&ui.window));
}

// ------------------------------------------------------------- screen

fn open_screen(ui: Rc<Ui>, name: String) {
    if let Some(w) = SCREENS.with(|s| s.borrow().get(&name).cloned()) {
        w.present();
        return;
    }
    let view = Rc::new(VncView::new());
    let status = adw::StatusPage::builder().title("Connecting…").build();
    let connect_btn = gtk::Button::builder()
        .label("Start and Connect")
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .visible(false)
        .build();
    status.set_child(Some(&connect_btn));
    let stack = gtk::Stack::new();
    stack.add_named(&status, Some("status"));
    stack.add_named(&view.widget(), Some("screen"));

    let header = adw::HeaderBar::new();
    let snap = gtk::Button::builder()
        .icon_name("camera-photo-symbolic")
        .tooltip_text("Take Snapshot")
        .action_name("win.vm-snapshot")
        .action_target(&name.to_variant())
        .build();
    let cad = gtk::Button::builder().icon_name("input-keyboard-symbolic").tooltip_text("Send Ctrl+Alt+Del").build();
    let power = gio::Menu::new();
    power.append_item(&item("_Shut Down", "win.vm-shutdown", &name));
    power.append_item(&item("_Force Off…", "win.vm-force-off", &name));
    let power_btn = gtk::MenuButton::builder()
        .icon_name("system-shutdown-symbolic")
        .tooltip_text("Power")
        .menu_model(&power)
        .build();
    header.pack_start(&power_btn);
    header.pack_start(&cad);
    header.pack_end(&snap);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&stack));
    let window = adw::Window::builder()
        .title(format!("{} — BlankOn Labs", vm_title(&ui, &name)))
        .default_width(1100)
        .default_height(760)
        .content(&toolbar)
        .build();
    // The menu items and buttons use the main window's actions.
    window.insert_action_group("win", Some(&ui.window.clone().upcast::<gio::ActionGroup>()));
    SCREENS.with(|s| s.borrow_mut().insert(name.clone(), window.clone()));

    // Whether the VM's screen is showing, that is, the VM is on.
    let live = Rc::new(std::cell::Cell::new(false));
    let connect: Rc<dyn Fn(bool)> = {
        let (ui, name, view, stack, status, connect_btn, live) =
            (ui.clone(), name.clone(), view.clone(), stack.clone(), status.clone(), connect_btn.clone(), live.clone());
        Rc::new(move |start: bool| {
            let live = live.clone();
            status.set_title("Connecting…");
            status.set_description(None);
            connect_btn.set_visible(false);
            stack.set_visible_child_name("status");
            let (ui, name, view, stack, status, connect_btn) =
                (ui.clone(), name.clone(), view.clone(), stack.clone(), status.clone(), connect_btn.clone());
            glib::spawn_future_local(async move {
                let c = match ui.client() {
                    Ok(c) => c,
                    Err(e) => return status.set_description(Some(&glib::markup_escape_text(&format!("{e:#}")))),
                };
                let n = name.clone();
                let r = run(async move {
                    if start {
                        let off = c.vms().await?.iter().any(|v| v.name == n && v.state() == VmState::Off);
                        if off {
                            c.vm_action(&n, Action::Start).await?;
                        }
                    }
                    c.vm_display(&n).await
                })
                .await;
                match r {
                    Ok(stream) => {
                        view.connect(stream);
                        live.set(true);
                        stack.set_visible_child_name("screen");
                        view.widget().grab_focus();
                    }
                    Err(e) => {
                        status.set_title("The VM Isn’t Running");
                        status.set_description(Some(&glib::markup_escape_text(&format!("{e:#}"))));
                        connect_btn.set_visible(true);
                    }
                }
            });
        })
    };
    {
        let (stack, status, connect_btn, name) = (stack.clone(), status.clone(), connect_btn.clone(), vm_title(&ui, &name));
        let live = live.clone();
        view.connect_closed(move |err| {
            live.set(false);
            status.set_title(&format!("{name} Is Off"));
            status.set_description(err.as_deref().map(|e| glib::markup_escape_text(e).to_string()).as_deref());
            connect_btn.set_visible(true);
            stack.set_visible_child_name("status");
        });
    }
    {
        let c = connect.clone();
        connect_btn.connect_clicked(move |_| c(true));
    }
    {
        let view = view.clone();
        cad.connect_clicked(move |_| view.send_ctrl_alt_del());
    }
    {
        let (view, name, ui) = (view.clone(), name.clone(), ui.clone());
        // Set once the person has chosen what happens to the VM.
        let decided = Rc::new(std::cell::Cell::new(false));
        window.connect_close_request(move |window| {
            // A VM that is on keeps running without its window, which is
            // easy to forget: ask what should happen to it.
            if !decided.get() && live.get() {
                let d = adw::AlertDialog::builder()
                    .heading(format!("{} Is Still Running", vm_title(&ui, &name)))
                    .body(
                        "Minimize keeps it running with this window out of the way. Shut Down asks its system to turn off. \
                         Force Off is like pulling the plug: unsaved work in it is lost.",
                    )
                    .build();
                d.add_response("cancel", "_Cancel");
                d.add_response("force", "_Force Off");
                d.add_response("shutdown", "_Shut Down");
                d.add_response("minimize", "_Minimize");
                d.set_response_appearance("force", adw::ResponseAppearance::Destructive);
                d.set_response_appearance("minimize", adw::ResponseAppearance::Suggested);
                d.set_default_response(Some("minimize"));
                d.set_close_response("cancel");
                let (ui, name, decided, win) = (ui.clone(), name.clone(), decided.clone(), window.clone());
                d.connect_response(None, move |_, response| match response {
                    "minimize" => win.minimize(),
                    "shutdown" | "force" => {
                        let (a, what) = if response == "force" {
                            (Action::ForceOff, "Couldn’t force off")
                        } else {
                            (Action::Shutdown, "Couldn’t shut down")
                        };
                        action(ui.clone(), name.clone(), a, what);
                        decided.set(true);
                        win.close();
                    }
                    _ => {}
                });
                d.present(Some(window));
                return glib::Propagation::Stop;
            }
            view.disconnect();
            SCREENS.with(|s| s.borrow_mut().remove(&name));
            glib::Propagation::Proceed
        });
    }
    window.present();
    connect(false);
}
