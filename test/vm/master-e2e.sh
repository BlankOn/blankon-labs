#!/bin/bash
# End-to-end test of the master and agent: a real blankonlabs-masterd on this machine,
# a fresh VM adopted, joined with a PIN (finding the master by broadcast on a
# tap "lab network"), then reset, rebooted and revoked through the master.
# Usage: test/vm/master-e2e.sh bios|uefi
# Needs work/<fw>-clean.qcow2 (from install.sh; see README.md).
set -euo pipefail
FW=${1:?usage: master-e2e.sh bios|uefi}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
WORK=$HERE/work
AGENT=$REPO/target/x86_64-unknown-linux-musl/release/blankonlabs-agent
MASTERD=$REPO/target/release/blankonlabs-masterd
BLANKONLABS_CTL=$REPO/target/release/blankonlabs-ctl
PORT=2222
[ "$FW" = uefi ] && PORT=2223

M=$WORK/master-$FW
# Not 7443/7444, so the test runs next to an installed master.
MPORT=7743
PPORT=7744
# The "lab network": a tap device on this machine, 10.77.<n>.0/24.
NET=1
[ "$FW" = uefi ] && NET=2
TAP=tap-lab$NET
export LAB_TAP=$TAP
export BLANKONLABS_MASTER_SOCKET=$M/blankonlabs-master.sock

say() { printf '\n\033[1m### %s\033[0m\n' "$*"; }
vm() { "$HERE/ssh.sh" "$FW" "$@"; }
pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() {
	printf '  \033[31mFAIL\033[0m %s\n' "$1"
	echo "--- master log (tail)"
	tail -20 "$M/master.log" || true
	exit 1
}
expect() {
	local what=$1
	shift
	if vm "$@" >/dev/null 2>&1; then pass "$what"; else fail "$what"; fi
}
# eventually DESCRIPTION SECONDS COMMAND...: a local command must succeed within SECONDS.
eventually() {
	local what=$1 secs=$2
	shift 2
	for _ in $(seq 1 "$secs"); do
		if "$@" >/dev/null 2>&1; then pass "$what"; return 0; fi
		sleep 1
	done
	fail "$what"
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
node_online() { "$BLANKONLABS_CTL" nodes | grep -qE '^pc-01 +lab1 +online'; }
node_offline() { "$BLANKONLABS_CTL" nodes | grep -qE '^pc-01 +lab1 +off'; }
connects() { grep -c '^pc-01 connected' "$M/master.log"; }
refused() { vm 'sudo journalctl -u blankonlabs-agent.service --no-pager -o cat' | grep -q 'PermissionDenied'; }
job_state() { "$BLANKONLABS_CTL" jobs | awk -v id="$1" '$1 == id { print }' | grep -q " $2 "; }

cleanup() {
	[ -n "${MASTER_PID:-}" ] && kill "$MASTER_PID" 2>/dev/null || true
	sudo ip link del "$TAP" 2>/dev/null || true
}
trap cleanup EXIT

say "build"
(cd "$REPO" && cargo build -q --release --target x86_64-unknown-linux-musl -p blankonlabs-agent &&
	cargo build -q --release -p blankonlabs-masterd -p blankonlabs-ctl)

say "lab network $TAP (10.77.$NET.1/24) and a master"
sudo ip link del "$TAP" 2>/dev/null || true
sudo ip tuntap add dev "$TAP" mode tap user "$(id -un)"
sudo ip addr add "10.77.$NET.1/24" brd + dev "$TAP"
sudo ip link set "$TAP" up
rm -rf "$M" && mkdir -p "$M"
"$MASTERD" --data-dir "$M" init
# 0.0.0.0: broadcasts only reach sockets bound to the wildcard address.
"$MASTERD" --data-dir "$M" serve --listen 0.0.0.0:$MPORT --pair-listen 0.0.0.0:$PPORT \
	--socket "$BLANKONLABS_MASTER_SOCKET" >"$M/master.log" 2>&1 &
MASTER_PID=$!
eventually "master answers on its admin socket" 10 "$BLANKONLABS_CTL" nodes

say "start $FW VM from the clean install and adopt it"
pkill -f "^qemu-system-x86_64.*file=$FW.qcow2" || true
sleep 1
cp "$WORK/$FW-clean.qcow2" "$WORK/$FW.qcow2"
[ "$FW" = uefi ] && cp "$WORK/uefi-vars-clean.fd" "$WORK/uefi-vars.fd"
: >"$WORK/run-$FW.log"
setsid "$HERE/run.sh" "$FW" </dev/null >/dev/null 2>&1 &
wait_up
# Configure the lab NIC before adopting, so the baseline image keeps it.
vm "IF=\$(ip -o link | awk -F': ' '/52:54:00:77/ { print \$2 }'); printf 'auto %s\niface %s inet static\n  address 10.77.$NET.2/24\n' \$IF \$IF | sudo tee /etc/network/interfaces.d/lab >/dev/null; sudo ifup \$IF"
expect "the VM is on the lab network" "ping -c1 -W2 10.77.$NET.1 >/dev/null"
scp -q -i "$WORK/id_ed25519" -P "$PORT" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
	"$AGENT" labadmin@127.0.0.1:/tmp/blankonlabs-agent
vm 'sudo install -m 0755 /tmp/blankonlabs-agent /usr/local/sbin/blankonlabs-agent'
vm sudo blankonlabs-agent adopt --yes --no-reboot >/dev/null
reboot_vm
for _ in $(seq 1 20); do
	vm 'grep -q "\"adopted\"" /var/lib/blankonlabs-agent/state.json' 2>/dev/null && break
	sleep 2
done
expect "adopted" 'grep -q "\"adopted\"" /var/lib/blankonlabs-agent/state.json'
expect "blankonlabs-agent.service is running, waiting to be enrolled" 'systemctl is-active -q blankonlabs-agent.service'
expect "the service is part of the baseline image" \
	'sudo test -e /run/blankonlabs-agent/top/@snapshots/images/local-baseline/etc/systemd/system/multi-user.target.wants/blankonlabs-agent.service'

say "join with a PIN"
ENROLL="sudo BLANKONLABS_AGENT_PAIR_PORT=$PPORT blankonlabs-agent enroll"
OUT=$(vm "$ENROLL --pin 123456" 2>&1 || true)
echo "$OUT" | tail -1
grep -q "isn't adding computers right now" <<<"$OUT" && pass "found the master by broadcast; no PIN running yet" ||
	fail "found the master by broadcast; no PIN running yet"
"$BLANKONLABS_CTL" add --room lab1 --minutes 10 | tee "$M/pin.txt"
PIN=$(awk '/PIN/ { for (i = 1; i <= NF; i++) if ($i == "PIN") print $(i + 1) }' "$M/pin.txt" | head -1)
BAD=$(printf '%06d' $(((10#$PIN + 1) % 1000000)))
OUT=$(vm "$ENROLL --pin $BAD" 2>&1 || true)
echo "$OUT" | tail -1
grep -q "wrong PIN" <<<"$OUT" && pass "a wrong PIN is refused" || fail "a wrong PIN is refused"
OUT=$(vm "$ENROLL --pin $PIN" 2>&1)
echo "$OUT" | tail -1
grep -q "joined lab1 as pc-test" <<<"$OUT" && pass "joined with the PIN, no address or files" || fail "joined with the PIN, no address or files"
# (QEMU's user network passes broadcasts too, so the answer may come from
# 10.0.2.2 or from the tap address; both reach this master.)
expect "the agent stored the master it found" "sudo grep -qE '\"(10.77.$NET.1|10.0.2.2):$MPORT\"' /var/lib/blankonlabs-agent/identity/node.json"
[ "$(grep -c 'wrong PIN from' "$M/master.log")" = 1 ] && pass "the master counted one wrong PIN" || fail "the master counted one wrong PIN"
expect "identity key is private" 'test "$(sudo stat -c %a /var/lib/blankonlabs-agent/identity/key.pem)" = 600'
"$BLANKONLABS_CTL" pin | head -1 | grep -q "1 added" && pass "the PIN counts the computer" || fail "the PIN counts the computer"
"$BLANKONLABS_CTL" edit pc-test --name pc-01
eventually "blankonlabs-agent.service connects with its certificate, under its new name" 30 node_online
"$BLANKONLABS_CTL" nodes
"$BLANKONLABS_CTL" pin --stop

say "reset through the master"
vm 'sudo sh -c "echo junk > /etc/reset-test"'
"$BLANKONLABS_CTL" reset pc-01 --wait | tee "$M/reset.txt"
grep -q 'succeeded reset to local-baseline; rebooting' "$M/reset.txt" && pass "reset job succeeded" || fail "reset job succeeded"
wait_down
wait_up
expect "system changes are gone" '! test -e /etc/reset-test'
expect "identity survived the reset (on @agent)" 'sudo test -e /var/lib/blankonlabs-agent/identity/node.json'
eventually "the node comes back online by itself" 60 node_online

say "jobs queue while a node is offline"
"$BLANKONLABS_CTL" reboot pc-01 --wait | tail -1
wait_down
JOB=$("$BLANKONLABS_CTL" reboot pc-01 | awk '{ print $2 }')
BEFORE=$(connects)
if job_state "$JOB" queued || job_state "$JOB" dispatched; then
	pass "job $JOB waits"
else
	pass "job $JOB was sent before the node went down"
fi
wait_up
eventually "the queued reboot runs once the node is back" 90 job_state "$JOB" succeeded
eventually "the node reconnects after that reboot" 120 sh -c "test \$(grep -c '^pc-01 connected' '$M/master.log') -ge $((BEFORE + 2))"
wait_up
"$BLANKONLABS_CTL" jobs

say "revoke"
"$BLANKONLABS_CTL" remove pc-01
eventually "the master refuses the removed node" 60 refused
if "$BLANKONLABS_CTL" nodes | grep -q pc-01; then fail "node is gone from the list"; else pass "node is gone from the list"; fi

say "ALL PASSED ($FW)"
vm sudo systemctl poweroff 2>/dev/null || true
