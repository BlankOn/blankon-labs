# Test VMs

Scripts for trying `blankonlabs-agent` on real Debian installs in QEMU/KVM, on BIOS and
UEFI. Everything they create goes into `work/` (git-ignored).

Needs: `qemu-system-x86_64`, access to `/dev/kvm`, OVMF (`ovmf` package) for
UEFI, network access to deb.debian.org.

| Script | What it does |
|---|---|
| `install.sh bios\|uefi` | Unattended stock Debian trixie install (netboot + `preseed.cfg.in`): btrfs root in one partition, swap, user `labadmin` with passwordless sudo and the test SSH key. Powers off when done (about 10 minutes). |
| `run.sh bios\|uefi` | Boots the installed VM. SSH is forwarded to localhost:2222 (bios) or 2223 (uefi). Serial console is appended to `work/run-<fw>.log`. |
| `ssh.sh bios\|uefi [cmd]` | SSH into a running VM as `labadmin`. |
| `adopt-e2e.sh bios\|uefi` | Copies a fresh `blankonlabs-agent` into the VM and runs the whole adopt flow: check, adopt, reboot, finalize, reset, confirm, verifying each boot. |

The VM uses a fixed address and 1.1.1.1 as DNS: QEMU's user networking
forwards DNS to the host's first `resolv.conf` nameserver, which may not
answer (for example a Docker bridge address).

To start over from a clean install, rerun `install.sh`. To keep a clean copy
for repeated tests, copy the disk after installing:
`cp --reflink=auto work/bios.qcow2 work/bios-clean.qcow2`.
