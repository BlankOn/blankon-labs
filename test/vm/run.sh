#!/bin/sh
# Boot an installed test VM. SSH: bios on localhost:2222, uefi on localhost:2223.
# Serial console goes to work/run-<fw>.log (appended, so reboots stay visible).
# Usage: test/vm/run.sh bios|uefi
# LAB_TAP=<tap device> adds a second NIC on that tap: a "lab network" shared
# with this machine, where broadcasts work (user networking drops them).
set -eu
FW=${1:?usage: run.sh bios|uefi}
WORK=$(cd "$(dirname "$0")" && pwd)/work
cd "$WORK"

PORT=2222
FWARGS=""
if [ "$FW" = uefi ]; then
	PORT=2223
	FWARGS="-drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd -drive if=pflash,format=raw,file=uefi-vars.fd"
fi

LABNET=""
if [ -n "${LAB_TAP:-}" ]; then
	LABNET="-netdev tap,id=lab,ifname=$LAB_TAP,script=no,downscript=no -device virtio-net-pci,netdev=lab,mac=52:54:00:77:00:0${PORT#222}"
fi

# shellcheck disable=SC2086
exec qemu-system-x86_64 -enable-kvm -machine q35 -cpu host -smp 2 -m 2048 \
	$FWARGS \
	-drive file="$FW.qcow2",if=virtio,format=qcow2 \
	-nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:$PORT-:22 \
	$LABNET \
	-display none -chardev file,id=ser,path="run-$FW.log",append=on -serial chardev:ser
