# clevo-panel

Standalone Windows control panel for Clevo EC monitoring and controls (PawnIO EC RAM + CLEVO_GET WMI).

Features:
- EC status: CPU/secondary temperatures, CPU/GPU fan RPM and duty, battery model/chemistry, white keyboard backlight
- Power modes: Quiet / Power saving / Entertainment / Performance
- Fan modes: Auto / Max / Silent / MAX-Q, fan speed offset 0-100%
- White keyboard backlight levels 0-3

Requires administrator rights (auto-elevates on start), the PawnIO driver/service, and Clevo CLEVO_GET WMI.

`LpcACPIEC.bin` from PawnIO.Modules 0.2.12 (signed, unmodified, LGPL-2.1-or-later, see `modules/COPYING`).
