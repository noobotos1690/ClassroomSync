; Classroom Sync installer (Inno Setup 6). build.bat compiles it after cargo build:
;   ISCC.exe installer\ClassroomSync.iss   ->  dist\ClassroomSync-Setup.exe
; Per-user install, no admin prompt. Uninstalling removes the program only: settings, sign-in,
; the browser profile (%APPDATA%\ClassroomSync) and the Classroom folder are never touched.

#define AppExe "..\target\release\ClassroomSync.exe"
#define AppVersion GetVersionNumbersString(AppExe)

[Setup]
; never change AppId: it is how an update finds the installed copy
AppId={{6F1C2B7A-3E4D-4C5B-9A8E-2D7F1B0C9E31}
AppName=Classroom Sync
AppVersion={#AppVersion}
AppVerName=Classroom Sync {#AppVersion}
AppPublisher=Classroom Sync
VersionInfoVersion={#AppVersion}
PrivilegesRequired=lowest
DefaultDirName={autopf}\Classroom Sync
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=..\app.ico
UninstallDisplayIcon={app}\ClassroomSync.exe
UninstallDisplayName=Classroom Sync
OutputDir=..\dist
OutputBaseFilename=ClassroomSync-Setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=force
RestartApplications=no

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Classroom Sync"; Filename: "{app}\ClassroomSync.exe"
Name: "{autodesktop}\Classroom Sync"; Filename: "{app}\ClassroomSync.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\ClassroomSync.exe"; Description: "{cm:LaunchProgram,Classroom Sync}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
; stop the installed copy only (it would keep its exe locked); a portable copy elsewhere keeps running
; shortcut: breaks if the install path contains an apostrophe; the default path never does
Filename: "powershell.exe"; Parameters: "-NoProfile -Command ""Get-Process ClassroomSync -ErrorAction SilentlyContinue | Where-Object Path -eq '{app}\ClassroomSync.exe' | Stop-Process -Force; Start-Sleep -Milliseconds 500"""; Flags: runhidden waituntilterminated; RunOnceId: "StopApp"

[Code]
const RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';

{ "Sync when Windows starts" points at the exe; drop it only if it points at this installed copy
  (a portable copy elsewhere keeps its own autostart). }
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var Cmd: String;
begin
  if (CurUninstallStep = usUninstall) and RegQueryStringValue(HKCU, RunKey, 'ClassroomSync', Cmd) then
    if Pos(Lowercase(ExpandConstant('{app}\ClassroomSync.exe')), Lowercase(Cmd)) > 0 then
      RegDeleteValue(HKCU, RunKey, 'ClassroomSync');
end;
