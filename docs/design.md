# BlankOn Labs: design notes (draft)

Status: brainstorming. Nothing is built yet. Anything marked **Decision** is a
proposal for discussion, not a final call.

## 1. Problem

A school or training lab has N Debian machines (the *nodes*) and an admin or
teacher at one machine (the *master*). The master needs to:

- install and remove apt packages on one node, a group of nodes, or all of them;
- create, reset, and delete local users and passwords;
- wipe a node back to a clean state and set up a new environment for the next
  class or exam;
- take btrfs snapshots and roll back to them;
- see what every node is doing: online/offline, current environment, drift,
  and job results.

Every one of these needs root on the node, so a root agent on each node is the
center of the system and also its biggest risk.

Constraint: we stay on plain Debian + apt (no ostree, no image-only distro).
We still want most of what ostree gives us: reproducible environments, atomic
switching, and cheap rollback. **btrfs snapshots plus a pinned apt repository
can provide most of that.**

## 2. Prior art: what to reuse and what to leave alone

| Tool | What it does | How we relate to it |
|---|---|---|
| Ansible / Salt | Config management over SSH or an agent | Handles "install packages, create users" well but knows nothing about snapshots, reset, or lab workflow. We could even use Salt as the transport, but a small agent is simpler and fits systemd better. |
| FOG / Clonezilla | Disk imaging over PXE | Heavy, block-level, and needs a reboot into an imaging environment. Our btrfs send/receive is the lightweight version of this. |
| Deep Freeze (Windows) | Resets the machine on every reboot | We reset on demand instead, triggered from the master (§7.4). |
| Epoptes (in Debian) | Classroom control: screen view, lock, power | Out of scope. Don't rebuild it; it can run next to us. |
| snapper, grub-btrfs | Snapshot management, booting snapshots | snapper-style pre/post snapshots around apt are a good idea. grub-btrfs is a useful emergency fallback. We probably drive btrfs directly instead of through snapper (see §7). |
| aptly, apt-cacher-ng | Repo snapshots and package caching | **Reuse.** They are the backbone of reproducibility and bandwidth (§6). |

Our niche: **a declarative lab environment, plus btrfs snapshot and reset, plus
a teacher-friendly UI.** No single existing tool covers all three.

## 3. Architecture overview

```
                    ┌──────────────────────────────────────────┐
                    │ MASTER                                   │
 admin/teacher ───▶ │  blankonlabs-master GUI (GTK4) + blankonlabs-ctl CLI       │
                    │  blankonlabs-masterd: API server (gRPC over mTLS) │
                    │  Job scheduler / rollout engine          │
                    │  Inventory DB (SQLite)                   │
                    │  Image builder (debootstrap + apt)       │
                    │  aptly repo snapshots + apt-cacher-ng    │
                    │  journal-remote (log sink)               │
                    └───────────────▲──────────────────────────┘
                                    │ node dials out, persistent stream
                ┌───────────────────┼───────────────────┐
         ┌──────┴──────┐     ┌──────┴──────┐     ┌──────┴──────┐
         │ NODE        │     │ NODE        │     │ NODE        │
         │ blankonlabs-agent    │ ... │ blankonlabs-agent    │ ... │ blankonlabs-agent    │
         │ (root,      │     │             │     │             │
         │  systemd)   │     │             │     │             │
         │ btrfs root  │     │             │     │             │
         └─────────────┘     └─────────────┘     └─────────────┘
```

Two deliverables:

- **Master:** `blankonlabs-masterd` (a root daemon that owns all state, nodes, jobs,
  and VMs), `blankonlabs-master` (a native desktop app, no browser), and `blankonlabs-ctl` (CLI).
- **`blankonlabs-agent`**: a root daemon on every node, run as a systemd service.

**Decision: everything is written in Rust, and the master UI uses GTK4 + libadwaita.**
One Cargo workspace shares the protocol, job types, and btrfs code between the
agent and the master. `zbus` covers D-Bus (systemd, logind) and `tonic`
covers gRPC. Details, including how the app shows VM screens, are in
[master-app.md](master-app.md).

### 3.1 Who connects to whom

**Decision: the agent dials out to the master and keeps one long-lived gRPC
bidirectional stream open.** The master pushes jobs down that stream, and the
agent streams progress, logs, and results back.

Why not have the master SSH into each node:

- nodes that were off or asleep get their queued jobs as soon as they connect;
- the master doesn't have to open N inbound connections or keep SSH keys for
  every node;
- presence (online/offline) comes for free from the stream;
- it works across NAT or VLANs if labs are ever spread out.

We keep SSH on nodes only as a break-glass path for admins, not as the control
plane.

## 4. Core model: profiles, images, jobs

### 4.1 Profile (desired state, declarative)

A profile describes an environment, for example `programming-class` or
`exam-locked`:

```yaml
name: programming-class
base: debian/trixie
apt:
  repo_snapshot: trixie-2026-12-01     # aptly snapshot pinned for this profile
  install: [build-essential, python3, code-oss, firefox-esr]
  remove:  [games-*]
home_template: files/skel/              # template for managed users' homes
files:
  - path: /etc/firefox-esr/policies/policies.json
    source: files/firefox-policies.json
services:
  enable:  [ssh]
  disable: [bluetooth]
session:
  autologin: false
```

Users are deliberately **not** in the profile. Teachers create them from the
master after the node is running an image, and they are pruned when the image
is switched or the node is reset (§5.3).

Profiles are versioned. Each change produces `programming-class@v7`. They live
in git on the master, which gives us review and history for free.

### 4.2 Image (a profile, built)

A profile is built **once on the master** into a read-only btrfs root
subvolume: debootstrap, then apt install from the pinned repo snapshot, then
users and files. Nodes receive the image with `btrfs send | btrfs receive`, and
updates are sent incrementally with `btrfs send -p <parent>`, so only the
difference crosses the network.

This is the ostree idea built from btrfs and apt:

- every node runs bit-identical files, so there is no "works on node 7 only";
- switching environments is atomic: swap the subvolume and reboot;
- rollback costs nothing, because the old image is still on disk;
- apt is still the build tool, and the image is a normal Debian system.

### 4.3 Job (imperative, one-off)

Anything that isn't "become profile X" is a job: install a package now, run a
script, reboot, poweroff, wake-on-LAN, take a snapshot, roll back, reset a
user's password, log out all users.

Job fields: `id`, `type`, `params`, `targets` (nodes, groups, labels), and a
`rollout` (all at once, canary-first, or N at a time). It moves through the
states `queued → dispatched → running → succeeded | failed | expired`.

### 4.4 Hybrid: two ways to change a node

| | Mode A: on-node apt | Mode B: master-built image |
|---|---|---|
| How | Agent runs `apt-get` on the node | Master builds the image; node receives it with btrfs |
| Good for | Ad-hoc "install X on room 2 now" | New semester or class environment, exams |
| Reproducible | Mostly (pinned repo), but it drifts over time | Exactly |
| Speed on 40 nodes | 40 parallel apt runs (from a local cache) | One build, then 40 incremental receives |
| Safety | Automatic pre/post snapshot around every apt run | The old image stays on disk |

**Decision: support both.** Mode A is the MVP because it's simpler and only
needs the agent. Mode B is the target for "prepare a new environment". Every
Mode A change is recorded so the master can show drift ("these 3 packages were
added on top of `programming-class@v7`") and offer to fold them into the next
image version.

## 5. Node agent (`blankonlabs-agent`)

### 5.1 systemd integration

- `blankonlabs-agent.service` uses `Type=notify` with `WatchdogSec=`, `Restart=always`,
  and starts after `network-online.target`.
- It runs as root because it needs apt, useradd, and btrfs. We still apply the
  systemd hardening that doesn't break those (`ProtectClock=`,
  `ProtectKernelModules=`, `RestrictRealtime=`, and so on) and keep
  `ProtectSystem=` off.
- **Each job runs as a transient systemd unit** via D-Bus
  (`StartTransientUnit`, which is what `systemd-run` does), named
  `labjob-<id>.service`. That gives us for free:
  - logs in the journal tagged with the job id;
  - cgroup isolation, so cancelling a job stops everything it started, apt
    included;
  - `RuntimeMaxSec=` as the job timeout;
  - the job survives an agent restart, and the agent picks it back up by unit
    name.
- **logind** over D-Bus to list sessions, log out or terminate users (needed
  before deleting a user or resetting `/home`), lock screens, and power off or
  reboot.
- **hostnamed** for hostnames and **timedated** if we manage time and NTP.
- **journal forwarding**: `systemd-journal-upload` on each node sends to
  `systemd-journal-remote` on the master. We get centralized logs without
  writing a log shipper.
- **Boot assessment**: after switching to a new image, the agent marks the boot
  as "pending". A `blankonlabs-agent-boot-ok.service` ordered after
  `multi-user.target` (and the display manager) confirms it. If confirmation
  doesn't happen within N boots, the node rolls back to the previous image
  automatically. This follows the same idea as systemd's own
  boot-counting feature.

### 5.2 apt handling (Mode A)

- Run `apt-get` with `DEBIAN_FRONTEND=noninteractive` and
  `-o Dpkg::Options::=--force-confold`, so config-file prompts can't hang a job.
- Wait for the dpkg lock with a timeout instead of failing at once.
- **Disable `unattended-upgrades` on nodes.** The master owns all updates.
  Otherwise it races our jobs and causes drift.
- Do a dry run first (`apt-get -s`) and show the plan in the UI ("this will
  remove 14 packages") before running it for real, especially for `remove`.
- Snapshot root before and after each apt run, as snapper-apt does. Undo means
  rolling back to the "pre" snapshot.

### 5.3 User management

Accounts are **local accounts only** (`/etc/passwd`, `/etc/shadow` on each
node), with no LDAP and no network login. Teachers and admins create and
manage them from the master.

**Users are disposable, and they belong to the image they were created on.**
`/etc/passwd` and `/etc/shadow` live in `@`, so switching the image or
resetting the system drops every user created since the image was built.
**That is intended:** a switch means a new environment, which starts with no
students. Teachers recreate accounts afterwards. Nothing re-applies users
automatically.

- On a switch or system reset, the agent also deletes the managed users'
  homes, so `/home` never fills up with folders whose owners no longer exist
  (§7.4).
- The master keeps a **user list per room or class** as a convenience, so
  recreating accounts after a switch is one action ("create the 10A accounts
  on lab2"), not retyping them. This list is a template, not a live sync: the
  master never pushes users on its own.
- **The same UID on every node** for a given user, allocated by the master
  from the reserved range. Files keep the right owner when they are copied
  between nodes.
- Images contain only system users and, at most, a fixed local admin account.
  That admin is part of the image, so it survives every switch and reset.

**Password policy.** If a student runs `passwd` on a node, the change exists
only on that node, until the next switch or reset. Teachers reset passwords
from the master. Open question: should students be able to change their own
password?

**Implementation:**

- Use plain `useradd` / `usermod` / `userdel -r` / `chpasswd`.
- **The agent only touches users it created**, tracked in its state directory
  and kept in a reserved UID range, for example 20000–29999. It must never be
  able to delete the admin account or system users.
- Before deleting or resetting a user, terminate their sessions with
  `loginctl terminate-user` so no processes hold files open.
- Passwords travel over the mTLS stream and are piped to `chpasswd`, which
  hashes them with yescrypt per the PAM config. They are never written to logs
  or job history. The master stores a reference to a secret, not the value.
- Each managed user's home is its own btrfs subvolume, created from the
  profile's home template. Resetting a home on demand (§7.4) deletes that
  subvolume and snapshots it again from the template, which is instant.

### 5.4 Facts reported to the master

Hostname, MAC addresses (for wake-on-LAN), CPU, RAM, disk, Debian version,
kernel, current image and version, current snapshot, a hash of the package list
(full list on request), logged-in users, agent version, and btrfs health
(`btrfs device stats`, free space).

## 6. Package source: pinned, cached, local

1. **apt-cacher-ng** on the master. Forty nodes installing LibreOffice should
   not download it from the internet forty times.
2. **aptly** mirrors the Debian repos and takes dated snapshots (for example
   `trixie-2026-12-01`). Each profile version pins one snapshot, so
   "programming-class@v7" means the same package versions in March as it did
   in December.
3. The aptly repo is signed with a lab GPG key that nodes trust.
4. Security updates mean a new snapshot, a new profile version, and a rollout:
   canary node first, then everything else.

This pinning is what makes apt behave close to ostree.

## 7. btrfs layout and snapshots

### 7.1 Subvolume layout (required on every node)

```
<btrfs top level, subvolid=5>
├── @                 → /            (rootfs incl. /boot, /var/lib/dpkg)
├── @home             → /home        (each managed user = nested subvolume)
├── @log              → /var/log     (keep logs across rollback)
├── @agent            → /var/lib/blankonlabs-agent  (identity cert, job journal, state)
├── @cache            → /var/cache/apt     (optional; don't snapshot the cache)
├── @swap             → /swap        (nodatacow, never snapshotted; if swapfile)
├── @grub             → /boot/grub   (bootloader, owned by the agent, never rolled back; §7.3)
└── @snapshots        → not mounted normally
    ├── images/programming-class@v7    (ro, received from master)
    ├── images/programming-class@v6
    ├── pre-apt/2026-12-05T10:00:00
    └── pre-reset/2026-12-05T11:00:00
```

The reasons behind this layout matter more than the exact names:

- **`/boot` stays inside `@`.** The kernel in `/boot` and the modules in
  `/lib/modules` must roll back together. A separate ext4 `/boot` breaks
  rollback after a kernel update.
- **`/var/lib/dpkg` stays inside `@`.** dpkg's database must always match the
  files on disk, so never split `/var` as a whole.
- **`/var/lib/blankonlabs-agent` stays outside `@`.** After a rollback the agent still
  knows its identity and that it just rolled back. Otherwise it would wake up
  with amnesia and an old certificate.
- **`/var/log` stays outside `@`.** We want the logs from the boot that failed.
- **fstab and GRUB must reference subvolumes by name (`subvol=@`), never by
  `subvolid=`.** Rollback works by renaming (§7.2).
- **fstab inside images mounts the filesystem by label (`LABEL=blankonlabs-root`),
  never by UUID.** An image built on the master (or in a VM) has a different
  filesystem UUID from every node. The installer, `adopt`, and the image
  builder all label the btrfs filesystem `blankonlabs-root`.

### 7.2 Rollback and switch mechanics (rename-swap)

```
mount -o subvolid=5 /dev/sdX2 /run/blankonlabs-agent/top
btrfs subvolume snapshot /run/blankonlabs-agent/top/@snapshots/images/pc@v7 /run/blankonlabs-agent/top/@new   # rw copy
mv /run/blankonlabs-agent/top/@     /run/blankonlabs-agent/top/@snapshots/pre-reset/<ts>
mv /run/blankonlabs-agent/top/@new  /run/blankonlabs-agent/top/@
# reboot → fstab/GRUB mount subvol=@ → now running v7
```

A mounted subvolume can be renamed: the running system keeps working, and the
change takes effect at the next boot. The whole operation is a few metadata
updates, so it finishes in milliseconds and needs no extra disk space.

Per-node data must not live in the image. That covers `/etc/machine-id`, SSH
host keys, the hostname, and the agent identity. Either keep them outside `@`
(the agent state is already in `@agent`) or regenerate and re-apply them on
first boot of a new image. `systemd-firstboot` and an empty `/etc/machine-id`
handle part of this.

### 7.3 Bootloader: one design for BIOS and UEFI

**The problem.** Part of GRUB lives outside btrfs: the core image sits in the
BIOS boot partition on BIOS machines and on the ESP on UEFI machines, and
neither is rolled back. On BIOS, and on UEFI with unsigned GRUB, the core
loads its modules from `/boot/grub/<platform>`. If those modules lived in `@`,
upgrading GRUB and then rolling back would mismatch core and modules, and the
machine would not boot. Debian's `grub-pc` and `grub-efi` packages also run
`grub-install` and `update-grub` from their maintainer scripts, so any apt run
inside a profile could rewrite the bootloader.

**Decision: the bootloader is a separate layer that the agent owns and that
images never touch.**

- **Disk layout (the same on every node, written by our installer):** GPT with
  1. a 1 MiB `bios_grub` partition, used on BIOS;
  2. a 512 MiB ESP (FAT32), used on UEFI;
  3. one btrfs partition for everything else.

  One partition table boots both ways, so the installer, images and agent
  don't branch on firmware type beyond the single `grub-install` call.
- **`/boot/grub` is its own subvolume, `@grub`, outside `@`.** The GRUB
  modules and the core image are installed and upgraded together by an agent
  job, so they always match no matter which image is active.
- **The agent writes a static `grub.cfg`.** It boots `/@/vmlinuz` and
  `/@/initrd.img`, the symlinks Debian keeps to the newest installed kernel,
  with `root=UUID=<btrfs> rootflags=subvol=@`. It also has a fallback entry
  for `/@/vmlinuz.old`. Because the config only names symlinks, it boots
  whichever kernel the current `@` contains, and it never needs regenerating
  after an image switch.
- **Images don't touch the bootloader.** During the image build, the grub
  packages are put on hold and `update-grub` / `grub-install` are disabled
  with `dpkg-divert`. A kernel upgrade inside a profile only updates the
  `/vmlinuz` symlinks, which the static config already follows.
- **UEFI with Secure Boot:** use `shim-signed` + `grub-efi-amd64-signed`. The
  signed GRUB is monolithic, with all modules built in, and the small
  `grub.cfg` on the ESP just loads `/boot/grub/grub.cfg` from `@grub`.
  Without Secure Boot, plain `grub-efi-amd64` works the same way as BIOS.
- **Emergency menu:** the agent adds a submenu that lists the snapshots in
  `@snapshots` (the same job as `grub-btrfs`, generated by us), so a human at
  the console can boot any snapshot.

**This must be tested on real hardware in phase 0**, on at least one BIOS
machine and one UEFI machine. Some older firmware won't boot from a hybrid
GPT on BIOS. If the lab has such machines, the installer falls back to MBR on
them.

### 7.4 Reset on demand

There is no automatic reset at boot. A **teacher or admin triggers a reset**
from the master for one node, a room, or a selection of nodes. Choices:

| Reset scope | What happens |
|---|---|
| `homes` | Log out managed users and restore each managed home from the template. Users and their passwords stay. No reboot needed. Use it to clean up between two sessions of the same class. |
| `system` | Rename-swap `@` back to a fresh copy of the current image (§7.2), delete the managed users' homes, then reboot. The node is exactly as it was when the image was installed: **all managed users are gone.** This is "prepare the room for the next class". |
| `switch <profile@ver>` | Like `system`, but onto a different image. Managed users and their homes are pruned. |

After a `system` reset or a `switch`, the teacher recreates accounts from the
master, for example from a saved class list (§5.3).

Every reset keeps the replaced subvolume as a `pre-reset/<ts>` snapshot for a
while, so a mistaken reset can be undone.

Resets are destructive, so the UI must show **who is logged in on the target
nodes** and ask for confirmation. It can also be scheduled, for example "reset
lab2 at 07:00 every Monday".

Automatic reset at every boot (the Deep Freeze model, done in the initramfs)
is out of scope. The layout doesn't prevent adding it later.

### 7.5 Retention

- Images: keep the current image and the previous one, which can be pinned.
- `pre-apt` snapshots: keep the last N, or the last N days.
- Snapshots share blocks, so they cost almost nothing until the data diverges.
  Still, monitor free space: running out of space on btrfs is painful. The
  agent should refuse a new snapshot below a free-space threshold and tell the
  master.

## 8. Provisioning nodes

**Decision: every node is wiped and reinstalled.** Existing lab installations
aren't migrated in place. The design depends on every node having the same
layout, so there are two ways in: our own installer, booted over the network
(PXE) or from USB, or a fresh stock Debian install that meets the requirements
and is converted with `blankonlabs-agent adopt`.

The installer never wipes a disk until the master approves that exact PC.
A room is installed in one batch: all PCs boot the installer, the admin
approves and names them on the master, and the image is sent to all of them
at once over multicast.

Hardware and BIOS requirements, the network setup (proxy DHCP, iPXE), the
installation flow, first boot, and adoption are in
[node-setup.md](node-setup.md).

## 9. Security (this is root-on-every-node software)

Whoever controls the master controls the lab, so plan for that:

- **mTLS with per-node certificates**, issued by a dedicated master CA. Revoke
  one certificate when a node is stolen or retired.
- **Signed jobs.** Besides TLS, the master signs every job with an ed25519 key
  and the agent verifies before running it. A compromised network position or
  a stolen node certificate is then not enough to give orders.
- **Typed jobs by default.** The agent executes known job types with validated
  parameters. "Run arbitrary script" exists but is admin-only, audited, and can
  be disabled entirely in agent config.
- **RBAC on the master** (§10.1). Teachers can only act on rooms they are
  assigned to, and only with teacher-level actions. Admins can edit profiles,
  run scripts, and enroll nodes.
- **An append-only audit log** of who did what, to which nodes, and when.
- **2FA** for master logins.
- The master has a single-admin-machine blast radius. Back it up (profiles are
  in git; also the DB and the CA key) and keep it off the student network
  segment if possible.

## 10. Master (`blankonlabs-master`)

- **Storage:** SQLite is plenty for about 40 nodes and a few dozen teacher
  accounts.
  Profiles and files live in a git repo on disk.
- **Grouping:** rooms and labels such as `room=lab2` and `gpu=true`. Targets
  are label selectors.
- **Rollouts:** canary (1 node), then batches of N, stopping on failure rate.
  Use this for images and updates.
- **Image builder:** runs debootstrap and apt in a container or chroot on the
  master against the aptly snapshot, then makes a read-only snapshot and stores
  it in the master's own btrfs, so the master needs btrfs too.
- **UI:** the `blankonlabs-master` desktop app; see [master-app.md](master-app.md) §5
  for its views, including the "prepare room for next class" flow.
- **Power:** wake-on-LAN from the master using MACs from the facts; shutdown
  and reboot through the agent and logind.
- **CLI (`blankonlabs-ctl`):** everything the UI does, scriptable, for example
  `blankonlabs-ctl apply programming-class@v7 --target room=lab2 --canary 1`.

### 10.1 Many teachers

Many teachers share the master, so the desktop app is the main product and
access control is part of the MVP, not later polish.

**Roles:**

| Role | Can do |
|---|---|
| Admin | Everything: enroll nodes, edit profiles and images, run scripts, manage teachers, see the full audit log. |
| Teacher | In the rooms they are assigned to: see nodes and who is logged in, lock screens, log users out, power on and off, reset (§7.4), switch to an approved profile, install packages from an admin-approved list, manage the student accounts in their classes. |
| Viewer (optional) | Read-only access to the room map. |

**Conflicts between teachers.** Two teachers can act on the same room at the
same time, for example one resetting lab2 while another is teaching in it.
Proposed handling:

- **Room bookings.** The master holds a simple timetable of which teacher has
  which room when. During a booking, destructive actions on that room (reset,
  switch, power off) are only allowed for the booking teacher or an admin.
- **One job at a time per node.** The master queues a node's jobs in order and
  never runs two jobs on it at once. Conflicting jobs wait or are rejected
  with a clear reason.
- **Confirm destructive actions.** Before a reset or power-off, show the
  logged-in users on the target nodes and who booked the room.

**Accounts:** teachers log in to the master with their own accounts (local to
the master, with 2FA), never with a shared login. Every action in the audit
log carries the teacher's name.

**Classes:** a teacher groups student accounts into classes, so "reset
passwords for class 10A" or "create accounts for this list" works in one step,
including CSV import of a student list.

## 11. Phasing

| Phase | Scope |
|---|---|
| **0: spike** | Agent and master with gRPC + mTLS. Node registers, reports facts, master runs one job type (`apt install`) as a transient unit and streams logs back. **Installer prototype: partition, subvolumes, GRUB on one BIOS and one UEFI machine, and a rename-swap rollback that boots on both.** This is the riskiest part, so it gets proven first. |
| **1: MVP** | Installer (USB), enrollment, room map UI, teacher and admin accounts with roles and the audit log, managed users and passwords, Mode A apt jobs with pre/post snapshots, power control, on-demand `homes` / `system` reset, apt-cacher-ng. |
| **2: environments** | Profiles, aptly pinning, image builder, btrfs send/receive distribution, switch-image with boot assessment and auto-rollback, drift reporting. |
| **3: lab polish** | Room bookings, classes and CSV import, scheduled resets, PXE installer, 2FA. |

## 12. Answers so far

| Question | Answer | What it changed |
|---|---|---|
| Scale | About 40 nodes | SQLite on the master; one master is enough. |
| Existing machines | Not supported. Every node is reinstalled. | Our installer, or a fresh stock Debian install adopted with `blankonlabs-agent adopt` (§8, node-setup.md). |
| Firmware | Support both BIOS and UEFI | Hybrid GPT layout and an agent-owned bootloader (§7.3). |
| Identity | Local accounts only, managed from the master | Users are pruned on image switch and system reset; teachers recreate them (§5.3). |
| Reset policy | On demand from the master, not at every boot | Reset is a job with scopes; no initramfs work (§7.4). |
| Who uses the master | Many teachers | Roles, room bookings, and the audit log move into the MVP (§10.1). |

## 13. Still open

1. **Network:** are all 40 nodes on one LAN with the master? Is there internet
   access, or is it offline or slow? This affects the aptly mirror size and
   whether PXE is practical.
2. **Hardware variety:** are machines identical within a room? This affects
   image portability: proprietary GPU drivers, Wi-Fi firmware.
3. **Debian version and desktop:** plain Debian trixie, or BlankOn on top?
   Which desktop and display manager? This affects session handling.
4. **Student passwords:** can students change their own password, through a
   page on the master, or do only teachers set them (§5.3)?
5. **Exam mode:** network lockdown, USB block, kiosk browser? It could be just
   a profile, but it might need special job types.
6. **Packaging:** ship `blankonlabs-agent` as a `.deb` from our own aptly repo
   (self-update via apt), or let it update itself as a binary? Rolling back an
   image can also downgrade the agent, so the protocol must tolerate version
   skew.
