$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force C:\sbx | Out-Null
Start-Transcript -Path C:\sbx\firstboot.log -Append
Write-Output "firstboot start $(Get-Date -Format o)"

$msi = Get-PSDrive -PSProvider FileSystem | ForEach-Object { Join-Path $_.Root 'virtio-win-gt-x64.msi' } | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($msi) {
  $p = Start-Process msiexec.exe -ArgumentList @('/i', "`"$msi`"", '/qn', '/norestart', '/l*v', 'C:\sbx\virtio-gt.log') -Wait -PassThru
  Write-Output "virtio-gt $msi exit $($p.ExitCode)"
}
$qga = Get-PSDrive -PSProvider FileSystem | ForEach-Object { Join-Path $_.Root 'guest-agent\qemu-ga-x86_64.msi' } | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($qga) {
  $p = Start-Process msiexec.exe -ArgumentList @('/i', "`"$qga`"", '/qn', '/norestart', '/l*v', 'C:\sbx\qemu-ga.log') -Wait -PassThru
  Write-Output "qemu-ga $qga exit $($p.ExitCode)"
}
Set-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\W32Time\Parameters' -Name Type -Value NoSync
Write-Output "windows time: $((Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\W32Time\Parameters').Type)"

powercfg /change standby-timeout-ac 0
powercfg /change monitor-timeout-ac 0
powercfg /hibernate off
Set-ExecutionPolicy -Scope LocalMachine RemoteSigned -Force
$au = Get-ItemProperty 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU' -ErrorAction SilentlyContinue
Write-Output "automatic updates: NoAutoUpdate=$($au.NoAutoUpdate)"

$cap = Get-WindowsCapability -Online -Name 'OpenSSH.Server*'
Write-Output "openssh capability: $($cap.Name) $($cap.State)"
if ($cap.State -ne 'Installed') {
  Add-WindowsCapability -Online -Name $cap.Name | Out-String | Write-Output
}

$keys = Join-Path $PSScriptRoot 'administrators_authorized_keys'
New-Item -ItemType Directory -Force C:\ProgramData\ssh | Out-Null
Copy-Item $keys C:\ProgramData\ssh\administrators_authorized_keys -Force
icacls.exe C:\ProgramData\ssh\administrators_authorized_keys /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Write-Output
New-Item -Path 'HKLM:\SOFTWARE\OpenSSH' -Force | Out-Null
New-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -Value 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' -PropertyType String -Force | Out-Null
Set-Service sshd -StartupType Automatic
Start-Service sshd
if (-not (Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue)) {
  New-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -DisplayName 'OpenSSH Server (sshd)' -Enabled True -Direction Inbound -Protocol TCP -Action Allow -LocalPort 22 | Out-Null
}
Set-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -Profile Any
Get-Service sshd | Out-String | Write-Output
Write-Output "firstboot done $(Get-Date -Format o)"
Set-Content C:\sbx\firstboot.done (Get-Date -Format o)
Stop-Transcript
