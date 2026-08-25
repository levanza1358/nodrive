#define MyAppName "NoDrive"
#define MyAppVersion "0.1.0"
#define MyAppExeName "NoDrive.exe"

[Setup]
AppId={{D377193E-A05B-43D4-A98C-01A9B1A6E2D4}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
DefaultDirName={autopf}\NoDrive
DefaultGroupName=NoDrive
OutputBaseFilename=NoDrive-Setup
Compression=lzma
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
WizardStyle=modern

[Files]
Source: "..\publish\NoDrive.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\NoDrive"; Filename: "{app}\{#MyAppExeName}"; Tasks: startmenuicon
Name: "{autodesktop}\NoDrive"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"
Name: "startmenuicon"; Description: "Create a Start Menu shortcut"; GroupDescription: "Shortcuts:"; Flags: checkedonce
Name: "startup"; Description: "Start NoDrive when I sign in to Windows"; GroupDescription: "Startup:"; Flags: unchecked

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "NoDrive"; ValueData: "{code:GetStartupCommand}"; Tasks: startup; Flags: uninsdeletevalue

[Code]
function GetStartupCommand(Param: String): String;
begin
  Result := '"' + ExpandConstant('{app}\{#MyAppExeName}') + '" --background';
end;

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "Launch NoDrive"; Flags: nowait postinstall skipifsilent
