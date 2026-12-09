//! Shows a VNC server listening on a Unix socket (e.g. QEMU `-vnc unix:PATH`).
//!
//!     cargo run -p blankonlabs-master --example vncview -- /path/to/vnc.sock

#[allow(dead_code)]
#[path = "../src/rt.rs"]
mod rt;
#[allow(dead_code)]
#[path = "../src/vnc.rs"]
mod vnc;

use gtk::prelude::*;
use gtk::{gio, glib};

fn main() -> glib::ExitCode {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: vncview <vnc socket path>");
        return glib::ExitCode::FAILURE;
    };
    let app = gtk::Application::new(None::<&str>, gio::ApplicationFlags::NON_UNIQUE);
    app.connect_activate(move |app| build(app, path.clone()));
    app.run_with_args::<&str>(&[])
}

fn build(app: &gtk::Application, path: String) {
    let view = vnc::VncView::new();
    let status = gtk::Label::new(Some("Connecting…"));
    let cad = gtk::Button::with_label("Ctrl+Alt+Del");
    cad.connect_clicked(glib::clone!(
        #[strong]
        view,
        move |_| view.send_ctrl_alt_del()
    ));
    let header = gtk::HeaderBar::new();
    header.pack_start(&cad);
    header.pack_end(&status);

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("VNC")
        .default_width(900)
        .default_height(680)
        .child(&view.widget())
        .build();
    window.set_titlebar(Some(&header));

    view.connect_closed(glib::clone!(
        #[weak]
        status,
        move |err| status.set_label(&match err {
            None => "Disconnected".to_string(),
            Some(e) => format!("Error: {e}"),
        })
    ));

    window.present();
    view.widget().grab_focus();

    glib::spawn_future_local(async move {
        let p = path.clone();
        match rt::run(async move { Ok(tokio::net::UnixStream::connect(p).await?) }).await {
            Ok(stream) => {
                view.connect(stream);
                // Show the size once the first frame is in.
                glib::timeout_add_local(std::time::Duration::from_millis(500), move || {
                    if let Some((w, h)) = view.screen_size() {
                        status.set_label(&format!("{w}×{h}"));
                    }
                    glib::ControlFlow::Continue
                });
            }
            Err(e) => status.set_label(&format!("Error: {e:#}")),
        }
    });
}
