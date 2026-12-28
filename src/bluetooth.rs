//! Bluetooth paired-device enumeration (read-only) and Windows Settings launcher.

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BluetoothDevice {
    pub name: String,
    pub address: String,
    pub connected: bool,
}

fn run_powershell(script: &str) -> Option<String> {
    let output = Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Enumerate Bluetooth devices paired in Windows (BTHPORT registry) and mark
/// devices that currently have a connected PnP child as connected.
pub fn devices() -> Vec<BluetoothDevice> {
    let script = r#"
[Console]::OutputEncoding=[Text.Encoding]::UTF8
$ErrorActionPreference='SilentlyContinue'
$root='HKLM:\SYSTEM\CurrentControlSet\Services\BTHPORT\Parameters\Devices'
$okPnp = @()
foreach($p in Get-PnpDevice -Class Bluetooth -ErrorAction SilentlyContinue){
  if($p.Status -eq 'OK' -and $p.InstanceId -match 'DEV_([0-9A-Fa-f]{12})'){
    $okPnp += $Matches[1].ToUpper()
  }
}
foreach($k in Get-ChildItem $root -ErrorAction SilentlyContinue){
  $mac=$k.PSChildName.ToUpper()
  if($mac.Length -ne 12){ continue }
  $bytes=(Get-ItemProperty -Path $k.PSPath -Name Name -ErrorAction SilentlyContinue).Name
  if($null -eq $bytes){ continue }
  $chars=@()
  foreach($b in $bytes){
    if($b -ge 32 -and $b -le 126){ $chars += [char]$b }
  }
  $name=(-join $chars).Trim()
  if([string]::IsNullOrWhiteSpace($name)){ continue }
  $addr=$mac.Substring(0,2)+':'+$mac.Substring(2,2)+':'+$mac.Substring(4,2)+':'+$mac.Substring(6,2)+':'+$mac.Substring(8,2)+':'+$mac.Substring(10,2)
  $conn= if($okPnp -contains $mac){ '1' } else { '0' }
  Write-Output ("BT`t" + $name + "`t" + $addr + "`t" + $conn)
}
"#;
    let Some(text) = run_powershell(script) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_start_matches('﻿');
        if !line.starts_with("BT\t") {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 4 {
            continue;
        }
        out.push(BluetoothDevice {
            name: parts[1].trim().to_string(),
            address: parts[2].trim().to_string(),
            connected: parts[3].trim() == "1",
        });
    }
    out.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

/// Open the Windows Bluetooth device management page.
pub fn open_settings() -> Result<(), String> {
    Command::new("explorer.exe")
        .arg("ms-settings:bluetooth")
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法打开 Windows 蓝牙设置：{e}"))
}
