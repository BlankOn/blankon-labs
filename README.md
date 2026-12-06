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
- `labmasterd` + `labctl`: nodes enroll with a token and an admin's approval
  (by on-screen code), get a per-node certificate, stay connected, and run
  jobs from the master: reset system, reboot, power off. Jobs for an offline
  node wait until it reconnects. Removing a node revokes it.

- `labmaster`, the desktop app (GTK4 + libadwaita): computers grouped by
  room with live status and who's logged in, approving new computers by code,
  adding a computer, reset / reboot / power off for one computer or a whole
  room, removing a computer, and a jobs list.

Not yet: users and packages jobs, image transfer, the VM editor, the
installer, teacher accounts.

## Master (what works today)

Install on the master PC:

```
make                      # as your user
sudo make install         # programs, unit and menu entry into /usr/local, then setup
```

`make install` ends with `labmasterd setup --user <you>`, which creates the
lab CA for this PC's host name and addresses, starts the master, and adds
you to the `labmaster` group. It is safe to run again, e.g. to allow another
teacher: `sudo labmasterd setup --user <name>`. Pass `--name <address>`
(repeatable) to choose the CA's addresses yourself.

Then open **BlankOn Labs** from the app menu, or run `labmaster`. If the
master isn't set up or your account isn't allowed yet, the app offers to do
it and asks for an administrator password (pkexec). No logging out is
needed: the master checks the group each time a user connects (the admin
socket is open to everyone; the daemon serves only root and the group).
`$LABMASTER_SOCKET` overrides the socket path. `LABMASTER_DEBUG=1 labmaster` logs
updates to the terminal.

`sudo make uninstall` removes the programs, the unit and the app's menu entry but keeps
`/var/lib/labmaster` (the CA and database).


```
labmasterd init --name 192.168.1.10 --name master.lab   # lab CA + master certificate
labmasterd serve                                         # agents on :7443, admin socket in /run/labmaster

labctl token --ca-out lab-ca.pem       # enrollment token; copy lab-ca.pem to the node
labctl pending                         # nodes waiting, with their codes
labctl approve K7-4M --name pc-01 --room lab1
labctl nodes                           # online state, root, phase, logged-in users
labctl reset --room lab1 --wait        # every PC in the room back to its baseline
labctl reboot pc-01
labctl poweroff --room lab1
labctl jobs                            # recent jobs and their results
labctl watch                           # print changes as they happen
labctl remove pc-01                    # revoke the node
```

On the node, once: `labagent enroll --master 192.168.1.10 --token <token> --ca lab-ca.pem`
(`--force` replaces an old identity, e.g. after the node was removed).
It prints the code and waits for approval. `labagent.service` (installed by
`adopt`) then keeps the connection. The node's identity lives on `@agent`, so it
survives resets.

Connection: gRPC over TLS on port 7443 (`Node` service); `labctl` and the
desktop app use gRPC on the admin socket (`Admin` service). A private lab CA
signs the master's certificate and one client certificate per node. The
protocol is [crates/proto/proto/lab.proto](crates/proto/proto/lab.proto),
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
test/vm/master-e2e.sh bios       # real master: enroll, approve, reset/reboot jobs, revoke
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
