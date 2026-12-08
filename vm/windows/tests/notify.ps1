param(
	[string]$Server = '192.168.49.1',
	[int]$Port = 8445,
	[string]$User = 'root',
	[string]$Share = 'ws',
	[string]$Root = 'D:\ws\project',
	[int]$Seconds = 20
)
$exe = 'C:\sbx\sbx-guestfs.exe'
$backing = "\\$Server\$Share\project"
& $exe map --server $Server --share $Share --port $Port --user $User | Out-Null
& $exe apply --root $Root --backing $backing --owned target | Out-Null
$n = 0
foreach ($path in @($backing, $Root)) {
	$w = New-Object IO.FileSystemWatcher $path
	$w.IncludeSubdirectories = $true
	$w.EnableRaisingEvents = $true
	foreach ($kind in 'Created', 'Changed', 'Deleted', 'Renamed') {
		Register-ObjectEvent $w $kind -SourceIdentifier "$n-$kind" -MessageData $path | Out-Null
	}
	$n++
}
"watching"
$end = (Get-Date).AddSeconds($Seconds)
while ((Get-Date) -lt $end) {
	$e = Wait-Event -Timeout 1
	if ($e) {
		"{0:HH:mm:ss.fff} {1} {2} {3}" -f $e.TimeGenerated, $e.MessageData, $e.SourceEventArgs.ChangeType, $e.SourceEventArgs.Name
		Remove-Event -EventIdentifier $e.EventIdentifier
	}
}
"done"
