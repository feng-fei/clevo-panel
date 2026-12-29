#define MyAppName "Clevo Control Center"
#define MyAppVersion "0.3.0"
#define MyAppPublisher "feng-fei"
#define MyAppExeName "ClevoControlCenter.exe"

[Setup]
AppId={{8E3D6B6F-6C43-4B2E-9F4A-C1E7C0F7A2D1}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\Clevo Control Center
DefaultGroupName=Clevo Control Center
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=ClevoControlCenter-Setup-{#MyAppVersion}
SetupIconFile=..\assets\clevo.ico
UninstallDisplayIcon={app}\clevo.ico
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: checkedonce

[Files]
Source: "..\target\release\clevo-panel.exe"; DestDir: "{app}"; DestName: "{#MyAppExeName}"; Flags: ignoreversion
Source: "..\assets\clevo.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion isreadme
Source: "..\tools\power-override-tool\*"; DestDir: "{app}\tools\power-override-tool"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\Clevo Control Center"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\clevo.ico"
Name: "{autodesktop}\Clevo Control Center"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\clevo.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,Clevo Control Center}"; Flags: nowait postinstall skipifsilent
