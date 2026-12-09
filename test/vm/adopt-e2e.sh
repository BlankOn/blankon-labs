#!/bin/bash
# End-to-end test of `blankonlabs-agent adopt` on a clean stock Debian install.
# Usage: test/vm/adopt-e2e.sh bios|uefi
# Needs work/<fw>-clean.qcow2 (from install.sh; see README.md).
set -euo pipefail
FW=${1:?usage: adopt-e2e.sh bios|uefi}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
WORK=$HERE/work
BIN=$REPO/target/x86_64-unknown-linux-musl/release/blankonlabs-agent
PORT=2222
[ "$FW" = uefi ] && PORT=2223

say() { printf '\n\033[1m### %s\033[0m\n' "$*"; }
vm() { "$HERE/ssh.sh" "$FW" "$@"; }
pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; exit 1; }
# expect DESCRIPTION COMMAND...: the command, run in the VM, must succeed.
expect() {
	local what=$1
	shift
	if vm "$@" >/dev/null 2>&1; then pass "$what"; else fail "$what"; fi
}
wait_up() {
	for _ in $(seq 1 60); do vm true 2>/dev/null && return 0; sleep 3; done
	fail "VM did not come back up (see $WORK/run-$FW.log)"
}
wait_down() {
	for _ in $(seq 1 40); do vm true 2>/dev/null || return 0; sleep 2; done
	fail "VM did not go down"
}
reboot_vm() {
	timeout 20 "$HERE/ssh.sh" "$FW" sudo systemctl reboot 2>/dev/null || true
	wait_down
	wait_up
}

say "build blankonlabs-agent"
(cd "$REPO" && cargo build --release --target x86_64-unknown-linux-musl -p blankonlabs-agent 2>&1 | tail -1)

say "start $FW VM from the clean install"
pkill -f "^qemu-system-x86_64.*file=$FW.qcow2" || true
sleep 1
cp "$WORK/$FW-clean.qcow2" "$WORK/$FW.qcow2"
[ "$FW" = uefi ] && cp "$WORK/uefi-vars-clean.fd" "$WORK/uefi-vars.fd"
: >"$WORK/run-$FW.log"
setsid "$HERE/run.sh" "$FW" </dev/null >/dev/null 2>&1 &
wait_up
pass "booted the stock install"

say "install blankonlabs-agent and show kernel messages on the serial console"
scp -q -i "$WORK/id_ed25519" -P "$PORT" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
	"$BIN" labadmin@127.0.0.1:/tmp/blankonlabs-agent
vm 'sudo install -m 0755 /tmp/blankonlabs-agent /usr/local/sbin/blankonlabs-agent &&
    sudo sed -i "s/^GRUB_CMDLINE_LINUX=\"\"/GRUB_CMDLINE_LINUX=\"console=tty0 console=ttyS0,115200n8\"/" /etc/default/grub'
vm 'echo "user data before adoption" > ~/before.txt'

say "adopt --check"
vm sudo blankonlabs-agent adopt --check

say "adopt"
vm sudo blankonlabs-agent adopt --yes --no-reboot | grep -vE '^      \|'

say "reboot into @ (finalize runs on this boot)"
reboot_vm
expect "/ is the @ subvolume" 'findmnt -no FSROOT / | grep -qx /@'
for m in /home:@home /var/log:@log /var/lib/blankonlabs-agent:@agent /var/cache/apt:@cache /boot/grub:@grub; do
	expect "${m%%:*} is ${m##*:}" "findmnt -no FSROOT ${m%%:*} | grep -qx /${m##*:}"
done
expect "kernel booted with subvol=@" 'grep -q "rootflags=subvol=@ " /proc/cmdline'
expect "filesystem label is blankonlabs-root" 'test -e /dev/disk/by-label/blankonlabs-root'
for _ in $(seq 1 20); do
	vm 'grep -q "\"adopted\"" /var/lib/blankonlabs-agent/state.json' 2>/dev/null && break
	sleep 2
done
expect "finalize ran: phase is adopted" 'grep -q "\"adopted\"" /var/lib/blankonlabs-agent/state.json'
expect "finalize unit disabled itself" 'test "$(systemctl is-enabled blankonlabs-agent-adopt-finalize.service)" = disabled'
expect "user data kept in @home" 'grep -q "before adoption" ~/before.txt'
expect "local-baseline image exists" 'sudo test -d /run/blankonlabs-agent/top/@snapshots/images/local-baseline'
expect "baseline is read-only" 'sudo btrfs property get -ts /run/blankonlabs-agent/top/@snapshots/images/local-baseline ro | grep -q true'
expect "old copies under @ were cleaned" 'sudo test -z "$(sudo ls -A /run/blankonlabs-agent/top/@/var/log)"'
expect "update-grub is disabled" 'test "$(readlink /usr/sbin/update-grub)" = /bin/true'
expect "grub.cfg offers the fallback entry" 'sudo grep -q "Fallback: system before adoption" /boot/grub/grub.cfg'
expect "original @rootfs untouched and present" 'sudo test -d /run/blankonlabs-agent/top/@rootfs/etc'
vm sudo journalctl -b -u blankonlabs-agent-adopt-finalize.service --no-pager -o cat | grep -E '==>|Adopted' || true
vm sudo blankonlabs-agent status

say "reset system to local-baseline"
vm 'sudo sh -c "echo junk > /etc/reset-test && echo junk > /usr/local/bin/reset-test"; echo "home survives" > ~/after.txt'
vm sudo blankonlabs-agent reset system --yes --no-reboot
reboot_vm
expect "system changes are gone" '! test -e /etc/reset-test && ! test -e /usr/local/bin/reset-test'
expect "/ is still @" 'findmnt -no FSROOT / | grep -qx /@'
expect "home data survives a system reset" 'grep -q survives ~/after.txt'
expect "replaced system parked in pre-reset" 'sudo blankonlabs-agent status | grep -q "^pre-reset: 20"'

say "adopt confirm"
vm sudo blankonlabs-agent adopt confirm --yes
expect "fallback entry removed from grub.cfg" 'sudo grep -q "BlankOn Labs" /boot/grub/grub.cfg && ! sudo grep -q Fallback /boot/grub/grub.cfg'
expect "@rootfs moved to @snapshots/pre-adopt" 'sudo test -d /run/blankonlabs-agent/top/@snapshots/pre-adopt && ! sudo test -e /run/blankonlabs-agent/top/@rootfs'
reboot_vm
expect "boots after confirm" 'findmnt -no FSROOT / | grep -qx /@'
vm sudo btrfs subvolume list /

say "ALL PASSED ($FW)"
vm sudo systemctl poweroff 2>/dev/null || true
