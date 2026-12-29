#ifndef MyAppVersion
  #define MyAppVersion "1.2.2"
#endif
#ifndef MySourceRoot
  #define MySourceRoot ".."
#endif
#ifndef MyIconFile
  #define MyIconFile "..\target\release\typeriary.ico"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\dist"
#endif
#ifndef MyLangFile
  #define MyLangFile "compiler:Default.isl"
#endif

[Setup]
AppId={{7D8E6F2B-3C4A-4E91-9A1D-5B6C7D8E9F01}}
AppName=Typeriary
AppVersion={#MyAppVersion}
AppVerName=Typeriary {#MyAppVersion}
AppPublisher=Typeriary
AppPublisherURL=https://github.com/hohohin/typeriary
AppSupportURL=https://github.com/hohohin/typeriary/issues
DefaultDirName={localappdata}\Typeriary
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#MyOutputDir}
OutputBaseFilename=Typeriary-Setup-{#MyAppVersion}-x64
SetupIconFile={#MyIconFile}
UninstallDisplayIcon={app}\bin\typeriary-gui.exe,0
UninstallDisplayName=Typeriary
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
LicenseFile={#MySourceRoot}\LICENSE

[Languages]
Name: "default"; MessagesFile: "{#MyLangFile}"

[CustomMessages]
LaunchApp=立即启动 Typeriary
TaskDesktop=创建桌面快捷方式
TaskAddPath=将 CLI（typeriary）加入用户环境变量 PATH
GroupAdditional=附加选项
WebView2Missing=检测到当前系统尚未安装 Microsoft Edge WebView2 运行时，Typeriary 控制台需要该组件。是否打开微软官方下载页面？（仍可继续完成安装）

[Tasks]
Name: "desktopicon"; Description: "{cm:TaskDesktop}"; GroupDescription: "{cm:GroupAdditional}"
Name: "addpath"; Description: "{cm:TaskAddPath}"; GroupDescription: "{cm:GroupAdditional}"

[Files]
Source: "{#MySourceRoot}\packaging\legacy-cleanup.ps1"; Flags: dontcopy
Source: "{#MySourceRoot}\target\release\typeriary.exe"; DestDir: "{app}\bin"; Flags: ignoreversion
Source: "{#MySourceRoot}\target\release\typeriary-gui.exe"; DestDir: "{app}\bin"; Flags: ignoreversion
Source: "{#MySourceRoot}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MySourceRoot}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MySourceRoot}\skills\typeriary\SKILL.md"; DestDir: "{app}\skills\typeriary"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\Typeriary"; Filename: "{app}\bin\typeriary-gui.exe"; WorkingDir: "{app}\bin"; IconFilename: "{app}\bin\typeriary-gui.exe"; Comment: "Typeriary 本地工作记忆与实时翻译控制台"
Name: "{userdesktop}\Typeriary"; Filename: "{app}\bin\typeriary-gui.exe"; WorkingDir: "{app}\bin"; IconFilename: "{app}\bin\typeriary-gui.exe"; Comment: "Typeriary 本地工作记忆与实时翻译控制台"; Tasks: desktopicon

[Run]
Filename: "{app}\bin\typeriary.exe"; Parameters: "rime repair-weasel --no-deploy"; Flags: runhidden waituntilterminated skipifdoesntexist; Check: HasExistingRimePlugin
Filename: "{app}\bin\typeriary.exe"; Parameters: "rime deploy"; Flags: runhidden waituntilterminated skipifdoesntexist; Check: HasExistingRimePlugin
Filename: "{app}\bin\typeriary-gui.exe"; Description: "{cm:LaunchApp}"; Flags: postinstall nowait skipifsilent
Filename: "{app}\bin\typeriary-gui.exe"; Flags: nowait skipifnotsilent; Check: ShouldAutoRelaunch

[UninstallRun]
Filename: "{app}\bin\typeriary.exe"; Parameters: "rime uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UninstallRimePlugin"

[Code]
const
  WM_SETTINGCHANGE = $001A;
  SMTO_ABORTIFHUNG = $0002;
  WEBVIEW2_KEY = 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WEBVIEW2_URL = 'https://developer.microsoft.com/en-us/microsoft-edge/webview2/#download-section';

function SendMessageTimeout(
  hWnd: LongInt;
  Msg: LongWord;
  wParam: LongInt;
  lParam: String;
  fuFlags: LongWord;
  uTimeout: LongWord;
  var lpdwResult: LongWord
): LongInt;
external 'SendMessageTimeoutW@user32.dll stdcall';

function BroadcastEnvChange: Boolean;
var
  Res: LongWord;
begin
  Res := 0;
  Result := SendMessageTimeout($FFFF, WM_SETTINGCHANGE, 0, 'Environment', SMTO_ABORTIFHUNG, 5000, Res) <> 0;
end;

function NormalizePathNoSlash(const P: String): String;
begin
  Result := Trim(P);
  while (Length(Result) > 1) and ((Result[1] = '"') and (Result[Length(Result)] = '"')) do
    Result := Copy(Result, 2, Length(Result) - 2);
  StringChangeEx(Result, '/', '\', True);
  while (Length(Result) > 3) and (Result[Length(Result)] = '\') do
    Delete(Result, Length(Result), 1);
end;

function ExpandPathVars(const P: String): String;
begin
  Result := ExpandConstant(P);
  Result := NormalizePathNoSlash(Result);
end;

function HasWebView2Key(RootKey: Integer; const SubKey: String): Boolean;
var
  Version: String;
begin
  Result := RegQueryStringValue(RootKey, SubKey, 'pv', Version) and (Trim(Version) <> '') and (Trim(Version) <> '0.0.0.0');
end;

function HasWebView2: Boolean;
begin
  Result :=
    HasWebView2Key(HKLM, WEBVIEW2_KEY) or
    HasWebView2Key(HKCU, WEBVIEW2_KEY) or
    HasWebView2Key(HKLM, 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}');
end;

function HasExistingRimePlugin: Boolean;
var
  PluginPath: String;
begin
  PluginPath := ExpandConstant('{userappdata}\Rime\lua\typeriary_capture.lua');
  Result := FileExists(PluginPath);
end;

procedure StopManagedLlamaServer;
var
  Code: Integer;
  Cmd: String;
begin
  Cmd :=
    '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' +
    '$sp = Join-Path $env:USERPROFILE ''.typeriary\llm\runtime-state.json''; ' +
    'if (!(Test-Path -LiteralPath $sp)) { exit 0 }; ' +
    'try { ' +
    '  $st = Get-Content -LiteralPath $sp -Raw -Encoding UTF8 | ConvertFrom-Json; ' +
    '  $pidVal = [int]$st.pid; $exe = [string]$st.exe_path; ' +
    '  if ($pidVal -le 0 -or [string]::IsNullOrWhiteSpace($exe)) { exit 0 }; ' +
    '  $p = Get-Process -Id $pidVal -ErrorAction SilentlyContinue; ' +
    '  if ($null -eq $p) { exit 0 }; ' +
    '  $actual = $p.MainModule.FileName; ' +
    '  if ($actual -and ($actual -ieq $exe) -and ([IO.Path]::GetFileName($actual) -ieq ''llama-server.exe'')) { ' +
    '    Stop-Process -Id $pidVal -Force -ErrorAction SilentlyContinue; ' +
    '  } ' +
    '} catch { } ' +
    '"';
  Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'), Cmd, '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

procedure StopRunningApp;
var
  Code: Integer;
  TaskkillExe: String;
begin
  TaskkillExe := ExpandConstant('{sys}\taskkill.exe');
  Exec(TaskkillExe, '/IM typeriary-gui.exe /T', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Sleep(400);
  Exec(TaskkillExe, '/IM typeriary-gui.exe /T /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Exec(TaskkillExe, '/IM typeriary.exe /T /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  StopManagedLlamaServer;
end;

var
  LegacyCleanupExtracted: Boolean;

function ShouldAutoRelaunch: Boolean;
begin
  Result := ExpandConstant('{param:AUTORELAUNCH|0}') = '1';
end;

procedure RunLegacyCleanup(const Phase: String);
var
  Code: Integer;
  ScriptPath, Cmd: String;
begin
  try
    if not LegacyCleanupExtracted then
    begin
      ExtractTemporaryFile('legacy-cleanup.ps1');
      LegacyCleanupExtracted := True;
    end;
    ScriptPath := ExpandConstant('{tmp}\legacy-cleanup.ps1');
    if not FileExists(ScriptPath) then
      Exit;
    Cmd :=
      '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + ScriptPath +
      '" -Phase ' + Phase +
      ' -TargetAppDir "' + ExpandConstant('{app}') + '"';
    Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'), Cmd, '', SW_HIDE, ewWaitUntilTerminated, Code);
  except
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  RunLegacyCleanup('Prepare');
  StopRunningApp;
end;

function InitializeSetup: Boolean;
var
  ErrorCode: Integer;
begin
  Result := True;
  LegacyCleanupExtracted := False;
  if (not WizardSilent) and (not HasWebView2) then
  begin
    if MsgBox(CustomMessage('WebView2Missing'), mbConfirmation, MB_YESNO) = IDYES then
      ShellExec('open', WEBVIEW2_URL, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
  end;
end;

procedure AddToUserPath(const Dir: String);
var
  OldPath, NewPath, NormDir, Entry, NormEntry: String;
  P: Integer;
  Found: Boolean;
begin
  NormDir := NormalizePathNoSlash(Dir);
  if not RegQueryStringValue(HKCU, 'Environment', 'Path', OldPath) then
    OldPath := '';
  Found := False;
  NewPath := OldPath;
  while Length(NewPath) > 0 do
  begin
    P := Pos(';', NewPath);
    if P > 0 then
    begin
      Entry := Copy(NewPath, 1, P - 1);
      Delete(NewPath, 1, P);
    end
    else
    begin
      Entry := NewPath;
      NewPath := '';
    end;
    NormEntry := NormalizePathNoSlash(Entry);
    if CompareText(NormEntry, NormDir) = 0 then
    begin
      Found := True;
      Break;
    end;
  end;
  if not Found then
  begin
    if (Length(OldPath) > 0) and (OldPath[Length(OldPath)] <> ';') then
      OldPath := OldPath + ';';
    OldPath := OldPath + Dir;
    RegWriteExpandStringValue(HKCU, 'Environment', 'Path', OldPath);
    BroadcastEnvChange;
  end;
end;

procedure RemoveFromUserPath(const Dir: String);
var
  OldPath, Rest, Entry, OutPath, NormDir, NormEntry: String;
  P: Integer;
  Changed: Boolean;
begin
  if not RegQueryStringValue(HKCU, 'Environment', 'Path', OldPath) then
    Exit;
  NormDir := NormalizePathNoSlash(Dir);
  Rest := OldPath;
  OutPath := '';
  Changed := False;
  while Length(Rest) > 0 do
  begin
    P := Pos(';', Rest);
    if P > 0 then
    begin
      Entry := Copy(Rest, 1, P - 1);
      Delete(Rest, 1, P);
    end
    else
    begin
      Entry := Rest;
      Rest := '';
    end;
    NormEntry := NormalizePathNoSlash(Entry);
    if (Length(NormEntry) > 0) and (CompareText(NormEntry, NormDir) = 0) then
    begin
      Changed := True;
    end
    else if Length(Entry) > 0 then
    begin
      if Length(OutPath) > 0 then
        OutPath := OutPath + ';';
      OutPath := OutPath + Entry;
    end;
  end;
  if Changed then
  begin
    RegWriteExpandStringValue(HKCU, 'Environment', 'Path', OutPath);
    BroadcastEnvChange;
  end;
end;

procedure RemoveAutostartIfOwned(const AppDir: String);
var
  RawVal, ExePart, NormAppDir, NormExe: String;
  QEnd: Integer;
begin
  if not RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Typeriary', RawVal) then
    Exit;
  RawVal := Trim(RawVal);
  if (Length(RawVal) > 1) and (RawVal[1] = '"') then
  begin
    Delete(RawVal, 1, 1);
    QEnd := Pos('"', RawVal);
    if QEnd > 0 then
      ExePart := Copy(RawVal, 1, QEnd - 1)
    else
      ExePart := RawVal;
  end
  else
  begin
    QEnd := Pos(' ', RawVal);
    if QEnd > 0 then
      ExePart := Copy(RawVal, 1, QEnd - 1)
    else
      ExePart := RawVal;
  end;
  NormAppDir := Lowercase(NormalizePathNoSlash(AppDir) + '\');
  NormExe := Lowercase(NormalizePathNoSlash(ExePart));
  if (Pos(NormAppDir, NormExe) = 1) or
     ((CompareText(ExtractFileName(ExePart), 'typeriary-gui.exe') = 0) and (not FileExists(ExePart))) then
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Typeriary');
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    RunLegacyCleanup('PostInstall');
    if WizardIsTaskSelected('addpath') then
      AddToUserPath(ExpandConstant('{app}\bin'));
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    StopRunningApp;
    RemoveAutostartIfOwned(ExpandConstant('{app}'));
    RemoveFromUserPath(ExpandConstant('{app}\bin'));
  end;
end;
