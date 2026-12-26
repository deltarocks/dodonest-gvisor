#!/usr/bin/env bash
set -euo pipefail

vm=$1
work=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$work"' EXIT
src=$work/src

fail() {
	echo "FAIL: $*" >&2
	exit 1
}

refuses() {
	local what=$1
	shift
	if "$@" >"$work/out" 2>&1; then
		fail "$what: succeeded"
	fi
	grep -q -- "$EXPECT" "$work/out" || fail "$what: $(cat "$work/out")"
	echo "ok: $what"
}

mkdir -p "$src"/{config,ssh,tpm,media/drivers,smb/private,smb/lock,run,shots}
echo 22022 >"$src/config/ssh-port"
echo 8445 >"$src/config/smb-port"
echo sbx >"$src/config/user"
echo key >"$src/ssh/id_ed25519"
echo state >"$src/tpm/tpm2-00.permall"
echo driver >"$src/media/drivers/x.inf"
echo passdb >"$src/smb/private/passdb.tdb"
echo stale >"$src/smb/lock/locking.tdb"
echo conf >"$src/smb/smb.conf"
head -c 1048576 /dev/urandom >"$src/c.qcow2"
head -c 65536 /dev/urandom >"$src/d.qcow2"
head -c 4096 /dev/urandom >"$src/ovmf-vars.fd"
echo iso >"$src/drivers.iso"
echo socket >"$src/run/qmp.sock"
echo shot >"$src/shots/a.png"

"$vm" "$src" copy "$work/a" --ssh-port 22101 --smb-port 8501 >/dev/null
for f in c.qcow2 d.qcow2 ovmf-vars.fd drivers.iso tpm/tpm2-00.permall ssh/id_ed25519 config/user media/drivers/x.inf smb/private/passdb.tdb; do
	cmp -s "$src/$f" "$work/a/$f" || fail "copy differs: $f"
done
[ "$(cat "$work/a/config/ssh-port")" = 22101 ] || fail "ssh port not set"
[ "$(cat "$work/a/config/smb-port")" = 8501 ] || fail "smb port not set"
[ "$(cat "$src/config/ssh-port")" = 22022 ] || fail "source port changed"
[ -d "$work/a/run" ] && [ -z "$(ls -A "$work/a/run")" ] || fail "run is not empty"
[ -z "$(ls -A "$work/a/shots")" ] || fail "shots copied"
[ -d "$work/a/smb/lock" ] && [ -z "$(ls -A "$work/a/smb/lock")" ] || fail "smb state copied"
[ ! -e "$work/a/smb/smb.conf" ] || fail "smb.conf copied"
flock -n "$src/vm.lock" true || fail "vm.lock still held"
[ ! -e "$work/a/vm.lock" ] || fail "vm.lock copied"
echo "ok: copies disks, variables, TPM state and keys with its own ports"

EXPECT='exists' refuses 'an existing destination' "$vm" "$src" copy "$work/a" --ssh-port 22102 --smb-port 8502
EXPECT='needs --ssh-port' refuses 'a missing SSH port' "$vm" "$src" copy "$work/b" --smb-port 8502
EXPECT='needs --smb-port' refuses 'a missing SMB port' "$vm" "$src" copy "$work/b" --ssh-port 22102
EXPECT='SSH port of its own' refuses 'the source SSH port' "$vm" "$src" copy "$work/b" --ssh-port 22022 --smb-port 8502
EXPECT='SMB port of its own' refuses 'the source SMB port' "$vm" "$src" copy "$work/b" --ssh-port 22102 --smb-port 8445
EXPECT='must differ' refuses 'equal ports' "$vm" "$src" copy "$work/b" --ssh-port 22102 --smb-port 22102
EXPECT='cannot go into' refuses 'a destination inside the source' "$vm" "$src" copy "$src/inner" --ssh-port 22102 --smb-port 8502
EXPECT='holds no VM' refuses 'a directory without a VM' "$vm" "$work/none" copy "$work/b" --ssh-port 22102 --smb-port 8502

bash -c 'sleep 60; :' "file=$src/c.qcow2,if=none,id=c,format=qcow2" &
holder=$!
sleep 0.2
"$vm" "$src" users | grep -q "^$holder " || fail "users misses the process holding c.qcow2"
EXPECT='is in use' refuses 'a source in use' "$vm" "$src" copy "$work/b" --ssh-port 22102 --smb-port 8502
[ ! -e "$work/b" ] || fail "copied while in use"
flock -n "$src/vm.lock" true || fail "vm.lock still held after refusing"
kill "$holder"
wait "$holder" 2>/dev/null || true
[ -z "$("$vm" "$src" users)" ] || fail "users still lists a process"
echo "ok: users lists the processes that use the VM"

exec 7>>"$src/vm.lock"
flock -n 7
EXPECT='being copied' refuses 'copy while vm.lock is held' "$vm" "$src" copy "$work/b" --ssh-port 22102 --smb-port 8502
EXPECT='being copied' refuses 'run while vm.lock is held' "$vm" "$src" run --serial "$work/agent.sock"
EXPECT='being copied' refuses 'install while vm.lock is held' "$vm" "$src" install
[ ! -e "$work/b" ] || fail "copied while locked"
exec 7>&-

touch "$work/extra.lock"
EXPECT='locked by' refuses 'a held extra lock' "$vm" "$src" copy "$work/b" --ssh-port 22102 --smb-port 8502 --lock "$work/extra.lock"
rm "$work/extra.lock"
"$vm" "$src" copy "$work/b" --ssh-port 22102 --smb-port 8502 --lock "$work/extra.lock" >/dev/null
[ ! -e "$work/extra.lock" ] || fail "extra lock left behind"
cmp -s "$src/c.qcow2" "$work/b/c.qcow2" || fail "copy with --lock differs"
echo "ok: honours an extra lock and releases it"

EXPECT='--cpus takes a number' refuses 'a CPU count that is no number' "$vm" "$src" _vm run --cpus 0
EXPECT='--memory takes a size' refuses 'a memory size without a unit' "$vm" "$src" _vm run --memory 16

rm "$src/c.qcow2"
qemu-img create -q -f qcow2 "$src/c.qcow2" 64M
head -c 8388608 /dev/zero | tr '\0' a >"$work/raw"
qemu-img convert -O qcow2 "$work/raw" "$src/c.qcow2"
cp "$src/c.qcow2" "$work/before.qcow2"
"$vm" "$src" compact >"$work/out"
qemu-img compare -q "$work/before.qcow2" "$src/c.qcow2" || fail "compact changed the disk's content"
[ "$(stat -c %s "$src/c.qcow2")" -lt "$(stat -c %s "$work/before.qcow2")" ] || fail "compact did not shrink: $(cat "$work/out")"
[ ! -e "$src/c.qcow2.new" ] || fail "compact left its work file"
echo "ok: compact shrinks the system disk and keeps its content"

echo AAAAA-BBBBB-CCCCC-DDDDD-EEEEE >"$work/key"
echo iso >"$work/win.iso"
"$vm" "$work/new" create "$work/win.iso" --product-key-file "$work/key" >/dev/null
grep -q '<ProductKey><Key>AAAAA-BBBBB-CCCCC-DDDDD-EEEEE</Key><WillShowUI>' "$work/new/media/unattend/autounattend.xml" || fail "no product key in the answer file"
"$vm" "$work/new" seal >/dev/null
[ ! -e "$work/new/unattend.iso" ] && [ ! -e "$work/new/media/unattend" ] || fail "seal left the answer file"
[ -e "$work/new/drivers.iso" ] || fail "seal took the drivers"
"$vm" "$work/plain" create "$work/win.iso" >/dev/null
grep -q '<ProductKey><WillShowUI>' "$work/plain/media/unattend/autounattend.xml" || fail "a product key without one given"
echo nonsense >"$work/key"
EXPECT='holds no product key' refuses 'a file without a product key' "$vm" "$work/bad" create "$work/win.iso" --product-key-file "$work/key"
echo "ok: create takes a product key and seal removes the answer file"

echo "all copy checks passed"
