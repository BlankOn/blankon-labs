# Alternative: teacher-prepared VM as the golden image

Status: brainstorming. This builds on `design.md` and reuses its btrfs layout
and send/receive distribution. The VM screen and snapshots are shown in the
native master app, not a browser: see `master-app.md`.

## 1. The idea

Instead of describing an environment in a profile (YAML), a teacher **prepares
it by hand in a virtual machine** running on the master: install software,
configure the desktop, set browser bookmarks, add course files. It works like
preparing a VirtualBox VM. When the teacher is done, they **deploy** it, and
every node in the room ends up running exactly what the VM had.

## 2. Is it possible? Yes, and it fits the existing design well

The key move: **the VM's disk uses the same btrfs layout as a real node**
(`@`, `@home`, `@snapshots`, and the rest from §7.1 of the design). The VM
really is just another node, one that happens to be virtual. Then:

```
 Teacher (blankonlabs-master app)          MASTER (blankonlabs-masterd)                 NODES
 ───────────────────────    ───────────────────────────────          ───────
 "Edit lab image" ───────▶  start VM (QEMU/KVM via QMP)
 VM screen in the app  ◀──▶ VM disk: raw file, btrfs inside
 "Save version"   ───────▶  shut down VM
                            mount VM disk on master
                            seal (clean identity, logs, ...)
                            ro snapshot images/<name>@vN
 "Deploy to lab2" ───────▶  btrfs send -p @vN-1 @vN  ───────────▶  btrfs receive
                                                                    rename-swap @
                                                                    reboot
```

So the VM **replaces the image builder** (debootstrap + apt + YAML) with a
person clicking around. Distribution, switching, rollback, boot assessment,
and resets all stay exactly as designed.

## 3. Pieces

### 3.1 VM hosting on the master

- **QEMU/KVM, driven directly over QMP by `blankonlabs-masterd`.** No libvirt: the
  daemon only needs start, stop, pause, and display connections, and QMP gives
  all of that without another daemon. The master needs a CPU with KVM support
  and enough RAM for the VMs teachers edit at the same time (for example 4 GB
  each).
- **Console in the native app:** QEMU's D-Bus display, rendered in the GTK4 app, with
  audio, clipboard, and **USB redirection**, so a teacher can test with an
  Arduino or a webcam. VNC is the fallback for a remote app. Details in
  `master-app.md` §3.
- **VM disk:** a raw file on the master's own btrfs. Making a working copy for
  a teacher is `cp --reflink`, which is instant and shares blocks until they
  diverge. VM snapshots (undo while editing) are also reflink copies, managed
  in the app's snapshot tree (`master-app.md` §4).
- **Firmware:** boot the VM with UEFI (OVMF) or SeaBIOS. It doesn't matter,
  because the image never contains the bootloader (§7.3 of the design): GRUB is
  owned by the agent on each node.

### 3.2 Editing session

1. The teacher clicks "Edit" on an image, for example `programming@v4`. The
   master reflink-copies the VM disk and boots it.
2. The teacher works inside the VM as a **template user**: a special account
   whose home folder becomes the home template for every student (see §3.4).
   For admin work inside the VM they get sudo, but only inside the VM.
3. The teacher can undo to a checkpoint at any time ("Snapshot now",
   "Revert"), like VirtualBox.
4. "Save version" shuts the VM down cleanly and captures it (§3.3). "Discard"
   throws the copy away.

Several teachers can edit different images at the same time, each in their
own VM.

### 3.3 Capture: sealing the image

A sealing step, like Windows sysprep, makes sure no machine identity leaks
from the VM to 40 nodes. It runs **offline on the master with the VM disk
mounted**, not inside the VM, so nothing in the guest can interfere.
`virt-sysprep` from `libguestfs-tools` already does most of it:

- empty `/etc/machine-id` (regenerated at first boot on each node);
- delete SSH host keys (regenerated at first boot);
- delete logs, apt cache, shell history, temp files, crash dumps;
- remove VM-only packages (`qemu-guest-agent`, `spice-vdagent`) or leave them,
  since they are harmless on real hardware;
- reset NetworkManager connection UUIDs and anything else tied to the VM's
  MAC address.

Then the master takes a read-only snapshot inside the VM disk,
`@snapshots/images/<name>@vN`, and keeps the previous version's snapshot there
too, so it can produce an **incremental** send stream.

**Filesystem UUIDs:** the VM disk's btrfs has a different UUID from each
node's. So `/etc/fstab` in images must mount by **label**
(`LABEL=blankonlabs-root,subvol=@home`), never by UUID. The installer, `adopt`, and the
VM template all label the filesystem `blankonlabs-root`.

**Duplicate UUID gotcha on the master:** reflink copies of a VM disk carry the
same btrfs UUID. Mounting two filesystems with the same UUID at once confuses
btrfs. The master mounts one VM disk at a time for capture, or gives each copy
a new UUID with `btrfstune -U`/`-M`.

### 3.4 Users and the home template

Users are pruned on every switch (design §5.3), so the VM can't simply carry
student accounts. Instead:

- The VM has one **template account**. When the image is captured, its home is
  saved as a separate read-only snapshot, `images/<name>@vN-home`, and sent
  along.
- When a teacher creates student accounts on nodes, each new home is a
  snapshot of that template, with the owner changed (fast with btrfs). Every
  student gets the IDE settings, bookmarks, and desktop layout the teacher
  prepared.
- The `homes` reset restores each home from the same template.

Paths inside config files can contain the template's username (for example
`/home/template/...`). The capture step should warn when it finds them, or we
pick a template username and home path convention that makes this rare.

### 3.5 Deploying to the room

Deploy is the existing switch job: receive, rename-swap, reboot, boot
assessment, with a canary node first.

**Transfer:** a full image goes to a whole room in a few minutes with a
chain relay or multicast, updates are incremental, and images can be
pre-staged in the background so the switch itself takes under a minute.
Details in [image-transfer.md](image-transfer.md).

## 4. Hardware differences: VM vs. real machines

The VM runs on virtual hardware, and the nodes don't. Debian copes with this
mostly on its own, but not completely:

| Concern | Handling |
|---|---|
| Disk and network drivers | Debian's generic kernel and default initramfs (`MODULES=most`) include drivers for real hardware. Fine. |
| Firmware | The base image must include the firmware packages the real nodes need (`firmware-linux-nonfree`, `firmware-realtek`, `firmware-iwlwifi`, `firmware-amd-graphics`, and so on), even though the VM doesn't. An admin maintains this in the base. |
| GPU drivers | Mesa works everywhere. Proprietary NVIDIA drivers can be installed in the VM (DKMS builds them for the image's kernel) but are only testable on a real node. |
| Display settings | Resolutions and monitor layouts the teacher sets in the VM won't match the lab monitors. Don't capture monitor config files, or reset them during sealing. |
| Peripherals | Printers, projectors, lab-specific USB devices: SPICE USB redirection helps, but some things only show up on real hardware. |

**Rule: always deploy to one real test node first.** This is the canary stage
of the rollout, shown to the teacher as "try it on PC-01 first".

## 5. Layers: admin base + teacher image

The VM approach and the profile approach work together:

```
 Debian + firmware + agent + lab policy  ← admin, built from a profile (reproducible)
            │ reflink copy
            ▼
 Teacher image "programming@v4"          ← teacher, edited by hand in the VM
```

- An **admin builds the base** declaratively: firmware, the agent, apt
  pinning, the local admin account, security policy. That keeps the parts
  that must be right on real hardware out of teachers' hands.
- Teachers **start their VM from the base** and add their course software and
  settings.

**Catch: btrfs can't rebase.** When the admin updates the base (for example a
security update), existing teacher images don't pick it up automatically;
there is no merge for snapshots. Options:

- the master runs `apt upgrade` on each teacher image as a job, since the VM is
  just a node (boot the VM headless, run the job, capture a new version);
- or the teacher image is rebuilt from the new base. That is only practical if
  teachers' changes are recorded (§6).

## 6. Seeing what a teacher changed

A hand-made image is a black box unless the master records the changes. At
capture time, the master can show:

- **packages added and removed:** compare `dpkg -l` in the base and in the new
  version;
- **files changed:** `btrfs send -p` against the previous version, piped into
  `btrfs receive --dump`, lists every path that was created, modified, or
  deleted;
- size of the update to send.

This is shown to the teacher before deploying ("you installed 12 packages and
changed 1,240 files; 380 MB to send") and stored with the version. It also
helps an admin review the image.

## 7. Security

A teacher has root inside the VM, so they can put **anything** into an image
that then runs on every node in the room. Mitigations:

- teachers only deploy to rooms they are assigned to (RBAC, design §10.1);
- optionally, deploying a new image needs admin approval, with the change
  report from §6;
- the VM's network is restricted (for example only the apt cache and the
  internet through a proxy, not the lab network or the master's admin
  interfaces);
- all editing sessions and deploys go into the audit log.

## 8. Another variant: nodes run the VM themselves

Instead of copying the VM's contents onto real hardware, each node could run a
minimal Debian host that boots straight into a full-screen VM running the
teacher's image.

| | Pro | Con |
|---|---|---|
| Reset | Instant: discard a QEMU overlay file, no reboot of the host | |
| Hardware | The image only ever sees virtual hardware, so no driver or firmware concerns, and identical to what the teacher tested | Weaker performance, especially graphics (3D, video, games), and more RAM needed |
| Peripherals | | USB, webcams, audio, and projectors pass through the VM, which is fragile |
| Maintenance | | Two operating systems per node: host and guest |

This might suit exam mode or labs with strong PCs, but it hurts on weaker lab
machines and for anything graphics-heavy. **Recommendation:** capture the VM
and run it natively on the nodes (§2 to §7), and keep this variant in mind for
special cases.

## 9. Open questions

1. Does the master have the hardware for this (KVM CPU, RAM for several
   concurrent VMs, disk for images)?
2. How much do teachers need to customize: just installing software (a profile
   with a package checklist would do), or desktop settings and files too
   (only a VM captures those easily)?
3. Should deploying a teacher-made image need admin approval?
4. Is multicast (udpcast) available on the lab network, or do switches block
   or flood it?

## 10. Other distributions: Debian, Fedora, openSUSE

A VM can run Debian (and systems made from it, such as BlankOn), Fedora or
openSUSE. The lab computers themselves are still adopted from a Debian
install (`blankonlabs-agent adopt`); after that they can run an image of any of the
three, because the computer's boot loader, disk layout and identity are the
node's own and only the system changes.

An image is **one btrfs subvolume** that a node starts as
`/<subvolume>/vmlinuz` + `/<subvolume>/initrd.img` with
`root=LABEL=blankonlabs-root rootflags=subvol=@`. The three installers don't produce
that in the same way:

| | Debian | Fedora | openSUSE |
|---|---|---|---|
| Where the system is | subvolume `@rootfs` | subvolume `root` | the filesystem's *default* subvolume, a snapper snapshot: `@/.snapshots/1/snapshot` |
| Other parts of the system | none: all in one subvolume | `/home` in subvolume `home`; `/boot` in an ext4 partition | `/var`, `/usr/local`, `/opt`, `/root`, `/srv`, `/home` each in a subvolume of its own |
| Kernel | `/boot/vmlinuz-<v>`, with a `/vmlinuz` link | `/usr/lib/modules/<v>/vmlinuz`, copied to the `/boot` partition | `/usr/lib/modules/<v>/vmlinuz` (Tumbleweed) or `/boot/vmlinuz-<v>` (Leap) |
| initrd | initramfs-tools: drivers for most hardware | dracut: only the drivers of the machine it was built on | dracut: the same |
| Boot menu | `update-grub` | one file per kernel (Boot Loader Specification) | `grub2-mkconfig`, or one file per kernel |
| File labels | none (AppArmor goes by path) | SELinux: every file carries a label | none (AppArmor) |

Why they differ: openSUSE splits the system so that snapper can roll back
`/` (programs, settings) without rolling back data that must not go back in
time (`/var`: databases, logs), and it boots whichever snapshot is the
default. Fedora keeps `/boot` outside btrfs because its boot loader setup
predates btrfs as the default and reads kernels from a plain partition.
Both build small, machine-specific initrds because a PC normally only ever
boots itself. Debian does none of this: one subvolume, kernel links at `/`,
a general initrd.

What the master does when a snapshot is taken (`capture.rs`):

1. Finds the system: the default subvolume if there is one, else `@`,
   `@rootfs`, `root`, or the top level.
2. Reads its `/etc/fstab` and copies every part kept in another subvolume
   into the work copy (reflinked where btrfs allows it), except what nodes
   keep per computer or don't need: `/home`, `/.snapshots`, the boot
   loader's files, `/tmp`. The image is one subvolume again.
3. Checks that nodes can start it: `/vmlinuz` and `/initrd.img` links, or a
   kernel in `/usr/lib/modules` or `/boot` plus `dracut`. A separate
   `/boot` partition is fine as long as the kernel is also in
   `/usr/lib/modules` (Fedora).

What each node does when it switches to such an image (`blankonlabs-agent`,
`boot.rs`), before the restart:

1. Runs the image's own `dracut --no-hostonly` (inside the image, for the
   image's kernel) to build `/boot/initrd-blankonlabs.img` with drivers for
   any computer. The initrd from the VM would only know the VM's virtual
   disk. This takes about a minute per computer.
2. Adds the `/vmlinuz` and `/initrd.img` links.
3. With SELinux on (Fedora), creates `/.autorelabel`: files written from
   outside the system (sealing, the agent, the node's own hostname and
   network settings) have no label, so the system labels everything on its
   first start and restarts once more.

The master never runs programs from the VM's disk; it only reads and copies
files. dracut runs on the nodes, which run the image anyway.

Not handled: systems with a read-only root (openSUSE MicroOS/Aeon, Fedora
Silverblue), encrypted disks, and a kernel that exists only in a separate
`/boot` partition.
