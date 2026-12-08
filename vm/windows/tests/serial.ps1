param([string]$Port = '\\.\Global\org.remowt.agent', [int]$Seconds = 15)
$ErrorActionPreference = 'Stop'
Get-PnpDevice -PresentOnly | Where-Object { $_.FriendlyName -like '*VirtIO Serial*' } | ForEach-Object { "{0} {1} {2}" -f $_.Status, $_.FriendlyName, $_.InstanceId }
Get-CimInstance Win32_PnPSignedDriver | Where-Object { $_.DeviceName -like '*VirtIO Serial*' } | ForEach-Object { "driver {0} {1}" -f $_.DriverVersion, $_.InfName }
Add-Type -Namespace Sbx -Name Native -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern Microsoft.Win32.SafeHandles.SafeFileHandle CreateFile(string name, uint access, uint share, System.IntPtr security, uint disposition, uint flags, System.IntPtr template);
'@
$handle = [Sbx.Native]::CreateFile($Port, [uint32]3221225472, 0, [IntPtr]::Zero, 3, 0, [IntPtr]::Zero)
if ($handle.IsInvalid) { "open $Port failed: {0}" -f [Runtime.InteropServices.Marshal]::GetLastWin32Error(); exit 1 }
"opened $Port"
$stream = New-Object IO.FileStream $handle, ([IO.FileAccess]::ReadWrite), 4096, $false
$hello = [Text.Encoding]::ASCII.GetBytes("guest-hello`n")
$stream.Write($hello, 0, $hello.Length)
$stream.Flush()
"wrote guest-hello"
$buffer = New-Object byte[] 256
$read = $stream.ReadAsync($buffer, 0, $buffer.Length)
if ($read.Wait($Seconds * 1000)) { "read: {0}" -f [Text.Encoding]::ASCII.GetString($buffer, 0, $read.Result).Trim() } else { "read: nothing in $Seconds s" }
$handle.Close()
