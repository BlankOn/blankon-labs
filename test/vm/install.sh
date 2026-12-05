#!/bin/sh
# Unattended stock Debian trixie install into a test VM disk.
# Usage: test/vm/install.sh bios|uefi
# Needs: qemu-system-x86_64, /dev/kvm, OVMF (for uefi), network access.
set -eu
FW=${1:?usage: install.sh bios|uefi}
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=$HERE/work
cd "$WORK"

[ -f id_ed25519 ] || ssh-keygen -q -t ed25519 -N '' -C labtest -f id_ed25519
for f in linux initrd.gz; do
	[ -f "$f" ] || curl -sSfLO "https://deb.debian.org/debian/dists/trixie/main/installer-amd64/current/images/netboot/debian-installer/amd64/$f"
done

# Bake the preseed into a copy of the initrd: d-i reads /preseed.cfg itself.
rm -rf "pre-$FW" && mkdir "pre-$FW"
sed "s|@SSH_KEY@|$(cat id_ed25519.pub)|" "$HERE/preseed.cfg.in" > "pre-$FW/preseed.cfg"
cp initrd.gz "initrd-$FW.gz"
(cd "pre-$FW" && echo preseed.cfg | cpio -H newc -o --quiet | gzip) >> "initrd-$FW.gz"

rm -f "$FW.qcow2" && qemu-img create -q -f qcow2 "$FW.qcow2" 20G

FWARGS=""
if [ "$FW" = uefi ]; then
	cp /usr/share/OVMF/OVMF_VARS_4M.fd uefi-vars.fd
	FWARGS="-drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd -drive if=pflash,format=raw,file=uefi-vars.fd"
fi

# shellcheck disable=SC2086
exec qemu-system-x86_64 -enable-kvm -machine q35 -cpu host -smp 2 -m 2048 \
	$FWARGS \
	-drive file="$FW.qcow2",if=virtio,format=qcow2 \
	-nic user,model=virtio-net-pci \
	-kernel linux -initrd "initrd-$FW.gz" \
	-append "auto=true priority=critical console=ttyS0,115200n8" \
	-display none -serial file:"install-$FW.log" -no-reboot
