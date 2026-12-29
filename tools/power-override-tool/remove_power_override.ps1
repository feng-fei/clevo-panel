$ErrorActionPreference = 'Stop'
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw "Run this script as Administrator." }
$cls = 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}'
$key = Get-ChildItem $cls -ErrorAction SilentlyContinue | Where-Object {
    $p = Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue
    $p.MatchingDeviceId -match 'ven_10de&dev_1ba1'
} | Select-Object -First 1
if (-not $key) { throw "GTX 1070 driver key not found." }
Remove-ItemProperty -Path $key.PSPath -Name 'vbios' -ErrorAction SilentlyContinue
Remove-ItemProperty -Path $key.PSPath -Name 'VixLoaderPreviousEnableGpuFirmware' -ErrorAction SilentlyContinue
$subKey = "SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\$($key.PSChildName)"
$k = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($subKey, $true)
if ($k) { $k.Flush(); $k.Close() }
Write-Host "vbios override removed. Reboot Windows; the card will use its EEPROM (90W fallback)."