# Running the master on Windows

Status: brainstorming. Could the master (blankonlabs-masterd and the desktop app) run
on a Windows PC, still managing Linux VMs and talking to Linux nodes? Yes,
mostly; three parts are Linux-specific and need a different design rather
than a port.

The nodes don't change at all: they talk gRPC/TLS to "a master" and don't
care what it runs on.

## 1. What carries over as is

- gRPC (tonic), TLS (rustls), the lab CA, SQLite, PIN pairing (SPAKE2) and
  UDP discovery: portable Rust. Windows Firewall prompts for TCP 7443 and
  TCP+UDP 7444 (and the multicast ports).
- The VNC client (`crates/gui/src/vnc.rs`): plain Rust over any byte stream.
  QEMU's VNC would listen on a localhost TCP port instead of a Unix socket.
- The protocol (`lab.proto`), the deploy flow (`deploy.rs`), jobs and the
  database: unchanged.

## 2. What needs rework

| Part | Linux today | Windows |
|---|---|---|
| App ↔ daemon | Unix socket, access by the `blankonlabs-master` group (`SO_PEERCRED`, `access.rs`) | A named pipe or localhost TCP with Windows accounts; or one process (app + master) with the master as a Windows service |
| VMs (`vm.rs`) | QEMU + KVM, QMP and VNC on Unix sockets | QEMU with WHPX (Windows Hypervisor Platform): works, somewhat slower than KVM; QMP and VNC over localhost TCP. Hyper-V is the alternative, with a completely different API |
| Capture (`capture.rs`) | `losetup` + mounting the VM's btrfs on the master, as root | No native btrfs on Windows. WinBtrfs is third-party; not trusted with images. See §3 |
| Multicast | `udp-sender` (udpcast) | An old Windows build of udpcast exists; better: our own sender in Rust (§4) |
| Desktop app | GTK4 + libadwaita, native | Runs on Windows (MSYS2 / gvsbuild), but looks GNOME-like and the installer is large (GTK runtime) |
| Setup (`blankonlabs-masterd setup`, pkexec) | systemd unit, group, pkexec | A Windows service and an installer (MSI/NSIS) that asks for elevation once |

## 3. Capture in a helper VM (worth doing on Linux too)

Instead of the master mounting the VM's disk, it boots a tiny Linux
appliance (a kernel and an initramfs, tens of MB) with the image VM's disk
attached as a second drive. The appliance does what `capture.rs` does now:

1. find the btrfs system subvolume, check it;
2. writable snapshot, seal (machine-id, SSH host keys, logs, caches,
   mount-point directories), read-only snapshot `@labimages/<vm>-v<n>`;
3. `btrfs send` (full, and changes since the parent) → zstd → ChaCha20;
4. stream the result to the master over virtio-serial or virtio-vsock, with
   progress messages; the master writes the stream files and their sha256
   as today.

Benefits on Linux as well: the master no longer needs root for capture, never
mounts untrusted filesystems on the host (a crafted btrfs in a VM disk can't
attack the master's kernel), and no loop devices or fs-UUID collisions
(`btrfs device scan --forget`). The appliance is built from Debian packages
(kernel, btrfs-progs, a small static helper, our own Rust or a shell script)
and shipped with the master.

Cost: one more artifact to build and test; capture gets a few seconds slower
(booting the appliance).

## 4. Our own multicast sender

udpcast is small but a C program from 2012 era; on Windows it is awkward.
A Rust sender/receiver pair over UDP multicast with slices, per-slice
acknowledgements and retransmission (the scheme in docs/image-transfer.md)
would remove the dependency on both ends and give us progress and
encryption-aware integrity in one place. Nodes would no longer need the
udpcast package in their image.

## 5. Three ways to get there

### Option 1: remote app (cheapest, useful anyway)

The daemon stays on Linux: a lab server or a mini PC in the lab. The app
connects to it over the network instead of the Unix socket:

- the Admin service on TCP with TLS, and teacher accounts (password or a
  per-teacher certificate issued by the lab CA, like nodes get);
- the GTK app (or a later lighter client) on Windows only needs gRPC, the
  VNC widget and the dialogs.

Also gives: several teachers managing the lab from their own laptops.

### Option 2: master in WSL2 (quick to try, risky for the lab network)

Daemon and QEMU inside WSL2 (Windows 11 supports nested virtualization, so
KVM works). The problem is networking: WSL2's default NAT mode blocks
broadcast and multicast to the LAN, so discovery and multicast deploys
fail. Mirrored networking mode helps but its multicast support is limited.
Fine for trying the app, not for running a lab.

### Option 3: native Windows master (most work)

- blankonlabs-masterd as a Windows service; admin over a named pipe or localhost TCP
  with Windows account checks;
- QEMU + WHPX bundled, QMP/VNC over localhost TCP;
- capture in the helper VM (§3);
- our own multicast sender (§4);
- the GTK app packaged with its runtime, or a native Windows client later;
- an installer that sets up the service and firewall rules.

## 6. Desktop app on Windows: WPF (decided)

GTK4 on Windows means shipping GLib, Pango, Cairo, HarfBuzz, libadwaita and
icons (50–100 MB) and still looking like GNOME. Considered instead: Tauri
(WebView2), Slint, a web UI served by the master, egui/iced, and native
WinUI 3 / WPF.

**Decision: a native WPF app (C#, .NET) for Windows.** GTK stays the app on
Linux. Two clients of the same `Admin` service:

- gRPC client generated from `crates/proto/proto/lab.proto` (Grpc.Net.Client
  + Grpc.Tools); the proto stays the single source of truth, so both apps
  get every new feature by regenerating.
- Transport: the daemon's Admin service must be reachable from Windows:
  localhost TCP when the master runs in WSL2 (mirrored networking shares
  localhost) or on the network for a remote master (option 1). Either way
  it needs TLS and teacher authentication instead of the Unix socket's
  group check (e.g. a per-teacher client certificate from the lab CA, or
  Windows sign-in mapped to allowed accounts).
- VM screen: a small RFB client in C# (Raw + CopyRect + DesktopSize + Cursor,
  as `crates/gui/src/vnc.rs` does: a few hundred lines) drawing into a
  `WriteableBitmap`, carried over the `VmDisplay` stream as on Linux.
- Same screens as the GTK app: computers by room, adding computers (PIN),
  jobs, VMs with snapshots and the screen window, Deploy with progress.
- Packaging: framework-dependent (.NET runtime installed once, small app) or
  self-contained (~60 MB, nothing else needed); an MSI that also installs or
  connects to the master.

Cost: a second UI codebase to keep in step with the GTK one. Mitigation: all
logic stays in the master; the apps only show state and send requests.

## 7. Recommendation

1. Option 1 first: remote admin over TLS with teacher accounts. Most of it is
   needed for several teachers anyway.
2. Then the capture helper VM (§3): better on Linux too.
3. Then option 3 is mostly packaging plus swapping transports (sockets →
   named pipe / TCP, QMP/VNC → TCP), and replacing udpcast (§4).

Open questions:

- Is WHPX performance good enough for preparing images (desktop use in the
  VM)? Needs a test on typical school hardware.
- Do schools have a spare Linux box for option 1, or is the teacher's
  Windows PC the only machine?
- GTK on Windows vs. a native client: is the GNOME look acceptable there?
