; Dancord installer (Inno Setup 6). Build: ISCC /DVersion=x.y.z installer.iss -> target\release\dancord-setup.exe
#ifndef Version
  #define Version "0.0.0"
#endif

[Setup]
AppId={{6F4D2B1A-8C3E-4E5B-9A7D-1D2C3B4A5E6F}
AppName=Dancord
AppVersion={#Version}
AppPublisher=Varmite
DefaultDirName={autopf}\Dancord
DefaultGroupName=Dancord
DisableProgramGroupPage=yes
; per-user install by default: no admin prompt
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=target\release
OutputBaseFilename=dancord-setup
UninstallDisplayIcon={app}\dancord.exe
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "target\release\dancord.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Dancord"; Filename: "{app}\dancord.exe"
Name: "{autodesktop}\Dancord"; Filename: "{app}\dancord.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\dancord.exe"; Description: "{cm:LaunchProgram,Dancord}"; Flags: nowait postinstall
; no skipifsilent: in-app updates install with /SILENT, and the app should come back afterwards
