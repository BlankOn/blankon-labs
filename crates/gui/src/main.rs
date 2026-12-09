//! blankonlabs: the BlankOn Labs desktop app for teachers and admins.
//!
//! Talks to blankonlabs-masterd over its admin socket ($BLANKONLABS_MASTER_SOCKET or
//! /run/blankonlabs-master/blankonlabs-master.sock).

mod actions;
mod deploy;
mod fmt;
mod rt;
mod ui;
mod vms;
mod vnc;

use adw::prelude::*;
use gtk::{gio, glib};

const APP_ID: &str = "org.blankonlabs.Master";

const CSS: &str = "
.status-dot {
  min-width: 10px;
  min-height: 10px;
  border-radius: 999px;
  background: alpha(currentColor, 0.25);
  margin: 0 4px;
}
.status-dot.online { background: var(--success-bg-color, #2ec27e); }
.status-dot.busy { background: var(--warning-bg-color, #e5a50a); }
.status-dot.problem { background: var(--error-bg-color, #e01b24); }
.vm-item {
  padding: 18px;
  border: 1px solid alpha(currentColor, 0.15);
  border-radius: 16px;
  background: alpha(currentColor, 0.03);
}
progressbar.deploying > trough > progress {
  background-color: var(--success-bg-color, #2ec27e);
}
progressbar.usage > trough { min-width: 44px; }
progressbar.usage > trough, progressbar.usage > trough > progress { min-height: 6px; border-radius: 3px; }
progressbar.usage.low > trough > progress { background-color: #2ec27e; }
progressbar.usage.mid > trough > progress { background-color: #e66100; }
progressbar.usage.high > trough > progress { background-color: #e01b24; }
.tag-warning {
  font-size: smaller;
  font-weight: bold;
  padding: 2px 8px;
  border-radius: 999px;
  color: var(--warning-fg-color, #000);
  background: var(--warning-bg-color, #e5a50a);
}
.activity {
  font-size: smaller;
  font-weight: bold;
  color: var(--accent-color, #3584e4);
}
.pin-code { font-family: monospace; font-size: 3.2em; font-weight: 800; letter-spacing: 6px; }
.deploy-problem { padding: 12px; }
.install-note {
  padding: 12px;
  border-radius: 12px;
  background: alpha(var(--warning-bg-color, #e5a50a), 0.18);
  border: 1px solid alpha(var(--warning-bg-color, #e5a50a), 0.5);
}
.command {
  padding: 12px;
  border-radius: 12px;
  background: var(--card-bg-color, alpha(currentColor, 0.08));
}
";

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|_| {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
    });
    app.connect_activate(|app| {
        if let Some(w) = app.active_window() {
            w.present();
            return;
        }
        let ui = ui::build(app);
        ui.window.present();
    });

    let about = gio::SimpleAction::new("about", None);
    about.connect_activate(glib::clone!(
        #[weak]
        app,
        move |_, _| {
            let d = adw::AboutDialog::builder()
                .application_name("BlankOn Labs")
                .application_icon("computer")
                .version(env!("CARGO_PKG_VERSION"))
                .comments("Manage the computers in your school’s labs.")
                .license_type(gtk::License::Gpl30)
                .developer_name("Herpiko Dwi Aguno")
                .website("https://github.com/BlankOn/blankon-labs")
                .build();
            d.add_credit_section(Some("Authors"), &["Herpiko Dwi Aguno <herpiko@gmail.com>"]);
            d.present(app.active_window().as_ref());
        }
    ));
    app.add_action(&about);
    let quit = gio::SimpleAction::new("quit", None);
    quit.connect_activate(glib::clone!(
        #[weak]
        app,
        move |_, _| app.quit()
    ));
    app.add_action(&quit);
    app.set_accels_for_action("app.quit", &["<Control>q"]);
    app.set_accels_for_action("window.close", &["<Control>w"]);
    app.set_accels_for_action("win.refresh", &["<Control>r", "F5"]);
    app.set_accels_for_action("win.add-computer", &["<Control>n"]);

    app.run()
}
