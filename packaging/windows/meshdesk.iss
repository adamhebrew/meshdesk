; MeshDesk Windows 安装程序脚本 (Inno Setup 6)
; 通过 /DTargetArch=x86_64|arm64 同时支持 Windows x86_64 与 ARM64 原生安装包

#define MyAppName "MeshDesk"
#define MyAppVersion "1.3.0"
#define MyAppPublisher "MeshDesk Remote"
#define MyAppExeName "meshdesk.exe"

#ifndef TargetArch
  #define TargetArch "x86_64"
#endif

#if TargetArch == "arm64"
  #define RustTarget "aarch64-pc-windows-msvc"
  #define ArchAllowed "arm64"
  #define Arch64Bit "arm64"
  #define InstallerName "MeshDesk-Setup-windows-arm64"
#else
  #define RustTarget "x86_64-pc-windows-msvc"
  #define ArchAllowed "x64compatible"
  #define Arch64Bit "x64compatible"
  #define InstallerName "MeshDesk-Setup-windows-x86_64"
#endif

[Setup]
AppId={{8D6B4F1C-5E42-4D93-9B0A-4A5E7F2C1098}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion} ({#TargetArch})
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
ArchitecturesAllowed={#ArchAllowed}
ArchitecturesInstallIn64BitMode={#Arch64Bit}
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\..\dist
OutputBaseFilename={#InstallerName}
SetupIconFile=..\..\dist\MeshDesk.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "installservice"; Description: "安装开机系统服务（支持未登录连接、锁屏/UAC 操控与 Ctrl+Alt+Del）"; GroupDescription: "后台服务选项"
Name: "installvdd"; Description: "安装签名 4K 虚拟屏驱动（MttVDD，低分辨率或无头主机可按需启用 4K 独占远控）"; GroupDescription: "虚拟显示驱动"

[Files]
Source: "..\..\target\{#RustTarget}\release\meshdesk.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\MeshDesk.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\meshdesk.toml.example"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\drivers\mttvdd\*"; DestDir: "{app}\drivers\mttvdd"; Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\MeshDesk.ico"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\MeshDesk.ico"; Tasks: desktopicon
Name: "{autoprograms}\{cm:UninstallProgram,{#MyAppName}}"; Filename: "{uninstallexe}"

[Run]
Filename: "{app}\{#MyAppExeName}"; Parameters: "--install-autostart"; Flags: runhidden waituntilterminated; Tasks: installservice
Filename: "{sys}\pnputil.exe"; Parameters: "/add-driver ""{app}\drivers\mttvdd\MttVDD.inf"" /install"; Flags: runhidden waituntilterminated; Tasks: installvdd; Check: FileExists(ExpandConstant('{app}\drivers\mttvdd\MttVDD.inf'))
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#MyAppName}}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\{#MyAppExeName}"; Parameters: "--uninstall-autostart"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveMeshDeskService"
