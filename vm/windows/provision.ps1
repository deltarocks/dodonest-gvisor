param([switch]$WinFsp, [switch]$BuildTools, [switch]$Rust, [string]$DataDisk = '')
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
New-Item -ItemType Directory -Force C:\sbx\dl | Out-Null
Start-Transcript -Path C:\sbx\provision.log -Append
function Step($name) { Write-Output "== $name $(Get-Date -Format o)" }

if ($DataDisk -ne '') {
  Step "data disk $DataDisk as a Dev Drive"
  $disk = Get-Disk | Where-Object PartitionStyle -eq 'RAW' | Select-Object -First 1
  if ($disk) {
    Initialize-Disk -Number $disk.Number -PartitionStyle GPT
    New-Partition -DiskNumber $disk.Number -UseMaximumSize -DriveLetter $DataDisk | Out-Null
    Format-Volume -DriveLetter $DataDisk -DevDrive -NewFileSystemLabel data -Confirm:$false -Force | Format-Table DriveLetter, FileSystem, Size | Out-String | Write-Output
  }
  fsutil devdrv query "${DataDisk}:" | Write-Output
}

if ($WinFsp) {
  Step 'winfsp'
  $rel = Invoke-RestMethod -UseBasicParsing https://api.github.com/repos/winfsp/winfsp/releases/latest
  $asset = $rel.assets | Where-Object { $_.name -like '*.msi' } | Select-Object -First 1
  Invoke-WebRequest -UseBasicParsing $asset.browser_download_url -OutFile C:\sbx\dl\winfsp.msi
  $p = Start-Process msiexec.exe -ArgumentList @('/i', 'C:\sbx\dl\winfsp.msi', '/qn', '/norestart') -Wait -PassThru
  Write-Output "winfsp $($rel.tag_name) exit $($p.ExitCode)"
  Set-Service VirtioFsSvc -StartupType Automatic
  Start-Service VirtioFsSvc
}

if ($BuildTools) {
  Step 'build tools'
  Invoke-WebRequest -UseBasicParsing https://aka.ms/vs/17/release/vs_BuildTools.exe -OutFile C:\sbx\dl\vs_BuildTools.exe
  $p = Start-Process C:\sbx\dl\vs_BuildTools.exe -ArgumentList @('--quiet', '--wait', '--norestart', '--nocache', '--add', 'Microsoft.VisualStudio.Workload.VCTools', '--includeRecommended') -Wait -PassThru
  Write-Output "build tools exit $($p.ExitCode)"
}

if ($Rust) {
  Step 'rustup'
  $rustRoot = 'C:\rust'
  $rustupHome = Join-Path $rustRoot 'rustup'
  $cargoHome = Join-Path $rustRoot 'cargo'
  $bin = Join-Path $cargoHome 'bin'
  New-Item -ItemType Directory -Force $rustRoot | Out-Null
  icacls.exe $rustRoot /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX' | Write-Output
  if ($LASTEXITCODE -ne 0) { throw "icacls $rustRoot exit $LASTEXITCODE" }
  [Environment]::SetEnvironmentVariable('RUSTUP_HOME', $rustupHome, 'Machine')
  $env:RUSTUP_HOME = $rustupHome
  $env:CARGO_HOME = $cargoHome
  Invoke-WebRequest -UseBasicParsing https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe -OutFile C:\sbx\dl\rustup-init.exe
  $p = Start-Process C:\sbx\dl\rustup-init.exe -ArgumentList @('-y', '--profile', 'minimal', '--default-toolchain', 'stable', '--no-modify-path') -Wait -PassThru -NoNewWindow
  Write-Output "rustup exit $($p.ExitCode)"
  $environment = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
  $path = (Get-Item $environment).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
  if (($path -split ';') -notcontains $bin) {
    Set-ItemProperty $environment -Name Path -Value ($path.TrimEnd(';') + ";$bin") -Type ExpandString
  }
  & (Join-Path $bin 'rustc.exe') -V | Write-Output
}

Step 'done'
Stop-Transcript
