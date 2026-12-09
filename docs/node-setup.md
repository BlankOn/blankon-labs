# Preparing a node

Status: brainstorming. How a lab PC becomes a node: what it needs, how it is
installed, and what happens on first boot. This builds on `design.md` (btrfs
layout §7, bootloader §7.3) and `vm-golden-image.md` (images).

## 1. Summary

1. Check the hardware and set a few BIOS/UEFI options (§2, §3).
2. Boot the PC from the network (PXE) or from a USB stick. The installer starts
   by itself and registers with the master (§5).
3. On the master PC, the admin sees the waiting PCs, gives them names and a
   room, and clicks **Install** (§6).
4. The installer wipes the disk, creates the layout, and receives the room's
   image from the master, sent to all PCs at once (§7).
5. The PC reboots into the lab image, connects to the master, and is ready.
   Teachers then create student accounts (§8).

Target: **a room of 40 PCs installed in under 30 minutes**, with one person
walking around to switch them on.

## 2. Hardware requirements

| Item | Requirement | Notes |
|---|---|---|
| CPU | x86-64 (amd64) | Nodes don't need KVM; only the master runs VMs. |
| Firmware | BIOS or UEFI | Both supported (design §7.3). |
| RAM | Whatever the lab image needs; 4 GB minimum for a desktop, 8 GB recommended | |
| **Disk** | **One internal disk, at least 3× the image size.** For a 20 GB image: 64 GB minimum, 128 GB or more recommended | Room for the current image, the previous image (for rollback), an incoming image during a switch, and snapshots. SSD strongly recommended. |
| Network | **Wired Ethernet**, ideally 1 Gbit/s | PXE, wake-on-LAN, and multicast need a wired NIC. Wi-Fi-only PCs can use the USB installer but install and update much more slowly. |
| GPU | Anything Debian supports | Proprietary NVIDIA drivers are possible but complicate Secure Boot (§3). |

**The whole disk belongs to the lab system.** Dual boot (for example with
Windows) is not supported in this design. See the open questions (§10).

## 3. BIOS/UEFI settings (once per PC)

| Setting | Value | Why |
|---|---|---|
| **SATA/NVMe mode** | **AHCI**, not RAID / Intel RST | In RAID/RST mode Linux often can't see the disk at all. Common on office PCs shipped with Windows. |
| Network boot (PXE) | Enabled | For installing over the network. |
| Boot order | Internal disk first; network only from the one-time boot menu (F12 or similar) | A PC must never reinstall itself just because the disk failed to boot. |
| **Wake-on-LAN** | Enabled | The master powers rooms on. Also needs "deep sleep"/"ErP" power saving **disabled** on many boards, or the NIC loses power. |
| Secure Boot | **Off** in the first version | Debian's signed shim, GRUB, and kernel do support Secure Boot, but proprietary drivers then need key enrollment (MOK) on every PC. Revisit later. |
| BIOS admin password | Set, same on all PCs | Stops students from changing the boot order and booting their own USB stick. |
| Fast boot | Off | Some firmware skips USB and network initialization with it on. |

If the PCs are identical models, checking this on one PC and applying it to
the rest by hand (or with the vendor's BIOS config tool) is quick.

## 4. Network requirements

- **Nodes and the master on the same network segment (one VLAN)** for PXE,
  wake-on-LAN, and multicast. Routed or multi-VLAN setups need DHCP relay and
  IGMP configuration. Doable, but not in the first version.
- **Don't replace the lab's DHCP server.** The master runs `dnsmasq` in
  **proxy DHCP** mode: the existing router still hands out IP addresses, and
  the master only adds the network boot information. Nothing needs changing on
  the router.
- **Network boot chain:** firmware PXE → iPXE (over TFTP) → the installer's
  kernel and initramfs over **HTTP** from the master, which is much faster
  than TFTP for large files.
- **Multicast** must pass through the lab switch. Unmanaged switches flood it
  to all ports, which is fine on a dedicated lab switch. Managed switches need
  IGMP snooping configured sensibly. Unicast is the fallback (§7).

## 5. Installation methods

| Method | When | How |
|---|---|---|
| **Network (PXE)** | Main method. Rooms of identical PCs on wired Ethernet. | Press the one-time boot key and choose network boot. |
| **USB stick** | PCs without working PXE, Wi-Fi-only PCs, a PC on another network | The same installer on a USB stick, made on the master ("Create installer USB" in the app). |
| **Adopt a stock Debian install** | Odd cases: someone already installed Debian correctly, or the custom installer fails on some hardware | Install Debian with the choices in §9, then run `blankonlabs-agent adopt`. |

All three end in the same disk layout, so the rest of the system doesn't care
which was used.

### The installer

A small Debian live system (built with `live-build`): a kernel, an initramfs,
`btrfs-progs`, GRUB for BIOS and UEFI, `udp-receiver`, and our installer,
which is the `blankonlabs-agent` binary started as `blankonlabs-agent install`. One binary means
the installer and the agent share the layout and image code. It shows a
simple full-screen text UI on the PC's monitor.

## 6. Bulk installation flow (a room of 40)

The installer **never wipes a disk until the master approves that exact PC.**
Without that rule, any PC that accidentally boots from the network (a
teacher's laptop, for example) would be erased.

1. **Boot all PCs into the installer** (network boot key, or USB). Each one
   collects facts (MAC address, model, serial number, disk, RAM, firmware type),
   contacts the master, and shows on its screen:

   ```
   ┌──────────────────────────────────────┐
   │  BlankOn Labs installer               │
   │                                       │
   │  Waiting for approval on the master   │
   │                                       │
   │           Code:  K7-42                │
   │                                       │
   │  Disk: Samsung SSD 256 GB  (UEFI)     │
   └──────────────────────────────────────┘
   ```

2. **On the master app**, an "Install nodes" screen lists the waiting PCs with
   the same short codes, plus their hardware, and flags problems (disk too
   small, disk in RAID mode, multiple disks).
3. The admin picks the **room** and the **image**, then assigns **names**:
   either automatically in the order the PCs appeared (switch them on in seat
   order: PC-01, PC-02, ...) or one by one by matching the code on each
   screen.
4. The admin clicks **Install** and confirms that these disks will be wiped.
   This is the only destructive approval.
5. Every approved installer, in parallel:
   1. picks the target disk: the only internal non-removable disk. With more
      than one, the admin must have chosen in step 3;
   2. wipes it and partitions it: GPT, 1 MiB `bios_grub`, 512 MiB ESP, the
      rest btrfs (design §7.3);
   3. creates the btrfs filesystem labeled `blankonlabs-root` and the subvolumes from
      design §7.1;
   4. receives the image into `@snapshots/images/`, over multicast or a
      chain relay (§7);
   5. creates `@` as a writable snapshot of the image, plus the home
      template;
   6. installs GRUB for the detected firmware into `@grub` and writes the
      agent-owned `grub.cfg`;
   7. writes the node identity into `@agent`: name, room, and the node
      certificate (signed by the master during approval, so there is no
      second enrollment step);
   8. reports done and reboots.

**The master starts the transfer once all approved PCs are ready to
receive**, so a 15 GB image (about 8 GB compressed) goes over the network
once for the whole room, not once per PC. At around 100 MB/s that's under
2 minutes, plus a few minutes for partitioning and GRUB. PCs that miss the
transfer (crashed, joined late) get it afterwards in a second, smaller chain
or by unicast from the master.

## 7. Image transfer details

The bulk installer uses **multicast** (the lab's unmanaged switches flood it to
every port, so no setup is needed), with unicast from the master for PCs that
miss the session. Either way the room gets the image in a few
minutes. The master publishes a checksum of the stream and the installer
refuses to continue if it doesn't match. See
[image-transfer.md](image-transfer.md).

## 8. First boot

1. GRUB boots `@`, which is the room's image.
2. systemd generates a new `/etc/machine-id`, and SSH host keys are generated,
   both removed when the image was sealed.
3. `blankonlabs-agent` reads its identity from `@agent`, sets the hostname (`PC-07`),
   and connects to the master with its certificate.
4. The master marks the node **online** in the room map. The boot is confirmed
   good (design §5.1, boot assessment).
5. The login screen shows only the image's built-in admin account. Teachers
   create student accounts from the master (design §5.3).

**Reinstalling one PC later** (replaced disk, broken system): the same flow
with a single PC. The admin can also mark an existing node "reinstall on
next network boot", so the master approves it automatically and keeps its
name and room.

## 9. Adopting a stock Debian install

A machine installed with the normal Debian installer can also become a node,
as long as it was installed with the right choices. A one-time
`blankonlabs-agent adopt` step fixes the rest. The disk format is the only part that
can't be fixed afterwards.

**Requirements (checked by `blankonlabs-agent adopt --check`):**

| Requirement | Why | How to get it in the Debian installer |
|---|---|---|
| Debian stable (trixie) or a system made from it (BlankOn, Ubuntu, ...), amd64 | The tools and layout the agent expects | Netinst image; for BlankOn, its installer with btrfs |
| **Root filesystem is btrfs** | Snapshots, rename-swap, send/receive | Manual partitioning: choose btrfs for `/`. The default ext4 is a dead end and means reinstalling. |
| **`/`, `/boot`, and `/home` on that one btrfs filesystem** | The kernel must roll back with its modules (design §7.1); homes become subvolumes | Don't create a separate `/boot` or `/home` partition. Guided "all files in one partition" with btrfs does this. |
| btrfs on one device | Simpler space accounting and repair | One disk for the system. Extra data disks may exist, but nothing manages them. |
| No LUKS encryption | Unattended reboots after reset and switch can't type a passphrase | Don't pick "encrypted". |
| Plain partition, not LVM | LVM works under btrfs but adds a layer for no gain | Don't pick guided LVM. |
| BIOS or UEFI, MBR or GPT | Either works; the agent installs GRUB for whatever it finds | Default choices are fine |
| Swap | Any kind | The installer's swap partition is fine |
| Free space at least 3× the image size | Snapshots and received images | A disk sized for the lab image |
| Reaches the master on the network | Enrollment | |

**What `blankonlabs-agent adopt` does** (online, then one reboot):

1. Finds the root subvolume from `/proc/self/mountinfo`. Debian's installer
   names it `@rootfs`, but don't rely on the name.
2. Labels the btrfs filesystem `blankonlabs-root`, mounts its top level, and creates
   `@home`, `@log`, `@agent`, `@cache`, `@grub`, and `@snapshots`, copying
   the existing data into them with `cp --reflink` (instant, no extra space).
3. **Snapshots** the root subvolume to `@` rather than renaming it, and writes
   the new fstab only inside `@`. The original stays untouched and bootable
   from a GRUB fallback entry until the node is confirmed working.
4. Moves the bootloader to the agent-owned setup from design §7.3: GRUB into
   `@grub`, reinstalled to the existing MBR or ESP, the static `grub.cfg`, the
   grub packages held, and `update-grub` diverted.
5. Installs the agent, enrolls with the master (the admin approves it in the
   app), and disables `unattended-upgrades`.
6. Reboots. After boot, the agent checks the layout, cleans up the old
   directories that the new subvolumes now cover, and retires the original
   subvolume to `@snapshots/pre-adopt`.

A full example with commands and before/after state is in
[adopt-walkthrough.md](adopt-walkthrough.md).

**After adoption:**

- **Before the first switch, the node has no master-built image.** Adopt takes
  a read-only snapshot, `images/local-baseline`, and a `system` reset returns
  to it. The first `switch` to a master image replaces the system completely.
  After that, the node behaves like one made by our installer, apart from its
  partition table, which doesn't matter.
- **Everything not in the master image is lost on the first switch.** That
  includes the user account created in the Debian installer. Only the image's
  built-in admin account survives, which is consistent with design §5.3.

## 10. Open questions

1. **Dual boot:** do any labs need Windows next to the lab system? If yes, the
   installer must keep a Windows partition and share the disk, and the
   "wipe the whole disk" rule changes.
2. **Network:** are all PCs in a room on one switch and one VLAN with the
   master? Does the lab switch handle multicast?
3. **Hardware:** are the PCs in a room the same model? Does any have only
   Wi-Fi? Is any old enough to lack 64-bit or have a small disk?
4. **BIOS access:** can we set BIOS options on every PC (is there an existing
   BIOS password, are they vendor-locked)?
5. **Image size:** roughly how big will lab images be (office only, or IDEs,
   Android SDK, and so on)? This sets the disk requirement.
