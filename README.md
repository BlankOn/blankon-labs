# blankon-labs

Central management for Debian computer labs: one master controls many lab
nodes. It installs and removes packages, manages users, resets machines, and
switches environments. It uses btrfs snapshots for rollback and systemd for
everything on the node.

- `labmasterd`: master daemon (root, systemd); `labmaster`: native desktop
  app (Rust + GTK4 + libadwaita); `labctl`: CLI
- `labagent`: root agent on each node (systemd service)

Status: early. `labagent` can adopt a stock Debian install into the node
layout and reset it, tested on BIOS and UEFI VMs. Nothing talks to a master
yet, and the master doesn't exist yet.

## labagent (what works today)

```
labagent adopt --check        # does this Debian install meet the requirements?
labagent adopt --dry-run      # print every step without changing anything
labagent adopt                # restructure into the node layout, then reboot
                              # (finalize runs by itself on the next boot)
labagent adopt confirm        # retire the original system once all is well
labagent status               # layout, phase, images, parked systems
labagent reset system         # back to the local-baseline image, then reboot
```

Build a static binary:

```
cargo build --release --target x86_64-unknown-linux-musl
```

Test on real Debian installs in VMs (see [test/vm/README.md](test/vm/README.md)):

```
test/vm/install.sh bios          # once: unattended stock Debian install
cp test/vm/work/bios.qcow2 test/vm/work/bios-clean.qcow2
test/vm/adopt-e2e.sh bios        # adopt, reboot, verify, reset, confirm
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
