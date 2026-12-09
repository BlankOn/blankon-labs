# blankon-labs

Central management for Debian computer labs: one master controls many lab
nodes. It installs and removes packages, manages users, resets machines, and
switches environments. It uses btrfs snapshots for rollback and systemd for
everything on the node.

- `blankonlabs-masterd`: master daemon (root, systemd); `blankonlabs`: native desktop
  app (Rust + GTK4 + libadwaita); `blankonlabs-ctl`: CLI
- `blankonlabs-agent`: root agent on each node (systemd service)

Status: early. What works (see [Where things stand](#where-things-stand)
for what was tried on real machines and what is still open):

- `blankonlabs-agent` adopts a stock Debian or Debian-derived install (BlankOn,
  including the Calamares layout with `@`, `@home`, ...) into the node
  layout and resets it. `enroll` joins the lab and adopts in one go.
- `blankonlabs-masterd` + `blankonlabs-ctl`: a computer joins with `blankonlabs-agent enroll --pin
  482913`: no address, token or certificate to copy. It finds the master by
  broadcast, the PIN (SPAKE2) proves both sides, and it gets a per-node
  certificate. Nodes stay connected and run jobs from the master: reset
  system, reboot, power off, install an image, update the agent. Jobs for an
  offline node wait until it reconnects. Removing a node revokes it.
- `blankonlabs`, the desktop app (GTK4 + libadwaita), three tabs:
  **Labs** (computers per lab with live status, address, CPU and memory
  use, who's logged in; add, rename, move, reset, reboot, power off,
  remove), **Virtual Machines** (create from an installer ISO or a disk
  image, start, shut down, use the screen, take snapshots, restore, deploy)
  and **Deployments** (deploys with progress and Stop, and the jobs list).
- A **snapshot** of a VM is also the version that can be deployed: it is
  saved as an image and sent to labs (whole, or only the changes, by
  multicast when possible). Images can be Debian, Fedora or openSUSE.

Not yet: users and packages jobs, the installer, and the Windows app is
behind the protocol (see below).

## Master (what works today)

Install on the master PC:

```
make                      # as your user
sudo make install         # programs, unit and menu entry into /usr/local, then setup
```

`make install` ends with `blankonlabs-masterd setup --user <you>`, which creates the
lab CA, starts the master, and adds you to the `blankonlabs-master` group. It is safe
to run again, e.g. to allow another teacher: `sudo blankonlabs-masterd setup --user
<name>`. The app can do the same: if the master isn't set up or your account
isn't allowed yet, it offers to and asks for an administrator password
(pkexec). No logging out is needed: the master checks the group each time a
user connects (the admin socket is open to everyone; the daemon serves only
root and the group).

Then open **BlankOn Labs** from the app menu, or run `blankonlabs`.
`$BLANKONLABS_MASTER_SOCKET` overrides the socket path; `BLANKONLABS_MASTER_DEBUG=1 blankonlabs`
logs updates to the terminal.

Ports on the master, if a firewall is on: TCP 7443 (agents), TCP and UDP 7444
(joining and discovery), TCP 7445 (teachers' apps on other computers; off
with `blankonlabs-masterd serve --admin-listen off`), UDP 9100 and up (multicast
deploys). VMs need `qemu-system-x86` (and `ovmf` for UEFI) on
the master; their disks are in `/var/lib/blankonlabs-master/vms`. Running VMs keep
running when `blankonlabs-masterd` stops or restarts (e.g. `make install`); the new
daemon takes them up again. The daemon also restarts itself when it is stuck
(a watchdog thread; `WatchdogSec=` in the unit). The dot next to the + button
in the app shows whether the daemon answers.

`sudo make uninstall` removes the programs, the unit and the app's menu entry but keeps
`/var/lib/blankonlabs-master` (the CA and database).


### Adding computers

In the app: **Add Computers** (the + button in the header, or the + on a
lab's title row), and you get a 6-digit PIN. Put the agent on each computer
once:

```
make deb                                  # target/blankonlabs-agent_<version>_amd64.deb
scp target/blankonlabs-agent_*.deb user@pc:/tmp/   # then on the computer:
sudo dpkg -i /tmp/blankonlabs-agent_*.deb
sudo blankonlabs-agent enroll --pin 482913
```

If the computer isn't in the node layout yet, `enroll` checks it, asks, joins
and adopts it (it restarts once). Run again after a failed attempt, it cleans
up what that attempt left and starts over; no PIN is needed if it joined
already. After that the master keeps the agent up to date by itself.

It finds the master on the network by itself and joins the room, named after
its host name (generic names like `debian` become `pc-01`, `pc-02`, …; rename
it in the app). The PIN works for an hour, for any number of computers, and
stops after 10 wrong guesses. `--force` joins again after the computer was
removed. If the master is on another network (broadcasts don't cross
routers), add `--master <address>`. `blankonlabs-agent discover` lists the masters
that answer.

### blankonlabs-ctl

```
blankonlabs-ctl add --room "Lab 1"              # start adding computers: prints the PIN
blankonlabs-ctl pin [--stop]                    # the running PIN, or stop it
blankonlabs-ctl nodes                           # online state, root, phase, logged-in users
blankonlabs-ctl edit pc-test --name pc-01 --room "Lab 2"
blankonlabs-ctl reset --room "Lab 1" --wait     # every PC in the room back to its baseline
blankonlabs-ctl reboot pc-01
blankonlabs-ctl poweroff --room "Lab 1"
blankonlabs-ctl jobs                            # recent jobs and their results
blankonlabs-ctl watch                           # print changes as they happen
blankonlabs-ctl remove pc-01                    # revoke the node

blankonlabs-ctl vms                             # virtual machines and their snapshots
blankonlabs-ctl vm create image-1 --iso debian-13.iso --memory 4 --disk 40
blankonlabs-ctl vm start|shutdown|off|delete image-1
blankonlabs-ctl vm rename image-1 "Lab Komputer 1"   # the name people see; the id stays
blankonlabs-ctl vm snapshot image-1 "before installing the IDE"
blankonlabs-ctl vm restore image-1 <snapshot id>

blankonlabs-ctl check-deploy image-1            # can this VM be saved as a version?
blankonlabs-ctl save image-1 "added GIMP" --wait   # VM must be off
blankonlabs-ctl versions                        # saved versions, who has and runs them
blankonlabs-ctl deploy image-1 --room "Lab 1" [--version 2] [--now] [--test-first] [--wait]
blankonlabs-ctl deploys                         # deploys and their progress
blankonlabs-ctl stop-deploy 12                  # stop one that is still going on
blankonlabs-ctl go-back --room "Lab 1"          # back to the version the room ran before

blankonlabs-ctl teacher add budi --out budi.blankonlabs   # connection file for the app
blankonlabs-ctl teacher list
blankonlabs-ctl teacher remove budi             # their connection file stops working
```

### Deploying a VM to rooms

Prepare the system in a VM (install software, settings), then **Take
Snapshot…** on the VM page and give it a name: the master copies the VM's
disk (so it can be restored) and saves it as the next version (image
`<vm>-v1`, `-v2`, …; the app shows the snapshot's name, `blankonlabs-ctl` the ids). The master keeps the versions the VM's
disk keeps (the last three), each about the size of the compressed system.

**Deploy…** sends a saved version (the newest, or one you pick) to rooms; choose
whether computers switch now (they restart; students lose unsaved work) or at
their next restart. Per computer, the master sends only what it lacks:

- it already has the version (e.g. going back): nothing is sent, it switches;
- it has the version saved before: only the changes;
- otherwise the whole system, by multicast when several computers share a
  network (`udpcast` on the master and in the image), else from the master.

Computers that are off get it when they come back.

- The VM's system must be on **btrfs**: Debian (choose btrfs for `/`, all
  files in one partition), Fedora or openSUSE (their default layouts work).
  `blankonlabs-ctl check-deploy` tells what's wrong if not. Fedora and openSUSE
  computers build their start-up image (initrd) when they switch, about a
  minute each; see
  [docs/vm-golden-image.md §10](docs/vm-golden-image.md#10-other-distributions-debian-fedora-opensuse).
- Each computer keeps its own name, network settings (NetworkManager,
  ifupdown, netplan, systemd-networkd, wpa_supplicant, iwd), machine id and
  SSH keys; home folders and logs are its own subvolumes and aren't touched.
  People of the new system who have no home folder on the computer get one.
  Firmware the computer's devices use is copied into the new system when it
  lacks it (an image made in a VM has none for real Wi-Fi cards).
- A deploy that is still going on can be stopped (Deployments tab, or
  `blankonlabs-ctl stop-deploy`): computers that haven't started receiving are
  dropped, those in the middle finish.
- **Try on one computer first** sends it to one computer, waits until that
  computer runs the new version, then does the rest.
- **Go Back** (room menu) returns a room to the version before. If a computer
  doesn't start after switching, choose **Previous system** in its boot menu.

### Teachers on other computers (Windows app)

The Windows app (in [windows/](windows/)) manages the labs from another
computer over the network. For each teacher, on the master:

```
blankonlabs-ctl teacher add budi --out budi.blankonlabs
```

Give them the file (it holds their key: treat it like a password); they
import it in the app. It connects over TLS on port 7445, trusts only this
lab's CA, and finds the master by broadcast if its address changed.
`--account` chooses the local account whose file permissions the teacher
gets for ISO and disk paths on the master (default: yours). `blankonlabs-ctl teacher
remove budi` makes the file stop working at once.

### How it connects

- Agents find the master by UDP broadcast on port 7444 and join over TCP 7444
  with the PIN. SPAKE2 turns the PIN into a shared key, so the PIN isn't
  sent and can't be guessed offline. Each side proves it knows the key, so
  the agent can trust the lab CA it receives.
- After that, the `Node` service runs gRPC over TLS on port 7443 with a
  per-node client certificate. Agents check the master's certificate under
  the fixed name `blankonlabs-master`, so its IP address can change; when it does,
  agents find it again by broadcast.
- `blankonlabs-ctl` and the desktop app use gRPC on the admin socket (`Admin`
  service), and the VM screen is VNC carried over that. Teachers' apps on
  other computers use the same service over TLS on port 7445 with a
  per-teacher client certificate.
- The protocol is [crates/proto/proto/lab.proto](crates/proto/proto/lab.proto),
  compiled with protox, so `protoc` isn't needed. Images don't go over gRPC:
  they go by multicast ([docs/image-transfer.md](docs/image-transfer.md)).

## blankonlabs-agent

```
blankonlabs-agent enroll --pin 482913  # join the lab; adopts first if needed
blankonlabs-agent adopt --check        # does this install meet the requirements?
blankonlabs-agent adopt --dry-run      # print every step without changing anything
blankonlabs-agent adopt                # restructure into the node layout, then reboot
                              # (finalize runs by itself on the next boot)
blankonlabs-agent adopt confirm        # retire the original system once all is well
blankonlabs-agent status               # layout, phase, images, parked systems
blankonlabs-agent reset system         # back to the local-baseline image, then reboot
```

Build (the agent is a static binary so it runs on any node image; it lives
in `/usr/bin/blankonlabs-agent`):

```
make          # everything, release
make deb      # the agent as a .deb for lab computers
```

Test on real Debian installs in VMs (see [test/vm/README.md](test/vm/README.md)):

```
test/vm/install.sh bios          # once: unattended stock Debian install
cp test/vm/work/bios.qcow2 test/vm/work/bios-clean.qcow2
test/vm/adopt-e2e.sh bios        # adopt, reboot, verify, reset, confirm
test/vm/master-e2e.sh bios       # real master: join with a PIN, reset/reboot jobs, revoke
```

Same with `uefi` (also copy `uefi-vars.fd` to `uefi-vars-clean.fd`).

## Where things stand

For whoever continues (state of December 2026).

Tried on real machines:

- Adopting BlankOn "sinambung" (Calamares layout, BIOS, swap file in its own
  `@swap` subvolume) on a ThinkPad X270 over Wi-Fi, through `enroll`.
- Capturing an openSUSE Tumbleweed (Xfce) VM and deploying it to that
  BlankOn laptop: it starts, logs in and stays connected.
- VMs surviving a daemon restart (test `blank_vm_lifecycle`, ignored by
  default: it needs QEMU).

Renamed in December 2026: the programs were `labagent`, `labctl`,
`labmaster`, `labmasterd` (and briefly `bblabsagent`, `bblabsctl`,
`bblabsmaster`, `bblabsmasterd`); they are `blankonlabs-agent`,
`blankonlabs-ctl`, `blankonlabs` (the desktop app) and `blankonlabs-masterd`
now, and so are the directories, service names, group
(`blankonlabs-master`) and environment variables
(`BLANKONLABS_MASTER_SOCKET`, ...). Installs under either old naming move
over by themselves:

- Master: `sudo make install` stops `labmasterd.service` or
  `bblabsmasterd.service`, removes the old programs and moves
  `/var/lib/labmaster` or `/var/lib/bblabsmaster` to
  `/var/lib/blankonlabs-master` (CA, database, VMs). Shut the VMs down first.
  The server certificate gains the name `blankonlabs-master` and keeps the
  old ones, so agents not yet updated still connect.
- Lab computers: the first time the new agent runs as root (pushed by the
  master, or from the `blankonlabs-agent` package) it remounts its state at
  `/var/lib/blankonlabs-agent`, installs `blankonlabs-agent.service` and removes
  `labagent.service` or `bblabsagent.service` (`crates/agent/src/legacy.rs`).
  No restart, no re-enrolling. Their filesystem keeps its label (`labroot` or
  `bblabsroot`); computers adopted from now on get `blankonlabs-root`
  (`layout::fs_label`).
- The app id (`org.blankonlabs.Master`), the image file
  `/etc/blankonlabs-image` and the protocol package `blankonlabs.v1` are
  unchanged.

None of this moving was run on a real install yet.

Only unit-tested (fake directory trees), never run for real:

- Fedora images (layout detection, dracut initrd, SELinux relabel marker).
- The watchdog actually restarting a stuck daemon.
- Stopping a deploy while computers are receiving by multicast.

Open work:

- **Windows app** (`windows/`): only the tab names were changed. It doesn't
  know `RenameVm`, `StopDeploy`, `VersionInfo.name`/`snapshot_id`, or the
  new `Facts` fields (`usage`, `cpu_percent`, `mem_percent`, `address`).
- Messages written by agents and `blankonlabs-ctl` still use image ids
  (`<vm>-v<n>`); only the GTK app maps them to snapshot names
  (`deploy::image_label`).
- Network settings are carried over as files, not translated between tools
  (ifupdown → NetworkManager doesn't work).
- `blankonlabs-agent adopt confirm` on an install whose swap subvolume was kept:
  check that it leaves that subvolume alone.
- No end-to-end test covers derivatives or the Calamares layout
  (`test/vm/` only installs stock Debian).

Things that bit us, worth knowing before changing the code:

- `App::db()` in `masterd` returns a lock guard. The lock is re-entrant now,
  but hold it briefly: a guard kept across an `.await` or a long call blocks
  every request.
- A daemon started by systemd must not kill its VMs: QEMU runs in its own
  process group and the unit has `KillMode=process`.
- On a node, `/boot/grub` is the `@grub` subvolume and is never rolled back;
  after a failed adoption attempt it may already be mounted there.
- A swap file pins its btrfs subvolume: it can't be snapshotted or copied.
- Images made in a VM lack firmware and home folders for the real computer;
  the agent adds both when switching (`agent/src/reset.rs`).

## Docs

- [docs/design.md](docs/design.md): main design (agent, btrfs layout, jobs, users)
- [docs/vm-golden-image.md](docs/vm-golden-image.md): alternative where
  teachers prepare the environment in a VM on the master and deploy it
- [docs/node-setup.md](docs/node-setup.md): preparing and installing lab PCs
  as nodes
- [docs/adopt-walkthrough.md](docs/adopt-walkthrough.md): step-by-step
  example of turning a stock Debian install into a node
- [docs/image-transfer.md](docs/image-transfer.md): sending images to a
  room fast (compression, chain relay, multicast, pre-staging)
- [docs/master-app.md](docs/master-app.md): the master desktop app (Rust +
  GTK4 + libadwaita), VM display, and snapshots
