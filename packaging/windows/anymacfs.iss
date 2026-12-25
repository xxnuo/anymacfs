; AnyMacFS Inno Setup 6 Installer Script
; Build via:
;   ISCC.exe /DMyAppVersion=0.1.0 /DSourceDir=..\..\dist\windows-x64 /DOutputDir=..\..\dist /DRepoRoot=..\.. packaging\windows\anymacfs.iss

#ifndef MyAppVersion
  #define MyAppVersion "0.1.0"
#endif

#ifndef SourceDir
  #define SourceDir "..\..\dist\windows-x64"
#endif

#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

#ifndef RepoRoot
  #define RepoRoot "..\.."
#endif

#define MyAppName "AnyMacFS"
#define MyAppPublisher "AnyMacFS Contributors"
#define MyAppURL "https://github.com/xxnuo/anymacfs"
#define MyAppExeName "anymacfs.exe"
#define MyAppCliName "anymacfs-cli.exe"
#define WinFspDownloadURL "https://winfsp.dev/rel/"

[Setup]
AppId={{8F5E3B2A-7C41-4A9E-9D62-1B4E8F2C6A10}}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
LicenseFile={#RepoRoot}\LICENSE
OutputDir={#OutputDir}
OutputBaseFilename=anymacfs-{#MyAppVersion}-windows-x64-setup
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=dialog
ChangesEnvironment=yes
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\{#MyAppExeName}

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "addtopath"; Description: "Add {#MyAppName} install directory to PATH (enables anymacfs-cli in terminal)"; GroupDescription: "Additional tasks:"; Flags: checkedonce

[Files]
Source: "{#SourceDir}\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\{#MyAppCliName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\README.zh-CN.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autoprograms}\{#MyAppName}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
const
  SystemEnvSubKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  UserEnvSubKey = 'Environment';
  WinFspUrl = '{#WinFspDownloadURL}';

procedure GetPathRegistryLocation(var RootKey: Integer; var SubKey: String);
begin
  if IsAdminInstallMode then
  begin
    RootKey := HKLM;
    SubKey := SystemEnvSubKey;
  end
  else
  begin
    RootKey := HKCU;
    SubKey := UserEnvSubKey;
  end;
end;

function NormalizePathSegment(const Value: String): String;
begin
  Result := UpperCase(RemoveBackslashUnlessRoot(Trim(Value)));
end;

function PathContainsDir(const PathValue, TargetDir: String): Boolean;
var
  Remaining, Segment, TargetNorm: String;
  SepPos: Integer;
begin
  Result := False;
  TargetNorm := NormalizePathSegment(TargetDir);
  if TargetNorm = '' then
    Exit;

  Remaining := PathValue;
  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Segment := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Segment := Remaining;
      Remaining := '';
    end;

    if NormalizePathSegment(Segment) = TargetNorm then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

procedure AddDirToPath(const DirToAdd: String);
var
  RootKey: Integer;
  SubKey, CurrentPath, NewPath, CleanDir: String;
begin
  CleanDir := RemoveBackslashUnlessRoot(Trim(DirToAdd));
  if CleanDir = '' then
    Exit;

  GetPathRegistryLocation(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', CurrentPath) then
    CurrentPath := '';

  if PathContainsDir(CurrentPath, CleanDir) then
    Exit;

  if CurrentPath = '' then
    NewPath := CleanDir
  else if CurrentPath[Length(CurrentPath)] = ';' then
    NewPath := CurrentPath + CleanDir
  else
    NewPath := CurrentPath + ';' + CleanDir;

  if not RegWriteExpandStringValue(RootKey, SubKey, 'Path', NewPath) then
    Log('Failed to add install directory to PATH: ' + CleanDir);
end;

procedure RemoveDirFromPath(const DirToRemove: String);
var
  RootKey: Integer;
  SubKey, CurrentPath, Remaining, Segment, Rebuilt, TargetNorm: String;
  SepPos: Integer;
  Modified: Boolean;
begin
  TargetNorm := NormalizePathSegment(DirToRemove);
  if TargetNorm = '' then
    Exit;

  GetPathRegistryLocation(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', CurrentPath) then
    Exit;

  Remaining := CurrentPath;
  Rebuilt := '';
  Modified := False;

  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Segment := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Segment := Remaining;
      Remaining := '';
    end;

    if NormalizePathSegment(Segment) = TargetNorm then
    begin
      Modified := True;
    end
    else if Trim(Segment) <> '' then
    begin
      if Rebuilt = '' then
        Rebuilt := Segment
      else
        Rebuilt := Rebuilt + ';' + Segment;
    end;
  end;

  if Modified then
  begin
    if not RegWriteExpandStringValue(RootKey, SubKey, 'Path', Rebuilt) then
      Log('Failed to remove install directory from PATH: ' + DirToRemove);
  end;
end;

function IsWinFspInstalled(): Boolean;
begin
  Result :=
    RegKeyExists(HKLM64, 'SOFTWARE\WinFsp') or
    RegKeyExists(HKLM32, 'SOFTWARE\WinFsp') or
    RegKeyExists(HKLM, 'SOFTWARE\WinFsp') or
    RegKeyExists(HKLM, 'SOFTWARE\WOW6432Node\WinFsp') or
    FileExists(ExpandConstant('{pf32}\WinFsp\bin\winfsp-x64.dll')) or
    FileExists(ExpandConstant('{pf64}\WinFsp\bin\winfsp-x64.dll'));
end;

procedure PromptForWinFspIfMissing();
var
  Choice, ResultCode, ErrorCode: Integer;
  PromptText: String;
begin
  if IsWinFspInstalled() then
    Exit;

  if WizardSilent() then
  begin
    Log('WinFsp not detected during silent install; skipping interactive prompt.');
    Exit;
  end;

  PromptText :=
    'WinFsp was not detected on this system.' + #13#10 + #13#10 +
    'AnyMacFS requires WinFsp to mount macOS APFS, HFS+, FileVault, and DMG volumes as Windows drives.' + #13#10 + #13#10 +
    'Choose an option:' + #13#10 +
    '  - Yes: Install WinFsp now via winget (winget install WinFsp.WinFsp)' + #13#10 +
    '  - No: Open the official WinFsp download page in your browser' + #13#10 +
    '  - Cancel: Continue without installing WinFsp (you can install it later)';

  Choice := MsgBox(PromptText, mbInformation, MB_YESNOCANCEL);
  if Choice = IDYES then
  begin
    if not Exec(
      'winget.exe',
      'install --id WinFsp.WinFsp -e --accept-package-agreements --accept-source-agreements',
      '',
      SW_SHOWNORMAL,
      ewWaitUntilTerminated,
      ResultCode
    ) or (ResultCode <> 0) then
    begin
      MsgBox(
        'Automatic WinFsp installation via winget did not succeed (exit code ' +
        IntToStr(ResultCode) + ').' + #13#10 +
        'Opening the WinFsp download page so you can install it manually.',
        mbExclamation,
        MB_OK
      );
      ShellExec('open', WinFspUrl, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
    end;
  end
  else if Choice = IDNO then
  begin
    ShellExec('open', WinFspUrl, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    if WizardIsTaskSelected('addtopath') then
      AddDirToPath(ExpandConstant('{app}'));
    PromptForWinFspIfMissing();
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = ssPostUninstall then
  begin
    RemoveDirFromPath(ExpandConstant('{app}'));
  end;
end;
