#!/usr/bin/env bash
set -euo pipefail

data=${SBX_WIN_VM_DATA:?}
ovmf=${SBX_WIN_VM_OVMF:?}
virtio=${SBX_WIN_VM_VIRTIO:?}
uidwrap=${SBX_WIN_VM_UID_WRAPPER:?}

usage() {
	cat >&2 <<'EOF'
usage: sbx-win-vm DIR COMMAND [ARGS]

  create ISO [--user NAME] [--computer NAME] [--image NAME]
      [--product-key-file FILE]
  install                      boot the ISO with the answer file (foreground)
  run [--share DIR] [--smb] [--virtiofs] [--serial SOCKET] [--cpus N]
      [--memory SIZE]
                               boot the installed system (foreground) with 8
                               CPUs and 16G of memory unless told otherwise;
                               the virtio balloon balloon0 in QMP takes memory
                               back from the guest;
                               --serial adds the virtio-serial port
                               org.remowt.agent on a listening unix socket;
                               no share server runs unless --share and --smb;
                               the guest agent port org.qemu.guest_agent.0 is
                               DIR/run/qga.sock; while the agent answers, the
                               guest clock is checked every 10 s and set to 1 ms
                               behind the host's when it is more than 3 ms or
                               less than 0.5 ms behind (log:
                               DIR/run/time-sync.log)
  copy DEST --ssh-port PORT --smb-port PORT [--lock FILE]
                               copy the stopped VM into the new directory DEST
                               (disks by reflink where the file system can,
                               UEFI variables, TPM state) with its own SSH
                               and SMB ports; refuses while a process uses DIR;
                               run, install and copy hold DIR/vm.lock
  seal                         delete the answer file, which holds the password
                               and the product key, once Windows is installed
  compact                      write the system disk of the stopped VM again,
                               compressed and without the blocks it discarded
  users                        list the processes that use DIR
  wait-ready [SECONDS]         wait until SSH answers and first boot is done
  ssh [COMMAND...]             run a command in the guest (PowerShell)
  scp-to GUEST_DIR FILE...     copy files into the guest
  qmp JSON                     send one QMP command
  shot NAME                    screenshot to DIR/shots/NAME.png
  click X Y                    click at screen coordinates (1280x800)
  stop [SECONDS]               shut the guest down and wait for QEMU to exit
EOF
	exit 2
}

[ $# -ge 2 ] || usage
dir=$(realpath -m "$1")
sync_target=-1000
sync_ahead=-500
sync_behind=-3000
sync_every=10
cmd=$2
shift 2

conf() { cat "$dir/config/$1"; }
port() { cat "$dir/config/ssh-port" 2>/dev/null || echo 22022; }

ssh_opts() {
	printf '%s\n' -i "$dir/ssh/id_ed25519" -o StrictHostKeyChecking=accept-new \
		-o "UserKnownHostsFile=$dir/ssh/known_hosts" -o ConnectTimeout=5 \
		-o BatchMode=yes -o LogLevel=ERROR -o ServerAliveInterval=30
}

qmp() {
	printf '%s\n%s\n' '{"execute":"qmp_capabilities"}' "$1" |
		socat -t 3 - "UNIX-CONNECT:$dir/run/qmp.sock" | tail -n +2
}

lock_vm() {
	exec 9>>"$dir/vm.lock"
	flock -n 9 || { echo "$dir is in use or being copied ($dir/vm.lock is held)" >&2; exit 1; }
}

sync_sample() {
	local line g t1 t2 first='' off
	sync_offset=''
	while :; do
		t1=${EPOCHREALTIME/./}
		printf '%s\n' '{"execute":"guest-get-time"}' >&"$qga_out" || return 1
		IFS= read -r -t 2 line <&"$qga_in" || return 1
		t2=${EPOCHREALTIME/./}
		[[ $line =~ ^\{\"return\":\ *([0-9]+)\ *\}$ ]] || return 1
		g=${BASH_REMATCH[1]}
		off=$((g / 1000 - (t1 + t2) / 2))
		[ -n "$sync_offset" ] && [ "$off" -le "$sync_offset" ] || sync_offset=$off
		first=${first:-$t1}
		[ $((t2 - first)) -lt 40000 ] || return 0
	done
}

sync_check() {
	local id=$1 line before
	[ -n "$qga_in" ] && [ -n "$qga_out" ] || return 1
	printf '{"execute":"guest-sync","arguments":{"id":%d}}\n' "$id" >&"$qga_out" || return 1
	while IFS= read -r -t 3 line <&"$qga_in"; do
		[ "${line//[[:space:]]/}" != "{\"return\":$id}" ] || break
	done
	[ "${line//[[:space:]]/}" = "{\"return\":$id}" ] || return 1
	sync_sample || return 1
	[ "$sync_offset" -gt "$sync_ahead" ] || [ "$sync_offset" -lt "$sync_behind" ] || return 0
	before=$sync_offset
	sync_set || return 1
	[ "$sync_offset" -le "$sync_ahead" ] || sync_set || return 1
	echo "$(date -u +%FT%T.%3NZ) guest clock was $before us off the host, set; $sync_offset us after"
}

sync_set() {
	local line t
	t=${EPOCHREALTIME/./}
	printf '{"execute":"guest-set-time","arguments":{"time":%d}}\n' $(((t + sync_target + 500 + sync_comp) * 1000)) >&"$qga_out" || return 1
	IFS= read -r -t 2 line <&"$qga_in" || return 1
	[[ ${line//[[:space:]]/} == '{"return":{}}' ]] || return 1
	sync_sample || return 1
	sync_comp=$((sync_comp - (sync_offset - sync_target) / 2))
	[ "${sync_comp#-}" -le 5000 ] || sync_comp=0
}

sync_time() {
	local once=$1 sock=$dir/run/qga.sock id=0 state='' qga_in qga_out qga_pid sync_offset sync_comp=0
	trap '' PIPE
	while :; do
		if [ -S "$sock" ]; then
			coproc QGA { exec socat - "UNIX-CONNECT:$sock" 2>/dev/null; }
			qga_in=${QGA[0]:-} qga_out=${QGA[1]:-} qga_pid=${QGA_PID:-}
			while id=$((id + 1)) && sync_check "$id"; do
				[ "$state" = synced ] || { state=synced; echo "$(date -u +%FT%T.%3NZ) guest agent answers, keeping the clock $((-sync_behind)) to $((-sync_ahead)) us behind the host"; }
				[ "$once" = 0 ] || { kill "$qga_pid" 2>/dev/null || true; return 0; }
				sleep "$sync_every"
			done
			[ -z "$qga_pid" ] || kill "$qga_pid" 2>/dev/null || true
			[ -z "$qga_pid" ] || wait "$qga_pid" 2>/dev/null || true
		fi
		[ "$state" != synced ] || { state=waiting; echo "$(date -u +%FT%T.%3NZ) guest agent stopped answering"; }
		[ "$once" = 0 ] || return 1
		sleep "$sync_every"
	done
}

holder() {
	exec sbx-run run --die-with-parent -- \
		sbx-run unshare --map-root-user --pid --mount-proc -- "$0" "$dir" "$@"
}

users_of() {
	local f pid
	for f in $(grep -lsF -f <(printf '%s\n' "$dir/c.qcow2" "$dir/d.qcow2" "$dir/ovmf-vars.fd" "dir=$dir/tpm" \
		"$dir/run/swtpm.sock" "$dir/run/passt.sock" "$dir/run/qmp.sock") /proc/[0-9]*/cmdline); do
		pid=${f#/proc/}
		pid=${pid%/cmdline}
		printf '%s %s\n' "$pid" "$(tr '\0' ' ' <"$f" 2>/dev/null | cut -c1-160)"
	done
}

copy_vm() {
	[ $# -ge 1 ] || usage
	local dest ssh_port='' smb_port='' users item
	lock=''
	dest=$(realpath -m "$1")
	shift
	while [ $# -gt 0 ]; do
		case $1 in
		--ssh-port) ssh_port=$2; shift 2 ;;
		--smb-port) smb_port=$2; shift 2 ;;
		--lock) lock=$(realpath -m "$2"); shift 2 ;;
		*) usage ;;
		esac
	done
	[ -f "$dir/c.qcow2" ] || { echo "$dir holds no VM" >&2; exit 1; }
	[[ $ssh_port =~ ^[0-9]+$ ]] || { echo "copy needs --ssh-port PORT" >&2; exit 1; }
	[[ $smb_port =~ ^[0-9]+$ ]] || { echo "copy needs --smb-port PORT" >&2; exit 1; }
	[ "$ssh_port" != "$(port)" ] || { echo "the copy needs an SSH port of its own, not $(port)" >&2; exit 1; }
	[ "$smb_port" != "$(cat "$dir/config/smb-port" 2>/dev/null)" ] || { echo "the copy needs an SMB port of its own, not $smb_port" >&2; exit 1; }
	[ "$smb_port" != "$ssh_port" ] || { echo "the SSH and SMB ports must differ" >&2; exit 1; }
	case $dest/ in "$dir"/*) echo "the copy cannot go into $dir" >&2; exit 1 ;; esac
	[ ! -e "$dest" ] || { echo "$dest exists" >&2; exit 1; }
	for item in "$ssh_port" "$smb_port"; do
		if (exec 3<>"/dev/tcp/127.0.0.1/$item") 2>/dev/null; then
			echo "port $item is in use" >&2
			exit 1
		fi
	done
	if [ -n "$lock" ]; then
		( set -C; echo "copying $dir to $dest" >"$lock" ) 2>/dev/null || { echo "$dir is locked by $lock" >&2; exit 1; }
		trap 'rm -f "$lock"' EXIT
	fi
	lock_vm
	users=$(users_of)
	if [ -n "$users" ]; then
		printf '%s is in use:\n%s\n' "$dir" "$users" >&2
		exit 1
	fi
	mkdir -p "$dest/run" "$dest/shots"
	for item in config ssh tpm media; do
		[ ! -e "$dir/$item" ] || cp -a --reflink=auto "$dir/$item" "$dest/"
	done
	for item in c.qcow2 d.qcow2 ovmf-vars.fd drivers.iso unattend.iso; do
		[ ! -e "$dir/$item" ] || cp --reflink=auto --sparse=always --preserve=mode,timestamps "$dir/$item" "$dest/"
	done
	mkdir -p "$dest"/smb/{run,lock,state,cache,log}
	[ ! -e "$dir/smb/private" ] || cp -a "$dir/smb/private" "$dest/smb/"
	echo "$ssh_port" >"$dest/config/ssh-port"
	echo "$smb_port" >"$dest/config/smb-port"
	echo "copied $dir to $dest"
}

smb_conf() {
	local path=$1
	cat >"$dir/smb/smb.conf" <<EOF
[global]
  netbios name = SBXHOST
  workgroup = WORKGROUP
  server role = standalone server
  smb ports = $(conf smb-port)
  interfaces = 127.0.0.1
  bind interfaces only = yes
  pid directory = $dir/smb/run
  lock directory = $dir/smb/lock
  state directory = $dir/smb/state
  cache directory = $dir/smb/cache
  private dir = $dir/smb/private
  ncalrpc dir = $dir/smb/run/ncalrpc
  log file = $dir/smb/log/smbd.log
  passdb backend = tdbsam:$dir/smb/private/passdb.tdb
  load printers = no
  printing = bsd
  printcap name = /dev/null
  disable spoolss = yes
  server min protocol = SMB3
  map to guest = never
  server signing = mandatory
  smb2 leases = no

[ws]
  path = $path
  read only = no
  valid users = root
  oplocks = no
EOF
}

create() {
	[ $# -ge 1 ] || usage
	local iso=$1 user=sbx computer=SBXWIN image='Windows 11 IoT Enterprise LTSC 2024' key=''
	shift
	while [ $# -gt 0 ]; do
		case $1 in
		--user) user=$2; shift 2 ;;
		--computer) computer=$2; shift 2 ;;
		--image) image=$2; shift 2 ;;
		--product-key-file)
			key=$(tr -d '[:space:]' <"$2")
			[[ $key =~ ^([A-Z0-9]{5}-){4}[A-Z0-9]{5}$ ]] || { echo "$2 holds no product key" >&2; exit 1; }
			shift 2
			;;
		*) usage ;;
		esac
	done
	if [ "${user,,}" = "${computer,,}" ]; then
		echo "the user name must differ from the computer name" >&2
		exit 1
	fi
	[ ! -e "$dir/c.qcow2" ] || { echo "$dir already holds a VM" >&2; exit 1; }
	mkdir -p "$dir"/{config,ssh,media/unattend/sbx,media/drivers,run,tpm,shots}
	mkdir -p "$dir"/smb/{run,lock,state,cache,log,private}
	chmod 700 "$dir/smb/private" "$dir/config"
	realpath "$iso" >"$dir/config/iso"
	echo "$user" >"$dir/config/user"
	echo "$computer" >"$dir/config/computer"
	echo 22022 >"$dir/config/ssh-port"
	echo 8445 >"$dir/config/smb-port"
	head -c 48 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 20 >"$dir/config/password"
	ssh-keygen -q -t ed25519 -N '' -C "sbx-win-vm $computer" -f "$dir/ssh/id_ed25519"

	local paths='' i=1 letter driver
	for letter in D E F G H I; do
		for driver in viostor vioscsi NetKVM; do
			paths+="        <PathAndCredentials wcm:action=\"add\" wcm:keyValue=\"$i\"><Path>$letter:\\$driver\\w11\\amd64</Path></PathAndCredentials>"$'\n'
			i=$((i + 1))
		done
	done
	local password
	password=$(conf password)
	[ -z "$key" ] || key="<Key>$key</Key>"
	PRODUCT_KEY=$key PATHS=$paths USER_NAME=$user COMPUTER=$computer IMAGE=$image PASSWORD=$password awk '
		{ gsub(/@USER@/, ENVIRON["USER_NAME"]); gsub(/@COMPUTER@/, ENVIRON["COMPUTER"]); gsub(/@IMAGE_NAME@/, ENVIRON["IMAGE"]); gsub(/@PASSWORD@/, ENVIRON["PASSWORD"]); gsub(/@PRODUCT_KEY@/, ENVIRON["PRODUCT_KEY"]) }
		/@DRIVER_PATHS@/ { printf "%s", ENVIRON["PATHS"]; next }
		{ print }
	' "$data/autounattend.xml.in" >"$dir/media/unattend/autounattend.xml"
	cp "$data/firstboot.ps1" "$dir/media/unattend/sbx/"
	cp "$dir/ssh/id_ed25519.pub" "$dir/media/unattend/sbx/administrators_authorized_keys"
	for driver in viostor vioscsi NetKVM viofs Balloon vioserial; do
		mkdir -p "$dir/media/drivers/$driver"
		cp -r "$virtio/$driver/w11" "$dir/media/drivers/$driver/"
	done
	cp "$virtio/virtio-win-gt-x64.msi" "$virtio/virtio-win-guest-tools.exe" "$dir/media/drivers/"
	cp -r "$virtio/guest-agent" "$dir/media/drivers/"
	chmod -R u+w "$dir/media"
	xorriso -as mkisofs -quiet -J -R -V SBXUNATTEND -o "$dir/unattend.iso" "$dir/media/unattend" 2>/dev/null
	xorriso -as mkisofs -quiet -J -R -V VIRTIOWIN -o "$dir/drivers.iso" "$dir/media/drivers" 2>/dev/null
	cp --no-preserve=mode "$ovmf/OVMF_VARS.ms.fd" "$dir/ovmf-vars.fd"
	qemu-img create -q -f qcow2 "$dir/c.qcow2" 64G
	qemu-img create -q -f qcow2 "$dir/d.qcow2" 64G
	smb_conf /nonexistent
	printf '%s\n%s\n' "$password" "$password" |
		sbx-run unshare --map-root-user -- smbpasswd -c "$dir/smb/smb.conf" -a -s root >/dev/null
	echo "created $dir"
}

seal() {
	lock_vm
	rm -rf "$dir/media/unattend" "$dir/unattend.iso"
	echo "sealed $dir"
}

compact() {
	lock_vm
	local users before
	users=$(users_of)
	[ -z "$users" ] || { printf '%s is in use:\n%s\n' "$dir" "$users" >&2; exit 1; }
	before=$(du -B1 "$dir/c.qcow2" | cut -f1)
	rm -f "$dir/c.qcow2.new"
	qemu-img convert -c -O qcow2 -o compression_type=zstd "$dir/c.qcow2" "$dir/c.qcow2.new"
	qemu-img compare -q "$dir/c.qcow2" "$dir/c.qcow2.new" || { rm -f "$dir/c.qcow2.new"; echo "the compressed disk differs" >&2; exit 1; }
	mv "$dir/c.qcow2.new" "$dir/c.qcow2"
	echo "compacted $dir/c.qcow2 from $before to $(du -B1 "$dir/c.qcow2" | cut -f1) bytes"
}

vm() {
	local mode=$1
	shift
	local share='' smb=0 virtiofs=0 serial='' cpus=8 memory=16G
	while [ $# -gt 0 ]; do
		case $1 in
		--share) share=$(realpath "$2"); shift 2 ;;
		--smb) smb=1; shift ;;
		--virtiofs) virtiofs=1; shift ;;
		--serial) serial=$(realpath -m "$2"); shift 2 ;;
		--cpus) cpus=$2; shift 2 ;;
		--memory) memory=$2; shift 2 ;;
		*) usage ;;
		esac
	done
	[[ $cpus =~ ^[1-9][0-9]*$ ]] || { echo "--cpus takes a number, not $cpus" >&2; exit 1; }
	[[ $memory =~ ^[1-9][0-9]*[MG]$ ]] || { echo "--memory takes a size such as 16G, not $memory" >&2; exit 1; }
	cd "$dir"
	local s
	for s in run/swtpm.sock run/passt.sock run/qmp.sock run/vnc.sock run/virtiofs.sock run/qga.sock; do
		[ ! -e "$s" ] || unlink "$s"
	done
	swtpm socket --tpm2 --tpmstate "dir=$dir/tpm" --ctrl "type=unixio,path=$dir/run/swtpm.sock" \
		--log "file=$dir/run/swtpm.log,level=2" &
	passt -f -q --socket "$dir/run/passt.sock" -t "127.0.0.1/$(port):22" >"$dir/run/passt.log" 2>&1 &
	local extra=()
	if [ "$mode" = install ]; then
		extra+=(-drive "file=$(conf iso),media=cdrom,if=none,id=cd0,readonly=on" -device ide-cd,drive=cd0,bus=ide.0,bootindex=0)
		extra+=(-drive "file=$dir/unattend.iso,media=cdrom,if=none,id=cd2,readonly=on" -device ide-cd,drive=cd2,bus=ide.2)
	else
		extra+=(-drive "file=$dir/d.qcow2,if=none,id=d,format=qcow2,discard=unmap" -device virtio-blk-pci,drive=d)
	fi
	if [ -n "$share" ] && [ "$virtiofs" = 1 ]; then
		virtiofsd --socket-path="$dir/run/virtiofs.sock" --shared-dir="$share" --sandbox=none --cache=auto \
			>"$dir/run/virtiofsd.log" 2>&1 &
		extra+=(-chardev "socket,id=fs0,path=$dir/run/virtiofs.sock" -device vhost-user-fs-pci,chardev=fs0,tag=ws)
	fi
	extra+=(-device virtio-serial-pci,id=vser0
		-chardev "socket,id=qga,path=$dir/run/qga.sock,server=on,wait=off"
		-device virtserialport,bus=vser0.0,chardev=qga,name=org.qemu.guest_agent.0)
	if [ -n "$serial" ]; then
		[ ! -S "$serial" ] || unlink "$serial"
		extra+=(-chardev "socket,id=agent,path=$serial,server=on,wait=off"
			-device virtserialport,bus=vser0.0,chardev=agent,name=org.remowt.agent)
	fi
	if [ -n "$share" ] && [ "$smb" = 1 ]; then
		smb_conf "$share"
		LD_PRELOAD=$uidwrap UID_WRAPPER=1 UID_WRAPPER_ROOT=1 \
			smbd --foreground --no-process-group --configfile="$dir/smb/smb.conf" --debug-stdout -d 1 \
			>"$dir/smb/log/foreground.log" 2>&1 &
	fi
	for _ in $(seq 100); do
		[ -S run/swtpm.sock ] && [ -S run/passt.sock ] && break
		sleep 0.1
	done
	if [ "$virtiofs" = 1 ]; then
		for _ in $(seq 100); do
			[ -S run/virtiofs.sock ] && break
			sleep 0.1
		done
	fi
	if [ "$mode" = install ]; then
		(
			for _ in $(seq 100); do [ -S run/qmp.sock ] && break; sleep 0.2; done
			for _ in $(seq 40); do
				qmp '{"execute":"send-key","arguments":{"keys":[{"type":"qcode","data":"ret"}]}}' >/dev/null 2>&1 || true
				sleep 0.5
			done
		) &
	fi
	[ "$mode" != run ] || sync_time 0 >"$dir/run/time-sync.log" 2>&1 &
	exec qemu-system-x86_64 \
		-name sbx-win-vm \
		-machine q35,smm=on,accel=kvm,memory-backend=mem \
		-global driver=cfi.pflash01,property=secure,value=on \
		-drive "if=pflash,format=raw,unit=0,readonly=on,file=$ovmf/OVMF_CODE.ms.fd" \
		-drive "if=pflash,format=raw,unit=1,file=$dir/ovmf-vars.fd" \
		-cpu host,hv_relaxed,hv_spinlocks=0x1fff,hv_vapic,hv_time \
		-smp "$cpus" -m "$memory" \
		-object memory-backend-memfd,id=mem,size=$memory,share=on \
		-chardev "socket,id=chrtpm,path=$dir/run/swtpm.sock" -tpmdev emulator,id=tpm0,chardev=chrtpm -device tpm-crb,tpmdev=tpm0 \
		-drive "file=$dir/c.qcow2,if=none,id=c,format=qcow2,discard=unmap" -device virtio-blk-pci,drive=c,bootindex=1 \
		-drive "file=$dir/drivers.iso,media=cdrom,if=none,id=cd1,readonly=on" -device ide-cd,drive=cd1,bus=ide.1 \
		-netdev "stream,id=n0,server=off,addr.type=unix,addr.path=$dir/run/passt.sock" -device virtio-net-pci,netdev=n0 \
		-device qemu-xhci -device usb-tablet \
		-vga std -display none -vnc "unix:$dir/run/vnc.sock" \
		-qmp "unix:$dir/run/qmp.sock,server=on,wait=off" \
		-rtc base=utc \
		"${extra[@]}" \
		-device virtio-balloon-pci,id=balloon0,free-page-reporting=on
}

case $cmd in
create) create "$@" ;;
install) lock_vm; holder _vm install "$@" ;;
run) lock_vm; holder _vm run "$@" ;;
copy) copy_vm "$@" ;;
users) users_of ;;
seal) seal ;;
compact) compact ;;
_vm) vm "$@" ;;
_sync-time) sync_time 1 ;;
wait-ready)
	limit=${1:-3600}
	start=$(date +%s)
	until out=$(ssh $(ssh_opts) -p "$(port)" "$(conf user)@127.0.0.1" 'Test-Path C:\sbx\firstboot.done' 2>/dev/null) &&
		[ "$(echo "$out" | tr -d '\r')" = True ]; do
		[ $(($(date +%s) - start)) -lt "$limit" ] || { echo "not ready after $limit s" >&2; exit 1; }
		sleep 10
	done
	echo "ready after $(($(date +%s) - start)) s"
	;;
ssh) exec ssh $(ssh_opts) -p "$(port)" "$(conf user)@127.0.0.1" "$@" ;;
scp-to)
	[ $# -ge 2 ] || usage
	dest=$1
	shift
	exec scp -q $(ssh_opts) -P "$(port)" "$@" "$(conf user)@127.0.0.1:$dest"
	;;
qmp) qmp "$1" ;;
shot) qmp "{\"execute\":\"screendump\",\"arguments\":{\"filename\":\"$dir/shots/$1.png\",\"format\":\"png\"}}" ;;
click)
	x=$(($1 * 32767 / 1280))
	y=$(($2 * 32767 / 800))
	qmp "{\"execute\":\"input-send-event\",\"arguments\":{\"events\":[{\"type\":\"abs\",\"data\":{\"axis\":\"x\",\"value\":$x}},{\"type\":\"abs\",\"data\":{\"axis\":\"y\",\"value\":$y}}]}}" >/dev/null
	qmp '{"execute":"input-send-event","arguments":{"events":[{"type":"btn","data":{"down":true,"button":"left"}}]}}' >/dev/null
	qmp '{"execute":"input-send-event","arguments":{"events":[{"type":"btn","data":{"down":false,"button":"left"}}]}}' >/dev/null
	;;
stop)
	limit=${1:-300}
	ssh $(ssh_opts) -p "$(port)" "$(conf user)@127.0.0.1" 'Stop-Computer -Force' >/dev/null 2>&1 ||
		qmp '{"execute":"system_powerdown"}' >/dev/null 2>&1 || true
	start=$(date +%s)
	while qmp '{"execute":"query-status"}' >/dev/null 2>&1; do
		[ $(($(date +%s) - start)) -lt "$limit" ] || { qmp '{"execute":"quit"}' >/dev/null 2>&1 || true; break; }
		sleep 2
	done
	echo stopped
	;;
*) usage ;;
esac
