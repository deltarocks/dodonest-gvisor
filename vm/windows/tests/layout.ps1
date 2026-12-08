param(
	[string]$Server = '192.168.49.1',
	[int]$Port = 8445,
	[string]$User = 'root',
	[string]$Share = 'ws',
	[string]$Root = 'D:\ws\project',
	[switch]$Builds,
	[switch]$Remake,
	[switch]$Case,
	[switch]$LocalCopy
)
$exe = 'C:\sbx\sbx-guestfs.exe'
$backing = "\\$Server\$Share\project"

function Run([string]$name, [string]$line) {
	$t = Measure-Command { $script:out = cmd /c "$line 2>&1" }
	"{0}: {1:N2} s, exit {2}" -f $name, $t.TotalSeconds, $LASTEXITCODE
	if ($LASTEXITCODE -ne 0) { $script:out | Select-Object -Last 15 }
}

"== map $Server`:$Port"
& $exe map --server $Server --share $Share --port $Port --user $User
"== apply $Root -> $backing"
& $exe apply --root $Root --backing $backing --owned target
Get-ChildItem $Root -Force | ForEach-Object { "{0} {1}" -f $_.Name, $_.Attributes }
Set-Location $Root

if ($Builds) {
	"== builds"
	Run 'fetch' 'cargo fetch -q'
	Get-ChildItem target -Force | Remove-Item -Recurse -Force
	Run 'full' 'cargo build -q'
	Get-ChildItem target -Force | Remove-Item -Recurse -Force
	Run 'full again' 'cargo build -q'
	Run 'no-op' 'cargo build -q'
	(Get-Item src\main.rs).LastWriteTime = Get-Date
	Run 'after a touch' 'cargo build -q'
	Run 'run' 'target\debug\wk42probe.exe'
	$script:out
	"== stat and read through sbx-guestfs"
	& $exe stat "$Root\target\debug\wk42probe.exe"
	& $exe read "$Root\target\debug\wk42probe.d"
	""
	"target on the share: {0}" -f (Test-Path "$backing\target")
}

if ($Remake) {
	"== remake after deleting target"
	$log = 'C:\sbx\watch.out'
	$p = Start-Process $exe -ArgumentList @('watch', '--root', $Root, '--backing', $backing, '--owned', 'target', '--poll-ms', '500', '--seconds', '12') -RedirectStandardOutput $log -RedirectStandardError 'C:\sbx\watch.err' -NoNewWindow -PassThru
	Start-Sleep 2
	Set-Content target\probe-before.txt 'x'
	Start-Sleep 1
	Set-Location C:\
	Remove-Item "$Root\target" -Recurse -Force
	Start-Sleep 3
	"target is a local directory again: {0}" -f (Test-Path "$Root\target" -PathType Container)
	Set-Content "$Root\target\probe-after.txt" 'y'
	"probe-after on the share: {0}" -f (Test-Path "$backing\target\probe-after.txt")
	"Cargo.toml still through the link: {0}" -f (Test-Path "$Root\Cargo.toml")
	$p.WaitForExit()
	$events = Get-Content $log | ConvertFrom-Json
	"watch: {0} events, {1} changed" -f $events.Count, ($events | Where-Object event -eq changed).Count
	Get-Content $log | Where-Object { $_ -notmatch '"event":"changed"' }
	Get-Content $log | Select-Object -Last 2
	Get-Content 'C:\sbx\watch.err'
	Set-Location $Root
}

if ($Case) {
	"== case"
	"CARGO.TOML through the link: {0}" -f (Test-Path "$Root\CARGO.TOML")
	"CARGO.TOML on the share: {0}" -f (Test-Path "$backing\CARGO.TOML")
	"SRC\MAIN.RS on the share: {0}" -f (Test-Path "$backing\SRC\MAIN.RS")
	Set-Content "$backing\Case-Probe.txt" 'a'
	"case-probe.txt after writing Case-Probe.txt: {0}" -f (Test-Path "$backing\case-probe.txt")
	try { Set-Content "$backing\CASE-PROBE.TXT" 'b' -ErrorAction Stop; "writing CASE-PROBE.TXT: ok" } catch { "writing CASE-PROBE.TXT: $_" }
	"files named case-probe: {0}" -f ((Get-ChildItem $backing -Filter 'case-probe*' -Force | ForEach-Object Name) -join ', ')
	"content of Case-Probe.txt: {0}" -f (Get-Content "$backing\Case-Probe.txt")
	Get-ChildItem $backing -Filter 'case-probe*' -Force | Remove-Item -Force
}

if ($LocalCopy) {
	"== local copy on D:"
	$copy = 'D:\local\project'
	if (Test-Path $copy) { Remove-Item $copy -Recurse -Force }
	New-Item -ItemType Directory $copy | Out-Null
	Copy-Item "$backing\Cargo.toml", "$backing\Cargo.lock" $copy
	Copy-Item "$backing\src" $copy -Recurse
	Set-Location $copy
	Run 'full' 'cargo build -q'
	Get-ChildItem target -Force | Remove-Item -Recurse -Force
	Run 'full again' 'cargo build -q'
	Run 'no-op' 'cargo build -q'
	(Get-Item src\main.rs).LastWriteTime = Get-Date
	Run 'after a touch' 'cargo build -q'
}
