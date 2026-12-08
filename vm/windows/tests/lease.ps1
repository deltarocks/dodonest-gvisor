param(
	[string]$Server = '192.168.49.1',
	[int]$Port = 8445,
	[string]$User = 'root',
	[string]$Share = 'ws',
	[int]$Seconds = 12
)
$exe = 'C:\sbx\sbx-guestfs.exe'
$file = "\\$Server\$Share\project\lease-probe.txt"
& $exe map --server $Server --share $Share --port $Port --user $User | Out-Null
"reading"
$end = (Get-Date).AddSeconds($Seconds)
while ((Get-Date) -lt $end) {
	"{0:HH:mm:ss} {1}" -f (Get-Date), ([IO.File]::ReadAllText($file).Trim())
	Start-Sleep -Milliseconds 1000
}
"done"
