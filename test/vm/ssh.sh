#!/bin/sh
# SSH into a running test VM as labadmin (passwordless sudo).
# Usage: test/vm/ssh.sh bios|uefi [command...]
set -eu
FW=${1:?usage: ssh.sh bios|uefi [command...]}
shift
WORK=$(cd "$(dirname "$0")" && pwd)/work
PORT=2222
[ "$FW" = uefi ] && PORT=2223
exec ssh -q -i "$WORK/id_ed25519" -p "$PORT" \
	-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 -o ServerAliveInterval=2 -o ServerAliveCountMax=3 \
	labadmin@127.0.0.1 "$@"
