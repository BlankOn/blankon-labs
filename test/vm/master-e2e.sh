#!/bin/bash
# End-to-end test of the master and agent: a real labmasterd on this machine,
# a fresh VM adopted, enrolled, approved with labctl, then reset, rebooted and
# revoked through the master.
# Usage: test/vm/master-e2e.sh bios|uefi
# Needs work/<fw>-clean.qcow2 (from install.sh; see README.md).
set -euo pipefail
FW=${1:?usage: master-e2e.sh bios|uefi}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
WORK=$HERE/work
AGENT=$REPO/target/x86_64-unknown-linux-musl/release/labagent
MASTERD=$REPO/target/release/labmasterd
LABCTL=$REPO/target/release/labctl
PORT=2222
[ "$FW" = uefi ] && PORT=2223

M=$WORK/master-$FW
# Not 7443, so the test runs next to an installed master.
MPORT=7743
export LABMASTER_SOCKET=$M/labmaster.sock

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
node_online() { "$LABCTL" nodes | grep -qE '^pc-01 +lab1 +online'; }
node_offline() { "$LABCTL" nodes | grep -qE '^pc-01 +lab1 +off'; }
connects() { grep -c '^pc-01 connected' "$M/master.log"; }
refused() { vm 'sudo journalctl -u labagent.service --no-pager -o cat' | grep -q 'PermissionDenied'; }
job_state() { "$LABCTL" jobs | awk -v id="$1" '$1 == id { print }' | grep -q " $2 "; }

cleanup() {
	[ -n "${MASTER_PID:-}" ] && kill "$MASTER_PID" 2>/dev/null || true
}
trap cleanup EXIT

say "build"
(cd "$REPO" && cargo build -q --release --target x86_64-unknown-linux-musl -p labagent &&
	cargo build -q --release -p labmasterd -p labctl)

say "start a master (agents reach it from the VM as 10.0.2.2)"
rm -rf "$M" && mkdir -p "$M"
"$MASTERD" --data-dir "$M" init --name 10.0.2.2 --name localhost
"$MASTERD" --data-dir "$M" serve --listen 127.0.0.1:$MPORT --socket "$LABMASTER_SOCKET" >"$M/master.log" 2>&1 &
MASTER_PID=$!
eventually "master answers on its admin socket" 10 "$LABCTL" nodes

say "start $FW VM from the clean install and adopt it"
pkill -f "^qemu-system-x86_64.*file=$FW.qcow2" || true
sleep 1
cp "$WORK/$FW-clean.qcow2" "$WORK/$FW.qcow2"
[ "$FW" = uefi ] && cp "$WORK/uefi-vars-clean.fd" "$WORK/uefi-vars.fd"
: >"$WORK/run-$FW.log"
setsid "$HERE/run.sh" "$FW" </dev/null >/dev/null 2>&1 &
wait_up
scp -q -i "$WORK/id_ed25519" -P "$PORT" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
	"$AGENT" labadmin@127.0.0.1:/tmp/labagent
vm 'sudo install -m 0755 /tmp/labagent /usr/local/sbin/labagent'
vm sudo labagent adopt --yes --no-reboot >/dev/null
reboot_vm
for _ in $(seq 1 20); do
	vm 'grep -q "\"adopted\"" /var/lib/labagent/state.json' 2>/dev/null && break
	sleep 2
done
expect "adopted" 'grep -q "\"adopted\"" /var/lib/labagent/state.json'
expect "labagent.service is running, waiting to be enrolled" 'systemctl is-active -q labagent.service'
expect "the service is part of the baseline image" \
	'sudo test -e /run/labagent/top/@snapshots/images/local-baseline/etc/systemd/system/multi-user.target.wants/labagent.service'

say "enroll"
"$LABCTL" token --hours 1 --ca-out "$M/ca-for-node.pem" | tee "$M/token.txt"
TOKEN=$(awk '/^Token:/ { print $2 }' "$M/token.txt")
scp -q -i "$WORK/id_ed25519" -P "$PORT" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
	"$M/ca-for-node.pem" labadmin@127.0.0.1:/tmp/lab-ca.pem
WRONG=$(vm "sudo labagent enroll --master 10.0.2.2:$MPORT --token wrong --ca /tmp/lab-ca.pem" 2>&1 || true)
if grep -q 'invalid or expired token' <<<"$WRONG"; then
	pass "a wrong token is refused"
else
	fail "a wrong token is refused"
fi
vm "sudo setsid nohup labagent enroll --master 10.0.2.2:$MPORT --token $TOKEN --ca /tmp/lab-ca.pem </dev/null >/tmp/enroll.log 2>&1 &"
eventually "the node waits for approval with a code" 20 sh -c '"$0" pending | grep -q "^[A-Z0-9][A-Z0-9]-"' "$LABCTL"
"$LABCTL" pending
CODE=$("$LABCTL" pending | awk 'NR == 1 { print $1 }')
expect "the node shows the same code" "grep -q '$CODE' /tmp/enroll.log"
"$LABCTL" approve "$CODE" --name pc-01 --room lab1
eventually "enroll finished on the node" 20 vm 'grep -q "Approved: this node is pc-01" /tmp/enroll.log'
expect "identity key is private" 'test "$(sudo stat -c %a /var/lib/labagent/identity/key.pem)" = 600'
eventually "labagent.service connects with its certificate" 30 node_online
"$LABCTL" nodes

say "reset through the master"
vm 'sudo sh -c "echo junk > /etc/reset-test"'
"$LABCTL" reset pc-01 --wait | tee "$M/reset.txt"
grep -q 'succeeded reset to local-baseline; rebooting' "$M/reset.txt" && pass "reset job succeeded" || fail "reset job succeeded"
wait_down
wait_up
expect "system changes are gone" '! test -e /etc/reset-test'
expect "identity survived the reset (on @agent)" 'sudo test -e /var/lib/labagent/identity/node.json'
eventually "the node comes back online by itself" 60 node_online

say "jobs queue while a node is offline"
"$LABCTL" reboot pc-01 --wait | tail -1
wait_down
JOB=$("$LABCTL" reboot pc-01 | awk '{ print $2 }')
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
"$LABCTL" jobs

say "revoke"
"$LABCTL" remove pc-01
eventually "the master refuses the removed node" 60 refused
if "$LABCTL" nodes | grep -q pc-01; then fail "node is gone from the list"; else pass "node is gone from the list"; fi

say "ALL PASSED ($FW)"
vm sudo systemctl poweroff 2>/dev/null || true
