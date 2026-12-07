#define AppName "蓝羽翻译"
#ifndef AppVersion
#define AppVersion "1.5.2"
#endif
#define AppExe "HyMT-Translate.exe"
#ifndef ReleaseDir
#define ReleaseDir "..\runtime-assets"
#endif
#ifndef AppBuildDir
#define AppBuildDir "..\dist\HyMT-Translate"
#endif
#define ModelFile "Hy-MT2-1.8B-Q4_K_M.gguf"
#define ModelSHA256 "dc5f44fcf1fa496ee7ad725982c0c8c553a4de00259b53af84c4b89fb0c06699"
#ifndef ModelDownloadUrl
#define ModelDownloadUrl "https://www.modelscope.cn/models/Tencent-Hunyuan/Hy-MT2-1.8B-GGUF/resolve/ef1d40b8b315575d30d1eb6579996130b8fc0bb2/Hy-MT2-1.8B-Q4_K_M.gguf"
#endif

[Setup]
#ifdef QAInstall
AppId=HyMT-Translate-Online-Installer-QA
AppName={#AppName}（安装测试）
DefaultDirName={src}\QA-Install
Uninstallable=no
#elif defined(QAUpgrade)
AppId=HyMT-Translate-Upgrade-QA
AppName={#AppName}（覆盖安装测试）
DefaultDirName={src}\QA-Upgrade
#else
AppId={{AF0921CA-216A-4D58-B3CD-341E2538990C}
AppName={#AppName}
DefaultDirName={localappdata}\Programs\HyMT-Translate
AppMutex={code:AppInstanceMutex}
Uninstallable=yes
CreateUninstallRegKey=yes
UninstallDisplayIcon={app}\{#AppExe}
#endif
AppVersion={#AppVersion}
AppPublisher=石帅
AppContact=shuaishek@gmail.com
UsePreviousAppDir=yes
DisableDirPage=auto
AlwaysShowDirOnReadyPage=yes
DisableProgramGroupPage=yes
UsePreviousTasks=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
SetupIconFile=..\selection_translate\assets\translator.ico
VersionInfoVersion={#AppVersion}
VersionInfoDescription={#AppName}安装程序
WizardStyle=modern dynamic
Compression=lzma2/max
SolidCompression=yes
LZMANumBlockThreads=4
LZMAUseSeparateProcess=yes
RestartApplications=no
OutputDir=build-online
OutputBaseFilename=HyMT-Translate-Setup-{#AppVersion}

[Languages]
Name: "zhcn"; MessagesFile: "ChineseSimplified.isl"

[Messages]
zhcn.UninstallAppRunningError=%1 正在运行。请在软件设置中点击「退出应用」，或从通知区域图标的右键菜单退出，再点击「确定」继续。

[Tasks]
Name: "downloadmodel"; Description: "下载 Hy-MT2 1.8B 模型（约 1.13 GB）"; GroupDescription: "翻译模型"; Flags: unchecked; Check: ModelFileMissing

[Dirs]
Name: "{app}\model"

[Files]
Source: "{#AppBuildDir}\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "使用说明-在线安装版.txt"; DestDir: "{app}"; DestName: "使用说明.txt"; Flags: ignoreversion
Source: "{#AppBuildDir}\_internal\*"; DestDir: "{app}\_internal"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\selection_translate\assets\translator.ico"; DestDir: "{app}\assets"; Flags: ignoreversion
Source: "{#ReleaseDir}\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#ReleaseDir}\ocr\*"; DestDir: "{app}\ocr"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#ReleaseDir}\runtime\*"; DestDir: "{app}\runtime"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#ReleaseDir}\runtime\*"; DestDir: "{app}\runtime-vulkan"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#ReleaseDir}\runtime-vulkan\ggml-vulkan.dll"; DestDir: "{app}\runtime-vulkan"; Flags: ignoreversion
Source: "..\selection_translate\*.py"; DestDir: "{app}\source"; Flags: ignoreversion
Source: "{#ModelDownloadUrl}"; DestDir: "{app}\model"; DestName: "{#ModelFile}"; \
  ExternalSize: 1133080448; Hash: "{#ModelSHA256}"; Tasks: downloadmodel; Check: ModelFileMissing; \
  Flags: external download ignoreversion onlyifdoesntexist

#if !defined(QAInstall) && !defined(QAUpgrade)
[InstallDelete]
Type: files; Name: "{autoprograms}\划词翻译.lnk"
Type: files; Name: "{app}\assets\translate_dark.png"
Type: files; Name: "{app}\assets\translate_light.png"

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"

[Run]
Filename: "{app}\{#AppExe}"; Parameters: "--migrate-startup"; Flags: runhidden waituntilterminated
Filename: "{app}\{#AppExe}"; Description: "启动{#AppName}"; WorkingDir: "{app}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\{#AppExe}"; Parameters: "--remove-startup"; Flags: runhidden waituntilterminated; RunOnceId: "HyMT-Translate-RemoveStartup"
#endif

[Code]
function ModelFileMissing(): Boolean;
begin
  Result := not FileExists(AddBackslash(WizardDirValue()) + 'model\{#ModelFile}');
end;

function IsInPlaceUpdate(): Boolean;
begin
  Result := (WizardForm.PrevAppDir <> '') and
    (CompareText(RemoveBackslashUnlessRoot(WizardForm.PrevAppDir),
                 RemoveBackslashUnlessRoot(WizardDirValue())) = 0);
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpReady then
  begin
    if IsInPlaceUpdate() then
      WizardForm.NextButton.Caption := '覆盖更新(&U)'
    else
      WizardForm.NextButton.Caption := SetupMessage(msgButtonInstall);
  end;
end;

function UpdateReadyMemo(Space, NewLine, MemoUserInfoInfo, MemoDirInfo,
  MemoTypeInfo, MemoComponentsInfo, MemoGroupInfo, MemoTasksInfo: String): String;
var
  Major, Minor, Revision, Build: Word;
  InstalledVersion: String;
begin
  Result := '';
  if IsInPlaceUpdate() then
  begin
    InstalledVersion := '已安装的版本';
    if GetVersionComponents(AddBackslash(WizardDirValue()) + '{#AppExe}',
                            Major, Minor, Revision, Build) then
    begin
      InstalledVersion := Format('%d.%d.%d', [Major, Minor, Revision]);
      if Build <> 0 then
        InstalledVersion := InstalledVersion + '.' + IntToStr(Build);
    end;
    Result := '覆盖更新' + NewLine + Space + InstalledVersion + ' → {#AppVersion}' +
      NewLine + Space + '更新开始时会自动退出正在运行的蓝羽翻译，当前翻译会中断。' +
      NewLine + Space + '保留已有模型、用户设置和开机启动状态。' + NewLine + NewLine;
  end;
  Result := Result + MemoDirInfo;
  if not ModelFileMissing() then
    Result := Result + NewLine + NewLine + '翻译模型' + NewLine + Space + '复用本地 Hy-MT2 1.8B'
  else if MemoTasksInfo <> '' then
    Result := Result + NewLine + NewLine + MemoTasksInfo;
end;

#ifndef QAInstall
const
  PROCESS_TERMINATE = $0001;
  PROCESS_QUERY_LIMITED_INFORMATION = $1000;
  SYNCHRONIZE = $00100000;
  WAIT_OBJECT_0 = 0;
  ERROR_INVALID_PARAMETER = 87;

function GetCurrentProcessId(): Cardinal;
  external 'GetCurrentProcessId@kernel32.dll stdcall';
function ProcessIdToSessionId(ProcessId: Cardinal; var SessionId: Cardinal): BOOL;
  external 'ProcessIdToSessionId@kernel32.dll stdcall';
function OpenProcess(Access: Cardinal; InheritHandle: BOOL; ProcessId: Cardinal): THandle;
  external 'OpenProcess@kernel32.dll stdcall';
function QueryFullProcessImageName(Process: THandle; Flags: Cardinal; ImagePath: String;
  var ImageLength: Cardinal): BOOL;
  external 'QueryFullProcessImageNameW@kernel32.dll stdcall';
function TerminateProcess(Process: THandle; ExitCode: Cardinal): BOOL;
  external 'TerminateProcess@kernel32.dll stdcall';
function WaitForSingleObject(Handle: THandle; Timeout: Cardinal): Cardinal;
  external 'WaitForSingleObject@kernel32.dll stdcall';
function CloseHandle(Handle: THandle): BOOL;
  external 'CloseHandle@kernel32.dll stdcall';

procedure StopInstalledProcess(Services: Variant; const ImagePath: String; SessionId: Cardinal);
var
  Processes, Candidate, CandidatePath: Variant;
  Index: Integer;
  ProcessId, ImageLength, ErrorCode: Cardinal;
  Handle: THandle;
  ActualPath: String;
begin
  Processes := Services.ExecQuery(
    'SELECT ProcessId, ExecutablePath FROM Win32_Process WHERE SessionId = ' + IntToStr(SessionId) +
    ' AND Name = ''' + ExtractFileName(ImagePath) + '''');
  for Index := 0 to Processes.Count - 1 do
  begin
    Candidate := Processes.ItemIndex(Index);
    CandidatePath := Candidate.ExecutablePath;
    if not VarIsNull(CandidatePath) then
      if not SameText(ExpandFileName(CandidatePath), ImagePath) then
        Continue;
    ProcessId := Candidate.ProcessId;
    Handle := OpenProcess(PROCESS_TERMINATE or PROCESS_QUERY_LIMITED_INFORMATION or SYNCHRONIZE, False, ProcessId);
    if Handle = 0 then
    begin
      ErrorCode := DLLGetLastError;
      if ErrorCode = ERROR_INVALID_PARAMETER then
        Continue; { The process has already exited. }
      RaiseException(SysErrorMessage(ErrorCode));
    end;
    try
      ImageLength := 32768;
      SetLength(ActualPath, ImageLength);
      if not QueryFullProcessImageName(Handle, 0, ActualPath, ImageLength) then
      begin
        ErrorCode := DLLGetLastError;
        if WaitForSingleObject(Handle, 0) = WAIT_OBJECT_0 then
          Continue;
        RaiseException(SysErrorMessage(ErrorCode));
      end;
      SetLength(ActualPath, ImageLength);
      { Verify the path again on the same handle used to terminate the process. }
      if SameText(ExpandFileName(ActualPath), ImagePath) then
      begin
        if WaitForSingleObject(Handle, 0) <> WAIT_OBJECT_0 then
          TerminateProcess(Handle, 0);
        if WaitForSingleObject(Handle, 5000) <> WAIT_OBJECT_0 then
          RaiseException('进程仍在运行：' + ExtractFileName(ImagePath));
        Log('Stopped for in-place update: ' + ActualPath);
      end;
    finally
      CloseHandle(Handle);
    end;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Locator, Services: Variant;
  SessionId: Cardinal;
  AppDir: String;
begin
  Result := '';
  if not IsInPlaceUpdate() then
    Exit;
  try
    if not ProcessIdToSessionId(GetCurrentProcessId(), SessionId) then
      RaiseException(SysErrorMessage(DLLGetLastError));
    AppDir := AddBackslash(ExpandFileName(WizardDirValue()));
    Locator := CreateOleObject('WbemScripting.SWbemLocator');
    Services := Locator.ConnectServer('.', 'root\cimv2');
    StopInstalledProcess(Services, AppDir + '{#AppExe}', SessionId);
    StopInstalledProcess(Services, AppDir + 'runtime\llama-server.exe', SessionId);
    StopInstalledProcess(Services, AppDir + 'runtime-vulkan\llama-server.exe', SessionId);
    StopInstalledProcess(Services, AppDir + 'ocr\tesseract.exe', SessionId);
  except
    Log('Automatic shutdown failed: ' + GetExceptionMessage);
    Result := '无法自动退出旧版蓝羽翻译。请退出蓝羽翻译后重试。';
  end;
end;
#endif

#if !defined(QAInstall) && !defined(QAUpgrade)
function AppInstanceMutex(Param: String): String;
var
  ResultCode, Separator: Integer;
  Output: TExecOutput;
  Sid: String;
begin
  Result := '';
  { Setup closes the installation's processes when the user starts the update. }
  if not IsUninstaller then
    Exit;
  if not ExecAndCaptureOutput(ExpandConstant('{sys}\whoami.exe'), '/user /fo csv /nh',
      '', SW_HIDE, ewWaitUntilTerminated, ResultCode, Output) then
    Exit;
  if (ResultCode <> 0) or Output.Error or (GetArrayLength(Output.StdOut) = 0) then
    Exit;
  Separator := Pos('","S-', Output.StdOut[0]);
  if Separator = 0 then
    Exit;
  Sid := RemoveQuotes(Copy(Output.StdOut[0], Separator + 2, Length(Output.StdOut[0])));
  Result := 'Local\HyMT-Translate.' + Sid + '.Instance';
end;
#endif
