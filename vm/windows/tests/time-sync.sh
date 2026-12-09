#!/usr/bin/env bash
set -euo pipefail

vm=$1
work=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$work"' EXIT
mkdir -p "$work/vm/run"
sock=$work/vm/run/qga.sock

fail() {
	echo "FAIL: $*" >&2
	exit 1
}

cat >"$work/agent.sh" <<'EOF'
#!/usr/bin/env bash
set -u
state=$1
[ ! -e "$state.stale" ] || echo '{"return": 999}'
while IFS= read -r line; do
	read -r offset <"$state"
	case $line in
	*guest-sync*)
		[[ $line =~ \"id\":([0-9]+) ]]
		echo "{\"return\": ${BASH_REMATCH[1]}}"
		;;
	*guest-get-time*)
		now=${EPOCHREALTIME/./}
		echo "{\"return\": $(((now + offset) / 15625 * 15625 * 1000))}"
		;;
	*guest-set-time*)
		[[ $line =~ \"time\":([0-9]+) ]]
		now=${EPOCHREALTIME/./}
		bias=0
		[ ! -e "$state.bias" ] || read -r bias <"$state.bias"
		echo $((BASH_REMATCH[1] / 1000000 * 1000 - now + bias)) >"$state"
		echo set >>"$state.sets"
		echo '{"return": {}}'
		;;
	esac
done
EOF

agent() {
	rm -f "$sock" "$work/offset.sets" "$work/offset.stale" "$work/offset.bias"
	echo "$1" >"$work/offset"
	socat "UNIX-LISTEN:$sock,fork" "EXEC:bash $work/agent.sh $work/offset" &
	agent_pid=$!
	for _ in $(seq 50); do [ -S "$sock" ] && return; sleep 0.1; done
	fail "the fake agent did not start"
}

stop_agent() {
	kill "$agent_pid" 2>/dev/null || true
	wait "$agent_pid" 2>/dev/null || true
}

sets() {
	[ -e "$work/offset.sets" ] && wc -l <"$work/offset.sets" || echo 0
}

behind() {
	local start=$1 what=$2
	agent "$start"
	"$vm" "$work/vm" _sync-time >/dev/null || fail "$what: a reachable agent failed"
	read -r offset <"$work/offset"
	[ "$(sets)" -ge 1 ] || fail "$what: not set"
	[ "$offset" -le -500 ] && [ "$offset" -ge -3000 ] || fail "$what: $offset us off after the set"
	echo "ok: $what is set to $((-offset)) us behind the host"
	stop_agent
}

behind -1400000 'a guest 1.4 s behind'
behind -3500 'a guest 3.5 ms behind'
behind 5000 'a guest 5 ms ahead'
behind -300 'a guest 0.3 ms behind'
behind 0 'a guest level with the host'

agent -1400000
echo 1200 >"$work/offset.bias"
"$vm" "$work/vm" _sync-time >/dev/null || fail "a reachable agent failed"
read -r offset <"$work/offset"
[ "$(sets)" = 2 ] && [ "$offset" -le 0 ] || fail "a set that landed ahead was not set again at once ($(sets) sets, $offset us)"
echo "ok: a set that lands ahead of the host is set again at once ($((-offset)) us behind after)"
stop_agent

agent -1500
"$vm" "$work/vm" _sync-time >/dev/null || fail "a reachable agent failed"
[ "$(sets)" = 0 ] || fail "a guest 1.5 ms behind was set"
echo "ok: a guest 1.5 ms behind is left alone, though the agent reports 15.625 ms ticks"
stop_agent

agent -1400000
touch "$work/offset.stale"
"$vm" "$work/vm" _sync-time >/dev/null || fail "a stale reply broke the sync"
[ "$(sets)" = 1 ] || fail "a stale reply kept the guest from being set"
echo "ok: a stale reply before the sync is skipped"
stop_agent

rm -f "$sock"
if "$vm" "$work/vm" _sync-time 2>/dev/null; then
	fail "succeeded without an agent socket"
fi
echo "ok: no agent socket is a failure"

socat "UNIX-LISTEN:$sock,fork" "EXEC:sleep 30" &
silent=$!
for _ in $(seq 50); do [ -S "$sock" ] && break; sleep 0.1; done
start=$SECONDS
if "$vm" "$work/vm" _sync-time 2>/dev/null; then
	fail "succeeded with an agent that does not answer"
fi
[ $((SECONDS - start)) -le 10 ] || fail "waited $((SECONDS - start)) s for an agent that does not answer"
kill "$silent" 2>/dev/null || true
echo "ok: an agent that does not answer is a failure within seconds"

echo "all time sync checks passed"
