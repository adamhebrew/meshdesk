; Drift Windows Installer Script (Inno Setup 6)

#define MyAppName "Drift"
#define MyAppVersion "0.1.0"
#define MyAppPublisher "Drift Remote"
#define MyAppExeName "drift.exe"

[Setup]
AppId={{8D6B4F1C-5E42-4D93-9B0A-4A5E7F2C1098}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\..\dist
OutputBaseFilename=Drift-Setup-windows-x86_64
SetupIconFile=..\..\dist\Drift.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a &desktop shortcut"; GroupDescription: "Additional shortcuts:"

[Files]
Source: "..\..\target\x86_64-pc-windows-msvc\release\drift.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\Drift.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\drift.toml.example"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\Drift.ico"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\Drift.ico"; Tasks: desktopicon
Name: "{autoprograms}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "Launch {#MyAppName} Web Console"; Flags: nowait postinstall skipifsilent
