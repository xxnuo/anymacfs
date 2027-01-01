; AnyMacFS Inno Setup 6 Installer Script
;
; Bundles AnyMacFS GUI + CLI + embedded trimmed QEMU runtime + official WinFsp MSI
; for a seamless one-click installation with zero external manual steps.
;
; Build via:
;   ISCC.exe /DMyAppVersion=0.1.0 /DSourceDir=..\..\dist\windows-x64 \
;            /DOutputDir=..\..\dist /DRepoRoot=..\.. \
;            /DWinFspMsi=..\..\.tmp\winfsp\winfsp-2.2.26323.msi \
;            packaging\windows\anymacfs.iss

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

#ifndef PackagingDir
  #define PackagingDir "."
#endif

#ifndef WinFspMsi
  #define WinFspMsi ""
#endif

#define MyAppName "AnyMacFS"
#define MyAppPublisher "AnyMacFS Contributors"
#define MyAppURL "https://github.com/xxnuo/anymacfs"
#define MyAppExeName "anymacfs.exe"
#define MyAppCliName "anymacfs-cli.exe"
#define MyAppIconName "anymacfs.ico"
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
SetupIconFile={#PackagingDir}\{#MyAppIconName}
WizardImageFile={#PackagingDir}\wizard-sidebar.bmp
WizardSmallImageFile={#PackagingDir}\wizard-small.bmp
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
PrivilegesRequired=admin
ChangesEnvironment=yes
CloseApplications=force
CloseApplicationsFilter=anymacfs.exe,anymacfs-cli.exe
RestartApplications=no
Compression=lzma2/max
SolidCompression=yes
ShowLanguageDialog=auto
UninstallDisplayIcon={app}\{#MyAppIconName}
UninstallDisplayName={#MyAppName} {#MyAppVersion}
VersionInfoVersion={#MyAppVersion}
VersionInfoCompany={#MyAppPublisher}
VersionInfoDescription={#MyAppName} Installer
VersionInfoProductName={#MyAppName}

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "chinesesimplified"; MessagesFile: "{#PackagingDir}\ChineseSimplified.isl"

[CustomMessages]
english.TaskGroupIntegration=System integration:
english.TaskAddToPath=Add {#MyAppName} to system PATH (use anymacfs-cli anywhere)
english.TaskAutoStart=Launch {#MyAppName} automatically when signing in to Windows
english.TaskEnableWhpx=Enable Windows Hypervisor Platform (WHPX) for fast macOS R/W VM (may require reboot)
english.ShortcutUninstall=Uninstall {#MyAppName}
english.StatusInstallingWinFsp=Installing WinFsp filesystem driver silently...
english.StatusInstallingService=Registering and starting {#MyAppName} background service...
english.StatusRemovingService=Stopping and removing {#MyAppName} background service...
english.StatusEnablingWhpx=Enabling Windows Hypervisor Platform (WHPX)...
english.StatusStoppingRunning=Closing running {#MyAppName} processes...
english.WinFspInstalledNote=WinFsp filesystem driver is installed and ready.
english.WinFspInstallFailed=Automatic WinFsp driver installation exited with code %1.%nYou can retry later or install WinFsp from https://winfsp.dev/rel/ .
english.WinFspMissingFallback=WinFsp filesystem driver was not detected and no bundled MSI was included.%nWould you like to install WinFsp now via winget?
english.ServiceStartFailed=Failed to register or start the {#MyAppName} background service (exit code %1).%nCheck the installation log or start the "{#MyAppName}" service manually in Services (services.msc).
english.UninstallPurgeData=Do you also want to remove cached macOS Recovery images, VM snapshots, and local settings under:%n%n%1%n%n(WinFsp driver will NOT be uninstalled so other apps keep working.)
english.WhpxRebootNotice=Windows Hypervisor Platform (WHPX) was enabled and requires a system restart before hardware-accelerated read/write VMs can run.

chinesesimplified.TaskGroupIntegration=系统集成：
chinesesimplified.TaskAddToPath=将 {#MyAppName} 添加到系统 PATH（在任意终端运行 anymacfs-cli）
chinesesimplified.TaskAutoStart=开机登录 Windows 时自动启动 {#MyAppName}
chinesesimplified.TaskEnableWhpx=启用 Windows Hypervisor 平台 (WHPX) 以硬件加速 macOS 读写虚拟机（可能需要重启）
chinesesimplified.ShortcutUninstall=卸载 {#MyAppName}
chinesesimplified.StatusInstallingWinFsp=正在无感安装 WinFsp 文件系统驱动...
chinesesimplified.StatusInstallingService=正在注册并启动 {#MyAppName} 后台服务...
chinesesimplified.StatusRemovingService=正在停止并移除 {#MyAppName} 后台服务...
chinesesimplified.StatusEnablingWhpx=正在启用 Windows Hypervisor 平台 (WHPX)...
chinesesimplified.StatusStoppingRunning=正在关闭运行中的 {#MyAppName} 进程...
chinesesimplified.WinFspInstalledNote=WinFsp 文件系统驱动已安装就绪。
chinesesimplified.WinFspInstallFailed=WinFsp 文件系统驱动自动安装返回错误码 %1。%n您可以稍后重试，或前往 https://winfsp.dev/rel/ 手动安装。
chinesesimplified.WinFspMissingFallback=未检测到 WinFsp 文件系统驱动且安装包未内嵌 MSI。%n是否立即通过 winget 安装 WinFsp？
chinesesimplified.ServiceStartFailed=注册或启动 {#MyAppName} 后台服务失败（退出码 %1）。%n请查看安装日志，或在“服务”(services.msc) 中手动启动 {#MyAppName} 服务。
chinesesimplified.UninstallPurgeData=是否一并删除本地缓存数据（macOS Recovery 镜像、VM 快照及配置文件）：%n%n%1%n%n（不会卸载 WinFsp 驱动，以免影响其他软件。）
chinesesimplified.WhpxRebootNotice=已为您启用 Windows Hypervisor 平台 (WHPX)，重启计算机后即可使用硬件加速读写虚拟机。

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "addtopath"; Description: "{cm:TaskAddToPath}"; GroupDescription: "{cm:TaskGroupIntegration}"; Flags: checkedonce
Name: "autostart"; Description: "{cm:TaskAutoStart}"; GroupDescription: "{cm:TaskGroupIntegration}"; Flags: unchecked
Name: "enablewhpx"; Description: "{cm:TaskEnableWhpx}"; GroupDescription: "{cm:TaskGroupIntegration}"; Check: ShouldOfferEnableWhpx

[Files]
Source: "{#SourceDir}\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\{#MyAppCliName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PackagingDir}\{#MyAppIconName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\README.zh-CN.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
#if WinFspMsi != ""
Source: "{#WinFspMsi}"; DestDir: "{tmp}"; DestName: "winfsp-bundled.msi"; Flags: deleteafterinstall nocompression
#endif

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#MyAppName}"; ValueData: """{app}\{#MyAppExeName}"" --minimized"; Flags: uninsdeletevalue; Tasks: autostart

[Icons]
Name: "{autoprograms}\{#MyAppName}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppIconName}"
Name: "{autoprograms}\{#MyAppName}\{cm:ShortcutUninstall}"; Filename: "{uninstallexe}"; IconFilename: "{app}\{#MyAppIconName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppIconName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[Code]
const
  SystemEnvSubKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  UserEnvSubKey = 'Environment';
  WinFspUrl = '{#WinFspDownloadURL}';
  MinWinFspMajor = 2;
  ServiceName = 'AnyMacFS';
  ServiceDisplayName = 'AnyMacFS Disk Service';

var
  WhpxRebootNeeded: Boolean;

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

function GetWinFspDllPath(): String;
var
  Candidate: String;
begin
  Candidate := ExpandConstant('{pf32}\WinFsp\bin\winfsp-x64.dll');
  if FileExists(Candidate) then
  begin
    Result := Candidate;
    Exit;
  end;
  Candidate := ExpandConstant('{pf64}\WinFsp\bin\winfsp-x64.dll');
  if FileExists(Candidate) then
  begin
    Result := Candidate;
    Exit;
  end;
  Result := '';
end;

function IsWinFspCurrent(): Boolean;
var
  DllPath: String;
  MS, LS: Cardinal;
  Major: Word;
begin
  Result := False;
  DllPath := GetWinFspDllPath();
  if DllPath = '' then
    Exit;

  if GetVersionNumbers(DllPath, MS, LS) then
  begin
    Major := MS shr 16;
    Log('Detected WinFsp DLL at ' + DllPath + ' (major=' + IntToStr(Major) + ')');
    Result := (Major >= MinWinFspMajor);
  end
  else
  begin
    { DLL exists even if version query failed; accept as installed }
    Result :=
      RegKeyExists(HKLM64, 'SOFTWARE\WinFsp') or
      RegKeyExists(HKLM32, 'SOFTWARE\WinFsp') or
      RegKeyExists(HKLM, 'SOFTWARE\WOW6432Node\WinFsp');
  end;
end;

function IsWhpxLikelyEnabled(): Boolean;
var
  StartType: Cardinal;
begin
  { Fast registry/DLL check without spawning slow DISM during wizard page load }
  Result := False;
  if not FileExists(ExpandConstant('{sys}\WinHvPlatform.dll')) then
    Exit;
  if RegQueryDWordValue(HKLM, 'SYSTEM\CurrentControlSet\Services\hvboot', 'Start', StartType) then
  begin
    { Start=0 (Boot) or 1 (System) or 2 (Auto) indicates hypervisor launch is active }
    if StartType <= 2 then
      Result := True;
  end;
end;

function ShouldOfferEnableWhpx(): Boolean;
begin
  Result := not IsWhpxLikelyEnabled();
end;

function QueryBackgroundServiceState(var OutputText: String; var ExitCode: Integer): Boolean;
var
  CmdExe, ScExe, OutFile, CmdParams: String;
  RawAnsi: AnsiString;
begin
  Result := False;
  OutputText := '';
  ExitCode := -1;
  CmdExe := ExpandConstant('{sys}\cmd.exe');
  ScExe := ExpandConstant('{sys}\sc.exe');
  OutFile := ExpandConstant('{tmp}\anymacfs-sc-query.txt');
  DeleteFile(OutFile);
  CmdParams := '/C ""' + ScExe + '" query ' + ServiceName + ' > "' + OutFile + '" 2>&1"';
  if Exec(CmdExe, CmdParams, '', SW_HIDE, ewWaitUntilTerminated, ExitCode) then
  begin
    Result := True;
    if LoadStringFromFile(OutFile, RawAnsi) then
      OutputText := String(RawAnsi);
  end;
  DeleteFile(OutFile);
end;

function IsServiceStateStoppedOrMissing(const QueryOut: String; ExitCode: Integer): Boolean;
var
  UpperOut: String;
begin
  if ExitCode = 1060 then
  begin
    Result := True;
    Exit;
  end;
  UpperOut := UpperCase(QueryOut);
  Result := (Pos('STOPPED', UpperOut) > 0);
end;

function IsServiceStateRunning(const QueryOut: String; ExitCode: Integer): Boolean;
var
  UpperOut: String;
begin
  if ExitCode <> 0 then
  begin
    Result := False;
    Exit;
  end;
  UpperOut := UpperCase(QueryOut);
  Result := (Pos('RUNNING', UpperOut) > 0);
end;

procedure StopBackgroundService();
var
  ScExe, QueryOut: String;
  ResultCode, Attempt: Integer;
begin
  ScExe := ExpandConstant('{sys}\sc.exe');
  if not QueryBackgroundServiceState(QueryOut, ResultCode) then
  begin
    Log('Unable to query background service ' + ServiceName + ' state.');
    Exit;
  end;

  if IsServiceStateStoppedOrMissing(QueryOut, ResultCode) then
  begin
    Log('Background service ' + ServiceName + ' is already stopped or not installed (exit=' + IntToStr(ResultCode) + ').');
    Exit;
  end;

  Log('Stopping background service ' + ServiceName + ' (waiting up to 30s for safe unmount/flush)...');
  if Exec(ScExe, 'stop ' + ServiceName, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    Log('sc.exe stop ' + ServiceName + ' exited with code ' + IntToStr(ResultCode))
  else
    Log('Failed to execute sc.exe stop for ' + ServiceName);

  { Poll up to 30 seconds (60 x 500ms) so the daemon can cleanly flush and unmount drives }
  for Attempt := 1 to 60 do
  begin
    if QueryBackgroundServiceState(QueryOut, ResultCode) then
    begin
      if IsServiceStateStoppedOrMissing(QueryOut, ResultCode) then
      begin
        Log('Background service ' + ServiceName + ' stopped cleanly after ' + IntToStr((Attempt - 1) * 500) + ' ms.');
        Exit;
      end;
    end;
    Sleep(500);
  end;

  Log('WARNING: Background service ' + ServiceName + ' did not stop within 30s; forcing termination via taskkill.');
  if Exec(
    ExpandConstant('{sys}\taskkill.exe'),
    '/F /IM anymacfs-cli.exe /T',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) then
    Log('Fallback taskkill /F /IM anymacfs-cli.exe exited with code ' + IntToStr(ResultCode));
end;

procedure InstallAndStartBackgroundService();
var
  ScExe, BinPath, BinPathArg, ActionCmd, QueryOut: String;
  ResultCode, FailCode, Attempt: Integer;
  ServiceFailed, ServiceRunning: Boolean;
begin
  WizardForm.StatusLabel.Caption := CustomMessage('StatusInstallingService');
  ScExe := ExpandConstant('{sys}\sc.exe');
  BinPath := '"' + ExpandConstant('{app}\{#MyAppCliName}') + '" daemon --windows-service';
  { Escape inner quotes for sc.exe command-line parsing so SCM stores the quoted executable path }
  BinPathArg := '"\"' + ExpandConstant('{app}\{#MyAppCliName}') + '\" daemon --windows-service"';
  ServiceFailed := False;
  FailCode := 0;

  if Exec(ScExe, 'query ' + ServiceName, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0) then
    ActionCmd := 'config'
  else
    ActionCmd := 'create';

  Log('Configuring background service (' + ActionCmd + ') with binPath=' + BinPath);
  if Exec(
    ScExe,
    ActionCmd + ' ' + ServiceName + ' binPath= ' + BinPathArg + ' start= auto DisplayName= "' + ServiceDisplayName + '"',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) then
  begin
    Log('sc.exe ' + ActionCmd + ' ' + ServiceName + ' exited with code ' + IntToStr(ResultCode));
    if ResultCode <> 0 then
    begin
      ServiceFailed := True;
      FailCode := ResultCode;
    end;
  end
  else
  begin
    Log('Failed to execute sc.exe ' + ActionCmd + ' for ' + ServiceName);
    ServiceFailed := True;
    FailCode := -1;
  end;

  if Exec(
    ScExe,
    'description ' + ServiceName + ' "Privileged APFS, HFS+, FileVault, and DMG disk mount service for AnyMacFS"',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) then
    Log('sc.exe description ' + ServiceName + ' exited with code ' + IntToStr(ResultCode))
  else
    Log('Failed to execute sc.exe description for ' + ServiceName);

  if Exec(
    ScExe,
    'failure ' + ServiceName + ' reset= 86400 actions= restart/3000/restart/3000/restart/3000',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) then
    Log('sc.exe failure ' + ServiceName + ' exited with code ' + IntToStr(ResultCode))
  else
    Log('Failed to execute sc.exe failure for ' + ServiceName);

  if not ServiceFailed then
  begin
    if Exec(ScExe, 'start ' + ServiceName, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    begin
      Log('sc.exe start ' + ServiceName + ' exited with code ' + IntToStr(ResultCode));
      { 0 = started, 1056 = ERROR_SERVICE_ALREADY_RUNNING }
      if (ResultCode <> 0) and (ResultCode <> 1056) then
      begin
        ServiceFailed := True;
        FailCode := ResultCode;
      end
      else
      begin
        ServiceRunning := False;
        for Attempt := 1 to 10 do
        begin
          if QueryBackgroundServiceState(QueryOut, ResultCode) then
          begin
            if IsServiceStateRunning(QueryOut, ResultCode) then
            begin
              ServiceRunning := True;
              Break;
            end;
            if IsServiceStateStoppedOrMissing(QueryOut, ResultCode) then
            begin
              Log('WARNING: Background service ' + ServiceName + ' transitioned to STOPPED right after start.');
              Break;
            end;
          end;
          Sleep(500);
        end;
        if ServiceRunning then
          Log('Background service ' + ServiceName + ' verified RUNNING.')
        else
        begin
          Log('WARNING: Background service ' + ServiceName + ' is not in RUNNING state after start.');
          ServiceFailed := True;
          if FailCode = 0 then
            FailCode := -2;
        end;
      end;
    end
    else
    begin
      Log('Failed to execute sc.exe start for ' + ServiceName);
      ServiceFailed := True;
      FailCode := -1;
    end;
  end;

  if ServiceFailed and (not WizardSilent()) then
  begin
    MsgBox(
      FmtMessage(CustomMessage('ServiceStartFailed'), [IntToStr(FailCode)]),
      mbError,
      MB_OK
    );
  end;
end;

procedure RemoveBackgroundService();
var
  ResultCode: Integer;
begin
  Log(CustomMessage('StatusRemovingService'));
  StopBackgroundService();
  if Exec(
    ExpandConstant('{sys}\sc.exe'),
    'delete ' + ServiceName,
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) then
    Log('sc.exe delete ' + ServiceName + ' exited with code ' + IntToStr(ResultCode));
end;

procedure StopRunningProcesses();
var
  ResultCode: Integer;
begin
  Exec(
    ExpandConstant('{sys}\taskkill.exe'),
    '/F /IM anymacfs.exe /T',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  );
  Exec(
    ExpandConstant('{sys}\taskkill.exe'),
    '/F /IM anymacfs-cli.exe /T',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  );
end;

procedure InstallBundledWinFspSilently();
var
  MsiPath, Params: String;
  ResultCode, Choice, ErrorCode: Integer;
begin
  if IsWinFspCurrent() then
  begin
    Log('WinFsp >= 2.0 already installed; skipping MSI installation.');
    Exit;
  end;

  MsiPath := ExpandConstant('{tmp}\winfsp-bundled.msi');
  if FileExists(MsiPath) then
  begin
    WizardForm.StatusLabel.Caption := CustomMessage('StatusInstallingWinFsp');
    Params := '/i "' + MsiPath + '" /qn /norestart';
    Log('Running silent WinFsp install: msiexec.exe ' + Params);
    if Exec(
      ExpandConstant('{sys}\msiexec.exe'),
      Params,
      '',
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    ) then
    begin
      Log('WinFsp msiexec finished with exit code ' + IntToStr(ResultCode));
      if (ResultCode = 0) or (ResultCode = 3010) then
      begin
        if ResultCode = 3010 then
          Log('WinFsp installer reported reboot recommended (3010), driver typically usable immediately.');
        Exit;
      end;
      if not WizardSilent() then
      begin
        MsgBox(
          FmtMessage(CustomMessage('WinFspInstallFailed'), [IntToStr(ResultCode)]),
          mbError,
          MB_OK
        );
      end;
    end
    else
    begin
      Log('Failed to launch msiexec.exe for bundled WinFsp MSI.');
      if not WizardSilent() then
      begin
        MsgBox(
          FmtMessage(CustomMessage('WinFspInstallFailed'), ['-1']),
          mbError,
          MB_OK
        );
      end;
    end;
    Exit;
  end;

  { Fallback when built without bundled MSI }
  if WizardSilent() then
  begin
    Log('No bundled WinFsp MSI present during silent install; attempting silent winget install.');
    Exec(
      'winget.exe',
      'install --id WinFsp.WinFsp -e --silent --accept-package-agreements --accept-source-agreements',
      '',
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    );
    Exit;
  end;

  Choice := MsgBox(CustomMessage('WinFspMissingFallback'), mbInformation, MB_YESNO);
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
      ShellExec('open', WinFspUrl, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
    end;
  end;
end;

procedure EnableWhpxFeatureIfRequested();
var
  ResultCode: Integer;
begin
  if not WizardIsTaskSelected('enablewhpx') then
    Exit;

  WizardForm.StatusLabel.Caption := CustomMessage('StatusEnablingWhpx');
  Log('Enabling Windows Hypervisor Platform (HypervisorPlatform) via DISM...');
  if Exec(
    ExpandConstant('{sys}\dism.exe'),
    '/Online /Enable-Feature /FeatureName:HypervisorPlatform /All /NoRestart',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) then
  begin
    Log('DISM Enable-Feature HypervisorPlatform exited with code ' + IntToStr(ResultCode));
    if ResultCode = 3010 then
      WhpxRebootNeeded := True;
  end
  else
  begin
    Log('Failed to execute dism.exe to enable HypervisorPlatform.');
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopBackgroundService();
  StopRunningProcesses();
  Result := '';
end;

function NeedRestart(): Boolean;
begin
  Result := WhpxRebootNeeded;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    if WizardIsTaskSelected('addtopath') then
      AddDirToPath(ExpandConstant('{app}'));
    InstallBundledWinFspSilently();
    InstallAndStartBackgroundService();
    EnableWhpxFeatureIfRequested();
  end;
end;

function InitializeUninstall(): Boolean;
begin
  RemoveBackgroundService();
  StopRunningProcesses();
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  UserDataDir, CommonDataDir, PurgeList: String;
  HasUserData, HasCommonData: Boolean;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    RemoveDirFromPath(ExpandConstant('{app}'));
    UserDataDir := ExpandConstant('{localappdata}\AnyMacFS');
    CommonDataDir := ExpandConstant('{commonappdata}\AnyMacFS');
    HasUserData := DirExists(UserDataDir);
    HasCommonData := DirExists(CommonDataDir);
    if (HasUserData or HasCommonData) and (not UninstallSilent()) then
    begin
      PurgeList := '';
      if HasUserData then
        PurgeList := UserDataDir;
      if HasCommonData then
      begin
        if PurgeList <> '' then
          PurgeList := PurgeList + #13#10 + CommonDataDir
        else
          PurgeList := CommonDataDir;
      end;
      if MsgBox(
        FmtMessage(CustomMessage('UninstallPurgeData'), [PurgeList]),
        mbConfirmation,
        MB_YESNO or MB_DEFBUTTON2
      ) = IDYES then
      begin
        if HasUserData then
          DelTree(UserDataDir, True, True, True);
        if HasCommonData then
          DelTree(CommonDataDir, True, True, True);
      end;
    end;
  end;
end;
