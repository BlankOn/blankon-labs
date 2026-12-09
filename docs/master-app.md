# Master desktop app (Rust + GTK4 + libadwaita)

Status: brainstorming. This replaces the web UI from `design.md` and the
browser console from `vm-golden-image.md`. An earlier draft used GPUI; we
dropped it for GTK4 + libadwaita (see §6).

## 1. Decisions

- **Everything is written in Rust:** the agent, the master daemon, and the
  master GUI. One Cargo workspace shares the protocol, the job types, and the
  btrfs helpers.
- **The master UI is a native GTK4 + libadwaita app** (`gtk4-rs`,
  `libadwaita-rs`). It looks and behaves like a GNOME app and has no browser
  and no web UI.
- **Teachers use the app directly on the master PC.** It doesn't run on their
  own machines. This keeps the VM display local, which is the simplest and
  best-performing option (§3).
- The app **renders VM screens** and manages VM snapshots through its own GUI,
  like VirtualBox or GNOME Boxes.

## 2. The master is two processes, not one

A GUI can't be the whole master:

- nodes keep connecting, jobs keep running, and scheduled resets fire even
  when nobody has the app open;
- managing images needs root (mounting VM disks, `btrfs send`, loop devices),
  and a GUI should never run as root.

So:

```
 ┌───────────────────────────────┐        ┌──────────────────────────────────┐
 │ blankonlabs-master (GTK4 + libadwaita) │        │ blankonlabs-masterd (daemon, root)        │
 │ runs as the desktop user      │ ◀────▶ │ systemd service, always running  │
 │ room map, jobs, users         │  Unix  │ node connections (gRPC + mTLS)   │
 │ VM screen + snapshot UI       │ socket │ job queue, scheduler, SQLite     │
 │ image versions, deploy        │        │ VM lifecycle (QEMU via QMP)      │
 └───────────────────────────────┘        │ VM disks, capture, seal, send    │
                                          └──────────────────────────────────┘
```

- **`blankonlabs-masterd`** owns all state and does all privileged work. It is a
  systemd service and talks to the agents.
- **`blankonlabs-master`** is a client over a Unix socket on the same PC. It holds no
  state of its own.
- **`blankonlabs-ctl`** (CLI) is another client of the same API. It's useful for
  scripting and as a fallback.

**Many teachers, one PC.** Teachers take turns at the master PC. The app has
its own login screen: each teacher signs in with their master account (the
RBAC from design §10.1), and the OS desktop session can be one shared account.
Consequences:

- **Auto sign-out after idle time**, and a visible "Sign out" button, so the
  next teacher at the PC doesn't act as the previous one.
- A VM a teacher was editing **belongs to that teacher**. Another teacher who
  signs in can't open or change it, and sees only that it exists.
- Usually one teacher edits a VM at a time, so the master needs RAM for one
  or two running VMs, not ten.

## 3. Showing the VM screen

Because the app runs on the master PC, it can use **QEMU's D-Bus display**
(`-display dbus`). QEMU exports the screen, keyboard and mouse, audio,
clipboard, and USB redirection over D-Bus, with frames passed through shared
memory or DMA-BUF instead of being encoded as with VNC.

**Widget:** `rdw` ("remote desktop widgets"), a Rust GTK4 widget library from
the QEMU display maintainer, which includes a QEMU D-Bus display widget built
on the `qemu-display` crate. If it's mature enough, the VM screen is mostly
"drop in the widget". Its maturity is the first thing the spike must check.
Fallbacks:

- write our own widget with `qemu-display` (D-Bus client) and a
  `gtk::Picture` or custom widget fed with frames;
- VNC with the `gtk-vnc` widget, losing audio and USB redirection.

**GTK4 handles the frames well:** it can display DMA-BUF textures directly
(`GdkDmabufTexture`, GTK 4.14 and later), so frames can go from QEMU to the
screen without copying when the GPU allows it. Without a usable GPU, GTK falls
back to software rendering. That's slower, but it works.

**The app gets the display without root.** The daemon starts QEMU and owns it.
When the app opens a VM, the daemon asks QEMU (over QMP) for a new display
connection and passes the socket to the app over the Unix socket. The app
never talks to QMP and can't touch VMs it isn't allowed to see.

**Input:** handled by the widget: keyboard, absolute pointer (a USB tablet
device in the VM, so the mouse doesn't need grabbing), a keyboard-grab toggle,
and "send Ctrl+Alt+Del".

## 4. VM snapshots in the GUI

The VirtualBox model: a tree of snapshots per VM, with "take snapshot",
"restore", and "delete".

**VM disks are raw files on the master's btrfs, and a snapshot's disk part is
a reflink copy of the disk file** (`cp --reflink`, instant).

**Decision: snapshots save the disk only, never memory.**

- **Take a snapshot:** pause the VM, freeze the guest's filesystems
  (`qemu-guest-agent`), reflink-copy the disk file, thaw, and resume. The pause
  is well under a second, and the snapshot costs only the blocks that change
  afterwards.
- **Restore:** stop the VM, replace the disk file with the snapshot's copy,
  and boot again. Files and installed software return to the snapshot. Open
  apps and unsaved work are lost, as after a restart. The UI says so in the
  restore confirmation.
- **Close the editor or sign out:** the VM shuts down cleanly (ACPI shutdown,
  then a forced stop after a timeout). Next time it boots fresh with the work
  on disk intact. The app warns about this when closing.
- Nodes always boot fresh anyway, so images sent to nodes are unaffected by
  this choice.

Not storing memory keeps snapshots small and fast, and it keeps the VM disks
as plain raw files that the capture step can mount directly.

**Snapshot vs. image version.** These are different things in the UI:

- a **snapshot** is a private undo point while editing; it never leaves the
  master;
- an **image version** (`programming@v5`) is captured and sealed and can be
  deployed to nodes (vm-golden-image.md §3.3).

## 5. What the app shows

libadwaita gives the structure: `AdwNavigationSplitView` with a sidebar, and
`AdwToolbarView`, `AdwPreferencesPage`, `AdwToast`, and `AdwAlertDialog` for
confirmations.

- **Rooms:** a grid of node tiles per room, with online status, logged-in user,
  image version, and whether a job is running. Actions on a selection: lock,
  log out, reset, switch, power on and off.
- **Images:** image list → versions → each version's change report (packages,
  files, size). Buttons: Edit in VM, Deploy, Compare.
- **VM editor:** the VM screen, a header bar (start, stop, snapshot, restore,
  Ctrl+Alt+Del, keyboard grab, USB devices), and the snapshot tree in a side
  panel.
- **Users and classes:** class lists, create accounts on a room, reset
  passwords, CSV import.
- **Jobs:** live progress per node, streamed logs, and history.
- **Admin:** teacher accounts and roles, node enrollment approvals, the audit
  log.

### What it shows today

The list above was the plan. The app as built has a header with **+** (add
computers) and a dot for the master daemon (green: it answers; red: it
doesn't, with the reason in the tooltip; grey: connecting), and three tabs:

- **Labs:** one group per lab; its title row has **+** (a PIN for that lab)
  and a menu (reset, reboot, power off, go back). Each computer row shows a
  status dot, its address, who is logged in, short CPU and RAM bars
  (five-minute average; green below 60 %, orange to 84 %, red above) and an
  "Agent outdated" tag when its agent differs from the master's.
- **Virtual Machines:** each VM in its own frame with its snapshots. A
  snapshot is also the version that can be deployed: Restore, Deploy and
  delete per row; one that is being deployed shows a moving bar and a
  button to the deploy.
- **Deployments:** deploys (progress, **Stop** while going on, click for
  details), then recent jobs.

Snapshots are shown by "VM title — snapshot name" everywhere
(`gui/src/deploy.rs`, `image_label`); the ids (`<vm>-v<n>`) only appear in
`blankonlabs-ctl` and in messages written by agents.

## 6. Why GTK4 + libadwaita instead of GPUI

- **Mature and stable.** GTK4 and the `gtk4-rs` bindings have stable,
  versioned releases on crates.io. GPUI had no stable release and a
  changing API.
- **Full widget set.** Lists, grids, trees (`gtk::ListView`/`ColumnView`),
  text entries, dialogs, menus, and file choosers all exist already.
- **Works without a good GPU.** GTK4 uses OpenGL or Vulkan when it can and
  falls back to software rendering otherwise. The master PC's GPU is unknown,
  and GPUI needs Vulkan.
- **VM display widgets already exist** for GTK4 (`rdw`, `gtk-vnc`).
- **Accessibility and input methods** come with GTK.
- **Fits Debian and BlankOn.** GTK4 and libadwaita are packaged in Debian, so
  the app is a normal `.deb`.

Costs to keep in mind:

- GTK's object model in Rust (subclassing, signals, `glib::clone!`) has a
  learning curve. Consider `relm4`, an Elm-style framework over gtk4-rs, if
  it fits; otherwise use plain gtk4-rs with composite templates.
- GTK runs a GLib main loop while the daemon client uses `tokio`. Run tokio in
  its own thread and send results to the GTK thread through channels, or use
  `glib::MainContext::spawn_local` for async code that doesn't need tokio.
- libadwaita versions in Debian stable lag upstream. Target what the chosen
  Debian release ships.

## 7. Rust crates (first picks, to verify in the spike)

| Need | Crate |
|---|---|
| GUI | `gtk4`, `libadwaita` (maybe `relm4`) |
| VM display | `rdw` (QEMU D-Bus widget), `qemu-display`; `gtk-vnc` as a fallback |
| QEMU control | a QMP client crate, or a small one of our own (QMP is JSON over a socket) |
| D-Bus (systemd, logind, QEMU display) | `zbus` (pure Rust) |
| gRPC (daemon ↔ agents) | `tonic` with `rustls` |
| App ↔ daemon | `tonic` over a Unix socket, so it's the same API as `blankonlabs-ctl` |
| SQLite | `rusqlite` or `sqlx` |
| Async runtime | `tokio` in the daemon and agent; in the app, bridged to the GLib main loop |
| btrfs | call `btrfs` from `btrfs-progs` as a subprocess at first |

Workspace layout:

```
crates/
  proto/        gRPC definitions shared by all
  jobs/         job types, validation, signing
  btrfs/        btrfs and layout helpers (used by agent and daemon)
  agent/        blankonlabs-agent (node)
  masterd/      blankonlabs-masterd (daemon)
  master-gui/   blankonlabs-master (GTK4 + libadwaita app)
  ctl/          blankonlabs-ctl (CLI)
```

## 8. Spike plan (before anything else)

1. Start a Debian VM with QEMU `-display dbus` and show it in a GTK4 window
   with `rdw`; type and click into it. **This is the biggest unknown.** Try it
   on the master PC itself, to also learn how its GPU behaves.
2. Pause, freeze, reflink, resume: measure the pause for a disk snapshot.
3. The daemon passes a display socket to a non-root app.

If step 1 fails with `rdw`, try our own widget over `qemu-display`, then VNC.

## 9. Open questions

1. Master PC hardware: what GPU does it have (if any), and how much RAM and
   disk? The spike in §8 answers the GPU question in practice.
