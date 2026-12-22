; Muxterm Windows 安装包（Inno Setup 6）。
;
; 设计要点：
; - 默认按用户安装（无需管理员），安装目录由用户在向导里自选；
;   {autopf} 在 lowest 模式下解析为 %LOCALAPPDATA%\Programs。
; - 卸载只删除安装器装进去的文件与快捷方式；用户配置/缓存另询问是否删除。
; - 自更新会留下 muxterm.muxterm-backup / -new，卸载时一并清掉。
;
; 构建：bash scripts/build-installer-windows.sh
; 直接编译：ISCC.exe /DAppVersion=2.0.0 /DInputDir=..\..\build\windows muxterm.iss

#if VER < EncodeVer(6, 5, 0, 0)
  #error Inno Setup 6.5 or newer is required (x64compatible, bundled ChineseSimplified.isl)
#endif

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef PackageVersion
  #define PackageVersion "0.0.0"
#endif
#ifndef AppVersionNumeric
  #define AppVersionNumeric "0.0.0.0"
#endif
#ifndef InputDir
  #define InputDir "..\..\build\windows"
#endif

#define AppName "Muxterm"
#define AppExe "muxterm.exe"
#define AppPublisher "Muxterm"
#define AppUrl "https://github.com/wlingze/muxterm"
#define AppIdValue "{{A7E4C1B2-9F3D-4C8A-B6E5-2D7F4A9C1E30}"

[Setup]
AppId={#AppIdValue}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppUrl}
AppSupportURL={#AppUrl}/issues
AppUpdatesURL={#AppUrl}/releases
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableDirPage=no
DisableProgramGroupPage=yes
AllowNoIcons=yes
; 默认当前用户安装（不弹 UAC）；需要装到 Program Files 时可在向导里选择管理员模式。
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\..\build\windows
OutputBaseFilename=muxterm-windows-x86_64-setup-{#PackageVersion}
SetupIconFile=..\..\assets\icons\muxterm.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
MinVersion=10.0.17763
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
RestartApplications=no
VersionInfoVersion={#AppVersionNumeric}
VersionInfoCompany={#AppPublisher}
VersionInfoDescription={#AppName} installer
VersionInfoProductName={#AppName}
VersionInfoProductVersion={#AppVersion}
SetupLogging=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
; 随仓库提供，避免 CI runner 的 Inno 安装缺少 Languages\ChineseSimplified.isl。
Name: "chinesesimp"; MessagesFile: "ChineseSimplified.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#InputDir}\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#InputDir}\dev.muxterm.app.png"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "README.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{group}\{cm:UninstallProgram,{#AppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; 自更新留下的单文件备份/临时文件（见 src/core/update/install.rs replace_file）。
Type: files; Name: "{app}\muxterm.muxterm-backup"
Type: files; Name: "{app}\muxterm.muxterm-new"

[Code]
// 卸载结束时询问是否删除用户配置与缓存。默认 No，静默卸载直接跳过。
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  ConfigDir: String;
  CacheDir: String;
begin
  if CurUninstallStep <> usPostUninstall then
    Exit;
  if UninstallSilent then
    Exit;
  if MsgBox('是否同时删除 Muxterm 的用户配置与缓存？' + #13#10 +
            '配置：' + ExpandConstant('{userappdata}\muxterm') + #13#10 +
            '缓存：' + ExpandConstant('{localappdata}\muxterm'),
            mbConfirmation, MB_YESNO or MB_DEFBUTTON2) <> IDYES then
    Exit;
  ConfigDir := ExpandConstant('{userappdata}\muxterm');
  CacheDir := ExpandConstant('{localappdata}\muxterm');
  DelTree(ConfigDir, True, True, True);
  DelTree(CacheDir, True, True, True);
end;
