#!/bin/bash
# End-to-end test of Deploy: a real blankonlabs-masterd (as root: it mounts VM disks),
# a VM on the master to prepare images in, and two lab computers (the bios
# and uefi test VMs) on a bridged "lab network" so multicast reaches both.
#
#   v1  whole system by multicast, switch now
#   v2  changes only, by multicast, switch at the next restart
#   go back to v1
#   v3  test on one computer first (unicast)
#   v4  with one computer off: it catches up when it starts
#
# Usage: test/vm/deploy-e2e.sh
# Needs work/bios-clean.qcow2, work/uefi-clean.qcow2 and uefi-vars-clean.fd
# (README.md), udpcast on this machine, and passwordless sudo.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
WORK=$HERE/work
AGENT=$REPO/target/x86_64-unknown-linux-musl/release/blankonlabs-agent
MASTERD=$REPO/target/release/blankonlabs-masterd
BLANKONLABS_CTL=$REPO/target/release/blankonlabs-ctl

M=$WORK/master-deploy
MPORT=7743
PPORT=7744
BR=br-lab
NET=10.77.5
export BLANKONLABS_MASTER_SOCKET=$M/blankonlabs-master.sock
MNT=/run/labdeploy-test

say() { printf '\n\033[1m### %s\033[0m\n' "$*"; }
pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() {
	printf '  \033[31mFAIL\033[0m %s\n' "$1"
	echo "--- master log (tail)"
	sudo tail -25 "$M/master.log" || true
	exit 1
}
check() {
	local what=$1
	shift
	if "$@" >/dev/null 2>&1; then pass "$what"; else fail "$what"; fi
}
eventually() {
	local what=$1 secs=$2
	shift 2
	for _ in $(seq 1 "$secs"); do
		if "$@" >/dev/null 2>&1; then pass "$what"; return 0; fi
		sleep 1
	done
	fail "$what"
}

# Two lab computers: name, firmware, ssh port, lab address.
fw_of() { [ "$1" = pc-a ] && echo bios || echo uefi; }
ip_of() { [ "$1" = pc-a ] && echo $NET.2 || echo $NET.3; }
tap_of() { [ "$1" = pc-a ] && echo tap-labA || echo tap-labB; }
on() { local n=$1; shift; "$HERE/ssh.sh" "$(fw_of "$n")" "$@"; }
wait_up() { for _ in $(seq 1 80); do on "$1" true 2>/dev/null && return 0; sleep 3; done; fail "$1 did not come up"; }
wait_down() { for _ in $(seq 1 60); do on "$1" true 2>/dev/null || return 0; sleep 2; done; fail "$1 did not go down"; }
start_vm() {
	local n=$1 fw
	fw=$(fw_of "$n")
	LAB_TAP=$(tap_of "$n") setsid "$HERE/run.sh" "$fw" </dev/null >/dev/null 2>&1 &
}
online() { "$BLANKONLABS_CTL" nodes | grep -qE "^$1 +lab1 +online"; }
runs() { "$BLANKONLABS_CTL" nodes | awk -v n="$1" '$1 == n' | grep -q " $2 "; }
deploy_state() { "$BLANKONLABS_CTL" deploys | awk -v id="$1" '$1 == id { print $4 }'; }
last_deploy() { "$BLANKONLABS_CTL" deploys | awk 'NR == 2 { print $1 }'; }

# Runs shell commands as root inside image-1's system (its disk, VM off).
in_image() {
	local disk=$M/vms/image-1/disk.raw
	sudo sh -euc '
		L=$(losetup -P --show -f "$1")
		trap "umount -q $2 2>/dev/null; losetup -d $L" EXIT
		btrfs device scan --forget 2>/dev/null || true
		P=$(blkid -t TYPE=btrfs -o device ${L}p* | head -1)
		mkdir -p "$2" && mount -o subvol=@rootfs "$P" "$2"
		cd "$2" && sh -euc "$3"
		cd /
	' sh "$disk" "$MNT" "$1"
}

cleanup() {
	set +e
	for fw in bios uefi; do pkill -f "^qemu-system-x86_64.*file=$fw.qcow2"; done
	[ -f "$M/master.pid" ] && sudo kill "$(cat "$M/master.pid")" 2>/dev/null
	sleep 1
	pgrep -f "qemu-system.*$M/vms" >/dev/null && sudo pkill -f "qemu-system.*$M/vms"
	for t in tap-labA tap-labB; do sudo ip link del $t 2>/dev/null; done
	sudo ip link del $BR 2>/dev/null
}
trap cleanup EXIT

say "build"
(cd "$REPO" && cargo build -q --release --target x86_64-unknown-linux-musl -p blankonlabs-agent &&
	cargo build -q --release -p blankonlabs-masterd -p blankonlabs-ctl)
command -v udp-sender >/dev/null || fail "udpcast is installed on this machine"

say "lab network $BR ($NET.1/24, two taps) and a master"
cleanup 2>/dev/null
sudo ip link add $BR type bridge
sudo ip addr add $NET.1/24 brd + dev $BR
sudo ip link set $BR up
for t in tap-labA tap-labB; do
	sudo ip tuntap add dev $t mode tap user "$(id -un)"
	sudo ip link set $t master $BR
	sudo ip link set $t up
done
sudo rm -rf "$M" && mkdir -p "$M"
sudo "$MASTERD" --data-dir "$M" init >/dev/null
sudo sh -c 'echo $$ >"$1/master.pid"; exec "$2" --data-dir "$1" serve --listen 0.0.0.0:'$MPORT' --pair-listen 0.0.0.0:'$PPORT' --socket "$3" >"$1/master.log" 2>&1' \
	sh "$M" "$MASTERD" "$BLANKONLABS_MASTER_SOCKET" &
eventually "master answers on its admin socket" 15 "$BLANKONLABS_CTL" nodes

say "image-1: a VM on the master, from a clean install"
(cd "$M" && apt-get download -q udpcast >/dev/null 2>&1) || fail "download the udpcast package"
DEB=$(ls "$M"/udpcast_*.deb)
"$BLANKONLABS_CTL" vm create image-1 --import "$WORK/bios-clean.qcow2" --memory 2 --disk 20 >/dev/null
check "image-1 can be deployed" "$BLANKONLABS_CTL" check-deploy image-1
"$BLANKONLABS_CTL" check-deploy image-1
sudo cp "$DEB" "$M/vms/image-1/udpcast.deb"
# What a teacher would do in the VM: install software, change things.
in_image "cp $M/vms/image-1/udpcast.deb tmp/ && chroot . dpkg -i /tmp/udpcast.deb >/dev/null && rm tmp/udpcast.deb &&
	echo v1 > usr/local/share/lab-marker && echo image-1 > etc/hostname"
pass "installed udpcast and a marker in image-1 (offline)"

say "two lab computers, adopted and joined"
for n in pc-a pc-b; do
	fw=$(fw_of "$n")
	pkill -f "^qemu-system-x86_64.*file=$fw.qcow2" || true
	sleep 1
	cp "$WORK/$fw-clean.qcow2" "$WORK/$fw.qcow2"
	[ "$fw" = uefi ] && cp "$WORK/uefi-vars-clean.fd" "$WORK/uefi-vars.fd"
	: >"$WORK/run-$fw.log"
	start_vm $n
done
"$BLANKONLABS_CTL" add --room lab1 --minutes 30 >"$M/pin.txt"
PIN=$(awk '/PIN/ { for (i = 1; i <= NF; i++) if ($i == "PIN") print $(i + 1) }' "$M/pin.txt" | head -1)
for n in pc-a pc-b; do
	wait_up $n
	PORT=2222
	[ "$(fw_of $n)" = uefi ] && PORT=2223
	on $n "IF=\$(ip -o link | awk -F': ' '/52:54:00:77/ { print \$2 }'); printf 'auto %s\niface %s inet static\n  address $(ip_of $n)/24\n' \$IF \$IF | sudo tee /etc/network/interfaces.d/lab >/dev/null; sudo ifup \$IF"
	scp -q -i "$WORK/id_ed25519" -P "$PORT" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
		"$AGENT" "$DEB" labadmin@127.0.0.1:/tmp/
	on $n "sudo install -m 0755 /tmp/blankonlabs-agent /usr/local/sbin/blankonlabs-agent && sudo dpkg -i /tmp/udpcast_*.deb >/dev/null"
	on $n sudo blankonlabs-agent adopt --yes --no-reboot >/dev/null
	timeout 20 "$HERE/ssh.sh" "$(fw_of $n)" sudo systemctl reboot 2>/dev/null || true
done
for n in pc-a pc-b; do
	wait_down $n
	wait_up $n
	for _ in $(seq 1 30); do on $n 'grep -q "\"adopted\"" /var/lib/blankonlabs-agent/state.json' 2>/dev/null && break; sleep 2; done
	on $n "sudo BLANKONLABS_AGENT_PAIR_PORT=$PPORT blankonlabs-agent enroll --pin $PIN --master $NET.1:$PPORT" | tail -1
	# Each joins under its host name; both clones are "pc-test".
	NEW=$("$BLANKONLABS_CTL" nodes | awk 'NR > 1 && $1 != "pc-a" && $1 != "pc-b" { print $1; exit }')
	"$BLANKONLABS_CTL" edit "$NEW" --name $n >/dev/null
	eventually "$n is online" 60 online $n
	on $n 'cat /etc/hostname /etc/machine-id; sudo cat /etc/ssh/ssh_host_ed25519_key.pub' >"$M/$n.identity"
done
"$BLANKONLABS_CTL" pin --stop >/dev/null

node_is_itself() {
	local n=$1
	on $n 'cat /etc/hostname /etc/machine-id; sudo cat /etc/ssh/ssh_host_ed25519_key.pub' | cmp -s - "$M/$n.identity"
}
node_ok() {
	local n=$1 marker=$2
	check "$n has the image's change ($marker)" on $n "grep -qx $marker /usr/local/share/lab-marker"
	check "$n kept its host name, machine-id and SSH host key" node_is_itself $n
	check "$n kept its lab network settings" on $n "test -f /etc/network/interfaces.d/lab && ip -4 addr | grep -q $(ip_of $n)/"
	check "$n mounts its subvolumes" on $n "findmnt -no SOURCE /home | grep -q @home && findmnt -no SOURCE / | grep -q '\[/@\]'"
	check "$n runs blankonlabs-agent" on $n "systemctl is-active -q blankonlabs-agent.service"
}

say "v1: the whole system, by multicast, switching now"
"$BLANKONLABS_CTL" deploy image-1 --room lab1 --now --wait
D=$(last_deploy)
check "deploy $D is done" test "$(deploy_state "$D")" = done
check "image-1 is no longer busy" sh -c "! $BLANKONLABS_CTL vms | grep -q busy"
check "it went by multicast" sudo grep -q "multicast session .*image-1-v1.full to 2 computers" "$M/master.log"
check "no computer fetched it by unicast" sh -c "! sudo grep -q 'fetches image-1-v1' $M/master.log"
for n in pc-a pc-b; do
	eventually "$n is back, running image-1-v1" 240 runs $n image-1-v1
	node_ok $n v1
done

say "v2: only the changes, switching at the next restart"
in_image "echo v2 > usr/local/share/lab-marker"
"$BLANKONLABS_CTL" deploy image-1 --room lab1 --wait
D=$(last_deploy)
"$BLANKONLABS_CTL" deploys | head -2
check "v2 has a changes stream" sh -c "$BLANKONLABS_CTL deploys | awk 'NR == 2' | grep -qv ' - '"
check "both computers got only the changes" sh -c "[ \$($BLANKONLABS_CTL jobs | grep -c 'install image-1-v2 (changes since image-1-v1)') = 2 ]"
check "by multicast" sudo grep -q "multicast session .*image-1-v2.from-image-1-v1 to 2 computers" "$M/master.log"
check "pc-a still runs v1 until it restarts" runs pc-a image-1-v1
"$BLANKONLABS_CTL" reboot pc-a --wait >/dev/null
eventually "pc-a restarted into image-1-v2" 240 runs pc-a image-1-v2
node_ok pc-a v2
check "pc-b (not restarted) still runs v1" runs pc-b image-1-v1

say "go back"
"$BLANKONLABS_CTL" go-back --room lab1
for n in pc-a pc-b; do
	eventually "$n is back on image-1-v1" 300 runs $n image-1-v1
	node_ok $n v1
done

say "v3: one computer first"
in_image "echo v3 > usr/local/share/lab-marker"
"$BLANKONLABS_CTL" deploy image-1 --room lab1 --now --test-first --wait
for n in pc-a pc-b; do
	eventually "$n runs image-1-v3" 240 runs $n image-1-v3
	node_ok $n v3
done
check "the first computer had it before the other was sent anything" sudo awk '
	/job [0-9]+ .*install image-1-v3.* sent to/ { n++; if (n == 1) first = NR; if (n == 2) second = NR }
	/ runs image-1-v3$/ { tested = NR }
	END { exit !(first && tested > first && second > tested) }' "$M/master.log"

say "v4: one computer is off"
"$BLANKONLABS_CTL" poweroff pc-b >/dev/null
eventually "pc-b is off" 90 sh -c "! $HERE/ssh.sh uefi true"
in_image "echo v4 > usr/local/share/lab-marker"
"$BLANKONLABS_CTL" deploy image-1 --room lab1 --now --wait
eventually "pc-a runs image-1-v4" 240 runs pc-a image-1-v4
"$BLANKONLABS_CTL" deploys | head -2
check "the deploy waits for pc-b" sh -c "$BLANKONLABS_CTL deploys | awk 'NR == 2' | grep -q '1 off'"
start_vm pc-b
eventually "pc-b caught up: runs image-1-v4" 360 runs pc-b image-1-v4
node_ok pc-b v4
check "pc-b fetched it by unicast" sudo grep -qE "pc-b fetches image-1-v4" "$M/master.log"
on pc-a sudo blankonlabs-agent status | grep -i image
check "old versions were pruned (v3 and v4 kept)" on pc-a \
	'st=$(sudo blankonlabs-agent status | grep -i "^images"); echo "$st" | grep -q image-1-v4 && echo "$st" | grep -q image-1-v3 && ! echo "$st" | grep -q "image-1-v1\b"'

say "ALL PASSED"
