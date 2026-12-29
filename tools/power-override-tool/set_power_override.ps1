param(
    [ValidateSet(60,65,70,75,80,85,90,95,100,105,110,115,120,125)]
    [int]$Watts = 100
)
$ErrorActionPreference = 'Stop'
$toolDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$rom = Join-Path $toolDir ("roms\205176_mod_{0}w.rom" -f $Watts)
if (-not (Test-Path $rom)) { throw "ROM file not found: $rom" }

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Run this script as Administrator."
}

$cls = 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}'
$key = Get-ChildItem $cls -ErrorAction SilentlyContinue | Where-Object {
    $p = Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue
    $p.MatchingDeviceId -match 'ven_10de&dev_1ba1'
} | Select-Object -First 1
if (-not $key) { throw "GTX 1070 (10DE:1BA1) driver key not found." }

$keyPath = $key.PSPath
$subKey = "SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\$($key.PSChildName)"
$backupDir = Join-Path $toolDir 'backups'
New-Item -ItemType Directory -Force -Path $backupDir | Out-Null
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$regPath = "HKLM\$subKey"
& reg.exe export $regPath (Join-Path $backupDir "driver_key_$stamp.reg") /y | Out-Null

$bytes = [IO.File]::ReadAllBytes($rom)
New-ItemProperty -Path $keyPath -Name 'vbios' -PropertyType Binary -Value ([byte[]]$bytes) -Force | Out-Null

$base = [Microsoft.Win32.Registry]::LocalMachine
$k = $base.OpenSubKey($subKey, $true)
if ($k) { $k.Flush(); $k.Close() }

$sha = [Security.Cryptography.SHA256]::Create().ComputeHash([byte[]]$bytes)
$hex = ($sha | ForEach-Object { $_.ToString('x2') }) -join ''
Write-Host "Driver key : $keyPath"
Write-Host "ROM        : $rom ($($bytes.Length) bytes)"
Write-Host "SHA256     : $hex"
Write-Host "Registry 'vbios' updated. Reboot Windows to apply the $Watts W TDP override."
Write-Host "Fallback (EEPROM) should be the signed 90W ROM; if the override is removed or ignored the card runs 90W."
