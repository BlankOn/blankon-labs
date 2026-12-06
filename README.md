# blankon-labs

Central management for Debian computer labs: one master controls many lab
nodes. It installs and removes packages, manages users, resets machines, and
switches environments. It uses btrfs snapshots for rollback and systemd for
everything on the node.

- `labmasterd`: master daemon (root, systemd); `labmaster`: native desktop
  app (Rust + GTK4 + libadwaita); `labctl`: CLI
- `labagent`: root agent on each node (systemd service)

Status: early. Working and tested on BIOS and UEFI VMs:

- `labagent` adopts a stock Debian install into the node layout and resets it.
- `labmasterd` + `labctl`: a computer joins with `labagent enroll --pin
  482913`: no address, token or certificate to copy. It finds the master by
  broadcast, the PIN (SPAKE2) proves both sides, and it gets a per-node
  certificate. Nodes stay connected and run jobs from the master: reset
  system, reboot, power off. Jobs for an offline node wait until it
  reconnects. Removing a node revokes it.
- `labmaster`, the desktop app (GTK4 + libadwaita): computers grouped by
  room with live status and who's logged in; adding computers with a PIN;
  rename / move, reset / reboot / power off for one computer or a whole room;
  removing a computer; a jobs list; and **virtual machines** on the master
  (create from an installer ISO or a disk image, start, shut down, see and
  use the screen, disk snapshots and restore).

Not yet: capturing a VM as an image and deploying it to a room (image
transfer), users and packages jobs, the installer, teacher accounts.

## Master (what works today)

Install on the master PC:

```
make                      # as your user
sudo make install         # programs, unit and menu entry into /usr/local, then setup
```

`make install` ends with `labmasterd setup --user <you>`, which creates the
lab CA, starts the master, and adds you to the `labmaster` group. It is safe
to run again, e.g. to allow another teacher: `sudo labmasterd setup --user
<name>`. The app can do the same: if the master isn't set up or your account
isn't allowed yet, it offers to and asks for an administrator password
(pkexec). No logging out is needed: the master checks the group each time a
user connects (the admin socket is open to everyone; the daemon serves only
root and the group).

Then open **BlankOn Labs** from the app menu, or run `labmaster`.
`$LABMASTER_SOCKET` overrides the socket path; `LABMASTER_DEBUG=1 labmaster`
logs updates to the terminal.

Ports on the master, if a firewall is on: TCP 7443 (agents), TCP and UDP 7444
(joining and discovery), TCP 7445 (teachers' apps on other computers; off
with `labmasterd serve --admin-listen off`), UDP 9100 and up (multicast
deploys). VMs need `qemu-system-x86` (and `ovmf` for UEFI) on
the master; their disks are in `/var/lib/labmaster/vms`. Restarting
`labmasterd` (e.g. `make install`) stops running VMs.

`sudo make uninstall` removes the programs, the unit and the app's menu entry but keeps
`/var/lib/labmaster` (the CA and database).


### Adding computers

In the app: **Add Computers** (the + button), choose the room, and you get a
6-digit PIN. On each computer (Debian with `labagent`, adopted):

```
sudo labagent enroll --pin 482913
```

It finds the master on the network by itself and joins the room, named after
its host name (generic names like `debian` become `pc-01`, `pc-02`, …; rename
it in the app). The PIN works for an hour, for any number of computers, and
stops after 10 wrong guesses. `--force` joins again after the computer was
removed. If the master is on another network (broadcasts don't cross
routers), add `--master <address>`. `labagent discover` lists the masters
that answer.

### labctl

```
labctl add --room "Lab 1"              # start adding computers: prints the PIN
labctl pin [--stop]                    # the running PIN, or stop it
labctl nodes                           # online state, root, phase, logged-in users
labctl edit pc-test --name pc-01 --room "Lab 2"
labctl reset --room "Lab 1" --wait     # every PC in the room back to its baseline
labctl reboot pc-01
labctl poweroff --room "Lab 1"
labctl jobs                            # recent jobs and their results
labctl watch                           # print changes as they happen
labctl remove pc-01                    # revoke the node

labctl vms                             # virtual machines and their snapshots
labctl vm create image-1 --iso debian-13.iso --memory 4 --disk 40
labctl vm start|shutdown|off|delete image-1
labctl vm snapshot image-1 "before installing the IDE"
labctl vm restore image-1 <snapshot id>

labctl check-deploy image-1            # can this VM be saved as a version?
labctl save image-1 "added GIMP" --wait   # VM must be off
labctl versions                        # saved versions, who has and runs them
labctl deploy image-1 --room "Lab 1" [--version 2] [--now] [--test-first] [--wait]
labctl deploys                         # deploys and their progress
labctl go-back --room "Lab 1"          # back to the version the room ran before

labctl teacher add budi --out budi.blankonlabs   # connection file for the app
labctl teacher list
labctl teacher remove budi             # their connection file stops working
```

### Deploying a VM to rooms

Prepare the system in a VM (install software, settings), then **Save
Version…** on the VM page: the master shuts the VM down and saves its disk as
the next version (`<vm>-v1`, `-v2`, …). The master keeps the versions the VM's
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
  `labctl check-deploy` tells what's wrong if not. Fedora and openSUSE
  computers build their start-up image (initrd) when they switch, about a
  minute each; see
  [docs/vm-golden-image.md §10](docs/vm-golden-image.md#10-other-distributions-debian-fedora-opensuse).
- Each computer keeps its own name, network settings, machine id and SSH
  keys; home folders and logs are its own subvolumes and aren't touched.
- **Try on one computer first** sends it to one computer, waits until that
  computer runs the new version, then does the rest.
- **Go Back** (room menu) returns a room to the version before. If a computer
  doesn't start after switching, choose **Previous system** in its boot menu.

### Teachers on other computers (Windows app)

The Windows app (in [windows/](windows/)) manages the labs from another
computer over the network. For each teacher, on the master:

```
labctl teacher add budi --out budi.blankonlabs
```

Give them the file (it holds their key: treat it like a password); they
import it in the app. It connects over TLS on port 7445, trusts only this
lab's CA, and finds the master by broadcast if its address changed.
`--account` chooses the local account whose file permissions the teacher
gets for ISO and disk paths on the master (default: yours). `labctl teacher
remove budi` makes the file stop working at once.

### How it connects

- Agents find the master by UDP broadcast on port 7444 and join over TCP 7444
  with the PIN. SPAKE2 turns the PIN into a shared key, so the PIN isn't
  sent and can't be guessed offline. Each side proves it knows the key, so
  the agent can trust the lab CA it receives.
- After that, the `Node` service runs gRPC over TLS on port 7443 with a
  per-node client certificate. Agents check the master's certificate under
  the fixed name `labmaster`, so its IP address can change; when it does,
  agents find it again by broadcast.
- `labctl` and the desktop app use gRPC on the admin socket (`Admin`
  service), and the VM screen is VNC carried over that. Teachers' apps on
  other computers use the same service over TLS on port 7445 with a
  per-teacher client certificate.
- The protocol is [crates/proto/proto/lab.proto](crates/proto/proto/lab.proto),
  compiled with protox, so `protoc` isn't needed. Images don't go over gRPC:
  they go by multicast ([docs/image-transfer.md](docs/image-transfer.md)).

## labagent

```
labagent adopt --check        # does this Debian install meet the requirements?
labagent adopt --dry-run      # print every step without changing anything
labagent adopt                # restructure into the node layout, then reboot
                              # (finalize runs by itself on the next boot)
labagent adopt confirm        # retire the original system once all is well
labagent status               # layout, phase, images, parked systems
labagent reset system         # back to the local-baseline image, then reboot
```

Build (the agent is a static binary so it runs on any node image):

```
cargo build --release --target x86_64-unknown-linux-musl -p labagent
cargo build --release -p labmasterd -p labctl
```

Test on real Debian installs in VMs (see [test/vm/README.md](test/vm/README.md)):

```
test/vm/install.sh bios          # once: unattended stock Debian install
cp test/vm/work/bios.qcow2 test/vm/work/bios-clean.qcow2
test/vm/adopt-e2e.sh bios        # adopt, reboot, verify, reset, confirm
test/vm/master-e2e.sh bios       # real master: join with a PIN, reset/reboot jobs, revoke
```

Same with `uefi` (also copy `uefi-vars.fd` to `uefi-vars-clean.fd`).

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
