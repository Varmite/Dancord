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

[Code]
{ Whether the installed dancord.exe can be replaced: Windows won't open a running program for writing. }
function Closed: Boolean;
var
  Exe: String;
begin
  Exe := ExpandConstant('{app}\dancord.exe');
  Result := not FileExists(Exe);
  if not Result then
    try
      TFileStream.Create(Exe, fmOpenReadWrite or fmShareDenyNone).Free;
      Result := True;
    except
    end;
end;

function WaitClosed(Seconds: Integer): Boolean;
var
  I: Integer;
begin
  for I := 1 to Seconds * 10 do
    if not Closed then Sleep(100);
  Result := Closed;
end;

{ Asking a copy of Dancord to close only hides it in the tray, and Setup's own "close applications" then waits 30
  seconds for it. So: a moment for the copy that started this update to leave its call and save, then end what's left. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  if not WaitClosed(2) then begin
    { shortcut: ends every dancord.exe, also one run from another folder; match by path if people keep several }
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM dancord.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
    WaitClosed(5);
  end;
end;
