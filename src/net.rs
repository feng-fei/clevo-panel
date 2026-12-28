#![allow(dead_code)]
//! Network adapter enumeration and control (Windows PowerShell, hidden + UTF-8).
//!
//! - Enumeration runs one hidden PowerShell 5.1 process:
//!   Get-NetAdapter / Get-NetIPAddress / Get-NetRoute / Get-NetIPInterface /
//!   Get-DnsClientServerAddress / Get-NetAdapterStatistics plus `netsh wlan show interfaces`.
//!   All numeric/CIM properties are emitted with an ASCII `|` delimiter and escaped
//!   strings, so parsing does not depend on localized labels (except SSID/signal values,
//!   which are parsed from the percentage value and the exact `SSID` label).
//! - Control uses Enable-NetAdapter / Disable-NetAdapter via a hidden elevated
//!   PowerShell (`-Command`, CREATE_NO_WINDOW, stdin null). After the cmdlet returns,
//!   the script polls the adapter's AdminStatus for up to 8 s and reports the final
//!   state; set_adapter_enabled() returns a Chinese error if the desired state is not
//!   reached.
//! - Only visible adapters (`Get-NetAdapter`, no `-IncludeHidden`) are enumerated:
//!   physical NICs plus installed virtual adapters (Oray / NVIDIA / VPN / Hyper-V ...),
//!   excluding WAN Miniport / Teredo / kernel-debug pseudo interfaces.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const QUERY_TIMEOUT: Duration = Duration::from_secs(25);
const SET_TIMEOUT: Duration = Duration::from_secs(25);
const VERIFY_SECONDS: u64 = 8;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetAdapter {
    pub name: String,
    pub description: String,
    pub status: String,
    pub is_up: bool,
    pub admin_up: bool,
    pub mac: String,
    pub link_speed: String,
    pub ipv4: Vec<String>,
    pub ipv6: Vec<String>,
    pub gateways: Vec<String>,
    pub dns: Vec<String>,
    pub dhcp: bool,
    pub rx_bytes: Option<u64>,
    pub tx_bytes: Option<u64>,
    pub wireless: bool,
    pub ssid: Option<String>,
    pub signal_pct: Option<u8>,
}

// ---------------------------------------------------------------------------
// Hidden PowerShell runner (bounded wait, concurrent pipe draining, UTF-8)
// ---------------------------------------------------------------------------

fn run_powershell(script: &str, timeout: Duration) -> Result<String, String> {
    let mut child = Command::new("powershell.exe")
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
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("无法启动 PowerShell：{e}"))?;

    let stdout_reader = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_reader = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let started = Instant::now();
    let mut timed_out = false;
    let mut wait_error: Option<String> = None;
    let mut exit_status = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                wait_error = Some(format!("等待 PowerShell 退出失败：{e}"));
                break;
            }
        }
    }

    let stdout_bytes = stdout_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if let Some(err) = wait_error {
        return Err(err);
    }
    if timed_out {
        return Err(format!("PowerShell 执行超时（{} 秒）", timeout.as_secs()));
    }
    let Some(status) = exit_status else {
        return Err("PowerShell 未返回退出状态".to_string());
    };
    let stdout = String::from_utf8_lossy(&stdout_bytes)
        .trim_start_matches('\u{feff}')
        .to_string();

    if status.success() {
        return Ok(stdout);
    }
    if let Some(message) = stdout
        .lines()
        .find_map(|line| line.trim_end_matches('\r').strip_prefix("ERR|"))
    {
        let message = message.trim();
        if !message.is_empty() {
            return Err(message.to_string());
        }
    }
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else {
        stdout.trim().to_string()
    };
    if detail.is_empty() {
        Err(format!(
            "PowerShell 执行失败（退出码 {}）",
            status.code().unwrap_or(-1)
        ))
    } else {
        Err(format!("PowerShell 执行失败：{detail}"))
    }
}

// ---------------------------------------------------------------------------
// Enumeration script (read-only)
// ---------------------------------------------------------------------------

const ADAPTERS_SCRIPT: &str = r#"
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$ErrorActionPreference = 'Stop'
function Esc($v) {
  if ($null -eq $v) { return '' }
  $s = [string]$v
  $s = $s.Replace('\', '\\')
  $s = $s.Replace('|', '\p')
  return ($s -replace '[\r\n\t]+', ' ')
}
try {
  $adapters = @(Get-NetAdapter)
  try { $stats = @(Get-NetAdapterStatistics -ErrorAction SilentlyContinue) } catch { $stats = @() }
  try { $ips = @(Get-NetIPAddress -ErrorAction SilentlyContinue) } catch { $ips = @() }
  try { $routes = @(Get-NetRoute -ErrorAction SilentlyContinue) } catch { $routes = @() }
  try { $ifaces = @(Get-NetIPInterface -AddressFamily IPv4 -ErrorAction SilentlyContinue) } catch { $ifaces = @() }
  try { $dns = @(Get-DnsClientServerAddress -ErrorAction SilentlyContinue) } catch { $dns = @() }
  $wlan = @()
  try { $wlan = @(& netsh wlan show interfaces 2>$null) } catch { $wlan = @() }

  $statsByName = @{}
  foreach ($s in $stats) {
    if ($null -ne $s.Name) { $statsByName[[string]$s.Name] = $s }
  }

  foreach ($a in $adapters) {
    $idx = [int]$a.InterfaceIndex
    $st = $statsByName[[string]$a.Name]
    $rx = ''
    $tx = ''
    if ($null -ne $st) {
      if ($null -ne $st.ReceivedBytes) { $rx = [string]$st.ReceivedBytes }
      if ($null -ne $st.SentBytes) { $tx = [string]$st.SentBytes }
    }
    $adminUp = if ([int]$a.AdminStatus -eq 1) { '1' } else { '0' }
    $isUp = if ([int]$a.InterfaceOperationalStatus -eq 1) { '1' } else { '0' }
    $wireless = if (([int]$a.InterfaceType -eq 71) -or ([int]$a.NdisPhysicalMedium -eq 9)) { '1' } else { '0' }
    Write-Output ("ADAPTER|$idx|" + (Esc $a.InterfaceGuid) + "|" + (Esc $a.Name) + "|" + (Esc $a.InterfaceDescription) + "|" + (Esc $a.Status) + "|$adminUp|$isUp|" + (Esc $a.MacAddress) + "|" + (Esc $a.LinkSpeed) + "|$wireless|$rx|$tx")
  }

  foreach ($ip in $ips) {
    Write-Output ("IP|" + [int]$ip.InterfaceIndex + "|" + (Esc $ip.IPAddress) + "|" + [int]$ip.PrefixLength + "|" + [int]$ip.AddressState)
  }

  foreach ($r in $routes) {
    if ($r.DestinationPrefix -eq '0.0.0.0/0' -or $r.DestinationPrefix -eq '::/0') {
      Write-Output ("ROUTE|" + [int]$r.InterfaceIndex + "|" + (Esc $r.DestinationPrefix) + "|" + (Esc $r.NextHop))
    }
  }

  foreach ($i in $ifaces) {
    Write-Output ("DHCP|" + [int]$i.InterfaceIndex + "|" + [string]$i.Dhcp)
  }

  foreach ($d in $dns) {
    $idx = [int]$d.InterfaceIndex
    foreach ($s in @($d.ServerAddresses)) {
      if ($null -ne $s -and [string]$s -ne '') {
        Write-Output ("DNS|$idx|" + (Esc $s))
      }
    }
  }

  foreach ($line in $wlan) {
    Write-Output ("WLAN|" + (Esc $line))
  }
} catch {
  $msg = ([string]$_.Exception.Message) -replace "[\r\n\t]+", ' '
  Write-Output ("ERR|" + $msg)
  exit 1
}
"#;

// ---------------------------------------------------------------------------
// Control script (Enable/Disable + poll final admin state up to 8 s)
// ---------------------------------------------------------------------------

const SET_ADAPTER_SCRIPT: &str = r#"
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$ErrorActionPreference = 'Stop'
$name = __ADAPTER_NAME__
$wantEnabled = __WANT_ENABLED__
try {
  $adapter = Get-NetAdapter -Name $name -ErrorAction Stop | Select-Object -First 1
  if ($null -eq $adapter) { throw ("未找到网卡「" + $name + "」") }
  $wasEnabled = ([int]$adapter.AdminStatus -eq 1)
  if ($wasEnabled -ne $wantEnabled) {
    if ($wantEnabled) {
      Enable-NetAdapter -Name $name -Confirm:$false -ErrorAction Stop
    } else {
      Disable-NetAdapter -Name $name -Confirm:$false -ErrorAction Stop
    }
  }
  $deadline = [DateTime]::UtcNow.AddSeconds(__VERIFY_SECONDS__)
  $ok = $false
  $status = [string]$adapter.Status
  while ($true) {
    $cur = Get-NetAdapter -Name $name -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -ne $cur) {
      $status = [string]$cur.Status
      $admin = [int]$cur.AdminStatus
      if (($wantEnabled -and $admin -eq 1) -or ((-not $wantEnabled) -and $admin -eq 2)) {
        $ok = $true
        break
      }
    }
    if ([DateTime]::UtcNow -ge $deadline) { break }
    Start-Sleep -Milliseconds 250
  }
  if ($ok) {
    Write-Output ("SETADAPTER|1|" + $status)
  } else {
    Write-Output ("SETADAPTER|0|" + $status)
  }
} catch {
  $msg = ([string]$_.Exception.Message) -replace "[\r\n\t]+", ' '
  Write-Output ("ERR|" + $msg)
  exit 1
}
"#;

// ---------------------------------------------------------------------------
// Parsing helpers
// ---------------------------------------------------------------------------

/// PowerShell-side `Esc` escapes backslashes as `\\` and pipes as `\p`, and
/// flattens CR/LF/TAB to spaces. Undo that here.
fn unescape_field(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('p') => out.push('|'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn split_fields(line: &str) -> Vec<String> {
    line.split('|').map(unescape_field).collect()
}

fn normalize_guid(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn parse_opt_u64(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    s.parse::<u64>().ok()
}

fn parse_dhcp_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "enabled" | "on"
    )
}

fn is_preferred_state(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "4" | "preferred"
    )
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.iter().any(|v| v.eq_ignore_ascii_case(&value)) {
        list.push(value);
    }
}

fn ps_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "''"))
}

struct AdapterBuilder {
    if_index: u32,
    guid: String,
    adapter: NetAdapter,
}

#[derive(Debug, Default, PartialEq)]
struct WlanBlock {
    name: String,
    guid: String,
    ssid: Option<String>,
    signal_pct: Option<u8>,
}

fn is_wlan_name_label(label: &str) -> bool {
    label.eq_ignore_ascii_case("name") || label == "名称" || label == "名稱"
}

fn parse_signal_percent(value: &str) -> Option<u8> {
    let v = value.trim();
    let number = v.strip_suffix('%')?.trim();
    let pct: u32 = number.parse().ok()?;
    if pct <= 100 {
        Some(pct as u8)
    } else {
        None
    }
}

fn parse_wlan_blocks(lines: &[String]) -> Vec<WlanBlock> {
    let mut blocks = Vec::new();
    let mut cur = WlanBlock::default();
    let mut active = false;

    fn has_content(b: &WlanBlock) -> bool {
        !b.name.is_empty() || !b.guid.is_empty() || b.ssid.is_some() || b.signal_pct.is_some()
    }

    for raw in lines {
        let line = raw.trim_end_matches(['\r', '\n']);
        let Some((label, value)) = line.split_once(':') else {
            continue;
        };
        let label = label.trim();
        let value = value.trim();
        if label.is_empty() {
            continue;
        }
        if is_wlan_name_label(label) {
            if active && has_content(&cur) {
                blocks.push(std::mem::take(&mut cur));
            }
            cur.name = value.to_string();
            active = true;
            continue;
        }
        if label.eq_ignore_ascii_case("guid") {
            if active && !cur.guid.is_empty() {
                blocks.push(std::mem::take(&mut cur));
            }
            cur.guid = normalize_guid(value);
            active = true;
            continue;
        }
        // Exact `SSID` label only: never confuse it with `AP BSSID` or `Profile`.
        if label.eq_ignore_ascii_case("ssid") {
            if !value.is_empty() {
                cur.ssid = Some(value.to_string());
                active = true;
            }
            continue;
        }
        // Signal labels are localized, so parse any percentage value (the only
        // percentage field in `netsh wlan show interfaces`).
        if let Some(pct) = parse_signal_percent(value) {
            cur.signal_pct = Some(pct);
            active = true;
        }
    }
    if active && has_content(&cur) {
        blocks.push(cur);
    }
    blocks.retain(|b| !b.guid.is_empty() || !b.name.is_empty() || b.ssid.is_some());
    blocks
}

fn attach_wlan_info(builders: &mut [AdapterBuilder], wlan_lines: &[String]) {
    let blocks = parse_wlan_blocks(wlan_lines);
    let up_wireless: Vec<usize> = builders
        .iter()
        .enumerate()
        .filter(|(_, b)| b.adapter.wireless && b.adapter.is_up)
        .map(|(i, _)| i)
        .collect();
    let mut matched_any = false;

    for block in &blocks {
        let Some(ssid) = block.ssid.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let by_guid = if block.guid.is_empty() {
            None
        } else {
            builders
                .iter()
                .position(|b| !b.guid.is_empty() && b.guid == block.guid)
        };
        let target = by_guid.or_else(|| {
            if block.name.is_empty() {
                None
            } else {
                builders
                    .iter()
                    .position(|b| b.adapter.name == block.name)
            }
        });
        if let Some(i) = target {
            let a = &mut builders[i].adapter;
            if a.wireless && a.is_up {
                a.ssid = Some(ssid.to_string());
                a.signal_pct = block.signal_pct;
                matched_any = true;
            }
        }
    }

    // Locale fallback: if neither GUID nor Name labels were recognizable and
    // exactly one wireless adapter is up with a single connected SSID block.
    if !matched_any && up_wireless.len() == 1 {
        if let Some(block) = blocks
            .iter()
            .find(|b| b.ssid.as_deref().is_some_and(|s| !s.is_empty()))
        {
            let i = up_wireless[0];
            builders[i].adapter.ssid = block.ssid.clone();
            builders[i].adapter.signal_pct = block.signal_pct;
        }
    }
}

fn parse_adapters_output(output: &str) -> Vec<NetAdapter> {
    let mut builders: Vec<AdapterBuilder> = Vec::new();
    let mut wlan_lines: Vec<String> = Vec::new();

    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("WLAN|") {
            wlan_lines.push(unescape_field(rest));
            continue;
        }
        let fields = split_fields(line);
        let Some(tag) = fields.first().map(String::as_str) else {
            continue;
        };
        match tag {
            "ADAPTER" => {
                if fields.len() < 13 {
                    continue;
                }
                let Ok(if_index) = fields[1].trim().parse::<u32>() else {
                    continue;
                };
                let guid = normalize_guid(&fields[2]);
                let name = fields[3].clone();
                let description = fields[4].clone();
                let status = fields[5].clone();
                let admin_up = fields[6].trim() == "1";
                let is_up =
                    fields[7].trim() == "1" || status.eq_ignore_ascii_case("up");
                let mac = fields[8].clone();
                let link_speed = fields[9].clone();
                let wireless = fields[10].trim() == "1";
                let rx_bytes = parse_opt_u64(&fields[11]);
                let tx_bytes = parse_opt_u64(&fields[12]);
                builders.push(AdapterBuilder {
                    if_index,
                    guid,
                    adapter: NetAdapter {
                        name,
                        description,
                        status,
                        is_up,
                        admin_up,
                        mac,
                        link_speed,
                        ipv4: Vec::new(),
                        ipv6: Vec::new(),
                        gateways: Vec::new(),
                        dns: Vec::new(),
                        dhcp: false,
                        rx_bytes,
                        tx_bytes,
                        wireless,
                        ssid: None,
                        signal_pct: None,
                    },
                });
            }
            "IP" => {
                // IP|ifIndex|address|prefixLength|addressState
                if fields.len() < 5 {
                    continue;
                }
                let Ok(if_index) = fields[1].trim().parse::<u32>() else {
                    continue;
                };
                let address = fields[2].trim();
                let prefix = fields[3].trim();
                let state = fields[4].trim();
                // AddressState=4 (Preferred) keeps active addresses and omits
                // tentative APIPA / deprecated temporary IPv6 duplicates.
                if !is_preferred_state(state) || address.is_empty() || prefix.is_empty() {
                    continue;
                }
                if let Some(b) = builders.iter_mut().find(|b| b.if_index == if_index) {
                    let cidr = format!("{address}/{prefix}");
                    if address.contains(':') {
                        push_unique(&mut b.adapter.ipv6, cidr);
                    } else {
                        push_unique(&mut b.adapter.ipv4, cidr);
                    }
                }
            }
            "ROUTE" => {
                // ROUTE|ifIndex|destinationPrefix|nextHop (script emits defaults only)
                if fields.len() < 4 {
                    continue;
                }
                let Ok(if_index) = fields[1].trim().parse::<u32>() else {
                    continue;
                };
                let destination = fields[2].trim();
                let next_hop = fields[3].trim();
                if destination != "0.0.0.0/0" && destination != "::/0" {
                    continue;
                }
                if next_hop.is_empty() || next_hop == "0.0.0.0" || next_hop == "::" {
                    continue;
                }
                if let Some(b) = builders.iter_mut().find(|b| b.if_index == if_index) {
                    push_unique(&mut b.adapter.gateways, next_hop.to_string());
                }
            }
            "DNS" => {
                // DNS|ifIndex|serverAddress
                if fields.len() < 3 {
                    continue;
                }
                let Ok(if_index) = fields[1].trim().parse::<u32>() else {
                    continue;
                };
                let server = fields[2].trim();
                if server.is_empty() {
                    continue;
                }
                if let Some(b) = builders.iter_mut().find(|b| b.if_index == if_index) {
                    push_unique(&mut b.adapter.dns, server.to_string());
                }
            }
            "DHCP" => {
                // DHCP|ifIndex|Enabled|Disabled
                if fields.len() < 3 {
                    continue;
                }
                let Ok(if_index) = fields[1].trim().parse::<u32>() else {
                    continue;
                };
                let value = fields[2].trim();
                if let Some(b) = builders.iter_mut().find(|b| b.if_index == if_index) {
                    b.adapter.dhcp = parse_dhcp_flag(value);
                }
            }
            _ => {}
        }
    }

    attach_wlan_info(&mut builders, &wlan_lines);
    builders.into_iter().map(|b| b.adapter).collect()
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Enumerate all visible network adapters with IP configuration and traffic
/// counters. Returns an empty Vec if enumeration fails.
pub fn adapters() -> Vec<NetAdapter> {
    match run_powershell(ADAPTERS_SCRIPT, QUERY_TIMEOUT) {
        Ok(output) => parse_adapters_output(&output),
        Err(_) => Vec::new(),
    }
}

fn action_word(enabled: bool) -> &'static str {
    if enabled {
        "启用"
    } else {
        "禁用"
    }
}

fn format_set_error(name: &str, enabled: bool, detail: &str) -> String {
    let detail = detail.trim();
    let detail = if detail.is_empty() { "未知错误" } else { detail };
    let lower = detail.to_ascii_lowercase();
    let hint = if lower.contains("access is denied")
        || detail.contains("拒绝访问")
        || lower.contains("requires elevation")
    {
        "（请确认本程序以管理员身份运行）"
    } else if lower.contains("no msft_netadapter")
        || detail.contains("未找到")
        || lower.contains("not found")
    {
        "（请确认网卡名称是否正确）"
    } else {
        ""
    };
    format!("{}网卡「{}」失败：{}{}", action_word(enabled), name, detail, hint)
}

fn parse_set_output(output: &str) -> Option<(bool, String)> {
    for line in output.lines() {
        let line = line.trim_end_matches('\r');
        let Some(rest) = line.strip_prefix("SETADAPTER|") else {
            continue;
        };
        let mut parts = rest.splitn(2, '|');
        let ok = parts.next()?.trim() == "1";
        let status = parts.next().unwrap_or("").trim().to_string();
        return Some((ok, status));
    }
    None
}

/// Enable or disable a network adapter by its Windows interface name
/// (for example `WLAN` or `以太网`). Requires an elevated process.
///
/// The PowerShell helper waits for the adapter's administrative state and
/// polls for up to 8 seconds before reporting failure (Chinese error text).
pub fn set_adapter_enabled(name: &str, enabled: bool) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("设置网卡失败：网卡名称不能为空".to_string());
    }
    let script = SET_ADAPTER_SCRIPT
        .replace("__VERIFY_SECONDS__", &VERIFY_SECONDS.to_string())
        .replace("__WANT_ENABLED__", if enabled { "$true" } else { "$false" })
        .replace("__ADAPTER_NAME__", &ps_quote(name));

    let output = run_powershell(&script, SET_TIMEOUT)
        .map_err(|e| format_set_error(name, enabled, &e))?;

    match parse_set_output(&output) {
        Some((true, _)) => Ok(()),
        Some((false, status)) => {
            let status = if status.is_empty() { "未知" } else { &status };
            Err(format!(
                "{}网卡「{}」失败：等待最多 {} 秒后状态仍为 {}，未达到预期管理状态",
                action_word(enabled),
                name,
                VERIFY_SECONDS,
                status
            ))
        }
        None => Err(format_set_error(name, enabled, "PowerShell 未返回网卡状态")),
    }
}

// ---------------------------------------------------------------------------
// Unit tests (parsing / quoting only; no system changes)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn field(raw: &str) -> String {
        unescape_field(raw)
    }

    #[test]
    fn field_escape_roundtrip() {
        assert_eq!(field(r"plain"), "plain");
        assert_eq!(field(r"a\pb"), "a|b");
        assert_eq!(field(r"a\\b"), r"a\b");
        assert_eq!(field(r"a\\pb"), r"a\pb");
    }

    #[test]
    fn powershell_single_quote_escapes_apostrophes() {
        assert_eq!(ps_quote("以太网"), "'以太网'");
        assert_eq!(ps_quote("O'Brien NIC"), "'O''Brien NIC'");
        assert_eq!(ps_quote("a'b'c"), "'a''b''c'");
    }

    #[test]
    fn parses_adapters_and_network_details() {
        let sample = concat!(
            "ADAPTER|18|{FBC6CD59-0469-435A-B938-4C45A9C24278}|WLAN|Intel(R) Wireless-AC 9260 160MHz|Up|1|1|94-B8-6D-86-C2-ED|1.7 Gbps|1|12345|67890\n",
            "ADAPTER|17|{FAB4B0DD-4672-4F06-9604-4B8BA9DD9720}|以太网|Realtek PCIe GbE Family Controller|Disconnected|1|0|80-FA-5B-5A-9D-D7|0 bps|0|0|0\n",
            "IP|18|172.28.10.142|24|4\n",
            "IP|18|169.254.1.2|16|1\n",
            "IP|18|fe80::1%18|64|4\n",
            "IP|18|fd45:f05e:d313::1|64|4\n",
            "IP|18|fd45::dead|64|3\n",
            "IP|17|169.254.92.96|16|1\n",
            "ROUTE|18|0.0.0.0/0|172.28.10.1\n",
            "ROUTE|18|::/0|fe80::50d9:10ff:fee1:e02b\n",
            "ROUTE|18|192.168.0.0/24|172.28.10.1\n",
            "DHCP|18|Enabled\n",
            "DHCP|17|Enabled\n",
            "DNS|18|172.28.10.1\n",
            "DNS|18|fd45:f05e:d313::1\n",
            "DNS|18|172.28.10.1\n",
            "WLAN|    Name                        : WLAN\n",
            "WLAN|    GUID                        : fbc6cd59-0469-435a-b938-4c45a9c24278\n",
            "WLAN|    State                       : connected\n",
            "WLAN|    SSID                        : JOJO_5G\n",
            "WLAN|    AP BSSID                    : 36:ca:81:7d:eb:7b\n",
            "WLAN|    Signal                      : 99% \n",
        );
        let list = parse_adapters_output(sample);
        assert_eq!(list.len(), 2);

        let wlan = &list[0];
        assert_eq!(wlan.name, "WLAN");
        assert_eq!(wlan.description, "Intel(R) Wireless-AC 9260 160MHz");
        assert_eq!(wlan.status, "Up");
        assert!(wlan.is_up);
        assert!(wlan.admin_up);
        assert_eq!(wlan.mac, "94-B8-6D-86-C2-ED");
        assert_eq!(wlan.link_speed, "1.7 Gbps");
        assert_eq!(wlan.ipv4, vec!["172.28.10.142/24"]);
        assert_eq!(wlan.ipv6, vec!["fe80::1%18/64", "fd45:f05e:d313::1/64"]);
        assert_eq!(
            wlan.gateways,
            vec!["172.28.10.1", "fe80::50d9:10ff:fee1:e02b"]
        );
        assert_eq!(wlan.dns, vec!["172.28.10.1", "fd45:f05e:d313::1"]);
        assert!(wlan.dhcp);
        assert_eq!(wlan.rx_bytes, Some(12345));
        assert_eq!(wlan.tx_bytes, Some(67890));
        assert!(wlan.wireless);
        assert_eq!(wlan.ssid.as_deref(), Some("JOJO_5G"));
        assert_eq!(wlan.signal_pct, Some(99));

        let eth = &list[1];
        assert_eq!(eth.name, "以太网");
        assert_eq!(eth.description, "Realtek PCIe GbE Family Controller");
        assert_eq!(eth.status, "Disconnected");
        assert!(!eth.is_up);
        assert!(eth.admin_up);
        assert_eq!(eth.mac, "80-FA-5B-5A-9D-D7");
        assert_eq!(eth.link_speed, "0 bps");
        assert!(eth.ipv4.is_empty());
        assert!(eth.ipv6.is_empty());
        assert!(eth.gateways.is_empty());
        assert!(eth.dns.is_empty());
        assert!(eth.dhcp);
        assert_eq!(eth.rx_bytes, Some(0));
        assert_eq!(eth.tx_bytes, Some(0));
        assert!(!eth.wireless);
        assert_eq!(eth.ssid, None);
        assert_eq!(eth.signal_pct, None);
    }

    #[test]
    fn disabled_adapter_and_missing_stats() {
        let sample = concat!(
            "ADAPTER|17|guid|以太网|Realtek|Disabled|0|0|80-FA-5B-5A-9D-D7|0 bps|0||\n",
            "DHCP|17|Disabled\n",
        );
        let list = parse_adapters_output(sample);
        assert_eq!(list.len(), 1);
        let eth = &list[0];
        assert_eq!(eth.status, "Disabled");
        assert!(!eth.admin_up);
        assert!(!eth.is_up);
        assert!(!eth.dhcp);
        assert_eq!(eth.rx_bytes, None);
        assert_eq!(eth.tx_bytes, None);
    }

    #[test]
    fn escaped_pipe_and_backslash_survive_adapter_fields() {
        let sample = r"ADAPTER|5|guid|Name\pOne|Desc\\Two|Up|1|1|AA-BB|1 Gbps|0|1|2";
        let list = parse_adapters_output(sample);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Name|One");
        assert_eq!(list[0].description, r"Desc\Two");
    }

    #[test]
    fn wlan_localized_labels_and_exact_ssid() {
        let lines: Vec<String> = vec![
            "名称                        : WLAN".to_string(),
            "GUID                        : fbc6cd59-0469-435a-b938-4c45a9c24278".to_string(),
            "SSID                        : 测试网络 5G".to_string(),
            "AP BSSID                    : 36:ca:81:7d:eb:7b".to_string(),
            "信号                        : 88%".to_string(),
        ];
        let blocks = parse_wlan_blocks(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].name, "WLAN");
        assert_eq!(blocks[0].ssid.as_deref(), Some("测试网络 5G"));
        assert_eq!(blocks[0].signal_pct, Some(88));
    }

    #[test]
    fn wlan_without_recognized_labels_falls_back_to_single_up_wireless() {
        let sample = concat!(
            "ADAPTER|18|guid|WLAN|Intel|Up|1|1|AA|1 Gbps|1|1|2\n",
            "WLAN|    SSID                        : OnlyNet\n",
            "WLAN|    Signal                      : 73%\n",
        );
        let list = parse_adapters_output(sample);
        assert_eq!(list[0].ssid.as_deref(), Some("OnlyNet"));
        assert_eq!(list[0].signal_pct, Some(73));
    }

    #[test]
    fn set_output_parsing() {
        assert_eq!(
            parse_set_output("SETADAPTER|1|Disabled\n"),
            Some((true, "Disabled".to_string()))
        );
        assert_eq!(
            parse_set_output("noise\nSETADAPTER|0|Disconnected\n"),
            Some((false, "Disconnected".to_string()))
        );
        assert_eq!(parse_set_output("something else"), None);
    }

    #[test]
    fn signal_percent_bounds() {
        assert_eq!(parse_signal_percent("99%"), Some(99));
        assert_eq!(parse_signal_percent("0%"), Some(0));
        assert_eq!(parse_signal_percent("101%"), None);
        assert_eq!(parse_signal_percent("1733.3"), None);
    }
}