#!/usr/bin/env bash
set -euo pipefail

share_bin=$1
port=${2:-18446}
work=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$work"' EXIT
mkdir -p "$work/home"
export HOME=$work/home

fail() {
	echo "FAIL: $*" >&2
	for f in "$work"/*.out "$work"/*.log; do
		[ -e "$f" ] || continue
		echo "--- $f:" >&2
		cat "$f" >&2
	done
	exit 1
}

serve() {
	local name=$1 at=$2
	shift 2
	mkdir -p "$work/$name/served/sub/deep" "$work/$name/state"
	chmod 700 "$work/$name/state"
	SBX_SHARE_SECRET=$secret "$share_bin" --dir "$work/$name/served" --state-dir "$work/$name/state" \
		--listen "127.0.0.1:$at" --share ws --user sbx "$@" 2>"$work/$name.log" &
	for _ in $(seq 100); do [ -S "$work/$name/state/notify.sock" ] && break; sleep 0.1; done
	[ -S "$work/$name/state/notify.sock" ] || fail "$name: no notify socket"
	PASSWD=$secret stdbuf -oL smbclient "//127.0.0.1/ws" -p "$at" -U sbx -m SMB3 -c 'notify sub' >"$work/$name.out" 2>&1 &
}

send() {
	printf '%s\n' "${@:2}" | socat - "UNIX-CONNECT:$work/$1/state/notify.sock"
}

ask() {
	printf '%s\n' "${@:2}" | socat -t 5 - "UNIX-CONNECT:$work/$1/state/notify.sock"
}

printed() {
	grep -qxF "$2" "$work/$1.out"
}

expect() {
	for _ in $(seq 100); do
		printed "$1" "$2" && return 0
		sleep 0.1
	done
	fail "$1: smbclient did not print: $2"
}

secret=$(head -c 18 /dev/urandom | base64)

serve plain "$port"
[ "$(stat -c %a "$work/plain/state/notify.sock")" = 600 ] || fail "the notify socket is not 0600"
echo "ok: the notify socket is STATE/notify.sock, mode 0600"

echo x >"$work/plain/served/sub/deep/host.txt"
for _ in $(seq 20); do
	send plain '{"changes":[{"action":"added","path":"sub/deep/host.txt"},{"action":"modified","path":"sub/deep/host.txt"}]}'
	sleep 0.5
	printed plain '0003 deep\host.txt' && break
done
expect plain '0001 deep\host.txt'
expect plain '0003 deep\host.txt'
echo "ok: a message completes the tree watch on sub with names relative to it"

echo x >"$work/plain/served/sub/direct.txt"
sleep 1.5
! grep -q 'direct.txt' "$work/plain.out" || fail "a change on disk was reported without a message"
echo "ok: a change on disk directly in the watched directory completes nothing (host watching is off)"

mv "$work/plain/served/sub/deep/host.txt" "$work/plain/served/sub/deep/moved.txt"
send plain '{"changes":[{"action":"added","path":"../outside"}]}' \
	'{"changes":[{"action":"renamed","from":"sub/deep/host.txt","path":"sub/deep/moved.txt"}]}'
expect plain '0004 deep\host.txt'
expect plain '0005 deep\moved.txt'
grep -q 'outside' "$work/plain.log" || fail "the escaping path was not logged"
! grep -q 'outside' "$work/plain.out" || fail "the escaping path was reported"
echo "ok: an escaping path is skipped and logged, and a rename is reported as old and new name"

[ -z "$(printf '%s\n' '{"changes":[]}' | socat -t 1 - "UNIX-CONNECT:$work/plain/state/notify.sock")" ] ||
	fail "a line without sync got an answer"
echo "ok: a line without sync gets no answer"

echo x >"$work/plain/served/sub/deep/synced.txt"
answer=$(ask plain '{"changes":[{"action":"added","path":"sub/deep/synced.txt"}]}' '{"sync":11}')
[ "$answer" = '{"synced":11}' ] || fail "sync 11 answered: $answer"
expect plain '0001 deep\synced.txt'
echo "ok: {\"sync\":11} is answered after the change before it, which completes the tree watch"

answer=$(ask plain '{"sync":-12}' '{"changes":[{"action":"removed","path":"sub/deep/synced.txt"}],"sync":13}')
[ "$answer" = "$(printf '%s\n' '{"synced":-12}' '{"synced":13}')" ] || fail "syncs -12 and 13 answered: $answer"
expect plain '0002 deep\synced.txt'
echo "ok: syncs are answered in order, alone or next to changes"

send plain '{"overflow":true}'
expect plain 'NOTIFY_ENUM_DIR'
echo "ok: an overflow answers STATUS_NOTIFY_ENUM_DIR"

serve watching $((port + 1)) --watch-host
for i in $(seq 20); do
	echo x >"$work/watching/served/sub/w$i.txt"
	sleep 0.5
	grep -q '^0001 w[0-9]*\.txt$' "$work/watching.out" && break
done
grep -q '^0001 w[0-9]*\.txt$' "$work/watching.out" || fail "--watch-host: a change on disk was not reported"
echo "ok: with --watch-host a change on disk directly in the watched directory is reported"

echo "all notify socket checks passed"
