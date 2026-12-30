# Clevo Control Center

## 快捷键

- 已内置 **用户态 CLEVO_EVENT WMI 快捷键监听**（无需移植原厂内核驱动）：电源模式循环、风扇模式、触控板/摄像头开关、键盘背光、显示切换等；亮度/音量/静音等标准键由 Windows 处理。
- Keyboard backlight hotkey wake-from-sleep: EC sleep leaves the stored level nonzero; the next backlight key (`0x81/0x82/0x8A/0x9E/0x9F`) detects idle time vs. the EC sleep timer and re-applies the stored brightness instead of toggling off or clamping unchanged.
- Keyboard backlight auto-wake: a low-level keyboard hook timestamps key presses; after the EC sleep timeout, the first key press automatically re-applies the stored backlight level without needing a backlight hotkey.
- 原厂 `HotkeyService/HkeyTray` 可保留用于原厂 OSD/热键，也可退出；本程序的按键监听直接来自固件 WMI 事件。
- 快捷键监听可暂停/恢复（持久化到 `%LOCALAPPDATA%\ClevoPanel\hotkeys.txt`）：保留原厂 Hotkey/HkeyTray 时可在「诊断」页暂停本程序的 Fn 处理，避免重复触发。

## 安装与启动

- 下载 GitHub Actions 产物中的安装包 `ClevoControlCenter-Setup-0.3.1.exe`，双击运行；
- 安装程序会创建**开始菜单**和**桌面快捷方式**，之后直接从快捷方式打开，无需终端；
- 程序默认关闭主窗口时**最小化到右下角系统托盘**后台运行；右键托盘图标可快速切换电源模式/风扇模式，或选择“显示主窗口/退出”；
- 需要硬件控制权限时程序会自动请求管理员提权（UAC）。


Standalone Windows hardware control center for Clevo laptops (tested on Terrans Force T1000 / i7-8750H / GTX 1070 Max-Q), built with Rust + egui. It uses PawnIO (EC RAM + Intel MSR), the Clevo `CLEVO_GET` ACPI-WMI interface, NVML and standard Windows APIs.

## Pages

- **总览** — live CPU/GPU temperatures, clocks, power, voltage and utilization (GPU core voltage via NVAPI Pascal private query), memory usage plus RAM configured frequency/voltage; CPU/GPU fan RPM and duty; battery/power source; rolling temperature/fan charts; hardware summary.
- **电源管理** — Clevo power modes (Quiet / Power Saving / Entertainment / Performance), battery health and charge details, **FlexiCharger battery charge thresholds** (start/stop %, full-charge mode), Windows power mode overlay and power plan, S3 sleep and workstation lock.
- **性能调优** — **CPU tuning**: PL1/PL2 power limits (MSR `0x610`), 1–6 active-core turbo ratio limits (MSR `0x1AD`), core voltage offset via OC Mailbox (MSR `0x150`, runtime-probed); Windows power mode overlay and power plans.
- **显卡调校** — GPU status (vBIOS / driver / current power limit), **vBIOS power override (TDP 60–125W)** written to the display driver registry value `vbios` (no EEPROM flashing; official signed 90W ROM stays as fallback; reboot required), plus NVML core/memory clock offsets with conservative OEM caps (core −200..+700 MHz, memory −300..+300 MHz), apply/reset, session-only with warnings. 60/65/70/75W are cooling/quiet tiers, 80–100W balanced, 105W+ performance.
- **散热风扇** — fan modes (Auto / Max / Silent / MAX-Q), fan speed offset 0–100%, custom 4-point CPU/GPU fan curves with live curve preview and restore-default.
- **键盘背光** — three-zone RGB colors, lighting modes, five brightness levels and backlight sleep timeout.
- **屏幕与外设** — display brightness (WMI), screen off, display resolution/refresh-rate mode switching, adaptive brightness and AC/DC brightness, WiFi/Bluetooth radio switches (Windows Radio API), touchpad/camera/left-Win switches and panel info.
- **音频** — default playback device and active device list, volume 0–100%, mute toggle, and Sound Blaster Connect SBX master switch / profiles / launch.
- **网络** — all wired/wireless adapters in one page: status, link speed, MAC, IPv4/IPv6, gateway, DNS, DHCP, traffic, Wi-Fi SSID/signal, WiFi/Bluetooth radio switches, Bluetooth paired-device list (connected/paired), adapter enable/disable, and shortcuts to Windows Wi-Fi/adapter/network/Bluetooth settings.
- **硬件与 I2C** — CPU/board/BIOS/GPU/RAM module inventory, display identification, SMBus/I2C controller and touchpad topology, Clevo firmware capability (read-only), EC register table and fan curve table.
- **诊断** — EC/PawnIO/WMI status, CPU/GPU tuning status, radio/display status, persistence location and copyable diagnostic report.
- **指纹 / Windows Hello** — read-only Synaptics WBDI fingerprint sensor status (device/driver/WinBio sensor/WbioSrvc/enrollment/ESS notes) with buttons to open sign-in options and start the biometric service if stopped.

## Requirements

- Windows 10/11 x64, administrator rights (the app auto-elevates on start).
- PawnIO driver/service installed.
- Clevo `CLEVO_GET` ACPI-WMI interface (power/fan/RGB/switch/FlexiCharger controls and battery design capacity).
- NVIDIA NVML for GPU telemetry and clock-offset overclocking (optional; unsupported GPUs show an explanation).

## Modules and provenance

- `modules/LpcACPIEC.bin` — PawnIO LpcACPIEC module from PawnIO.Modules 0.2.12 (signed, unmodified, LGPL-2.1-or-later, see `modules/COPYING`).
- `modules/IntelMSR.bin` — PawnIO IntelMSR module (same provenance) for CPU voltage/energy telemetry and PL/turbo/OC mailbox access.

## Notes

- EC temperature/fan readings use the ITE EC register map verified on T1000; controls go through `CLEVO_GET` methods (`SystemControlFunction`, `SetKBLED`, `TalkECTime`, `PackageWriteEC`, etc.).
- Battery charge thresholds are the same FlexiCharger values exposed in BIOS: `GetChargingStatus` packs status/start/stop; `TalkECTime` sub `0x06`/sub `0x05` writes them. Allowed legacy thresholds: starts 40/50/60/70/80/95%, stops 60/70/80/90/100%, start < stop.
- Disk temperatures: NVMe drives are queried via IOCTL_STORAGE_QUERY_PROPERTY / StorageDeviceProtocolSpecificProperty (NVMe SMART/Health log page 0x02); SATA HDD/SSD temperatures and SMART counters come from the Storage WMI provider (MSFT_StorageReliabilityCounter). The "turn off hard disk after" control uses the active power scheme and sets both AC and DC values.
- GPU core voltage is read via the Pascal-only NVAPI private call \`NvAPI_GPU_GetCurrentVoltage\` (interface id 0x465F9BCF, value in microvolts); NVML itself has no voltage API. System RAM configured frequency/voltage come from WMI Win32_PhysicalMemory ConfiguredClockSpeed/ConfiguredVoltage (currently 2667 MT/s, 1.20 V).
- EC RAM 0xFC (historically labeled "secondary/aux temperature") consistently reads 0xFF (255) on the current T1000 EC firmware, an invalid/unavailable sentinel rather than a real temperature; the app no longer reads or displays 0xFC at all. The CPU temperature from 0x07 filters out-of-range values (>115 °C, including the known stale 0x90/144 glitch) with retries.
- CPU PL1/PL2 and turbo ratio limits are written directly to MSRs via PawnIO and are session-only (they reset on reboot/sleep). CPU voltage offset through MSR `0x150` requires both `CFG Lock` and `Overclocking Lock` set to Disabled in BIOS (save + reboot) so the OC mailbox accepts writes; on Coffee Lake the app writes the same offset to both Core (plane 0) and Cache (plane 2) on every logical CPU. The app probes availability at runtime and explains when the firmware ignores writes.
- GPU overclocking was re-verified with the 90 W vBIOS (86.04.80.00.7f, driver 582.78): P0 clock offsets work (NVML limits core -200..+1200 MHz, memory -2000..+2000 MHz; the UI keeps conservative -200..+700 / -300..+300 MHz caps), while direct runtime power-limit changes (NVML/nvidia-smi) and clock locking remain unsupported.
- **GPU TDP override**: on driver 582.78 the driver honours the display adapter key REG_BINARY value `vbios` (same mechanism as Panchovix Vix Loader / mVolt+ BIOS-file override). The app embeds the official 125W MSI GTX 1070 Mobile ROM `assets/205176_125w_86.04.67.00.18.rom` (10DE:1BA1), edits Base/Max TDP (mW) and fixes the 32-bit checksum, writes it to the registry value, and the new limit applies after a Windows restart. EEPROM is untouched; if the override is removed or ignored, the card falls back to the signed 90W ROM in EEPROM. Measured (FurMark 1080p, 150 s): 90W ROM 87.4W/76°C/64 FPS; 100W override 92.1W/79°C/69 FPS; 125W unlocked 114W/89°C/75 FPS with battery drain. The override is not persisted in EEPROM and does not require Afterburner/mVolt. The base 125W ROM is embedded in the exe (`assets/205176_125w_86.04.67.00.18.rom`); the app edits TDP/checksum in memory and calls the Win32 Registry APIs directly, with no PowerShell/Python scripts. After a clean OS install, just install Clevo Control Center and use the 显卡调校 page.
- Diagnostics → 程序设置 has an **开机自启动** toggle: it creates/removes the Windows scheduled task `ClevoControlCenterAutoStart` (ONLOGON, highest privileges) pointing at the current exe, so it starts elevated at login without a UAC prompt.
- The app is single-instance per Windows session: launching the shortcut while an instance is already running just shows the existing window instead of creating a second tray icon.
- GPU clock offsets are applied through NVML and are not persisted across reboots. GPU TDP override is stored in the driver registry and persists until removed; restart Windows to apply changes.
- GPU switch (MUX), memory XMP and battery charge control bits are unsupported by this firmware; the app reports them read-only rather than writing guessed values.
- The machine has a single HM370 SMBus controller owned by the Synaptics touchpad driver, so I2C/SMBus topology is shown read-only.
- Applied Clevo fan/power/keyboard settings are kept in `%LOCALAPPDATA%\ClevoPanel\state.txt`.
