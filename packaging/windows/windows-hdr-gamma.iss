; Build from the repository root with:
;   ISCC.exe /DAppVersion=<version> /DAppExe=<path> packaging/windows/windows-hdr-gamma.iss
; or run .\scripts\build-installer.ps1
#ifndef AppVersion
  #error Pass /DAppVersion from dwm_eotf_rs/Cargo.toml
#endif
#ifndef AppExe
  #define AppExe "..\..\target\release\windows-hdr-gamma.exe"
#endif
#define AppGuid "48F84F3A-EBE0-4765-9C4B-D2FE36F542B7"

[Setup]
AppId={{{#AppGuid}}
AppName=Windows HDR Gamma
AppVersion={#AppVersion}
AppPublisher=Windows HDR Gamma
AppPublisherURL=https://github.com/Kaan88/windows-hdr-gamma
AppSupportURL=https://github.com/Kaan88/windows-hdr-gamma/issues
AppUpdatesURL=https://github.com/Kaan88/windows-hdr-gamma/releases
VersionInfoVersion={#AppVersion}.0
VersionInfoTextVersion={#AppVersion}
VersionInfoProductTextVersion={#AppVersion}
DefaultDirName={autopf}\Windows HDR Gamma
DefaultGroupName=Windows HDR Gamma
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.22000
SetupIconFile=..\..\dwm_eotf_rs\icons\on.ico
UninstallDisplayIcon={app}\windows-hdr-gamma.exe
CloseApplications=no
RestartApplications=no
SetupLogging=yes
OutputDir=..\..\dist
OutputBaseFilename=windows-hdr-gamma-Setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "startup"; Description: "Start Windows HDR Gamma when I sign in"; Check: IsFirstInstall

[Files]
Source: "{#AppExe}"; DestDir: "{app}"; DestName: "windows-hdr-gamma.exe"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\THIRD_PARTY_NOTICES"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\browser_patcher\NOTICE"; DestDir: "{app}"; DestName: "NOTICE-browser-patcher.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Windows HDR Gamma"; Filename: "{app}\windows-hdr-gamma.exe"

[Run]
Filename: "{app}\windows-hdr-gamma.exe"; Description: "Start Windows HDR Gamma"; Flags: nowait postinstall skipifsilent runhidden runascurrentuser; Check: ShouldOfferLaunch

[Code]
const
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{{#AppGuid}}_is1';
  BusyMessage = 'Windows HDR Gamma is still running (or an older version is active). Right-click its tray icon, click Exit, and try again.';
var
  Updating, WasRunning: Boolean;

function InitializeSetup: Boolean;
begin
  Updating := RegKeyExists(HKLM, UninstallKey);
  WasRunning := False;
  Result := True;
end;

function IsFirstInstall: Boolean;
begin
  Result := not Updating;
end;

function ShouldOfferLaunch: Boolean;
begin
  Result := not WasRunning;
end;

function StopRunningInstance(Uninstalling: Boolean): String;
var
  Exe, Params: String;
  QuitCode: Integer;
begin
  Result := '';
  if Uninstalling then
  begin
    Exe := ExpandConstant('{app}\windows-hdr-gamma.exe');
    if not FileExists(Exe) then
    begin
      Log('Installed executable is already missing; skipping quit.');
      Exit;
    end;
    Params := 'quit';
  end
  else
  begin
    if not FileExists(ExpandConstant('{tmp}\windows-hdr-gamma.exe')) then
      ExtractTemporaryFile('windows-hdr-gamma.exe');
    Exe := ExpandConstant('{tmp}\windows-hdr-gamma.exe');
    Params := 'quit --setup';
  end;

  if Exec(Exe, Params, '', SW_HIDE, ewWaitUntilTerminated, QuitCode) then
  begin
    Log('windows-hdr-gamma ' + Params + ' returned ' + IntToStr(QuitCode));
    if QuitCode = 0 then
    begin
      if not Uninstalling then
        WasRunning := False;
      Exit;
    end;
    if (not Uninstalling) and (QuitCode = 10) then
    begin
      WasRunning := True;
      Exit;
    end;
    if QuitCode = 1 then
      Result := BusyMessage;
  end
  else
    Log('Could not start windows-hdr-gamma ' + Params + ': ' + SysErrorMessage(QuitCode));

  if Result = '' then
    Result := 'Could not verify that Windows HDR Gamma has exited. Quit Windows HDR Gamma from the tray and try again.';
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  try
    Result := StopRunningInstance(False);
  except
    Log(GetExceptionMessage);
    Result := 'Could not stop the running Windows HDR Gamma instance. See the setup log for details.';
  end;
  if Result <> '' then
    Log(Result);
end;

procedure CurStepChanged(Step: TSetupStep);
var
  InstalledExe: String;
  Code: Integer;
begin
  if Step <> ssPostInstall then
    Exit;

  InstalledExe := ExpandConstant('{app}\windows-hdr-gamma.exe');

  if (not Updating) and WizardIsTaskSelected('startup') then
  begin
    if (not Exec(InstalledExe, 'schedule', '', SW_HIDE, ewWaitUntilTerminated, Code)) or (Code <> 0) then
      Log('Could not register the startup task: ' + IntToStr(Code));
  end;

  if WasRunning then
  begin
    if not Exec(InstalledExe, '', '', SW_HIDE, ewNoWait, Code) then
      Log('Could not restart Windows HDR Gamma: ' + SysErrorMessage(Code));
  end;
end;

procedure UninstallError(const MessageText: String);
begin
  Log(MessageText);
  if not UninstallSilent then
    MsgBox(MessageText, mbError, MB_OK);
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
var
  ErrorText, InstalledExe: String;
  Code: Integer;
begin
  if Step <> usUninstall then
    Exit;

  ErrorText := StopRunningInstance(True);
  if ErrorText <> '' then
  begin
    UninstallError(ErrorText);
    Abort;
  end;

  InstalledExe := ExpandConstant('{app}\windows-hdr-gamma.exe');
  if FileExists(InstalledExe) then
  begin
    if (not Exec(InstalledExe, 'unschedule --all --if-present', '', SW_HIDE, ewWaitUntilTerminated, Code)) or (Code <> 0) then
    begin
      UninstallError('Could not remove the Windows HDR Gamma startup task from Task Scheduler. Run "windows-hdr-gamma.exe unschedule --all" and try uninstalling again.');
      Abort;
    end;
  end;
end;
