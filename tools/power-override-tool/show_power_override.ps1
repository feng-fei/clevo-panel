$ErrorActionPreference = 'SilentlyContinue'
$toolDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$cls = 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}'
$key = Get-ChildItem $cls | Where-Object {
    $p = Get-ItemProperty $_.PSPath
    $p.MatchingDeviceId -match 'ven_10de&dev_1ba1'
} | Select-Object -First 1
Write-Host "Driver key: $($key.PSPath)"
$p = Get-ItemProperty -Path $key.PSPath -Name 'vbios'
if ($p.vbios) {
    $bytes = [byte[]]$p.vbios
    $sha = [Security.Cryptography.SHA256]::Create().ComputeHash($bytes)
    $hex = ($sha | ForEach-Object { $_.ToString('x2') }) -join ''
    Write-Host "Override stored: $($bytes.Length) bytes, SHA256 $hex"
    $match = Get-ChildItem (Join-Path $toolDir 'roms') -Filter '*.rom' | ForEach-Object {
        $h = (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower()
        if ($h -eq $hex) { $_.Name }
    }
    if ($match) { Write-Host "Matches ROM   : $match" } else { Write-Host "No matching ROM in roms\ (custom/other file)" }
} else {
    Write-Host "No 'vbios' override stored (card uses EEPROM)."
}
if ($p.EnableGpuFirmware -ne $null) { Write-Host "EnableGpuFirmware: $($p.EnableGpuFirmware)" }
Write-Host "--- nvidia-smi ---"
& nvidia-smi --query-gpu=name,vbios_version,power.draw,power.default_limit,power.max_limit,enforced.power.limit,pstate --format=csv 2>&1 | ForEach-Object { Write-Host $_ }