set -euo pipefail
B=$1 SRC=$2 R=$3 rounds=$4
export CARGO_INCREMENTAL=0 CARGO_TERM_COLOR=never
mkdir "$R" "$R/src" "$R/src/target"
(cd "$SRC" && tar --format=posix --exclude=./target --exclude=node_modules --exclude=./.jj --exclude=./.git -cf - .) | tar -C "$R/src" -xf -
ST=$R/state M=$R/src/target
c() { "$B" --state "$ST" "$@" >/dev/null; }
start() {
  rm -f "$ST/socket"
  "$B" --state "$ST" daemon --idle 3 & D=$!
  until [ -S "$ST/socket" ]; do sleep 0.02; done
}
build() { (cd "$R/src" && exec cargo build --all-targets) >"$R/log" 2>&1; }
hashes() {
  (cd "$M" && find . -path ./debug/incremental -prune -o -type f ! -name '*.d' ! -name 'dep-*' ! -name invoked.timestamp \
    ! -name '.cargo*' ! -name .rustc_info.json ! -path '*/.fingerprint/*' ! -path '*/fingerprint/*' -print0 | sort -z | xargs -0 b3sum)
}
check() {
  hashes >"$R/now"
  if comm -23 <(sort "$R/reference") <(sort "$R/now") | grep .; then echo "$1: DIFFERENT"; exit 1; fi
  echo "$1: all $(wc -l <"$R/reference") files as in the reference, compiled $(grep -c Compiling "$R/log" || true)"
}
pause() { local d=$((RANDOM % 210)); sleep $((d / 10)).$((d % 10)); }
start
c mount reference "$M"; build; hashes >"$R/reference"; c remove reference
c mount control "$M"; build; check "clean build"; c remove control
for n in $(seq "$rounds"); do
  c mount "k$n" "$M"
  build & P=$!
  pause; kill -9 $D; wait $D || true; wait $P && ended=finished || ended=broken
  start; build; check "daemon killed, build $ended"; c remove "k$n"

  c mount "p$n" "$M"
  build & P=$!
  pause; c fork "p$n" "f$n" "$R/fork"; wait $P
  check "forked, the parent"
  c unmount "p$n"; c unmount "f$n"; c mount "f$n" "$M"
  build; check "forked, the fork"
  c remove "p$n"; c gc; check "forked, the fork after gc"; c remove "f$n"
done
kill $D; wait $D || true
