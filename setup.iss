; Makes MessageRS-Setup.exe. Run build.ps1 rather than this file.
[Setup]
AppId={{B4C1E6A2-5F0D-4C57-9E43-7D2A61F0C8B5}
AppName=MessageRS
AppVersion={#Version}
DefaultDirName={autopf}\MessageRS
DisableProgramGroupPage=yes
; Installs for this user only, so Windows asks for no administrator password.
PrivilegesRequired=lowest
; Meant for installers with administrator rights. The app would inherit it when opened from here, and then not find an FFmpeg that winget installed as links.
RedirectionGuard=no
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=assets\icon.ico
UninstallDisplayIcon={app}\MessageRS.exe
OutputDir=.
OutputBaseFilename=MessageRS-Setup
; Fast rather than smallest: the strongest setting takes many times longer for a slightly smaller file.
Compression=lzma2/fast
LZMAUseSeparateProcess=yes
LZMANumBlockThreads=8
WizardStyle=modern

; An app that stays in the tray does not go away when asked to close.
CloseApplications=force

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "target\release\messagers.exe"; DestDir: "{app}"; DestName: "MessageRS.exe"; Flags: ignoreversion
Source: "LICENSE"; DestDir: "{app}\licenses"; DestName: "MessageRS.txt"; Flags: ignoreversion
Source: "assets\*-OFL.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion

[Registry]
; Written by the app itself, for its notifications.
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\Varmite.MessageRS"; Flags: uninsdeletekey dontcreatekey

[Icons]
Name: "{autoprograms}\MessageRS"; Filename: "{app}\MessageRS.exe"
Name: "{autodesktop}\MessageRS"; Filename: "{app}\MessageRS.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\MessageRS.exe"; Description: "{cm:LaunchProgram,MessageRS}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM MessageRS.exe"; Flags: runhidden; RunOnceId: "Quit"

[Code]
// The app names itself in /RELAUNCH when it updates. This also runs when the update failed.
procedure DeinitializeSetup;
var
  App: String;
  Code: Integer;
begin
  App := ExpandConstant('{param:RELAUNCH|}');
  if App <> '' then Exec(App, '', '', SW_SHOWNORMAL, ewNoWait, Code);
end;
